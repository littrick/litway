//! app socket ↔ wayland-server socketpair 的双向 relay。
//!
//! 每个 app 两个 detached 阻塞线程：C2S 线程读 app socket、写 wayland-server 端；
//! S2C 线程反向。字节原样转发（chunk 边界 = `recvmsg` 边界），`SCM_RIGHTS`
//! fd 原样转发。
//!
//! 私有协议不传输 Wayland 字节，因此 relay 只做本地转发，不再 tee 到 TCP。

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;

use nix::errno::Errno;
use nix::sys::socket::{
    ControlMessage, ControlMessageOwned, MsgFlags, Shutdown, recvmsg, sendmsg, shutdown,
};

use crate::registry::AppState;
use crate::traffic::TrafficCounters;
use litway_protocol::AppId;

/// 读缓冲大小，也是单个 `recvmsg` 转发的最大 payload。
const CHUNK_SIZE: usize = 64 * 1024;

/// 单个 chunk 最多接受的 fd 数；ancillary buffer 按此大小分配，超出由内核
/// 通过 `MSG_CTRUNC` 报告。
const SCM_MAX_FD: usize = 16;

/// relay 方向，仅用于日志。
#[derive(Debug, Clone, Copy)]
enum Direction {
    C2s,
    S2c,
}

impl Direction {
    fn name(self) -> &'static str {
        match self {
            Self::C2s => "litway-relay-c2s",
            Self::S2c => "litway-relay-s2c",
        }
    }
}

/// 在接受的 app socket 与 `wayland-server` 之间插入 relay。
///
/// 创建 `UnixStream::pair()`，返回 wayland-server 端（阻塞，可直接交给
/// `DisplayHandle::insert_client`）。这里会把 app socket 切回阻塞模式，
/// 因为 relay 使用阻塞 `recvmsg`/`sendmsg`；随后两个 detached 线程双向搬运
/// 字节与 fd。
pub fn spawn_relay(
    app: UnixStream,
    app_id: AppId,
    app_state: Arc<AppState>,
    traffic: Arc<TrafficCounters>,
) -> io::Result<UnixStream> {
    let (relay_end, wayland_end) = UnixStream::pair()?;

    // acceptor 可能把 app socket 留成 nonblocking；relay 需要阻塞模式。
    app.set_nonblocking(false)?;
    relay_end.set_nonblocking(false)?;
    wayland_end.set_nonblocking(false)?;

    // C2S：读 app socket，写 relay 端。
    spawn_direction(
        app.try_clone()?,
        relay_end.try_clone()?,
        app_id,
        Direction::C2s,
        app_state.clone(),
        traffic.clone(),
    )?;
    // S2C：读 relay 端，写 app socket。
    spawn_direction(relay_end, app, app_id, Direction::S2c, app_state, traffic)?;

    Ok(wayland_end)
}

/// 启动一个方向。线程持有两个 socket 句柄（一读一写），退出时 shutdown
/// 两侧，唤醒对向线程。
fn spawn_direction(
    reader: UnixStream,
    writer: UnixStream,
    app_id: AppId,
    dir: Direction,
    app_state: Arc<AppState>,
    traffic: Arc<TrafficCounters>,
) -> io::Result<()> {
    std::thread::Builder::new()
        .name(dir.name().into())
        .spawn(move || {
            match relay_direction(&reader, &writer, dir, &app_state, &traffic) {
                Ok(()) => tracing::debug!(app = app_id, ?dir, "relay 方向关闭"),
                Err(error) => {
                    tracing::debug!(app = app_id, ?dir, %error, "relay 方向失败");
                }
            }
            // 唤醒对向线程，并告知两端 app 已断开。
            let _ = shutdown(reader.as_raw_fd(), Shutdown::Both);
            let _ = shutdown(writer.as_raw_fd(), Shutdown::Both);
        })
        .map(|_handle| ())
}

/// 单向搬运，直到 EOF 或错误。
fn relay_direction(
    reader: &UnixStream,
    writer: &UnixStream,
    dir: Direction,
    app_state: &AppState,
    traffic: &TrafficCounters,
) -> io::Result<()> {
    let mut buffer = vec![0u8; CHUNK_SIZE];
    let mut cmsg_buffer = nix::cmsg_space!([RawFd; SCM_MAX_FD]);

    loop {
        let (len, fds) = match receive(reader, &mut buffer, &mut cmsg_buffer) {
            Ok(received) => received,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        // stream socket 用 0 长度读表示 EOF；Wayland 不会发送纯 fd 消息。
        if len == 0 {
            return Ok(());
        }

        match dir {
            Direction::C2s => {
                traffic.add_app_to_server(len as u64);
                app_state
                    .app_to_server
                    .fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
            }
            Direction::S2c => {
                traffic.add_server_to_app(len as u64);
                app_state
                    .server_to_app
                    .fetch_add(len as u64, std::sync::atomic::Ordering::Relaxed);
            }
        }
        send_chunk(writer, &buffer[..len], &fds)?;
        // `fds` 在这里 drop：内核在 sendmsg 时已经复制过它们。
    }
}

/// 一次 `recvmsg`，返回字节数与收到的 fd（已转成 `OwnedFd`）。
fn receive(
    reader: &UnixStream,
    buffer: &mut [u8],
    cmsg_buffer: &mut [u8],
) -> io::Result<(usize, Vec<OwnedFd>)> {
    let mut iov = [io::IoSliceMut::new(buffer)];
    let msg = recvmsg::<()>(
        reader.as_raw_fd(),
        &mut iov,
        Some(cmsg_buffer),
        MsgFlags::MSG_CMSG_CLOEXEC,
    )
    .map_err(io::Error::from)?;

    let len = msg.bytes;
    let mut fds: Vec<OwnedFd> = Vec::new();
    // 如果 ancillary buffer 截断了消息（`MSG_CTRUNC`），`cmsgs()` 会返回 ENOBUFS，
    // 以此拒绝超量 fd。
    for cmsg in msg.cmsgs().map_err(io::Error::from)? {
        if let ControlMessageOwned::ScmRights(raw) = cmsg {
            for fd in raw {
                // SAFETY：`recvmsg` 已把 fd 所有权转给我们；后续交给 `sendmsg`
                // 或由 `OwnedFd` 的 Drop 关闭。
                fds.push(unsafe { OwnedFd::from_raw_fd(fd) });
            }
        }
    }
    if fds.len() > SCM_MAX_FD {
        return Err(io::Error::other("SCM_RIGHTS 中的 fd 过多"));
    }

    Ok((len, fds))
}

/// 转发 `bytes`，处理部分写。fd 只跟随第一段发送，因为内核把它们绑定到
/// 第一个字节上。
fn send_chunk(writer: &UnixStream, mut bytes: &[u8], fds: &[OwnedFd]) -> io::Result<()> {
    let mut first = true;
    while !bytes.is_empty() {
        let raw_fds: Vec<RawFd> = if first {
            fds.iter().map(AsRawFd::as_raw_fd).collect()
        } else {
            Vec::new()
        };
        let cmsgs = if raw_fds.is_empty() {
            Vec::new()
        } else {
            vec![ControlMessage::ScmRights(raw_fds.as_slice())]
        };

        let iov = [io::IoSlice::new(bytes)];
        let sent = match sendmsg::<()>(
            writer.as_raw_fd(),
            &iov,
            &cmsgs,
            MsgFlags::MSG_NOSIGNAL,
            None,
        ) {
            Ok(sent) => sent,
            Err(Errno::EINTR) => continue,
            Err(error) => return Err(error.into()),
        };
        if sent == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "sendmsg 没有写入任何字节",
            ));
        }

        bytes = &bytes[sent..];
        first = false;
    }
    Ok(())
}
