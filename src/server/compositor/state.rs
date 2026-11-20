use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use wayland_server::backend::{ClientData, ClientId, DisconnectReason};

use crate::protocol::AppId;
use crate::server::registry::{AppConfig, AppRegistry};

/// 传给 `wayland-server` 请求处理器的全局状态。
#[derive(Debug)]
pub(super) struct CompositorState {
    pub registry: Arc<AppRegistry>,
    pub next_app: AppId,
    pub default_config: AppConfig,
    /// xdg-shell configure 使用的单调 serial。
    pub configure_serial: AtomicU32,
}

impl CompositorState {
    /// 生成一个非零的 configure serial。
    pub(super) fn next_configure_serial(&self) -> u32 {
        self.configure_serial.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// 每个 Wayland client 的数据：记录它属于哪个 app。
#[derive(Debug)]
pub(super) struct AppClientData {
    pub app_id: AppId,
    pub registry: Arc<AppRegistry>,
}

impl ClientData for AppClientData {
    fn initialized(&self, client_id: ClientId) {
        tracing::debug!(app = self.app_id, ?client_id, "wayland client initialized");
    }

    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        self.registry.remove(self.app_id);
        tracing::info!(
            app = self.app_id,
            ?client_id,
            ?reason,
            "wayland client disconnected"
        );
    }
}
