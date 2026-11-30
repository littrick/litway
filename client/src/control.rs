//! client 本地控制 socket：List / Screenshot / Configure / Shutdown。
//!
//! Unix 用 Unix socket；Windows 用 loopback TCP + 端口文件。请求/响应沿用
//! TCP 通道的 postcard + 长度前缀 framing（`kind=0` 控制消息）。

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::time::timeout;

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(windows)]
use tokio::net::{TcpListener, TcpStream};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

use crate::png::write_screenshot;
use crate::store::{AppSlot, ClientState};
use litway_protocol::codec::{
    KIND_CONTROL, MAX_DIMENSION, MAX_FRAME_BYTES, decode_control, read_framed, write_control,
};
use litway_protocol::{AppId, AppSummary, ClientMsg, CtlReq, CtlRes, CtlTarget, WindowSummary};

/// 单个控制请求的最长等待时间。
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// `Configure` 允许的最大 fps。
const MAX_FPS: u16 = 240;

#[derive(Clone)]
pub struct ControlContext {
    pub state: Arc<ClientState>,
    pub server_tx: mpsc::Sender<ClientMsg>,
    /// daemon 退出信号；`CtlReq::Shutdown` 触发。
    pub shutdown: Arc<tokio::sync::Notify>,
}

/// 启动控制 socket 并持续接受连接（Unix）。
///
/// 启动前会清理陈旧 socket：若路径上的 socket 仍可连接，则说明已有实例，
/// 返回 `AddrInUse`；否则删除残留文件后重新 bind。
#[cfg(unix)]
pub async fn serve(path: PathBuf, ctx: ControlContext) -> std::io::Result<()> {
    if path.exists() {
        match UnixStream::connect(&path).await {
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("control socket {} already has a listener", path.display()),
                ));
            }
            Err(_) => {
                std::fs::remove_file(&path)?;
            }
        }
    }

    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;

    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    serve_connection(stream, ctx).await;
                });
            }
            Err(error) => {
                tracing::warn!(%error, "failed to accept control connection");
            }
        }
    }
}

/// 启动控制服务（Windows）：loopback TCP，端口写入 `path` 文件。
#[cfg(windows)]
pub async fn serve(path: PathBuf, ctx: ControlContext) -> std::io::Result<()> {
    if path.exists() {
        if let Ok(port) = read_port_file(&path)
            && TcpStream::connect(("127.0.0.1", port)).await.is_ok()
        {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("control endpoint {} already has a listener", path.display()),
            ));
        }
        let _ = std::fs::remove_file(&path);
    }

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    std::fs::write(&path, port.to_string())?;

    loop {
        match listener.accept().await {
            Ok((stream, _addr)) => {
                let ctx = ctx.clone();
                tokio::spawn(async move {
                    serve_connection(stream, ctx).await;
                });
            }
            Err(error) => {
                tracing::warn!(%error, "failed to accept control connection");
            }
        }
    }
}

#[cfg(windows)]
fn read_port_file(path: &Path) -> io::Result<u16> {
    let text = std::fs::read_to_string(path)?;
    text.trim()
        .parse()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// 连接控制 socket，发送一个请求并等待响应；超时 5 秒（Unix）。
#[cfg(unix)]
pub async fn request(path: &Path, req: CtlReq) -> anyhow::Result<CtlRes> {
    timeout(REQUEST_TIMEOUT, async {
        let mut stream = UnixStream::connect(path)
            .await
            .with_context(|| format!("failed to connect {}", path.display()))?;
        exchange(&mut stream, req).await
    })
    .await
    .context("control request timed out")?
}

/// 连接控制服务，发送一个请求并等待响应；超时 5 秒（Windows）。
#[cfg(windows)]
pub async fn request(path: &Path, req: CtlReq) -> anyhow::Result<CtlRes> {
    timeout(REQUEST_TIMEOUT, async {
        let port = read_port_file(path)
            .with_context(|| format!("failed to read control endpoint {}", path.display()))?;
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .with_context(|| format!("failed to connect control endpoint {}", path.display()))?;
        exchange(&mut stream, req).await
    })
    .await
    .context("control request timed out")?
}

async fn exchange<S>(stream: &mut S, req: CtlReq) -> anyhow::Result<CtlRes>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_control(stream, &req)
        .await
        .context("failed to send control request")?;
    let framed = read_framed(stream, MAX_FRAME_BYTES)
        .await
        .context("failed to read control response")?;
    if framed.kind != KIND_CONTROL {
        bail!("unexpected control response kind {}", framed.kind);
    }
    decode_control::<CtlRes>(&framed.body).context("bad control response")
}

async fn serve_connection<S>(mut stream: S, ctx: ControlContext)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let response = match read_request(&mut stream).await {
        Ok(req) => handle(&ctx, req).await,
        Err(error) => {
            tracing::warn!(%error, "bad control request");
            CtlRes::Err(format!("bad request: {error}"))
        }
    };

    if let Err(error) = write_control(&mut stream, &response).await {
        tracing::warn!(%error, "failed to write control response");
    }
    let _ = stream.shutdown().await;
}

async fn read_request<S>(stream: &mut S) -> anyhow::Result<CtlReq>
where
    S: AsyncRead + Unpin,
{
    let framed = read_framed(stream, MAX_FRAME_BYTES)
        .await
        .context("failed to read control request")?;
    if framed.kind != KIND_CONTROL {
        bail!("unexpected control request kind {}", framed.kind);
    }
    decode_control::<CtlReq>(&framed.body).context("bad control request")
}

async fn handle(ctx: &ControlContext, req: CtlReq) -> CtlRes {
    match req {
        CtlReq::List { windows } => {
            // 先统计每个 app 的窗口数，供 app 表的 WIN 列使用。
            let mut window_counts: HashMap<AppId, u32> = HashMap::new();
            for (_, slot) in ctx.state.windows() {
                *window_counts.entry(slot.app).or_insert(0) += 1;
            }
            let apps = ctx
                .state
                .list()
                .into_iter()
                .map(|(id, slot)| {
                    let meta = slot.meta.lock().expect("client state poisoned").clone();
                    let config = *slot.config.lock().expect("client state poisoned");
                    let latest = slot.latest.load_full();
                    AppSummary {
                        app: id,
                        app_id: meta.app_id,
                        title: meta.title,
                        width: config.width,
                        height: config.height,
                        fps: config.fps,
                        window_count: window_counts.get(&id).copied().unwrap_or(0),
                        has_frame: latest.is_some(),
                        last_serial: latest.as_ref().map_or(0, |frame| frame.meta.serial),
                    }
                })
                .collect();
            let windows = if windows {
                ctx.state
                    .windows()
                    .into_iter()
                    .map(|(id, slot)| {
                        let app = slot.app;
                        let (app_id, app_title) = ctx
                            .state
                            .get(app)
                            .map(|app_slot| {
                                let meta =
                                    app_slot.meta.lock().expect("client state poisoned");
                                (meta.app_id.clone(), meta.title.clone())
                            })
                            .unwrap_or((None, None));
                        let (width, height) = slot.size();
                        WindowSummary {
                            window: id,
                            app,
                            app_id,
                            title: slot
                                .title
                                .lock()
                                .expect("client state poisoned")
                                .clone()
                                .or(app_title),
                            width,
                            height,
                            fps: slot.fps(),
                            serial: slot
                                .latest
                                .load_full()
                                .map(|frame| frame.meta.serial)
                                .unwrap_or(0),
                            kind: slot.kind(),
                        }
                    })
                    .collect()
            } else {
                Vec::new()
            };
            CtlRes::List { apps, windows }
        }
        CtlReq::Screenshot { target, path } => {
            let frame = match &target {
                CtlTarget::App(app) => {
                    let (_, slot) = match resolve_app(&ctx.state, app) {
                        Ok(found) => found,
                        Err(error) => return CtlRes::Err(error),
                    };
                    slot.latest.load_full()
                }
                CtlTarget::Window(window) => ctx
                    .state
                    .window(*window)
                    .and_then(|slot| slot.latest.load_full()),
            };
            let Some(frame) = frame else {
                return CtlRes::Err("no frame yet".to_string());
            };
            let path = PathBuf::from(path);
            match tokio::task::spawn_blocking(move || write_screenshot(&path, &frame)).await {
                Ok(Ok(())) => CtlRes::Ok,
                Ok(Err(error)) => CtlRes::Err(format!("failed to write screenshot: {error:#}")),
                Err(error) => CtlRes::Err(format!("screenshot task failed: {error}")),
            }
        }
        CtlReq::Configure {
            target,
            width,
            height,
            fps,
        } => {
            if width == 0 || height == 0 || width > MAX_DIMENSION || height > MAX_DIMENSION {
                return CtlRes::Err(format!(
                    "invalid size {width}x{height}: width and height must be 1..={MAX_DIMENSION}"
                ));
            }
            if !(1..=MAX_FPS).contains(&fps) {
                return CtlRes::Err(format!("invalid fps {fps}: must be 1..={MAX_FPS}"));
            }
            let message = match &target {
                CtlTarget::App(app) => {
                    let (id, _slot) = match resolve_app(&ctx.state, app) {
                        Ok(found) => found,
                        Err(error) => return CtlRes::Err(error),
                    };
                    ClientMsg::Configure {
                        app: id,
                        width,
                        height,
                        fps,
                    }
                }
                CtlTarget::Window(window) => ClientMsg::ConfigureWindow {
                    window: *window,
                    width,
                    height,
                    fps,
                },
            };
            match ctx.server_tx.send(message).await {
                Ok(()) => CtlRes::Ok,
                Err(error) => CtlRes::Err(format!("failed to forward configure: {error}")),
            }
        }
        CtlReq::Pointer {
            window,
            x,
            y,
            button,
            pressed,
        } => {
            match ctx
                .server_tx
                .send(ClientMsg::PointerButton {
                    window,
                    x,
                    y,
                    button,
                    pressed,
                })
                .await
            {
                Ok(()) => CtlRes::Ok,
                Err(error) => CtlRes::Err(format!("failed to forward pointer: {error}")),
            }
        }
        CtlReq::SetWindowState {
            window,
            maximized,
            fullscreen,
        } => {
            match ctx
                .server_tx
                .send(ClientMsg::WindowAction {
                    window,
                    maximized,
                    fullscreen,
                    minimized: false,
                })
                .await
            {
                Ok(()) => CtlRes::Ok,
                Err(error) => CtlRes::Err(format!("failed to forward window state: {error}")),
            }
        }
        CtlReq::ClipboardSet { mime, data } => {
            match ctx.server_tx.send(ClientMsg::ClipboardSet { mime, data }).await {
                Ok(()) => CtlRes::Ok,
                Err(error) => CtlRes::Err(format!("failed to forward clipboard: {error}")),
            }
        }
        CtlReq::PointerMotion { window, x, y } => {
            match ctx
                .server_tx
                .send(ClientMsg::PointerMotion { window, x, y })
                .await
            {
                Ok(()) => CtlRes::Ok,
                Err(error) => CtlRes::Err(format!("failed to forward pointer: {error}")),
            }
        }
        CtlReq::Key {
            window,
            keycode,
            pressed,
            modifiers,
        } => match ctx
            .server_tx
            .send(ClientMsg::KeyEvent {
                window,
                keycode,
                pressed,
                modifiers,
            })
            .await
        {
            Ok(()) => CtlRes::Ok,
            Err(error) => CtlRes::Err(format!("failed to forward key: {error}")),
        },
        CtlReq::ImePreedit {
            window,
            text,
            cursor_begin,
            cursor_end,
        } => {
            match ctx
                .server_tx
                .send(ClientMsg::ImePreedit {
                    window,
                    text,
                    cursor_begin,
                    cursor_end,
                })
                .await
            {
                Ok(()) => CtlRes::Ok,
                Err(error) => CtlRes::Err(format!("failed to forward ime preedit: {error}")),
            }
        }
        CtlReq::ImeCommit { window, text } => {
            match ctx.server_tx.send(ClientMsg::ImeCommit { window, text }).await {
                Ok(()) => CtlRes::Ok,
                Err(error) => CtlRes::Err(format!("failed to forward ime commit: {error}")),
            }
        }
        CtlReq::CloseWindow { window } => {
            match ctx.server_tx.send(ClientMsg::CloseWindow { window }).await {
                Ok(()) => CtlRes::Ok,
                Err(error) => CtlRes::Err(format!("failed to forward close: {error}")),
            }
        }
        CtlReq::Metrics => {
            let mut metrics = ctx.state.metrics();
            for app in &mut metrics.apps {
                for window in &mut app.windows {
                    if let Some(slot) = ctx.state.window(window.window) {
                        let (received, rendered, dropped, render_us) = slot.client_metrics();
                        window.client_received = received;
                        window.client_rendered = rendered;
                        window.client_dropped = dropped;
                        window.client_render_us = render_us;
                    }
                }
            }
            CtlRes::Metrics(metrics)
        }
        CtlReq::Traffic => {
            let before = ctx.state.traffic_epoch();
            if ctx.server_tx.send(ClientMsg::GetTraffic).await.is_err() {
                return CtlRes::Err("failed to request traffic from server".to_string());
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            while ctx.state.traffic_epoch() == before && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            CtlRes::Traffic(ctx.state.traffic())
        }
        CtlReq::Shutdown => {
            ctx.shutdown.notify_one();
            CtlRes::Ok
        }
    }
}

/// 按选择器解析 app：先试 `u64` AppId，再精确 `app_id`，最后 title 子串。
fn resolve_app(state: &ClientState, selector: &str) -> Result<(AppId, Arc<AppSlot>), String> {
    if let Ok(id) = selector.parse::<u64>()
        && let Some(slot) = state.get(id)
    {
        return Ok((id, slot));
    }

    let apps = state.list();

    let exact: Vec<(AppId, Arc<AppSlot>)> = apps
        .iter()
        .filter(|(_, slot)| {
            slot.meta
                .lock()
                .expect("client state poisoned")
                .app_id
                .as_deref()
                == Some(selector)
        })
        .map(|(id, slot)| (*id, slot.clone()))
        .collect();

    let matches = if exact.is_empty() {
        apps.iter()
            .filter(|(_, slot)| {
                slot.meta
                    .lock()
                    .expect("client state poisoned")
                    .title
                    .as_deref()
                    .is_some_and(|title| title.contains(selector))
            })
            .map(|(id, slot)| (*id, slot.clone()))
            .collect()
    } else {
        exact
    };

    match matches.as_slice() {
        [] => Err(format!(
            "no app matches {selector:?}; known apps: {}",
            describe_all(&apps)
        )),
        [(id, slot)] => Ok((*id, slot.clone())),
        many => {
            let names: Vec<String> = many.iter().map(|(id, slot)| describe(*id, slot)).collect();
            Err(format!(
                "app selector {selector:?} is ambiguous; matches: {}",
                names.join(", ")
            ))
        }
    }
}

fn describe_all(apps: &[(AppId, Arc<AppSlot>)]) -> String {
    if apps.is_empty() {
        return "none".to_string();
    }
    apps.iter()
        .map(|(id, slot)| describe(*id, slot))
        .collect::<Vec<_>>()
        .join(", ")
}

fn describe(id: AppId, slot: &AppSlot) -> String {
    let meta = slot.meta.lock().expect("client state poisoned").clone();
    match (meta.app_id.as_deref(), meta.title.as_deref()) {
        (Some(app_id), Some(title)) => format!("{id} (app_id={app_id:?}, title={title:?})"),
        (Some(app_id), None) => format!("{id} (app_id={app_id:?})"),
        (None, Some(title)) => format!("{id} (title={title:?})"),
        (None, None) => format!("{id}"),
    }
}
