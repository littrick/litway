//! Server-side state and Wayland compositor skeleton.

pub mod compositor;
#[cfg(not(target_env = "musl"))]
pub mod egl;
pub mod gpu;
#[cfg(not(target_env = "musl"))]
pub mod h264;
pub mod launch;
pub mod metrics;
pub mod net;
pub mod reaper;
pub mod registry;
pub mod sandbox;
pub mod session;
pub mod traffic;

pub use compositor::{WaylandHandle, start, start_with_dmabuf};
pub use registry::{AppConfig, AppMeta, AppRegistry, AppState, Frame};
pub use traffic::TrafficCounters;
