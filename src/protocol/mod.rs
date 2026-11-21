//! Wire protocol shared by `litway-server` and `litway-client`.
//!
//! 私有协议只承载两类消息：
//! - `kind=0`：控制消息（postcard 编码的枚举）
//! - `kind=1`：帧元数据（postcard）后跟裸像素
//!
//! 协议不传输 Wayland 字节，client 也不依赖 Wayland 类型。

pub mod codec;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Bump on any incompatible wire change.
pub const PROTOCOL_VERSION: u16 = 2;

/// Stable per-connection application identifier assigned by the server.
pub type AppId = u64;

/// app 的展示元信息。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppMeta {
    /// `xdg_toplevel.set_app_id`。
    pub app_id: Option<String>,
    /// `xdg_toplevel.set_title`。
    pub title: Option<String>,
}

/// server 向 app 建议的分辨率/帧率。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u16,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 30,
        }
    }
}

/// 已发布的帧：紧凑像素，4 字节/像素。
#[derive(Debug, Clone)]
pub struct Frame {
    pub meta: FrameMeta,
    pub pixels: Arc<[u8]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        version: u16,
        token: Option<String>,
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
