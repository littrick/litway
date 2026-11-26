//! dmabuf 帧描述：交给硬件编码器直接导入的 plane 信息。
//!
//! P3 零拷贝路径里，compositor 不再把 dmabuf 读回 CPU，而是把复制过的
//! plane fd 交给 VA-API（`VASurfaceAttribDRMPrime2`）。本结构持有 fd 的
//! 所有权，drop 时关闭；内核 dma-buf 对象在最后一个引用消失前一直有效。

use std::os::fd::OwnedFd;

use litway_protocol::PixelFormat;

/// 一帧可被硬件直接导入的 dmabuf。
#[derive(Debug)]
pub struct DmaBufFrame {
    pub width: u32,
    pub height: u32,
    /// 源像素格式，与 `FrameMeta::format` 一致。
    pub format: PixelFormat,
    /// 源 DRM fourcc（ARGB8888/XRGB8888/...）。
    pub fourcc: u32,
    /// plane 0 起连续排列；LINEAR 单 plane。
    pub planes: Vec<DmaBufPlane>,
}

/// 单个 dmabuf plane。
#[derive(Debug)]
pub struct DmaBufPlane {
    /// 复制过的平面 fd；由本结构持有。
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
    /// DRM modifier；LINEAR 为 0，legacy INVALID 归一化为 0。
    pub modifier: u64,
}
