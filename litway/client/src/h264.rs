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
        let (decoded_width, decoded_height) = yuv.dimensions();
        if decoded_width == 0 || decoded_height == 0 {
            return None;
        }
        let mut rgba = vec![0u8; decoded_width * decoded_height * 4];
        yuv.write_rgba8(&mut rgba);
        // VA-API 等硬件编码器会把尺寸补到 16 对齐；server 的 FrameMeta
        // 仍携带原始尺寸，这里把补边裁掉。
        let (width, height) = if encoded.width > 0
            && encoded.height > 0
            && encoded.width as usize <= decoded_width
            && encoded.height as usize <= decoded_height
        {
            (encoded.width as usize, encoded.height as usize)
        } else {
            (decoded_width, decoded_height)
        };
        let pixels = if (width, height) == (decoded_width, decoded_height) {
            rgba
        } else {
            crop_rgba(&rgba, decoded_width, decoded_height, width, height)
        };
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
                pixel_len: pixels.len() as u32,
                codec: FrameCodec::Raw,
            },
            pixels: pixels.into(),
        })
    }
}

/// 从解码后的 RGBA 左上角裁出 `width × height`。
fn crop_rgba(
    rgba: &[u8],
    decoded_width: usize,
    decoded_height: usize,
    width: usize,
    height: usize,
) -> Vec<u8> {
    debug_assert!(width <= decoded_width && height <= decoded_height);
    // 逐行 extend 直接构造，避免 vec![0; n] 的整块零初始化后又全量覆盖。
    let mut out = Vec::with_capacity(width * height * 4);
    for row in 0..height {
        let src = row * decoded_width * 4;
        out.extend_from_slice(&rgba[src..src + width * 4]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_can_be_created() {
        assert!(H264Decoder::new().is_some());
    }

    #[test]
    fn crops_padded_decode_to_frame_meta_size() {
        // 4x2 解码结果，裁成 3x2：每行保留前 3 个像素。
        let rgba: Vec<u8> = (0..4 * 2 * 4).map(|n| n as u8).collect();
        let cropped = crop_rgba(&rgba, 4, 2, 3, 2);
        assert_eq!(cropped.len(), 3 * 2 * 4);
        assert_eq!(&cropped[0..12], &rgba[0..12]);
        assert_eq!(&cropped[12..24], &rgba[16..28]);
    }
}
