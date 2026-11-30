//! TCP 连接与 Hello/Welcome 握手。

#[cfg(not(target_env = "musl"))]
use std::collections::HashMap;
#[cfg(not(target_env = "musl"))]
use std::collections::hash_map::Entry;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, bail};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::timeout;

#[cfg(not(target_env = "musl"))]
use crate::h264::H264Decoder;
use crate::store::{ClientState, WindowRequest};
use litway_protocol::codec::{
    CodecError, KIND_AUDIO, KIND_CONTROL, KIND_FRAME, KIND_STDIO, MAX_FRAME_BYTES, STDIO_STDERR,
    STDIO_STDIN, STDIO_STDOUT, decode_control, read_framed, split_audio, split_frame, split_stdio,
    write_control, write_stdio,
};
use litway_protocol::{
    AppConfig, AudioCodec, ClientMsg, ErrorCode, Frame, FrameCodec, FrameMeta, PROTOCOL_VERSION,
    ServerMsg,
};

/// client ↔ server 传输：TCP，或本地 unix socket（`unix:/path`）。
///
/// 本地 unix socket 不经过网络，server 会跳过视频/音频编码。
#[derive(Debug)]
pub enum Transport {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    /// 子进程 stdin/stdout（SSH stdio 模式）。
    Stdio(Box<StdioChild>),
}

/// 子进程 stdio 组成的双向通道。
///
/// 持有 `Child` 以维持生命周期；Drop 时兜底 kill，避免 ssh 残留。
pub struct StdioChild {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
}

impl StdioChild {
    /// 从已 spawn 的子进程接管 stdin/stdout（二者必须 piped）。
    pub fn new(mut child: tokio::process::Child) -> anyhow::Result<Self> {
        let stdin = child.stdin.take().context("child stdin is not piped")?;
        let stdout = child.stdout.take().context("child stdout is not piped")?;
        Ok(Self {
            child,
            stdin,
            stdout,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }
}

impl std::fmt::Debug for StdioChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioChild")
            .field("pid", &self.child.id())
            .finish()
    }
}

impl Drop for StdioChild {
    fn drop(&mut self) {
        // 正常情况下子进程随 EOF 退出；这里兜底避免 ssh 残留。
        let _ = self.child.start_kill();
    }
}

impl AsyncRead for StdioChild {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for StdioChild {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

impl Transport {
    /// 拆分读写半边，交给 read/write loop。
    pub fn split(self) -> (tokio::io::ReadHalf<Self>, tokio::io::WriteHalf<Self>) {
        tokio::io::split(self)
    }
}

impl AsyncRead for Transport {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match &mut *self {
            Transport::Tcp(stream) => Pin::new(stream).poll_read(cx, buf),
            #[cfg(unix)]
            Transport::Unix(stream) => Pin::new(stream).poll_read(cx, buf),
            Transport::Stdio(stream) => Pin::new(&mut **stream).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Transport {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match &mut *self {
            Transport::Tcp(stream) => Pin::new(stream).poll_write(cx, buf),
            #[cfg(unix)]
            Transport::Unix(stream) => Pin::new(stream).poll_write(cx, buf),
            Transport::Stdio(stream) => Pin::new(&mut **stream).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Transport::Tcp(stream) => Pin::new(stream).poll_flush(cx),
            #[cfg(unix)]
            Transport::Unix(stream) => Pin::new(stream).poll_flush(cx),
            Transport::Stdio(stream) => Pin::new(&mut **stream).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        match &mut *self {
            Transport::Tcp(stream) => Pin::new(stream).poll_shutdown(cx),
            #[cfg(unix)]
            Transport::Unix(stream) => Pin::new(stream).poll_shutdown(cx),
            Transport::Stdio(stream) => Pin::new(&mut **stream).poll_shutdown(cx),
        }
    }
}

/// 握手时带给 server 的会话级显式配置。
///
/// 字段为 `None` 表示客户端未指定，由 server 的显式配置或默认策略决定；
/// 显式值优先级最高（会绕过 server 的软编默认上限）。
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionRequest {
    pub encode: Option<bool>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u16>,
}

/// 连接 server（TCP / unix socket）并完成 Hello/Welcome；返回已握手的传输。
pub async fn connect(
    addr: &str,
    token: Option<String>,
    request: SessionRequest,
) -> anyhow::Result<Transport> {
    let stream = connect_transport(addr).await?;
    handshake(stream, token, request).await
}

/// 用子进程 stdio（如 `ssh ... litwayd --stdio`）作为传输并完成握手。
pub async fn connect_stdio(
    child: tokio::process::Child,
    token: Option<String>,
    request: SessionRequest,
) -> anyhow::Result<Transport> {
    let stream = Transport::Stdio(Box::new(StdioChild::new(child)?));
    handshake(stream, token, request)
        .await
        .context("ssh stdio handshake failed (see ssh stderr for details)")
}

async fn connect_transport(addr: &str) -> anyhow::Result<Transport> {
    if let Some(path) = addr.strip_prefix("unix:") {
        #[cfg(unix)]
        {
            Ok(Transport::Unix(
                timeout(Duration::from_secs(10), tokio::net::UnixStream::connect(path))
                    .await
                    .context("connect timed out")?
                    .with_context(|| format!("failed to connect unix:{path}"))?,
            ))
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            bail!("unix sockets are not supported on this platform");
        }
    } else {
        let tcp = timeout(Duration::from_secs(10), TcpStream::connect(addr))
            .await
            .context("connect timed out")?
            .with_context(|| format!("failed to connect {addr}"))?;
        tcp.set_nodelay(true)?;
        Ok(Transport::Tcp(tcp))
    }
}

/// Hello/Welcome 握手；与具体传输类型无关。
pub async fn handshake<S>(
    mut stream: S,
    token: Option<String>,
    request: SessionRequest,
) -> anyhow::Result<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_control(
        &mut stream,
        &ClientMsg::Hello {
            version: PROTOCOL_VERSION,
            token,
            encode: request.encode,
            width: request.width,
            height: request.height,
            fps: request.fps,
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

/// 解码任务：整包 body 直接移交（payload 在 `start` 之后），避免每帧复制码流。
#[cfg(not(target_env = "musl"))]
type DecodeJob = (FrameMeta, Vec<u8>, usize);

#[cfg(not(target_env = "musl"))]
fn spawn_decode_worker(state: Arc<ClientState>) -> mpsc::Sender<DecodeJob> {
    let (tx, mut rx) = mpsc::channel::<DecodeJob>(120);
    tokio::spawn(async move {
        let Some(mut decoder) = H264Decoder::new() else {
            tracing::warn!("failed to start h264 decoder");
            return;
        };
        while let Some((meta, body, start)) = rx.recv().await {
            let data = &body[start..];
            let started = std::time::Instant::now();
            let span = tracing::trace_span!(
                target: "litway.trace",
                "client_decode",
                window = meta.window,
                serial = meta.serial,
                bytes = data.len()
            );
            let decoded = span.in_scope(|| decoder.decode(&meta, data));
            let elapsed = started.elapsed();
            if let Some(window) = state.window(meta.window) {
                window.record_decode(elapsed.as_micros() as u64);
            }
            if elapsed > std::time::Duration::from_millis(30) {
                tracing::debug!(
                    window = meta.window,
                    serial = meta.serial,
                    ms = elapsed.as_millis(),
                    "slow h264 decode"
                );
            }
            if let Some(frame) = decoded {
                store_frame(&state, Arc::new(frame));
            }
        }
    });
    tx
}

/// 把一帧放入 app/window 的 latest 槽。
fn store_frame(state: &ClientState, frame: Arc<Frame>) {
    // 窗口已关闭后，server 在途的帧不能把 WindowSlot 重新建出来；否则 UI
    // 循环会为这个 id 再开一个没有后续帧的静态窗口。
    if frame.meta.window != 0 && state.is_window_closed(frame.meta.window) {
        return;
    }
    let slot = state.open(frame.meta.app);
    slot.latest.store(Some(frame.clone()));
    if frame.meta.window != 0 {
        let window = state.window(frame.meta.window).unwrap_or_else(|| {
            state.open_window(
                frame.meta.window,
                frame.meta.app,
                None,
                frame.meta.width,
                frame.meta.height,
            )
        });
        window.record_received(frame.meta.serial);
        if let Some(prepared) = crate::store::PreparedFrame::from_frame(&frame) {
            window.store_prepared(prepared);
        }
        window.latest.store(Some(frame));
    }
    state.notify_change();
}

/// 持续读取 server 推送，更新本地 AppStore；连接关闭时返回 `Ok(())`。
pub async fn read_loop<R>(mut stream: R, state: Arc<ClientState>) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
{
    #[cfg(not(target_env = "musl"))]
    let mut decoders: HashMap<litway_protocol::WindowId, mpsc::Sender<DecodeJob>> = HashMap::new();
    let mut audio_decoder: Option<litway_protocol::opus::OpusDecoder> = None;
    let mut audio_chunks = 0u64;
    let mut last_audio = std::time::Instant::now();
    // 解码队列满时逐帧告警会刷屏；首次立即打，之后最多每秒汇总一次。
    #[cfg(not(target_env = "musl"))]
    let mut decode_drop_logged_at: Option<std::time::Instant> = None;
    #[cfg(not(target_env = "musl"))]
    let mut decode_drops_since_log: u64 = 0;
    // (window, serial) -> client 收到帧的 UNIX epoch ns，用于 FrameSent 网络耗时。
    let mut frame_recv: std::collections::HashMap<(u64, u64), u64> =
        std::collections::HashMap::new();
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
                if !matches!(
                    &msg,
                    ServerMsg::FrameSent { .. }
                        | ServerMsg::Pong { .. }
                        | ServerMsg::TraceChunk { .. }
                        | ServerMsg::ServerEnv { .. }
                        | ServerMsg::Welcome { .. }
                        | ServerMsg::ClipboardData { .. }
                        | ServerMsg::ClipboardCleared
                ) {
                    state.notify_change();
                }
                match msg {
                    ServerMsg::ServerEnv { env } => {
                        state.set_server_env(env);
                    }
                    ServerMsg::AudioActive { active } => {
                        state.set_audio_active(active);
                    }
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
                    ServerMsg::WindowOpened {
                        window,
                        app,
                        title,
                        width,
                        height,
                        parent,
                        x,
                        y,
                        kind,
                    } => {
                        // 用户已在本地点过关闭：忽略迟到的 WindowOpened。
                        if !state.is_window_closed(window) {
                            state.open_window_ext(
                                window,
                                app,
                                title,
                                width,
                                height,
                                parent,
                                (x, y),
                                kind,
                            );
                        }
                    }
                    ServerMsg::CursorShape { window, shape } => {
                        tracing::debug!(window, ?shape, "cursor shape received");
                        if let Some(slot) = state.window(window) {
                            slot.set_cursor_shape(shape);
                        }
                    }
                    ServerMsg::ClipboardData { mime, data } => {
                        crate::clipboard::apply_remote(&mime, &data);
                    }
                    ServerMsg::ClipboardCleared => {
                        crate::clipboard::remote_cleared();
                    }
                    ServerMsg::ImeState { window, state: ime } => {
                        tracing::debug!(window, enabled = ime.enabled, "ime state received");
                        if let Some(slot) = state.window(window) {
                            slot.set_ime_state(ime);
                        }
                    }
                    ServerMsg::WindowMeta { window, title } => {
                        if let Some(slot) = state.window(window) {
                            *slot.title.lock().expect("window title poisoned") = title;
                        }
                    }
                    ServerMsg::WindowResized {
                        window,
                        width,
                        height,
                    } => {
                        if let Some(slot) = state.window(window) {
                            slot.width
                                .store(width, std::sync::atomic::Ordering::Relaxed);
                            slot.height
                                .store(height, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    ServerMsg::WindowConfig {
                        window,
                        width,
                        height,
                        fps,
                    } => {
                        if let Some(slot) = state.window(window) {
                            slot.set_config(width, height, fps);
                        }
                    }
                    ServerMsg::WindowClosed { window } => {
                        state.remove_window(window);
                        #[cfg(not(target_env = "musl"))]
                        decoders.remove(&window);
                    }
                    ServerMsg::WindowMinimize { window } => {
                        if let Some(slot) = state.window(window) {
                            slot.push_request(WindowRequest::Minimize);
                        }
                    }
                    ServerMsg::WindowMaximize { window, maximized } => {
                        if let Some(slot) = state.window(window) {
                            slot.push_request(WindowRequest::Maximize(maximized));
                        }
                    }
                    ServerMsg::WindowFullscreen { window, fullscreen } => {
                        if let Some(slot) = state.window(window) {
                            slot.push_request(WindowRequest::Fullscreen(fullscreen));
                        }
                    }
                    ServerMsg::WindowState {
                        window,
                        maximized,
                        fullscreen,
                    } => {
                        if let Some(slot) = state.window(window) {
                            slot.push_request(WindowRequest::State {
                                maximized,
                                fullscreen,
                            });
                        }
                    }
                    ServerMsg::WindowMove { window } => {
                        if let Some(slot) = state.window(window) {
                            slot.push_request(WindowRequest::Move);
                        }
                    }
                    ServerMsg::AppClosed { app } => {
                        state.remove(app);
                        state.remove_app_windows(app);
                    }
                    ServerMsg::LaunchAccepted { session } => {
                        state.set_session(session);
                        // --fps 指定的上限随 Launch 一起告诉 server；
                        // 0 表示沿用 server 的默认值。
                        let fps = state.fps_cap();
                        if fps > 0 {
                            state.send_input(ClientMsg::SessionFps { fps });
                        }
                        tracing::info!(session, fps, "server accepted Launch");
                    }
                    ServerMsg::LaunchExited { session, code } => {
                        tracing::info!(session, ?code, "server launch exited");
                        state.set_launch_exited(code);
                    }
                    ServerMsg::Traffic { traffic } => {
                        state.set_traffic(traffic);
                    }
                    ServerMsg::Metrics { metrics } => {
                        state.set_metrics(metrics);
                    }
                    ServerMsg::Error { code, message } => {
                        // 窗口/APP 在操作途中关闭是正常竞态（例如全屏切换
                        // 重建 toplevel）；这类错误不应断开整个连接。
                        if code == ErrorCode::AppNotFound {
                            tracing::warn!(%message, "server reported a vanished app/window; ignoring");
                        } else {
                            bail!("server error: {code:?} {message}");
                        }
                    }
                    ServerMsg::Pong {
                        nonce,
                        client_ns: _,
                        server_recv_ns,
                        server_send_ns,
                    } => {
                        let client_recv_ns = litway_trace::now_ns();
                        state.note_pong(nonce, client_recv_ns, server_recv_ns, server_send_ns);
                        // 把连接级 RTT 关联到 session，供 per-session 指标使用。
                        let session = state.session();
                        let rtt = state.rtt_us();
                        if session != 0 && rtt > 0 {
                            state.send_input(ClientMsg::SessionLatency {
                                session,
                                rtt_us: rtt,
                            });
                        }
                        if crate::trace::enabled()
                            && state.clock_ready()
                            && state.take_trace_start()
                        {
                            let base = crate::trace::base_ns() as i128
                                + i128::from(state.clock_offset_ns());
                            let server_base_ns = base.clamp(0, i128::from(u64::MAX)) as u64;
                            tracing::info!(
                                offset_ms = state.clock_offset_ns() as f64 / 1e6,
                                "trace clock aligned; starting server trace"
                            );
                            state.send_input(ClientMsg::TraceStart { server_base_ns });
                        }
                    }
                    ServerMsg::TraceChunk { data } => {
                        if let Some(handle) = crate::trace::handle() {
                            handle.append_raw(&data);
                        }
                    }
                    ServerMsg::FrameSent {
                        window,
                        serial,
                        server_ns,
                    } => {
                        if let Some(client_recv_ns) = frame_recv.remove(&(window, serial)) {
                            let offset = i128::from(state.clock_offset_ns());
                            let server_client_ns = i128::from(server_ns) - offset;
                            let duration_ns = i128::from(client_recv_ns) - server_client_ns;
                            if duration_ns >= 0
                                && let Some(slot) = state.window(window)
                            {
                                slot.record_network((duration_ns / 1000) as u64);
                                // HUD network S→C 阶段：server 写帧 → client 收到。
                                tracing::event!(
                                    name: "network_s2c",
                                    target: "litway.trace",
                                    tracing::Level::TRACE,
                                    window,
                                    serial,
                                    us = (duration_ns / 1000) as u64,
                                );
                            }
                        }
                    }
                    ServerMsg::Welcome { .. } => {}
                }
            }
            KIND_FRAME => {
                let (meta, pixels) = split_frame(&framed.body).context("bad frame")?;
                // payload 在 body 中的起点；H.264 路径直接移交整个 body。
                let payload_start = framed.body.len() - pixels.len();
                frame_recv.insert((meta.window, meta.serial), litway_trace::now_ns());
                if frame_recv.len() > 4096 {
                    frame_recv.clear();
                }
                tracing::debug!(
                    app = meta.app,
                    window = meta.window,
                    serial = meta.serial,
                    width = meta.width,
                    height = meta.height,
                    bytes = meta.pixel_len,
                    "frame received"
                );
                if meta.codec == FrameCodec::H264 {
                    #[cfg(not(target_env = "musl"))]
                    {
                        let window = meta.window;
                        if let Some(slot) = state.window(window) {
                            slot.record_arrival();
                        }
                        let tx = match decoders.entry(window) {
                            Entry::Occupied(entry) => entry.into_mut(),
                            Entry::Vacant(entry) => {
                                entry.insert(spawn_decode_worker(state.clone()))
                            }
                        };
                        let serial = meta.serial;
                        if tx.try_send((meta, framed.body, payload_start)).is_err() {
                            // 解码器跟不上时丢视频，但音频/控制流继续处理。
                            if let Some(slot) = state.window(window) {
                                slot.record_decode_queue_drop();
                            }
                            decode_drops_since_log += 1;
                            let due = decode_drop_logged_at.is_none_or(|at| {
                                at.elapsed() >= std::time::Duration::from_secs(1)
                            });
                            if due {
                                tracing::warn!(
                                    window,
                                    serial,
                                    dropped = decode_drops_since_log,
                                    "h264 decode queue full; dropping frames"
                                );
                                decode_drops_since_log = 0;
                                decode_drop_logged_at = Some(std::time::Instant::now());
                            }
                        }
                    }
                    #[cfg(target_env = "musl")]
                    {
                        tracing::warn!(window = meta.window, "h264 frame unsupported on musl");
                    }
                    continue;
                }
                if let Some(slot) = state.window(meta.window) {
                    slot.record_arrival();
                }
                store_frame(
                    &state,
                    Arc::new(Frame {
                        meta,
                        pixels: pixels.to_vec().into(),
                    }),
                );
            }
            KIND_AUDIO => {
                let gap = last_audio.elapsed();
                last_audio = std::time::Instant::now();
                if gap > Duration::from_millis(80) {
                    tracing::debug!(gap_ms = gap.as_millis(), "audio arrival gap");
                }
                let (codec, data) = split_audio(&framed.body).context("bad audio")?;
                audio_chunks += 1;
                if audio_chunks == 1 || audio_chunks.is_multiple_of(500) {
                    tracing::info!(codec = ?codec, bytes = data.len(), chunks = audio_chunks, "audio received");
                }
                match codec {
                    AudioCodec::Raw => state.send_audio(data.to_vec()),
                    AudioCodec::Opus => {
                        if audio_decoder.is_none() {
                            audio_decoder = litway_protocol::opus::OpusDecoder::new();
                        }
                        if let Some(decoder) = audio_decoder.as_mut()
                            && let Some(pcm) = decoder.decode(data)
                        {
                            let bytes: Vec<u8> =
                                pcm.iter().flat_map(|sample| sample.to_le_bytes()).collect();
                            state.send_audio(bytes);
                        }
                    }
                }
            }
            KIND_STDIO => {
                let (stream, data) = split_stdio(&framed.body).context("bad stdio message")?;
                match stream {
                    STDIO_STDOUT => {
                        let mut out = tokio::io::stdout();
                        out.write_all(data).await.context("write app stdout")?;
                        out.flush().await.context("flush app stdout")?;
                    }
                    STDIO_STDERR => {
                        let mut err = tokio::io::stderr();
                        err.write_all(data).await.context("write app stderr")?;
                        err.flush().await.context("flush app stderr")?;
                    }
                    other => bail!("unexpected stdio stream {other}"),
                }
            }
            other => bail!("unexpected message kind {other}"),
        }
    }
}

/// 把控制命令和本地 stdin 写入 TCP；接收端关闭时返回 `Ok(())`。
pub async fn write_loop<W>(
    mut writer: W,
    mut rx: mpsc::Receiver<ClientMsg>,
    mut stdin_rx: mpsc::Receiver<Vec<u8>>,
) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut stdin_open = true;
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { break };
                write_control(&mut writer, &msg)
                    .await
                    .context("failed to write control message")?;
            }
            data = stdin_rx.recv(), if stdin_open => {
                match data {
                    Some(data) => {
                        // 空 Vec 表示 client stdin EOF。
                        write_stdio(&mut writer, STDIO_STDIN, &data)
                            .await
                            .context("failed to write app stdin")?;
                        if data.is_empty() {
                            stdin_open = false;
                        }
                    }
                    None => stdin_open = false,
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use litway_protocol::PixelFormat;

    #[test]
    fn late_frame_does_not_reopen_closed_window() {
        let state = ClientState::new();
        state.open_window(7, 1, None, 2, 2);
        state.mark_window_closed(7);
        state.remove_window(7);
        let frame = Arc::new(Frame {
            meta: FrameMeta {
                app: 1,
                window: 7,
                serial: 1,
                width: 2,
                height: 2,
                format: PixelFormat::Xrgb8888,
                transform: 0,
                scale: 1,
                pixel_len: 16,
                codec: FrameCodec::Raw,
            },
            pixels: vec![0u8; 16].into(),
        });
        store_frame(&state, frame);
        assert!(
            state.window(7).is_none(),
            "a late frame must not recreate a closed window"
        );
    }

    /// 握手逻辑与传输无关：duplex 模拟 server 返回 Welcome。
    #[tokio::test]
    async fn handshake_over_duplex() {
        let (client, mut server) = tokio::io::duplex(64 * 1024);
        let server_task = tokio::spawn(async move {
            let framed = read_framed(&mut server, MAX_FRAME_BYTES)
                .await
                .expect("read hello");
            assert_eq!(framed.kind, KIND_CONTROL);
            match decode_control::<ClientMsg>(&framed.body).expect("decode hello") {
                ClientMsg::Hello {
                    version,
                    token,
                    encode,
                    ..
                } => {
                    assert_eq!(version, PROTOCOL_VERSION);
                    assert!(token.is_none());
                    assert_eq!(encode, Some(true));
                }
                other => panic!("unexpected hello: {other:?}"),
            }
            write_control(
                &mut server,
                &ServerMsg::Welcome {
                    version: PROTOCOL_VERSION,
                },
            )
            .await
            .expect("write welcome");
            // 等 client 读完 Welcome 再关闭，避免对端提前 EOF。
            let mut buf = [0u8; 1];
            let _ = tokio::io::AsyncReadExt::read(&mut server, &mut buf).await;
        });

        let request = SessionRequest {
            encode: Some(true),
            ..SessionRequest::default()
        };
        let stream = handshake(client, None, request).await.expect("handshake");
        drop(stream);
        server_task.await.expect("server task");
    }

    /// StdioChild 在真实子进程上双向读写（`cat` 回显）。
    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_child_roundtrips_bytes() {
        use tokio::io::AsyncReadExt;

        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        let child = cmd.spawn().expect("spawn cat");
        let mut io = StdioChild::new(child).expect("wire stdio");

        io.write_all(b"ping").await.expect("write");
        io.flush().await.expect("flush");
        let mut buf = [0u8; 4];
        io.read_exact(&mut buf).await.expect("read");
        assert_eq!(&buf, b"ping");
    }
}
