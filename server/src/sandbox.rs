//! APP 启动：直接 exec，按需分配 PTY。
//!
//! 这里不做 namespace、mount 或权限隔离；APP 与 server 使用同一
//! 文件系统/网络/PID 视图。进程启动参数只包含会话 runtime、Wayland
//! socket、最小环境变量和可选 PTY。

use std::io;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;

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
        let program = Path::new(&self.command[0]);
        if !program.is_absolute() {
            return Err("launch command must be an absolute path".into());
        }
        Ok(())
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

    let mut command = tokio::process::Command::new(&spec.command[0]);
    command.args(&spec.command[1..]);
    command.env_clear();
    command
        .env("XDG_RUNTIME_DIR", &spec.runtime_dir)
        .env("WAYLAND_DISPLAY", &spec.wayland_display)
        .env("HOME", "/tmp")
        .env("TMPDIR", "/tmp")
        .env("PATH", "/usr/local/bin:/usr/bin:/bin");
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
}
