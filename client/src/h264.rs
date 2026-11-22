//! H.264 解码（OpenH264）。

use openh264::decoder::Decoder;
use openh264::formats::YUVSource;

use litway_protocol::{Frame, FrameCodec, FrameMeta, PixelFormat};

/// 每个窗口一个解码器。
pub struct H264Decoder {
    decoder: Decoder,
}

impl H264Decoder {
    pub fn new() -> Option<Self> {
        Some(Self {
            decoder: Decoder::new().ok()?,
        })
    }

    /// 解码一个 access unit，输出 RGBA 原始帧；尺寸以解码结果为准。
    pub fn decode(&mut self, encoded: &FrameMeta, data: &[u8]) -> Option<Frame> {
        let yuv = self.decoder.decode(data).ok()??;
        let (width, height) = yuv.dimensions();
        if width == 0 || height == 0 {
            return None;
        }
        let mut rgba = vec![0u8; width * height * 4];
        yuv.write_rgba8(&mut rgba);
        Some(Frame {
            meta: FrameMeta {
                app: encoded.app,
                window: encoded.window,
                serial: encoded.serial,
                width: width as u32,
                height: height as u32,
                format: PixelFormat::Argb8888,
                transform: encoded.transform,
                scale: encoded.scale,
                pixel_len: rgba.len() as u32,
                codec: FrameCodec::Raw,
            },
            pixels: rgba.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_can_be_created() {
        assert!(H264Decoder::new().is_some());
    }
}
