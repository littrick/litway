use std::io::Read;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::bail;
use clap::{Parser, Subcommand};

use litway_client::control::{self, ControlContext};
use litway_protocol::{
    ClientMsg, CtlReq, CtlRes, Metrics, TerminalSize, format_bytes, format_latency, format_rate,
};

#[derive(Debug, Parser)]
#[command(
    name = "litway-client",
    version,
    about = "Frame client + local screenshot control",
    subcommand_precedence_over_arg = true
)]
struct Cli {
    /// Local control socket. Omit to disable; pass without a value (or empty)
    /// to use $XDG_RUNTIME_DIR/litway-client.sock; pass a path to override.
    #[arg(long, global = true, num_args = 0..=1, default_missing_value = "__default__", value_name = "PATH")]
    control: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum AudioMode {
    /// 连接本机 server 时关闭（声音已在同一台机器），远端时开启。
    Auto,
    /// 总是推流并在 client 本地播放。
    On,
    /// 从不推流。
    Off,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Connect to a litway-server and keep the latest frame per app.
    Run {
        #[arg(long)]
        connect: String,

        #[arg(long)]
        token: Option<String>,

        /// 关闭 GUI，使用 headless 模式（容器/截图/调试）。
        #[arg(long)]
        headless: bool,

        /// 不发送 Launch；只观察 server 上已有的 app（回归/调试模式）。
        #[arg(long)]
        no_launch: bool,

        /// 显示 client 自绘标题栏/菜单栏。默认不显示；APP 没有自带菜单时加上。
        #[arg(long)]
        titlebar: bool,

        /// 音频推流：auto 在连接远端 server 时开启，本机连接关闭。
        #[arg(long, value_enum, default_value = "auto")]
        audio: AudioMode,

        /// 本 client session 的帧率上限；0 表示沿用 server 默认。
        #[arg(long, default_value_t = 0)]
        fps: u16,

        /// 在 server 沙盒内启动的命令；放在 `--` 之后。
        #[arg(last = true, num_args = 0..)]
        command: Vec<String>,
    },

    /// List known applications.
    List,

    /// Show the latest traffic snapshot pushed by the server.
    Traffic,

    /// Configure a single window's size/fps.
    ConfigureWindow {
        window: u64,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
        #[arg(long)]
        fps: u16,
    },

    /// Ask the remote APP to close a window (testing/remote control).
    CloseWindow { window: u64 },

    /// Inject a keyboard event into a window (testing/remote control).
    Key {
        window: u64,
        #[arg(long)]
        keycode: u32,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pressed: bool,
        #[arg(long, default_value_t = 0)]
        modifiers: u32,
    },

    /// Inject a pointer press/release into a window (testing/remote control).
    Pointer {
        window: u64,
        #[arg(long)]
        x: f32,
        #[arg(long)]
        y: f32,
        #[arg(long, default_value_t = 0x110)]
        button: u32,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pressed: bool,
    },

    /// Write the latest frame of one app as PNG.
    Screenshot { app: String, out: PathBuf },

    /// Suggest a size/fps for an app.
    Configure {
        app: String,

        #[arg(long)]
        width: u32,

        #[arg(long)]
        height: u32,

        #[arg(long)]
        fps: u16,
    },
}

fn default_control_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let name = if cfg!(windows) {
            "litway-client.port"
        } else {
            "litway-client.sock"
        };
        return PathBuf::from(dir).join(name);
    }
    let name = if cfg!(windows) {
        "litway-client.port"
    } else {
        "litway-client.sock"
    };
    std::env::temp_dir().join(name)
}

/// run 模式：未指定 --control 时不创建；空值/空字符串使用默认路径。
fn run_control_path(explicit: &Option<PathBuf>) -> Option<PathBuf> {
    match explicit {
        None => None,
        Some(path) if path.as_os_str().is_empty() || path.as_os_str() == "__default__" => {
            Some(default_control_path())
        }
        Some(path) => Some(path.clone()),
    }
}

/// 查询命令：未指定 --control 时仍连接默认路径（但不会创建 socket）。
fn query_control_path(explicit: &Option<PathBuf>) -> PathBuf {
    run_control_path(explicit).unwrap_or_else(default_control_path)
}
fn print_metrics(metrics: &Metrics) {
    if metrics.sessions.is_empty() && metrics.apps.is_empty() {
        println!("(no metrics yet)");
        return;
    }
    for session in &metrics.sessions {
        println!(
            "SESSION {:<4} apps={} windows={} A2S={} S2A={} C2S={} S2C={} frames={} bytes={} coalesced={} fps={:.1} latency={}",
            session.session,
            session.apps,
            session.windows,
            format_rate(session.app_to_server_bps),
            format_rate(session.server_to_app_bps),
            format_rate(session.client_to_server_bps),
            format_rate(session.server_to_client_bps),
            session.frames_published,
            format_bytes(session.frame_bytes),
            session.coalesced,
            session.fps_milli as f64 / 1000.0,
            if session.latency_us > 0 {
                format_latency(session.latency_us)
            } else {
                "-".to_string()
            }
        );
        for app in metrics
            .apps
            .iter()
            .filter(|app| app.owner.unwrap_or(0) == session.session)
        {
            println!(
                "  APP {:<4} title={:?} A2S={} S2A={} frames={} bytes={} coalesced={} fps={:.1}",
                app.app,
                app.title,
                format_rate(app.app_to_server_bps),
                format_rate(app.server_to_app_bps),
                app.frames_published,
                format_bytes(app.frame_bytes),
                app.coalesced,
                app.fps_milli as f64 / 1000.0
            );
            for window in &app.windows {
                println!(
                    "    WIN {:<4} {}x{}@{} frames={} bytes={} rate={} fps={:.1} coalesced={} pub→tcp={}us recv={} draw={} drop={} recv→draw={}us",
                    window.window,
                    window.width,
                    window.height,
                    window.fps,
                    window.frames_published,
                    format_bytes(window.frame_bytes),
                    format_rate(window.frame_bytes_bps),
                    window.fps_milli as f64 / 1000.0,
                    window.coalesced,
                    window.publish_to_write_us,
                    window.client_received,
                    window.client_rendered,
                    window.client_dropped,
                    window.client_render_us
                );
            }
        }
    }
}

fn print_res(res: CtlRes) -> anyhow::Result<()> {
    match res {
        CtlRes::Apps(apps) => {
            println!("ID  APP_ID  TITLE            SIZE      FPS  FRAME  SERIAL");
            for app in apps {
                println!(
                    "{:<3} {:<7} {:<16} {:<9} {:<4} {:<6} {}",
                    app.app,
                    app.app_id.as_deref().unwrap_or("-"),
                    app.title.as_deref().unwrap_or("-"),
                    format!("{}x{}", app.width, app.height),
                    app.fps,
                    if app.has_frame { "yes" } else { "no" },
                    app.last_serial,
                );
            }
        }
        CtlRes::Traffic(traffic) => {
            println!(
                "A2S APP→SERVER    {:>10}  {:>12}",
                format_bytes(traffic.app_to_server),
                format_rate(traffic.app_to_server_bps)
            );
            println!(
                "S2A SERVER→APP    {:>10}  {:>12}",
                format_bytes(traffic.server_to_app),
                format_rate(traffic.server_to_app_bps)
            );
            println!(
                "S2C SERVER→CLIENT {:>10}  {:>12}",
                format_bytes(traffic.server_to_client),
                format_rate(traffic.server_to_client_bps)
            );
            println!(
                "C2S CLIENT→SERVER {:>10}  {:>12}",
                format_bytes(traffic.client_to_server),
                format_rate(traffic.client_to_server_bps)
            );
        }
        CtlRes::Metrics(metrics) => print_metrics(&metrics),
        CtlRes::Ok => println!("ok"),
        CtlRes::Err(error) => bail!("{error}"),
    }
    Ok(())
}

/// 初始化 tracing；重复调用安全。
///
/// 自己安装 log→tracing 桥（而不是用 `try_init`），以便过滤 GPUI 的
/// teardown 误报：窗口销毁瞬间 GPUI 仍会把平台事件回调投递给已经移除
/// 的窗口，其内部 `log_err` 打出 "window not found"。这不是 client 的
/// 错误，也无助于定位问题。
fn init_logging() {
    use tracing_subscriber::Layer;
    use tracing_subscriber::filter::FilterFn;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::{EnvFilter, fmt};

    let raw = std::env::var("RUST_LOG").unwrap_or_default();
    let filter = EnvFilter::try_new(log_filter_spec(&raw))
        .unwrap_or_else(|_| EnvFilter::new("litway_client=info,warn,blade_graphics=warn"));
    // stdout 要留给 APP 的直通输出，日志统一写 stderr。
    let fmt_layer = fmt::layer()
        .with_writer(std::io::stderr)
        .with_filter(filter);
    // 与 server 相同：LITWAY_TRACE 存在时额外写一份 Perfetto trace；
    // fmt 过滤不影响 trace，debug/trace 事件仍然会进 trace 文件。
    let perfetto = std::env::var_os("LITWAY_TRACE").and_then(|path| {
        match litway_trace::PerfettoLayer::with_handle(&path) {
            Ok((layer, handle)) => {
                litway_client::trace::install(handle);
                Some(layer.with_filter(FilterFn::new(litway_trace::is_litway_target)))
            }
            Err(error) => {
                eprintln!(
                    "litway-trace: 无法创建 {:?}: {error}",
                    std::path::Path::new(&path)
                );
                None
            }
        }
    });
    let subscriber = tracing_subscriber::registry()
        .with(fmt_layer)
        .with(perfetto);
    if tracing::subscriber::set_global_default(subscriber).is_err() {
        return;
    }
    if log::set_boxed_logger(Box::new(GpuiLogFilter {
        inner: tracing_log::LogTracer::new(),
    }))
    .is_ok()
    {
        log::set_max_level(log::LevelFilter::Trace);
    }
}

/// 只过滤 GPUI 对已移除窗口的 "window not found"，其余日志原样转发。
struct GpuiLogFilter {
    inner: tracing_log::LogTracer,
}

impl log::Log for GpuiLogFilter {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        self.inner.enabled(metadata)
    }

    fn log(&self, record: &log::Record<'_>) {
        if !is_gpui_teardown_noise(record) {
            self.inner.log(record);
        }
    }

    fn flush(&self) {
        self.inner.flush();
    }
}

/// GPUI 销毁窗口时仍会把平台事件回调投递给已经移除的 window，
/// 内部 `log_err` 打出 "window not found"。只丢弃这一种记录。
fn is_gpui_teardown_noise(record: &log::Record<'_>) -> bool {
    record.level() == log::Level::Error
        && record.file().is_some_and(is_gpui_window_file)
        && record.args().to_string().starts_with("window not found")
}

fn is_gpui_window_file(file: &str) -> bool {
    let file = file.replace('\\', "/");
    (file.contains("/gpui-") || file.contains("/gpui/")) && file.ends_with("/src/window.rs")
}

#[cfg(test)]
mod log_filter_tests {
    use super::*;

    fn record(
        level: log::Level,
        file: &'static str,
        args: std::fmt::Arguments<'static>,
    ) -> log::Record<'static> {
        log::Record::builder()
            .level(level)
            .file(Some(file))
            .args(args)
            .build()
    }

    #[test]
    fn only_filters_gpui_window_teardown_noise() {
        let gpui = r"C:\Users\aws\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\gpui-0.2.2\src\window.rs";
        assert!(is_gpui_teardown_noise(&record(
            log::Level::Error,
            gpui,
            format_args!("window not found")
        )));
        assert!(!is_gpui_teardown_noise(&record(
            log::Level::Error,
            gpui,
            format_args!("renderer lost")
        )));
        assert!(!is_gpui_teardown_noise(&record(
            log::Level::Warn,
            gpui,
            format_args!("window not found")
        )));
        assert!(!is_gpui_teardown_noise(&record(
            log::Level::Error,
            r"C:\tmp\gpui-0.2.2\src\app.rs",
            format_args!("window not found")
        )));
    }
}

/// 默认过滤规则：未设置 RUST_LOG 时只看 litway；设置了全局 info 时，
/// 仍把 Blade 的 GPU 资源 INFO 日志压到 warn（其源码用 info! 打印，
/// 过滤器无法改写事件级别）。用户显式配置 blade_graphics 时尊重用户。
fn log_filter_spec(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches(',');
    let base = if raw.is_empty() {
        "litway_client=info,warn"
    } else {
        raw
    };
    let has_blade = base
        .split(',')
        .any(|directive| directive.split('=').next().map(str::trim) == Some("blade_graphics"));
    if has_blade {
        base.to_string()
    } else {
        format!("{base},blade_graphics=warn")
    }
}

/// 网络循环包装：连接意外结束时通知 GUI 主循环。
#[allow(clippy::too_many_arguments)]
async fn run_network(
    connect: &str,
    token: Option<String>,
    control_path: Option<PathBuf>,
    state: Arc<litway_client::store::ClientState>,
    command: Vec<String>,
    launch: bool,
    audio: AudioMode,
    fps: u16,
) -> anyhow::Result<()> {
    let result = run_network_loop(
        connect,
        token,
        control_path,
        state.clone(),
        command,
        launch,
        audio,
        fps,
    )
    .await;
    if !state.launch_exited() {
        let reason = match &result {
            Ok(()) => "server connection closed".to_string(),
            Err(error) => format!("server connection closed: {error:#}"),
        };
        tracing::warn!(%reason, "network loop ended; notifying UI");
        state.set_connection_closed(reason);
    }
    result
}

/// TCP 连接 + 本地控制 socket 的常驻逻辑。
#[allow(clippy::too_many_arguments)]
async fn run_network_loop(
    connect: &str,
    token: Option<String>,
    control_path: Option<PathBuf>,
    state: Arc<litway_client::store::ClientState>,
    command: Vec<String>,
    launch: bool,
    audio: AudioMode,
    fps: u16,
) -> anyhow::Result<()> {
    if fps > 240 {
        bail!("--fps must be 0..=240");
    }
    state.set_fps_cap(fps);
    state.set_process_path(command.first().cloned());
    let stream = litway_client::net::connect(connect, token).await?;

    // 交互式终端才启用 PTY；管道/重定向/--no-launch 保持原样。
    let terminal = if launch { RawTerminal::enable() } else { None };
    let tty = terminal.as_ref().map(RawTerminal::size);
    let term = tty
        .as_ref()
        .and_then(|_| std::env::var("TERM").ok())
        .filter(|term| !term.is_empty());

    let (reader_half, writer_half) = stream.into_split();
    let (server_tx, server_rx) = tokio::sync::mpsc::channel(16);
    let launch_tx = server_tx.clone();
    let resize_tx = server_tx.clone();
    state.set_input_sender(server_tx.clone());
    let audio_enabled = match audio {
        AudioMode::On => true,
        AudioMode::Off => false,
        AudioMode::Auto => !is_loopback_connect(connect),
    };
    if audio_enabled {
        if let Some(audio_tx) = litway_client::audio::spawn_player().await {
            state.set_audio_sender(audio_tx);
            let opus = litway_client::audio::opus_available();
            tracing::info!(opus, "audio streaming enabled");
            let _ = server_tx
                .send(ClientMsg::SetAudio {
                    enabled: true,
                    opus,
                })
                .await;
        }
    } else {
        tracing::info!(?audio, "audio streaming disabled");
    }
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let control_task = match control_path.clone() {
        Some(path) => tokio::spawn(control::serve(
            path,
            ControlContext {
                state: state.clone(),
                server_tx,
                shutdown: shutdown.clone(),
            },
        )),
        None => {
            drop(server_tx);
            tokio::spawn(async { std::future::pending::<std::io::Result<()>>().await })
        }
    };
    let reader_task = tokio::spawn(litway_client::net::read_loop(reader_half, state.clone()));
    let (stdin_tx, stdin_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    let writer_task = tokio::spawn(litway_client::net::write_loop(
        writer_half,
        server_rx,
        stdin_rx,
    ));

    // 每秒发一次 Ping，用于标题栏显示 TCP 往返延迟。
    let ping_state = state.clone();
    tokio::spawn(async move {
        let start = std::time::Instant::now();
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            ticker.tick().await;
            let nonce = start.elapsed().as_micros() as u64 + 1;
            let client_ns = litway_trace::now_ns();
            ping_state.begin_ping(nonce, client_ns);
            ping_state.send_input(ClientMsg::Ping { nonce, client_ns });
        }
    });

    if launch {
        // 必须先发 Launch，再启动 stdin 转发；两者走不同的 mpsc 通道，
        // 先发 stdin 可能让字节先于 Launch 到达 server 而被丢弃。
        launch_tx
            .send(ClientMsg::Launch { command, tty, term })
            .await
            .map_err(|_| anyhow::anyhow!("failed to send Launch to server"))?;
        spawn_stdin_relay(stdin_tx);
        if tty.is_some() {
            spawn_resize_relay(resize_tx);
        }
    } else {
        drop(stdin_tx);
    }

    match &control_path {
        Some(path) => tracing::info!("connected; control socket {}", path.display()),
        None => tracing::info!("connected; control socket disabled"),
    }
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = shutdown.notified() => {}
        result = reader_task => { result??; }
        result = writer_task => { result??; }
        result = control_task => { result??; }
        _ = state.wait_launch_exited(), if launch => {
            tracing::info!(code = state.launch_code(), "client launch process exited");
        }
    }
    if let Some(path) = &control_path {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}

/// 本地终端 raw mode 守卫；drop 时恢复原 termios。
#[cfg(unix)]
struct RawTerminal {
    original: nix::sys::termios::Termios,
}

#[cfg(unix)]
impl RawTerminal {
    fn enable() -> Option<Self> {
        use std::io::IsTerminal;

        if !std::io::stdin().is_terminal() {
            return None;
        }
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(0) };
        let original = nix::sys::termios::tcgetattr(fd).ok()?;
        let mut raw = original.clone();
        // 关闭本地 ECHO/ICANON/ISIG：Ctrl-C 作为 0x03 原样发给远端 PTY，
        // 由远端行规程产生 SIGINT；本地只负责显示远端回显。
        nix::sys::termios::cfmakeraw(&mut raw);
        // cfmakeraw 会清掉 OPOST，导致 client 自身日志的 '\n' 不回车。
        // 输入仍保持 raw，仅恢复输出换行处理。
        raw.output_flags |=
            nix::sys::termios::OutputFlags::OPOST | nix::sys::termios::OutputFlags::ONLCR;
        nix::sys::termios::tcsetattr(fd, nix::sys::termios::SetArg::TCSANOW, &raw).ok()?;
        Some(Self { original })
    }

    fn size(&self) -> TerminalSize {
        terminal_size()
    }
}

#[cfg(unix)]
impl Drop for RawTerminal {
    fn drop(&mut self) {
        let fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(0) };
        let _ =
            nix::sys::termios::tcsetattr(fd, nix::sys::termios::SetArg::TCSANOW, &self.original);
    }
}

#[cfg(unix)]
fn terminal_size() -> TerminalSize {
    let mut winsize: nix::libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { nix::libc::ioctl(0, nix::libc::TIOCGWINSZ, &mut winsize) };
    if rc == 0 && winsize.ws_row > 0 && winsize.ws_col > 0 {
        TerminalSize {
            rows: winsize.ws_row,
            cols: winsize.ws_col,
        }
    } else {
        TerminalSize::DEFAULT
    }
}

#[cfg(not(unix))]
struct RawTerminal;

#[cfg(not(unix))]
impl RawTerminal {
    fn enable() -> Option<Self> {
        None
    }

    fn size(&self) -> TerminalSize {
        TerminalSize::DEFAULT
    }
}

#[cfg(unix)]
fn spawn_resize_relay(tx: tokio::sync::mpsc::Sender<ClientMsg>) {
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};

        let Ok(mut sig) = signal(SignalKind::window_change()) else {
            return;
        };
        while sig.recv().await.is_some() {
            let size = terminal_size();
            if tx
                .send(ClientMsg::TerminalResize {
                    rows: size.rows,
                    cols: size.cols,
                })
                .await
                .is_err()
            {
                break;
            }
        }
    });
}

#[cfg(not(unix))]
fn spawn_resize_relay(_tx: tokio::sync::mpsc::Sender<ClientMsg>) {}

/// 用独立线程读本地 stdin，避免 Tokio blocking 池阻塞进程退出。
fn spawn_stdin_relay(tx: tokio::sync::mpsc::Sender<Vec<u8>>) {
    let spawned = std::thread::Builder::new()
        .name("litway-client-stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut stdin = stdin.lock();
            let mut buf = [0u8; 8192];
            loop {
                match stdin.read(&mut buf) {
                    Ok(0) => {
                        // 空 chunk 表示 EOF。
                        let _ = tx.blocking_send(Vec::new());
                        break;
                    }
                    Ok(n) => {
                        if tx.blocking_send(buf[..n].to_vec()).is_err() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => {
                        tracing::debug!(%error, "stdin read ended");
                        break;
                    }
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "failed to start stdin relay");
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_network_thread(
    connect: String,
    token: Option<String>,
    control_path: Option<PathBuf>,
    state: Arc<litway_client::store::ClientState>,
    command: Vec<String>,
    launch: bool,
    audio: AudioMode,
    fps: u16,
) -> anyhow::Result<()> {
    std::thread::Builder::new()
        .name("litway-client-net".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    tracing::error!(%error, "创建 client 网络 runtime 失败");
                    return;
                }
            };
            if let Err(error) = runtime.block_on(run_network(
                &connect,
                token,
                control_path,
                state,
                command,
                launch,
                audio,
                fps,
            )) {
                tracing::error!(%error, "client 网络循环退出");
            }
        })?;
    Ok(())
}

/// server 在 localhost 时声音本来就在同一台机器，不需要推流。
fn is_loopback_connect(addr: &str) -> bool {
    let host = if let Some(rest) = addr.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        addr.rsplit_once(':').map(|(host, _)| host).unwrap_or(addr)
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

fn main() -> anyhow::Result<()> {
    ensure_vulkan_fallback();
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

/// 无显式 GPU 配置、无 DRI 设备时，自动使用镜像内的 Lavapipe。
#[cfg(target_os = "linux")]
fn ensure_vulkan_fallback() {
    const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";
    let configured = std::env::var_os("VK_ICD_FILENAMES").is_some_and(|value| !value.is_empty());
    if should_use_software_vulkan(
        configured,
        Path::new("/dev/dri").exists(),
        Path::new(LAVAPIPE_ICD).exists(),
    ) {
        // SAFETY: 在 Tokio/GPUI 启动前调用，此时没有并发读取环境变量的线程。
        unsafe { std::env::set_var("VK_ICD_FILENAMES", LAVAPIPE_ICD) };
    }
}

#[cfg(not(target_os = "linux"))]
fn ensure_vulkan_fallback() {}

#[cfg(target_os = "linux")]
fn should_use_software_vulkan(configured: bool, has_dri: bool, has_icd: bool) -> bool {
    !configured && !has_dri && has_icd
}

async fn async_main() -> anyhow::Result<()> {
    init_logging();
    let cli = Cli::parse();
    let run_control = run_control_path(&cli.control);
    let query_control = query_control_path(&cli.control);

    match &cli.command {
        Command::Run {
            connect,
            token,
            headless,
            no_launch,
            titlebar,
            audio,
            fps,
            command,
        } => {
            let gui = !*headless;
            tracing::info!(
                connect = %connect,
                token = token.is_some(),
                gui,
                titlebar = *titlebar,
                audio = ?audio,
                fps = *fps,
                command = ?command,
                control = ?run_control,
                "litway-client run"
            );

            if gui {
                let state = Arc::new(litway_client::store::ClientState::new());
                spawn_network_thread(
                    connect.clone(),
                    token.clone(),
                    run_control.clone(),
                    state.clone(),
                    command.clone(),
                    !*no_launch,
                    *audio,
                    *fps,
                )?;
                return litway_client::ui::run(state, !*no_launch, *titlebar);
            }

            let state = Arc::new(litway_client::store::ClientState::new());
            run_network(
                connect,
                token.clone(),
                run_control.clone(),
                state,
                command.clone(),
                !*no_launch,
                *audio,
                *fps,
            )
            .await?;
        }
        Command::List => {
            let res = control::request(&query_control, CtlReq::List).await?;
            print_res(res)?;
        }
        Command::Traffic => {
            let res = control::request(&query_control, CtlReq::Traffic).await?;
            print_res(res)?;
            // traffic 同时给出 session/app/window 详细指标。
            let res = control::request(&query_control, CtlReq::Metrics).await?;
            print_res(res)?;
        }
        Command::ConfigureWindow {
            window,
            width,
            height,
            fps,
        } => {
            let res = control::request(
                &query_control,
                CtlReq::ConfigureWindow {
                    window: *window,
                    width: *width,
                    height: *height,
                    fps: *fps,
                },
            )
            .await?;
            print_res(res)?;
        }
        Command::CloseWindow { window } => {
            let res =
                control::request(&query_control, CtlReq::CloseWindow { window: *window }).await?;
            print_res(res)?;
        }
        Command::Key {
            window,
            keycode,
            pressed,
            modifiers,
        } => {
            let res = control::request(
                &query_control,
                CtlReq::Key {
                    window: *window,
                    keycode: *keycode,
                    pressed: *pressed,
                    modifiers: *modifiers,
                },
            )
            .await?;
            print_res(res)?;
        }
        Command::Pointer {
            window,
            x,
            y,
            button,
            pressed,
        } => {
            let res = control::request(
                &query_control,
                CtlReq::Pointer {
                    window: *window,
                    x: *x,
                    y: *y,
                    button: *button,
                    pressed: *pressed,
                },
            )
            .await?;
            print_res(res)?;
        }
        Command::Screenshot { app, out } => {
            let res = control::request(
                &query_control,
                CtlReq::Screenshot {
                    app: app.clone(),
                    path: out.to_string_lossy().into_owned(),
                },
            )
            .await?;
            print_res(res)?;
        }
        Command::Configure {
            app,
            width,
            height,
            fps,
        } => {
            let res = control::request(
                &query_control,
                CtlReq::Configure {
                    app: app.clone(),
                    width: *width,
                    height: *height,
                    fps: *fps,
                },
            )
            .await?;
            print_res(res)?;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::is_loopback_connect;
    use super::log_filter_spec;
    #[cfg(target_os = "linux")]
    use super::should_use_software_vulkan;

    #[test]
    fn detects_loopback_connect_addresses() {
        assert!(is_loopback_connect("127.0.0.1:7878"));
        assert!(is_loopback_connect("localhost:7878"));
        assert!(is_loopback_connect("[::1]:7878"));
        assert!(!is_loopback_connect("192.168.1.10:7878"));
        assert!(!is_loopback_connect("example.com:7878"));
    }

    #[test]
    fn software_vulkan_only_when_needed() {
        #[cfg(target_os = "linux")]
        {
            assert!(should_use_software_vulkan(false, false, true));
            assert!(!should_use_software_vulkan(true, false, true));
            assert!(!should_use_software_vulkan(false, true, true));
            assert!(!should_use_software_vulkan(false, false, false));
        }
    }

    #[test]
    fn blade_info_is_demoted_by_default() {
        assert_eq!(
            log_filter_spec(""),
            "litway_client=info,warn,blade_graphics=warn"
        );
        assert_eq!(log_filter_spec("info"), "info,blade_graphics=warn");
        assert_eq!(
            log_filter_spec("info,blade_graphics=info"),
            "info,blade_graphics=info"
        );
    }
}

#[cfg(test)]
mod control_path_tests {
    use super::*;

    #[test]
    fn no_flag_disables_control_but_defaults_for_queries() {
        assert_eq!(run_control_path(&None), None);
        assert!(query_control_path(&None).ends_with("litway-client.sock"));
    }

    #[test]
    fn empty_or_sentinel_uses_default() {
        let sentinel = Some(PathBuf::from("__default__"));
        assert!(
            run_control_path(&sentinel)
                .expect("default")
                .ends_with("litway-client.sock")
        );
        let empty = Some(PathBuf::new());
        assert!(
            run_control_path(&empty)
                .expect("default")
                .ends_with("litway-client.sock")
        );
    }

    #[test]
    fn explicit_path_is_used() {
        let path = Some(PathBuf::from("/tmp/custom.sock"));
        assert_eq!(run_control_path(&path), path);
        assert_eq!(query_control_path(&path), PathBuf::from("/tmp/custom.sock"));
    }

    #[test]
    fn cli_parses_optional_control_value() {
        let cli = Cli::try_parse_from([
            "litway-client",
            "run",
            "--control",
            "--connect",
            "127.0.0.1:1",
        ])
        .unwrap();
        assert_eq!(cli.control, Some(PathBuf::from("__default__")));

        let cli = Cli::try_parse_from([
            "litway-client",
            "run",
            "--control",
            "/tmp/x.sock",
            "--connect",
            "127.0.0.1:1",
        ])
        .unwrap();
        assert_eq!(cli.control, Some(PathBuf::from("/tmp/x.sock")));

        let cli =
            Cli::try_parse_from(["litway-client", "run", "--connect", "127.0.0.1:1"]).unwrap();
        assert_eq!(cli.control, None);
    }
}
