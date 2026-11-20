use litway::protocol::codec::{
    self, CodecError, KIND_FRAME, KIND_WAYLAND, MAX_FRAME_BYTES, MAX_WAYLAND_CHUNK, decode_control,
    read_framed, split_frame, split_wayland, write_control, write_frame, write_framed,
    write_wayland,
};
use litway::protocol::*;
use tokio::io::{AsyncWriteExt, duplex};

fn client_msgs() -> Vec<ClientMsg> {
    vec![
        ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: Some("secret".into()),
            want_wayland: true,
        },
        ClientMsg::Configure {
            app: 1,
            width: 1280,
            height: 720,
            fps: 30,
        },
        ClientMsg::ListApps,
        ClientMsg::Ping { nonce: 42 },
    ]
}

fn server_msgs() -> Vec<ServerMsg> {
    vec![
        ServerMsg::Welcome {
            version: PROTOCOL_VERSION,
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
        ServerMsg::Error {
            code: ErrorCode::BadMessage,
            message: "bad".into(),
        },
        ServerMsg::Pong { nonce: 42 },
    ]
}

fn frame_meta(width: u32, height: u32) -> FrameMeta {
    FrameMeta {
        app: 1,
        serial: 7,
        width,
        height,
        format: PixelFormat::Argb8888,
        transform: 0,
        scale: 1,
        pixel_len: width * height * 4,
    }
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
async fn wayland_roundtrip_over_framing() {
    let (mut tx, mut rx) = duplex(4096);
    let meta = WaylandMeta {
        app: 1,
        dir: WaylandDir::C2s,
        seq: 3,
        len: 5,
    };

    write_wayland(&mut tx, &meta, b"hello").await.unwrap();

    let framed = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap();
    assert_eq!(framed.kind, KIND_WAYLAND);
    let (got, rest) = split_wayland(&framed.body).unwrap();
    assert_eq!(got, meta);
    assert_eq!(rest, b"hello");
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

#[test]
fn wayland_len_mismatch_is_rejected() {
    let meta = WaylandMeta {
        app: 1,
        dir: WaylandDir::S2c,
        seq: 0,
        len: 5,
    };
    let mut body = postcard::to_stdvec(&meta).unwrap();
    body.extend_from_slice(b"abc");

    let err = split_wayland(&body).unwrap_err();
    assert!(matches!(
        err,
        CodecError::WaylandLenMismatch {
            declared: 5,
            actual: 3
        }
    ));
}

#[test]
fn wayland_oversized_chunk_is_rejected() {
    let meta = WaylandMeta {
        app: 1,
        dir: WaylandDir::C2s,
        seq: 0,
        len: (MAX_WAYLAND_CHUNK + 1) as u32,
    };
    let body = postcard::to_stdvec(&meta).unwrap();

    let err = split_wayland(&body).unwrap_err();
    assert!(matches!(err, CodecError::BadWaylandLen { .. }));
}

#[tokio::test]
async fn unknown_kind_is_preserved() {
    let (mut tx, mut rx) = duplex(64);
    write_framed(&mut tx, 99, b"ab", b"cd").await.unwrap();

    let framed = read_framed(&mut rx, MAX_FRAME_BYTES).await.unwrap();
    assert_eq!(framed.kind, 99);
    assert_eq!(framed.body, b"abcd");
}
