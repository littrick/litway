//! TCP 通道：握手、快照与增量推流。
//!
//! 一个连接复用所有 app；writer 订阅 registry epoch，
//! reader 处理 `ClientMsg` 并通过 mpsc 把响应交给 writer。

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use calloop::channel::Sender;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use tokio::io::unix::AsyncFd;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::time::{MissedTickBehavior, interval, timeout};
use tracing::Instrument;

use crate::compositor::CompositorCmd;
#[cfg(not(target_env = "musl"))]
use litway_video::{EncodeFrame, EncodeOutput, EncodedPacket, VideoEncoder};

#[cfg(not(target_env = "musl"))]
type EncoderMap = HashMap<WindowId, Option<Box<dyn VideoEncoder>>>;
#[cfg(target_env = "musl")]
type EncoderMap = ();
#[cfg(not(target_env = "musl"))]
type VideoJob = tokio::task::JoinHandle<(Box<dyn VideoEncoder>, EncodeOutput)>;

/// 一次 scan 中待发送的视频帧。H.264 编码以 spawn_blocking 并发执行，
/// 全部启动后再统一等待并写 TCP，避免 8 窗口时串行编码拖慢帧率。
enum PendingVideo {
    Raw {
        meta: FrameMeta,
        pixels: Arc<Vec<u8>>,
        window: Option<Arc<WindowState>>,
    },
    #[cfg(not(target_env = "musl"))]
    Encoded {
        meta: FrameMeta,
        window: Option<Arc<WindowState>>,
        handle: VideoJob,
    },
}

use crate::metrics;
use crate::registry::{
    AppConfig, AppMeta, AppRegistry, Frame, SessionId, SessionOutput,
    SessionTrafficCounters, WindowRequest, WindowState, WindowSyncState,
};
use crate::session::SessionManager;
use crate::traffic::TrafficCounters;
#[cfg(not(target_env = "musl"))]
use litway_protocol::FrameCodec;
use litway_protocol::codec::{
    AUDIO_CHUNK_BYTES, CodecError, KIND_CONTROL, KIND_STDIO, MAX_FRAME_BYTES, STDIO_STDERR,
    STDIO_STDIN, STDIO_STDOUT, decode_control, read_framed, split_stdio, write_audio,
    write_control, write_frame, write_stdio,
};
use litway_protocol::{
    AppId, AudioCodec, ClientMsg, CursorShape, ErrorCode, FrameMeta, ImeState,
    PROTOCOL_VERSION, ServerMsg, WindowId,
};

static NEXT_CLIENT_ID: AtomicU64 = AtomicU64::new(1);

/// writer 的串行输出事件；LaunchExited 也走这里，保证排在 stdio 之后。
enum WriterEvent {
    Stdio { stream: u8, data: Vec<u8> },
    Control(ServerMsg),
}

/// 采集到的一块音频；由独立的 audio writer 任务直接写 TCP。
struct AudioChunk {
    codec: AudioCodec,
    data: Vec<u8>,
}

/// 音频通道事件：PCM 块或静音状态切换。
///
/// 两者走同一队列，保证先写完 hangover 音频再通知 client 静音，
/// 不会出现“控制消息先到、残余音频后到”导致的误 underrun。
enum AudioEvent {
    Pcm(AudioChunk),
    Active(bool),
}

/// APP 的输入端：普通管道或 PTY master。
enum AppInput {
    Pipe(tokio::process::ChildStdin),
    Pty(AsyncFd<OwnedFd>),
}

impl AppInput {
    async fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        match self {
            Self::Pipe(stdin) => stdin.write_all(data).await,
            Self::Pty(fd) => {
                while !data.is_empty() {
                    let mut guard = fd.writable().await?;
                    match guard.try_io(|inner| {
                        nix::unistd::write(inner, data)
                            .map_err(|error| io::Error::from_raw_os_error(error as i32))
                    }) {
                        Ok(Ok(0)) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "pty write returned 0",
                            ));
                        }
                        Ok(Ok(n)) => data = &data[n..],
                        Ok(Err(error)) => return Err(error),
                        Err(_would_block) => continue,
                    }
                }
                Ok(())
            }
        }
    }

    fn resize(&self, rows: u16, cols: u16) -> io::Result<()> {
        let Self::Pty(fd) = self else {
            return Ok(());
        };
        let winsize = nix::libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe { nix::libc::ioctl(fd.as_raw_fd(), nix::libc::TIOCSWINSZ, &winsize) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

/// `--listen` 的目标：TCP 地址或本地 unix socket 路径（`unix:/path`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenTarget {
    Tcp(String),
    Unix(std::path::PathBuf),
}

/// 解析 `--listen`；`unix:` 前缀表示本地 unix socket。
pub fn parse_listen(value: &str) -> ListenTarget {
    match value.strip_prefix("unix:") {
        Some(path) => ListenTarget::Unix(std::path::PathBuf::from(path)),
        None => ListenTarget::Tcp(value.to_string()),
    }
}

/// 会话是否跳过编码：client 的显式 `encode` 优先；缺省时本地 unix
/// socket 不编码，TCP 编码。
fn session_raw_only(local: bool, client_encode: Option<bool>) -> bool {
    client_encode.map(|encode| !encode).unwrap_or(local)
}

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
        stream.set_nodelay(true)?;
        spawn_session(
            stream,
            format!("tcp {addr}"),
            false,
            registry.clone(),
            token.clone(),
            cmd_tx.clone(),
            sessions.clone(),
        );
    }
}

/// 启动本地 unix socket accept 循环。
///
/// 本地连接默认走“不编码”路径；client 在 Hello 里显式 `encode` 时以
/// client 的意愿为准。
pub async fn serve_unix(
    listener: UnixListener,
    registry: Arc<AppRegistry>,
    token: Option<String>,
    cmd_tx: Sender<CompositorCmd>,
    sessions: Option<Arc<SessionManager>>,
) -> io::Result<()> {
    loop {
        let (stream, _addr) = listener.accept().await?;
        spawn_session(
            stream,
            "unix".to_string(),
            true,
            registry.clone(),
            token.clone(),
            cmd_tx.clone(),
            sessions.clone(),
        );
    }
}

/// 服务一条 stdio 连接（SSH 模式），不进入 accept 循环。
///
/// stdio 走 SSH，视为远端连接（`local=false`），默认编码；client 仍可在
/// Hello 里显式指定 encode。
pub async fn serve_stdio<S>(
    stream: S,
    registry: Arc<AppRegistry>,
    token: Option<String>,
    cmd_tx: Sender<CompositorCmd>,
    sessions: Option<Arc<SessionManager>>,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
    let result = handle_connection(
        stream,
        client_id,
        registry.clone(),
        token,
        cmd_tx,
        sessions,
        false,
    )
    .await;
    if let Some(stream) = registry.trace_stream() {
        stream.stop_if_owner(client_id);
    }
    result
}

/// 为一条连接起任务；`local` 表示本地 unix socket，仅用于决定默认编码。
fn spawn_session<S>(
    stream: S,
    peer: String,
    local: bool,
    registry: Arc<AppRegistry>,
    token: Option<String>,
    cmd_tx: Sender<CompositorCmd>,
    sessions: Option<Arc<SessionManager>>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let client_id = NEXT_CLIENT_ID.fetch_add(1, Ordering::Relaxed);
    tokio::spawn(async move {
        let result = handle_connection(
            stream,
            client_id,
            registry.clone(),
            token,
            cmd_tx,
            sessions,
            local,
        )
        .await;
        if let Some(stream) = registry.trace_stream() {
            stream.stop_if_owner(client_id);
        }
        if let Err(error) = result {
            tracing::info!(%peer, %error, "客户端连接结束");
        }
    });
}

async fn handle_connection<S>(
    mut stream: S,
    client_id: SessionId,
    registry: Arc<AppRegistry>,
    token: Option<String>,
    cmd_tx: Sender<CompositorCmd>,
    sessions: Option<Arc<SessionManager>>,
    local: bool,
) -> io::Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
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
        encode: client_encode,
        width: client_width,
        height: client_height,
        fps: client_fps,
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
    // 环境快照紧跟 Welcome：client HUD 用它显示 GPU/编码后端/音频能力。
    if let Some(env) = registry.server_env() {
        write_control(&mut stream, &ServerMsg::ServerEnv { env })
            .await
            .map_err(io_err)?;
    }

    // client 显式给出的尺寸/帧率必须合法；越界直接拒绝，避免把
    // 尺寸为 0 的配置带进合成器。
    let bad_dimension = |value: Option<u32>| {
        value.is_some_and(|value| value == 0 || value > litway_protocol::codec::MAX_DIMENSION)
    };
    let fps_out_of_range = |value: Option<u16>| value.is_some_and(|value| !(1..=240).contains(&value));
    if bad_dimension(client_width) || bad_dimension(client_height) || fps_out_of_range(client_fps) {
        send_error(
            &mut stream,
            &ServerMsg::Error {
                code: litway_protocol::ErrorCode::BadMessage,
                message: "invalid Hello output config".into(),
            },
        )
        .await;
        return Ok(());
    }

    // client 显式指定 encode 时优先，否则本地 socket 默认 raw、TCP 默认编码。
    let raw_only = session_raw_only(local, client_encode);
    // 记录会话配置：client 显式尺寸/帧率、传输类型与编码路径。
    registry.set_session_output(
        client_id,
        SessionOutput {
            local,
            width: client_width,
            height: client_height,
            fps: client_fps,
        },
    );
    tracing::info!(
        apps = registry.len(),
        local,
        client_encode,
        raw_only,
        "客户端握手成功"
    );
    let epoch_rx = registry.subscribe();

    let (read_half, write_half) = tokio::io::split(stream);
    let (control_tx, control_rx) = mpsc::channel(64);
    // stdio 数据与帧共用 writer，避免并发写导致 framing 交错。
    let (stdio_tx, stdio_rx) = mpsc::channel(64);
    let traffic = registry.traffic.clone();
    let session_traffic = registry.session_traffic(client_id);
    let registry_cleanup = registry.clone();

    // 音频用独立的 writer 任务，和视频/控制共享同一把写锁。视频编码在
    // writer 里是同步的；多窗口时如果音频也排在同一条队列后面会被饿死。
    let shared_writer = Arc::new(tokio::sync::Mutex::new(CountingWriter {
        inner: write_half,
        traffic: traffic.clone(),
        session: session_traffic.clone(),
    }));
    // trace 走独立 unbounded 队列：控制通道满时不能丢 begin/end，
    // 否则 server span 会大量残缺（release/4K 下常见）。
    let (trace_tx, trace_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(trace_writer_loop(shared_writer.clone(), trace_rx));
    let writer = tokio::spawn(writer_loop(
        shared_writer.clone(),
        registry.clone(),
        client_id,
        epoch_rx,
        control_rx,
        stdio_rx,
        raw_only,
    ));

    // APP 音频从 server 的默认 sink monitor 采集，经独立 audio writer 推给
    // client。client 发送 SetAudio 后才真正启动采集，避免无音频客户端白跑。
    let (audio_start_tx, audio_start_rx) = mpsc::channel::<bool>(1);
    // 5 秒音频缓冲：多窗口时 writer 偶尔会被视频写阻塞，用队列吸收抖动；
    // 音频由独立 writer 发送，不再排在 H.264 编码后面。
    let (audio_tx, audio_rx) = mpsc::channel::<AudioEvent>(512);
    let audio_writer = tokio::spawn(audio_writer(audio_rx, shared_writer));
    let audio_task = tokio::spawn(capture_audio(audio_tx, audio_start_rx));

    let result = reader_loop(
        CountingReader {
            inner: read_half,
            traffic,
            session: session_traffic,
        },
        registry,
        client_id,
        control_tx,
        trace_tx,
        stdio_tx,
        audio_start_tx,
        cmd_tx,
        sessions.clone(),
        raw_only,
    )
    .await;
    writer.abort();
    audio_task.abort();
    audio_writer.abort();
    if let Some(sessions) = &sessions {
        sessions.remove(client_id);
    }
    registry_cleanup.remove_session_traffic(client_id);
    registry_cleanup.remove_session_output(client_id);
    result
}

async fn send_error<W>(writer: &mut W, msg: &ServerMsg)
where
    W: tokio::io::AsyncWrite + Unpin,
{
    let _ = write_control(writer, msg).await;
}

#[allow(clippy::too_many_arguments)]
async fn reader_loop<R>(
    mut reader: R,
    registry: Arc<AppRegistry>,
    client_id: SessionId,
    control_tx: mpsc::Sender<ServerMsg>,
    trace_tx: mpsc::UnboundedSender<Vec<u8>>,
    stdio_tx: mpsc::Sender<WriterEvent>,
    audio_start_tx: mpsc::Sender<bool>,
    cmd_tx: Sender<CompositorCmd>,
    sessions: Option<Arc<SessionManager>>,
    raw_only: bool,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut pids: Vec<i32> = Vec::new();
    let mut launched = false;
    let mut child_stdin: Option<AppInput> = None;

    loop {
        let framed = match read_framed(&mut reader, MAX_FRAME_BYTES).await {
            Ok(framed) => framed,
            Err(CodecError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => {
                tracing::debug!(%error, "tcp reader error");
                break;
            }
        };

        if framed.kind == KIND_STDIO {
            let Ok((stream, data)) = split_stdio(&framed.body) else {
                let _ = control_tx
                    .send(ServerMsg::Error {
                        code: litway_protocol::ErrorCode::BadMessage,
                        message: "bad stdio message".into(),
                    })
                    .await;
                break;
            };
            if stream != STDIO_STDIN {
                let _ = control_tx
                    .send(ServerMsg::Error {
                        code: litway_protocol::ErrorCode::BadMessage,
                        message: "client may only send stdin".into(),
                    })
                    .await;
                break;
            }
            if !data.is_empty() {
                match child_stdin.as_mut() {
                    Some(stdin) => {
                        if let Err(error) = stdin.write(data).await {
                            tracing::debug!(%error, "failed to write app stdin");
                            child_stdin = None;
                        }
                    }
                    None => {
                        tracing::debug!("app stdin is closed; dropping input");
                    }
                }
            } else {
                // 空 stdin chunk 表示 client 侧 EOF。PTY 下发送 EOT，
                // 让行规程产生 EOF；管道直接关闭写端。
                if let Some(input @ AppInput::Pty(_)) = child_stdin.as_mut() {
                    let _ = input.write(&[0x04]).await;
                }
                child_stdin = None;
            }
            continue;
        }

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
            ClientMsg::Launch { command, tty, term } => {
                if launched {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: ErrorCode::BadMessage,
                            message: "session already launched".into(),
                        })
                        .await;
                    continue;
                }
                let Some(sessions) = &sessions else {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: ErrorCode::BadMessage,
                            message: "launch is not enabled on this server".into(),
                        })
                        .await;
                    continue;
                };
                match sessions.launch(client_id, command, tty, term).await {
                    Ok(spawned) => {
                        let mut child = spawned.child;
                        let pty_ready = match spawned.pty_master {
                            Some(master) => match split_pty(master) {
                                Ok((read, write)) => {
                                    child_stdin = Some(AppInput::Pty(write));
                                    Ok(vec![tokio::spawn(relay_pty(
                                        read,
                                        STDIO_STDOUT,
                                        stdio_tx.clone(),
                                    ))])
                                }
                                Err(error) => Err(error),
                            },
                            None => {
                                child_stdin = child.stdin.take().map(AppInput::Pipe);
                                let mut relays = Vec::new();
                                if let Some(stdout) = child.stdout.take() {
                                    relays.push(tokio::spawn(relay_stdio(
                                        stdout,
                                        STDIO_STDOUT,
                                        stdio_tx.clone(),
                                    )));
                                }
                                if let Some(stderr) = child.stderr.take() {
                                    relays.push(tokio::spawn(relay_stdio(
                                        stderr,
                                        STDIO_STDERR,
                                        stdio_tx.clone(),
                                    )));
                                }
                                Ok(relays)
                            }
                        };

                        let relays = match pty_ready {
                            Ok(relays) => relays,
                            Err(error) => {
                                tracing::warn!(client = client_id, %error, "failed to set up pty");
                                let _ = child.start_kill();
                                if let Some(pid) = child.id() {
                                    crate::reaper::untrack(pid as i32);
                                }
                                let _ = control_tx
                                    .send(ServerMsg::Error {
                                        code: ErrorCode::Internal,
                                        message: format!("pty setup failed: {error}"),
                                    })
                                    .await;
                                child_stdin = None;
                                continue;
                            }
                        };

                        launched = true;
                        let pid = child.id().map(|pid| pid as i32).unwrap_or(0);
                        tracing::info!(
                            client = client_id,
                            pid,
                            pty = matches!(&child_stdin, Some(AppInput::Pty(_))),
                            "sandbox app spawned"
                        );
                        pids.push(pid);

                        let exited_tx = stdio_tx.clone();
                        tokio::spawn(async move {
                            let status = child.wait().await;
                            crate::reaper::untrack(pid);
                            // 先尽量排空 stdout/stderr，避免 LaunchExited 抢在
                            // 最后一段输出之前到达 client；孙进程长期占用管道时
                            // 最多等 1 秒，不阻塞会话退出。
                            let _ = timeout(Duration::from_secs(1), async {
                                for relay in relays {
                                    let _ = relay.await;
                                }
                            })
                            .await;
                            let code = status.ok().and_then(|status| status.code());
                            // 与 stdio 同队列，writer 按 FIFO 写出。
                            let _ = exited_tx
                                .send(WriterEvent::Control(ServerMsg::LaunchExited {
                                    session: client_id,
                                    code,
                                }))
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
            ClientMsg::PointerAxis {
                window,
                axis,
                value,
            } => {
                if let Some(sessions) = &sessions {
                    sessions.send_cmd(
                        client_id,
                        CompositorCmd::PointerAxis {
                            window,
                            axis,
                            value,
                        },
                    );
                }
            }
            ClientMsg::ImePreedit {
                window,
                text,
                cursor_begin,
                cursor_end,
            } => {
                if let Some(sessions) = &sessions {
                    sessions.send_cmd(
                        client_id,
                        CompositorCmd::ImePreedit {
                            window,
                            text,
                            cursor_begin,
                            cursor_end,
                        },
                    );
                }
            }
            ClientMsg::ImeCommit { window, text } => {
                if let Some(sessions) = &sessions {
                    sessions.send_cmd(client_id, CompositorCmd::ImeCommit { window, text });
                }
            }
            ClientMsg::ClipboardSet { mime, data } => {
                // client 的本地剪贴板成为新的 selection（owner 为 None 表示
                // 来自 client）。内容未变化时不递增版本号，避免双向回声。
                let unchanged = registry
                    .clipboard_content()
                    .is_some_and(|content| content.mime == mime && content.data == data);
                if !unchanged {
                    registry.set_clipboard_content(None, mime, data);
                    registry.notify_clipboard_changed();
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

                // client 显式配置优先级最高：原样生效，不套用默认上限。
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
                // APP 通过 xdg_toplevel 声明的 min/max 同样约束显式配置。
                let (width, height) = window_state.clamp_size(width, height);
                // client 显式配置优先级最高：原样生效。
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
                    // 窗口可能刚被 APP 关闭（全屏/最大化切换会重建
                    // toplevel）。这是正常竞态，不能当成致命错误。
                    tracing::debug!(window, "WindowResize for vanished window; ignored");
                    continue;
                };
                // 用户拖动本地窗口时也要遵守 APP 的 min/max；回给 client
                // 的 WindowConfig 使用夹紧后的尺寸。
                let (width, height) = window_state.clamp_size(width, height);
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
            ClientMsg::WindowAction {
                window,
                maximized,
                fullscreen,
                minimized,
            } => {
                let Some((app, window_state)) = registry.find_window(window) else {
                    tracing::debug!(window, "window action for unknown window");
                    continue;
                };
                // 用户意图：更新 APP 的 requested 状态，并让 compositor
                // 用带 maximized/fullscreen 的 configure 同步给 APP。
                let requested = WindowSyncState {
                    maximized,
                    fullscreen,
                    minimized,
                };
                window_state.set_requested(requested);
                if let Some(cmd_tx) = &app.cmd_tx {
                    let _ = cmd_tx.send(CompositorCmd::SyncWindowState {
                        window,
                        maximized,
                        fullscreen,
                    });
                }
                tracing::info!(window, app = app.id, ?requested, "user window action");
            }
            ClientMsg::WindowState {
                window,
                maximized,
                fullscreen,
                minimized,
            } => {
                let Some((app, window_state)) = registry.find_window(window) else {
                    continue;
                };
                let confirmed = WindowSyncState {
                    maximized,
                    fullscreen,
                    minimized,
                };
                let requested = window_state.requested();
                window_state.set_confirmed(confirmed);
                if confirmed != requested {
                    // APP 的请求优先：这可能是 client 还没应用完的瞬时状态。
                    // 由周期同步重发请求，超过重试次数后才接受 client 状态；
                    // 这里立即覆盖 requested 会让全屏/最大化切换来回翻转。
                    tracing::debug!(
                        window,
                        app = app.id,
                        ?requested,
                        ?confirmed,
                        "client window state not yet applied"
                    );
                }
            }
            ClientMsg::CloseWindow { window } => {
                if let Some(sessions) = &sessions {
                    sessions.send_cmd(client_id, CompositorCmd::CloseWindow { window });
                } else if let Some((app, _)) = registry.find_window(window)
                    && let Some(cmd_tx) = &app.cmd_tx
                {
                    let _ = cmd_tx.send(CompositorCmd::CloseWindow { window });
                }
            }
            ClientMsg::TerminalResize { rows, cols } => {
                if rows == 0 || cols == 0 {
                    continue;
                }
                if let Some(input) = &child_stdin
                    && let Err(error) = input.resize(rows, cols)
                {
                    tracing::debug!(%error, "failed to resize pty");
                }
            }
            ClientMsg::SetAudio { enabled, opus } => {
                // 本地 unix socket 默认不走网络，音频强制 raw，省掉 Opus 编码。
                let use_opus = opus && !raw_only;
                tracing::info!(enabled, opus, raw_only, use_opus, "client audio request");
                if enabled {
                    let _ = audio_start_tx.try_send(use_opus);
                }
            }
            ClientMsg::GetTraffic => {
                let mut traffic = registry.traffic_snapshot();
                // 字节数返回实时值；速度沿用最近一次 2s 采样。
                if let Some(latest) = registry.traffic_latest() {
                    traffic.app_to_server_bps = latest.app_to_server_bps;
                    traffic.server_to_app_bps = latest.server_to_app_bps;
                    traffic.client_to_server_bps = latest.client_to_server_bps;
                    traffic.server_to_client_bps = latest.server_to_client_bps;
                }
                let _ = control_tx.send(ServerMsg::Traffic { traffic }).await;
            }
            ClientMsg::Ping { nonce, client_ns } => {
                let server_recv_ns = litway_trace::now_ns();
                let server_send_ns = litway_trace::now_ns();
                let _ = control_tx
                    .send(ServerMsg::Pong {
                        nonce,
                        client_ns,
                        server_recv_ns,
                        server_send_ns,
                    })
                    .await;
            }
            ClientMsg::TraceStart { server_base_ns } => {
                let Some(stream) = registry.trace_stream() else {
                    continue;
                };
                let sink_tx = trace_tx.clone();
                let sink: std::sync::Arc<dyn Fn(Vec<u8>) + Send + Sync> =
                    std::sync::Arc::new(move |data: Vec<u8>| {
                        // unbounded：不丢 trace；tracing 回调里也不能 await。
                        let _ = sink_tx.send(data);
                    });
                stream.start(client_id, server_base_ns, sink);
                tracing::info!(session = client_id, "trace streaming enabled");
            }
            ClientMsg::SessionFps { fps } => {
                if !(1..=240).contains(&fps) {
                    let _ = control_tx
                        .send(ServerMsg::Error {
                            code: ErrorCode::BadMessage,
                            message: format!("invalid SessionFps {fps}"),
                        })
                        .await;
                    continue;
                }
                if let Some(sessions) = &sessions {
                    sessions.send_cmd(client_id, CompositorCmd::SetSessionFps { fps });
                } else {
                    let _ = cmd_tx.send(CompositorCmd::SetSessionFps { fps });
                }
                tracing::info!(client = client_id, fps, "session fps cap");
            }
            ClientMsg::SessionLatency { session, rtt_us } => {
                // 只接受本连接所属 session 的延迟，避免 client 伪报别人的。
                if session == client_id {
                    registry.session_traffic(session).set_latency(rtt_us);
                } else {
                    tracing::debug!(
                        session,
                        client = client_id,
                        "session latency for another session; ignoring"
                    );
                }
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

fn nonblocking(fd: OwnedFd) -> io::Result<OwnedFd> {
    let flags = fcntl(&fd, FcntlArg::F_GETFL)
        .map_err(|error| io::Error::from_raw_os_error(error as i32))?;
    let flags = OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK;
    fcntl(&fd, FcntlArg::F_SETFL(flags))
        .map_err(|error| io::Error::from_raw_os_error(error as i32))?;
    Ok(fd)
}

/// 为读、写各复制一份 nonblocking master fd。
fn split_pty(master: OwnedFd) -> io::Result<(AsyncFd<OwnedFd>, AsyncFd<OwnedFd>)> {
    let read = nonblocking(master.try_clone()?)?;
    let write = nonblocking(master)?;
    // OwnedFd 在 AsyncFd 生命周期内保持有效，满足 register 的安全约束。
    let read = unsafe { AsyncFd::register(read) }.map_err(io::Error::from)?;
    let write = unsafe { AsyncFd::register(write) }.map_err(io::Error::from)?;
    Ok((read, write))
}

/// server 可用的音频采集命令；按顺序尝试第一个能启动的。
const CAPTURE_COMMANDS: &[(&str, &[&str])] = &[
    (
        "pw-record",
        &[
            "--target=@DEFAULT_AUDIO_SINK@",
            "--format=s16",
            "--rate=48000",
            "--channels=2",
            "--latency=10ms",
            "-",
        ],
    ),
    (
        "parec",
        &[
            "--device=@DEFAULT_MONITOR@",
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--raw",
            "--latency-msec=10",
        ],
    ),
    (
        "pacat",
        &[
            "--device=@DEFAULT_MONITOR@",
            "--format=s16le",
            "--rate=48000",
            "--channels=2",
            "--raw",
            "--latency-msec=10",
        ],
    ),
];

/// 静音判定阈值：10ms 块的 RMS（s16 幅度）。默认 32，约 -60 dBFS；
/// 可用 `LITWAY_AUDIO_SILENCE_RMS` 覆盖，便于按设备噪声调参。
const SILENCE_RMS: u32 = 32;
/// 连续静音超过多少块后停止发送（10ms/块）。30 块 = 300ms 尾音。
const SILENCE_HANGOVER_CHUNKS: u32 = 30;

fn silence_rms_threshold() -> u32 {
    std::env::var("LITWAY_AUDIO_SILENCE_RMS")
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(SILENCE_RMS)
}

/// 计算一块 s16le 交错立体声的 RMS。
fn chunk_rms(pcm: &[u8]) -> u32 {
    let samples = pcm.as_chunks::<2>().0;
    if samples.is_empty() {
        return 0;
    }
    let sum: u64 = samples
        .iter()
        .map(|sample| {
            let value = i64::from(i16::from_le_bytes(*sample));
            (value * value) as u64
        })
        .sum();
    (sum as f64 / samples.len() as f64).sqrt() as u32
}

/// 静音门控：连续静音超过 hangover 后停止发送，声音恢复时立即发送。
#[derive(Debug)]
struct SilenceGate {
    threshold_rms: u32,
    hangover_chunks: u32,
    silent_run: u32,
    muted: bool,
}

impl SilenceGate {
    fn new(threshold_rms: u32, hangover_chunks: u32) -> Self {
        Self {
            threshold_rms,
            hangover_chunks,
            silent_run: 0,
            muted: false,
        }
    }

    /// 更新一块 PCM 的判定，返回 (是否发送本块, 活跃状态变化)。
    fn update(&mut self, rms: u32) -> (bool, Option<bool>) {
        if rms >= self.threshold_rms {
            self.silent_run = 0;
            if self.muted {
                self.muted = false;
                return (true, Some(true));
            }
            (true, None)
        } else {
            self.silent_run = self.silent_run.saturating_add(1);
            if !self.muted && self.silent_run > self.hangover_chunks {
                self.muted = true;
                (false, Some(false))
            } else {
                (!self.muted, None)
            }
        }
    }

    fn is_muted(&self) -> bool {
        self.muted
    }
}

/// server 是否具备音频采集条件：PATH 中有采集程序，且能找到
/// Pulse/PipeWire socket。握手时随 `ServerEnv` 发给 client 显示在 HUD。
pub fn audio_capture_available() -> bool {
    capture_program_available() && audio_socket_available()
}

fn capture_program_available() -> bool {
    use std::os::unix::fs::PermissionsExt;

    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    CAPTURE_COMMANDS.iter().any(|(program, _)| {
        std::env::split_paths(&paths).any(|dir| {
            dir.join(program).metadata().is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        })
    })
}

fn audio_socket_available() -> bool {
    let uid = unsafe { nix::libc::getuid() };
    let mut dirs = Vec::new();
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        dirs.push(std::path::PathBuf::from(dir));
    }
    dirs.push(std::path::PathBuf::from(format!("/run/user/{uid}")));
    dirs.into_iter()
        .any(|dir| dir.join("pulse/native").exists() || dir.join("pipewire-0").exists())
}

/// 从 server 的默认音频 sink monitor 采集 PCM，推给当前 client。
async fn capture_audio(tx: mpsc::Sender<AudioEvent>, mut start_rx: mpsc::Receiver<bool>) {
    let use_opus = tokio::select! {
        _ = tx.closed() => return,
        started = start_rx.recv() => match started {
            Some(use_opus) => use_opus,
            None => return,
        },
    };

    let audio_runtime = crate::sandbox::audio_runtime_dir();
    let mut child = None;
    for (program, args) in CAPTURE_COMMANDS {
        let mut command = tokio::process::Command::new(program);
        command
            .args(*args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(runtime) = &audio_runtime {
            command.env("PIPEWIRE_RUNTIME_DIR", runtime);
            command.env("XDG_RUNTIME_DIR", runtime);
            let pulse = runtime.join("pulse/native");
            if pulse.exists() {
                command.env("PULSE_SERVER", format!("unix:{}", pulse.display()));
            }
        }
        match command.spawn() {
            Ok(spawned) => {
                tracing::info!(program, use_opus, "audio capture started");
                child = Some(spawned);
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::warn!(program, %error, "failed to start audio capture");
            }
        }
    }
    let Some(mut child) = child else {
        tracing::info!("audio capture unavailable; continuing without audio");
        return;
    };
    let Some(mut stdout) = child.stdout.take() else {
        return;
    };

    let mut encoder = use_opus
        .then(|| litway_protocol::opus::OpusEncoder::new(96_000))
        .flatten();
    let mut buffer = vec![0u8; AUDIO_CHUNK_BYTES];
    // 复用 Opus 输入的 i16 缓冲，避免每个 10ms chunk 重新分配。
    let mut pcm = Vec::with_capacity(AUDIO_CHUNK_BYTES / 2);
    let mut gate = SilenceGate::new(silence_rms_threshold(), SILENCE_HANGOVER_CHUNKS);
    let mut read_chunks = 0u64;
    let mut sent_chunks = 0u64;
    let mut dropped_chunks = 0u64;
    let mut muted_chunks = 0u64;
    loop {
        tokio::select! {
            _ = tx.closed() => break,
            result = stdout.read_exact(&mut buffer) => {
                if result.is_err() {
                    break;
                }
                read_chunks += 1;
                let (send, active_change) = gate.update(chunk_rms(&buffer));
                if let Some(active) = active_change {
                    // 与 PCM 同队列，保证 hangover 音频先写完再通知静音；
                    // client 收到 false 后持续输出静音且不计 underrun。
                    if tx.try_send(AudioEvent::Active(active)).is_err() {
                        tracing::warn!(active, "audio active notification dropped");
                    }
                    tracing::debug!(active, "audio activity changed");
                }
                if !send {
                    muted_chunks += 1;
                    if read_chunks.is_multiple_of(500) {
                        tracing::info!(
                            read_chunks,
                            sent_chunks,
                            dropped_chunks,
                            muted_chunks,
                            muted = gate.is_muted(),
                            "audio capture stats"
                        );
                    }
                    continue;
                }
                let event = if let Some(encoder) = encoder.as_mut() {
                    pcm.clear();
                    pcm.extend(
                        buffer
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|bytes| i16::from_le_bytes(*bytes)),
                    );
                    match encoder.encode(&pcm) {
                        Some(packet) => AudioChunk {
                            codec: AudioCodec::Opus,
                            data: packet,
                        },
                        None => AudioChunk {
                            codec: AudioCodec::Raw,
                            data: buffer.clone(),
                        },
                    }
                } else {
                    AudioChunk {
                        codec: AudioCodec::Raw,
                        data: buffer.clone(),
                    }
                };
                // 队列满时丢弃这一块，避免音频拖慢画面。
                if tx.try_send(AudioEvent::Pcm(event)).is_ok() {
                    sent_chunks += 1;
                } else {
                    dropped_chunks += 1;
                }
                if read_chunks.is_multiple_of(500) {
                    tracing::info!(
                        read_chunks,
                        sent_chunks,
                        dropped_chunks,
                        muted_chunks,
                        muted = gate.is_muted(),
                        "audio capture stats"
                    );
                }
            }
        }
    }
    let _ = child.kill().await;
}

async fn relay_pty(read: AsyncFd<OwnedFd>, stream: u8, tx: mpsc::Sender<WriterEvent>) {
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let mut guard = match read.readable().await {
            Ok(guard) => guard,
            Err(error) => {
                tracing::debug!(%error, "pty readable failed");
                break;
            }
        };
        let result = guard.try_io(|inner| {
            nix::unistd::read(inner, &mut buf)
                .map_err(|error| io::Error::from_raw_os_error(error as i32))
        });
        match result {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                let data = buf[..n].to_vec();
                if tx.send(WriterEvent::Stdio { stream, data }).await.is_err() {
                    break;
                }
            }
            Ok(Err(error)) if error.raw_os_error() == Some(nix::errno::Errno::EIO as i32) => {
                break;
            }
            Ok(Err(error)) => {
                tracing::debug!(%error, "pty read ended");
                break;
            }
            Err(_would_block) => continue,
        }
    }
}

/// 把 APP 的 stdout/stderr 读出来，交给 writer 统一写入 TCP。
async fn relay_stdio<R>(mut reader: R, stream: u8, tx: mpsc::Sender<WriterEvent>)
where
    R: AsyncRead + Unpin,
{
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let data = buf[..n].to_vec();
                if tx.send(WriterEvent::Stdio { stream, data }).await.is_err() {
                    break;
                }
            }
            Err(error) => {
                tracing::debug!(%error, stream, "app stdio read ended");
                break;
            }
        }
    }
}

#[derive(Clone, PartialEq)]
struct SentState {
    serial: u64,
    /// 用 Arc 缓存上一轮快照：meta 未变化时每轮直接克隆 Arc，不再复制
    /// `app_id`/`title` 字符串。
    meta: Arc<AppMeta>,
    config: AppConfig,
    windows: HashMap<WindowId, WindowSent>,
}

#[derive(Clone, PartialEq)]
struct WindowSent {
    serial: u64,
    title: Option<String>,
    width: u32,
    height: u32,
    cursor_shape: CursorShape,
    ime_state: ImeState,
}

/// 是否隐藏 Chromium tooltip/overlay 创建的辅助 toplevel。
///
/// 这类窗口 min size 为 1×1、无 title/parent；server 已把内容叠加到父窗口
/// 的指针位置，client 不能再按普通窗口显示（否则会出现黑底+HUD）。
fn should_hide_auxiliary(window: &WindowState) -> bool {
    window.is_auxiliary_candidate()
}

/// 生成用于发送的 H264 FrameMeta。
#[cfg(not(target_env = "musl"))]
fn encoded_meta(raw: &FrameMeta, width: u32, height: u32, len: usize) -> FrameMeta {
    let mut meta = raw.clone();
    meta.codec = FrameCodec::H264;
    meta.width = width;
    meta.height = height;
    meta.pixel_len = len as u32;
    meta
}

/// 把一帧排进本次 scan 的待发送列表；H.264 编码在这里并发启动。
fn queue_video_frame(
    registry: &AppRegistry,
    encoders: &mut EncoderMap,
    frame: &Frame,
    window: Option<Arc<WindowState>>,
    pending_metas: &mut HashMap<(WindowId, u64), FrameMeta>,
    jobs: &mut Vec<PendingVideo>,
    raw_only: bool,
) {
    #[cfg(not(target_env = "musl"))]
    if !raw_only && registry.video_codec() == FrameCodec::H264 && frame.meta.window != 0 {
        let width = frame.meta.width;
        let height = frame.meta.height;
        let slot = encoders.entry(frame.meta.window).or_insert(None);
        if slot
            .as_ref()
            .is_some_and(|encoder| encoder.dimensions() != (width, height))
        {
            // 尺寸变化必须重建编码器；Vulkan VideoSession 的输入尺寸固定。
            // 旧编码器里的 pending 帧随对象丢弃，对应 meta 一起清掉。
            *slot = None;
            pending_metas.retain(|(window, _), _| *window != frame.meta.window);
        }
        if slot.is_none() {
            let fps = window
                .as_ref()
                .map(|window| window.config.lock().expect("window config poisoned").fps)
                .unwrap_or(60);
            *slot = registry.new_video_encoder(width, height, fps);
            if slot.is_none() {
                tracing::warn!(
                    window = frame.meta.window,
                    "h264 encoder unavailable; falling back to raw frames"
                );
            }
        }
        if let Some(taken) = slot.take() {
            // P3：dmabuf 帧直接交给 VA-API VPP；不支持时关闭零拷贝并跳过
            // 这一帧（compositor 之后会重新发布 CPU 像素）。
            if let Some(dmabuf) = frame.dmabuf.clone() {
                if !taken.supports_dmabuf() {
                    registry.disable_zero_copy();
                    return;
                }
                let meta = frame.meta.clone();
                pending_metas.insert((meta.window, meta.serial), meta.clone());
                let release = frame.take_release();
                let handle = tokio::task::spawn_blocking(move || {
                    let mut encoder = taken;
                    let encoded = encoder.encode(EncodeFrame::from_dmabuf(
                        dmabuf,
                        meta.window,
                        meta.serial,
                    ));
                    // 编码线程已经导入 dma-buf，可以归还 wl_buffer。
                    drop(release);
                    (encoder, encoded)
                });
                jobs.push(PendingVideo::Encoded {
                    meta: frame.meta.clone(),
                    window,
                    handle,
                });
                return;
            }
            let meta = frame.meta.clone();
            pending_metas.insert((meta.window, meta.serial), meta.clone());
            let pixels = frame.pixels.clone();
            let handle = tokio::task::spawn_blocking(move || {
                let mut encoder = taken;
                let encoded = encoder.encode(EncodeFrame::cpu(
                    meta.width,
                    meta.height,
                    &pixels,
                    meta.format,
                    meta.window,
                    meta.serial,
                ));
                (encoder, encoded)
            });
            jobs.push(PendingVideo::Encoded {
                meta: frame.meta.clone(),
                window,
                handle,
            });
            return;
        }
        // 编码器不可用：dmabuf 帧没有 CPU 像素，只能跳过并关闭零拷贝。
        if frame.dmabuf.is_some() {
            registry.disable_zero_copy();
            return;
        }
    }
    #[cfg(target_env = "musl")]
    let _ = (registry, encoders, raw_only);
    if frame.pixels.is_empty() {
        // dmabuf 帧在 raw 模式下无法发送；关闭零拷贝让 compositor 重新
        // 发布 CPU 像素（与编码器不支持 dmabuf 时的处理一致）。
        if raw_only {
            registry.disable_zero_copy();
        }
        return;
    }
    jobs.push(PendingVideo::Raw {
        meta: frame.meta.clone(),
        pixels: frame.pixels.clone(),
        window,
    });
}

/// 写出一帧已编码数据；流水线后端返回的 packet 可能对应更早的输入，
/// 用 serial 找回当时的 FrameMeta。
#[cfg(not(target_env = "musl"))]
async fn write_encoded_packet<W>(
    writer: &Arc<Mutex<W>>,
    window_id: WindowId,
    window: Option<&Arc<WindowState>>,
    pending_metas: &mut HashMap<(WindowId, u64), FrameMeta>,
    packet: EncodedPacket,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let Some(raw) = pending_metas.remove(&(window_id, packet.serial)) else {
        tracing::debug!(
            window = window_id,
            serial = packet.serial,
            "encoded packet serial has no pending meta; dropped"
        );
        return Ok(());
    };
    if let Some(window) = window {
        window
            .metrics
            .record_encode_timing(packet.prepare_us, packet.submit_us);
    }
    let encoded = encoded_meta(&raw, packet.width, packet.height, packet.data.len());
    let mut writer = writer.lock().await;
    let span = tracing::trace_span!(
        target: "litway.trace",
        "tcp_write_frame",
        window = encoded.window,
        serial = encoded.serial,
        bytes = encoded.pixel_len,
        keyframe = packet.keyframe
    );
    write_frame(&mut *writer, &encoded, &packet.data)
        .instrument(span)
        .await
        .map_err(io_err)?;
    write_control(
        &mut *writer,
        &ServerMsg::FrameSent {
            window: encoded.window,
            serial: encoded.serial,
            server_ns: litway_trace::now_ns(),
        },
    )
    .await
    .map_err(io_err)?;
    drop(writer);
    if let Some(window) = window {
        window.metrics.record_write();
        window
            .metrics
            .record_output(packet.prepare_us, packet.submit_us);
    }
    Ok(())
}

/// 等待本次 scan 的并发编码结果并写 TCP；返回 false 表示有帧被编码器跳过。
async fn flush_video_jobs<W>(
    writer: &Arc<Mutex<W>>,
    registry: &AppRegistry,
    encoders: &mut EncoderMap,
    pending_metas: &mut HashMap<(WindowId, u64), FrameMeta>,
    jobs: Vec<PendingVideo>,
) -> io::Result<bool>
where
    W: AsyncWrite + Unpin,
{
    #[cfg(target_env = "musl")]
    let _ = registry;
    #[cfg(target_env = "musl")]
    let _ = encoders;
    #[cfg_attr(target_env = "musl", allow(unused_mut))]
    let mut all_sent = true;
    for job in jobs {
        match job {
            PendingVideo::Raw {
                meta,
                pixels,
                window,
            } => {
                let mut writer = writer.lock().await;
                let span = tracing::trace_span!(
                    target: "litway.trace",
                    "tcp_write_frame",
                    window = meta.window,
                    serial = meta.serial,
                    bytes = meta.pixel_len,
                    keyframe = true
                );
                write_frame(&mut *writer, &meta, &pixels)
                    .instrument(span)
                    .await
                    .map_err(io_err)?;
                write_control(
                    &mut *writer,
                    &ServerMsg::FrameSent {
                        window: meta.window,
                        serial: meta.serial,
                        server_ns: litway_trace::now_ns(),
                    },
                )
                .await
                .map_err(io_err)?;
                drop(writer);
                if let Some(window) = window {
                    window.metrics.record_write();
                    window.metrics.record_output(0, 0);
                }
            }
            #[cfg(not(target_env = "musl"))]
            PendingVideo::Encoded {
                meta,
                window,
                handle,
            } => {
                let (taken, output) = handle.await.map_err(io::Error::other)?;
                let healthy = taken.healthy();
                encoders.insert(meta.window, Some(taken));
                if !healthy {
                    registry.fallback_video_encoder();
                }
                match output {
                    EncodeOutput::Frame(packet) => {
                        write_encoded_packet(
                            writer,
                            meta.window,
                            window.as_ref(),
                            pending_metas,
                            packet,
                        )
                        .await?;
                    }
                    EncodeOutput::Queued => {
                        // 流水线已接受该帧，稍后由后续 encode 或 flush 输出。
                    }
                    EncodeOutput::Skipped => {
                        // 编码器跳帧或输入无效：直接丢弃，绝不回退 raw。
                        pending_metas.remove(&(meta.window, meta.serial));
                        tracing::debug!(
                            window = meta.window,
                            serial = meta.serial,
                            "h264 frame produced no output; dropped"
                        );
                        all_sent = false;
                    }
                }
            }
        }
    }
    Ok(all_sent)
}

/// 发送单帧（测试路径）：排队后立即 flush。
#[cfg(test)]
async fn send_video_frame<W>(
    writer: &Arc<Mutex<W>>,
    registry: &AppRegistry,
    encoders: &mut EncoderMap,
    frame: &Frame,
) -> io::Result<bool>
where
    W: AsyncWrite + Unpin,
{
    send_video_frame_with(writer, registry, encoders, frame, false).await
}

/// 同 `send_video_frame`，但可指定是否强制走 raw（本地 unix socket 路径）。
#[cfg(test)]
async fn send_video_frame_with<W>(
    writer: &Arc<Mutex<W>>,
    registry: &AppRegistry,
    encoders: &mut EncoderMap,
    frame: &Frame,
    raw_only: bool,
) -> io::Result<bool>
where
    W: AsyncWrite + Unpin,
{
    let mut pending_metas = HashMap::new();
    let mut jobs = Vec::new();
    queue_video_frame(
        registry,
        encoders,
        frame,
        None,
        &mut pending_metas,
        &mut jobs,
        raw_only,
    );
    let all_sent =
        flush_video_jobs(writer, registry, encoders, &mut pending_metas, jobs).await?;
    #[cfg(not(target_env = "musl"))]
    flush_pending_encoders(writer, registry, encoders, &mut pending_metas).await?;
    Ok(all_sent)
}

/// trace 专用 writer：和视频/控制共用同一把写锁，但走独立队列，
/// 不会因为控制通道满而丢 begin/end。
async fn trace_writer_loop<W>(
    writer: Arc<Mutex<W>>,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    while let Some(data) = rx.recv().await {
        let mut writer = writer.lock().await;
        write_control(&mut *writer, &ServerMsg::TraceChunk { data })
            .await
            .map_err(io_err)?;
    }
    Ok(())
}

async fn writer_loop<W>(
    writer: Arc<Mutex<W>>,
    registry: Arc<AppRegistry>,
    client_id: SessionId,
    mut epoch_rx: watch::Receiver<u64>,
    mut control_rx: mpsc::Receiver<ServerMsg>,
    mut stdio_rx: mpsc::Receiver<WriterEvent>,
    raw_only: bool,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin + Send,
{
    tracing::info!(raw_only, "client writer started");
    let mut known: HashMap<AppId, SentState> = HashMap::new();
    // 每个窗口一个 H.264 编码器；按 client 连接独立保存。
    let mut encoders: EncoderMap = Default::default();
    // 流水线延迟输出的帧：serial -> 原始 FrameMeta。
    let mut pending_metas: HashMap<(WindowId, u64), FrameMeta> = HashMap::new();
    let mut stdio_closed = false;
    let mut previous_traffic = registry.traffic_snapshot();
    let mut previous_at = Instant::now();
    let mut previous_metrics = registry.metrics_snapshot();
    let mut previous_metrics_at = Instant::now();
    let mut traffic_tick = interval(Duration::from_secs(2));
    traffic_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 视频流水线有空闲时尽快排空，避免最后一帧一直等下一次 scan。
    let mut flush_tick = interval(Duration::from_millis(100));
    flush_tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // 已同步给该 client 的剪贴板版本号；0 表示还没发过。
    let mut sent_clipboard_serial = 0u64;
    scan_and_send(
        &writer,
        &registry,
        client_id,
        &mut known,
        &mut encoders,
        &mut pending_metas,
        &mut sent_clipboard_serial,
        raw_only,
    )
    .await?;

    loop {
        tokio::select! {
            event = stdio_rx.recv(), if !stdio_closed => {
                match event {
                    Some(WriterEvent::Stdio { stream, data }) => {
                        let mut writer = writer.lock().await;
                        write_stdio(&mut *writer, stream, &data).await.map_err(io_err)?;
                    }
                    Some(WriterEvent::Control(msg)) => {
                        write_control_locked(&writer, &msg).await?;
                    }
                    None => stdio_closed = true,
                }
            }
            msg = control_rx.recv() => {
                match msg {
                    Some(msg) => write_control_locked(&writer, &msg).await?,
                    None => break,
                }
            }
            _ = flush_tick.tick() => {
                #[cfg(not(target_env = "musl"))]
                if encoders
                    .iter()
                    .any(|(_, slot)| slot.as_ref().is_some_and(|encoder| encoder.has_pending()))
                {
                    flush_pending_encoders(
                        &writer,
                        &registry,
                        &mut encoders,
                        &mut pending_metas,
                    )
                    .await?;
                }
            }
            _ = traffic_tick.tick() => {
                let current = registry.traffic_snapshot();
                let now = Instant::now();
                let traffic = TrafficCounters::rates(
                    &previous_traffic,
                    &current,
                    now.duration_since(previous_at),
                );
                previous_traffic = current;
                previous_at = now;
                registry.traffic.store_latest(traffic);
                write_control_locked(&writer, &ServerMsg::Traffic { traffic }).await?;

                let current_metrics = registry.metrics_snapshot();
                let metrics_now = Instant::now();
                let metrics = metrics::with_rates(
                    &previous_metrics,
                    &current_metrics,
                    metrics_now.duration_since(previous_metrics_at),
                );
                previous_metrics = current_metrics;
                previous_metrics_at = metrics_now;
                write_control_locked(&writer, &ServerMsg::Metrics { metrics }).await?;
                // 每 2 秒校验一次窗口状态：client 未确认或与 APP 请求不一致
                // 时重发快照（最多 5 次，避免异常状态无限重试）。
                sync_window_states(&writer, &registry, &known).await?;
            }
            changed = epoch_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                scan_and_send(
                    &writer,
                    &registry,
                    client_id,
                    &mut known,
                    &mut encoders,
                    &mut pending_metas,
                    &mut sent_clipboard_serial,
                    raw_only,
                )
                .await?;
            }
        }
    }

    Ok(())
}

/// 把流水线里剩余帧排空并写 TCP；没有 pending 的窗口不处理。
#[cfg(not(target_env = "musl"))]
async fn flush_pending_encoders<W>(
    writer: &Arc<Mutex<W>>,
    registry: &AppRegistry,
    encoders: &mut EncoderMap,
    pending_metas: &mut HashMap<(WindowId, u64), FrameMeta>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let windows: Vec<WindowId> = encoders
        .iter()
        .filter(|(_, slot)| slot.as_ref().is_some_and(|encoder| encoder.has_pending()))
        .map(|(window, _)| *window)
        .collect();
    for window_id in windows {
        let Some(encoder) = encoders.get_mut(&window_id).and_then(Option::take) else {
            continue;
        };
        let handle = tokio::task::spawn_blocking(move || {
            let mut encoder = encoder;
            let packets = encoder.flush();
            (encoder, packets)
        });
        let (encoder, packets) = handle.await.map_err(io::Error::other)?;
        encoders.insert(window_id, Some(encoder));
        let window_state = registry.find_window(window_id).map(|(_, window)| window);
        for packet in packets {
            write_encoded_packet(
                writer,
                window_id,
                window_state.as_ref(),
                pending_metas,
                packet,
            )
            .await?;
        }
    }
    Ok(())
}

/// 独立音频 writer：只做拆包写 TCP，不参与视频编码。
async fn audio_writer<W>(
    mut rx: mpsc::Receiver<AudioEvent>,
    writer: Arc<Mutex<W>>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin + Send,
{
    let mut written_audio = 0u64;
    let mut active = true;
    while let Some(event) = rx.recv().await {
        match event {
            AudioEvent::Pcm(chunk) => {
                let mut writer = writer.lock().await;
                write_audio(&mut *writer, chunk.codec, &chunk.data)
                    .await
                    .map_err(io_err)?;
                drop(writer);
                written_audio += 1;
                if written_audio.is_multiple_of(500) {
                    tracing::info!(written_audio, active, "audio writer stats");
                }
            }
            AudioEvent::Active(next) => {
                let mut writer = writer.lock().await;
                write_control(&mut *writer, &ServerMsg::AudioActive { active: next })
                    .await
                    .map_err(io_err)?;
                drop(writer);
                active = next;
            }
        }
    }
    Ok(())
}

async fn write_control_locked<W>(writer: &Arc<Mutex<W>>, msg: &ServerMsg) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut writer = writer.lock().await;
    write_control(&mut *writer, msg).await.map_err(io_err)
}

/// 周期性校验窗口状态；client 未确认或与 APP 目标不一致时重发快照。
async fn sync_window_states<W>(
    writer: &Arc<Mutex<W>>,
    registry: &AppRegistry,
    known: &HashMap<AppId, SentState>,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    for (app_id, sent) in known {
        let Some(app) = registry.get(*app_id) else {
            continue;
        };
        for window_id in sent.windows.keys() {
            let Some(window) = app.window(*window_id) else {
                continue;
            };
            let requested = window.requested();
            if window.confirmed() == Some(requested) {
                continue;
            }
            // APP 的请求优先：先重发几次；client 始终无法应用时，再接受
            // client 的实际状态并 configure 回 APP。
            const MAX_SYNC_ATTEMPTS: u64 = 3;
            let attempt = window.next_sync_attempt();
            if attempt > MAX_SYNC_ATTEMPTS {
                if attempt == MAX_SYNC_ATTEMPTS + 1 {
                    match window.confirmed() {
                        Some(confirmed) => {
                            tracing::info!(
                                window = *window_id,
                                ?confirmed,
                                "window state not confirmed; accepting client state"
                            );
                            window.set_requested(confirmed);
                            if let Some(cmd_tx) = &app.cmd_tx {
                                let _ = cmd_tx.send(CompositorCmd::SyncWindowState {
                                    window: *window_id,
                                    maximized: confirmed.maximized,
                                    fullscreen: confirmed.fullscreen,
                                });
                            }
                        }
                        None => tracing::warn!(
                            window = *window_id,
                            "window state never reported by client"
                        ),
                    }
                }
                continue;
            }
            tracing::debug!(
                window = *window_id,
                ?requested,
                attempt,
                "resync window state"
            );
            write_control_locked(
                writer,
                &ServerMsg::WindowState {
                    window: *window_id,
                    maximized: requested.maximized,
                    fullscreen: requested.fullscreen,
                },
            )
            .await?;
        }
    }
    Ok(())
}

/// 统计 TCP 实际读到的私有协议字节。
struct CountingReader<R> {
    inner: R,
    traffic: Arc<TrafficCounters>,
    session: Arc<SessionTrafficCounters>,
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
            self.session.add_client_to_server(read as u64);
        }
        poll
    }
}

/// 统计 TCP 实际写出的私有协议字节。
struct CountingWriter<W> {
    inner: W,
    traffic: Arc<TrafficCounters>,
    session: Arc<SessionTrafficCounters>,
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
            self.session.add_server_to_client(*written as u64);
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
    writer: &Arc<Mutex<W>>,
    registry: &AppRegistry,
    client_id: SessionId,
    known: &mut HashMap<AppId, SentState>,
    encoders: &mut EncoderMap,
    pending_metas: &mut HashMap<(WindowId, u64), FrameMeta>,
    sent_clipboard_serial: &mut u64,
    raw_only: bool,
) -> io::Result<()>
where
    W: AsyncWrite + Unpin,
{
    // 剪贴板内容变化时同步给 client（首次连接也会把已有的 selection 发过去）。
    let clipboard_serial = registry.clipboard_serial();
    if clipboard_serial != *sent_clipboard_serial {
        *sent_clipboard_serial = clipboard_serial;
        let msg = match registry.clipboard_content() {
            Some(content) if !content.data.is_empty() => ServerMsg::ClipboardData {
                mime: content.mime,
                data: content.data,
            },
            _ => ServerMsg::ClipboardCleared,
        };
        write_control_locked(writer, &msg).await?;
    }

    let apps: Vec<_> = registry
        .list()
        .into_iter()
        .filter(|app| app.owner.is_none() || app.owner == Some(client_id))
        .collect();
    let mut current: HashMap<AppId, SentState> = HashMap::with_capacity(apps.len());
    // 本次 scan 里所有待发视频帧；编码在 queue 阶段已并发启动。
    let mut video_jobs: Vec<PendingVideo> = Vec::new();

    for app in apps {
        let id = app.id;
        let (meta, meta_changed) = {
            let guard = app.meta.lock().expect("app meta poisoned");
            match known.get(&id) {
                // 未变化时复用上一轮 Arc，避免每轮克隆 app_id/title。
                Some(sent) if *sent.meta == *guard => (sent.meta.clone(), false),
                Some(_) => (Arc::new(guard.clone()), true),
                None => (Arc::new(guard.clone()), *guard != AppMeta::default()),
            }
        };
        let config = *app.config.lock().expect("app config poisoned");
        let latest: Option<Arc<Frame>> = app.latest.load_full();
        let serial = latest.as_ref().map(|frame| frame.meta.serial).unwrap_or(0);
        let windows = app.windows();
        let mut window_state: HashMap<WindowId, WindowSent> = HashMap::new();

        match known.get(&id) {
            None => {
                write_control_locked(writer, &ServerMsg::AppOpened { app: id }).await?;
                if meta_changed {
                    write_control_locked(
                        writer,
                        &ServerMsg::AppMeta {
                            app: id,
                            app_id: meta.app_id.clone(),
                            title: meta.title.clone(),
                        },
                    )
                    .await?;
                }
                write_control_locked(
                    writer,
                    &ServerMsg::AppConfig {
                        app: id,
                        width: config.width,
                        height: config.height,
                        fps: config.fps,
                    },
                )
                .await?;
                if windows.is_empty()
                    && let Some(frame) = &latest
                {
                    queue_video_frame(
                        registry,
                        encoders,
                        frame,
                        None,
                        pending_metas,
                        &mut video_jobs,
                        raw_only,
                    );
                }
            }
            Some(sent) => {
                if meta_changed {
                    write_control_locked(
                        writer,
                        &ServerMsg::AppMeta {
                            app: id,
                            app_id: meta.app_id.clone(),
                            title: meta.title.clone(),
                        },
                    )
                    .await?;
                }
                if sent.config != config {
                    write_control_locked(
                        writer,
                        &ServerMsg::AppConfig {
                            app: id,
                            width: config.width,
                            height: config.height,
                            fps: config.fps,
                        },
                    )
                    .await?;
                }
                if windows.is_empty()
                    && let Some(frame) = latest.as_ref().filter(|_| serial > sent.serial)
                {
                    queue_video_frame(
                        registry,
                        encoders,
                        frame,
                        None,
                        pending_metas,
                        &mut video_jobs,
                        raw_only,
                    );
                }
                for window_id in sent.windows.keys() {
                    if !windows.iter().any(|window| window.id == *window_id) {
                        write_control_locked(
                            writer,
                            &ServerMsg::WindowClosed { window: *window_id },
                        )
                        .await?;
                    }
                }
            }
        }

        for window in windows {
            if should_hide_auxiliary(&window) {
                tracing::debug!(window = window.id, "过滤无标题辅助 toplevel");
                continue;
            }
            let window_latest = window.latest.load_full();
            let title = window
                .title
                .lock()
                .expect("window title poisoned")
                .clone()
                .or_else(|| meta.title.clone());
            // popup 尺寸以 positioner/configure 为准；surface buffer 可能
            // 被客户端按整窗分配，直接用 frame meta 会把弹窗放大。
            let (width, height) = if window.kind == litway_protocol::WindowKind::Popup {
                let config = *window.config.lock().expect("window config poisoned");
                (config.width, config.height)
            } else {
                (
                    window_latest
                        .as_ref()
                        .map(|frame| frame.meta.width)
                        .unwrap_or(config.width),
                    window_latest
                        .as_ref()
                        .map(|frame| frame.meta.height)
                        .unwrap_or(config.height),
                )
            };
            let window_serial = window_latest
                .as_ref()
                .map(|frame| frame.meta.serial)
                .unwrap_or(0);
            let cursor_shape = window.cursor_shape();
            let ime_state = window.ime_state();
            let previous = known.get(&id).and_then(|sent| sent.windows.get(&window.id));
            match previous {
                None => {
                    write_control_locked(
                        writer,
                        &ServerMsg::WindowOpened {
                            window: window.id,
                            app: id,
                            title: title.clone(),
                            width,
                            height,
                            parent: window.parent,
                            x: window.position.0,
                            y: window.position.1,
                            kind: window.kind,
                        },
                    )
                    .await?;
                    // 新窗口/重连：把 APP 当前的目标状态同步给 client。
                    let requested = window.requested();
                    write_control_locked(
                        writer,
                        &ServerMsg::WindowState {
                            window: window.id,
                            maximized: requested.maximized,
                            fullscreen: requested.fullscreen,
                        },
                    )
                    .await?;
                    if cursor_shape != CursorShape::Default {
                        write_control_locked(
                            writer,
                            &ServerMsg::CursorShape {
                                window: window.id,
                                shape: cursor_shape,
                            },
                        )
                        .await?;
                    }
                    if ime_state.enabled {
                        write_control_locked(
                            writer,
                            &ServerMsg::ImeState {
                                window: window.id,
                                state: ime_state.clone(),
                            },
                        )
                        .await?;
                    }
                    if let Some(frame) = &window_latest {
                        queue_video_frame(
                            registry,
                            encoders,
                            frame,
                            Some(window.clone()),
                            pending_metas,
                            &mut video_jobs,
                            raw_only,
                        );
                    }
                }
                Some(previous) => {
                    if previous.title != title {
                        write_control_locked(
                            writer,
                            &ServerMsg::WindowMeta {
                                window: window.id,
                                title: title.clone(),
                            },
                        )
                        .await?;
                    }
                    if (previous.width, previous.height) != (width, height) {
                        write_control_locked(
                            writer,
                            &ServerMsg::WindowResized {
                                window: window.id,
                                width,
                                height,
                            },
                        )
                        .await?;
                    }
                    if previous.cursor_shape != cursor_shape {
                        write_control_locked(
                            writer,
                            &ServerMsg::CursorShape {
                                window: window.id,
                                shape: cursor_shape,
                            },
                        )
                        .await?;
                    }
                    if previous.ime_state != ime_state {
                        write_control_locked(
                            writer,
                            &ServerMsg::ImeState {
                                window: window.id,
                                state: ime_state.clone(),
                            },
                        )
                        .await?;
                    }
                    if window_serial > previous.serial
                        && let Some(frame) = &window_latest
                    {
                        queue_video_frame(
                            registry,
                            encoders,
                            frame,
                            Some(window.clone()),
                            pending_metas,
                            &mut video_jobs,
                            raw_only,
                        );
                    }
                }
            }
            // 放在 WindowOpened 之后发送，避免 client 还没建立 WindowSlot
            // 就收到最小化/最大化请求。
            for request in window.take_requests() {
                let message = match request {
                    WindowRequest::Minimize => ServerMsg::WindowMinimize { window: window.id },
                    WindowRequest::Maximize(maximized) => ServerMsg::WindowMaximize {
                        window: window.id,
                        maximized,
                    },
                    WindowRequest::Fullscreen(fullscreen) => ServerMsg::WindowFullscreen {
                        window: window.id,
                        fullscreen,
                    },
                    WindowRequest::Move => ServerMsg::WindowMove { window: window.id },
                };
                write_control_locked(writer, &message).await?;
            }
            window_state.insert(
                window.id,
                WindowSent {
                    serial: window_serial,
                    title,
                    width,
                    height,
                    cursor_shape,
                    ime_state,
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
            write_control_locked(writer, &ServerMsg::AppClosed { app: *id }).await?;
        }
    }

    // 控制消息已按窗口顺序发出；这里等待本轮所有并发编码完成并写帧。
    flush_video_jobs(writer, registry, encoders, pending_metas, video_jobs).await?;

    *known = current;
    Ok(())
}

fn io_err(error: CodecError) -> io::Error {
    io::Error::other(error)
}

#[cfg(all(test, not(target_env = "musl")))]
mod tests {
    use super::*;
    use litway_protocol::{FrameMeta, PixelFormat};
    use litway_video::{BackendChoice, EncoderConfig, VideoEncoder, bitrate_for, new_encoder};

    #[test]
    fn parses_tcp_and_unix_listen_targets() {
        assert_eq!(
            parse_listen("127.0.0.1:7878"),
            ListenTarget::Tcp("127.0.0.1:7878".to_string())
        );
        assert_eq!(
            parse_listen("unix:/tmp/litway.sock"),
            ListenTarget::Unix(std::path::PathBuf::from("/tmp/litway.sock"))
        );
    }

    /// client 显式 `encode` 覆盖传输默认：unix 默认 raw，TCP 默认编码。
    #[test]
    fn client_encode_overrides_transport_default() {
        assert!(session_raw_only(true, None), "unix 默认不编码");
        assert!(!session_raw_only(false, None), "TCP 默认编码");
        assert!(!session_raw_only(true, Some(true)), "client 要求编码");
        assert!(session_raw_only(true, Some(false)), "client 要求 raw");
        assert!(!session_raw_only(false, Some(true)));
        assert!(session_raw_only(false, Some(false)));
    }

    #[test]
    fn hides_untitled_auxiliary_toplevel() {
        let registry = AppRegistry::new();
        let app = registry.add(
            1,
            AppConfig {
                width: 1920,
                height: 1080,
                fps: 60,
            },
        );
        let aux = app.add_window(10);
        aux.set_min_size(1, 1);
        assert!(should_hide_auxiliary(&aux));

        // 有标题或 transient parent 的不隐藏。
        *aux.title.lock().expect("title") = Some("tooltip".into());
        assert!(!should_hide_auxiliary(&aux));
        *aux.title.lock().expect("title") = None;
        aux.set_toplevel_parent(Some(1));
        assert!(!should_hide_auxiliary(&aux));
    }

    fn test_encoder(width: u32, height: u32) -> Option<Box<dyn VideoEncoder>> {
        new_encoder(EncoderConfig::new(
            width,
            height,
            60,
            bitrate_for(width, height),
            BackendChoice::OpenH264,
        ))
    }

    /// H.264 编码器无法输出时，必须丢弃这帧；不能回退到 raw 全帧。
    ///
    /// raw 720p 一帧约 3.6 MiB，会把 TCP 链路占满，导致排在后面的音频包
    /// 被阻塞、客户端每秒断续。
    #[tokio::test]
    async fn h264_without_output_does_not_fall_back_to_raw() {
        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::H264);
        let (width, height) = (1280u32, 720u32);
        let meta = FrameMeta {
            app: 1,
            window: 1,
            serial: 1,
            width,
            height,
            format: PixelFormat::Argb8888,
            transform: 0,
            scale: 1,
            pixel_len: width * height * 4,
            codec: FrameCodec::Raw,
        };
        // 像素长度与 meta 不符，编码器只能返回 None。
        let frame = Frame::cpu(meta, Arc::from(vec![0u8; 16]));
        let Some(encoder) = test_encoder(width, height) else {
            return;
        };
        let mut encoders: EncoderMap = Default::default();
        encoders.insert(1, Some(encoder));

        let wire = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sent = send_video_frame(&wire, &registry, &mut encoders, &frame)
            .await
            .expect("send");
        assert!(!sent, "encoder produced nothing; frame must not be sent");
        assert!(
            wire.lock().await.is_empty(),
            "must not fall back to a raw pixel frame"
        );
    }

    /// 软件编码器不能导入 dmabuf：该帧丢弃，并关闭零拷贝让 compositor
    /// 重新发布 CPU 像素。
    #[cfg(unix)]
    #[tokio::test]
    async fn dmabuf_frame_on_software_encoder_is_dropped() {
        use litway_video::{DmaBufFrame, DmaBufPlane};

        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::H264);
        let (width, height) = (64u32, 64u32);
        let meta = FrameMeta {
            app: 1,
            window: 1,
            serial: 1,
            width,
            height,
            format: PixelFormat::Argb8888,
            transform: 0,
            scale: 1,
            pixel_len: 0,
            codec: FrameCodec::Raw,
        };
        let path = std::env::temp_dir().join(format!("litway-dmabuf-net-{}", std::process::id()));
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("temp file");
        let _ = std::fs::remove_file(&path);
        let dmabuf = Arc::new(DmaBufFrame {
            width,
            height,
            format: PixelFormat::Argb8888,
            fourcc: 0x3432_5241,
            planes: vec![DmaBufPlane {
                fd: file.into(),
                offset: 0,
                stride: width * 4,
                modifier: 0,
            }],
        });
        let frame = Frame::dmabuf(meta, dmabuf, None);
        let Some(encoder) = test_encoder(width, height) else {
            return;
        };
        let mut encoders: EncoderMap = Default::default();
        encoders.insert(1, Some(encoder));

        let wire = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sent = send_video_frame(&wire, &registry, &mut encoders, &frame)
            .await
            .expect("send");
        let _ = sent;
        assert!(
            wire.lock().await.is_empty(),
            "dmabuf frame on software encoder must not be written"
        );
        assert!(
            !registry.zero_copy(),
            "zero-copy must be disabled after the drop"
        );
    }

    /// 本地 raw 路径遇到 dmabuf 帧只能丢弃并关闭零拷贝，避免画面卡死。
    #[cfg(unix)]
    #[tokio::test]
    async fn dmabuf_frame_on_local_raw_path_disables_zero_copy() {
        use litway_video::{DmaBufFrame, DmaBufPlane};

        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::H264);
        let (width, height) = (64u32, 64u32);
        let meta = FrameMeta {
            app: 1,
            window: 1,
            serial: 1,
            width,
            height,
            format: PixelFormat::Argb8888,
            transform: 0,
            scale: 1,
            pixel_len: 0,
            codec: FrameCodec::Raw,
        };
        let path = std::env::temp_dir().join(format!("litway-dmabuf-raw-{}", std::process::id()));
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .expect("temp file");
        let _ = std::fs::remove_file(&path);
        let dmabuf = Arc::new(DmaBufFrame {
            width,
            height,
            format: PixelFormat::Argb8888,
            fourcc: 0x3432_5241,
            planes: vec![DmaBufPlane {
                fd: file.into(),
                offset: 0,
                stride: width * 4,
                modifier: 0,
            }],
        });
        let frame = Frame::dmabuf(meta, dmabuf, None);
        let mut encoders: EncoderMap = Default::default();

        let wire = Arc::new(Mutex::new(Vec::<u8>::new()));
        let _ = send_video_frame_with(&wire, &registry, &mut encoders, &frame, true)
            .await
            .expect("send");
        assert!(
            wire.lock().await.is_empty(),
            "dmabuf frame cannot be sent raw"
        );
        assert!(
            !registry.zero_copy(),
            "zero-copy must be disabled so the compositor republishes CPU pixels"
        );
    }

    /// 正常帧必须走 H.264，线上字节数远小于 raw 像素。
    #[tokio::test]
    async fn h264_with_output_sends_encoded_frame() {
        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::H264);
        let (width, height) = (64u32, 64u32);
        let meta = FrameMeta {
            app: 1,
            window: 1,
            serial: 1,
            width,
            height,
            format: PixelFormat::Argb8888,
            transform: 0,
            scale: 1,
            pixel_len: width * height * 4,
            codec: FrameCodec::Raw,
        };
        let frame = Frame::cpu(
            meta,
            Arc::from(vec![0u8; (width * height * 4) as usize]),
        );
        let Some(encoder) = test_encoder(width, height) else {
            return;
        };
        let mut encoders: EncoderMap = Default::default();
        encoders.insert(1, Some(encoder));

        let wire = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sent = send_video_frame(&wire, &registry, &mut encoders, &frame)
            .await
            .expect("send");
        assert!(sent, "encoded frame should be sent");
        let written = wire.lock().await.len();
        assert!(written > 0);
        assert!(
            written < (width * height * 4) as usize,
            "encoded frame ({written} B) should be much smaller than raw"
        );
    }

    /// 本地 unix socket（`raw_only`）即使 server 配了 H.264 也直接发原始像素，
    /// 跳过编码器创建与编码开销。
    #[tokio::test]
    async fn local_session_skips_h264_encoding() {
        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::H264);
        let (width, height) = (64u32, 64u32);
        let meta = FrameMeta {
            app: 1,
            window: 1,
            serial: 1,
            width,
            height,
            format: PixelFormat::Argb8888,
            transform: 0,
            scale: 1,
            pixel_len: width * height * 4,
            codec: FrameCodec::Raw,
        };
        let frame = Frame::cpu(
            meta,
            Arc::from(vec![0u8; (width * height * 4) as usize]),
        );
        let mut encoders: EncoderMap = Default::default();

        let wire = Arc::new(Mutex::new(Vec::<u8>::new()));
        let sent = send_video_frame_with(&wire, &registry, &mut encoders, &frame, true)
            .await
            .expect("send");
        assert!(sent, "raw frame should be sent on local session");
        let written = wire.lock().await.len();
        assert!(
            written >= (width * height * 4) as usize,
            "raw frame ({written} B) must carry full pixels"
        );
        assert!(
            encoders.values().all(Option::is_none),
            "local session must not create an encoder"
        );
    }

    #[test]
    fn silence_gate_holds_then_mutes_and_resumes() {
        let mut gate = SilenceGate::new(32, 30);
        // 30 块 hangover 照常发送，保留尾音。
        for _ in 0..30 {
            assert_eq!(gate.update(0), (true, None));
        }
        // 第 31 块静音进入 muted，并通知一次。
        assert_eq!(gate.update(0), (false, Some(false)));
        assert!(gate.is_muted());
        assert_eq!(gate.update(0), (false, None));
        // 任何高于阈值的声音立即恢复。
        assert_eq!(gate.update(32), (true, Some(true)));
        assert!(!gate.is_muted());
        assert_eq!(gate.update(1000), (true, None));
        // 恢复后重新累计 hangover。
        assert_eq!(gate.update(0), (true, None));
    }

    #[test]
    fn chunk_rms_matches_signal_level() {
        assert_eq!(chunk_rms(&[0u8; 1920]), 0);
        // ±1000 交替的块，RMS 应为 1000。
        let mut pcm = Vec::new();
        for _ in 0..960 {
            pcm.extend_from_slice(&1000i16.to_le_bytes());
            pcm.extend_from_slice(&(-1000i16).to_le_bytes());
        }
        assert_eq!(chunk_rms(&pcm), 1000);
    }

    /// stdio 模式复用握手：Hello → Welcome；client 关闭后 serve_stdio 返回。
    #[tokio::test]
    async fn stdio_handshake_and_disconnect() {
        let (mut client, server) = tokio::io::duplex(64 * 1024);
        let registry = Arc::new(AppRegistry::new());
        let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
        let task = tokio::spawn(serve_stdio(server, registry, None, cmd_tx, None));

        write_control(
            &mut client,
            &ClientMsg::Hello {
                version: PROTOCOL_VERSION,
                token: None,
                encode: Some(true),
                width: None,
                height: None,
                fps: None,
            },
        )
        .await
        .expect("write hello");

        let framed = timeout(
            Duration::from_secs(5),
            read_framed(&mut client, MAX_FRAME_BYTES),
        )
        .await
        .expect("welcome timeout")
        .expect("read welcome");
        assert_eq!(framed.kind, KIND_CONTROL);
        match decode_control::<ServerMsg>(&framed.body).expect("decode welcome") {
            ServerMsg::Welcome { version } => assert_eq!(version, PROTOCOL_VERSION),
            other => panic!("unexpected handshake message: {other:?}"),
        }

        drop(client);
        timeout(Duration::from_secs(5), task)
            .await
            .expect("serve_stdio did not return")
            .expect("task panic")
            .expect("serve error");
    }

}
