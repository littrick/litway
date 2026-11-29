//! 多窗口：同一 app 的两个 WindowState 应分别产生 WindowOpened + frame。

use std::sync::Arc;

use litway_protocol::codec::{
    KIND_CONTROL, KIND_FRAME, MAX_FRAME_BYTES, decode_control, read_framed, split_frame,
    write_control,
};
use litway_protocol::{ClientMsg, FrameMeta, PROTOCOL_VERSION, PixelFormat, ServerMsg, WindowId};
use litway_server::compositor::CompositorCmd;
use litway_server::net::serve;
use litway_server::{AppConfig, AppRegistry, Frame};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::{Duration, timeout};

fn frame(app: u64, window: WindowId, serial: u64) -> Frame {
    Frame::cpu(
        FrameMeta {
            app,
            window,
            serial,
            width: 2,
            height: 2,
            format: PixelFormat::Xrgb8888,
            transform: 0,
            scale: 1,
            pixel_len: 16,
            codec: litway_protocol::FrameCodec::Raw,
        },
        vec![serial as u8; 16].into(),
    )
}

#[tokio::test]
async fn two_windows_are_sent_independently() {
    let registry = Arc::new(AppRegistry::new());
    let app = registry.add(
        1,
        AppConfig {
            width: 2,
            height: 2,
            fps: 30,
        },
    );
    let first = app.add_window(101);
    first.latest.store(Some(Arc::new(frame(1, 101, 1))));
    let second = app.add_window(102);
    second.latest.store(Some(Arc::new(frame(1, 102, 1))));
    registry.bump();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    tokio::spawn(serve(listener, registry, None, cmd_tx, None));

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

    let mut opened = Vec::new();
    let mut frames = Vec::new();
    timeout(Duration::from_secs(3), async {
        while opened.len() < 2 || frames.len() < 2 {
            let framed = read_framed(&mut stream, MAX_FRAME_BYTES).await.unwrap();
            match framed.kind {
                KIND_CONTROL => {
                    if let ServerMsg::WindowOpened { window, .. } =
                        decode_control(&framed.body).unwrap()
                    {
                        opened.push(window);
                    }
                }
                KIND_FRAME => {
                    let (meta, _) = split_frame(&framed.body).unwrap();
                    frames.push(meta.window);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timed out waiting for windows");

    opened.sort_unstable();
    frames.sort_unstable();
    assert_eq!(opened, vec![101, 102]);
    assert_eq!(frames, vec![101, 102]);
}

#[tokio::test]
async fn window_config_and_resize_roundtrip() {
    let registry = Arc::new(AppRegistry::new());
    let app = registry.add(
        1,
        AppConfig {
            width: 320,
            height: 240,
            fps: 30,
        },
    );
    app.add_window(201);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    tokio::spawn(serve(listener, registry, None, cmd_tx, None));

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

    write_control(
        &mut stream,
        &ClientMsg::ConfigureWindow {
            window: 201,
            width: 640,
            height: 480,
            fps: 15,
        },
    )
    .await
    .unwrap();
    let config = timeout(Duration::from_secs(3), async {
        loop {
            let framed = read_framed(&mut stream, MAX_FRAME_BYTES).await.unwrap();
            if framed.kind == KIND_CONTROL
                && let ServerMsg::WindowConfig {
                    window,
                    width,
                    height,
                    fps,
                } = decode_control(&framed.body).unwrap()
            {
                return (window, width, height, fps);
            }
        }
    })
    .await
    .expect("timed out waiting for WindowConfig");
    assert_eq!(config, (201, 640, 480, 15));

    write_control(
        &mut stream,
        &ClientMsg::WindowResize {
            window: 201,
            width: 800,
            height: 600,
        },
    )
    .await
    .unwrap();
    let config = timeout(Duration::from_secs(3), async {
        loop {
            let framed = read_framed(&mut stream, MAX_FRAME_BYTES).await.unwrap();
            if framed.kind == KIND_CONTROL
                && let ServerMsg::WindowConfig {
                    window,
                    width,
                    height,
                    ..
                } = decode_control(&framed.body).unwrap()
            {
                return (window, width, height);
            }
        }
    })
    .await
    .expect("timed out waiting for resize WindowConfig");
    assert_eq!(config, (201, 800, 600));
}
