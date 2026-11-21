//! Client 侧：连接 server、保存帧、控制与截图。
//!
//! 本模块按 SF 逐步补齐；当前只包含连接握手。

pub mod control;
pub mod net;
pub mod png;
pub mod store;

#[cfg(feature = "gpui")]
pub mod ui;
