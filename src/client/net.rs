//! TCP 连接与 Hello/Welcome 握手。

use std::time::Duration;

use anyhow::{Context, bail};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::protocol::codec::{
    KIND_CONTROL, MAX_FRAME_BYTES, decode_control, read_framed, write_control,
};
use crate::protocol::{ClientMsg, PROTOCOL_VERSION, ServerMsg};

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
