//! TCP 通道：握手、快照与增量推流。
//!
//! 一个连接复用所有 app；writer 订阅 registry epoch，
//! reader 处理 `ClientMsg` 并通过 mpsc 把响应交给 writer。

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use calloop::channel::Sender;
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::time::{MissedTickBehavior, interval, timeout};

use crate::compositor::CompositorCmd;
use crate::registry::{AppConfig, AppMeta, AppRegistry, AppState, Frame, SessionId};
use crate::session::SessionManager;
use crate::traffic::TrafficCounters;
use litway_protocol::codec::{
    CodecError, KIND_CONTROL, MAX_FRAME_BYTES, decode_control, read_framed, write_control,
    write_frame,
};
use litway_protocol::{
    AppId, AppSummary, ClientMsg, ErrorCode, PROTOCOL_VERSION, ServerMsg, WindowId,
};

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

/// 启动 TCP accept 循环。
pub async fn serve(
    listener: TcpListener,
    registry: Arc<AppRegistry>,
    token: Option<String>,
    cmd_tx: Sender<CompositorCmd>,
    sessions: Option<Arc<SessionManager>>,
) -> io::Result<()> {
    loop {
        let (stream, addr) = listener.accept().await?;
        let registry = registry.clone();
        let token = token.clone();
        let cmd_tx = cmd_tx.clone();
        let sessions = sessions.clone();
        let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
        tokio::spawn(async move {
            if let Err(error) =
                handle_connection(stream, client_id, registry, token, cmd_tx, sessions).await
            {
                tracing::info!(%addr, %error, "tcp 连接结束");
            }
        });
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    client_id: SessionId,
    registry: Arc<AppRegistry>,
    token: Option<String>,
    cmd_tx: Sender<CompositorCmd>,
    sessions: Option<Arc<SessionManager>>,
) -> io::Result<()> {
    stream.set_nodelay(true)?;

    let hello = timeout(
        Duration::from_secs(10),
        read_framed(&mut stream, MAX_FRAME_BYTES),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "hello timeout"))?
    .map_err(io_err)?;

    if hello.kind != KIND_CONTROL {
        send_error(
            &mut stream,
            &ServerMsg::Error {
                code: litway_protocol::ErrorCode::BadMessage,
                message: "expected Hello".into(),
            },
        )
        .await;
        return Ok(());
    }

    let Ok(ClientMsg::Hello {
        version,
        token: client_token,
    }) = decode_control::<ClientMsg>(&hello.body)
    else {
        send_error(
            &mut stream,
            &ServerMsg::Error {
                code: litway_protocol::ErrorCode::BadMessage,
                message: "expected Hello".into(),
            },
        )
        .await;
        return Ok(());
    };

    if version != PROTOCOL_VERSION {
        send_error(
            &mut stream,
            &ServerMsg::Error {
                code: litway_protocol::ErrorCode::BadVersion,
                message: format!("expected version {PROTOCOL_VERSION}"),
            },
        )
        .await;
        return Ok(());
    }

    let authorized = token
        .as_deref()
        .map(|expected| client_token.as_deref() == Some(expected))
        .unwrap_or(true);
    if !authorized {
        send_error(
            &mut stream,
            &ServerMsg::Error {
                code: litway_protocol::ErrorCode::Unauthorized,
                message: "bad token".into(),
            },
        )
        .await;
        return Ok(());
    }

    write_control(&mut stream, &ServerMsg::Welcome { version })
        .await
        .map_err(io_err)?;

    tracing::info!(apps = registry.len(), "tcp client handshake accepted");
    let epoch_rx = registry.subscribe();

    let (read_half, write_half) = stream.into_split();
    let (control_tx, control_rx) = mpsc::channel(64);
    let traffic = registry.traffic.clone();

    let writer = tokio::spawn(writer_loop(
        CountingWriter {
            inner: write_half,
            traffic: traffic.clone(),
        },
        registry.clone(),
        client_id,
        epoch_rx,
        control_rx,
    ));

    let result = reader_loop(
        CountingReader {
            inner: read_half,
            traffic,
        },
        registry,
        client_id,
        control_tx,
        cmd_tx,
        sessions.clone(),
    )
    .await;
    writer.abort();
    if let Some(sessions) = &sessions {
        sessions.remove(client_id);
    }
    result
}

async fn send_error<W>(writer: &mut W, msg: &ServerMsg)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let _ = write_control(writer, msg).await;
}

async fn reader_loop<R>(
    mut reader: R,
    registry: Arc<AppRegistry>,
    client_id: SessionId,
    control_tx: mpsc::Sender<ServerMsg>,
    cmd_tx: Sender<CompositorCmd>,
    sessions: Option<Arc<SessionManager>>,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut pids: Vec<i32> = Vec::new();

    loop {
        let framed = match read_framed(&mut reader, MAX_FRAME_BYTES).await {
            Ok(framed) => framed,
            Err(CodecError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => {
                tracing::debug!(%error, "tcp reader error");
                break;
            }
        };

        if framed.kind != KIND_CONTROL {
            let _ = control_tx
                .send(ServerMsg::Error {
                    code: litway_protocol::ErrorCode::BadMessage,
                    message: "expected control message".into(),
                })
                .await;
            break;
        }

        let Ok(msg) = decode_control::<ClientMsg>(&framed.body) else {
            let _ = control_tx
                .send(ServerMsg::Error {
                    code: litway_protocol::ErrorCode::BadMessage,
                    message: "bad control message".into(),
                })
                .await;
            break;
        };

        match msg {
            ClientMsg::Hello { .. } => {
                let _ = control_tx
                    .send(ServerMsg::Error {
                        code: litway_protocol::ErrorCode::BadMessage,
                        message: "duplicate Hello".into(),
                    })
                    .await;
                break;
            }
            ClientMsg::Launch { command } => {
                let Some(sessions) = &sessions else {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: ErrorCode::BadMessage,
                            message: "launch is not enabled on this server".into(),
                        })
                        .await;
                    continue;
                };
                match sessions.launch(client_id, command).await {
                    Ok(mut child) => {
                        let pid = child.id().map(|pid| pid as i32).unwrap_or(0);
                        tracing::info!(client = client_id, pid, "sandbox app spawned");
                        pids.push(pid);
                        let control = control_tx.clone();
                        tokio::spawn(async move {
                            let status = child.wait().await;
                            let code = status.ok().and_then(|status| status.code());
                            let _ = control
                                .send(ServerMsg::LaunchExited {
                                    session: client_id,
                                    code,
                                })
                                .await;
                        });
                        let _ = control_tx
                            .send(ServerMsg::LaunchAccepted { session: client_id })
                            .await;
                    }
                    Err(error) => {
                        tracing::warn!(client = client_id, %error, "failed to launch sandbox app");
                        let _ = control_tx
                            .send(ServerMsg::Error {
                                code: ErrorCode::Internal,
                                message: format!("launch failed: {error}"),
                            })
                            .await;
                    }
                }
            }
            ClientMsg::PointerMotion { window, x, y } => {
                if let Some(sessions) = &sessions {
                    sessions.send_cmd(client_id, CompositorCmd::PointerMotion { window, x, y });
                }
            }
            ClientMsg::PointerButton {
                window,
                x,
                y,
                button,
                pressed,
            } => {
                if let Some(sessions) = &sessions {
                    sessions.send_cmd(
                        client_id,
                        CompositorCmd::PointerButton {
                            window,
                            x,
                            y,
                            button,
                            pressed,
                        },
                    );
                }
            }
            ClientMsg::KeyEvent {
                window,
                keycode,
                pressed,
                modifiers,
            } => {
                if let Some(sessions) = &sessions {
                    sessions.send_cmd(
                        client_id,
                        CompositorCmd::KeyEvent {
                            window,
                            keycode,
                            pressed,
                            modifiers,
                        },
                    );
                }
            }
            ClientMsg::Configure {
                app,
                width,
                height,
                fps,
            } => {
                if width == 0
                    || width > 16384
                    || height == 0
                    || height > 16384
                    || fps == 0
                    || fps > 240
                {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: litway_protocol::ErrorCode::BadMessage,
                            message: "invalid Configure".into(),
                        })
                        .await;
                    continue;
                }

                let Some(app_state) = registry.get(app) else {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: litway_protocol::ErrorCode::AppNotFound,
                            message: format!("app {app} not found"),
                        })
                        .await;
                    continue;
                };

                *app_state.config.lock().expect("app config poisoned") =
                    AppConfig { width, height, fps };
                registry.bump();
                if let Some(cmd_tx) = &app_state.cmd_tx {
                    let _ = cmd_tx.send(CompositorCmd::ApplyConfig(app));
                } else {
                    let _ = cmd_tx.send(CompositorCmd::ApplyConfig(app));
                }
                let _ = control_tx
                    .send(ServerMsg::AppConfig {
                        app,
                        width,
                        height,
                        fps,
                    })
                    .await;
            }
            ClientMsg::ConfigureWindow {
                window,
                width,
                height,
                fps,
            } => {
                if width == 0
                    || width > 16384
                    || height == 0
                    || height > 16384
                    || fps == 0
                    || fps > 240
                {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: ErrorCode::BadMessage,
                            message: "invalid ConfigureWindow".into(),
                        })
                        .await;
                    continue;
                }
                let Some((app, window_state)) = registry.find_window(window) else {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: ErrorCode::AppNotFound,
                            message: format!("window {window} not found"),
                        })
                        .await;
                    continue;
                };
                *window_state.config.lock().expect("window config poisoned") =
                    AppConfig { width, height, fps };
                if let Some(cmd_tx) = &app.cmd_tx {
                    let _ = cmd_tx.send(CompositorCmd::ApplyWindowConfig {
                        window,
                        width,
                        height,
                        fps,
                    });
                }
                let _ = control_tx
                    .send(ServerMsg::WindowConfig {
                        window,
                        width,
                        height,
                        fps,
                    })
                    .await;
            }
            ClientMsg::WindowResize {
                window,
                width,
                height,
            } => {
                if width == 0 || width > 16384 || height == 0 || height > 16384 {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: ErrorCode::BadMessage,
                            message: "invalid WindowResize".into(),
                        })
                        .await;
                    continue;
                }
                let Some((app, window_state)) = registry.find_window(window) else {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: ErrorCode::AppNotFound,
                            message: format!("window {window} not found"),
                        })
                        .await;
                    continue;
                };
                let fps = {
                    let mut config = window_state.config.lock().expect("window config poisoned");
                    config.width = width;
                    config.height = height;
                    config.fps
                };
                if let Some(cmd_tx) = &app.cmd_tx {
                    let _ = cmd_tx.send(CompositorCmd::ResizeWindow {
                        window,
                        width,
                        height,
                    });
                }
                let _ = control_tx
                    .send(ServerMsg::WindowConfig {
                        window,
                        width,
                        height,
                        fps,
                    })
                    .await;
            }
            ClientMsg::ListApps => {
                let apps = registry.list().into_iter().map(summary).collect();
                let _ = control_tx.send(ServerMsg::Apps { apps }).await;
            }
            ClientMsg::GetTraffic => {
                let traffic = registry.traffic_snapshot();
                let _ = control_tx.send(ServerMsg::Traffic { traffic }).await;
            }
            ClientMsg::Ping { nonce } => {
                let _ = control_tx.send(ServerMsg::Pong { nonce }).await;
            }
        }
    }

    for pid in pids {
        if pid > 0 {
            let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
        }
    }
    Ok(())
}

fn summary(app: Arc<AppState>) -> AppSummary {
    let meta = app.meta.lock().expect("app meta poisoned").clone();
    let config = *app.config.lock().expect("app config poisoned");
    let latest = app.latest.load_full();
    AppSummary {
        app: app.id,
        app_id: meta.app_id,
        title: meta.title,
        width: config.width,
        height: config.height,
        fps: config.fps,
        has_frame: latest.is_some(),
        last_serial: latest.map(|frame| frame.meta.serial).unwrap_or(0),
    }
}

#[derive(Clone, PartialEq)]
struct SentState {
    serial: u64,
    meta: AppMeta,
    config: AppConfig,
    windows: HashMap<WindowId, WindowSent>,
}

#[derive(Clone, PartialEq)]
struct WindowSent {
    serial: u64,
    title: Option<String>,
    width: u32,
    height: u32,
}

async fn writer_loop<W>(
    mut writer: W,
    registry: Arc<AppRegistry>,
    client_id: SessionId,
    mut epoch_rx: watch::Receiver<u64>,
    mut control_rx: mpsc::Receiver<ServerMsg>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    tracing::info!("tcp writer started");
    let mut known: HashMap<AppId, SentState> = HashMap::new();
    let mut traffic_tick = interval(Duration::from_secs(2));
    traffic_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    scan_and_send(&mut writer, &registry, client_id, &mut known).await?;

    loop {
        tokio::select! {
            biased;
            msg = control_rx.recv() => {
                match msg {
                    Some(msg) => write_control(&mut writer, &msg).await.map_err(io_err)?,
                    None => break,
                }
            }
            _ = traffic_tick.tick() => {
                let traffic = registry.traffic_snapshot();
                tracing::info!(
                    app_to_server = traffic.app_to_server,
                    server_to_app = traffic.server_to_app,
                    client_to_server = traffic.client_to_server,
                    server_to_client = traffic.server_to_client,
                    system_read = traffic.system_read,
                    system_write = traffic.system_write,
                    "流量统计"
                );
                write_control(&mut writer, &ServerMsg::Traffic { traffic })
                    .await
                    .map_err(io_err)?;
            }
            changed = epoch_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                scan_and_send(&mut writer, &registry, client_id, &mut known).await?;
            }
        }
    }

    Ok(())
}

/// 统计 TCP 实际读到的私有协议字节。
struct CountingReader<R> {
    inner: R,
    traffic: Arc<TrafficCounters>,
}

impl<R: AsyncRead + Unpin> AsyncRead for CountingReader<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &poll {
            let read = buf.filled().len().saturating_sub(before);
            self.traffic.add_client_to_server(read as u64);
        }
        poll
    }
}

/// 统计 TCP 实际写出的私有协议字节。
struct CountingWriter<W> {
    inner: W,
    traffic: Arc<TrafficCounters>,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for CountingWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        if let Poll::Ready(Ok(written)) = &poll {
            self.traffic.add_server_to_client(*written as u64);
        }
        poll
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

async fn scan_and_send<W>(
    writer: &mut W,
    registry: &AppRegistry,
    client_id: SessionId,
    known: &mut HashMap<AppId, SentState>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let apps: Vec<_> = registry
        .list()
        .into_iter()
        .filter(|app| app.owner.is_none() || app.owner == Some(client_id))
        .collect();
    let mut current: HashMap<AppId, SentState> = HashMap::with_capacity(apps.len());

    for app in apps {
        let id = app.id;
        let meta = app.meta.lock().expect("app meta poisoned").clone();
        let config = *app.config.lock().expect("app config poisoned");
        let latest: Option<Arc<Frame>> = app.latest.load_full();
        let serial = latest.as_ref().map(|frame| frame.meta.serial).unwrap_or(0);
        let windows = app.windows();
        let mut window_state: HashMap<WindowId, WindowSent> = HashMap::new();

        match known.get(&id) {
            None => {
                write_control(writer, &ServerMsg::AppOpened { app: id })
                    .await
                    .map_err(io_err)?;
                if meta != AppMeta::default() {
                    write_control(
                        writer,
                        &ServerMsg::AppMeta {
                            app: id,
                            app_id: meta.app_id.clone(),
                            title: meta.title.clone(),
                        },
                    )
                    .await
                    .map_err(io_err)?;
                }
                write_control(
                    writer,
                    &ServerMsg::AppConfig {
                        app: id,
                        width: config.width,
                        height: config.height,
                        fps: config.fps,
                    },
                )
                .await
                .map_err(io_err)?;
                if windows.is_empty()
                    && let Some(frame) = &latest
                {
                    write_frame(writer, &frame.meta, &frame.pixels)
                        .await
                        .map_err(io_err)?;
                }
            }
            Some(sent) => {
                if sent.meta != meta {
                    write_control(
                        writer,
                        &ServerMsg::AppMeta {
                            app: id,
                            app_id: meta.app_id.clone(),
                            title: meta.title.clone(),
                        },
                    )
                    .await
                    .map_err(io_err)?;
                }
                if sent.config != config {
                    write_control(
                        writer,
                        &ServerMsg::AppConfig {
                            app: id,
                            width: config.width,
                            height: config.height,
                            fps: config.fps,
                        },
                    )
                    .await
                    .map_err(io_err)?;
                }
                if windows.is_empty()
                    && let Some(frame) = latest.as_ref().filter(|_| serial > sent.serial)
                {
                    write_frame(writer, &frame.meta, &frame.pixels)
                        .await
                        .map_err(io_err)?;
                }
                for window_id in sent.windows.keys() {
                    if !windows.iter().any(|window| window.id == *window_id) {
                        write_control(writer, &ServerMsg::WindowClosed { window: *window_id })
                            .await
                            .map_err(io_err)?;
                    }
                }
            }
        }

        for window in windows {
            let window_latest = window.latest.load_full();
            let title = window
                .title
                .lock()
                .expect("window title poisoned")
                .clone()
                .or_else(|| meta.title.clone());
            let width = window_latest
                .as_ref()
                .map(|frame| frame.meta.width)
                .unwrap_or(config.width);
            let height = window_latest
                .as_ref()
                .map(|frame| frame.meta.height)
                .unwrap_or(config.height);
            let window_serial = window_latest
                .as_ref()
                .map(|frame| frame.meta.serial)
                .unwrap_or(0);
            let previous = known.get(&id).and_then(|sent| sent.windows.get(&window.id));
            match previous {
                None => {
                    write_control(
                        writer,
                        &ServerMsg::WindowOpened {
                            window: window.id,
                            app: id,
                            title: title.clone(),
                            width,
                            height,
                        },
                    )
                    .await
                    .map_err(io_err)?;
                    if let Some(frame) = &window_latest {
                        write_frame(writer, &frame.meta, &frame.pixels)
                            .await
                            .map_err(io_err)?;
                    }
                }
                Some(previous) => {
                    if previous.title != title {
                        write_control(
                            writer,
                            &ServerMsg::WindowMeta {
                                window: window.id,
                                title: title.clone(),
                            },
                        )
                        .await
                        .map_err(io_err)?;
                    }
                    if (previous.width, previous.height) != (width, height) {
                        write_control(
                            writer,
                            &ServerMsg::WindowResized {
                                window: window.id,
                                width,
                                height,
                            },
                        )
                        .await
                        .map_err(io_err)?;
                    }
                    if window_serial > previous.serial
                        && let Some(frame) = &window_latest
                    {
                        write_frame(writer, &frame.meta, &frame.pixels)
                            .await
                            .map_err(io_err)?;
                    }
                }
            }
            window_state.insert(
                window.id,
                WindowSent {
                    serial: window_serial,
                    title,
                    width,
                    height,
                },
            );
        }

        current.insert(
            id,
            SentState {
                serial,
                meta,
                config,
                windows: window_state,
            },
        );
    }

    for id in known.keys() {
        if !current.contains_key(id) {
            write_control(writer, &ServerMsg::AppClosed { app: *id })
                .await
                .map_err(io_err)?;
        }
    }

    *known = current;
    Ok(())
}

fn io_err(error: CodecError) -> io::Error {
    io::Error::other(error)
}
