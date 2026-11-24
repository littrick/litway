//! 像素格式转换与尺寸裁剪。
//!
//! OpenH264/Vulkan H.264 都要求偶数宽高；这里统一把 RGBA 裁到偶数，
//! 并把 RGBA 转成 BT.709 limited range 的 I420，供 Vulkan 编码上传。

#![cfg_attr(target_env = "musl", allow(dead_code))]

use litway_protocol::PixelFormat;

pub(crate) fn even_dimensions(width: u32, height: u32) -> (u32, u32) {
    (width & !1, height & !1)
}

/// 把 RGBA 裁到偶数尺寸；奇数行/列直接丢掉。
pub(crate) fn crop_to_even(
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

pub(crate) fn frame_to_rgba(
    width: u32,
    height: u32,
    pixels: &[u8],
    format: PixelFormat,
) -> Option<Vec<u8>> {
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

/// RGBA → I420（BT.709 limited range）。
///
/// Vulkan 编码器默认把输入标为 BT.709 limited；这里用整数近似，
/// 色度对 2x2 取平均，避免点采样造成彩边。
pub(crate) fn rgba_to_i420(rgba: &[u8], width: u32, height: u32) -> Vec<u8> {
    let width = width as usize;
    let height = height as usize;
    debug_assert!(width.is_multiple_of(2) && height.is_multiple_of(2));
    let y_size = width * height;
    let chroma_size = (width / 2) * (height / 2);
    let mut out = vec![0u8; y_size + chroma_size * 2];
    let (y_plane, chroma) = out.split_at_mut(y_size);
    let (u_plane, v_plane) = chroma.split_at_mut(chroma_size);

    for row in (0..height).step_by(2) {
        for col in (0..width).step_by(2) {
            let mut r_sum = 0u32;
            let mut g_sum = 0u32;
            let mut b_sum = 0u32;
            for dy in 0..2 {
                for dx in 0..2 {
                    let index = ((row + dy) * width + col + dx) * 4;
                    let r = u32::from(rgba[index]);
                    let g = u32::from(rgba[index + 1]);
                    let b = u32::from(rgba[index + 2]);
                    r_sum += r;
                    g_sum += g;
                    b_sum += b;

                    // BT.709 limited：Y' = 16 + 219/255 * (0.2126R + 0.7152G + 0.0722B)
                    // 使用 8.8 定点系数 47/157/16。
                    let y = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                    y_plane[(row + dy) * width + col + dx] = y.min(235) as u8;
                }
            }

            let r = (r_sum + 2) / 4;
            let g = (g_sum + 2) / 4;
            let b = (b_sum + 2) / 4;
            // Cb/Cr 的 8.8 定点系数，围绕 128。
            let u = ((-26 * r as i32 - 86 * g as i32 + 112 * b as i32 + 128) >> 8) + 128;
            let v = ((112 * r as i32 - 102 * g as i32 - 10 * b as i32 + 128) >> 8) + 128;
            let chroma_index = (row / 2) * (width / 2) + col / 2;
            u_plane[chroma_index] = u.clamp(16, 240) as u8;
            v_plane[chroma_index] = v.clamp(16, 240) as u8;
        }
    }
    out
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
    fn converts_and_crops_odd_sizes() {
        let rgba = frame_to_rgba(3, 2, &[9u8; 24], PixelFormat::Argb8888).unwrap();
        let even = even_dimensions(3, 2);
        assert_eq!(even, (2, 2));
        let cropped = crop_to_even(&rgba, 3, 2, even.0, even.1);
        assert_eq!(cropped.len(), 2 * 2 * 4);
    }

    #[test]
    fn rejects_wrong_pixel_length() {
        assert!(frame_to_rgba(2, 2, &[0; 3], PixelFormat::Argb8888).is_none());
    }

    #[test]
    fn i420_black_white_and_gray() {
        let black = rgba_to_i420(&[0, 0, 0, 255].repeat(4), 2, 2);
        assert_eq!(black.len(), 6);
        assert_eq!(black[0], 16);
        assert_eq!(black[4], 128);
        assert_eq!(black[5], 128);

        let white = rgba_to_i420(&[255, 255, 255, 255].repeat(4), 2, 2);
        assert_eq!(white[0], 235);
        assert_eq!(white[4], 128);
        assert_eq!(white[5], 128);

        let gray = rgba_to_i420(&[128, 128, 128, 255].repeat(4), 2, 2);
        assert_eq!(gray[4], 128);
        assert_eq!(gray[5], 128);
    }

    #[test]
    fn i420_red_has_expected_chroma() {
        let mut rgba = Vec::new();
        for _ in 0..4 {
            rgba.extend_from_slice(&[255, 0, 0, 255]);
        }
        let yuv = rgba_to_i420(&rgba, 2, 2);
        assert!(yuv[4] < 128, "red Cb should be below neutral");
        assert!(yuv[5] > 128, "red Cr should be above neutral");
    }
}
