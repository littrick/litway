use std::sync::Arc;

use wayland_server::backend::{ClientData, ClientId, DisconnectReason};

use crate::protocol::AppId;
use crate::server::registry::{AppConfig, AppRegistry};

/// Dispatch state passed to `wayland-server` request handlers.
#[derive(Debug)]
pub(super) struct CompositorState {
    pub registry: Arc<AppRegistry>,
    pub next_app: AppId,
    pub default_config: AppConfig,
}

/// Per-Wayland-client data: identifies which app this connection belongs to.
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
