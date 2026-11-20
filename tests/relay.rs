//! SF-3.2.1–3.2.3：app socket ↔ wayland-server relay 测试。

use std::io::{self, IoSlice, IoSliceMut, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use litway::protocol::WaylandDir;
use litway::server::compositor::relay::spawn_relay;
use litway::server::registry::{AppRegistry, WaylandChunk};
use nix::sys::socket::{ControlMessage, ControlMessageOwned, MsgFlags, recvmsg, sendmsg};
use tokio::sync::broadcast;

const TIMEOUT: Duration = Duration::from_secs(5);

/// 构造 relay：测试持有 app 端与 wayland 端。
///
/// `(app, app_relay)` 是 app 到 relay 的连接；relay 插在 `app_relay` 上，
/// 返回 wayland-server 端。
fn make_relay() -> (UnixStream, UnixStream, Arc<AppRegistry>) {
    let (app_relay, app) = UnixStream::pair().unwrap();
    let registry = Arc::new(AppRegistry::new());
    let wayland = spawn_relay(app_relay, registry.clone(), 1).unwrap();
    (app, wayland, registry)
}

fn set_timeouts(stream: &UnixStream) {
    stream.set_read_timeout(Some(TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(TIMEOUT)).unwrap();
}

fn temp_path(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("litway-relay-{tag}-{}-{nanos}", std::process::id()))
}

/// 轮询 broadcast，避免无限阻塞。
fn recv_chunk(rx: &mut broadcast::Receiver<Arc<WaylandChunk>>) -> Arc<WaylandChunk> {
    let start = Instant::now();
    loop {
        match rx.try_recv() {
            Ok(chunk) => return chunk,
            Err(broadcast::error::TryRecvError::Empty) => {
                assert!(
                    start.elapsed() < TIMEOUT,
                    "timed out waiting for a wayland chunk"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                panic!("broadcast receiver lagged by {skipped} chunks")
            }
            Err(broadcast::error::TryRecvError::Closed) => {
                panic!("broadcast channel closed")
            }
        }
    }
}

#[test]
fn relays_bytes_in_both_directions() {
    let (mut app, mut wayland, _registry) = make_relay();
    set_timeouts(&app);
    set_timeouts(&wayland);

    app.write_all(b"hello wayland").unwrap();
    let mut buf = [0u8; 13];
    wayland.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hello wayland");

    wayland.write_all(b"hello app").unwrap();
    let mut buf = [0u8; 9];
    app.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"hello app");
}

#[test]
fn broadcasts_c2s_and_s2c_chunks() {
    let (mut app, mut wayland, registry) = make_relay();
    set_timeouts(&app);
    set_timeouts(&wayland);
    let mut rx = registry.subscribe_wayland();

    app.write_all(b"c2s bytes").unwrap();
    let chunk = recv_chunk(&mut rx);
    assert_eq!(chunk.app, 1);
    assert_eq!(chunk.dir, WaylandDir::C2s);
    assert_eq!(chunk.seq, 0);
    assert_eq!(chunk.bytes.as_ref(), b"c2s bytes");

    wayland.write_all(b"s2c bytes").unwrap();
    let chunk = recv_chunk(&mut rx);
    assert_eq!(chunk.app, 1);
    assert_eq!(chunk.dir, WaylandDir::S2c);
    assert_eq!(chunk.seq, 0);
    assert_eq!(chunk.bytes.as_ref(), b"s2c bytes");
}

#[test]
fn forwards_scm_rights_fd() {
    let (app, wayland, _registry) = make_relay();
    set_timeouts(&wayland);

    let path = temp_path("fd");
    let contents = b"fd payload";
    std::fs::write(&path, contents).unwrap();
    let file = std::fs::File::open(&path).unwrap();

    let payload = b"with-fd";
    let send_fds = [file.as_raw_fd()];
    let iov = [IoSlice::new(payload)];
    let cmsgs = [ControlMessage::ScmRights(&send_fds)];
    let sent = sendmsg::<()>(app.as_raw_fd(), &iov, &cmsgs, MsgFlags::MSG_NOSIGNAL, None).unwrap();
    assert_eq!(sent, payload.len());

    let mut buf = [0u8; 64];
    let mut cmsg_buffer = nix::cmsg_space!([RawFd; 4]);
    let (len, received_fd) = {
        let mut iov = [IoSliceMut::new(&mut buf)];
        let msg = recvmsg::<()>(
            wayland.as_raw_fd(),
            &mut iov,
            Some(&mut cmsg_buffer),
            MsgFlags::MSG_CMSG_CLOEXEC,
        )
        .unwrap();
        let len = msg.bytes;
        let mut fd = None;
        for cmsg in msg.cmsgs().unwrap() {
            if let ControlMessageOwned::ScmRights(fds) = cmsg {
                fd = fds.into_iter().next();
            }
        }
        (len, fd)
    };

    assert_eq!(&buf[..len], payload);
    let fd = received_fd.expect("relay did not forward the SCM_RIGHTS fd");
    // SAFETY：fd 是从 socket 接收来的，所有权归测试。
    let mut received = unsafe { std::fs::File::from_raw_fd(fd) };
    let mut got = Vec::new();
    received.read_to_end(&mut got).unwrap();
    assert_eq!(got, contents);

    drop(received);
    drop(file);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn propagates_eof_without_hanging() {
    let (app, mut wayland, _registry) = make_relay();
    wayland.set_read_timeout(Some(TIMEOUT)).unwrap();

    drop(app);

    let mut buf = [0u8; 16];
    match wayland.read(&mut buf) {
        Ok(0) => {}
        Ok(n) => panic!("read {n} bytes after the app end closed"),
        Err(error) => assert!(
            !matches!(
                error.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ),
            "relay did not propagate EOF (read timed out): {error}"
        ),
    }
}
