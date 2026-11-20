//! TCP 连接与 Hello/Welcome 握手。

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::client::store::ClientState;
use crate::client::wayland_dump::WaylandDump;
use crate::protocol::codec::{
    CodecError, KIND_CONTROL, KIND_FRAME, KIND_WAYLAND, MAX_FRAME_BYTES, decode_control,
    read_framed, split_frame, split_wayland, write_control,
};
use crate::protocol::{ClientMsg, PROTOCOL_VERSION, ServerMsg};
use crate::server::registry::{AppConfig, Frame};

/// 连接 server 并完成 Hello/Welcome；返回已握手的 TCP 流。
pub async fn connect(
    addr: &str,
    token: Option<String>,
    want_wayland: bool,
) -> anyhow::Result<TcpStream> {
    let mut stream = timeout(Duration::from_secs(10), TcpStream::connect(addr))
        .await
        .context("connect timed out")?
        .with_context(|| format!("failed to connect {addr}"))?;
    stream.set_nodelay(true)?;

    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token,
            want_wayland,
        },
    )
    .await
    .context("failed to send Hello")?;

    let framed = timeout(
        Duration::from_secs(10),
        read_framed(&mut stream, MAX_FRAME_BYTES),
    )
    .await
    .context("Welcome timed out")?
    .context("failed to read Welcome")?;

    if framed.kind != KIND_CONTROL {
        bail!("expected Welcome control message");
    }

    match decode_control::<ServerMsg>(&framed.body).context("bad Welcome")? {
        ServerMsg::Welcome { version } if version == PROTOCOL_VERSION => Ok(stream),
        ServerMsg::Welcome { version } => bail!("protocol version mismatch: server {version}"),
        ServerMsg::Error { code, message } => {
            bail!("server rejected connection: {code:?} {message}")
        }
        other => bail!("unexpected handshake message: {other:?}"),
    }
}

/// 持续读取 server 推送，更新本地 AppStore；连接关闭时返回 `Ok(())`。
pub async fn read_loop<R>(
    mut stream: R,
    state: Arc<ClientState>,
    wayland: Arc<WaylandDump>,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
{
    loop {
        let framed = match read_framed(&mut stream, MAX_FRAME_BYTES).await {
            Ok(framed) => framed,
            Err(CodecError::Io(error)) if error.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(());
            }
            Err(error) => return Err(error.into()),
        };

        match framed.kind {
            KIND_CONTROL => {
                let msg: ServerMsg = decode_control(&framed.body).context("bad control message")?;
                match msg {
                    ServerMsg::AppOpened { app } => {
                        state.open(app);
                    }
                    ServerMsg::AppMeta { app, app_id, title } => {
                        let slot = state.open(app);
                        let mut meta = slot.meta.lock().expect("app meta poisoned");
                        meta.app_id = app_id;
                        meta.title = title;
                    }
                    ServerMsg::AppConfig {
                        app,
                        width,
                        height,
                        fps,
                    } => {
                        let slot = state.open(app);
                        *slot.config.lock().expect("app config poisoned") =
                            AppConfig { width, height, fps };
                    }
                    ServerMsg::AppClosed { app } => {
                        state.remove(app);
                        wayland.close_app(app);
                    }
                    ServerMsg::Apps { apps } => {
                        for summary in apps {
                            let slot = state.open(summary.app);
                            let mut meta = slot.meta.lock().expect("app meta poisoned");
                            meta.app_id = summary.app_id;
                            meta.title = summary.title;
                            drop(meta);
                            *slot.config.lock().expect("app config poisoned") = AppConfig {
                                width: summary.width,
                                height: summary.height,
                                fps: summary.fps,
                            };
                        }
                    }
                    ServerMsg::Error { code, message } => {
                        bail!("server error: {code:?} {message}");
                    }
                    ServerMsg::Welcome { .. } | ServerMsg::Pong { .. } => {}
                }
            }
            KIND_FRAME => {
                let (meta, pixels) = split_frame(&framed.body).context("bad frame")?;
                let slot = state.open(meta.app);
                slot.latest.store(Some(Arc::new(Frame {
                    meta,
                    pixels: pixels.into(),
                })));
            }
            KIND_WAYLAND => {
                let (meta, bytes) = split_wayland(&framed.body).context("bad wayland chunk")?;
                wayland.on_chunk(&meta, bytes);
            }
            other => bail!("unexpected message kind {other}"),
        }
    }
}

/// 把控制命令写入 TCP；接收端关闭时返回 `Ok(())`。
pub async fn write_loop<W>(mut writer: W, mut rx: mpsc::Receiver<ClientMsg>) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
{
    while let Some(msg) = rx.recv().await {
        write_control(&mut writer, &msg)
            .await
            .context("failed to write control message")?;
    }
    Ok(())
}
