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
use litway_server::{AppConfig, AppRegistry, WaylandHandle, start};

#[derive(Debug, Parser)]
#[command(
    name = "litway-server",
    version,
    about = "Headless Wayland compositor endpoint + frame server"
)]
struct Cli {
    /// TCP listen address.
    #[arg(long, default_value = "127.0.0.1:7878")]
    listen: String,

    /// Optional shared token checked in Hello.
    #[arg(long)]
    token: Option<String>,

    /// Suggested frame width for new apps.
    #[arg(long, default_value_t = 1280)]
    width: u32,

    /// Suggested frame height for new apps.
    #[arg(long, default_value_t = 720)]
    height: u32,

    /// Suggested frame rate for new apps.
    #[arg(long, default_value_t = 30)]
    fps: u16,

    /// Wayland socket name under $XDG_RUNTIME_DIR.
    #[arg(long, default_value = "litway-0")]
    socket_name: String,

    /// client 没有携带命令时启动的默认 shell；缺省为 $SHELL，
    /// 再回退到 /bin/bash、/bin/sh。
    #[arg(long)]
    default_command: Option<String>,

    /// 视频编码；h264 使用低延迟 OpenH264，raw 为调试兜底。
    #[arg(long, value_enum, default_value = "h264")]
    video_codec: VideoCodecArg,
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

fn start_wayland(cli: &Cli) -> Result<(WaylandHandle, Arc<AppRegistry>, PathBuf, PathBuf)> {
    let runtime_dir = server_runtime_dir()?;
    let (listener, socket_path) = bind_wayland(&runtime_dir, &cli.socket_name)?;
    let registry = Arc::new(AppRegistry::new());
    registry.set_video_codec(cli.video_codec.to_codec());
    let config = AppConfig {
        width: cli.width,
        height: cli.height,
        fps: cli.fps,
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
fn init_logging() {
    use tracing_subscriber::{EnvFilter, fmt};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = fmt().with_env_filter(filter).try_init();
}

/// 收集要传给 APP 的 GPU 环境；无 GPU 设备时自动选择 Lavapipe。
fn gpu_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = [
        "VK_ICD_FILENAMES",
        "LIBGL_ALWAYS_SOFTWARE",
        "MESA_LOADER_DRIVER_OVERRIDE",
    ]
    .into_iter()
    .filter_map(|key| {
        std::env::var(key)
            .ok()
            .filter(|value| !value.is_empty())
            .map(|value| (key.to_string(), value))
    })
    .collect();
    if let Some(icd) = software_vulkan_icd(
        env.iter().any(|(key, _)| key == "VK_ICD_FILENAMES"),
        Path::new(LAVAPIPE_ICD).exists(),
    ) {
        env.push(("VK_ICD_FILENAMES".into(), icd.into()));
    }
    env
}

const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";

/// 未显式指定且镜像带 Lavapipe 时，默认给 APP 注入软件 Vulkan。
///
/// litway compositor 不提供硬件 Vulkan WSI 所需的 dmabuf/presentation
/// 路径；即使宿主机有 /dev/dri，GPUI/Blade 创建硬件 surface 也会
/// `ERROR_SURFACE_LOST_KHR`。需要硬件 Vulkan 时显式设置
/// VK_ICD_FILENAMES 覆盖。
fn software_vulkan_icd(vk_configured: bool, has_lavapipe: bool) -> Option<&'static str> {
    (!vk_configured && has_lavapipe).then_some(LAVAPIPE_ICD)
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
    init_logging();
    // 容器里 server 常是 PID 1；orphan 孙进程会 reparent 到这里，
    // 必须有人回收，否则留下 <defunct>。
    litway_server::reaper::enable_subreaper();
    litway_server::reaper::start();
    let cli = Cli::parse();

    tracing::info!(
        listen = %cli.listen,
        token = cli.token.is_some(),
        width = cli.width,
        height = cli.height,
        fps = cli.fps,
        "litway-server starting"
    );

    let (mut handle, registry, runtime_dir, socket_path) = start_wayland(&cli)?;
    let cmd_tx = handle.command_sender();

    let gpu_env = gpu_env();
    let sessions = Arc::new(SessionManager::new(
        runtime_dir.clone(),
        registry.clone(),
        AppConfig {
            width: cli.width,
            height: cli.height,
            fps: cli.fps,
        },
        gpu_env,
        vec![cli.default_command.clone().unwrap_or_else(default_shell)],
    ));

    let tcp = TcpListener::bind(&cli.listen)
        .await
        .with_context(|| format!("failed to bind {}", cli.listen))?;
    tracing::info!(listen = %cli.listen, "tcp listening");

    let server =
        litway_server::net::serve(tcp, registry, cli.token.clone(), cmd_tx, Some(sessions));
    tokio::pin!(server);

    tracing::info!("serving; press Ctrl-C to stop");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        result = &mut server => { result?; }
    }

    handle.stop();
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_vulkan_only_without_explicit_or_dri() {
        assert_eq!(software_vulkan_icd(false, true), Some(LAVAPIPE_ICD));
        assert_eq!(software_vulkan_icd(true, true), None);
        assert_eq!(software_vulkan_icd(false, false), None);
    }
}
