use std::io::Read;
#[cfg(target_os = "linux")]
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, bail};
use clap::{Args, Parser, Subcommand};

use litway_client::control::{self, ControlContext};
use litway_client::ctl_cli;
use litway_protocol::{ClientMsg, TerminalSize};

#[cfg(windows)]
use windows::Win32::Foundation::HANDLE;
#[cfg(windows)]
use windows::Win32::System::Console::{
    CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO, ENABLE_ECHO_INPUT, ENABLE_EXTENDED_FLAGS,
    ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT, ENABLE_PROCESSED_OUTPUT,
    ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetConsoleOutputCP,
    GetConsoleScreenBufferInfo, GetStdHandle, INPUT_RECORD, KEY_EVENT, KEY_EVENT_RECORD,
    LEFT_ALT_PRESSED, LEFT_CTRL_PRESSED, RIGHT_ALT_PRESSED, RIGHT_CTRL_PRESSED, ReadConsoleInputW,
    SHIFT_PRESSED, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetConsoleMode, SetConsoleOutputCP,
};

#[derive(Debug, Parser)]
#[command(
    name = "litway",
    version,
    about = "litway frame client",
    subcommand_precedence_over_arg = true
)]
struct Cli {
    /// 传输方式之外的 litway 选项（放在子命令之前）。
    #[command(flatten)]
    run: RunArgs,

    #[command(subcommand)]
    command: Command,

    /// 启用本地 monitor socket（默认关闭）；litway-ctl 通过它控制本 client。
    #[arg(long, global = true, help_heading = "监控")]
    monitor: bool,

    /// 覆盖 monitor endpoint 路径（隐含启用）。
    #[arg(long, global = true, value_name = "PATH", help_heading = "监控")]
    monitor_path: Option<PathBuf>,

    /// ssh 可执行文件；默认取 LITWAY_SSH 或 PATH 中的 ssh。
    #[arg(long, value_name = "PATH", help_heading = "SSH")]
    ssh: Option<String>,

    /// 远端 litwayd 路径/命令（ssh 模式），默认 `litwayd`。
    #[arg(long, default_value = "litwayd", value_name = "PATH", help_heading = "SSH")]
    ssh_litwayd: String,
}

#[derive(Debug, Clone, Args)]
struct RunArgs {
    #[arg(long, help_heading = "连接")]
    token: Option<String>,

    /// 本 client session 的帧率上限；0 表示沿用 server 默认。
    #[arg(long, default_value_t = 0, help_heading = "会话输出")]
    fps: u16,

    /// 显式请求 APP 输出宽度（最高优先级）。
    #[arg(long, help_heading = "会话输出")]
    width: Option<u32>,

    /// 显式请求 APP 输出高度（最高优先级）。
    #[arg(long, help_heading = "会话输出")]
    height: Option<u32>,

    /// 视频编码：auto 按传输决定（unix raw / TCP H.264）。
    #[arg(long, value_enum, default_value = "auto", help_heading = "会话输出")]
    codec: CodecMode,

    /// 不发送 Launch，只观察 server 上已有的 app。
    #[arg(long, help_heading = "启动")]
    no_launch: bool,

    /// 不显示 GUI 窗口（截图/调试）。
    #[arg(long, help_heading = "窗口 UI")]
    no_gui: bool,

    /// 显示 client 自绘标题栏/菜单栏。
    #[arg(long, help_heading = "窗口 UI")]
    titlebar: bool,

    /// 在窗口左上角显示调试 HUD。
    #[arg(long, help_heading = "窗口 UI")]
    hud: bool,

    /// 音频推流：auto 在本机连接时关闭，远端时开启。
    #[arg(long, value_enum, default_value = "auto", help_heading = "音频")]
    audio: AudioMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum CodecMode {
    /// 按传输决定（unix socket raw，TCP H.264）。
    Auto,
    /// 不编码，直接发原始像素。
    Raw,
    /// H.264 编码。
    H264,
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
    /// 直接 TCP 连接：`tcp IP:PORT` 或 `tcp unix:/path`。
    Tcp {
        /// 连接地址：`IP:PORT`，或 `unix:/path/to/client.sock`。
        addr: String,

        /// 在 server 沙盒内启动的命令；放在 `--` 之后；省略则启动默认 shell。
        #[arg(last = true, num_args = 0.., help_heading = "启动")]
        command: Vec<String>,
    },

    /// 通过 ssh stdio 隧道连接远端 litwayd；`ssh` 之后的参数透传给 ssh。
    Ssh {
        /// 原样传给 ssh 的参数（如 `user@host`、`-p 22`、`-L ...`）。
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, num_args = 0..)]
        args: Vec<String>,
    },
}

/// 连接目标：TCP 地址，或通过 ssh stdio 隧道。
#[derive(Debug, Clone)]
enum Endpoint {
    Tcp(String),
    Ssh(SshSpec),
}

#[derive(Debug, Clone)]
struct SshSpec {
    ssh: String,
    args: Vec<String>,
}

impl Endpoint {
    fn is_loopback(&self) -> bool {
        match self {
            Endpoint::Tcp(addr) => is_loopback_connect(addr),
            Endpoint::Ssh(_) => false,
        }
    }

    fn describe(&self) -> String {
        match self {
            Endpoint::Tcp(addr) => addr.clone(),
            Endpoint::Ssh(spec) => format!("{} {}", spec.ssh, spec.args.join(" ")),
        }
    }
}

/// ssh 可执行文件：`--ssh` > `LITWAY_SSH` > PATH 中的 `ssh`。
fn ssh_binary(explicit: Option<&str>) -> String {
    if let Some(path) = explicit {
        return path.to_string();
    }
    if let Ok(path) = std::env::var("LITWAY_SSH")
        && !path.is_empty()
    {
        return path;
    }
    "ssh".to_string()
}

/// 构造 ssh 参数：`-T <user args...> <remote> --stdio`。
///
/// destination 必须是最后一个用户参数；`-t`/`-W`/`-N`/`-f` 会破坏
/// stdio 语义，直接拒绝。
fn ssh_args(user: &[String], remote_litwayd: &str) -> anyhow::Result<Vec<String>> {
    if user.is_empty() {
        bail!("ssh 参数不能为空（需要 ... [选项] user@host）");
    }

    let mut destination = None;
    let mut index = 0;
    while index < user.len() {
        let arg = &user[index];
        if arg == "--" {
            index += 1;
            if index < user.len() {
                destination = Some(index);
            }
            break;
        }
        if arg.starts_with('-') {
            for rejected in ["-t", "-W", "-N", "-f"] {
                if arg == rejected {
                    bail!("ssh 参数 {rejected} 与 stdio 模式不兼容");
                }
            }
            index += if ssh_option_takes_value(arg) { 2 } else { 1 };
        } else {
            destination = Some(index);
            index += 1;
        }
    }

    let Some(destination) = destination else {
        bail!("ssh 参数缺少 destination（user@host）");
    };
    if destination + 1 != user.len() {
        bail!("ssh destination 必须是最后一个参数（选项请放在它之前）");
    }

    let mut args = Vec::with_capacity(user.len() + 3);
    args.push("-T".to_string());
    args.extend_from_slice(user);
    args.push(remote_litwayd.to_string());
    args.push("--stdio".to_string());
    Ok(args)
}

/// ssh 里需要取下一个 token 作为值的短选项。
fn ssh_option_takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "-B" | "-b"
            | "-c"
            | "-D"
            | "-E"
            | "-e"
            | "-F"
            | "-I"
            | "-i"
            | "-J"
            | "-L"
            | "-l"
            | "-m"
            | "-O"
            | "-o"
            | "-p"
            | "-Q"
            | "-R"
            | "-S"
            | "-W"
            | "-w"
    )
}

/// 拉起 ssh 子进程；stdout/stdin 作为协议通道，stderr 继承给用户。
fn spawn_ssh(spec: &SshSpec) -> anyhow::Result<tokio::process::Child> {
    use std::process::Stdio;

    let configure = |command: &mut tokio::process::Command| {
        command
            .args(&spec.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true);
    };

    let mut command = tokio::process::Command::new(&spec.ssh);
    configure(&mut command);

    match command.spawn() {
        Ok(child) => Ok(child),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(windows)]
            if spec.ssh == "ssh"
                && let Ok(root) = std::env::var("SystemRoot")
            {
                let fallback = format!(r"{root}\System32\OpenSSH\ssh.exe");
                if std::path::Path::new(&fallback).exists() {
                    return tokio::process::Command::new(fallback)
                        .args(&spec.args)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::inherit())
                        .kill_on_drop(true)
                        .spawn()
                        .with_context(|| "failed to spawn ssh");
                }
            }
            Err(error).with_context(|| format!("failed to spawn {}", spec.ssh))
        }
        Err(error) => Err(error).with_context(|| format!("failed to spawn {}", spec.ssh)),
    }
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

/// GPUI 销毁窗口时的已知噪声，只丢弃这两类记录。
///
/// 1. 销毁后仍把平台事件投递给已移除的 window，`log_err` 打出
///    "window not found"；
/// 2. 我们用 `WM_CLOSE` 原生销毁窗口后，`WindowsWindow::drop` 仍会对已销毁
///    的 HWND 调 `RevokeDragDrop`/`DestroyWindow`，打出无效句柄
///    （0x80040102 / 0x80070578）。窗口本身已正常关闭。
fn is_gpui_teardown_noise(record: &log::Record<'_>) -> bool {
    if record.level() != log::Level::Error {
        return false;
    }
    let message = record.args().to_string();
    let file = record.file();
    if file.is_some_and(is_gpui_windows_window_file)
        && (message.contains("0x80040102") || message.contains("0x80070578"))
    {
        return true;
    }
    file.is_some_and(is_gpui_window_file) && message.starts_with("window not found")
}

fn is_gpui_window_file(file: &str) -> bool {
    let file = file.replace('\\', "/");
    (file.contains("/gpui-") || file.contains("/gpui/")) && file.ends_with("/src/window.rs")
}

fn is_gpui_windows_window_file(file: &str) -> bool {
    let file = file.replace('\\', "/");
    (file.contains("/gpui-") || file.contains("/gpui/"))
        && file.ends_with("/src/platform/windows/window.rs")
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

    #[test]
    fn filters_gpui_native_close_invalid_handle_errors() {
        let win = r"C:\Users\aws\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f\gpui-0.2.2\src\platform\windows\window.rs";
        assert!(is_gpui_teardown_noise(&record(
            log::Level::Error,
            win,
            format_args!(
                "Error {{ code: HRESULT(0x80040102), message: \"无效的窗口句柄\" }}"
            )
        )));
        assert!(is_gpui_teardown_noise(&record(
            log::Level::Error,
            win,
            format_args!(
                "Error {{ code: HRESULT(0x80070578), message: \"无效的窗口句柄。\" }}"
            )
        )));
        // 同一文件的其他错误不能吞。
        assert!(!is_gpui_teardown_noise(&record(
            log::Level::Error,
            win,
            format_args!("renderer lost")
        )));
        // 同样错误码来自其它文件也不能吞（避免误伤）。
        assert!(!is_gpui_teardown_noise(&record(
            log::Level::Error,
            r"C:\tmp\gpui-0.2.2\src\app.rs",
            format_args!("HRESULT(0x80070578)")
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
    endpoint: &Endpoint,
    token: Option<String>,
    control_path: Option<PathBuf>,
    state: Arc<litway_client::store::ClientState>,
    command: Vec<String>,
    launch: bool,
    audio: AudioMode,
    fps: u16,
    request: litway_client::net::SessionRequest,
) -> anyhow::Result<()> {
    let result = run_network_loop(
        endpoint,
        token,
        control_path,
        state.clone(),
        command,
        launch,
        audio,
        fps,
        request,
    )
    .await;
    // 连接结束时只要还有窗口，UI 必须收到通知并退出；否则（launch 已退出
    // 且无窗口）属于正常收尾，不报错。只按 launch_exited 判断会让
    // code/browser 这类“launcher 先退出、窗口仍在”的会话永久停在最后一帧。
    if should_report_disconnect(state.launch_exited(), state.has_open_windows()) {
        let closed = match endpoint {
            Endpoint::Tcp(_) => "server connection closed",
            Endpoint::Ssh(_) => "ssh channel closed",
        };
        let reason = match &result {
            Ok(()) => closed.to_string(),
            Err(error) => format!("{closed}: {error:#}"),
        };
        tracing::warn!(%reason, "network loop ended; notifying UI");
        state.set_connection_closed(reason);
    }
    result
}

/// 网络循环结束时是否要把“连接已断”通知给 UI。
///
/// 只要还有窗口就必须通知，否则 UI 会停在最后一帧；只有 launch 已退出且
/// 没有窗口时才属于正常收尾。
fn should_report_disconnect(launch_exited: bool, has_open_windows: bool) -> bool {
    has_open_windows || !launch_exited
}

/// 网络连接 + 本地控制 socket 的常驻逻辑。
#[allow(clippy::too_many_arguments)]
async fn run_network_loop(
    endpoint: &Endpoint,
    token: Option<String>,
    control_path: Option<PathBuf>,
    state: Arc<litway_client::store::ClientState>,
    command: Vec<String>,
    launch: bool,
    audio: AudioMode,
    fps: u16,
    request: litway_client::net::SessionRequest,
) -> anyhow::Result<()> {
    if fps > 240 {
        bail!("--fps must be 0..=240");
    }
    state.set_fps_cap(fps);
    state.set_process_path(command.first().cloned());
    let stream = match endpoint {
        Endpoint::Tcp(addr) => litway_client::net::connect(addr, token, request).await?,
        Endpoint::Ssh(spec) => {
            tracing::info!(ssh = %spec.ssh, args = ?spec.args, "starting ssh tunnel");
            let child = spawn_ssh(spec)?;
            litway_client::net::connect_stdio(child, token, request).await?
        }
    };

    // 交互式终端才启用 PTY；管道/重定向/--no-launch 保持原样。
    let terminal = if launch { RawTerminal::enable() } else { None };
    let tty = terminal.as_ref().map(RawTerminal::size);
    let term = tty
        .as_ref()
        .and_then(|_| std::env::var("TERM").ok())
        .filter(|term| !term.is_empty());

    let (reader_half, writer_half) = stream.split();
    let (server_tx, server_rx) = tokio::sync::mpsc::channel(16);
    let launch_tx = server_tx.clone();
    let resize_tx = server_tx.clone();
    state.set_input_sender(server_tx.clone());
    let audio_enabled = match audio {
        AudioMode::On => true,
        AudioMode::Off => false,
        AudioMode::Auto => !endpoint.is_loopback(),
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

    // 剪贴板同步：本地变化发给 server，server 的 selection 写回本地。
    litway_client::clipboard::spawn_watcher(state.clone());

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

/// raw 输入模式：关闭行输入/回显/本地信号，但保留 QuickEdit。
///
/// QuickEdit 决定 conhost 的鼠标选中、复制和右键粘贴；保留控制台原有
/// 设置，cmd 默认开启时即可直接选中复制。
#[cfg(windows)]
fn raw_console_mode(original: CONSOLE_MODE) -> CONSOLE_MODE {
    (original | ENABLE_EXTENDED_FLAGS)
        & !(ENABLE_LINE_INPUT | ENABLE_ECHO_INPUT | ENABLE_PROCESSED_INPUT)
}

/// Windows 控制台 raw 模式：关闭行输入/回显/本地信号处理，
/// 让按键原样发给远端 PTY；同时把控制台输出切到 UTF-8 + VT。
#[cfg(windows)]
struct RawTerminal {
    input: HANDLE,
    original_input: CONSOLE_MODE,
    output: Option<(HANDLE, CONSOLE_MODE)>,
    original_output_cp: u32,
}

#[cfg(windows)]
impl RawTerminal {
    fn enable() -> Option<Self> {
        // SAFETY: 句柄来自 GetStdHandle，模式读写配对。
        unsafe {
            let input = GetStdHandle(STD_INPUT_HANDLE).ok()?;
            let mut original_input = CONSOLE_MODE(0);
            GetConsoleMode(input, &mut original_input).ok()?;
            let raw = raw_console_mode(original_input);
            SetConsoleMode(input, raw).ok()?;

            // 远端输出是 UTF-8 + ANSI 转义；控制台同步切到 UTF-8/VT。
            let mut output = None;
            if let Ok(handle) = GetStdHandle(STD_OUTPUT_HANDLE) {
                let mut mode = CONSOLE_MODE(0);
                if GetConsoleMode(handle, &mut mode).is_ok() {
                    let vt = mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING;
                    if SetConsoleMode(handle, vt).is_ok() {
                        output = Some((handle, mode));
                    }
                }
            }
            let original_output_cp = GetConsoleOutputCP();
            if original_output_cp != 0 {
                let _ = SetConsoleOutputCP(65001);
            }
            Some(Self {
                input,
                original_input,
                output,
                original_output_cp,
            })
        }
    }

    fn size(&self) -> TerminalSize {
        console_size().unwrap_or(TerminalSize::DEFAULT)
    }
}

#[cfg(windows)]
impl Drop for RawTerminal {
    fn drop(&mut self) {
        // SAFETY: 恢复进入 raw 前保存的句柄模式与代码页。
        unsafe {
            let _ = SetConsoleMode(self.input, self.original_input);
            if let Some((handle, mode)) = self.output {
                let _ = SetConsoleMode(handle, mode);
            }
            if self.original_output_cp != 0 {
                let _ = SetConsoleOutputCP(self.original_output_cp);
            }
        }
    }
}

#[cfg(windows)]
fn console_size() -> Option<TerminalSize> {
    // SAFETY: 只读取控制台窗口信息。
    unsafe {
        let output = GetStdHandle(STD_OUTPUT_HANDLE).ok()?;
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        GetConsoleScreenBufferInfo(output, &mut info).ok()?;
        let cols =
            (i32::from(info.srWindow.Right) - i32::from(info.srWindow.Left) + 1).max(1) as u16;
        let rows =
            (i32::from(info.srWindow.Bottom) - i32::from(info.srWindow.Top) + 1).max(1) as u16;
        Some(TerminalSize { rows, cols })
    }
}

#[cfg(not(any(unix, windows)))]
struct RawTerminal;

#[cfg(not(any(unix, windows)))]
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

/// Windows 控制台没有 SIGWINCH；轮询窗口尺寸变化后通知 server。
#[cfg(windows)]
fn spawn_resize_relay(tx: tokio::sync::mpsc::Sender<ClientMsg>) {
    tokio::spawn(async move {
        let mut last = console_size();
        let mut ticker = tokio::time::interval(std::time::Duration::from_millis(250));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let size = console_size();
            if size.is_none() || size == last {
                continue;
            }
            last = size;
            if let Some(size) = size {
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
        }
    });
}

#[cfg(not(any(unix, windows)))]
fn spawn_resize_relay(_tx: tokio::sync::mpsc::Sender<ClientMsg>) {}

/// 按原始字节转发 stdin；Windows 非控制台（管道/重定向）走这里。
fn stdin_relay_bytes(tx: &tokio::sync::mpsc::Sender<Vec<u8>>) {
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
}

#[cfg(not(windows))]
fn spawn_stdin_relay(tx: tokio::sync::mpsc::Sender<Vec<u8>>) {
    let spawned = std::thread::Builder::new()
        .name("litway-stdin".into())
        .spawn(move || stdin_relay_bytes(&tx));
    if let Err(error) = spawned {
        tracing::warn!(%error, "failed to start stdin relay");
    }
}

/// Windows 控制台用 ReadConsoleInputW 读按键并翻译成终端字节序列；
/// 非控制台 stdin 退回原始字节转发。
#[cfg(windows)]
fn spawn_stdin_relay(tx: tokio::sync::mpsc::Sender<Vec<u8>>) {
    let spawned = std::thread::Builder::new()
        .name("litway-stdin".into())
        .spawn(move || {
            // SAFETY: 只查询/读取 stdin 控制台输入。
            let handle = match unsafe { GetStdHandle(STD_INPUT_HANDLE) } {
                Ok(handle) => handle,
                Err(_) => {
                    stdin_relay_bytes(&tx);
                    return;
                }
            };
            let mut mode = CONSOLE_MODE(0);
            if unsafe { GetConsoleMode(handle, &mut mode) }.is_err() {
                stdin_relay_bytes(&tx);
                return;
            }

            let mut records = [INPUT_RECORD::default(); 64];
            let mut translator = KeyTranslator::default();
            loop {
                let mut count = 0u32;
                // SAFETY: records 是合法的 INPUT_RECORD 缓冲区。
                if unsafe { ReadConsoleInputW(handle, &mut records, &mut count) }.is_err() {
                    break;
                }
                let mut out = Vec::new();
                for record in records.iter().take(count as usize) {
                    if u32::from(record.EventType) != KEY_EVENT {
                        continue;
                    }
                    // SAFETY: EventType == KEY_EVENT 时 union 中是 KeyEvent。
                    let key = unsafe { record.Event.KeyEvent };
                    translator.handle(&key, &mut out);
                }
                if !out.is_empty() && tx.blocking_send(out).is_err() {
                    break;
                }
            }
        });
    if let Err(error) = spawned {
        tracing::warn!(%error, "failed to start stdin relay");
    }
}

/// 把 Win32 按键事件翻译成远端终端需要的字节序列。
#[cfg(windows)]
#[derive(Default)]
struct KeyTranslator {
    /// 未配对的 UTF-16 高位代理。
    pending_high: Option<u16>,
    /// 上一个事件是 CR；用于吞掉粘贴 CRLF 中的 LF。
    last_cr: bool,
}

#[cfg(windows)]
impl KeyTranslator {
    fn handle(&mut self, key: &KEY_EVENT_RECORD, out: &mut Vec<u8>) {
        if !key.bKeyDown.as_bool() {
            return;
        }
        let repeat = usize::from(key.wRepeatCount.clamp(1, 64));
        let virtual_key = key.wVirtualKeyCode;
        // SAFETY: 所有按键事件的 union 都是 UnicodeChar。
        let unit = unsafe { key.uChar.UnicodeChar };
        let mods = key.dwControlKeyState;
        let shift = mods & SHIFT_PRESSED != 0;
        let alt = mods & (LEFT_ALT_PRESSED | RIGHT_ALT_PRESSED) != 0;
        let ctrl = mods & (LEFT_CTRL_PRESSED | RIGHT_CTRL_PRESSED) != 0;

        // VK_BACK：readline 需要 DEL(0x7f)；Ctrl+H 会以 0x08 走下面控制字符路径。
        if virtual_key == 0x08 {
            for _ in 0..repeat {
                out.push(0x7f);
            }
            self.last_cr = false;
            return;
        }
        // Shift+Tab
        if virtual_key == 0x09 && shift {
            for _ in 0..repeat {
                out.extend_from_slice(b"\x1b[Z");
            }
            self.last_cr = false;
            return;
        }

        if unit != 0 {
            // Windows 粘贴多行文本可能是 CRLF；PTY 的 ICRNL 会把 CR 变 LF，
            // 这里再吞掉紧随其后的 LF，避免双换行。
            if unit == 0x0a && self.last_cr {
                self.last_cr = false;
                return;
            }
            self.last_cr = unit == 0x0d;

            let codepoint = if (0xdc00..=0xdfff).contains(&unit) {
                match self.pending_high.take() {
                    Some(high) => {
                        0x10000 + (((u32::from(high) - 0xd800) << 10) | (u32::from(unit) - 0xdc00))
                    }
                    None => 0xfffd,
                }
            } else if (0xd800..=0xdbff).contains(&unit) {
                self.pending_high = Some(unit);
                return;
            } else {
                if self.pending_high.take().is_some() {
                    push_char(out, '\u{fffd}', repeat);
                }
                u32::from(unit)
            };
            let ch = char::from_u32(codepoint).unwrap_or('\u{fffd}');
            // Alt+可打印字符：发 ESC 前缀（readline 的 Meta 绑定）。
            if alt && !ctrl && !ch.is_control() {
                out.push(0x1b);
            }
            push_char(out, ch, repeat);
            return;
        }

        if self.pending_high.take().is_some() {
            push_char(out, '\u{fffd}', 1);
        }
        if let Some(sequence) = special_key(virtual_key, shift, alt, ctrl) {
            for _ in 0..repeat {
                out.extend_from_slice(sequence.as_bytes());
            }
        }
        self.last_cr = false;
    }
}

#[cfg(windows)]
fn push_char(out: &mut Vec<u8>, ch: char, repeat: usize) {
    let mut buf = [0u8; 4];
    let encoded = ch.encode_utf8(&mut buf);
    for _ in 0..repeat {
        out.extend_from_slice(encoded.as_bytes());
    }
}

/// 方向键/Home/End/Insert/Delete/PgUp/PgDn/F1–F12 的 xterm 序列。
#[cfg(windows)]
fn special_key(virtual_key: u16, shift: bool, alt: bool, ctrl: bool) -> Option<String> {
    let modifier = match (shift, alt, ctrl) {
        (false, false, false) => 1,
        (true, false, false) => 2,
        (false, true, false) => 3,
        (true, true, false) => 4,
        (false, false, true) => 5,
        (true, false, true) => 6,
        (false, true, true) => 7,
        (true, true, true) => 8,
    };
    let letter = match virtual_key {
        0x25 => Some('D'), // ←
        0x26 => Some('A'), // ↑
        0x27 => Some('C'), // →
        0x28 => Some('B'), // ↓
        0x24 => Some('H'), // Home
        0x23 => Some('F'), // End
        _ => None,
    };
    if let Some(letter) = letter {
        return Some(if modifier == 1 {
            format!("\x1b[{letter}")
        } else {
            format!("\x1b[1;{modifier}{letter}")
        });
    }
    let tilde = match virtual_key {
        0x2d => Some(2), // Insert
        0x2e => Some(3), // Delete
        0x21 => Some(5), // PgUp
        0x22 => Some(6), // PgDn
        _ => None,
    };
    if let Some(number) = tilde {
        return Some(if modifier == 1 {
            format!("\x1b[{number}~")
        } else {
            format!("\x1b[{number};{modifier}~")
        });
    }
    match virtual_key {
        0x1b => Some("\x1b".to_string()),
        0x70..=0x73 => {
            let letter = char::from(b'P' + (virtual_key - 0x70) as u8);
            Some(if modifier == 1 {
                format!("\x1bO{letter}")
            } else {
                format!("\x1b[1;{modifier}{letter}")
            })
        }
        0x74..=0x7b => {
            let number = match virtual_key {
                0x74 => 15,
                0x75 => 17,
                0x76 => 18,
                0x77 => 19,
                0x78 => 20,
                0x79 => 21,
                0x7a => 23,
                _ => 24,
            };
            Some(if modifier == 1 {
                format!("\x1b[{number}~")
            } else {
                format!("\x1b[{number};{modifier}~")
            })
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_network_thread(
    endpoint: Endpoint,
    token: Option<String>,
    control_path: Option<PathBuf>,
    state: Arc<litway_client::store::ClientState>,
    command: Vec<String>,
    launch: bool,
    audio: AudioMode,
    fps: u16,
    request: litway_client::net::SessionRequest,
) -> anyhow::Result<()> {
    std::thread::Builder::new()
        .name("litway-net".into())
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
                &endpoint,
                token,
                control_path,
                state,
                command,
                launch,
                audio,
                fps,
                request,
            )) {
                tracing::error!(%error, "client 网络循环退出");
            }
        })?;
    Ok(())
}

/// server 在 localhost 时声音本来就在同一台机器，不需要推流。
fn is_loopback_connect(addr: &str) -> bool {
    // 本地 unix socket 一定同机。
    if addr.starts_with("unix:") {
        return true;
    }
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

/// GPUI 在 Linux 上需要 `DISPLAY` 或 `WAYLAND_DISPLAY`；空值等同未设置。
#[cfg(target_os = "linux")]
fn has_display(wayland: Option<&str>, x11: Option<&str>) -> bool {
    [wayland, x11]
        .into_iter()
        .flatten()
        .any(|value| !value.is_empty())
}

/// GUI 模式下缺少显示环境时立即报错，避免连上 server 后卡在无法建窗的循环里。
#[cfg(target_os = "linux")]
fn ensure_display_available() -> anyhow::Result<()> {
    let wayland = std::env::var("WAYLAND_DISPLAY").ok();
    let x11 = std::env::var("DISPLAY").ok();
    if has_display(wayland.as_deref(), x11.as_deref()) {
        return Ok(());
    }
    anyhow::bail!(
        "无法打开 GUI 窗口：未设置 DISPLAY 或 WAYLAND_DISPLAY（可用 --no-gui 无窗口运行）"
    )
}

/// 建立并运行一个 client session。
async fn run_session(
    endpoint: Endpoint,
    args: RunArgs,
    command: Vec<String>,
    control_path: Option<PathBuf>,
) -> anyhow::Result<()> {
    let gui = !args.no_gui;
    // 没有显示服务时 GPUI 建窗必然失败；先失败再连接，避免无谓的远端启动。
    #[cfg(target_os = "linux")]
    if gui {
        ensure_display_available()?;
    }
    // 客户端显式配置：优先级最高，server 不再套用默认上限。
    let request = litway_client::net::SessionRequest {
        encode: match args.codec {
            CodecMode::Auto => None,
            CodecMode::Raw => Some(false),
            CodecMode::H264 => Some(true),
        },
        width: args.width,
        height: args.height,
        fps: (args.fps > 0).then_some(args.fps),
    };
    tracing::info!(
        connect = %endpoint.describe(),
        token = args.token.is_some(),
        gui,
        titlebar = args.titlebar,
        hud = args.hud,
        audio = ?args.audio,
        fps = args.fps,
        width = ?args.width,
        height = ?args.height,
        codec = ?args.codec,
        command = ?command,
        control = ?control_path,
        "litway run"
    );

    if gui {
        let state = Arc::new(litway_client::store::ClientState::new());
        spawn_network_thread(
            endpoint.clone(),
            args.token.clone(),
            control_path.clone(),
            state.clone(),
            command.clone(),
            !args.no_launch,
            args.audio,
            args.fps,
            request,
        )?;
        return litway_client::ui::run(state, !args.no_launch, args.titlebar, args.hud);
    }

    let state = Arc::new(litway_client::store::ClientState::new());
    run_network(
        &endpoint,
        args.token,
        control_path,
        state,
        command,
        !args.no_launch,
        args.audio,
        args.fps,
        request,
    )
    .await
}

async fn async_main() -> anyhow::Result<()> {
    init_logging();
    let cli = Cli::parse();
    let run_monitor = ctl_cli::endpoint_path(cli.monitor, &cli.monitor_path);

    match cli.command {
        Command::Tcp { addr, command } => {
            run_session(Endpoint::Tcp(addr), cli.run, command, run_monitor).await
        }
        Command::Ssh { args } => {
            let spec = SshSpec {
                ssh: ssh_binary(cli.ssh.as_deref()),
                args: ssh_args(&args, &cli.ssh_litwayd)?,
            };
            // ssh 模式的启动命令由远端 shell 决定；litwayd 默认启动 shell。
            run_session(Endpoint::Ssh(spec), cli.run, Vec::new(), run_monitor).await
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::has_display;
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
        // 本地 unix socket 视作同机连接。
        assert!(is_loopback_connect("unix:/tmp/litway.sock"));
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
    fn display_requires_non_empty_wayland_or_x11() {
        #[cfg(target_os = "linux")]
        {
            assert!(has_display(Some("wayland-0"), None));
            assert!(has_display(None, Some(":0")));
            // 空字符串等同未设置（GPUI 也会报 neither ... is set）。
            assert!(has_display(Some(""), Some(":0")));
            assert!(!has_display(Some(""), Some("")));
            assert!(!has_display(None, None));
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
mod cli_tests {
    use super::*;

    /// monitor endpoint 的默认文件名随平台不同（Windows 用 TCP 端口文件）。
    fn default_name() -> &'static str {
        if cfg!(windows) {
            "litway.port"
        } else {
            "litway.sock"
        }
    }

    #[test]
    fn no_flag_disables_monitor_but_defaults_for_queries() {
        assert_eq!(ctl_cli::endpoint_path(false, &None), None);
        assert!(ctl_cli::query_endpoint(&None).ends_with(default_name()));
    }

    #[tokio::test]
    async fn missing_monitor_endpoint_has_actionable_hint() {
        let path = std::env::temp_dir().join(format!(
            "litway-missing-monitor-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let err = ctl_cli::request(
            &path,
            litway_protocol::CtlReq::List { windows: false },
        )
        .await
        .unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.contains("start litway with --monitor"),
            "unexpected error: {message}"
        );
    }

    #[test]
    fn empty_path_and_enable_flag_use_default() {
        let empty = Some(PathBuf::new());
        assert!(
            ctl_cli::endpoint_path(false, &empty)
                .expect("default")
                .ends_with(default_name())
        );
        assert!(ctl_cli::query_endpoint(&empty).ends_with(default_name()));
        assert!(
            ctl_cli::endpoint_path(true, &None)
                .expect("default")
                .ends_with(default_name())
        );
    }

    #[test]
    fn explicit_path_is_used() {
        let path = Some(PathBuf::from("/tmp/custom.sock"));
        assert_eq!(ctl_cli::endpoint_path(false, &path), path);
        assert_eq!(
            ctl_cli::query_endpoint(&path),
            PathBuf::from("/tmp/custom.sock")
        );
    }

    #[test]
    fn monitor_flags_parse() {
        let cli =
            Cli::try_parse_from(["litway", "--monitor", "tcp", "127.0.0.1:1"]).unwrap();
        assert!(cli.monitor);
        assert!(cli.monitor_path.is_none());

        let cli = Cli::try_parse_from([
            "litway",
            "--monitor-path",
            "/tmp/x.sock",
            "tcp",
            "127.0.0.1:1",
        ])
        .unwrap();
        assert!(!cli.monitor);
        assert_eq!(cli.monitor_path, Some(PathBuf::from("/tmp/x.sock")));

        // 全局 flag 也可以放在子命令之后。
        let cli =
            Cli::try_parse_from(["litway", "tcp", "127.0.0.1:1", "--monitor"]).unwrap();
        assert!(cli.monitor);

        let cli = Cli::try_parse_from(["litway", "tcp", "127.0.0.1:1"]).unwrap();
        assert!(!cli.monitor);
        assert!(cli.monitor_path.is_none());
    }

    #[test]
    fn tcp_takes_address_options_and_command() {
        let cli = Cli::try_parse_from([
            "litway",
            "--no-gui",
            "--codec",
            "raw",
            "tcp",
            "127.0.0.1:1",
            "--",
            "code",
        ])
        .unwrap();
        assert!(cli.run.no_gui);
        assert_eq!(cli.run.codec, CodecMode::Raw);
        match cli.command {
            Command::Tcp { addr, command } => {
                assert_eq!(addr, "127.0.0.1:1");
                assert_eq!(command, vec!["code".to_string()]);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn tcp_requires_address() {
        assert!(Cli::try_parse_from(["litway", "tcp"]).is_err());
        // litway 选项必须放在 tcp 之前（tcp 之后只接受地址与 `--` 命令）。
        assert!(
            Cli::try_parse_from(["litway", "tcp", "127.0.0.1:1", "--no-gui"]).is_err()
        );
    }

    #[test]
    fn transport_subcommand_is_required() {
        assert!(Cli::try_parse_from(["litway"]).is_err());
        assert!(Cli::try_parse_from(["litway", "--fps", "30"]).is_err());
    }

    #[test]
    fn ssh_collects_arbitrary_trailing_args() {
        let cli = Cli::try_parse_from([
            "litway",
            "--fps",
            "30",
            "ssh",
            "user@host",
            "-p",
            "2222",
            "-L",
            "7878:127.0.0.1:7878",
        ])
        .unwrap();
        assert_eq!(cli.run.fps, 30);
        match cli.command {
            Command::Ssh { args } => assert_eq!(
                args,
                vec![
                    "user@host".to_string(),
                    "-p".to_string(),
                    "2222".to_string(),
                    "-L".to_string(),
                    "7878:127.0.0.1:7878".to_string(),
                ]
            ),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn ssh_keeps_global_flags_after_it() {
        // ssh 之后的 `--monitor` 属于 ssh 自身，不再被 litway 消费。
        let cli = Cli::try_parse_from(["litway", "ssh", "host", "--monitor"]).unwrap();
        assert!(!cli.monitor);
        match cli.command {
            Command::Ssh { args } => {
                assert_eq!(args, vec!["host".to_string(), "--monitor".to_string()]);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn disconnect_is_reported_while_windows_remain() {
        // launcher 先退出（code/browser）但窗口仍在：断连必须通知 UI。
        assert!(should_report_disconnect(true, true));
        // launch 仍在运行：无论是否有窗口都要通知。
        assert!(should_report_disconnect(false, true));
        assert!(should_report_disconnect(false, false));
        // launch 已退出且窗口全关：正常收尾。
        assert!(!should_report_disconnect(true, false));
    }

    #[test]
    fn hud_defaults_off_and_parses_flag() {
        let cli = Cli::try_parse_from(["litway", "tcp", "127.0.0.1:1"]).unwrap();
        assert!(!cli.run.hud, "HUD 默认关闭");

        let cli =
            Cli::try_parse_from(["litway", "--hud", "tcp", "127.0.0.1:1"]).unwrap();
        assert!(cli.run.hud, "--hud 应开启 HUD");
    }

    #[test]
    fn old_commands_are_rejected() {
        // 旧的 run 别名、monitor 及观察/控制命令都不再属于 litway。
        for args in [
            vec!["run", "127.0.0.1:1"],
            vec!["monitor", "list"],
            vec!["monitor", "close", "--window", "1"],
            vec!["list"],
            vec!["traffic"],
            vec!["screenshot", "--window", "1", "out.png"],
            vec![
                "configure", "--app", "a", "--width", "1", "--height", "1", "--fps", "30",
            ],
            vec!["close", "--window", "1"],
            vec!["state", "--window", "1"],
            vec!["key", "--window", "1", "--keycode", "30"],
            vec!["configure-window", "1"],
            vec!["close-window", "1"],
        ] {
            let mut argv = vec!["litway"];
            argv.extend_from_slice(&args);
            assert!(
                Cli::try_parse_from(argv).is_err(),
                "removed command should be rejected: {args:?}"
            );
        }
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn ssh_args_appends_remote_and_stdio() {
        assert_eq!(
            ssh_args(&strings(&["user@host"]), "litwayd").unwrap(),
            strings(&["-T", "user@host", "litwayd", "--stdio"])
        );
        assert_eq!(
            ssh_args(&strings(&["-p", "2222", "user@host"]), "/opt/litwayd").unwrap(),
            strings(&["-T", "-p", "2222", "user@host", "/opt/litwayd", "--stdio"])
        );
        // -o 的值不能被当成 destination。
        assert_eq!(
            ssh_args(
                &strings(&["-o", "ServerAliveInterval=15", "user@host"]),
                "litwayd"
            )
            .unwrap(),
            strings(&[
                "-T",
                "-o",
                "ServerAliveInterval=15",
                "user@host",
                "litwayd",
                "--stdio",
            ])
        );
    }

    #[test]
    fn ssh_args_rejects_bad_shapes() {
        assert!(ssh_args(&[], "litwayd").is_err(), "空参数");
        assert!(
            ssh_args(&strings(&["-p", "22"]), "litwayd").is_err(),
            "缺少 destination"
        );
        assert!(
            ssh_args(&strings(&["user@host", "-p", "22"]), "litwayd").is_err(),
            "destination 必须是最后一个参数"
        );
        for rejected in [
            vec!["-t", "user@host"],
            vec!["-W", "127.0.0.1:7878", "user@host"],
            vec!["-N", "user@host"],
            vec!["-f", "user@host"],
        ] {
            assert!(
                ssh_args(&strings(&rejected), "litwayd").is_err(),
                "不兼容 ssh 选项: {rejected:?}"
            );
        }
    }

    #[test]
    fn explicit_ssh_binary_wins() {
        assert_eq!(ssh_binary(Some("/usr/bin/ssh")), "/usr/bin/ssh");
    }
}

#[cfg(all(test, windows))]
mod windows_input_tests {
    use super::*;
    use windows::Win32::System::Console::KEY_EVENT_RECORD_0;

    fn key(virtual_key: u16, unit: u16, mods: u32, repeat: u16) -> KEY_EVENT_RECORD {
        KEY_EVENT_RECORD {
            bKeyDown: true.into(),
            wRepeatCount: repeat,
            wVirtualKeyCode: virtual_key,
            wVirtualScanCode: 0,
            uChar: KEY_EVENT_RECORD_0 { UnicodeChar: unit },
            dwControlKeyState: mods,
        }
    }

    fn translate(events: &[KEY_EVENT_RECORD]) -> Vec<u8> {
        let mut translator = KeyTranslator::default();
        let mut out = Vec::new();
        for event in events {
            translator.handle(event, &mut out);
        }
        out
    }

    #[test]
    fn raw_mode_preserves_quick_edit() {
        use windows::Win32::System::Console::ENABLE_QUICK_EDIT_MODE;

        let original = ENABLE_EXTENDED_FLAGS
            | ENABLE_QUICK_EDIT_MODE
            | ENABLE_LINE_INPUT
            | ENABLE_ECHO_INPUT
            | ENABLE_PROCESSED_INPUT;
        let raw = raw_console_mode(original);
        assert!(raw.contains(ENABLE_QUICK_EDIT_MODE));
        assert!(raw.contains(ENABLE_EXTENDED_FLAGS));
        assert!(!raw.contains(ENABLE_LINE_INPUT));
        assert!(!raw.contains(ENABLE_ECHO_INPUT));
        assert!(!raw.contains(ENABLE_PROCESSED_INPUT));

        // 原本关闭 QuickEdit 时保持关闭。
        let raw = raw_console_mode(ENABLE_EXTENDED_FLAGS);
        assert!(!raw.contains(ENABLE_QUICK_EDIT_MODE));
    }

    #[test]
    fn translates_typing_and_enter() {
        assert_eq!(translate(&[key(0x41, u16::from(b'a'), 0, 1)]), b"a");
        assert_eq!(translate(&[key(0x0d, 0x0d, 0, 1)]), b"\r");
        assert_eq!(translate(&[key(0x08, 0x08, 0, 1)]), b"\x7f");
    }

    #[test]
    fn translates_control_and_alt_keys() {
        assert_eq!(translate(&[key(0x43, 0x03, LEFT_CTRL_PRESSED, 1)]), b"\x03");
        assert_eq!(
            translate(&[key(0x42, u16::from(b'b'), LEFT_ALT_PRESSED, 1)]),
            b"\x1bb"
        );
        assert_eq!(translate(&[key(0x09, 0x09, SHIFT_PRESSED, 1)]), b"\x1b[Z");
    }

    #[test]
    fn translates_special_keys() {
        assert_eq!(translate(&[key(0x26, 0, 0, 1)]), b"\x1b[A");
        assert_eq!(translate(&[key(0x2e, 0, 0, 1)]), b"\x1b[3~");
        assert_eq!(translate(&[key(0x70, 0, 0, 1)]), b"\x1bOP");
        assert_eq!(translate(&[key(0x74, 0, 0, 1)]), b"\x1b[15~");
    }

    #[test]
    fn translates_unicode_and_surrogates() {
        assert_eq!(translate(&[key(0, 0x4e2d, 0, 1)]), "中".as_bytes());
        assert_eq!(
            translate(&[key(0, 0xd83d, 0, 1), key(0, 0xde00, 0, 1)]),
            "😀".as_bytes()
        );
    }

    #[test]
    fn collapses_pasted_crlf_and_repeats() {
        assert_eq!(
            translate(&[key(0x0d, 0x0d, 0, 1), key(0, 0x0a, 0, 1)]),
            b"\r"
        );
        assert_eq!(translate(&[key(0x41, u16::from(b'a'), 0, 3)]), b"aaa");
    }
}
