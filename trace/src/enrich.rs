//! 原始 trace 的离线 enrichment。
//!
//! 保留输入中的 Global Trace Events 原样，再追加一组 Android Perfetto
//! 风格的层级 track：
//!
//! ```text
//! app {app}
//!   session {session}
//!     window {window}
//!       app -> server
//!       server encode
//!       server send
//!       network
//!       client decode
//!       client render
//! ```
//!
//! 每个 stage track 上是该窗口逐帧的 slice；slice 带原始 frame flow id，
//! 因此可以和 Global Trace Events 里的 `frame published`、`tcp_write_frame`
//! 等点互相跳转。`network` slice 的起点/终点来自 server `tcp_write_frame`
//! 结束和 client `frame received`。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::Path;

use crate::{
    TYPE_INSTANT, TYPE_SLICE_BEGIN, TYPE_SLICE_END, encode_descriptor_packet_with_parent,
    encode_event_packet, field_value, flow_from_fields,
};

const ENRICH_SEQUENCE: u32 = 100;
const TAG_APP: u64 = 1;
const TAG_SESSION: u64 = 2;
const TAG_WINDOW: u64 = 3;
const TAG_STAGE: u64 = 4;

const STAGES: [(u64, &str); 6] = [
    (1, "app -> server"),
    (2, "server encode"),
    (3, "server send"),
    (4, "network"),
    (5, "client decode"),
    (6, "client render"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct FrameKey {
    session: u64,
    app: u64,
    window: u64,
    serial: u64,
}

#[derive(Default)]
struct FrameStages {
    flow: Option<u64>,
    publish: Option<u64>,
    encode: Option<(u64, u64)>,
    send: Option<(u64, u64)>,
    recv: Option<u64>,
    decode: Option<(u64, u64)>,
    render: Option<(u64, u64)>,
}

struct OpenSpan {
    name: String,
    start: u64,
    flow: Option<u64>,
}

#[derive(Default)]
struct Parsed {
    events: Vec<(u64, Vec<u8>)>,
    descriptors: Vec<Descriptor>,
}

#[allow(dead_code)] // 生产路径只写 descriptor，测试里读回来验证层级
struct Descriptor {
    uuid: u64,
    name: String,
    parent: Option<u64>,
}

/// 读取原始 `.pftrace`，输出 `input + 派生层级 track` 的新 trace。
pub fn enrich_file(input: impl AsRef<Path>, output: impl AsRef<Path>) -> io::Result<()> {
    let bytes = fs::read(input)?;
    let frames = parse_frames(&bytes);
    let mut out = bytes.clone();
    let mut first_packet = true;

    let mut apps = BTreeSet::new();
    let mut sessions = BTreeSet::new();
    let mut windows = BTreeSet::new();
    for key in frames.keys() {
        apps.insert(key.app);
        sessions.insert((key.app, key.session));
        windows.insert((key.app, key.session, key.window));
    }

    for app in &apps {
        let uuid = track_uuid(TAG_APP, &[*app]);
        out.extend_from_slice(&encode_descriptor(
            uuid,
            &format!("app {app}"),
            None,
            &mut first_packet,
        ));
    }
    for (app, session) in &sessions {
        let uuid = track_uuid(TAG_SESSION, &[*app, *session]);
        let parent = track_uuid(TAG_APP, &[*app]);
        out.extend_from_slice(&encode_descriptor(
            uuid,
            &format!("session {session}"),
            Some(parent),
            &mut first_packet,
        ));
    }
    for (app, session, window) in &windows {
        let uuid = track_uuid(TAG_WINDOW, &[*app, *session, *window]);
        let parent = track_uuid(TAG_SESSION, &[*app, *session]);
        out.extend_from_slice(&encode_descriptor(
            uuid,
            &format!("window {window}"),
            Some(parent),
            &mut first_packet,
        ));
        for (stage, name) in STAGES {
            let uuid = stage_uuid(*app, *session, *window, stage);
            out.extend_from_slice(&encode_descriptor(
                uuid,
                name,
                Some(track_uuid(TAG_WINDOW, &[*app, *session, *window])),
                &mut first_packet,
            ));
        }
    }

    let mut slices = Vec::new();
    for (key, frame) in &frames {
        let flow = frame.flow.or_else(|| frame_flow(key));
        let app_start = frame.publish;
        let app_end = frame
            .encode
            .map(|(start, _)| start)
            .or_else(|| frame.send.map(|(start, _)| start));
        if let (Some(start), Some(end)) = (app_start, app_end)
            && end >= start
        {
            slices.push((start, key, 1, format!("frame {}", key.serial), end, flow));
        }
        if let Some((start, end)) = frame.encode
            && end >= start
        {
            slices.push((start, key, 2, format!("frame {}", key.serial), end, flow));
        }
        if let Some((start, end)) = frame.send
            && end >= start
        {
            slices.push((start, key, 3, format!("frame {}", key.serial), end, flow));
        }
        if let (Some((_, send_end)), Some(recv)) = (frame.send, frame.recv)
            && recv >= send_end
        {
            let duration_us = (recv - send_end) / 1000;
            slices.push((
                send_end,
                key,
                4,
                format!("net_s2c frame {} duration_us={duration_us}", key.serial),
                recv,
                flow,
            ));
        }
        if let Some((start, end)) = frame.decode
            && end >= start
        {
            slices.push((start, key, 5, format!("frame {}", key.serial), end, flow));
        }
        if let Some((start, end)) = frame.render
            && end >= start
        {
            slices.push((start, key, 6, format!("frame {}", key.serial), end, flow));
        }
    }
    slices.sort_by_key(|(start, ..)| *start);
    for (start, key, stage, name, end, flow) in slices {
        let track = stage_uuid(key.app, key.session, key.window, stage);
        let begin = encode_event_packet(
            ENRICH_SEQUENCE,
            &mut first_packet,
            start,
            track,
            TYPE_SLICE_BEGIN,
            Some(&name),
            flow,
        );
        out.extend_from_slice(&begin);
        let end = encode_event_packet(
            ENRICH_SEQUENCE,
            &mut first_packet,
            end,
            track,
            TYPE_SLICE_END,
            None,
            None,
        );
        out.extend_from_slice(&end);
    }

    fs::write(output, out)
}

fn encode_descriptor(
    uuid: u64,
    name: &str,
    parent: Option<u64>,
    first_packet: &mut bool,
) -> Vec<u8> {
    encode_descriptor_packet_with_parent(ENRICH_SEQUENCE, first_packet, uuid, name, parent)
}

fn stage_uuid(app: u64, session: u64, window: u64, stage: u64) -> u64 {
    track_uuid(TAG_STAGE, &[app, session, window, stage])
}

fn track_uuid(tag: u64, parts: &[u64]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    hash ^= tag;
    hash = hash.wrapping_mul(0x1000_0000_01b3);
    for part in parts {
        hash ^= *part;
        hash = hash.wrapping_mul(0x1000_0000_01b3);
    }
    (tag << 60) | (hash & ((1u64 << 60) - 1))
}

fn frame_flow(key: &FrameKey) -> Option<u64> {
    Some(
        ((key.session & 0xffff) << 48)
            | ((key.window & 0xffff) << 32)
            | (key.serial & 0xffff_ffff)
            | 1,
    )
}

fn parse_frames(bytes: &[u8]) -> BTreeMap<FrameKey, FrameStages> {
    let parsed = parse_packets(bytes);
    let mut frames: BTreeMap<FrameKey, FrameStages> = BTreeMap::new();
    let mut stacks: HashMap<u64, Vec<OpenSpan>> = HashMap::new();

    for (timestamp, payload) in &parsed.events {
        let mut kind = 0u64;
        let mut track = 0u64;
        let mut name = None;
        let mut flow = None;
        for field in fields(payload) {
            match (field.number, field.wire) {
                (9, 0) => kind = field.varint,
                (11, 0) => track = field.varint,
                (23, 2) => name = Some(String::from_utf8_lossy(field.bytes).into_owned()),
                (47, 1) => {
                    if let Ok(bytes) = field.bytes.try_into() {
                        flow = Some(u64::from_le_bytes(bytes));
                    }
                }
                _ => {}
            }
        }
        match kind {
            TYPE_SLICE_BEGIN => {
                if let Some(name) = name {
                    stacks.entry(track).or_default().push(OpenSpan {
                        flow: flow.or_else(|| flow_from_fields(&name)),
                        name,
                        start: *timestamp,
                    });
                }
            }
            TYPE_SLICE_END => {
                let Some(span) = stacks.get_mut(&track).and_then(Vec::pop) else {
                    continue;
                };
                let Some(key) = key_from_name(&span.name) else {
                    continue;
                };
                let frame = frames.entry(key).or_default();
                frame.flow = frame.flow.or(span.flow);
                let span_range = (span.start, *timestamp);
                if span.name.contains("h264_encode")
                    || span.name.contains("vulkan_encode")
                    || span.name.contains("vaapi_encode")
                {
                    frame.encode.get_or_insert(span_range);
                } else if span.name.contains("tcp_write_frame") {
                    frame.send.get_or_insert(span_range);
                } else if span.name.contains("h264_decode") {
                    frame.decode.get_or_insert(span_range);
                } else if span.name.contains("frame_image") {
                    frame.render.get_or_insert(span_range);
                }
            }
            TYPE_INSTANT => {
                let Some(name) = name else {
                    continue;
                };
                let Some(key) = key_from_name(&name) else {
                    continue;
                };
                let frame = frames.entry(key).or_default();
                frame.flow = frame.flow.or(flow).or_else(|| flow_from_fields(&name));
                if name.contains("frame published") {
                    frame.publish.get_or_insert(*timestamp);
                } else if name.contains("frame received") {
                    frame.recv.get_or_insert(*timestamp);
                }
            }
            _ => {}
        }
    }
    frames.retain(|_, frame| {
        frame.publish.is_some()
            || frame.recv.is_some()
            || frame.encode.is_some()
            || frame.send.is_some()
            || frame.decode.is_some()
            || frame.render.is_some()
    });
    frames
}

fn key_from_name(name: &str) -> Option<FrameKey> {
    let session = field_value(name, "session")
        .or_else(|| field_value(name, "client"))?
        .parse()
        .ok()?;
    let app = field_value(name, "app")?.parse().ok()?;
    let window = field_value(name, "window")?.parse().ok()?;
    let serial = field_value(name, "serial")?.parse().ok()?;
    Some(FrameKey {
        session,
        app,
        window,
        serial,
    })
}

struct Field<'a> {
    number: u32,
    wire: u8,
    varint: u64,
    bytes: &'a [u8],
}

fn fields(mut buf: &[u8]) -> Vec<Field<'_>> {
    let mut result = Vec::new();
    while !buf.is_empty() {
        let Some((key, rest)) = read_varint(buf) else {
            break;
        };
        buf = rest;
        let number = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        let mut field = Field {
            number,
            wire,
            varint: 0,
            bytes: &[],
        };
        match wire {
            0 => {
                let Some((value, rest)) = read_varint(buf) else {
                    break;
                };
                field.varint = value;
                buf = rest;
            }
            1 => {
                if buf.len() < 8 {
                    break;
                }
                field.bytes = &buf[..8];
                buf = &buf[8..];
            }
            2 => {
                let Some((len, rest)) = read_varint(buf) else {
                    break;
                };
                let len = len as usize;
                if rest.len() < len {
                    break;
                }
                field.bytes = &rest[..len];
                buf = &rest[len..];
            }
            5 => {
                if buf.len() < 4 {
                    break;
                }
                field.bytes = &buf[..4];
                buf = &buf[4..];
            }
            _ => break,
        }
        result.push(field);
    }
    result
}

fn read_varint(buf: &[u8]) -> Option<(u64, &[u8])> {
    let mut value = 0u64;
    let mut shift = 0;
    for (index, byte) in buf.iter().enumerate() {
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some((value, &buf[index + 1..]));
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

fn parse_packets(bytes: &[u8]) -> Parsed {
    let mut parsed = Parsed::default();
    let mut buf = bytes;
    while !buf.is_empty() {
        let Some((key, rest)) = read_varint(buf) else {
            break;
        };
        let field = (key >> 3) as u32;
        let wire = (key & 7) as u8;
        match wire {
            0 => {
                let Some((_, next)) = read_varint(rest) else {
                    break;
                };
                buf = next;
            }
            1 => {
                if rest.len() < 8 {
                    break;
                }
                buf = &rest[8..];
            }
            2 => {
                let Some((len, next)) = read_varint(rest) else {
                    break;
                };
                let len = len as usize;
                if next.len() < len {
                    break;
                }
                let payload = &next[..len];
                buf = &next[len..];
                if field != 1 {
                    continue;
                }
                parse_trace_packet(payload, &mut parsed);
            }
            5 => {
                if rest.len() < 4 {
                    break;
                }
                buf = &rest[4..];
            }
            _ => break,
        }
    }
    parsed
}

fn parse_trace_packet(payload: &[u8], parsed: &mut Parsed) {
    let mut timestamp = None;
    for field in fields(payload) {
        if field.number == 8 && field.wire == 0 {
            timestamp = Some(field.varint);
        } else if field.number == 11 && field.wire == 2 {
            parsed
                .events
                .push((timestamp.unwrap_or(0), field.bytes.to_vec()));
        } else if field.number == 60 && field.wire == 2 {
            let mut uuid = 0;
            let mut name = String::new();
            let mut parent = None;
            for desc in fields(field.bytes) {
                match (desc.number, desc.wire) {
                    (1, 0) => uuid = desc.varint,
                    (2, 2) => name = String::from_utf8_lossy(desc.bytes).into_owned(),
                    (5, 0) => parent = Some(desc.varint),
                    _ => {}
                }
            }
            parsed.descriptors.push(Descriptor { uuid, name, parent });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(
        first: &mut bool,
        ts: u64,
        track: u64,
        kind: u64,
        name: Option<&str>,
        flow: Option<u64>,
    ) -> Vec<u8> {
        encode_event_packet(1, first, ts, track, kind, name, flow)
    }

    fn name(message: &str, serial: u64) -> String {
        format!("event message={message} client=1 session=1 app=2 window=3 serial={serial}")
    }

    #[test]
    fn adds_hierarchical_app_timeline() {
        let mut first = true;
        let flow = frame_flow(&FrameKey {
            session: 1,
            app: 2,
            window: 3,
            serial: 4,
        });
        let mut input = Vec::new();
        input.extend(packet(
            &mut first,
            100000,
            1,
            TYPE_INSTANT,
            Some(&name("frame published", 4)),
            flow,
        ));
        let span = |span: &str| format!("{span} client=1 session=1 app=2 window=3 serial=4");
        input.extend(packet(
            &mut first,
            110000,
            2,
            TYPE_SLICE_BEGIN,
            Some(&span("h264_encode")),
            flow,
        ));
        input.extend(packet(&mut first, 130000, 2, TYPE_SLICE_END, None, None));
        input.extend(packet(
            &mut first,
            140000,
            3,
            TYPE_SLICE_BEGIN,
            Some(&span("tcp_write_frame")),
            flow,
        ));
        input.extend(packet(&mut first, 150000, 3, TYPE_SLICE_END, None, None));
        input.extend(packet(
            &mut first,
            160000,
            1,
            TYPE_INSTANT,
            Some(&name("frame received", 4)),
            flow,
        ));
        input.extend(packet(
            &mut first,
            170000,
            4,
            TYPE_SLICE_BEGIN,
            Some(&span("h264_decode")),
            flow,
        ));
        input.extend(packet(&mut first, 190000, 4, TYPE_SLICE_END, None, None));
        input.extend(packet(
            &mut first,
            200000,
            5,
            TYPE_SLICE_BEGIN,
            Some(&span("frame_image")),
            flow,
        ));
        input.extend(packet(&mut first, 210000, 5, TYPE_SLICE_END, None, None));

        let path =
            std::env::temp_dir().join(format!("litway-enrich-{}.pftrace", std::process::id()));
        let out =
            std::env::temp_dir().join(format!("litway-enrich-out-{}.pftrace", std::process::id()));
        fs::write(&path, &input).unwrap();
        enrich_file(&path, &out).unwrap();
        let bytes = fs::read(&out).unwrap();
        assert!(bytes.len() > input.len());
        let parsed = parse_packets(&bytes);

        let mut names = Vec::new();
        for (_, payload) in &parsed.events {
            for field in fields(payload) {
                if field.number == 23 && field.wire == 2 {
                    names.push(String::from_utf8_lossy(field.bytes).into_owned());
                }
            }
        }
        let net = names
            .iter()
            .find(|name| name.starts_with("net_s2c frame 4"))
            .expect("network slice");
        assert!(net.contains("duration_us=10"), "{net}");

        for expected in ["app 2", "session 1", "window 3", "network"] {
            let descriptor = parsed
                .descriptors
                .iter()
                .find(|descriptor| descriptor.name == expected)
                .unwrap_or_else(|| panic!("missing descriptor {expected}"));
            if expected == "app 2" {
                assert!(descriptor.parent.is_none());
            } else {
                assert!(
                    descriptor.parent.is_some(),
                    "{expected} should have a parent"
                );
            }
            assert_ne!(descriptor.uuid, 0);
        }
        let app = parsed
            .descriptors
            .iter()
            .find(|d| d.name == "app 2")
            .unwrap();
        let session = parsed
            .descriptors
            .iter()
            .find(|d| d.name == "session 1")
            .unwrap();
        let window = parsed
            .descriptors
            .iter()
            .find(|d| d.name == "window 3")
            .unwrap();
        let network = parsed
            .descriptors
            .iter()
            .find(|d| d.name == "network")
            .unwrap();
        assert_eq!(session.parent, Some(app.uuid));
        assert_eq!(window.parent, Some(session.uuid));
        assert_eq!(network.parent, Some(window.uuid));

        let _ = fs::remove_file(path);
        let _ = fs::remove_file(out);
    }
}
