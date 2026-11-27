//! 视频编码抽象层。
//!
//! server 只依赖这里的 trait 和帧格式；具体后端可替换：
//! - `openh264`：CPU 软件编码，始终可用（musl 静态构建除外）；
//! - `vulkan`：Vulkan Video H.264 硬件编码，经 pixelforge 调用；
//! - `vaapi`：VA-API H.264 硬件编码（Linux，需 `vaapi` feature）。
//!
//! 所有后端都输出 Annex B H.264，调用方继续使用现有的
//! `FrameCodec::H264` 发送路径。

use std::fmt;
use std::sync::Arc;

use litway_protocol::PixelFormat;

mod convert;
#[cfg(unix)]
mod dmabuf;
#[cfg(not(target_env = "musl"))]
mod openh264;
#[cfg(all(feature = "vaapi", target_os = "linux", not(target_env = "musl")))]
mod vaapi;
#[cfg(not(target_env = "musl"))]
mod vulkan;

pub use convert::{bitrate_for, fit_dimensions};
#[cfg(unix)]
pub use dmabuf::{DmaBufFrame, DmaBufPlane};

/// 实际使用的编码后端。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    OpenH264,
    Vulkan,
    Vaapi,
}

impl Backend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenH264 => "openh264",
            Self::Vulkan => "vulkan",
            Self::Vaapi => "vaapi",
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 后端选择策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendChoice {
    /// Linux 优先 VA-API，其次 Vulkan；其他平台优先 Vulkan；
    /// 全部失败回退 OpenH264。
    Auto,
    /// 只用 OpenH264。
    #[default]
    OpenH264,
    /// 只用 Vulkan；不可用或运行失败时由 `new_encoder` 回退 OpenH264。
    Vulkan,
    /// 只用 VA-API；未编译 vaapi feature 或不可用时回退 OpenH264。
    Vaapi,
}

impl std::str::FromStr for BackendChoice {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "auto" => Ok(Self::Auto),
            "openh264" | "open-h264" => Ok(Self::OpenH264),
            "vulkan" => Ok(Self::Vulkan),
            "vaapi" => Ok(Self::Vaapi),
            other => Err(format!(
                "unknown video encoder {other:?}; expected auto, openh264, vulkan or vaapi"
            )),
        }
    }
}

/// 创建编码器所需配置；尺寸是输入帧尺寸。
#[derive(Debug, Clone, Copy)]
pub struct EncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub bitrate_bps: u32,
    pub choice: BackendChoice,
    /// 输出分辨率上限；软编据此在 convert 时下采样。`None` 表示不缩放。
    pub max_dimensions: Option<(u32, u32)>,
}

impl EncoderConfig {
    pub fn new(width: u32, height: u32, fps: u16, bitrate_bps: u32, choice: BackendChoice) -> Self {
        Self {
            width,
            height,
            fps,
            bitrate_bps,
            choice,
            max_dimensions: None,
        }
    }

    /// 设置输出上限；超过上限的输入帧会被后端等比缩小后编码。
    pub fn with_max_dimensions(mut self, max_dimensions: (u32, u32)) -> Self {
        self.max_dimensions = Some(max_dimensions);
        self
    }
}

/// 一帧待编码的像素：CPU 内存或 dmabuf。
pub struct EncodeFrame<'a> {
    pub width: u32,
    pub height: u32,
    /// CPU 像素；dmabuf 直连时为空切片。
    pub pixels: &'a [u8],
    pub format: PixelFormat,
    /// P3：dmabuf 直连；硬件后端可直接导入，软件后端只能跳过。
    #[cfg(unix)]
    pub dmabuf: Option<Arc<DmaBufFrame>>,
    /// trace 里用于标识来源窗口；0 表示未知。
    pub window: u64,
    /// 帧序号；trace 里与 publish/network/decode 等阶段关联。
    pub serial: u64,
}

impl<'a> EncodeFrame<'a> {
    /// CPU 像素帧。
    pub fn cpu(
        width: u32,
        height: u32,
        pixels: &'a [u8],
        format: PixelFormat,
        window: u64,
        serial: u64,
    ) -> Self {
        Self {
            width,
            height,
            pixels,
            format,
            #[cfg(unix)]
            dmabuf: None,
            window,
            serial,
        }
    }

    /// dmabuf 帧；没有 CPU 像素。
    #[cfg(unix)]
    pub fn from_dmabuf(dmabuf: Arc<DmaBufFrame>, window: u64, serial: u64) -> Self {
        Self {
            width: dmabuf.width,
            height: dmabuf.height,
            pixels: &[],
            format: dmabuf.format,
            dmabuf: Some(dmabuf),
            window,
            serial,
        }
    }
}

/// 编码后的 Annex B H.264 数据。
pub struct EncodedPacket {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// 是否 IDR/keyframe；client 可从此包开始解码。
    pub keyframe: bool,
    /// 输入帧的 serial；流水线延迟输出时用于找回原始 FrameMeta。
    pub serial: u64,
    /// CPU 像素转换（RGBA/NV12）耗时，微秒。
    pub prepare_us: u64,
    /// GPU 上传 + 编码耗时，微秒。
    pub submit_us: u64,
}

/// 一次 encode 调用的结果。
pub enum EncodeOutput {
    /// 产生了某一帧的编码结果（可能是更早提交的输入）。
    Frame(EncodedPacket),
    /// 输入已接受，但流水线尚未产出（延迟 sync）。
    Queued,
    /// 输入无效或被编码器跳过。
    Skipped,
}

/// server 每窗口持有一个编码器。
pub trait VideoEncoder: Send {
    fn backend(&self) -> Backend;

    /// 输入尺寸；尺寸变化时调用方重建编码器。
    fn dimensions(&self) -> (u32, u32);

    /// 提交一帧；流水线后端可能返回 `Queued`。
    fn encode(&mut self, frame: EncodeFrame<'_>) -> EncodeOutput;

    /// 排空流水线中剩余的帧（没有则返回空）。
    fn flush(&mut self) -> Vec<EncodedPacket> {
        Vec::new()
    }

    /// 是否还有延迟输出的帧。
    fn has_pending(&self) -> bool {
        false
    }

    /// 硬件后端出错后返回 false，调用方应切换到软件后端。
    fn healthy(&self) -> bool {
        true
    }

    /// 是否支持把 dmabuf 直接导入编码（P3 零拷贝）。
    fn supports_dmabuf(&self) -> bool {
        false
    }
}

/// 自动检测一次并缓存"合适"的后端。
///
/// Linux 优先 VA-API（Intel/AMD 覆盖最好，也避开 Mesa 25.2 的
/// Vulkan Video encode GPU hang）；其次 Vulkan；最后 OpenH264。
#[cfg(not(target_env = "musl"))]
pub fn auto_backend() -> BackendChoice {
    use std::sync::OnceLock;

    static AUTO: OnceLock<BackendChoice> = OnceLock::new();
    *AUTO.get_or_init(|| {
        #[cfg(all(feature = "vaapi", target_os = "linux"))]
        if vaapi::available() {
            tracing::info!(backend = "vaapi", "auto-selected video encoder");
            return BackendChoice::Vaapi;
        }
        if vulkan::available() {
            tracing::info!(backend = "vulkan", "auto-selected video encoder");
            return BackendChoice::Vulkan;
        }
        tracing::info!(backend = "openh264", "auto-selected video encoder");
        BackendChoice::OpenH264
    })
}

#[cfg(target_env = "musl")]
pub fn auto_backend() -> BackendChoice {
    BackendChoice::OpenH264
}

/// P3：当前构建与设备是否支持 dmabuf 零拷贝（VA-API + VPP）。
#[cfg(all(unix, feature = "vaapi", target_os = "linux", not(target_env = "musl")))]
pub fn dmabuf_available() -> bool {
    vaapi::dmabuf_available()
}

#[cfg(not(all(unix, feature = "vaapi", target_os = "linux", not(target_env = "musl"))))]
pub fn dmabuf_available() -> bool {
    false
}

/// 按策略创建编码器；所有后端都不可用时返回 `None`（调用方回退 raw）。
pub fn new_encoder(config: EncoderConfig) -> Option<Box<dyn VideoEncoder>> {
    #[cfg(not(target_env = "musl"))]
    {
        let resolved = if config.choice == BackendChoice::Auto {
            auto_backend()
        } else {
            config.choice
        };

        #[cfg(all(feature = "vaapi", target_os = "linux"))]
        if resolved == BackendChoice::Vaapi
            && let Some(encoder) = vaapi::VaapiEncoder::new(config)
        {
            return Some(Box::new(encoder));
        }
        #[cfg(all(feature = "vaapi", target_os = "linux"))]
        if resolved == BackendChoice::Vaapi {
            tracing::warn!("VA-API encoder unavailable; falling back");
        }
        #[cfg(not(all(feature = "vaapi", target_os = "linux")))]
        if config.choice == BackendChoice::Vaapi {
            tracing::warn!(
                "VA-API backend not compiled for this target; \
                 falling back to OpenH264"
            );
        }

        if resolved == BackendChoice::Vulkan
            && let Some(encoder) = vulkan::VulkanEncoder::new(config)
        {
            return Some(Box::new(encoder));
        }
        if resolved == BackendChoice::Vulkan {
            tracing::warn!("vulkan encoder unavailable; falling back");
        }

        // auto 的备选：首选硬件后端创建失败时，再试另一个硬件后端。
        if config.choice == BackendChoice::Auto && resolved != BackendChoice::OpenH264 {
            #[cfg(all(feature = "vaapi", target_os = "linux"))]
            if resolved != BackendChoice::Vaapi
                && let Some(encoder) = vaapi::VaapiEncoder::new(config)
            {
                tracing::info!(backend = "vaapi", "using fallback video encoder");
                return Some(Box::new(encoder));
            }
            if resolved != BackendChoice::Vulkan
                && let Some(encoder) = vulkan::VulkanEncoder::new(config)
            {
                tracing::info!(backend = "vulkan", "using fallback video encoder");
                return Some(Box::new(encoder));
            }
        }

        openh264::OpenH264Encoder::new(config).map(|encoder| Box::new(encoder) as _)
    }

    #[cfg(target_env = "musl")]
    {
        let _ = config;
        None
    }
}

/// 测试辅助：同步语义地拿到一帧的编码结果（流水线后端会 flush）。
#[cfg(test)]
pub(crate) fn encode_one(
    encoder: &mut dyn VideoEncoder,
    frame: EncodeFrame<'_>,
) -> Option<EncodedPacket> {
    match encoder.encode(frame) {
        EncodeOutput::Frame(packet) => Some(packet),
        EncodeOutput::Queued => encoder.flush().into_iter().next(),
        EncodeOutput::Skipped => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_backend_choices() {
        assert_eq!("auto".parse(), Ok(BackendChoice::Auto));
        assert_eq!("openh264".parse(), Ok(BackendChoice::OpenH264));
        assert_eq!("open-h264".parse(), Ok(BackendChoice::OpenH264));
        assert_eq!("vulkan".parse(), Ok(BackendChoice::Vulkan));
        assert_eq!("vaapi".parse(), Ok(BackendChoice::Vaapi));
        assert!("nope".parse::<BackendChoice>().is_err());
    }

    #[test]
    fn bitrate_scales_with_resolution() {
        assert!(bitrate_for(1280, 720) >= 800_000);
        assert!(bitrate_for(1920, 1080) > bitrate_for(1280, 720));
        assert!(bitrate_for(3840, 2160) <= 8_000_000);
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn openh264_backend_encodes_a_frame() {
        let mut encoder = new_encoder(EncoderConfig::new(
            64,
            64,
            30,
            1_000_000,
            BackendChoice::OpenH264,
        ))
        .expect("OpenH264 encoder");
        assert_eq!(encoder.backend(), Backend::OpenH264);
        let pixels = vec![32u8; 64 * 64 * 4];
        let packet = encode_one(
            encoder.as_mut(),
            EncodeFrame::cpu(64, 64, &pixels, PixelFormat::Argb8888, 0, 0),
        )
        .expect("encoded packet");
        assert_eq!((packet.width, packet.height), (64, 64));
        assert!(packet.keyframe);
        assert!(packet.data.starts_with(&[0, 0, 0, 1]));
        assert!(packet.data.len() < 64 * 64 * 4);
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn openh264_scales_down_to_max_dimensions() {
        let mut encoder = new_encoder(
            EncoderConfig::new(640, 360, 30, 1_000_000, BackendChoice::OpenH264)
                .with_max_dimensions((320, 180)),
        )
        .expect("OpenH264 encoder");
        let pixels = vec![32u8; 640 * 360 * 4];
        let packet = encode_one(
            encoder.as_mut(),
            EncodeFrame::cpu(640, 360, &pixels, PixelFormat::Argb8888, 0, 0),
        )
        .expect("encoded packet");
        assert_eq!((packet.width, packet.height), (320, 180));
        // dimensions() 仍报告输入尺寸，server 的尺寸变化判断不受缩放影响。
        assert_eq!(encoder.dimensions(), (640, 360));
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn openh264_keeps_frames_below_max_dimensions() {
        let mut encoder = new_encoder(
            EncoderConfig::new(320, 180, 30, 1_000_000, BackendChoice::OpenH264)
                .with_max_dimensions((1920, 1080)),
        )
        .expect("OpenH264 encoder");
        let pixels = vec![32u8; 320 * 180 * 4];
        let packet = encode_one(
            encoder.as_mut(),
            EncodeFrame::cpu(320, 180, &pixels, PixelFormat::Argb8888, 0, 0),
        )
        .expect("encoded packet");
        assert_eq!((packet.width, packet.height), (320, 180));
    }

    #[cfg(not(target_env = "musl"))]
    #[test]
    fn dimensions_change_is_visible_to_caller() {
        let mut encoder = new_encoder(EncoderConfig::new(
            64,
            64,
            30,
            1_000_000,
            BackendChoice::OpenH264,
        ))
        .expect("OpenH264 encoder");
        assert_eq!(encoder.dimensions(), (64, 64));
        let pixels = vec![0u8; 32 * 32 * 4];
        encoder.encode(EncodeFrame::cpu(32, 32, &pixels, PixelFormat::Argb8888, 0, 0));
        assert_eq!(encoder.dimensions(), (32, 32));
    }
}
