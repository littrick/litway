use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use litway_client::control::{ControlContext, serve};
use litway_client::store::ClientState;
use litway_protocol::AppConfig;
use litway_protocol::Frame;
use litway_protocol::{ClientMsg, FrameMeta, PixelFormat};
use tokio::sync::mpsc;

const BIN: &str = env!("CARGO_BIN_EXE_litway-client");

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("litway-cli-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn seed_state() -> Arc<ClientState> {
    let state = Arc::new(ClientState::new());
    let slot = state.open(1);
    {
        let mut meta = slot.meta.lock().unwrap();
        meta.app_id = Some("demo".into());
        meta.title = Some("Demo".into());
    }
    *slot.config.lock().unwrap() = AppConfig {
        width: 2,
        height: 2,
        fps: 30,
    };
    slot.latest.store(Some(Arc::new(Frame {
        meta: FrameMeta {
            app: 1,
            window: 0,
            serial: 3,
            width: 2,
            height: 2,
            format: PixelFormat::Xrgb8888,
            transform: 0,
            scale: 1,
            pixel_len: 16,
            codec: litway_protocol::FrameCodec::Raw,
        },
        pixels: vec![1u8; 16].into(),
    })));
    state
}

fn run(args: &[&str]) -> std::process::Output {
    Command::new(BIN).args(args).output().expect("run binary")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_list_and_screenshot() {
    let dir = temp_dir("list");
    let socket = dir.join("control.sock");
    let state = seed_state();
    let (tx, _rx) = mpsc::channel(16);
    let server = tokio::spawn(serve(
        socket.clone(),
        ControlContext {
            state: state.clone(),
            server_tx: tx,
            shutdown: Arc::new(tokio::sync::Notify::new()),
        },
    ));

    let socket_arg = socket.to_string_lossy().into_owned();
    let list = tokio::task::spawn_blocking({
        let socket_arg = socket_arg.clone();
        move || run(&["--monitor-path", &socket_arg, "monitor", "list"])
    })
    .await
    .unwrap();
    assert!(list.status.success(), "list failed: {list:?}");
    let stdout = String::from_utf8_lossy(&list.stdout);
    assert!(stdout.contains("demo"), "unexpected list output: {stdout}");
    assert!(stdout.contains("Demo"));

    let out = dir.join("shot.png");
    let out_arg = out.to_string_lossy().into_owned();
    let shot = tokio::task::spawn_blocking({
        let socket_arg = socket_arg.clone();
        move || {
            run(&[
                "--monitor-path",
                &socket_arg,
                "monitor",
                "screenshot",
                "--app",
                "demo",
                &out_arg,
            ])
        }
    })
    .await
    .unwrap();
    assert!(shot.status.success(), "screenshot failed: {shot:?}");
    assert!(out.exists());

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cli_configure_forwards_to_server() {
    let dir = temp_dir("configure");
    let socket = dir.join("control.sock");
    let state = seed_state();
    let (tx, mut rx) = mpsc::channel(16);
    let server = tokio::spawn(serve(
        socket.clone(),
        ControlContext {
            state,
            server_tx: tx,
            shutdown: Arc::new(tokio::sync::Notify::new()),
        },
    ));

    let socket_arg = socket.to_string_lossy().into_owned();
    let out = tokio::task::spawn_blocking({
        let socket_arg = socket_arg.clone();
        move || {
            run(&[
                "--monitor-path",
                &socket_arg,
                "monitor",
                "configure",
                "--app",
                "demo",
                "--width",
                "1024",
                "--height",
                "600",
                "--fps",
                "10",
            ])
        }
    })
    .await
    .unwrap();
    assert!(out.status.success(), "configure failed: {out:?}");

    let msg = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect("no configure forwarded")
        .expect("channel closed");
    match msg {
        ClientMsg::Configure {
            app,
            width,
            height,
            fps,
        } => assert_eq!((app, width, height, fps), (1, 1024, 600, 10)),
        other => panic!("unexpected message: {other:?}"),
    }

    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}
