use std::sync::Arc;
use std::time::Duration;

use litway::client::net::{connect, read_loop};
use litway::client::store::ClientState;
use litway::protocol::codec::{
    MAX_FRAME_BYTES, decode_control, read_framed, write_control, write_frame,
};
use litway::protocol::{ClientMsg, FrameMeta, PROTOCOL_VERSION, PixelFormat, ServerMsg};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::time::timeout;

fn frame_meta() -> FrameMeta {
    FrameMeta {
        app: 1,
        serial: 1,
        width: 2,
        height: 2,
        format: PixelFormat::Xrgb8888,
        transform: 0,
        scale: 1,
        pixel_len: 16,
    }
}

#[tokio::test]
async fn client_stores_frames_and_cleans_up_on_app_closed() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (frame_sent_tx, frame_sent_rx) = oneshot::channel::<()>();
    let (close_tx, close_rx) = oneshot::channel::<()>();

    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let hello = read_framed(&mut stream, MAX_FRAME_BYTES).await.unwrap();
        let _: ClientMsg = decode_control(&hello.body).unwrap();
        write_control(
            &mut stream,
            &ServerMsg::Welcome {
                version: PROTOCOL_VERSION,
            },
        )
        .await
        .unwrap();
        write_control(&mut stream, &ServerMsg::AppOpened { app: 1 })
            .await
            .unwrap();
        write_control(
            &mut stream,
            &ServerMsg::AppMeta {
                app: 1,
                app_id: Some("demo".into()),
                title: Some("Demo".into()),
            },
        )
        .await
        .unwrap();
        write_control(
            &mut stream,
            &ServerMsg::AppConfig {
                app: 1,
                width: 2,
                height: 2,
                fps: 30,
            },
        )
        .await
        .unwrap();
        let pixels: Vec<u8> = (0..16).collect();
        write_frame(&mut stream, &frame_meta(), &pixels)
            .await
            .unwrap();
        frame_sent_tx.send(()).unwrap();
        close_rx.await.unwrap();
        write_control(&mut stream, &ServerMsg::AppClosed { app: 1 })
            .await
            .unwrap();
    });

    let stream = connect(&addr.to_string(), None, false).await.unwrap();
    let state = Arc::new(ClientState::new());
    let dump = Arc::new(litway::client::wayland_dump::WaylandDump::new());
    let reader = tokio::spawn(read_loop(stream, state.clone(), dump));

    timeout(Duration::from_secs(3), frame_sent_rx)
        .await
        .unwrap()
        .unwrap();

    let slot = timeout(Duration::from_secs(3), async {
        loop {
            if let Some(slot) = state
                .get(1)
                .filter(|slot| slot.latest.load_full().is_some())
            {
                return slot;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("frame not stored");

    let frame = slot.latest.load_full().unwrap();
    assert_eq!(frame.meta.app, 1);
    assert_eq!(&frame.pixels[..], &(0..16).collect::<Vec<u8>>()[..]);
    assert_eq!(slot.meta.lock().unwrap().title.as_deref(), Some("Demo"));
    assert_eq!(slot.config.lock().unwrap().fps, 30);

    close_tx.send(()).unwrap();
    timeout(Duration::from_secs(3), async {
        loop {
            if state.get(1).is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("app was not removed");

    server.await.unwrap();
    reader.await.unwrap().unwrap();
}
