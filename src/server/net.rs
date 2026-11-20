//! TCP 通道：握手、快照、增量推流与 Wayland 透传。
//!
//! 一个连接复用所有 app；writer 订阅 registry epoch 与 wayland broadcast，
//! reader 处理 `ClientMsg` 并通过 mpsc 把响应交给 writer。

use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use calloop::channel::Sender;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::timeout;

use crate::protocol::codec::{
    CodecError, KIND_CONTROL, MAX_FRAME_BYTES, decode_control, read_framed, write_control,
    write_frame, write_wayland,
};
use crate::protocol::{AppId, AppSummary, ClientMsg, PROTOCOL_VERSION, ServerMsg, WaylandMeta};
use crate::server::compositor::CompositorCmd;
use crate::server::registry::{AppConfig, AppMeta, AppRegistry, AppState, Frame, WaylandChunk};

/// 启动 TCP accept 循环。
pub async fn serve(
    listener: TcpListener,
    registry: Arc<AppRegistry>,
    token: Option<String>,
    cmd_tx: Sender<CompositorCmd>,
) -> io::Result<()> {
    loop {
        let (stream, addr) = listener.accept().await?;
        let registry = registry.clone();
        let token = token.clone();
        let cmd_tx = cmd_tx.clone();
        tokio::spawn(async move {
            if let Err(error) = handle_connection(stream, registry, token, cmd_tx).await {
                tracing::info!(%addr, %error, "tcp 连接结束");
            }
        });
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    registry: Arc<AppRegistry>,
    token: Option<String>,
    cmd_tx: Sender<CompositorCmd>,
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
                code: crate::protocol::ErrorCode::BadMessage,
                message: "expected Hello".into(),
            },
        )
        .await;
        return Ok(());
    }

    let Ok(ClientMsg::Hello {
        version,
        token: client_token,
        want_wayland,
    }) = decode_control::<ClientMsg>(&hello.body)
    else {
        send_error(
            &mut stream,
            &ServerMsg::Error {
                code: crate::protocol::ErrorCode::BadMessage,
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
                code: crate::protocol::ErrorCode::BadVersion,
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
                code: crate::protocol::ErrorCode::Unauthorized,
                message: "bad token".into(),
            },
        )
        .await;
        return Ok(());
    }

    write_control(&mut stream, &ServerMsg::Welcome { version })
        .await
        .map_err(io_err)?;

    tracing::info!(
        want_wayland,
        apps = registry.len(),
        "tcp client handshake accepted"
    );
    let epoch_rx = registry.subscribe();
    let wayland_rx = want_wayland.then(|| registry.subscribe_wayland());

    let (read_half, write_half) = stream.into_split();
    let (control_tx, control_rx) = mpsc::channel(64);

    let writer = tokio::spawn(writer_loop(
        write_half,
        registry.clone(),
        epoch_rx,
        wayland_rx,
        control_rx,
    ));

    let result = reader_loop(read_half, registry, control_tx, cmd_tx).await;
    writer.abort();
    result
}

async fn send_error<W>(writer: &mut W, msg: &ServerMsg)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let _ = write_control(writer, msg).await;
}

async fn reader_loop(
    mut reader: OwnedReadHalf,
    registry: Arc<AppRegistry>,
    control_tx: mpsc::Sender<ServerMsg>,
    cmd_tx: Sender<CompositorCmd>,
) -> io::Result<()> {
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
                    code: crate::protocol::ErrorCode::BadMessage,
                    message: "expected control message".into(),
                })
                .await;
            break;
        }

        let Ok(msg) = decode_control::<ClientMsg>(&framed.body) else {
            let _ = control_tx
                .send(ServerMsg::Error {
                    code: crate::protocol::ErrorCode::BadMessage,
                    message: "bad control message".into(),
                })
                .await;
            break;
        };

        match msg {
            ClientMsg::Hello { .. } => {
                let _ = control_tx
                    .send(ServerMsg::Error {
                        code: crate::protocol::ErrorCode::BadMessage,
                        message: "duplicate Hello".into(),
                    })
                    .await;
                break;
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
                            code: crate::protocol::ErrorCode::BadMessage,
                            message: "invalid Configure".into(),
                        })
                        .await;
                    continue;
                }

                let Some(app_state) = registry.get(app) else {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: crate::protocol::ErrorCode::AppNotFound,
                            message: format!("app {app} not found"),
                        })
                        .await;
                    continue;
                };

                *app_state.config.lock().expect("app config poisoned") =
                    AppConfig { width, height, fps };
                registry.bump();
                let _ = cmd_tx.send(CompositorCmd::ApplyConfig(app));
                let _ = control_tx
                    .send(ServerMsg::AppConfig {
                        app,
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
            ClientMsg::Ping { nonce } => {
                let _ = control_tx.send(ServerMsg::Pong { nonce }).await;
            }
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
}

async fn writer_loop(
    mut writer: OwnedWriteHalf,
    registry: Arc<AppRegistry>,
    mut epoch_rx: watch::Receiver<u64>,
    mut wayland_rx: Option<broadcast::Receiver<Arc<WaylandChunk>>>,
    mut control_rx: mpsc::Receiver<ServerMsg>,
) -> io::Result<()> {
    tracing::info!(wayland = wayland_rx.is_some(), "tcp writer started");
    let mut known: HashMap<AppId, SentState> = HashMap::new();
    scan_and_send(&mut writer, &registry, &mut known).await?;

    loop {
        tokio::select! {
            biased;
            msg = control_rx.recv() => {
                match msg {
                    Some(msg) => write_control(&mut writer, &msg).await.map_err(io_err)?,
                    None => break,
                }
            }
            changed = epoch_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                scan_and_send(&mut writer, &registry, &mut known).await?;
            }
            chunk = recv_chunk(&mut wayland_rx) => {
                match chunk {
                    Ok(Some(chunk)) => {
                        tracing::debug!(
                            app = chunk.app,
                            dir = ?chunk.dir,
                            seq = chunk.seq,
                            len = chunk.bytes.len(),
                            "forward wayland chunk"
                        );
                        let meta = WaylandMeta {
                            app: chunk.app,
                            dir: chunk.dir,
                            seq: chunk.seq,
                            len: chunk.bytes.len() as u32,
                        };
                        write_wayland(&mut writer, &meta, &chunk.bytes).await.map_err(io_err)?;
                    }
                    Ok(None) => break,
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(skipped = n, "wayland 透传 chunk 被丢弃");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    Ok(())
}

async fn recv_chunk(
    rx: &mut Option<broadcast::Receiver<Arc<WaylandChunk>>>,
) -> Result<Option<Arc<WaylandChunk>>, broadcast::error::RecvError> {
    match rx {
        Some(rx) => Ok(Some(rx.recv().await?)),
        None => std::future::pending().await,
    }
}

async fn scan_and_send(
    writer: &mut OwnedWriteHalf,
    registry: &AppRegistry,
    known: &mut HashMap<AppId, SentState>,
) -> io::Result<()> {
    let apps = registry.list();
    let mut current: HashMap<AppId, SentState> = HashMap::with_capacity(apps.len());

    for app in apps {
        let id = app.id;
        let meta = app.meta.lock().expect("app meta poisoned").clone();
        let config = *app.config.lock().expect("app config poisoned");
        let latest: Option<Arc<Frame>> = app.latest.load_full();
        let serial = latest.as_ref().map(|frame| frame.meta.serial).unwrap_or(0);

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
                if let Some(frame) = &latest {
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
                if let Some(frame) = latest.as_ref().filter(|_| serial > sent.serial) {
                    write_frame(writer, &frame.meta, &frame.pixels)
                        .await
                        .map_err(io_err)?;
                }
            }
        }

        current.insert(
            id,
            SentState {
                serial,
                meta,
                config,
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
