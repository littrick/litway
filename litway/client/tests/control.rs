//! 本地控制 socket 的端到端测试：List / Screenshot / Configure / 权限 / 未知 app。
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use litway_client::control::{self, ControlContext};
use litway_client::store::{AppSlot, ClientState};
use litway_protocol::{AppConfig, Frame};
use litway_protocol::{
    AppId, ClientMsg, CtlReq, CtlRes, CtlTarget, FrameMeta, PixelFormat, WindowId, WindowKind,
};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn temp_dir() -> PathBuf {
    let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "litway-control-{}-{seq}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn xrgb_frame(app: AppId, serial: u64, width: u32, height: u32, pixels: Vec<u8>) -> Frame {
    let pixel_len = width * height * 4;
    assert_eq!(pixels.len(), pixel_len as usize);
    Frame {
        meta: FrameMeta {
            app,
            window: 0,
            serial,
            width,
            height,
            format: PixelFormat::Xrgb8888,
            transform: 0,
            scale: 1,
            pixel_len,
            codec: litway_protocol::FrameCodec::Raw,
        },
        pixels: pixels.into(),
    }
}

fn window_frame(
    app: AppId,
    window: WindowId,
    serial: u64,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
) -> Frame {
    let mut frame = xrgb_frame(app, serial, width, height, pixels);
    frame.meta.window = window;
    frame
}

fn decode_png(path: &Path) -> (u32, u32, png::ColorType) {
    let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap()));
    let mut reader = decoder.read_info().unwrap();
    let size = reader.output_buffer_size().expect("PNG output size");
    let mut buf = vec![0u8; size];
    let info = reader.next_frame(&mut buf).unwrap();
    (info.width, info.height, info.color_type)
}

async fn wait_ready(path: &Path) {
    for _ in 0..200 {
        if UnixStream::connect(path).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("control server at {} did not become ready", path.display());
}

/// 一个运行中的 control server，Drop 时停止任务并删除临时目录。
struct Harness {
    dir: PathBuf,
    path: PathBuf,
    state: Arc<ClientState>,
    shutdown: Arc<tokio::sync::Notify>,
    rx: Option<mpsc::Receiver<ClientMsg>>,
    server: tokio::task::JoinHandle<()>,
}

impl Harness {
    async fn start() -> Self {
        let dir = temp_dir();
        let path = dir.join("control.sock");
        let state = Arc::new(ClientState::new());
        let shutdown = Arc::new(tokio::sync::Notify::new());
        let (server_tx, rx) = mpsc::channel(8);
        let ctx = ControlContext {
            state: state.clone(),
            server_tx,
            shutdown: shutdown.clone(),
        };
        let server_path = path.clone();
        let server = tokio::spawn(async move {
            let _ = control::serve(server_path, ctx).await;
        });
        wait_ready(&path).await;
        Self {
            dir,
            path,
            state,
            shutdown,
            rx: Some(rx),
            server,
        }
    }

    fn open(
        &self,
        id: AppId,
        app_id: Option<&str>,
        title: Option<&str>,
        config: AppConfig,
    ) -> Arc<AppSlot> {
        let slot = self.state.open(id);
        {
            let mut meta = slot.meta.lock().unwrap();
            meta.app_id = app_id.map(str::to_string);
            meta.title = title.map(str::to_string);
        }
        *slot.config.lock().unwrap() = config;
        slot
    }

    async fn request(&self, req: CtlReq) -> CtlRes {
        control::request(&self.path, req)
            .await
            .expect("control request failed")
    }

    async fn shutdown(&self) {
        assert_eq!(self.request(CtlReq::Shutdown).await, CtlRes::Ok);
        timeout(Duration::from_secs(1), self.shutdown.notified())
            .await
            .expect("shutdown notify timeout");
    }

    fn take_rx(&mut self) -> mpsc::Receiver<ClientMsg> {
        self.rx.take().expect("receiver already taken")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn shutdown_notifies_daemon() {
    let h = Harness::start().await;
    h.shutdown().await;
}

#[tokio::test]
async fn list_reports_all_apps() {
    let h = Harness::start().await;
    h.open(
        1,
        Some("demo"),
        Some("Demo App"),
        AppConfig {
            width: 800,
            height: 600,
            fps: 30,
        },
    );
    let with_frame = h.open(
        2,
        None,
        Some("Other Window"),
        AppConfig {
            width: 1024,
            height: 768,
            fps: 60,
        },
    );
    with_frame
        .latest
        .store(Some(Arc::new(xrgb_frame(2, 7, 2, 2, vec![0; 16]))));
    let window = h
        .state
        .open_window(10, 2, Some("Other Window".into()), 2, 2);
    window
        .latest
        .store(Some(Arc::new(window_frame(2, 10, 9, 2, 2, vec![0; 16]))));

    let CtlRes::List { apps, windows } =
        h.request(CtlReq::List { windows: true }).await
    else {
        panic!("expected List response");
    };
    assert_eq!(apps.len(), 2);

    let first = apps.iter().find(|a| a.app == 1).expect("app 1 missing");
    assert_eq!(first.app_id.as_deref(), Some("demo"));
    assert_eq!(first.title.as_deref(), Some("Demo App"));
    assert_eq!((first.width, first.height, first.fps), (800, 600, 30));
    assert_eq!(first.window_count, 0);
    assert!(!first.has_frame);
    assert_eq!(first.last_serial, 0);

    let second = apps.iter().find(|a| a.app == 2).expect("app 2 missing");
    assert_eq!(second.window_count, 1);
    assert!(second.has_frame);
    assert_eq!(second.last_serial, 7);

    assert_eq!(windows.len(), 1);
    let window = &windows[0];
    assert_eq!(window.window, 10);
    assert_eq!(window.app, 2);
    assert_eq!(window.title.as_deref(), Some("Other Window"));
    assert_eq!((window.width, window.height), (2, 2));
    assert_eq!(window.serial, 9);
    assert_eq!(window.kind, WindowKind::Toplevel);
}

#[tokio::test]
async fn screenshot_writes_png() {
    let h = Harness::start().await;
    let slot = h.open(
        1,
        Some("demo"),
        Some("Demo App"),
        AppConfig {
            width: 2,
            height: 2,
            fps: 30,
        },
    );
    let pixels = vec![1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0];
    slot.latest
        .store(Some(Arc::new(xrgb_frame(1, 3, 2, 2, pixels))));

    let out = h.dir.join("shot.png");
    let res = h
        .request(CtlReq::Screenshot {
            target: CtlTarget::App("demo".to_string()),
            path: out.to_string_lossy().into_owned(),
        })
        .await;
    assert_eq!(res, CtlRes::Ok);
    assert!(out.exists(), "screenshot file was not created");

    let (width, height, color) = decode_png(&out);
    assert_eq!((width, height), (2, 2));
    assert_eq!(color, png::ColorType::Rgb);
}

#[tokio::test]
async fn configure_forwards_to_server_channel() {
    let mut h = Harness::start().await;
    h.open(
        7,
        Some("com.example.App"),
        Some("Example"),
        AppConfig {
            width: 640,
            height: 480,
            fps: 24,
        },
    );
    let mut rx = h.take_rx();

    let res = h
        .request(CtlReq::Configure {
            target: CtlTarget::App("com.example.App".to_string()),
            width: 1280,
            height: 720,
            fps: 60,
        })
        .await;
    assert_eq!(res, CtlRes::Ok);

    let msg = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("no Configure message forwarded")
        .expect("server channel closed");
    assert_eq!(
        msg,
        ClientMsg::Configure {
            app: 7,
            width: 1280,
            height: 720,
            fps: 60,
        }
    );
}

#[tokio::test]
async fn window_target_screenshot_and_configure() {
    let mut h = Harness::start().await;
    h.open(
        1,
        Some("demo"),
        Some("Demo"),
        AppConfig {
            width: 640,
            height: 480,
            fps: 30,
        },
    );
    let window = h.state.open_window(5, 1, Some("Popup".into()), 2, 2);
    window.latest.store(Some(Arc::new(window_frame(
        1,
        5,
        3,
        2,
        2,
        vec![1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0],
    ))));

    let out = h.dir.join("window.png");
    let res = h
        .request(CtlReq::Screenshot {
            target: CtlTarget::Window(5),
            path: out.to_string_lossy().into_owned(),
        })
        .await;
    assert_eq!(res, CtlRes::Ok);
    assert!(out.exists());

    let mut rx = h.take_rx();
    let res = h
        .request(CtlReq::Configure {
            target: CtlTarget::Window(5),
            width: 320,
            height: 240,
            fps: 15,
        })
        .await;
    assert_eq!(res, CtlRes::Ok);
    let msg = timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("no ConfigureWindow message forwarded")
        .expect("server channel closed");
    assert_eq!(
        msg,
        ClientMsg::ConfigureWindow {
            window: 5,
            width: 320,
            height: 240,
            fps: 15,
        }
    );
}

#[tokio::test]
async fn socket_permissions_are_private() {
    let h = Harness::start().await;
    let mode = std::fs::metadata(&h.path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
}

#[tokio::test]
async fn unknown_app_returns_error() {
    let h = Harness::start().await;
    h.open(
        1,
        Some("demo"),
        Some("Demo"),
        AppConfig {
            width: 100,
            height: 100,
            fps: 30,
        },
    );

    let res = h
        .request(CtlReq::Configure {
            target: CtlTarget::App("missing".to_string()),
            width: 100,
            height: 100,
            fps: 30,
        })
        .await;
    match res {
        CtlRes::Err(msg) => assert!(msg.contains("no app matches"), "unexpected message: {msg}"),
        other => panic!("expected Err, got {other:?}"),
    }

    let out = h.dir.join("missing.png");
    let res = h
        .request(CtlReq::Screenshot {
            target: CtlTarget::App("missing".to_string()),
            path: out.to_string_lossy().into_owned(),
        })
        .await;
    assert!(matches!(res, CtlRes::Err(_)));
    assert!(!out.exists());
}

#[tokio::test]
async fn pointer_forwards_to_server_channel() {
    let mut h = Harness::start().await;
    let mut rx = h.take_rx();
    assert_eq!(
        h.request(CtlReq::Pointer {
            window: 7,
            x: 12.0,
            y: 34.0,
            button: 0x110,
            pressed: true,
        })
        .await,
        CtlRes::Ok
    );
    let msg = timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("pointer forward timeout")
        .expect("channel closed");
    assert!(matches!(
        msg,
        ClientMsg::PointerButton {
            window: 7,
            button: 0x110,
            pressed: true,
            ..
        }
    ));
}

#[tokio::test]
async fn close_window_forwards_to_server_channel() {
    let mut h = Harness::start().await;
    let mut rx = h.take_rx();
    assert_eq!(
        h.request(CtlReq::CloseWindow { window: 7 }).await,
        CtlRes::Ok
    );
    let msg = timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("close forward timeout")
        .expect("channel closed");
    assert!(matches!(msg, ClientMsg::CloseWindow { window: 7 }));
}

#[tokio::test]
async fn key_forwards_to_server_channel() {
    let mut h = Harness::start().await;
    let mut rx = h.take_rx();
    assert_eq!(
        h.request(CtlReq::Key {
            window: 7,
            keycode: 30,
            pressed: true,
            modifiers: 1,
        })
        .await,
        CtlRes::Ok
    );
    let msg = timeout(Duration::from_secs(1), rx.recv())
        .await
        .expect("key forward timeout")
        .expect("channel closed");
    assert!(matches!(
        msg,
        ClientMsg::KeyEvent {
            window: 7,
            keycode: 30,
            pressed: true,
            modifiers: 1,
        }
    ));
}
