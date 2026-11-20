//! Wire protocol shared by `litway-server` and `litway-client`.
//!
//! Three message kinds travel on one TCP stream:
//! - `kind=0`: control messages (postcard-encoded enums)
//! - `kind=1`: frame metadata (postcard) followed by raw packed pixels
//! - `kind=2`: Wayland passthrough metadata (postcard) followed by raw bytes
//!
//! Pixels and Wayland bytes are never serialized with serde; see
//! `docs/00_plan/1.1_protocol.md`.

pub mod codec;

use serde::{Deserialize, Serialize};

/// Bump on any incompatible wire change.
pub const PROTOCOL_VERSION: u16 = 1;

/// Stable per-connection application identifier assigned by the server.
pub type AppId = u64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        version: u16,
        token: Option<String>,
        want_wayland: bool,
    },
    /// Suggest a size/fps for an app. The app may ignore it.
    Configure {
        app: AppId,
        width: u32,
        height: u32,
        fps: u16,
    },
    ListApps,
    Ping {
        nonce: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        version: u16,
    },
    AppOpened {
        app: AppId,
    },
    AppMeta {
        app: AppId,
        app_id: Option<String>,
        title: Option<String>,
    },
    AppConfig {
        app: AppId,
        width: u32,
        height: u32,
        fps: u16,
    },
    AppClosed {
        app: AppId,
    },
    Apps {
        apps: Vec<AppSummary>,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
    Pong {
        nonce: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSummary {
    pub app: AppId,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub has_frame: bool,
    pub last_serial: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ErrorCode {
    BadVersion = 1,
    Unauthorized = 2,
    BadMessage = 3,
    AppNotFound = 4,
    Internal = 5,
}

/// Supported `wl_shm` formats (32-bit, little-endian hosts only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PixelFormat {
    Xrgb8888 = 0,
    Argb8888 = 1,
    Xbgr8888 = 2,
    Abgr8888 = 3,
}

impl PixelFormat {
    /// Bytes per pixel. All supported formats are 4 bytes.
    pub const fn bytes_per_pixel(self) -> usize {
        4
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum WaylandDir {
    /// app/application side -> server
    C2s = 0,
    /// server -> app/application side
    S2c = 1,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMeta {
    pub app: AppId,
    /// Monotonic per app; gaps mean intermediate frames were superseded.
    pub serial: u64,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    /// `wl_output.transform`; demo assumes 0.
    pub transform: u8,
    /// `wl_surface` buffer scale; demo assumes 1.
    pub scale: u8,
    /// Must equal `width * height * 4`.
    pub pixel_len: u32,
}

/// client 本地控制 socket 的请求。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CtlReq {
    List,
    Screenshot {
        app: String,
        path: String,
    },
    Configure {
        app: String,
        width: u32,
        height: u32,
        fps: u16,
    },
    Shutdown,
}

/// client 本地控制 socket 的响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CtlRes {
    Apps(Vec<AppSummary>),
    Ok,
    Err(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaylandMeta {
    pub app: AppId,
    pub dir: WaylandDir,
    /// Monotonic per (app, dir); gaps mean chunks were dropped under backpressure.
    pub seq: u64,
    /// Number of raw bytes following this metadata.
    pub len: u32,
}
