//! 每个 client 的会话：独立 runtime + Wayland listener + compositor。
//!
//! 会话在 client 第一次 Launch 时惰性创建；client 断开时停止 compositor、
//! 删除该会话的 app 与 runtime。

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use litway_protocol::TerminalSize;

use crate::compositor::{WaylandHandle, start_owned};
use crate::launch::LaunchContext;
use crate::registry::{AppConfig, AppRegistry, SessionId};
use crate::sandbox::{SandboxKind, Spawned};

pub struct SessionManager {
    root: PathBuf,
    registry: Arc<AppRegistry>,
    default_config: AppConfig,
    sandbox: SandboxKind,
    ro_binds: Vec<PathBuf>,
    allow_net: bool,
    allow_dri: bool,
    env: Vec<(String, String)>,
    default_command: Vec<String>,
    sessions: Mutex<HashMap<SessionId, Session>>,
}

struct Session {
    runtime_dir: PathBuf,
    handle: WaylandHandle,
    launch: LaunchContext,
}

impl SessionManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        root: PathBuf,
        registry: Arc<AppRegistry>,
        default_config: AppConfig,
        sandbox: SandboxKind,
        ro_binds: Vec<PathBuf>,
        allow_net: bool,
        allow_dri: bool,
        env: Vec<(String, String)>,
        default_command: Vec<String>,
    ) -> Self {
        Self {
            root,
            registry,
            default_config,
            sandbox,
            ro_binds,
            allow_net,
            allow_dri,
            env,
            default_command,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// 确保 client 会话存在；第一次 Launch 时创建 runtime 与 compositor。
    pub fn ensure(&self, client_id: SessionId) -> io::Result<()> {
        let mut sessions = self.sessions.lock().expect("sessions poisoned");
        if sessions.contains_key(&client_id) {
            return Ok(());
        }

        let runtime_dir = self.root.join("clients").join(client_id.to_string());
        fs::create_dir_all(&runtime_dir)?;
        fs::set_permissions(&runtime_dir, fs::Permissions::from_mode(0o700))?;

        let socket_path = runtime_dir.join("wayland-0");
        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(true)?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;

        let handle = start_owned(
            listener,
            self.registry.clone(),
            self.default_config,
            Some(client_id),
        )?;
        let launch = LaunchContext {
            runtime_dir: runtime_dir.clone(),
            wayland_display: "wayland-0".into(),
            sandbox: self.sandbox,
            ro_binds: self.ro_binds.clone(),
            allow_net: self.allow_net,
            allow_dri: self.allow_dri,
            env: self.env.clone(),
            default_command: self.default_command.clone(),
        };
        tracing::info!(
            client = client_id,
            runtime = %runtime_dir.display(),
            "client session created"
        );
        sessions.insert(
            client_id,
            Session {
                runtime_dir,
                handle,
                launch,
            },
        );
        Ok(())
    }

    pub async fn launch(
        &self,
        client_id: SessionId,
        command: Vec<String>,
        tty: Option<TerminalSize>,
        term: Option<String>,
    ) -> io::Result<Spawned> {
        self.ensure(client_id)?;
        let launch = {
            let sessions = self.sessions.lock().expect("sessions poisoned");
            sessions
                .get(&client_id)
                .map(|session| session.launch.clone())
                .ok_or_else(|| io::Error::other("session missing"))?
        };
        launch.launch(command, tty, term).await
    }

    pub fn remove(&self, client_id: SessionId) {
        let session = self
            .sessions
            .lock()
            .expect("sessions poisoned")
            .remove(&client_id);
        if let Some(mut session) = session {
            session.handle.stop();
            self.registry.remove_owner(client_id);
            let _ = fs::remove_dir_all(&session.runtime_dir);
            tracing::info!(client = client_id, "client session removed");
        }
    }

    pub fn send_cmd(&self, client_id: SessionId, cmd: crate::compositor::CompositorCmd) -> bool {
        let sessions = self.sessions.lock().expect("sessions poisoned");
        sessions
            .get(&client_id)
            .map(|session| session.handle.command_sender().send(cmd).is_ok())
            .unwrap_or(false)
    }

    pub fn runtime_dir(&self, client_id: SessionId) -> Option<PathBuf> {
        self.sessions
            .lock()
            .expect("sessions poisoned")
            .get(&client_id)
            .map(|session| session.runtime_dir.clone())
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        let ids: Vec<_> = self
            .sessions
            .lock()
            .expect("sessions poisoned")
            .keys()
            .copied()
            .collect();
        for id in ids {
            self.remove(id);
        }
    }
}
