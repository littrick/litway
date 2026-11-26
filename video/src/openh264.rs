//! OpenH264 CPU 后端。

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig as OpenH264Config, FrameRate, FrameType,
    IntraFramePeriod, RateControlMode, UsageType,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};

use crate::convert::{crop_to_even, even_dimensions, frame_to_rgba};
use crate::{
    Backend, EncodeFrame, EncodeOutput, EncodedPacket, EncoderConfig, VideoEncoder,
};

pub(crate) struct OpenH264Encoder {
    encoder: Encoder,
    width: u32,
    height: u32,
    force_keyframe: bool,
}

impl OpenH264Encoder {
    pub(crate) fn new(config: EncoderConfig) -> Option<Self> {
        let encoder_config = OpenH264Config::new()
            .usage_type(UsageType::ScreenContentRealTime)
            .rate_control_mode(RateControlMode::Bitrate)
            .bitrate(BitRate::from_bps(config.bitrate_bps.max(500_000)))
            .max_frame_rate(FrameRate::from_hz(f32::from(config.fps.max(1))))
            .complexity(Complexity::Low)
            .skip_frames(true)
            .scene_change_detect(true)
            .background_detection(false)
            .adaptive_quantization(false)
            .intra_frame_period(IntraFramePeriod::from_num_frames(120));
        let encoder = Encoder::with_api_config(OpenH264API::from_source(), encoder_config).ok()?;
        Some(Self {
            encoder,
            width: config.width,
            height: config.height,
            force_keyframe: true,
        })
    }
}

impl VideoEncoder for OpenH264Encoder {
    fn backend(&self) -> Backend {
        Backend::OpenH264
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn encode(&mut self, frame: EncodeFrame<'_>) -> EncodeOutput {
        self.width = frame.width;
        self.height = frame.height;
        let prepare_started = std::time::Instant::now();
        let (yuv, width, height) = {
            let span = tracing::trace_span!(
                target: "litway.trace",
                "server_convert",
                backend = "openh264",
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
                    "invalid h264 input"
                );
                return EncodeOutput::Skipped;
            };
            let (source_width, source_height) = (frame.width, frame.height);
            let (width, height) = even_dimensions(frame.width, frame.height);
            if width == 0 || height == 0 {
                return EncodeOutput::Skipped;
            }
            // source_* 是输入缓冲区的真实尺寸，必须保留奇数宽度；否则
            // crop_to_even 会误以为无需裁剪，OpenH264 收到长度不符的 RGBA
            // 会直接断言 panic（GPUI 窗口曾被配置成 1483 宽）。
            let rgba = crop_to_even(
                &rgba,
                source_width as usize,
                source_height as usize,
                width,
                height,
            );
            let source = RgbaSliceU8::new(&rgba, (width as usize, height as usize));
            let yuv = YUVBuffer::from_rgba8_source(source);
            (yuv, width, height)
        };
        let prepare_us = prepare_started.elapsed().as_micros() as u64;
        let submit_started = std::time::Instant::now();
        let (data, keyframe) = {
            let span = tracing::trace_span!(
                target: "litway.trace",
                "server_encode",
                backend = "openh264",
                window = frame.window,
                serial = frame.serial,
                width,
                height
            );
            let _guard = span.enter();
            if self.force_keyframe {
                self.encoder.force_intra_frame();
                self.force_keyframe = false;
            }
            let stream = match self.encoder.encode(&yuv) {
                Ok(stream) => stream,
                Err(error) => {
                    tracing::warn!(?error, "openh264 encode failed; requesting keyframe");
                    self.force_keyframe = true;
                    return EncodeOutput::Skipped;
                }
            };
            let keyframe = matches!(stream.frame_type(), FrameType::IDR | FrameType::I);
            let data = stream.to_vec();
            if data.is_empty() {
                // 码率控制跳过了这一帧；调用方应丢弃，而不是发 raw 全帧。
                return EncodeOutput::Skipped;
            }
            (data, keyframe)
        };
        EncodeOutput::Frame(EncodedPacket {
            width,
            height,
            data,
            keyframe,
            serial: frame.serial,
            prepare_us,
            submit_us: submit_started.elapsed().as_micros() as u64,
        })
    }
}
