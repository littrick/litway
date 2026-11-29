use std::fs::Permissions;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};
use tokio::net::TcpListener;

use litway_protocol::FrameCodec;
use litway_server::session::SessionManager;
use litway_server::{
    AppConfig, AppRegistry, DEFAULT_OUTPUT_MAX, DEFAULT_OUTPUT_MAX_FPS, SOFTWARE_VIDEO_FPS,
    SOFTWARE_VIDEO_MAX, WaylandHandle, start,
};

#[derive(Debug, Parser)]
#[command(
    name = "litway-server",
    version,
    about = "Headless Wayland compositor endpoint + frame server"
)]
struct Cli {
    /// 监听地址：`IP:PORT`，或 `unix:/path/to/client.sock`（本地 unix socket）。
    ///
    /// 本地 unix socket 连接会跳过视频/音频编码，直接发送原始帧。
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: String,

    /// Optional shared token checked in Hello.
    #[arg(long)]
    token: Option<String>,

    /// 显式指定新 APP 的输出宽度（优先级低于 client，高于默认策略）。
    #[arg(long)]
    width: Option<u32>,

    /// 显式指定新 APP 的输出高度。
    #[arg(long)]
    height: Option<u32>,

    /// 显式指定新 APP 的输出帧率。
    #[arg(long)]
    fps: Option<u16>,

    /// Wayland socket name under $XDG_RUNTIME_DIR.
    #[arg(long, default_value = "litway-0")]
    socket_name: String,

    /// client 没有携带命令时启动的默认 shell；缺省为 $SHELL，
    /// 再回退到 /bin/bash、/bin/sh。
    #[arg(long)]
    default_command: Option<String>,

    /// 视频编码；h264 使用低延迟编码，raw 为调试兜底。
    #[arg(long, value_enum, default_value = "h264")]
    video_codec: VideoCodecArg,

    /// H.264 编码后端：openh264 为软件；vulkan/vaapi 为硬件编码；
    /// auto 在 Linux 优先 VA-API，其次 Vulkan，最后 OpenH264。
    #[arg(long, value_enum, default_value = "auto")]
    video_encoder: VideoEncoderArg,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum VideoCodecArg {
    Raw,
    H264,
}

impl VideoCodecArg {
    fn to_codec(self) -> FrameCodec {
        match self {
            Self::Raw => FrameCodec::Raw,
            Self::H264 => FrameCodec::H264,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum VideoEncoderArg {
    #[value(name = "openh264")]
    OpenH264,
    Vulkan,
    Vaapi,
    Auto,
}

impl VideoEncoderArg {
    fn to_choice(self) -> litway_video::BackendChoice {
        match self {
            Self::OpenH264 => litway_video::BackendChoice::OpenH264,
            Self::Vulkan => litway_video::BackendChoice::Vulkan,
            Self::Vaapi => litway_video::BackendChoice::Vaapi,
            Self::Auto => litway_video::BackendChoice::Auto,
        }
    }
}

fn server_runtime_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(dir);
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create {}", dir.display()))?;
        return Ok(dir);
    }

    let dir = std::env::temp_dir().join(format!("litway-runtime-{}", std::process::id()));
    std::fs::create_dir_all(&dir).with_context(|| format!("failed to create {}", dir.display()))?;
    std::fs::set_permissions(&dir, Permissions::from_mode(0o700))
        .with_context(|| format!("failed to chmod {}", dir.display()))?;
    Ok(dir)
}

fn bind_wayland(runtime_dir: &Path, name: &str) -> Result<(UnixListener, PathBuf)> {
    let path = runtime_dir.join(name);
    if path.exists() {
        match UnixStream::connect(&path) {
            Ok(_) => anyhow::bail!("wayland socket {} is already in use", path.display()),
            Err(_) => {
                std::fs::remove_file(&path)
                    .with_context(|| format!("failed to remove stale {}", path.display()))?;
            }
        }
    }

    let listener =
        UnixListener::bind(&path).with_context(|| format!("failed to bind {}", path.display()))?;
    listener.set_nonblocking(true)?;
    std::fs::set_permissions(&path, Permissions::from_mode(0o600))
        .with_context(|| format!("failed to chmod {}", path.display()))?;
    Ok((listener, path))
}

/// 绑定 client 连接的本地 unix socket；已有服务在用时报错，陈旧文件会被清理。
fn bind_client_unix(path: &Path) -> Result<tokio::net::UnixListener> {
    if path.exists() {
        match std::os::unix::net::UnixStream::connect(path) {
            Ok(_) => anyhow::bail!("unix socket {} is already in use", path.display()),
            Err(_) => {
                std::fs::remove_file(path)
                    .with_context(|| format!("failed to remove stale {}", path.display()))?;
            }
        }
    }
    let listener = tokio::net::UnixListener::bind(path)
        .with_context(|| format!("failed to bind {}", path.display()))?;
    std::fs::set_permissions(path, Permissions::from_mode(0o600))
        .with_context(|| format!("failed to chmod {}", path.display()))?;
    Ok(listener)
}

fn start_wayland(
    cli: &Cli,
    trace_stream: litway_trace::TraceStreamHandle,
) -> Result<(WaylandHandle, Arc<AppRegistry>, PathBuf, PathBuf)> {
    let runtime_dir = server_runtime_dir()?;
    let (listener, socket_path) = bind_wayland(&runtime_dir, &cli.socket_name)?;
    let registry = Arc::new(AppRegistry::new());
    registry.set_video_codec(cli.video_codec.to_codec());
    registry.set_trace_stream(trace_stream);
    let encoder_choice = cli.video_encoder.to_choice();
    registry.set_video_encoder(encoder_choice);
    if encoder_choice == litway_video::BackendChoice::Auto
        && cli.video_codec.to_codec() == FrameCodec::H264
    {
        // 启动时探测一次，日志里能看到实际选中的后端；失败时后续
        // new_encoder 仍会回退 OpenH264。
        litway_video::auto_backend();
    }
    // 软编（无 GPU 时 auto 会落到 OpenH264）把 APP 输出限制为 1080p30：
    // 窗口配置、帧回调、编码尺寸都按上限生效。
    if registry.software_video() {
        tracing::info!(
            max_width = SOFTWARE_VIDEO_MAX.0,
            max_height = SOFTWARE_VIDEO_MAX.1,
            max_fps = SOFTWARE_VIDEO_FPS,
            "software video output capped"
        );
    }
    // 命令行显式值优先于默认策略上限；未指定时默认请求 4K60。
    registry.set_server_output(litway_server::ServerOutput {
        width: cli.width,
        height: cli.height,
        fps: cli.fps,
    });
    let config = AppConfig {
        width: cli.width.unwrap_or(DEFAULT_OUTPUT_MAX.0),
        height: cli.height.unwrap_or(DEFAULT_OUTPUT_MAX.1),
        fps: cli.fps.unwrap_or(DEFAULT_OUTPUT_MAX_FPS),
    };
    let handle = start(listener, registry.clone(), config)?;

    tracing::info!(
        runtime_dir = %runtime_dir.display(),
        socket = %socket_path.display(),
        wayland_display = %cli.socket_name,
        "wayland socket ready"
    );

    Ok((handle, registry, runtime_dir, socket_path))
}

/// 初始化 tracing；重复调用安全。
///
/// 设置 `LITWAY_TRACE=/path/to/trace.pftrace` 时额外挂载 Perfetto Layer；
/// 日志过滤只作用于 fmt 输出，trace 文件仍能看到 debug/trace 事件与 span。
///
/// 另外始终挂载一个可动态启停的 trace 流 Layer：client 通过
/// `TraceStart` 请求时，把本进程所有 session 的 packet 发给它。
fn init_logging() -> litway_trace::TraceStreamHandle {
    use tracing_subscriber::Layer;
    use tracing_subscriber::filter::FilterFn;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::{EnvFilter, fmt};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let fmt_layer = fmt::layer().with_filter(filter);
    let perfetto = std::env::var_os("LITWAY_TRACE").and_then(|path| {
        match litway_trace::PerfettoLayer::new(&path) {
            Ok(layer) => Some(layer.with_filter(FilterFn::new(litway_trace::is_litway_target))),
            Err(error) => {
                eprintln!(
                    "litway-trace: 无法创建 {:?}: {error}",
                    std::path::Path::new(&path)
                );
                None
            }
        }
    });

    let (stream_layer, stream_handle) =
        litway_trace::TraceStreamLayer::new(2, 1u64 << 32, "server/");
    let stream_filter_handle = stream_handle.clone();
    let stream_filter = FilterFn::new(move |metadata| {
        stream_filter_handle.is_enabled() && litway_trace::is_litway_target(metadata)
    });

    let subscriber = tracing_subscriber::registry()
        .with(fmt_layer)
        .with(perfetto)
        .with(stream_layer.with_filter(stream_filter));
    let _ = subscriber.try_init();
    stream_handle
}

/// 默认 shell：优先用户 SHELL，其次 bash，最后 POSIX sh。
fn default_shell() -> String {
    if let Ok(shell) = std::env::var("SHELL")
        && !shell.is_empty()
        && Path::new(&shell).exists()
    {
        return shell;
    }
    for candidate in ["/bin/bash", "/bin/sh"] {
        if Path::new(candidate).exists() {
            return candidate.to_string();
        }
    }
    "/bin/sh".to_string()
}

#[tokio::main]
async fn main() -> Result<()> {
    let trace_stream = init_logging();
    // 容器里 server 常是 PID 1；orphan 孙进程会 reparent 到这里，
    // 必须有人回收，否则留下 <defunct>。
    litway_server::reaper::enable_subreaper();
    litway_server::reaper::start();
    let cli = Cli::parse();

    tracing::info!(
        listen = %cli.listen,
        token = cli.token.is_some(),
        width = ?cli.width,
        height = ?cli.height,
        fps = ?cli.fps,
        "litway-server starting"
    );

    // 沙盒不做 namespace，GPU 设备节点由宿主共享；启动前探测一次，
    // 记录可用/被权限阻塞的设备（APP 环境不再注入 GPU 变量）。
    let gpu = litway_server::gpu::GpuProfile::detect();
    gpu.log_startup();
    // 没有可访问 GPU 时不广告 dmabuf：软件 Vulkan 客户端可能误选 dmabuf
    // 后失败，容器/无权限环境要保持原来的 shm 回退。
    let dmabuf_enabled = gpu.has_hardware();
    tracing::info!(dmabuf = dmabuf_enabled, "sandbox dmabuf policy");
    #[cfg(not(target_env = "musl"))]
    if dmabuf_enabled {
        match litway_server::egl::probe() {
            Some(capabilities) => tracing::info!(
                formats = capabilities.formats.len(),
                modifiers = capabilities.modifiers.len(),
                "EGL dmabuf import available"
            ),
            None => tracing::info!("EGL dmabuf import unavailable; dmabuf uses LINEAR mmap"),
        }
    }

    let (mut handle, registry, runtime_dir, socket_path) = start_wayland(&cli, trace_stream)?;

    // 握手时下发给 client 的环境快照：GPU、编码后端与音频采集能力。
    let resolved_backend = match cli.video_encoder.to_choice() {
        litway_video::BackendChoice::Auto => litway_video::auto_backend(),
        choice => choice,
    };
    let video_backend = match resolved_backend {
        litway_video::BackendChoice::Vaapi => "vaapi",
        litway_video::BackendChoice::Vulkan => "vulkan",
        litway_video::BackendChoice::OpenH264 => "openh264",
        litway_video::BackendChoice::Auto => "auto",
    };
    let server_env = litway_protocol::ServerEnv {
        gpu: gpu.has_hardware(),
        gpu_name: gpu
            .devices
            .first()
            .map(|device| device.kind.label().to_string()),
        video_backend: video_backend.to_string(),
        audio: litway_server::net::audio_capture_available(),
    };
    tracing::info!(
        gpu = server_env.gpu,
        gpu_name = server_env.gpu_name.as_deref(),
        video_backend,
        audio = server_env.audio,
        "server environment"
    );
    registry.set_server_env(server_env);

    let cmd_tx = handle.command_sender();

    let sessions = Arc::new(SessionManager::new(
        runtime_dir.clone(),
        registry.clone(),
        AppConfig {
            width: cli.width.unwrap_or(DEFAULT_OUTPUT_MAX.0),
            height: cli.height.unwrap_or(DEFAULT_OUTPUT_MAX.1),
            fps: cli.fps.unwrap_or(DEFAULT_OUTPUT_MAX_FPS),
        },
        dmabuf_enabled,
        vec![cli.default_command.clone().unwrap_or_else(default_shell)],
    ));

    // `--listen` 支持 TCP 或本地 unix socket（`unix:/path`）。
    let listen_target = litway_server::net::parse_listen(&cli.listen);
    let unix_path = match &listen_target {
        litway_server::net::ListenTarget::Unix(path) => Some(path.clone()),
        litway_server::net::ListenTarget::Tcp(_) => None,
    };
    let token = cli.token.clone();
    let server = tokio::spawn(async move {
        match listen_target {
            litway_server::net::ListenTarget::Tcp(addr) => {
                let tcp = TcpListener::bind(&addr)
                    .await
                    .with_context(|| format!("failed to bind {addr}"))?;
                tracing::info!(listen = %addr, "tcp listening");
                litway_server::net::serve(tcp, registry, token, cmd_tx, Some(sessions)).await?;
            }
            litway_server::net::ListenTarget::Unix(path) => {
                let listener = bind_client_unix(&path)?;
                tracing::info!(socket = %path.display(), "unix socket listening");
                litway_server::net::serve_unix(listener, registry, token, cmd_tx, Some(sessions))
                    .await?;
            }
        }
        Ok::<(), anyhow::Error>(())
    });

    tracing::info!("serving; press Ctrl-C to stop");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        result = server => { result??; }
    }

    handle.stop();
    let _ = std::fs::remove_file(&socket_path);
    // 退出时清掉自己绑定的 client unix socket，避免留下陈旧文件。
    if let Some(path) = unix_path {
        let _ = std::fs::remove_file(path);
    }
    Ok(())
}
