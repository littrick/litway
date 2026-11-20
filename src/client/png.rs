//! 把 `Frame` 编码为 PNG。
//!
//! Wayland shm 像素是 32 位小端；这里按格式重排为 RGB/RGBA，不应用
//! transform/scale，也不做 alpha 预乘。

use std::io::BufWriter;
use std::path::Path;

use anyhow::{Context, bail};

use crate::protocol::PixelFormat;
use crate::server::registry::Frame;

/// 把一帧写入 PNG 文件。
pub fn write_screenshot(path: &Path, frame: &Frame) -> anyhow::Result<()> {
    let (data, color) = convert(frame)?;

    let file = std::fs::File::create(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    let mut encoder =
        png::Encoder::new(BufWriter::new(file), frame.meta.width, frame.meta.height);
    encoder.set_color(color);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().context("failed to write PNG header")?;
    writer
        .write_image_data(&data)
        .context("failed to write PNG data")?;
    writer.finish().context("failed to finish PNG")?;
    Ok(())
}

fn convert(frame: &Frame) -> anyhow::Result<(Vec<u8>, png::ColorType)> {
    let width = frame.meta.width as usize;
    let height = frame.meta.height as usize;
    let expected = width
        .checked_mul(height)
        .and_then(|n| n.checked_mul(4))
        .context("frame dimensions overflow")?;
    if frame.pixels.len() != expected || frame.meta.pixel_len as usize != expected {
        bail!(
            "bad frame length: pixels={}, meta={}, expected={expected}",
            frame.pixels.len(),
            frame.meta.pixel_len
        );
    }

    let (channels, color) = match frame.meta.format {
        PixelFormat::Xrgb8888 | PixelFormat::Xbgr8888 => (3, png::ColorType::Rgb),
        PixelFormat::Argb8888 | PixelFormat::Abgr8888 => (4, png::ColorType::Rgba),
    };
    let mut out = Vec::with_capacity(width * height * channels);

    for pixel in frame.pixels.as_chunks::<4>().0 {
        match frame.meta.format {
            // 小端内存：B, G, R, X
            PixelFormat::Xrgb8888 => out.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]),
            // 小端内存：B, G, R, A
            PixelFormat::Argb8888 => {
                out.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]])
            }
            // 小端内存：R, G, B, X
            PixelFormat::Xbgr8888 => out.extend_from_slice(&[pixel[0], pixel[1], pixel[2]]),
            // 小端内存：R, G, B, A
            PixelFormat::Abgr8888 => {
                out.extend_from_slice(&[pixel[0], pixel[1], pixel[2], pixel[3]])
            }
        }
    }

    Ok((out, color))
}
