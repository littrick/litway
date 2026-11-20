//! litway: headless Wayland compositor endpoint + cross-host frame transport.
//!
//! The crate is split into the shared protocol layer and the two executables
//! (`litway-server`, `litway-client`). See `project_docs/00_plan` for design.

pub mod client;
pub mod logging;
pub mod protocol;
pub mod server;
