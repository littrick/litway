//! 基于 `tracing` 的 Perfetto trace 导出。
//!
//! 启用方式：设置 `LITWAY_TRACE=/path/to/trace.pftrace`。server/client
//! 启动时把 [`PerfettoLayer`] 叠加到 tracing subscriber 上：每个 span
//! 记录为 Perfetto slice（begin/end），每条 tracing event 记录为
//! instant event（包括 debug/info 日志），可直接用 Perfetto UI 打开。
//!
//! 这里手写 Perfetto protobuf 的最小子集，不引入 prost：
//! - `Trace.packet = 1`
//! - `TracePacket{timestamp=8, trusted_packet_sequence_id=10,
//!   track_event=11, sequence_flags=13, track_descriptor=60}`
//! - `TrackEvent{type=9, track_uuid=11, categories=22, name=23}`
//! - `TrackDescriptor{uuid=1, name=2}`
//!
//! 每个线程一条 track；span 在创建线程的 track 上记录，避免 async span
//! 跨线程 poll 时 begin/end 落到不同 track。

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Metadata, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

mod stream;

pub use stream::{TraceStreamHandle, TraceStreamLayer};

/// Perfetto `TrackEvent.Type`。
pub(crate) const TYPE_SLICE_BEGIN: u64 = 1;
pub(crate) const TYPE_SLICE_END: u64 = 2;
pub(crate) const TYPE_INSTANT: u64 = 3;

/// UNIX epoch 纳秒。
///
/// server/client 都用它做 trace 时间戳和 clock sync；跨机器时由
/// client 的 Ping/Pong 偏移修正。
pub fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// 只保留显式 `litway.trace` 事件，以及 litway 自身的 WARN/ERROR 日志。
///
/// 普通 debug/info 日志（如每个窗口的 `frame published`、`frame received`）
/// 已经由显式 span 覆盖，写进 trace 只会和关键事件重复；高频 TRACE 日志
/// 也会把 Perfetto 时间轴淹没。
pub fn is_litway_target(metadata: &Metadata<'_>) -> bool {
    let target = metadata.target();
    target == "litway.trace"
        || (target.starts_with("litway_") && *metadata.level() <= tracing::Level::WARN)
}

/// 用 `window` + `serial` 生成跨进程的 Perfetto flow id。
///
/// 同一帧在 server/client 两端的 `app_publish`、`server_convert`、
/// `server_encode`、`tcp_write_frame`、`network_s2c`、`client_decode`、
/// `ui_display` 会共享同一个 flow id，Perfetto 据此画出流程箭头。
pub(crate) fn flow_id_from_fields(fields: &str) -> Option<u64> {
    let window = field_value(fields, "window")?.parse::<u64>().ok()?;
    let serial = field_value(fields, "serial")?.parse::<u64>().ok()?;
    (serial > 0).then_some((window << 32) | (serial & 0xffff_ffff))
}

/// 从 `k=v k=v` 形式的字段串里取一个值。
pub(crate) fn field_value<'a>(fields: &'a str, key: &str) -> Option<&'a str> {
    fields.split_whitespace().find_map(|part| {
        let (name, value) = part.split_once('=')?;
        (name == key).then_some(value)
    })
}

/// 保证 trace 事件/span 带 `window` 字段；与窗口无关的事件填 0。
pub(crate) fn ensure_window_field(fields: &mut String) {
    if field_value(fields, "window").is_none() {
        if !fields.is_empty() {
            fields.push(' ');
        }
        fields.push_str("window=0");
    }
}

/// tracing 事件/span 写入 Perfetto 的 Layer。
///
/// 写入是同步的（每个 packet 一次 `write_all`），只建议在调试/profile
/// 时通过 `LITWAY_TRACE` 启用；正常路径不创建该 Layer，开销为零。
pub struct PerfettoLayer {
    writer: Arc<Mutex<Writer>>,
    tracks: Mutex<HashMap<ThreadId, Track>>,
    spans: Mutex<HashMap<Id, SpanInfo>>,
    next_uuid: AtomicU64,
    base_ns: u64,
}

struct Track {
    uuid: u64,
}

struct SpanInfo {
    name: String,
    track: u64,
    started: bool,
    flow_id: Option<u64>,
}

struct Writer {
    /// 批量写入，避免每个 trace 事件一次 write 系统调用。
    file: BufWriter<File>,
    first_packet: bool,
    known_tracks: HashSet<u64>,
    broken: bool,
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.file.flush();
    }
}

/// 写入 trace 文件的句柄；client 用它追加 server 流过来的原始 Perfetto
/// packet（`Trace.packet` 消息可直接拼接）。
#[derive(Clone)]
pub struct TraceHandle {
    writer: Arc<Mutex<Writer>>,
    base_ns: u64,
}

impl TraceHandle {
    /// 本 trace 的时间原点（UNIX epoch ns）。server 端用
    /// `client_base + clock_offset` 作为自己的时间原点，实现对齐。
    pub fn base_ns(&self) -> u64 {
        self.base_ns
    }

    /// 追加一段完整的 Perfetto `Trace` 消息（来自 server）。
    pub fn append_raw(&self, bytes: &[u8]) {
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if writer.broken {
            return;
        }
        if let Err(error) = writer.file.write_all(bytes) {
            eprintln!("litway-trace: 追加 server trace 失败: {error}");
            writer.broken = true;
        }
    }
}

impl PerfettoLayer {
    /// 创建/截断 trace 文件并返回 Layer。
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::with_handle(path).map(|(layer, _handle)| layer)
    }

    /// 创建 trace 文件，同时返回可用于追加远端 packet 的句柄。
    pub fn with_handle(path: impl AsRef<Path>) -> io::Result<(Self, TraceHandle)> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)?;
        let writer = Arc::new(Mutex::new(Writer {
            file: BufWriter::new(file),
            first_packet: true,
            known_tracks: HashSet::new(),
            broken: false,
        }));
        let base_ns = now_ns();
        let handle = TraceHandle {
            writer: writer.clone(),
            base_ns,
        };
        Ok((
            Self {
                writer,
                tracks: Mutex::new(HashMap::new()),
                spans: Mutex::new(HashMap::new()),
                next_uuid: AtomicU64::new(1),
                base_ns,
            },
            handle,
        ))
    }

    fn timestamp(&self) -> u64 {
        now_ns().saturating_sub(self.base_ns)
    }

    /// 当前线程的 track uuid；首次使用时写入 TrackDescriptor。
    fn track_for_current_thread(&self) -> u64 {
        let thread = std::thread::current();
        let id = thread.id();
        let mut tracks = self.tracks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(track) = tracks.get(&id) {
            return track.uuid;
        }
        let uuid = self.next_uuid.fetch_add(1, Ordering::Relaxed);
        let name = match thread.name() {
            Some(name) => format!("{name}#{uuid}"),
            None => format!("thread-{uuid}"),
        };
        tracks.insert(id, Track { uuid });
        drop(tracks);
        self.emit_track_descriptor(uuid, &name);
        uuid
    }

    fn emit_track_descriptor(&self, uuid: u64, name: &str) {
        self.emit(|writer| writer.track_descriptor(uuid, name));
    }

    fn emit_track_event(
        &self,
        timestamp: u64,
        track: u64,
        kind: u64,
        name: Option<&str>,
        flow_id: Option<u64>,
    ) {
        self.emit(|writer| writer.track_event(timestamp, track, kind, name, flow_id));
    }

    fn emit(&self, f: impl FnOnce(&mut Writer) -> io::Result<()>) {
        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        if writer.broken {
            return;
        }
        if let Err(error) = f(&mut writer) {
            // Layer 里不能再用 tracing 记录错误，否则递归。
            eprintln!("litway-trace: 写入失败，后续 trace 已停用: {error}");
            writer.broken = true;
        }
    }
}

impl<S> Layer<S> for PerfettoLayer
where
    S: Subscriber,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: Context<'_, S>) {
        let mut fields = FieldText::default();
        attrs.record(&mut fields);
        ensure_window_field(&mut fields.0);
        let flow_id = flow_id_from_fields(&fields.0);
        let mut name = attrs.metadata().name().to_owned();
        if !fields.0.is_empty() {
            name.push(' ');
            name.push_str(&fields.0);
        }
        let track = self.track_for_current_thread();
        self.spans.lock().unwrap_or_else(|e| e.into_inner()).insert(
            id.clone(),
            SpanInfo {
                name,
                track,
                started: false,
                flow_id,
            },
        );
    }

    fn on_enter(&self, id: &Id, _ctx: Context<'_, S>) {
        let mut spans = self.spans.lock().unwrap_or_else(|e| e.into_inner());
        let Some(info) = spans.get_mut(id) else {
            return;
        };
        if info.started {
            return;
        }
        info.started = true;
        let track = info.track;
        let name = info.name.clone();
        let flow_id = info.flow_id;
        drop(spans);
        // 只在首次 enter 时 begin；async span 反复 poll 不会产生重复 slice。
        self.emit_track_event(
            self.timestamp(),
            track,
            TYPE_SLICE_BEGIN,
            Some(&name),
            flow_id,
        );
    }

    fn on_close(&self, id: Id, _ctx: Context<'_, S>) {
        let info = self
            .spans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(info) = info
            && info.started
        {
            // end 不需要名字：Perfetto 按 track 的 slice 栈匹配最近一次 begin。
            self.emit_track_event(self.timestamp(), info.track, TYPE_SLICE_END, None, None);
        }
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let mut fields = FieldText::default();
        event.record(&mut fields);
        ensure_window_field(&mut fields.0);
        let flow_id = flow_id_from_fields(&fields.0);
        let mut name = event.metadata().name().to_owned();
        if !fields.0.is_empty() {
            name.push(' ');
            name.push_str(&fields.0);
        }
        let track = self.track_for_current_thread();
        self.emit_track_event(self.timestamp(), track, TYPE_INSTANT, Some(&name), flow_id);
    }
}

#[derive(Default)]
pub(crate) struct FieldText(pub(crate) String);

impl FieldText {
    pub(crate) fn push(&mut self, name: &str, value: impl std::fmt::Display) {
        if !self.0.is_empty() {
            self.0.push(' ');
        }
        self.0.push_str(name);
        self.0.push('=');
        self.0.push_str(&value.to_string());
    }
}

impl Visit for FieldText {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.push(field.name(), value);
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.push(field.name(), value);
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.push(field.name(), value);
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.push(field.name(), value);
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.push(field.name(), value);
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.push(field.name(), format_args!("{value:?}"));
    }
}

impl Writer {
    fn write_packet(
        &mut self,
        timestamp: Option<u64>,
        data_field: u32,
        payload: &[u8],
    ) -> io::Result<()> {
        let trace = encode_packet(1, &mut self.first_packet, timestamp, data_field, payload);
        self.file.write_all(&trace)
    }

    fn track_descriptor(&mut self, uuid: u64, name: &str) -> io::Result<()> {
        if !self.known_tracks.insert(uuid) {
            return Ok(());
        }
        let mut descriptor = Vec::new();
        put_varint_field(&mut descriptor, 1, uuid);
        put_str_field(&mut descriptor, 2, name);
        self.write_packet(None, 60, &descriptor)
    }

    fn track_event(
        &mut self,
        timestamp: u64,
        track: u64,
        kind: u64,
        name: Option<&str>,
        flow_id: Option<u64>,
    ) -> io::Result<()> {
        let event = encode_track_event(kind, track, name, flow_id);
        self.write_packet(Some(timestamp), 11, &event)
    }
}

pub(crate) fn encode_packet(
    sequence_id: u32,
    first_packet: &mut bool,
    timestamp: Option<u64>,
    data_field: u32,
    payload: &[u8],
) -> Vec<u8> {
    let mut packet = Vec::new();
    if let Some(timestamp) = timestamp {
        put_varint_field(&mut packet, 8, timestamp);
    }
    put_varint_field(&mut packet, 10, u64::from(sequence_id));
    put_bytes_field(&mut packet, data_field, payload);
    if *first_packet {
        // SEQ_INCREMENTAL_STATE_CLEARED：告知 Perfetto 这是序列首包。
        put_varint_field(&mut packet, 13, 1);
        *first_packet = false;
    }
    let mut trace = Vec::with_capacity(packet.len() + 8);
    put_bytes_field(&mut trace, 1, &packet);
    trace
}

pub(crate) fn encode_descriptor_packet(
    sequence_id: u32,
    first_packet: &mut bool,
    uuid: u64,
    name: &str,
) -> Vec<u8> {
    let mut descriptor = Vec::new();
    put_varint_field(&mut descriptor, 1, uuid);
    put_str_field(&mut descriptor, 2, name);
    encode_packet(sequence_id, first_packet, None, 60, &descriptor)
}

pub(crate) fn encode_track_event(
    kind: u64,
    track: u64,
    name: Option<&str>,
    flow_id: Option<u64>,
) -> Vec<u8> {
    let mut event = Vec::new();
    put_varint_field(&mut event, 9, kind);
    put_varint_field(&mut event, 11, track);
    put_str_field(&mut event, 22, "litway.trace");
    if let Some(name) = name {
        put_str_field(&mut event, 23, name);
    }
    if let Some(flow_id) = flow_id {
        put_fixed64_field(&mut event, 47, flow_id);
    }
    event
}

pub(crate) fn encode_event_packet(
    sequence_id: u32,
    first_packet: &mut bool,
    timestamp: u64,
    track: u64,
    kind: u64,
    name: Option<&str>,
    flow_id: Option<u64>,
) -> Vec<u8> {
    let event = encode_track_event(kind, track, name, flow_id);
    encode_packet(sequence_id, first_packet, Some(timestamp), 11, &event)
}

fn put_varint(buf: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        buf.push((value as u8) | 0x80);
        value >>= 7;
    }
    buf.push(value as u8);
}

fn put_varint_field(buf: &mut Vec<u8>, field: u32, value: u64) {
    put_varint(buf, u64::from(field) << 3);
    put_varint(buf, value);
}

fn put_bytes_field(buf: &mut Vec<u8>, field: u32, value: &[u8]) {
    put_varint(buf, (u64::from(field) << 3) | 2);
    put_varint(buf, value.len() as u64);
    buf.extend_from_slice(value);
}

fn put_fixed64_field(buf: &mut Vec<u8>, field: u32, value: u64) {
    put_varint(buf, (u64::from(field) << 3) | 1);
    buf.extend_from_slice(&value.to_le_bytes());
}

fn put_str_field(buf: &mut Vec<u8>, field: u32, value: &str) {
    put_bytes_field(buf, field, value.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("litway-trace-{}-{tag}.pftrace", std::process::id()))
    }

    #[derive(Debug, Default)]
    struct ParsedPacket {
        timestamp: Option<u64>,
        sequence_id: Option<u64>,
        sequence_flags: Option<u64>,
        event: Option<ParsedEvent>,
        descriptor: Option<ParsedDescriptor>,
    }

    #[derive(Debug)]
    struct ParsedEvent {
        kind: u64,
        track: u64,
        name: String,
        flow_ids: Vec<u64>,
    }

    #[derive(Debug)]
    struct ParsedDescriptor {
        uuid: u64,
        name: String,
    }

    #[test]
    fn exports_slices_and_instant_events() {
        use tracing_subscriber::filter::LevelFilter;
        use tracing_subscriber::layer::SubscriberExt;

        let path = temp_path("slices");
        let layer = PerfettoLayer::new(&path).expect("create trace");
        let subscriber = tracing_subscriber::registry().with(layer.with_filter(LevelFilter::TRACE));
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("encode_frame", window = 3);
            span.in_scope(|| tracing::info!(bytes = 64, "frame_written"));
        });

        let bytes = std::fs::read(&path).expect("read trace");
        let packets = parse_trace(&bytes);
        assert!(packets.len() >= 4, "packets: {packets:?}");
        for packet in &packets {
            if let Some(event) = &packet.event
                && !event.name.is_empty()
            {
                assert!(
                    event.name.contains("window="),
                    "trace event missing window field: {}",
                    event.name
                );
            }
        }

        assert!(packets.iter().any(|packet| {
            packet
                .descriptor
                .as_ref()
                .is_some_and(|descriptor| descriptor.uuid > 0 && !descriptor.name.is_empty())
        }));
        assert!(packets.iter().any(|packet| {
            packet.event.as_ref().is_some_and(|event| {
                event.kind == TYPE_SLICE_BEGIN && event.name.contains("encode_frame")
            })
        }));
        assert!(packets.iter().any(|packet| {
            packet
                .event
                .as_ref()
                .is_some_and(|event| event.kind == TYPE_SLICE_END)
        }));
        assert!(packets.iter().any(|packet| {
            packet.event.as_ref().is_some_and(|event| {
                event.kind == TYPE_INSTANT && event.name.contains("frame_written")
            })
        }));

        let first = &packets[0];
        assert_eq!(first.sequence_id, Some(1));
        assert_eq!(first.sequence_flags, Some(1), "首包应清空增量状态");

        let begin = packets
            .iter()
            .find_map(|packet| {
                packet
                    .event
                    .as_ref()
                    .filter(|event| event.kind == TYPE_SLICE_BEGIN)
            })
            .expect("begin event");
        let end = packets
            .iter()
            .find_map(|packet| {
                packet
                    .event
                    .as_ref()
                    .filter(|event| event.kind == TYPE_SLICE_END)
            })
            .expect("end event");
        assert_eq!(begin.track, end.track, "begin/end 必须在同一 track");

        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn truncates_existing_trace_file() {
        let path = temp_path("truncate");
        std::fs::write(&path, b"old-trace-bytes").expect("seed file");
        let _layer = PerfettoLayer::new(&path).expect("create trace");
        assert_eq!(std::fs::metadata(&path).expect("metadata").len(), 0);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn exports_flow_ids_from_window_and_serial() {
        use tracing_subscriber::filter::LevelFilter;
        use tracing_subscriber::layer::SubscriberExt;

        let path = temp_path("flow");
        let layer = PerfettoLayer::new(&path).expect("create trace");
        let subscriber = tracing_subscriber::registry().with(layer.with_filter(LevelFilter::TRACE));
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("server_encode", window = 3, serial = 7);
            span.in_scope(|| tracing::info!(window = 3, serial = 7, "app_publish"));
        });

        let packets = parse_trace(&std::fs::read(&path).expect("read trace"));
        let expected = (3u64 << 32) | 7;
        let begin = packets
            .iter()
            .find_map(|packet| {
                packet
                    .event
                    .as_ref()
                    .filter(|event| event.kind == TYPE_SLICE_BEGIN)
            })
            .expect("begin event");
        assert_eq!(begin.flow_ids, vec![expected]);
        let instant = packets
            .iter()
            .find_map(|packet| {
                packet
                    .event
                    .as_ref()
                    .filter(|event| event.kind == TYPE_INSTANT)
            })
            .expect("instant event");
        assert_eq!(instant.flow_ids, vec![expected]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn filter_keeps_explicit_trace_and_warnings_only() {
        use tracing_subscriber::filter::FilterFn;
        use tracing_subscriber::layer::SubscriberExt;

        let path = temp_path("filter");
        let layer = PerfettoLayer::new(&path).expect("create trace");
        let subscriber = tracing_subscriber::registry()
            .with(layer.with_filter(FilterFn::new(is_litway_target)));
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "litway.trace", "keep_trace_debug");
            tracing::debug!(target: "litway_client", "drop_client_debug");
            tracing::warn!(target: "litway_client", "keep_client_warn");
            tracing::warn!(target: "calloop", "drop_calloop_warn");
        });

        let text = String::from_utf8_lossy(&std::fs::read(&path).expect("read trace")).into_owned();
        assert!(text.contains("keep_trace_debug"));
        assert!(!text.contains("drop_client_debug"));
        assert!(text.contains("keep_client_warn"));
        assert!(!text.contains("drop_calloop_warn"));
        let _ = std::fs::remove_file(path);
    }

    fn parse_trace(bytes: &[u8]) -> Vec<ParsedPacket> {
        let mut packets = Vec::new();
        let mut pos = 0;
        while pos < bytes.len() {
            let (field, wire) = read_key(bytes, &mut pos).expect("packet key");
            if field == 1 && wire == 2 {
                let payload = read_len(bytes, &mut pos).expect("packet payload");
                packets.push(parse_packet(payload));
            } else {
                skip_value(bytes, &mut pos, wire).expect("skip field");
            }
        }
        packets
    }

    fn parse_packet(bytes: &[u8]) -> ParsedPacket {
        let mut packet = ParsedPacket::default();
        let mut pos = 0;
        while pos < bytes.len() {
            let (field, wire) = read_key(bytes, &mut pos).expect("packet field");
            match (field, wire) {
                (8, 0) => packet.timestamp = Some(read_varint(bytes, &mut pos).expect("timestamp")),
                (10, 0) => {
                    packet.sequence_id = Some(read_varint(bytes, &mut pos).expect("sequence id"))
                }
                (13, 0) => {
                    packet.sequence_flags =
                        Some(read_varint(bytes, &mut pos).expect("sequence flags"))
                }
                (11, 2) => {
                    let payload = read_len(bytes, &mut pos).expect("track event");
                    packet.event = Some(parse_event(payload));
                }
                (60, 2) => {
                    let payload = read_len(bytes, &mut pos).expect("track descriptor");
                    packet.descriptor = Some(parse_descriptor(payload));
                }
                (_, _) => skip_value(bytes, &mut pos, wire).expect("skip packet field"),
            }
        }
        packet
    }

    fn parse_event(bytes: &[u8]) -> ParsedEvent {
        let mut event = ParsedEvent {
            kind: 0,
            track: 0,
            name: String::new(),
            flow_ids: Vec::new(),
        };
        let mut pos = 0;
        while pos < bytes.len() {
            let (field, wire) = read_key(bytes, &mut pos).expect("event field");
            match (field, wire) {
                (9, 0) => event.kind = read_varint(bytes, &mut pos).expect("event type"),
                (11, 0) => event.track = read_varint(bytes, &mut pos).expect("event track"),
                (23, 2) => {
                    let value = read_len(bytes, &mut pos).expect("event name");
                    event.name = String::from_utf8_lossy(value).into_owned();
                }
                (47, 1) => {
                    let end = pos.checked_add(8).expect("flow id end");
                    let value = bytes.get(pos..end).expect("flow id bytes");
                    event.flow_ids.push(u64::from_le_bytes(
                        value.try_into().expect("flow id fixed64"),
                    ));
                    pos = end;
                }
                (_, _) => skip_value(bytes, &mut pos, wire).expect("skip event field"),
            }
        }
        event
    }

    fn parse_descriptor(bytes: &[u8]) -> ParsedDescriptor {
        let mut descriptor = ParsedDescriptor {
            uuid: 0,
            name: String::new(),
        };
        let mut pos = 0;
        while pos < bytes.len() {
            let (field, wire) = read_key(bytes, &mut pos).expect("descriptor field");
            match (field, wire) {
                (1, 0) => descriptor.uuid = read_varint(bytes, &mut pos).expect("uuid"),
                (2, 2) => {
                    let value = read_len(bytes, &mut pos).expect("descriptor name");
                    descriptor.name = String::from_utf8_lossy(value).into_owned();
                }
                (_, _) => skip_value(bytes, &mut pos, wire).expect("skip descriptor field"),
            }
        }
        descriptor
    }

    fn read_key(bytes: &[u8], pos: &mut usize) -> Option<(u32, u8)> {
        let key = read_varint(bytes, pos)?;
        Some(((key >> 3) as u32, (key & 0x7) as u8))
    }

    fn read_varint(bytes: &[u8], pos: &mut usize) -> Option<u64> {
        let mut value = 0u64;
        let mut shift = 0;
        loop {
            let byte = *bytes.get(*pos)?;
            *pos += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }

    fn read_len<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
        let len = read_varint(bytes, pos)? as usize;
        let end = pos.checked_add(len)?;
        let slice = bytes.get(*pos..end)?;
        *pos = end;
        Some(slice)
    }

    fn skip_value(bytes: &[u8], pos: &mut usize, wire: u8) -> Option<()> {
        match wire {
            0 => {
                read_varint(bytes, pos)?;
            }
            1 => *pos = pos.checked_add(8)?,
            2 => {
                let len = read_varint(bytes, pos)? as usize;
                *pos = pos.checked_add(len)?;
            }
            5 => *pos = pos.checked_add(4)?,
            _ => return None,
        }
        if *pos > bytes.len() {
            return None;
        }
        Some(())
    }
}
