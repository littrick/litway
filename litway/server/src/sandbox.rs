//! APP 启动：直接 exec，按需分配 PTY。
//!
//! 这里不做 namespace、mount 或权限隔离；APP 与 server 使用同一
//! 文件系统/网络/PID 视图。环境变量只覆盖 Wayland socket 和 PATH，
//! 其余全部继承 server 进程；PTY 场景额外注入 TERM。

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
    /// 额外环境变量（目前只有 PTY 的 TERM）；在 Wayland/PATH 之后应用。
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

/// app 的隔离配置目录：`~/.litway/XDG_CONFIG_HOME`。
///
/// Chromium/Edge 的 ProcessSingleton 默认落在 `$XDG_CONFIG_HOME/
/// microsoft-edge`；host 桌面已有 Edge 时，新进程会只把命令行转发给
/// 旧进程然后退出。把 app 配置整体指向 litway 私有目录即可启动独立
/// 浏览器实例。
fn app_config_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".litway/XDG_CONFIG_HOME"))
}

/// 只覆盖 Wayland socket、PATH 与 app 配置目录，其余环境变量继承 server。
///
/// 不再覆盖 XDG_RUNTIME_DIR，所以 `WAYLAND_DISPLAY` 用绝对路径指向
/// 当前 session 的 compositor socket（libwayland 支持绝对路径）。
fn apply_env(command: &mut tokio::process::Command, spec: &SandboxSpec) {
    let wayland_socket = spec.runtime_dir.join(&spec.wayland_display);
    command.env("WAYLAND_DISPLAY", wayland_socket);
    // Chromium/Electron 只用 XDG_SESSION_TYPE 判断是否走 Wayland；
    // 仅设置 WAYLAND_DISPLAY 时它们仍会选 X11。
    command.env("XDG_SESSION_TYPE", "wayland");
    // 固定 PATH，保证 APP 能找到系统命令；其余变量沿用 server 环境。
    command.env("PATH", APP_PATH);
    if let Some(config_home) = app_config_home() {
        command.env("XDG_CONFIG_HOME", config_home);
    }
    for (key, value) in &spec.env {
        command.env(key, value);
    }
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
    let mut command = tokio::process::Command::new(program);
    command.args(&spec.command[1..]);
    if let Some(config_home) = app_config_home() {
        // 目录不存在时 Chromium 可能不会自己创建父目录。
        let _ = std::fs::create_dir_all(&config_home);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                &config_home,
                std::fs::Permissions::from_mode(0o700),
            );
        }
    }
    apply_env(&mut command, spec);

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
    fn apply_env_only_overrides_wayland_session_and_path() {
        let spec = SandboxSpec {
            runtime_dir: PathBuf::from("/run/user/1000/clients/3"),
            wayland_display: "wayland-0".into(),
            env: vec![("TERM".into(), "xterm-256color".into())],
            command: vec!["/bin/true".into()],
        };
        let mut command = tokio::process::Command::new("/bin/true");
        apply_env(&mut command, &spec);
        let envs: std::collections::HashMap<_, _> = command
            .as_std()
            .get_envs()
            .map(|(key, value)| (key.to_owned(), value.map(|value| value.to_owned())))
            .collect();
        assert_eq!(envs.len(), 5);
        assert_eq!(
            envs.get(std::ffi::OsStr::new("WAYLAND_DISPLAY")),
            Some(&Some(std::ffi::OsString::from(
                "/run/user/1000/clients/3/wayland-0"
            )))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("XDG_SESSION_TYPE")),
            Some(&Some(std::ffi::OsString::from("wayland")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("PATH")),
            Some(&Some(std::ffi::OsString::from(APP_PATH)))
        );
        let config_home = std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(".litway/XDG_CONFIG_HOME"))
            .expect("HOME must be set in tests");
        assert_eq!(
            envs.get(std::ffi::OsStr::new("XDG_CONFIG_HOME")),
            Some(&Some(config_home.into_os_string()))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("TERM")),
            Some(&Some(std::ffi::OsString::from("xterm-256color")))
        );
        for key in [
            "HOME",
            "TMPDIR",
            "XDG_RUNTIME_DIR",
            "XDG_CURRENT_DESKTOP",
            "DESKTOP_SESSION",
            "DBUS_SESSION_BUS_ADDRESS",
            "PULSE_SERVER",
            "PIPEWIRE_RUNTIME_DIR",
            "VK_ICD_FILENAMES",
            "LANG",
        ] {
            assert!(
                !envs.contains_key(std::ffi::OsStr::new(key)),
                "{key} 应继承宿主环境，不应显式设置"
            );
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
