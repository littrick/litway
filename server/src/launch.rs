//! server 侧 APP 启动配置。

use std::io;
use std::sync::Arc;

use litway_protocol::TerminalSize;

use crate::sandbox::{SandboxSpec, Spawned, spawn};

#[derive(Debug, Clone)]
pub struct LaunchContext {
    pub runtime_dir: std::path::PathBuf,
    pub wayland_display: String,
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
        let spec = SandboxSpec {
            runtime_dir: self.runtime_dir.clone(),
            wayland_display: self.wayland_display.clone(),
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
