use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use litway::protocol::codec::{
    KIND_CONTROL, KIND_FRAME, KIND_WAYLAND, MAX_FRAME_BYTES, decode_control, read_framed,
    split_frame, split_wayland, write_control,
};
use litway::protocol::{
    ClientMsg, ErrorCode, FrameMeta, PROTOCOL_VERSION, PixelFormat, ServerMsg, WaylandDir,
    WaylandMeta,
};
use litway::server::compositor::CompositorCmd;
use litway::server::net::serve;
use litway::server::registry::{AppConfig, AppMeta, AppRegistry, Frame, WaylandChunk};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

#[derive(Debug)]
enum Incoming {
    Msg(ServerMsg),
    Frame(FrameMeta, Vec<u8>),
    Wayland(WaylandMeta, Vec<u8>),
}

async fn read_incoming(stream: &mut TcpStream) -> Incoming {
    let framed = read_framed(stream, MAX_FRAME_BYTES)
        .await
        .expect("read frame");
    match framed.kind {
        KIND_CONTROL => Incoming::Msg(decode_control(&framed.body).expect("control")),
        KIND_FRAME => {
            let (meta, pixels) = split_frame(&framed.body).expect("frame");
            Incoming::Frame(meta, pixels.to_vec())
        }
        KIND_WAYLAND => {
            let (meta, bytes) = split_wayland(&framed.body).expect("wayland");
            Incoming::Wayland(meta, bytes.to_vec())
        }
        other => panic!("unknown kind {other}"),
    }
}

async fn next_msg<F>(stream: &mut TcpStream, mut pred: F) -> ServerMsg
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

async fn next_frame(stream: &mut TcpStream) -> (FrameMeta, Vec<u8>) {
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

async fn next_wayland(stream: &mut TcpStream) -> (WaylandMeta, Vec<u8>) {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Incoming::Wayland(meta, bytes) = read_incoming(stream).await {
                return (meta, bytes);
            }
        }
    })
    .await
    .expect("timed out waiting for wayland chunk")
}

fn seed_registry(registry: &AppRegistry) {
    let app = registry.add(
        1,
        AppConfig {
            width: 4,
            height: 4,
            fps: 30,
        },
    );
    *app.meta.lock().unwrap() = AppMeta {
        app_id: Some("demo".into()),
        title: Some("Demo".into()),
    };
    let meta = FrameMeta {
        app: 1,
        serial: 1,
        width: 4,
        height: 4,
        format: PixelFormat::Xrgb8888,
        transform: 0,
        scale: 1,
        pixel_len: 64,
    };
    app.latest.store(Some(Arc::new(Frame {
        meta,
        pixels: vec![7u8; 64].into(),
    })));
    app.serial.store(1, Ordering::SeqCst);
    registry.bump();
}

#[tokio::test]
async fn tcp_handshake_snapshot_and_control() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let registry = Arc::new(AppRegistry::new());
    seed_registry(&registry);
    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    tokio::spawn(serve(listener, registry.clone(), None, cmd_tx));

    let mut stream = TcpStream::connect(addr).await.unwrap();
    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: None,
            want_wayland: true,
        },
    )
    .await
    .unwrap();

    next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Welcome { .. })).await;
    next_msg(&mut stream, |msg| {
        matches!(msg, ServerMsg::AppOpened { app: 1 })
    })
    .await;
    let meta = next_msg(&mut stream, |msg| matches!(msg, ServerMsg::AppMeta { .. })).await;
    match meta {
        ServerMsg::AppMeta { app_id, title, .. } => {
            assert_eq!(app_id.as_deref(), Some("demo"));
            assert_eq!(title.as_deref(), Some("Demo"));
        }
        _ => unreachable!(),
    }
    next_msg(&mut stream, |msg| {
        matches!(msg, ServerMsg::AppConfig { .. })
    })
    .await;
    let (frame_meta, pixels) = next_frame(&mut stream).await;
    assert_eq!(frame_meta.app, 1);
    assert_eq!(frame_meta.width, 4);
    assert_eq!(pixels, vec![7u8; 64]);

    write_control(&mut stream, &ClientMsg::ListApps)
        .await
        .unwrap();
    let apps = next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Apps { .. })).await;
    match apps {
        ServerMsg::Apps { apps } => {
            assert_eq!(apps.len(), 1);
            assert_eq!(apps[0].app, 1);
            assert!(apps[0].has_frame);
        }
        _ => unreachable!(),
    }

    write_control(&mut stream, &ClientMsg::Ping { nonce: 42 })
        .await
        .unwrap();
    let pong = next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Pong { .. })).await;
    assert!(matches!(pong, ServerMsg::Pong { nonce: 42 }));

    write_control(
        &mut stream,
        &ClientMsg::Configure {
            app: 1,
            width: 8,
            height: 6,
            fps: 10,
        },
    )
    .await
    .unwrap();
    let config = next_msg(&mut stream, |msg| {
        matches!(msg, ServerMsg::AppConfig { .. })
    })
    .await;
    match config {
        ServerMsg::AppConfig {
            width, height, fps, ..
        } => {
            assert_eq!((width, height, fps), (8, 6, 10));
        }
        _ => unreachable!(),
    }

    registry.publish_wayland(Arc::new(WaylandChunk {
        app: 1,
        dir: WaylandDir::C2s,
        seq: 0,
        bytes: b"hello".to_vec().into(),
    }));
    let (wayland_meta, bytes) = next_wayland(&mut stream).await;
    assert_eq!(wayland_meta.app, 1);
    assert_eq!(wayland_meta.dir, WaylandDir::C2s);
    assert_eq!(bytes, b"hello");

    registry.remove(1);
    next_msg(&mut stream, |msg| {
        matches!(msg, ServerMsg::AppClosed { app: 1 })
    })
    .await;
}

#[tokio::test]
async fn tcp_rejects_bad_version_and_token() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let registry = Arc::new(AppRegistry::new());
    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    tokio::spawn(serve(listener, registry, Some("secret".into()), cmd_tx));

    let mut stream = TcpStream::connect(addr).await.unwrap();
    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION + 1,
            token: None,
            want_wayland: false,
        },
    )
    .await
    .unwrap();
    let error = next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Error { .. })).await;
    assert!(matches!(
        error,
        ServerMsg::Error {
            code: ErrorCode::BadVersion,
            ..
        }
    ));

    let mut stream = TcpStream::connect(addr).await.unwrap();
    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: Some("wrong".into()),
            want_wayland: false,
        },
    )
    .await
    .unwrap();
    let error = next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Error { .. })).await;
    assert!(matches!(
        error,
        ServerMsg::Error {
            code: ErrorCode::Unauthorized,
            ..
        }
    ));

    let mut stream = TcpStream::connect(addr).await.unwrap();
    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token: Some("secret".into()),
            want_wayland: false,
        },
    )
    .await
    .unwrap();
    next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Welcome { .. })).await;
}
