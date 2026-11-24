//! server → client 的 Perfetto packet 流。
//!
//! 与文件 Layer 共用 protobuf 编码，但不在 server 落盘：事件先按 16ms /
//! 16KiB 聚合成完整的 `Trace` 消息，通过回调交给 server 的网络 writer。
//! client 把收到的字节直接追加到自己的 `.pftrace` 文件即可。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use tracing::span::{Attributes, Id};
use tracing::{Event, Subscriber};
use tracing_subscriber::Layer;
use tracing_subscriber::layer::Context;

use crate::{
    FieldText, PIPELINE_TARGET, TYPE_INSTANT, TYPE_SLICE_BEGIN, TYPE_SLICE_END,
    encode_descriptor_packet, encode_event_packet, flow_from_fields, now_ns, pipeline_event_name,
    pipeline_ids, pipeline_track,
};

const BATCH_BYTES: usize = 16 * 1024;
const BATCH_INTERVAL: Duration = Duration::from_millis(16);

type Sink = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// server 端动态启停的 tracing Layer。
pub struct TraceStreamLayer {
    inner: Arc<Inner>,
}

/// 控制 trace 流并接收状态的句柄；可跨线程 clone。
#[derive(Clone)]
pub struct TraceStreamHandle {
    inner: Arc<Inner>,
}

struct Inner {
    enabled: AtomicBool,
    base_ns: AtomicU64,
    owner: Mutex<Option<u64>>,
    sink: Mutex<Option<Sink>>,
    state: Mutex<State>,
    sequence_id: u32,
    uuid_base: u64,
    prefix: String,
}

struct State {
    first_packet: bool,
    tracks: HashMap<ThreadId, Track>,
    known_tracks: HashSet<u64>,
    spans: HashMap<Id, SpanInfo>,
    next_track: u64,
    batch: Vec<u8>,
    last_flush: Instant,
    broken: bool,
}

struct Track {
    uuid: u64,
}

struct SpanInfo {
    name: String,
    track: u64,
    started: bool,
    flow: Option<u64>,
}

impl TraceStreamLayer {
    /// `sequence_id` 必须与 client 自己的 trace 区分开；`uuid_base` 避免
    /// 与 client 的 track uuid 冲突；`prefix` 加在 server track 名称前。
    pub fn new(
        sequence_id: u32,
        uuid_base: u64,
        prefix: impl Into<String>,
    ) -> (Self, TraceStreamHandle) {
        let inner = Arc::new(Inner {
            enabled: AtomicBool::new(false),
            base_ns: AtomicU64::new(0),
            owner: Mutex::new(None),
            sink: Mutex::new(None),
            state: Mutex::new(State {
                first_packet: true,
                tracks: HashMap::new(),
                known_tracks: HashSet::new(),
                spans: HashMap::new(),
                next_track: uuid_base,
                batch: Vec::new(),
                last_flush: Instant::now(),
                broken: false,
            }),
            sequence_id,
            uuid_base,
            prefix: prefix.into(),
        });
        (
            Self {
                inner: inner.clone(),
            },
            TraceStreamHandle { inner },
        )
    }
}

impl TraceStreamHandle {
    pub fn is_enabled(&self) -> bool {
        self.inner.enabled.load(Ordering::Acquire)
    }

    /// 当前 trace 接收连接是否是 `owner`。
    pub fn is_owner(&self, owner: u64) -> bool {
        *self.inner.owner.lock().unwrap_or_else(|e| e.into_inner()) == Some(owner)
    }

    /// 开始向 `sink` 输出；`base_ns` 是 server 时钟上的 trace 时间原点
    /// （client 会传 `client_base_ns + clock_offset`）。
    pub fn start(&self, owner: u64, base_ns: u64, sink: Sink) {
        {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.first_packet = true;
            state.tracks.clear();
            state.known_tracks.clear();
            state.spans.clear();
            state.next_track = self.inner.uuid_base;
            state.batch.clear();
            state.last_flush = Instant::now();
            state.broken = false;
        }
        *self.inner.sink.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
        self.inner.base_ns.store(base_ns, Ordering::Release);
        *self.inner.owner.lock().unwrap_or_else(|e| e.into_inner()) = Some(owner);
        self.inner.enabled.store(true, Ordering::Release);
    }

    /// 只有当前 owner 能停止，避免断开的旁观连接关掉别人的 trace。
    pub fn stop_if_owner(&self, owner: u64) {
        let mut guard = self.inner.owner.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != Some(owner) {
            return;
        }
        *guard = None;
        self.inner.enabled.store(false, Ordering::Release);
        let batch = {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut state.batch)
        };
        let sink = self
            .inner
            .sink
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(sink) = sink
            && !batch.is_empty()
        {
            sink(batch);
        }
    }
}

impl Inner {
    fn timestamp(&self) -> u64 {
        now_ns().saturating_sub(self.base_ns.load(Ordering::Acquire))
    }

    fn track_for_current_thread(&self) -> u64 {
        let thread = std::thread::current();
        let id = thread.id();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(track) = state.tracks.get(&id) {
            return track.uuid;
        }
        let uuid = state.next_track;
        state.next_track = state.next_track.wrapping_add(1).max(self.uuid_base);
        let name = match thread.name() {
            Some(name) => format!("{}{}#{uuid}", self.prefix, name),
            None => format!("{}thread-{uuid}", self.prefix),
        };
        state.tracks.insert(id, Track { uuid });
        if state.known_tracks.insert(uuid) {
            let packet =
                encode_descriptor_packet(self.sequence_id, &mut state.first_packet, uuid, &name);
            state.batch.extend_from_slice(&packet);
        }
        let batch = take_batch(&mut state);
        drop(state);
        if let Some(batch) = batch {
            self.send(batch);
        }
        uuid
    }

    fn emit_event(
        &self,
        timestamp: u64,
        track: u64,
        kind: u64,
        name: Option<&str>,
        flow: Option<u64>,
    ) {
        let batch = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.broken {
                return;
            }
            let packet = encode_event_packet(
                self.sequence_id,
                &mut state.first_packet,
                timestamp,
                track,
                kind,
                name,
                flow,
            );
            state.batch.extend_from_slice(&packet);
            take_batch(&mut state)
        };
        if let Some(batch) = batch {
            self.send(batch);
        }
    }

    fn emit_pipeline(&self, fields: &str) {
        let Some((session, app, window)) = pipeline_ids(fields) else {
            return;
        };
        let Some(name) = pipeline_event_name(fields) else {
            return;
        };
        let (uuid, track_name) = pipeline_track(session, app, window);
        let batch = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.broken {
                return;
            }
            if state.known_tracks.insert(uuid) {
                let descriptor = encode_descriptor_packet(
                    self.sequence_id,
                    &mut state.first_packet,
                    uuid,
                    &track_name,
                );
                state.batch.extend_from_slice(&descriptor);
            }
            let packet = encode_event_packet(
                self.sequence_id,
                &mut state.first_packet,
                self.timestamp(),
                uuid,
                TYPE_INSTANT,
                Some(&name),
                flow_from_fields(fields),
            );
            state.batch.extend_from_slice(&packet);
            take_batch(&mut state)
        };
        if let Some(batch) = batch {
            self.send(batch);
        }
    }

    fn send(&self, batch: Vec<u8>) {
        let sink = self.sink.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(sink) = sink {
            sink(batch);
        }
    }
}

fn take_batch(state: &mut State) -> Option<Vec<u8>> {
    if state.batch.len() < BATCH_BYTES && state.last_flush.elapsed() < BATCH_INTERVAL {
        return None;
    }
    state.last_flush = Instant::now();
    Some(std::mem::take(&mut state.batch))
}

impl<S> Layer<S> for TraceStreamLayer
where
    S: Subscriber,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, _ctx: Context<'_, S>) {
        if !self.inner.enabled.load(Ordering::Acquire) {
            return;
        }
        let mut fields = FieldText::default();
        attrs.record(&mut fields);
        let mut name = attrs.metadata().name().to_owned();
        if !fields.0.is_empty() {
            name.push(' ');
            name.push_str(&fields.0);
        }
        let track = self.inner.track_for_current_thread();
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spans
            .insert(
                id.clone(),
                SpanInfo {
                    name,
                    track,
                    started: false,
                    flow: flow_from_fields(&fields.0),
                },
            );
    }

    fn on_enter(&self, id: &Id, _ctx: Context<'_, S>) {
        if !self.inner.enabled.load(Ordering::Acquire) {
            return;
        }
        let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(info) = state.spans.get_mut(id) else {
            return;
        };
        if info.started {
            return;
        }
        info.started = true;
        let track = info.track;
        let name = info.name.clone();
        let flow = info.flow;
        drop(state);
        self.inner.emit_event(
            self.inner.timestamp(),
            track,
            TYPE_SLICE_BEGIN,
            Some(&name),
            flow,
        );
    }

    fn on_close(&self, id: Id, _ctx: Context<'_, S>) {
        if !self.inner.enabled.load(Ordering::Acquire) {
            return;
        }
        let info = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .spans
            .remove(&id);
        if let Some(info) = info
            && info.started
        {
            self.inner.emit_event(
                self.inner.timestamp(),
                info.track,
                TYPE_SLICE_END,
                None,
                None,
            );
        }
    }

    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if !self.inner.enabled.load(Ordering::Acquire) {
            return;
        }
        let mut fields = FieldText::default();
        event.record(&mut fields);
        if event.metadata().target() == PIPELINE_TARGET {
            self.inner.emit_pipeline(&fields.0);
            return;
        }
        let mut name = event.metadata().name().to_owned();
        if !fields.0.is_empty() {
            name.push(' ');
            name.push_str(&fields.0);
        }
        let track = self.inner.track_for_current_thread();
        let flow = flow_from_fields(&name);
        self.inner.emit_event(
            self.inner.timestamp(),
            track,
            TYPE_INSTANT,
            Some(&name),
            flow,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::filter::LevelFilter;
    use tracing_subscriber::layer::SubscriberExt;

    #[test]
    fn streams_events_only_after_start() {
        let (layer, handle) = TraceStreamLayer::new(2, 1u64 << 32, "server/");
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let sink_bytes = bytes.clone();
        let sink: Sink = Arc::new(move |data| {
            sink_bytes
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend_from_slice(&data);
        });
        handle.start(7, crate::now_ns(), sink);
        assert!(handle.is_enabled());

        let subscriber = tracing_subscriber::registry().with(layer.with_filter(LevelFilter::TRACE));
        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("stream_span", window = 1);
            span.in_scope(|| tracing::info!(bytes = 42, "stream_event"));
            tracing::trace!(
                target: crate::PIPELINE_TARGET,
                stage = "app_publish",
                client = 1,
                session = 1,
                app = 2,
                window = 3,
                serial = 4,
            );
        });
        handle.stop_if_owner(8);
        assert!(handle.is_enabled(), "non-owner must not stop the stream");
        handle.stop_if_owner(7);
        assert!(!handle.is_enabled());

        let data = bytes.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert!(!data.is_empty(), "server trace packets should be produced");
        let text = String::from_utf8_lossy(&data);
        assert!(text.contains("server/"), "track name should be namespaced");
        assert!(text.contains("stream_span"), "span name missing");
        assert!(text.contains("stream_event"), "event name missing");
        assert!(
            text.contains("pipeline/client1/session1/app2/window3"),
            "pipeline track missing"
        );
        assert!(text.contains("app_publish"), "pipeline event missing");
    }
}
