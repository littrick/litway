//! Server-side state and Wayland compositor skeleton.

pub mod compositor;
#[cfg(not(target_env = "musl"))]
pub mod egl;
pub mod gpu;
pub mod launch;
pub mod metrics;
pub mod net;
pub mod reaper;
pub mod registry;
pub mod sandbox;
pub mod session;
pub mod traffic;

pub use compositor::{WaylandHandle, start, start_with_dmabuf};
pub use registry::{
    AppConfig, AppMeta, AppRegistry, AppState, DEFAULT_OUTPUT, DEFAULT_OUTPUT_MAX,
    DEFAULT_OUTPUT_MAX_FPS, Frame, ServerOutput, SessionOutput, SOFTWARE_VIDEO_FPS,
    SOFTWARE_VIDEO_MAX, default_app_config,
};
pub use traffic::TrafficCounters;
