//! server 侧 APP 启动配置。
//!
//! 当前先复用 server 的全局 Wayland socket；client 会话隔离在后续 SF 接入。

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use litway_protocol::TerminalSize;

use crate::sandbox::{SandboxKind, SandboxSpec, Spawned, spawn};

#[derive(Debug, Clone)]
pub struct LaunchContext {
    pub runtime_dir: PathBuf,
    pub wayland_display: String,
    pub sandbox: SandboxKind,
    pub ro_binds: Vec<PathBuf>,
    pub allow_net: bool,
    pub allow_dri: bool,
    pub env: Vec<(String, String)>,
    pub default_command: Vec<String>,
}

impl LaunchContext {
    pub fn spec(&self, command: Vec<String>) -> io::Result<SandboxSpec> {
        if command.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "empty launch command",
            ));
        }
        let program = Path::new(&command[0]);
        if !program.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "launch command must be an absolute path",
            ));
        }

        let mut ro_binds = self.ro_binds.clone();
        // 命令本身以及 argv 中出现的绝对路径都只读 bind，支持 env/wrapper。
        for arg in &command {
            let path = Path::new(arg);
            if path.is_absolute()
                && path.exists()
                && let Some(parent) = path.parent()
                && !ro_binds.iter().any(|bound| bound == parent)
            {
                ro_binds.push(parent.to_path_buf());
            }
        }
        if let Some(parent) = program.parent()
            && !ro_binds.iter().any(|path| path == parent)
        {
            ro_binds.push(parent.to_path_buf());
        }

        let spec = SandboxSpec {
            kind: self.sandbox,
            runtime_dir: self.runtime_dir.clone(),
            wayland_display: self.wayland_display.clone(),
            ro_binds,
            allow_net: self.allow_net,
            allow_dri: self.allow_dri,
            env: self.env.clone(),
            command,
        };
        spec.validate()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        Ok(spec)
    }

    pub async fn launch(
        &self,
        command: Vec<String>,
        tty: Option<TerminalSize>,
        term: Option<String>,
    ) -> io::Result<Spawned> {
        let command = if command.is_empty() {
            self.default_command.clone()
        } else {
            command
        };
        let mut spec = self.spec(command)?;
        if tty.is_some() {
            // readline/全屏程序依赖 TERM；client 没传时用通用兜底。
            spec.env.push((
                "TERM".into(),
                term.filter(|term| !term.is_empty())
                    .unwrap_or_else(|| "xterm-256color".into()),
            ));
        }
        spawn(&spec, tty).await
    }
}

pub type SharedLaunchContext = Arc<LaunchContext>;
