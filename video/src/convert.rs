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

/// RGBA → 补齐到 `dst_w × dst_h` 的 NV12。
///
/// VA-API H.264 要求 16 对齐；超出源尺寸的部分补 0（黑），
/// client 解码后再按 FrameMeta 的原始尺寸裁掉。
#[allow(dead_code)] // 仅 vaapi feature 使用
pub(crate) fn rgba_to_nv12_padded(
    rgba: &[u8],
    src_width: u32,
    src_height: u32,
    dst_width: u32,
    dst_height: u32,
) -> (Vec<u8>, Vec<u8>) {
    debug_assert!(src_width.is_multiple_of(2) && src_height.is_multiple_of(2));
    debug_assert!(dst_width >= src_width && dst_height >= src_height);
    debug_assert!(dst_width.is_multiple_of(2) && dst_height.is_multiple_of(2));
    let i420 = rgba_to_i420(rgba, src_width, src_height);
    let src_y = (src_width * src_height) as usize;
    let src_uv = ((src_width / 2) * (src_height / 2)) as usize;
    let (src_y_plane, src_chroma) = i420.split_at(src_y);
    let (src_u, src_v) = src_chroma.split_at(src_uv);

    let mut y = vec![0u8; (dst_width * dst_height) as usize];
    for row in 0..src_height as usize {
        let src = row * src_width as usize;
        let dst = row * dst_width as usize;
        y[dst..dst + src_width as usize]
            .copy_from_slice(&src_y_plane[src..src + src_width as usize]);
    }

    let mut uv = vec![0u8; (dst_width * dst_height / 2) as usize];
    let src_chroma_width = (src_width / 2) as usize;
    for row in 0..(src_height / 2) as usize {
        for col in 0..src_chroma_width {
            let index = (row * dst_width as usize) + col * 2;
            let src = row * src_chroma_width + col;
            uv[index] = src_u[src];
            uv[index + 1] = src_v[src];
        }
    }
    (y, uv)
}

/// 直接从源像素格式转换到补齐的 NV12，结果写入调用方复用的 buffer。
///
/// 相比 `frame_to_rgba -> crop_to_even -> rgba_to_i420 ->
/// rgba_to_nv12_padded`，这里只遍历源像素一次：
/// - 跳过中间 RGBA / I420 分配和两次整帧拷贝；
/// - Y 和 UV 直接写进 padded buffer；
/// - 按行对并行（rayon）；
/// - `out_*` 是偶数可见区域（原始尺寸裁掉最多 1 行/列），
///   `dst_*` 是 16 对齐后的编码尺寸，补边部分写 0。
#[allow(clippy::too_many_arguments)]
pub(crate) fn frame_to_nv12_padded_into(
    pixels: &[u8],
    format: PixelFormat,
    src_width: u32,
    src_height: u32,
    out_width: u32,
    out_height: u32,
    dst_width: u32,
    dst_height: u32,
    y: &mut [u8],
    uv: &mut [u8],
) -> bool {
    let (sw, sh) = (src_width as usize, src_height as usize);
    let (ow, oh) = (out_width as usize, out_height as usize);
    let (dw, dh) = (dst_width as usize, dst_height as usize);
    if sw == 0
        || sh == 0
        || ow == 0
        || oh == 0
        || !ow.is_multiple_of(2)
        || !oh.is_multiple_of(2)
        || ow > sw
        || oh > sh
        || dw < ow
        || dh < oh
        || !dw.is_multiple_of(2)
        || !dh.is_multiple_of(2)
        || pixels.len() != sw * sh * 4
        || y.len() != dw * dh
        || uv.len() != dw * dh / 2
    {
        return false;
    }

    let (r_off, g_off, b_off) = match format {
        PixelFormat::Xrgb8888 | PixelFormat::Argb8888 => (0, 1, 2),
        PixelFormat::Xbgr8888 | PixelFormat::Abgr8888 => (2, 1, 0),
    };

    // 复用 buffer 里可能有上一帧数据：补边区域先清零。
    if oh < dh {
        y[oh * dw..].fill(0);
        uv[(oh / 2) * dw..].fill(0);
    }

    use rayon::prelude::*;
    let y_visible = &mut y[..oh * dw];
    let uv_visible = &mut uv[..(oh / 2) * dw];
    y_visible
        .par_chunks_mut(dw * 2)
        .zip(uv_visible.par_chunks_mut(dw))
        .enumerate()
        .for_each(|(pair, (rows, uv_row))| {
            let row0 = pair * 2;
            let src0 = &pixels[row0 * sw * 4..];
            let src1 = &pixels[(row0 + 1) * sw * 4..];
            let (row_y0, row_y1) = rows.split_at_mut(dw);

            convert_y_row(src0, &mut row_y0[..ow], ow, r_off, g_off, b_off);
            convert_y_row(src1, &mut row_y1[..ow], ow, r_off, g_off, b_off);

            // 2x2 块：两行各两个像素，求平均后写交错 UV。
            for col in (0..ow).step_by(2) {
                let mut r_sum = 0u32;
                let mut g_sum = 0u32;
                let mut b_sum = 0u32;
                for src in [src0, src1] {
                    for dx in 0..2 {
                        let index = (col + dx) * 4;
                        r_sum += u32::from(src[index + r_off]);
                        g_sum += u32::from(src[index + g_off]);
                        b_sum += u32::from(src[index + b_off]);
                    }
                }
                let r = (r_sum + 2) / 4;
                let g = (g_sum + 2) / 4;
                let b = (b_sum + 2) / 4;
                let u = ((-26 * r as i32 - 86 * g as i32 + 112 * b as i32 + 128) >> 8) + 128;
                let v = ((112 * r as i32 - 102 * g as i32 - 10 * b as i32 + 128) >> 8) + 128;
                uv_row[col] = u.clamp(16, 240) as u8;
                uv_row[col + 1] = v.clamp(16, 240) as u8;
            }

            // 右侧/底部的补边保持 0。
            if ow < dw {
                row_y0[ow..].fill(0);
                row_y1[ow..].fill(0);
                uv_row[ow..].fill(0);
            }
        });
    true
}

#[inline]
fn y_from_rgb(r: u32, g: u32, b: u32) -> u8 {
    (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16).min(235) as u8
}

/// 转换一行源像素到 Y plane；有 SSE4.1/SSSE3 时走 SIMD。
fn convert_y_row(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    r_off: usize,
    g_off: usize,
    b_off: usize,
) {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("ssse3")
            && std::arch::is_x86_feature_detected!("sse4.1")
        {
            // SAFETY: 上面已检测 ssse3/sse4.1。
            unsafe { convert_y_row_simd(src, dst, width, r_off, g_off, b_off) };
            return;
        }
    }
    convert_y_row_scalar(src, dst, width, r_off, g_off, b_off);
}

fn convert_y_row_scalar(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    r_off: usize,
    g_off: usize,
    b_off: usize,
) {
    for (x, out) in dst.iter_mut().enumerate().take(width) {
        let index = x * 4;
        *out = y_from_rgb(
            u32::from(src[index + r_off]),
            u32::from(src[index + g_off]),
            u32::from(src[index + b_off]),
        );
    }
}

/// 一次处理 4 个像素：用 pshufb 把 R/G/B 压到低 4 字节，再按 32 位计算 Y。
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3,sse4.1")]
#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn convert_y_row_simd(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    r_off: usize,
    g_off: usize,
    b_off: usize,
) {
    use std::arch::x86_64::*;

    #[inline]
    #[allow(unsafe_op_in_unsafe_fn)]
    unsafe fn channel(v: __m128i, offset: usize) -> __m128i {
        let mask: [u8; 16] = match offset {
            0 => [0, 4, 8, 12, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80],
            1 => [1, 5, 9, 13, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80],
            _ => [2, 6, 10, 14, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80],
        };
        let mask = _mm_loadu_si128(mask.as_ptr() as *const __m128i);
        _mm_shuffle_epi8(v, mask)
    }

    let mut x = 0usize;
    while x + 4 <= width {
        let v = _mm_loadu_si128(src.as_ptr().add(x * 4) as *const __m128i);
        let r = _mm_cvtepu8_epi32(channel(v, r_off));
        let g = _mm_cvtepu8_epi32(channel(v, g_off));
        let b = _mm_cvtepu8_epi32(channel(v, b_off));

        let y = _mm_add_epi32(
            _mm_add_epi32(
                _mm_mullo_epi32(r, _mm_set1_epi32(47)),
                _mm_mullo_epi32(g, _mm_set1_epi32(157)),
            ),
            _mm_mullo_epi32(b, _mm_set1_epi32(16)),
        );
        let y = _mm_add_epi32(y, _mm_set1_epi32(128));
        let y = _mm_srli_epi32(y, 8);
        let y = _mm_add_epi32(y, _mm_set1_epi32(16));
        let y = _mm_min_epi32(y, _mm_set1_epi32(235));
        let y16 = _mm_packs_epi32(y, y);
        let y8 = _mm_packus_epi16(y16, y16);
        let mut out = [0u8; 16];
        _mm_storeu_si128(out.as_mut_ptr() as *mut __m128i, y8);
        dst[x..x + 4].copy_from_slice(&out[..4]);
        x += 4;
    }

    for (x, out) in dst.iter_mut().enumerate().take(width).skip(x) {
        let index = x * 4;
        *out = y_from_rgb(
            u32::from(src[index + r_off]),
            u32::from(src[index + g_off]),
            u32::from(src[index + b_off]),
        );
    }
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
    fn nv12_pads_to_16_alignment() {
        let rgba = [255u8, 255, 255, 255].repeat(18 * 10);
        let (y, uv) = rgba_to_nv12_padded(&rgba, 18, 10, 32, 16);
        assert_eq!(y.len(), 32 * 16);
        assert_eq!(uv.len(), 32 * 8);
        assert_eq!(y[0], 235, "source pixel copied");
        assert_eq!(uv[0], 128, "neutral chroma");
        assert_eq!(y[10 * 32 + 18], 0, "right padding is black");
        assert_eq!(y[10 * 32], 0, "bottom padding is black");
    }

    fn pattern(width: u32, height: u32) -> Vec<u8> {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                pixels.extend_from_slice(&[
                    (x * 7 + y * 3) as u8,
                    (x * 11 + y * 5) as u8,
                    (x * 13 + y * 17) as u8,
                    (x * 19 + y * 23) as u8,
                ]);
            }
        }
        pixels
    }

    #[test]
    fn direct_nv12_matches_old_pipeline() {
        let (width, height) = (18u32, 10u32);
        let pixels = pattern(width, height);
        for format in [
            PixelFormat::Xrgb8888,
            PixelFormat::Argb8888,
            PixelFormat::Xbgr8888,
            PixelFormat::Abgr8888,
        ] {
            let rgba = frame_to_rgba(width, height, &pixels, format).unwrap();
            let (old_y, old_uv) = rgba_to_nv12_padded(&rgba, width, height, 32, 16);

            let mut y = vec![0xAA; 32 * 16];
            let mut uv = vec![0xAA; 32 * 16 / 2];
            assert!(frame_to_nv12_padded_into(
                &pixels, format, width, height, width, height, 32, 16, &mut y, &mut uv
            ));
            assert_eq!((y, uv), (old_y, old_uv), "format {format:?}");
        }
    }

    #[test]
    fn direct_nv12_crops_odd_and_clears_padding() {
        let (src_w, src_h) = (19u32, 11u32);
        let (out_w, out_h) = (18u32, 10u32);
        let (dst_w, dst_h) = (32u32, 16u32);
        let pixels = pattern(src_w, src_h);
        let rgba = frame_to_rgba(src_w, src_h, &pixels, PixelFormat::Xrgb8888).unwrap();
        let cropped = crop_to_even(&rgba, src_w as usize, src_h as usize, out_w, out_h);
        let (old_y, old_uv) = rgba_to_nv12_padded(&cropped, out_w, out_h, dst_w, dst_h);

        let mut y = vec![0xAA; (dst_w * dst_h) as usize];
        let mut uv = vec![0xAA; (dst_w * dst_h / 2) as usize];
        assert!(frame_to_nv12_padded_into(
            &pixels,
            PixelFormat::Xrgb8888,
            src_w,
            src_h,
            out_w,
            out_h,
            dst_w,
            dst_h,
            &mut y,
            &mut uv
        ));
        assert_eq!((y, uv), (old_y, old_uv));
    }

    #[cfg(target_arch = "x86_64")]
    #[test]
    fn simd_y_matches_scalar() {
        if !(std::arch::is_x86_feature_detected!("ssse3")
            && std::arch::is_x86_feature_detected!("sse4.1"))
        {
            return;
        }
        let pixels = pattern(67, 1);
        for (r_off, g_off, b_off) in [(0, 1, 2), (2, 1, 0)] {
            for width in [64usize, 67] {
                let mut scalar = vec![0u8; width];
                convert_y_row_scalar(
                    &pixels[..],
                    &mut scalar,
                    width,
                    r_off,
                    g_off,
                    b_off,
                );
                let mut simd = vec![0u8; width];
                // SAFETY: 已检测 ssse3/sse4.1。
                unsafe {
                    convert_y_row_simd(
                        &pixels[..],
                        &mut simd,
                        width,
                        r_off,
                        g_off,
                        b_off,
                    )
                };
                assert_eq!(scalar, simd, "width={width} offsets=({r_off},{g_off},{b_off})");
            }
        }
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
