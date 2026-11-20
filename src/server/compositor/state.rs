use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_server::Resource;
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};

use crate::protocol::AppId;
use crate::server::registry::{AppConfig, AppRegistry};

use super::surface::{SurfaceState, publish_pending};

/// 传给 `wayland-server` 请求处理器的全局状态。
pub(super) struct CompositorState {
    pub registry: Arc<AppRegistry>,
    pub next_app: AppId,
    pub default_config: AppConfig,
    /// xdg-shell configure 使用的单调 serial。
    pub configure_serial: AtomicU32,
    /// 所有存活 surface，供定时器发送 frame callback。
    pub surfaces: Mutex<Vec<Arc<Mutex<SurfaceState>>>>,
}

impl CompositorState {
    /// 生成一个非零的 configure serial。
    pub(super) fn next_configure_serial(&self) -> u32 {
        self.configure_serial.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 按每个 app 的 fps 发布 pending 帧并发送 frame callback。
    pub(super) fn tick_surfaces(&self) {
        let surfaces = self.surfaces.lock().expect("surfaces poisoned").clone();

        for surface in surfaces {
            let mut state = surface.lock().expect("surface poisoned");
            let Some(app) = state
                .registry
                .as_ref()
                .and_then(|registry| registry.get(state.app_id))
            else {
                state.pending_frame = None;
                state.pending_callbacks.clear();
                continue;
            };

            let fps = app.config.lock().expect("app config poisoned").fps.max(1);
            let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
            let now = Instant::now();

            if let Some(pending) = state.pending_frame.take() {
                let due = state
                    .last_publish
                    .map(|last| now.saturating_duration_since(last) >= interval)
                    .unwrap_or(true);
                if due {
                    publish_pending(&mut state, &app, pending);
                    self.registry.bump();
                } else {
                    state.pending_frame = Some(pending);
                }
            }

            if state.pending_callbacks.is_empty() {
                continue;
            }
            let due = state
                .last_frame_callback
                .map(|last| now.saturating_duration_since(last) >= interval)
                .unwrap_or(true);
            if !due {
                continue;
            }

            for callback in state.pending_callbacks.drain(..) {
                if callback.is_alive() {
                    callback.done(0);
                }
            }
            state.last_frame_callback = Some(now);
        }
    }
}

/// 每个 Wayland client 的数据：记录它属于哪个 app。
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
