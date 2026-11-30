//! Client 侧：连接 server、保存帧、控制与截图。
//!
//! 本模块按 SF 逐步补齐；当前只包含连接握手。

pub mod audio;
#[cfg(any(windows, test))]
#[cfg_attr(not(windows), allow(dead_code))]
mod audio_buffer;
#[cfg(windows)]
mod audio_windows;
pub mod clipboard;
pub mod control;
pub mod ctl_cli;
#[cfg(not(target_env = "musl"))]
pub mod h264;
pub mod net;
pub mod png;
pub mod store;
pub mod trace;

pub mod ui;
