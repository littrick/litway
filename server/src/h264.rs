//! H.264 低延迟编码（OpenH264）。
//!
//! 输入是 wl_shm 的 32-bit 像素，先转成 RGBA，再交给 OpenH264。
//! 编码配置偏向实时/屏幕内容：无 B 帧、低复杂度、允许跳帧。

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};

use litway_protocol::{FrameCodec, FrameMeta, PixelFormat};

/// 每个窗口一个编码器；尺寸变化时 OpenH264 会自动重初始化。
pub struct H264Encoder {
    encoder: Encoder,
    force_keyframe: bool,
}

impl H264Encoder {
    pub fn new(bitrate_bps: u32) -> Option<Self> {
        let config = EncoderConfig::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(bitrate_bps.max(500_000)))
            .max_frame_rate(FrameRate::from_hz(60.0))
            .complexity(Complexity::Low)
            .skip_frames(true)
            .scene_change_detect(true)
            .background_detection(false)
            .adaptive_quantization(false)
            .intra_frame_period(IntraFramePeriod::from_num_frames(120));
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), config).ok()?;
        Some(Self {
            encoder,
            force_keyframe: true,
        })
    }

    /// 编码一帧；返回 `(编码宽, 编码高, Annex B, 是否关键帧)`。
    pub fn encode(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
        format: PixelFormat,
    ) -> Option<(u32, u32, Vec<u8>, bool)> {
        let span = tracing::trace_span!(
            target: "litway.trace",
            "h264_encode",
            width,
            height,
            format = ?format,
            pixels = pixels.len()
        );
        let _guard = span.enter();
        let Some(rgba) = frame_to_rgba(width, height, pixels, format) else {
            tracing::warn!(
                width,
                height,
                ?format,
                pixels = pixels.len(),
                "invalid h264 input"
            );
            return None;
        };
        let (source_width, source_height) = (width, height);
        let (width, height) = even_dimensions(width, height);
        if width == 0 || height == 0 {
            return None;
        }
        // 注意：source_* 是输入缓冲区的真实尺寸，必须保留奇数宽度；
        // 否则 crop_to_even 会误以为无需裁剪，OpenH264 收到长度不符的
        // RGBA 会直接断言 panic（GPUI 窗口曾被配置成 1483 宽）。
        let rgba = crop_to_even(
            &rgba,
            source_width as usize,
            source_height as usize,
            width,
            height,
        );
        let source = RgbaSliceU8::new(&rgba, (width as usize, height as usize));
        let yuv = YUVBuffer::from_rgba8_source(source);
        if self.force_keyframe {
            self.encoder.force_intra_frame();
            self.force_keyframe = false;
        }
        let stream = match self.encoder.encode(&yuv) {
            Ok(stream) => stream,
            Err(error) => {
                tracing::warn!(?error, "openh264 encode failed; requesting keyframe");
                self.force_keyframe = true;
                return None;
            }
        };
        let keyframe = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
        let data = stream.to_vec();
        if data.is_empty() {
            // 码率控制跳过了这一帧；调用方应丢弃，而不是发 raw 全帧。
            return None;
        }
        tracing::trace!(
            target: "litway.trace",
            bytes = data.len(),
            keyframe,
            "h264_output"
        );
        Some((width, height, data, keyframe))
    }
}

/// 生成用于发送的 H264 FrameMeta。
pub fn encoded_meta(raw: &FrameMeta, width: u32, height: u32, len: usize) -> FrameMeta {
    let mut meta = raw.clone();
    meta.codec = FrameCodec::H264;
    meta.width = width;
    meta.height = height;
    meta.pixel_len = len as u32;
    meta
}

fn even_dimensions(width: u32, height: u32) -> (u32, u32) {
    (width & !1, height & !1)
}

/// 把 RGBA 裁到偶数尺寸；奇数行/列直接丢掉。
fn crop_to_even(
    rgba: &[u8],
    source_width: usize,
    source_height: usize,
    width: u32,
    height: u32,
) -> Vec<u8> {
    let width = width as usize;
    let height = height as usize;
    if width == source_width && height == source_height {
        return rgba.to_vec();
    }
    let mut out = vec![0u8; width * height * 4];
    for row in 0..height {
        let src = row * source_width * 4;
        let dst = row * width * 4;
        out[dst..dst + width * 4].copy_from_slice(&rgba[src..src + width * 4]);
    }
    out
}

fn frame_to_rgba(width: u32, height: u32, pixels: &[u8], format: PixelFormat) -> Option<Vec<u8>> {
    let expected = width as usize * height as usize * 4;
    if pixels.len() != expected {
        return None;
    }
    let mut rgba = Vec::with_capacity(expected);
    for pixel in pixels.as_chunks::<4>().0 {
        match format {
            PixelFormat::Xrgb8888 => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]),
            PixelFormat::Argb8888 => rgba.extend_from_slice(&pixel[0..4]),
            PixelFormat::Xbgr8888 => rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255]),
            PixelFormat::Abgr8888 => {
                rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]])
            }
        }
    }
    Some(rgba)
}

/// 根据分辨率选择初始码率：720p 约 2.5 Mbps，1080p 约 5 Mbps。
pub fn bitrate_for(width: u32, height: u32) -> u32 {
    let pixels = width as u64 * height as u64;
    let base = 2_500_000u64 * pixels / (1280 * 720);
    base.clamp(800_000, 8_000_000) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_wrong_pixel_length() {
        assert!(frame_to_rgba(2, 2, &[0; 3], PixelFormat::Argb8888).is_none());
    }

    #[test]
    fn converts_and_crops_odd_sizes() {
        let rgba = frame_to_rgba(3, 2, &[9; 24], PixelFormat::Argb8888).unwrap();
        let cropped = crop_to_even(&rgba, 3, 2, 2, 2);
        assert_eq!(cropped.len(), 2 * 2 * 4);
    }

    #[test]
    fn bitrate_scales_with_resolution() {
        assert!(bitrate_for(1280, 720) >= 800_000);
        assert!(bitrate_for(1920, 1080) > bitrate_for(1280, 720));
    }

    /// 奇数尺寸必须裁到偶数后再交给 OpenH264；否则会触发其
    /// RGBA 长度断言并 panic（实测 GPUI 窗口 1483x860）。
    #[test]
    fn encodes_odd_dimensions_without_panicking() {
        let Some(mut encoder) = H264Encoder::new(1_000_000) else {
            return;
        };
        let (width, height) = (63u32, 65u32);
        let pixels = vec![0u8; (width * height * 4) as usize];
        let (encoded_width, encoded_height, data, _) = encoder
            .encode(width, height, &pixels, PixelFormat::Argb8888)
            .expect("odd-size frame should encode");
        assert_eq!((encoded_width, encoded_height), (62, 64));
        assert!(!data.is_empty());
    }
}
