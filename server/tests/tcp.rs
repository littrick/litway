use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use litway_protocol::codec::{
    KIND_CONTROL, KIND_FRAME, MAX_FRAME_BYTES, decode_control, read_framed, split_frame,
    write_control,
};
use litway_protocol::{ClientMsg, ErrorCode, FrameMeta, PROTOCOL_VERSION, PixelFormat, ServerMsg};
use litway_server::compositor::CompositorCmd;
use litway_server::net::serve;
use litway_server::registry::{AppConfig, AppMeta, AppRegistry, Frame};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

#[derive(Debug)]
enum Incoming {
    Msg(ServerMsg),
    Frame(FrameMeta, Vec<u8>),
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
        window: 0,
        serial: 1,
        width: 4,
        height: 4,
        format: PixelFormat::Xrgb8888,
        transform: 0,
        scale: 1,
        pixel_len: 64,
        codec: litway_protocol::FrameCodec::Raw,
    };
    app.latest
        .store(Some(Arc::new(Frame::cpu(meta, vec![7u8; 64].into()))));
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
    tokio::spawn(serve(listener, registry.clone(), None, cmd_tx, None));

    let mut stream = TcpStream::connect(addr).await.unwrap();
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

    write_control(
        &mut stream,
        &ClientMsg::Ping {
            nonce: 42,
            client_ns: 1_700_000_000_000_000_000,
        },
    )
    .await
    .unwrap();
    let pong = next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Pong { .. })).await;
    assert!(matches!(pong, ServerMsg::Pong { nonce: 42, .. }));

    write_control(&mut stream, &ClientMsg::GetTraffic)
        .await
        .unwrap();
    let traffic = next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Traffic { .. })).await;
    match traffic {
        ServerMsg::Traffic { traffic } => {
            assert!(traffic.client_to_server > 0);
        }
        _ => unreachable!(),
    }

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
    tokio::spawn(serve(
        listener,
        registry,
        Some("secret".into()),
        cmd_tx,
        None,
    ));

    let mut stream = TcpStream::connect(addr).await.unwrap();
    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION + 1,
            token: None,
            encode: None,
            width: None,
            height: None,
            fps: None,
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
            encode: None,
            width: None,
            height: None,
            fps: None,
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
            encode: None,
            width: None,
            height: None,
            fps: None,
        },
    )
    .await
    .unwrap();
    next_msg(&mut stream, |msg| matches!(msg, ServerMsg::Welcome { .. })).await;
}
