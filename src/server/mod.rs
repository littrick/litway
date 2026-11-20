//! Server-side state and Wayland compositor skeleton.

pub mod compositor;
pub mod net;
pub mod registry;

pub use compositor::{WaylandHandle, start};
pub use registry::{AppConfig, AppMeta, AppRegistry, AppState, Frame};
