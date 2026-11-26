//! Vulkan Video H.264 硬件编码后端（pixelforge）。
//!
//! pixelforge 负责 VkVideoSession / DPB / 码率控制，本模块负责：
//! - 全局共享一个 `VideoContext`（每窗口一个编码器）；
//! - RGBA → I420 后经 `YuvUploader` 上传；
//! - 把 `EncodeFuture` 同步等待成 Annex B 包。
//!
//! Intel Arc + Mesa 需要 `ANV_DEBUG=video-decode,video-encode` 才会广告
//! `VK_KHR_video_encode_h264`；Mesa 25.2 上实际提交编码会让 GPU hang，
//! 因此 auto 模式仍会回退 OpenH264，Vulkan 只建议在 NVIDIA/AMD 上启用。

use std::ffi::CStr;
use std::sync::OnceLock;

use pixelforge::{
    Codec, EncodeConfig, EncodeContentHint, EncodeUsageHint, Encoder, EncoderTuningMode, Frame,
    RateControl, VideoContext, VideoContextBuilder, YuvLayout, YuvUploader,
};

use crate::convert::{crop_to_even, even_dimensions, frame_to_rgba, rgba_to_i420};
use crate::{Backend, EncodeFrame, EncodeOutput, EncodedPacket, EncoderConfig, VideoEncoder};

static CONTEXT: OnceLock<Option<VideoContext>> = OnceLock::new();

pub(crate) struct VulkanEncoder {
    encoder: Encoder,
    uploader: YuvUploader,
    width: u32,
    height: u32,
    failed: bool,
}

impl VulkanEncoder {
    pub(crate) fn new(config: EncoderConfig) -> Option<Self> {
        let context = shared_context()?.clone();
        let (width, height) = even_dimensions(config.width, config.height);
        if width == 0 || height == 0 {
            return None;
        }
        let encode_config = EncodeConfig::h264(width, height)
            .with_frame_rate(u32::from(config.fps.max(1)), 1)
            .with_rate_control(RateControl::Cbr {
                bitrate: config.bitrate_bps.max(500_000),
            })
            .with_gop_size(120)
            .with_b_frames(0)
            .with_virtual_buffer_size_ms(500)
            .with_initial_virtual_buffer_size_ms(500)
            .with_encode_usage_hint(EncodeUsageHint::Streaming)
            .with_encode_content_hint(EncodeContentHint::Desktop)
            .with_encoder_tuning_mode(EncoderTuningMode::LowLatency);
        let encoder = match Encoder::new(context, encode_config) {
            Ok(encoder) => encoder,
            Err(error) => {
                tracing::warn!(%error, "failed to create Vulkan H.264 encoder");
                return None;
            }
        };
        let uploader = match YuvUploader::for_encoder(&encoder) {
            Ok(uploader) => uploader,
            Err(error) => {
                tracing::warn!(%error, "failed to create Vulkan YUV uploader");
                return None;
            }
        };
        tracing::info!(backend = "vulkan", width, height, "video encoder ready");
        Some(Self {
            encoder,
            uploader,
            width: config.width,
            height: config.height,
            failed: false,
        })
    }
}

impl VideoEncoder for VulkanEncoder {
    fn backend(&self) -> Backend {
        Backend::Vulkan
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn healthy(&self) -> bool {
        !self.failed
    }

    fn encode(&mut self, frame: EncodeFrame<'_>) -> EncodeOutput {
        if (frame.width, frame.height) != (self.width, self.height) {
            // 调用方应在尺寸变化时重建编码器；这里不尝试重配，
            // 避免向固定尺寸的 VideoSession 提交错误帧。
            return EncodeOutput::Skipped;
        }
        let (width, height) = even_dimensions(frame.width, frame.height);
        if width == 0 || height == 0 {
            return EncodeOutput::Skipped;
        }
        let prepare_started = std::time::Instant::now();
        let yuv = {
            let span = tracing::trace_span!(
                target: "litway.trace",
                "server_convert",
                backend = "vulkan",
                window = frame.window,
                serial = frame.serial,
                width = frame.width,
                height = frame.height
            );
            let _guard = span.enter();
            let Some(rgba) = frame_to_rgba(frame.width, frame.height, frame.pixels, frame.format)
            else {
                tracing::warn!(
                    width = frame.width,
                    height = frame.height,
                    ?frame.format,
                    pixels = frame.pixels.len(),
                    "invalid Vulkan h264 input"
                );
                return EncodeOutput::Skipped;
            };
            let rgba = crop_to_even(
                &rgba,
                frame.width as usize,
                frame.height as usize,
                width,
                height,
            );
            rgba_to_i420(&rgba, width, height)
        };
        let prepare_us = prepare_started.elapsed().as_micros() as u64;
        let submit_started = std::time::Instant::now();
        let span = tracing::trace_span!(
            target: "litway.trace",
            "server_encode",
            backend = "vulkan",
            window = frame.window,
            serial = frame.serial,
            width,
            height
        );
        let _guard = span.enter();

        let slot = match self.encoder.input_slot() {
            Ok(slot) => slot,
            Err(error) => {
                tracing::warn!(%error, "vulkan input slot unavailable");
                self.failed = true;
                return EncodeOutput::Skipped;
            }
        };
        if let Err(error) = self.uploader.upload_to(&slot, YuvLayout::I420, &yuv) {
            tracing::warn!(%error, "vulkan YUV upload failed");
            self.failed = true;
            return EncodeOutput::Skipped;
        }
        let future = match self.encoder.submit(Frame::input(slot)) {
            Ok(future) => future,
            Err(error) => {
                tracing::warn!(%error, "vulkan encode submit failed");
                self.failed = true;
                return EncodeOutput::Skipped;
            }
        };
        let packet = match pollster::block_on(future) {
            Ok(packet) => packet,
            Err(error) => {
                tracing::warn!(%error, "vulkan encode failed");
                self.failed = true;
                return EncodeOutput::Skipped;
            }
        };
        if packet.data.is_empty() {
            return EncodeOutput::Skipped;
        }
        let keyframe = packet.is_key_frame();
        EncodeOutput::Frame(EncodedPacket {
            width,
            height,
            data: packet.data,
            keyframe,
            serial: frame.serial,
            prepare_us,
            submit_us: submit_started.elapsed().as_micros() as u64,
        })
    }
}

/// auto 探测：创建/复用 Vulkan Video context 并检查 H.264 encode 支持。
pub(crate) fn available() -> bool {
    shared_context().is_some()
}

fn shared_context() -> Option<&'static VideoContext> {
    CONTEXT
        .get_or_init(|| {
            let context = VideoContextBuilder::new()
                .app_name("litway-server")
                .app_version(0, 1, 0)
                .require_encode(Codec::H264)
                .build();
            match context {
                Ok(context) => {
                    let device =
                        unsafe { CStr::from_ptr(context.device_properties().device_name.as_ptr()) }
                            .to_string_lossy()
                            .into_owned();
                    if context.supports_encode(Codec::H264) {
                        tracing::info!(
                            backend = "vulkan",
                            device = %device,
                            "Vulkan Video H.264 encoder available"
                        );
                        Some(context)
                    } else {
                        tracing::warn!(
                            device = %device,
                            "Vulkan device does not support H.264 encode"
                        );
                        None
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "Vulkan Video encode unavailable");
                    None
                }
            }
        })
        .as_ref()
}

#[cfg(test)]
mod tests {
    use crate::{Backend, BackendChoice, EncoderConfig, encode_one};

    /// 只创建编码器、不提交帧：不会触发 Intel ANV 的 GPU hang。
    #[test]
    #[ignore = "需要 Vulkan Video H.264 编码设备"]
    fn creates_encoder_on_supported_device() {
        let encoder = crate::new_encoder(EncoderConfig::new(
            320,
            240,
            30,
            2_000_000,
            BackendChoice::Vulkan,
        ))
        .expect("encoder");
        assert_eq!(encoder.backend(), Backend::Vulkan);
        assert_eq!(encoder.dimensions(), (320, 240));
    }

    /// 真正编码几帧，并用 OpenH264 解码验证码流可解。
    #[test]
    #[ignore = "需要 Vulkan Video H.264 编码设备"]
    fn encodes_decodable_h264() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let (width, height) = (320u32, 240u32);
        let mut encoder = crate::new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vulkan,
        ))
        .expect("encoder");
        assert_eq!(encoder.backend(), Backend::Vulkan);

        let mut decoder = Decoder::new().expect("openh264 decoder");
        let mut decoded = 0;
        for n in 0..3u32 {
            let mut pixels = vec![0u8; (width * height * 4) as usize];
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let index = (y * width as usize + x) * 4;
                    pixels[index] = ((x + n as usize * 8) % 256) as u8;
                    pixels[index + 1] = (y % 256) as u8;
                    pixels[index + 2] = 64;
                    pixels[index + 3] = 255;
                }
            }
            let Some(packet) = encode_one(
                encoder.as_mut(),
                crate::EncodeFrame {
                    width,
                    height,
                    pixels: &pixels,
                    format: litway_protocol::PixelFormat::Argb8888,
                    window: 0,
                    serial: 0,
                },
            ) else {
                continue;
            };
            assert_eq!((packet.width, packet.height), (width, height));
            assert!(packet.data.starts_with(&[0, 0, 0, 1]));
            if let Some(frame) = decoder.decode(&packet.data).expect("decode") {
                assert_eq!(frame.dimensions(), (width as usize, height as usize));
                decoded += 1;
            }
        }
        assert!(decoded > 0, "no packet decoded");
    }
}
