//! 本地 unix socket 传输：握手可用，且不走视频编码（直接发原始像素）。

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use litway_protocol::codec::{
    KIND_CONTROL, KIND_FRAME, MAX_FRAME_BYTES, decode_control, read_framed, split_frame,
    write_control,
};
use litway_protocol::{
    ClientMsg, FrameCodec, FrameMeta, PROTOCOL_VERSION, PixelFormat, ServerMsg,
};
use litway_server::compositor::CompositorCmd;
use litway_server::net::{ListenTarget, parse_listen, serve_unix};
use litway_server::registry::{AppConfig, AppRegistry, Frame};
use tokio::net::{UnixListener, UnixStream};
use tokio::time::timeout;

enum Incoming {
    Msg(ServerMsg),
    Frame(FrameMeta, Vec<u8>),
}

async fn read_incoming(stream: &mut UnixStream) -> Incoming {
    let framed = read_framed(stream, MAX_FRAME_BYTES)
        .await
        .expect("read frame");
    match framed.kind {
        KIND_CONTROL => Incoming::Msg(decode_control(&framed.body).expect("control")),
        KIND_FRAME => {
            let (meta, pixels) = split_frame(&framed.body).expect("frame");
            Incoming::Frame(meta, pixels.to_vec())
        }
        kind => panic!("unknown kind {kind}"),
    }
}

async fn next_msg<F>(stream: &mut UnixStream, mut pred: F) -> ServerMsg
where
    F: FnMut(&ServerMsg) -> bool,
{
    timeout(Duration::from_secs(3), async {
        loop {
            match read_incoming(stream).await {
                Incoming::Msg(msg) if pred(&msg) => return msg,
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for control message")
}

async fn next_frame(stream: &mut UnixStream) -> (FrameMeta, Vec<u8>) {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Incoming::Frame(meta, pixels) = read_incoming(stream).await {
                return (meta, pixels);
            }
        }
    })
    .await
    .expect("timed out waiting for frame")
}

/// `--listen` 解析：`unix:` 前缀走本地 socket，其余按 TCP 处理。
#[test]
fn parses_unix_listen_target() {
    assert_eq!(
        parse_listen("unix:/tmp/litway.sock"),
        ListenTarget::Unix("/tmp/litway.sock".into())
    );
    assert_eq!(
        parse_listen("127.0.0.1:7878"),
        ListenTarget::Tcp("127.0.0.1:7878".into())
    );
}

/// 本地会话即使 server 配了 H.264，也直接下发原始帧。
#[tokio::test]
async fn unix_handshake_sends_raw_frame() {
    let path = std::env::temp_dir().join(format!("litway-unix-test-{}", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path).unwrap();

    let registry = Arc::new(AppRegistry::new());
    // 配 H.264：若走了编码路径，4x4 帧不会被原样下发。
    registry.set_video_codec(FrameCodec::H264);
    let app = registry.add(
        1,
        AppConfig {
            width: 4,
            height: 4,
            fps: 30,
        },
    );
    let meta = FrameMeta {
        app: 1,
        window: 0,
        serial: 1,
        width: 4,
        height: 4,
        format: PixelFormat::Xrgb8888,
        transform: 0,
        scale: 1,
        pixel_len: 64,
        codec: FrameCodec::Raw,
    };
    app.latest
        .store(Some(Arc::new(Frame::cpu(meta, vec![9u8; 64].into()))));
    app.serial.store(1, Ordering::SeqCst);
    registry.bump();

    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    let serve = tokio::spawn(serve_unix(listener, registry.clone(), None, cmd_tx, None));

    let mut stream = UnixStream::connect(&path).await.unwrap();
    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: None,
            encode: None,
            width: None,
            height: None,
            fps: None,
        },
    )
    .await
    .unwrap();

    next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Welcome { .. })).await;
    let (frame_meta, pixels) = next_frame(&mut stream).await;
    assert_eq!(frame_meta.codec, FrameCodec::Raw);
    assert_eq!(frame_meta.width, 4);
    assert_eq!(pixels, vec![9u8; 64], "本地会话必须直接收到原始像素");

    serve.abort();
    let _ = std::fs::remove_file(&path);
}
