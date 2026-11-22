//! APP 启动：直接 exec，按需分配 PTY。
//!
//! 这里不做 namespace、mount 或权限隔离；APP 与 server 使用同一
//! 文件系统/网络/PID 视图。进程启动参数只包含会话 runtime、Wayland
//! socket、最小环境变量和可选 PTY。

use std::io;
use std::os::fd::OwnedFd;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// APP 使用的固定 PATH；bare 命令名也只在这个路径里查找。
const APP_PATH: &str = "/usr/local/bin:/usr/bin:/bin";

use litway_protocol::TerminalSize;
use nix::pty::{Winsize, openpty};

/// 启动一个 APP 所需的全部参数。
#[derive(Debug, Clone)]
pub struct SandboxSpec {
    pub runtime_dir: PathBuf,
    pub wayland_display: String,
    /// 额外注入的环境变量（例如 GPU/软件渲染选择、TERM）。
    pub env: Vec<(String, String)>,
    pub command: Vec<String>,
}

impl SandboxSpec {
    pub fn validate(&self) -> Result<(), String> {
        if self.command.is_empty() {
            return Err("launch command is empty".into());
        }
        if self.command.iter().any(|arg| arg.contains('\0')) {
            return Err("launch command contains NUL".into());
        }
        if !self.runtime_dir.is_absolute() {
            return Err("runtime_dir must be absolute".into());
        }
        if !self.runtime_dir.exists() {
            return Err(format!(
                "runtime_dir does not exist: {}",
                self.runtime_dir.display()
            ));
        }
        let program = &self.command[0];
        let path = Path::new(program);
        if path.is_absolute() {
            return Ok(());
        }
        // 允许 `vlc` 这类 bare 命令名，由 server 在固定 PATH 中解析；
        // 明确带相对路径（`./vlc`、`bin/vlc`）的仍拒绝。
        if program.contains('/') {
            return Err(
                "relative launch paths are not allowed; use an absolute path or a bare command name"
                    .into(),
            );
        }
        Ok(())
    }
}

/// 把命令名解析成绝对路径：绝对路径原样返回，bare 命令名在 APP_PATH 中查找。
fn resolve_program(program: &str) -> Result<PathBuf, String> {
    let path = Path::new(program);
    if path.is_absolute() {
        return Ok(path.to_path_buf());
    }
    if program.contains('/') {
        return Err(format!("relative launch path is not allowed: {program}"));
    }
    for dir in APP_PATH.split(':') {
        let candidate = Path::new(dir).join(program);
        if is_executable(&candidate) {
            return Ok(candidate);
        }
    }
    Err(format!("command not found in PATH: {program}"))
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// 找到当前用户的音频运行时目录。
///
/// server 可能使用自定义 XDG_RUNTIME_DIR（例如测试脚本），此时
/// `$XDG_RUNTIME_DIR/pulse/native` 不存在；再回退到标准的
/// `/run/user/<uid>`，那里通常有桌面会话的 PulseAudio/PipeWire socket。
pub(crate) fn audio_runtime_dir() -> Option<PathBuf> {
    let has_pulse = |dir: &Path| dir.join("pulse/native").exists();
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        let runtime = PathBuf::from(runtime);
        if has_pulse(&runtime) {
            return Some(runtime);
        }
    }
    let uid = unsafe { nix::libc::getuid() };
    let fallback = PathBuf::from(format!("/run/user/{uid}"));
    has_pulse(&fallback).then_some(fallback)
}

/// 优先继承 server 进程已有的 XDG 目录；未设置或不可用时使用 fallback。
fn app_xdg_dir(key: &str, fallback: PathBuf) -> io::Result<PathBuf> {
    if let Some(value) = std::env::var_os(key).filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        if path.is_absolute() && std::fs::create_dir_all(&path).is_ok() {
            tracing::debug!(key, path = %path.display(), "APP 继承 XDG 目录");
            return Ok(path);
        }
    }
    std::fs::create_dir_all(&fallback)?;
    tracing::debug!(key, path = %fallback.display(), "APP 使用临时 XDG 目录");
    Ok(fallback)
}

/// 启动结果：child 加上可选的 PTY master。
pub struct Spawned {
    pub child: tokio::process::Child,
    pub pty_master: Option<OwnedFd>,
}

/// 启动 APP。
///
/// `tty` 为 `Some` 时分配 PTY，slave 作为 stdin/stdout/stderr，子进程成为
/// session leader 并取得控制终端；`None` 时使用普通管道。
pub async fn spawn(spec: &SandboxSpec, tty: Option<TerminalSize>) -> io::Result<Spawned> {
    spec.validate()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;

    let program = resolve_program(&spec.command[0])
        .map_err(|error| io::Error::new(io::ErrorKind::NotFound, error))?;
    // Chromium/Edge 没有 --user-data-dir 对应的环境变量，但默认 profile
    // 会落在 XDG_CONFIG_HOME 下。优先继承 server 启动时的 XDG 目录；
    // 没有时再退回到该 session 的临时目录。
    let config_home = app_xdg_dir("XDG_CONFIG_HOME", spec.runtime_dir.join("config"))?;
    let cache_home = app_xdg_dir("XDG_CACHE_HOME", spec.runtime_dir.join("cache"))?;
    let data_home = app_xdg_dir("XDG_DATA_HOME", spec.runtime_dir.join("data"))?;
    let mut command = tokio::process::Command::new(program);
    command.args(&spec.command[1..]);
    command.env_clear();
    command
        .env("XDG_RUNTIME_DIR", &spec.runtime_dir)
        .env("XDG_CONFIG_HOME", &config_home)
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_DATA_HOME", &data_home)
        .env("WAYLAND_DISPLAY", &spec.wayland_display)
        // Chromium/Edge 等按 XDG_SESSION_TYPE 选择 ozone 后端；没有这个
        // 变量时即使 WAYLAND_DISPLAY 存在也会默认走 X11。
        .env("XDG_SESSION_TYPE", "wayland")
        .env("XDG_CURRENT_DESKTOP", "litway")
        .env("XDG_SESSION_DESKTOP", "litway")
        .env("DESKTOP_SESSION", "litway")
        .env("HOME", "/tmp")
        .env("TMPDIR", "/tmp")
        .env("PATH", APP_PATH);

    // APP 的 XDG_RUNTIME_DIR 被改成 session 私有目录，PulseAudio/PipeWire
    // 找不到服务器。显式指向 server 启动时的音频运行时目录；同机部署时
    // APP 声音走 server 所在机器的音频服务。
    if let Some(audio_runtime) = audio_runtime_dir() {
        command.env("PIPEWIRE_RUNTIME_DIR", &audio_runtime);
        if std::env::var_os("PULSE_SERVER").is_none() {
            let socket = audio_runtime.join("pulse/native");
            command.env("PULSE_SERVER", format!("unix:{}", socket.display()));
        }
    }
    if let Some(pulse_server) = std::env::var_os("PULSE_SERVER") {
        command.env("PULSE_SERVER", pulse_server);
    }
    if let Some(cookie) = std::env::var_os("PULSE_COOKIE") {
        command.env("PULSE_COOKIE", cookie);
    } else if let Some(parent_home) = std::env::var_os("HOME") {
        let cookie = Path::new(&parent_home).join(".config/pulse/cookie");
        if cookie.exists() {
            command.env("PULSE_COOKIE", cookie);
        }
    }
    if let Some(dbus) = std::env::var_os("DBUS_SESSION_BUS_ADDRESS") {
        command.env("DBUS_SESSION_BUS_ADDRESS", dbus);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }

    let mut pty_master = None;
    if let Some(size) = tty {
        let winsize = Winsize {
            ws_row: if size.rows == 0 { 24 } else { size.rows },
            ws_col: if size.cols == 0 { 80 } else { size.cols },
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pair = openpty(Some(&winsize), None)
            .map_err(|error| io::Error::from_raw_os_error(error as i32))?;
        let slave_in = pair.slave.try_clone()?;
        let slave_out = pair.slave.try_clone()?;
        command
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(pair.slave));
        // setsid 后把 fd 0 设为控制终端；之后 PTY 的行规程会把 Ctrl-C
        // 转成 SIGINT 发给前台进程组。
        unsafe {
            command.pre_exec(|| {
                nix::unistd::setsid()
                    .map_err(|error| io::Error::from_raw_os_error(error as i32))?;
                let rc = nix::libc::ioctl(0, nix::libc::TIOCSCTTY, 0);
                if rc < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        pty_master = Some(pair.master);
    } else {
        // stdio 由 server 通过私有协议转发到 client，不能继承 server 的终端。
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
    }

    tracing::info!(?spec.env, pty = pty_master.is_some(), "spawn app command");
    // spawn 与 track 必须原子，避免 reaper 把刚退出/刚 spawn 的直接子进程
    // 当成孤儿回收，导致 tokio 的 wait 拿不到退出码。
    let guard = crate::reaper::spawn_guard();
    let child = command.spawn()?;
    crate::reaper::track(child.id());
    drop(guard);
    Ok(Spawned { child, pty_master })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(command: Vec<&str>) -> SandboxSpec {
        SandboxSpec {
            runtime_dir: PathBuf::from("/tmp"),
            wayland_display: "wayland-0".into(),
            env: Vec::new(),
            command: command.into_iter().map(str::to_string).collect(),
        }
    }

    #[test]
    fn rejects_empty_command() {
        assert!(spec(Vec::new()).validate().is_err());
    }

    #[test]
    fn rejects_relative_runtime() {
        let mut spec = spec(vec!["/bin/true"]);
        spec.runtime_dir = PathBuf::from("tmp");
        assert!(spec.validate().is_err());
    }

    #[test]
    fn rejects_relative_program() {
        assert!(spec(vec!["bin/true"]).validate().is_err());
    }

    #[test]
    fn accepts_bare_program_name() {
        assert!(spec(vec!["true"]).validate().is_ok());
    }

    #[test]
    fn resolves_bare_name_from_fixed_path() {
        let resolved = resolve_program("true").expect("true should resolve");
        assert!(resolved.is_absolute());
        assert!(is_executable(&resolved));
    }

    #[test]
    fn rejects_unknown_bare_name() {
        assert!(resolve_program("litway-command-that-does-not-exist").is_err());
    }
}
