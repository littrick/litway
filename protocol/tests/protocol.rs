use litway_protocol::codec::{
    self, CodecError, KIND_AUDIO, KIND_FRAME, KIND_STDIO, MAX_FRAME_BYTES, MAX_STDIO_CHUNK,
    STDIO_STDERR, STDIO_STDIN, decode_control, read_framed, split_audio, split_frame, split_stdio,
    validate_frame_meta, write_audio, write_control, write_frame, write_framed, write_stdio,
};
use litway_protocol::*;
use tokio::io::{AsyncWriteExt, duplex};

fn client_msgs() -> Vec<ClientMsg> {
    vec![
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: Some("secret".into()),
            encode: None,
            width: None,
            height: None,
            fps: None,
        },
        ClientMsg::Configure {
            app: 1,
            width: 1280,
            height: 720,
            fps: 30,
        },
        ClientMsg::Launch {
            command: vec!["/bin/demo".into(), "--mode".into(), "blocks".into()],
            tty: Some(TerminalSize {
                rows: 40,
                cols: 120,
            }),
            term: Some("xterm-256color".into()),
        },
        ClientMsg::TerminalResize {
            rows: 50,
            cols: 132,
        },
        ClientMsg::PointerMotion {
            window: 1,
            x: 12.5,
            y: 34.0,
        },
        ClientMsg::PointerButton {
            window: 1,
            x: 12.5,
            y: 34.0,
            button: 0x110,
            pressed: true,
        },
        ClientMsg::ConfigureWindow {
            window: 1,
            width: 640,
            height: 480,
            fps: 15,
        },
        ClientMsg::WindowResize {
            window: 1,
            width: 800,
            height: 600,
        },
        ClientMsg::WindowAction {
            window: 1,
            maximized: true,
            fullscreen: false,
            minimized: false,
        },
        ClientMsg::SessionLatency {
            session: 1,
            rtt_us: 1234,
        },
        ClientMsg::SessionFps { fps: 24 },
        ClientMsg::PointerAxis {
            window: 1,
            axis: 0,
            value: -15.0,
        },
        ClientMsg::CloseWindow { window: 1 },
        ClientMsg::ListApps,
        ClientMsg::GetTraffic,
        ClientMsg::SetAudio {
            enabled: true,
            opus: true,
        },
        ClientMsg::Ping {
            nonce: 42,
            client_ns: 1_700_000_000_000_000_000,
        },
        ClientMsg::TraceStart {
            server_base_ns: 1_700_000_000_123_456_789,
        },
        ClientMsg::TraceStop,
    ]
}

fn server_msgs() -> Vec<ServerMsg> {
    vec![
        ServerMsg::Welcome {
            version: PROTOCOL_VERSION,
        },
        ServerMsg::LaunchAccepted { session: 1 },
        ServerMsg::LaunchExited {
            session: 1,
            code: Some(0),
        },
        ServerMsg::AppOpened { app: 1 },
        ServerMsg::AppMeta {
            app: 1,
            app_id: Some("demo".into()),
            title: Some("Demo".into()),
        },
        ServerMsg::AppConfig {
            app: 1,
            width: 1280,
            height: 720,
            fps: 30,
        },
        ServerMsg::AppClosed { app: 1 },
        ServerMsg::WindowMinimize { window: 1 },
        ServerMsg::WindowMaximize {
            window: 1,
            maximized: true,
        },
        ServerMsg::WindowMove { window: 1 },
        ServerMsg::Apps {
            apps: vec![AppSummary {
                app: 1,
                app_id: Some("demo".into()),
                title: Some("Demo".into()),
                width: 1280,
                height: 720,
                fps: 30,
                has_frame: true,
                last_serial: 7,
            }],
        },
        ServerMsg::Traffic {
            traffic: Traffic {
                app_to_server: 1,
                server_to_app: 2,
                client_to_server: 3,
                server_to_client: 4,
                app_to_server_bps: 10,
                server_to_app_bps: 20,
                client_to_server_bps: 30,
                server_to_client_bps: 40,
            },
        },
        ServerMsg::Metrics {
            metrics: Metrics::default(),
        },
        ServerMsg::Error {
            code: ErrorCode::BadMessage,
            message: "bad".into(),
        },
        ServerMsg::Pong {
            nonce: 42,
            client_ns: 1_700_000_000_000_000_000,
            server_recv_ns: 1_700_000_000_000_500_000,
            server_send_ns: 1_700_000_000_000_600_000,
        },
        ServerMsg::TraceChunk {
            data: vec![1, 2, 3, 4],
        },
        ServerMsg::FrameSent {
            window: 1,
            serial: 2,
            server_ns: 1_700_000_000_000_000_000,
        },
    ]
}

fn frame_meta(width: u32, height: u32) -> FrameMeta {
    FrameMeta {
        app: 1,
        window: 0,
        serial: 7,
        width,
        height,
        format: PixelFormat::Argb8888,
        transform: 0,
        scale: 1,
        pixel_len: width * height * 4,
        codec: FrameCodec::Raw,
    }
}

#[test]
fn shared_frame_types_clone_shares_pixels() {
    let config = AppConfig::default();
    assert_eq!((config.width, config.height, config.fps), (1280, 720, 60));

    let meta = frame_meta(2, 2);
    let frame = Frame {
        meta,
        pixels: vec![7u8; 16].into(),
    };
    let clone = frame.clone();
    assert!(std::sync::Arc::ptr_eq(&frame.pixels, &clone.pixels));
    assert_eq!(clone.pixels.len(), 16);
}

#[test]
fn traffic_units_are_adaptive() {
    assert_eq!(format_bytes(0), "0 B");
    assert_eq!(format_bytes(1023), "1023 B");
    assert_eq!(format_bytes(1024), "1.00 KiB");
    assert_eq!(format_bytes(1536), "1.50 KiB");
    assert_eq!(format_bytes(1024 * 1024), "1.00 MiB");
    assert_eq!(format_bytes(3 * 1024 * 1024 * 1024), "3.00 GiB");
    assert_eq!(format_rate(1536), "1.50 KiB/s");
}

#[test]
fn latency_units_are_adaptive() {
    assert_eq!(format_latency(0), "0 µs");
    assert_eq!(format_latency(999), "999 µs");
    assert_eq!(format_latency(1_500), "1.50 ms");
    assert_eq!(format_latency(1_500_000), "1.50 s");
}

#[test]
fn client_msg_postcard_roundtrip() {
    for msg in client_msgs() {
        let bytes = postcard::to_stdvec(&msg).unwrap();
        let back: ClientMsg = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(msg, back);
    }
}

#[test]
fn server_msg_postcard_roundtrip() {
    for msg in server_msgs() {
        let bytes = postcard::to_stdvec(&msg).unwrap();
        let back: ServerMsg = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(msg, back);
    }
}

#[tokio::test]
async fn control_roundtrip_over_framing() {
    let (mut tx, mut rx) = duplex(4096);
    let msg = ClientMsg::Configure {
        app: 9,
        width: 640,
        height: 480,
        fps: 15,
    };

    write_control(&mut tx, &msg).await.unwrap();

    let framed = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap();
    assert_eq!(framed.kind, codec::KIND_CONTROL);
    let got: ClientMsg = decode_control(&framed.body).unwrap();
    assert_eq!(got, msg);
}

#[tokio::test]
async fn frame_roundtrip_over_framing() {
    let (mut tx, mut rx) = duplex(4096);
    let meta = frame_meta(4, 4);
    let pixels: Vec<u8> = (0..meta.pixel_len).map(|n| n as u8).collect();

    write_frame(&mut tx, &meta, &pixels).await.unwrap();

    let framed = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap();
    assert_eq!(framed.kind, KIND_FRAME);
    let (got, rest) = split_frame(&framed.body).unwrap();
    assert_eq!(got, meta);
    assert_eq!(rest, pixels.as_slice());
}

#[tokio::test]
async fn stdio_roundtrip_over_framing() {
    let (mut tx, mut rx) = duplex(4096);
    let data = b"hello stdio\n";

    write_stdio(&mut tx, STDIO_STDERR, data).await.unwrap();

    let framed = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap();
    assert_eq!(framed.kind, KIND_STDIO);
    let (stream, got) = split_stdio(&framed.body).unwrap();
    assert_eq!(stream, STDIO_STDERR);
    assert_eq!(got, data);
}

#[tokio::test]
async fn audio_roundtrip_over_framing() {
    let (mut tx, mut rx) = duplex(4096);
    let data = vec![1u8, 2, 3, 4, 5, 6];

    write_audio(&mut tx, AudioCodec::Raw, &data).await.unwrap();

    let framed = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap();
    assert_eq!(framed.kind, KIND_AUDIO);
    let (codec, got) = split_audio(&framed.body).unwrap();
    assert_eq!(codec, AudioCodec::Raw);
    assert_eq!(got, data);
}

#[tokio::test]
async fn empty_stdio_chunk_is_stdin_eof() {
    let (mut tx, mut rx) = duplex(128);
    write_stdio(&mut tx, STDIO_STDIN, &[]).await.unwrap();

    let framed = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap();
    let (stream, got) = split_stdio(&framed.body).unwrap();
    assert_eq!(stream, STDIO_STDIN);
    assert!(got.is_empty());
}

#[tokio::test]
async fn oversized_stdio_chunk_is_rejected() {
    let (mut tx, _rx) = duplex(MAX_STDIO_CHUNK * 2);
    let data = vec![0u8; MAX_STDIO_CHUNK + 1];
    let err = write_stdio(&mut tx, STDIO_STDIN, &data).await.unwrap_err();
    assert!(matches!(err, CodecError::MessageTooLarge { .. }));

    let body = [9u8];
    assert!(matches!(
        split_stdio(&body),
        Err(CodecError::BadStdioStream(9))
    ));
}

#[tokio::test]
async fn truncated_body_is_eof() {
    let (mut tx, mut rx) = duplex(1024);
    tx.write_u32(10).await.unwrap();
    tx.write_u8(codec::KIND_CONTROL).await.unwrap();
    tx.write_all(&[1, 2]).await.unwrap();
    tx.shutdown().await.unwrap();

    let err = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap_err();
    assert!(matches!(
        err,
        CodecError::Io(e) if e.kind() == std::io::ErrorKind::UnexpectedEof
    ));
}

#[tokio::test]
async fn zero_length_is_rejected() {
    let (mut tx, mut rx) = duplex(64);
    tx.write_u32(0).await.unwrap();
    tx.shutdown().await.unwrap();

    let err = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap_err();
    assert!(matches!(err, CodecError::EmptyMessage));
}

#[tokio::test]
async fn oversized_length_is_rejected() {
    let (mut tx, mut rx) = duplex(64);
    tx.write_u32((MAX_FRAME_BYTES + 1) as u32).await.unwrap();
    tx.shutdown().await.unwrap();

    let err = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap_err();
    assert!(matches!(
        err,
        CodecError::MessageTooLarge { len, max }
            if len == MAX_FRAME_BYTES + 1 && max == MAX_FRAME_BYTES
    ));
}

#[test]
fn control_trailing_bytes_are_rejected() {
    let mut body = postcard::to_stdvec(&ClientMsg::ListApps).unwrap();
    body.push(0);

    let err = decode_control::<ClientMsg>(&body).unwrap_err();
    assert!(matches!(err, CodecError::TrailingBytes(1)));
}

#[test]
fn frame_pixel_len_mismatch_is_rejected() {
    let mut meta = frame_meta(4, 4);
    meta.pixel_len = 63;
    let mut body = postcard::to_stdvec(&meta).unwrap();
    body.extend_from_slice(&[0u8; 64]);

    let err = split_frame(&body).unwrap_err();
    assert!(matches!(
        err,
        CodecError::PixelLenMismatch {
            declared: 63,
            expected: 64,
            ..
        }
    ));
}

#[test]
fn eight_k_frame_meta_is_accepted() {
    let meta = frame_meta(7680, 4320);
    assert_eq!(
        validate_frame_meta(&meta).unwrap(),
        7680u64 * 4320 * 4,
        "8K RGBA should fit under the wire limit"
    );
}

#[test]
fn gigantic_frame_meta_is_rejected_before_writing() {
    let meta = frame_meta(16384, 16384);
    let error = validate_frame_meta(&meta).unwrap_err();
    assert!(matches!(error, CodecError::FrameTooLarge { .. }));
}

#[test]
fn frame_bad_dimensions_are_rejected() {
    let mut meta = frame_meta(0, 4);
    meta.pixel_len = 0;
    let body = postcard::to_stdvec(&meta).unwrap();

    let err = split_frame(&body).unwrap_err();
    assert!(matches!(
        err,
        CodecError::BadDimensions {
            width: 0,
            height: 4
        }
    ));
}

#[tokio::test]
async fn write_frame_rejects_short_pixels() {
    let (mut tx, _rx) = duplex(4096);
    let meta = frame_meta(4, 4);
    let err = write_frame(&mut tx, &meta, &[0u8; 10]).await.unwrap_err();
    assert!(matches!(err, CodecError::PixelLenMismatch { .. }));
}

#[tokio::test]
async fn unknown_kind_is_preserved() {
    let (mut tx, mut rx) = duplex(64);
    write_framed(&mut tx, 99, b"ab", b"cd").await.unwrap();

    let framed = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap();
    assert_eq!(framed.kind, 99);
    assert_eq!(framed.body, b"abcd");
}
