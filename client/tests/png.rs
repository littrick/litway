use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use litway_client::png::write_screenshot;
use litway_protocol::Frame;
use litway_protocol::{FrameMeta, PixelFormat};

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("litway-png-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn frame(format: PixelFormat, pixels: Vec<u8>) -> Frame {
    Frame {
        meta: FrameMeta {
            app: 1,
            window: 0,
            serial: 1,
            width: 2,
            height: 2,
            format,
            transform: 0,
            scale: 1,
            pixel_len: 16,
            codec: litway_protocol::FrameCodec::Raw,
        },
        pixels: pixels.into(),
    }
}

fn decode(path: &std::path::Path) -> (u32, u32, png::ColorType, Vec<u8>) {
    let decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).unwrap()));
    let mut reader = decoder.read_info().unwrap();
    let size = reader.output_buffer_size().expect("PNG output size");
    let mut buf = vec![0u8; size];
    let info = reader.next_frame(&mut buf).unwrap();
    buf.truncate(info.buffer_size());
    (info.width, info.height, info.color_type, buf)
}

#[test]
fn png_rgb_from_xrgb8888() {
    let dir = temp_dir("xrgb");
    let path = dir.join("out.png");
    // 两个像素：(B,G,R,X) = (1,2,3,0) 与 (4,5,6,0)
    let pixels = vec![1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0];
    write_screenshot(&path, &frame(PixelFormat::Xrgb8888, pixels)).unwrap();

    let (width, height, color, data) = decode(&path);
    assert_eq!((width, height), (2, 2));
    assert_eq!(color, png::ColorType::Rgb);
    assert_eq!(data, vec![3, 2, 1, 6, 5, 4, 9, 8, 7, 12, 11, 10]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn png_rgba_from_argb8888() {
    let dir = temp_dir("argb");
    let path = dir.join("out.png");
    let pixels = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    write_screenshot(&path, &frame(PixelFormat::Argb8888, pixels)).unwrap();

    let (width, height, color, data) = decode(&path);
    assert_eq!((width, height), (2, 2));
    assert_eq!(color, png::ColorType::Rgba);
    assert_eq!(
        data,
        vec![3, 2, 1, 4, 7, 6, 5, 8, 11, 10, 9, 12, 15, 14, 13, 16]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn png_rgb_from_xbgr8888() {
    let dir = temp_dir("xbgr");
    let path = dir.join("out.png");
    let pixels = vec![1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 10, 11, 12, 0];
    write_screenshot(&path, &frame(PixelFormat::Xbgr8888, pixels)).unwrap();

    let (_, _, color, data) = decode(&path);
    assert_eq!(color, png::ColorType::Rgb);
    assert_eq!(data, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn png_atomic_overwrite_leaves_no_temp_file() {
    let dir = temp_dir("overwrite");
    let path = dir.join("out.png");
    let first = vec![1, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 0, 1, 1, 1, 0];
    let second = vec![2, 2, 2, 0, 2, 2, 2, 0, 2, 2, 2, 0, 2, 2, 2, 0];
    write_screenshot(&path, &frame(PixelFormat::Xrgb8888, first)).unwrap();
    write_screenshot(&path, &frame(PixelFormat::Xrgb8888, second)).unwrap();

    let (_, _, _, data) = decode(&path);
    assert!(data.iter().all(|byte| *byte == 2));

    let leftovers: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
        .collect();
    assert!(leftovers.is_empty(), "temporary files were not cleaned up");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn png_rgba_from_abgr8888() {
    let dir = temp_dir("abgr");
    let path = dir.join("out.png");
    let pixels = vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16];
    write_screenshot(&path, &frame(PixelFormat::Abgr8888, pixels)).unwrap();

    let (_, _, color, data) = decode(&path);
    assert_eq!(color, png::ColorType::Rgba);
    assert_eq!(
        data,
        vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
    );
    let _ = std::fs::remove_dir_all(&dir);
}
