//! VA-API H.264 硬件编码后端。
//!
//! VA-API 的 libva 对象包含 `Rc`，不能跨线程移动；这里每个窗口起一个
//! 专属编码线程，主路径只通过 channel 发送 NV12 和等待结果。
//!
//! H.264 编码要求 16 对齐；不足的部分补黑边，`EncodedPacket` 仍报告
//! 原始（偶数）尺寸，client 解码后按 FrameMeta 裁掉补边。

use std::sync::mpsc;
use std::thread;

use vacc_core::encoder::Encoder as _;
use vacc_core::encoder::{EncoderConfig as VaccConfig, InputFrame};
use vacc_vaapi_encode::{VaapiEncoder as VaccVaapiEncoder, VaapiEncoderDevice};

use crate::convert::{even_dimensions, frame_to_nv12_padded_into};
use crate::{Backend, EncodeFrame, EncodedPacket, EncoderConfig, VideoEncoder};

/// 每 `INTRA_PERIOD` 帧插入 IDR；与 OpenH264 后端保持一致。
const INTRA_PERIOD: u32 = 120;
/// vacc VA-API 后端只支持 CQP；先固定 QP，后续可扩展码率控制。
const QP: u8 = 26;

pub(crate) struct VaapiEncoder {
    tx: mpsc::Sender<Job>,
    width: u32,
    height: u32,
    padded: (u32, u32),
    /// 复用的 padded NV12 buffer，避免每帧分配/缺页。
    buffers: Vec<(Vec<u8>, Vec<u8>)>,
    failed: bool,
}

/// 编码结果 + 归还的 y/uv buffer。
type EncodeReply = (Result<Option<EncodedPacket>, String>, Vec<u8>, Vec<u8>);

struct Job {
    y: Vec<u8>,
    uv: Vec<u8>,
    padded: (u32, u32),
    /// 编码完成后把 y/uv 一起还回来，供下一帧复用。
    reply: mpsc::SyncSender<EncodeReply>,
}

/// auto 探测：打开 VA display 并检查 H.264 Main slice encode。
pub(crate) fn available() -> bool {
    match VaapiEncoderDevice::new() {
        Ok(device) => device.supports_h264_encode(),
        Err(error) => {
            tracing::warn!(%error, "VA-API unavailable");
            false
        }
    }
}

impl VaapiEncoder {
    pub(crate) fn new(config: EncoderConfig) -> Option<Self> {
        let width = config.width;
        let height = config.height;
        // 必须和 encode() 使用同一套 even→padded 尺寸：奇数窗口
        // （例如 3888x2177）如果这里直接从原始尺寸补 16，会和提交的
        // 3888x2176 不匹配，VA-API 报 invalid state 后整条链路回退软编。
        let (even_width, even_height) = even_dimensions(width, height);
        let (padded_width, padded_height) = padded_dimensions(even_width, even_height);
        if padded_width == 0 || padded_height == 0 {
            return None;
        }
        let fps = i64::from(config.fps.max(1));
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::channel::<Job>();

        let spawned = thread::Builder::new()
            .name(format!("litway-vaapi-{width}x{height}"))
            .spawn(move || {
                let vacc_config = VaccConfig {
                    width: padded_width,
                    height: padded_height,
                    fps_num: fps as u32,
                    fps_den: 1,
                    qp: QP,
                    intra_period: INTRA_PERIOD,
                    max_ref_frames: 1,
                    ..Default::default()
                };
                let mut encoder = match make_encoder(&vacc_config) {
                    Ok(encoder) => {
                        let _ = ready_tx.send(true);
                        encoder
                    }
                    Err(error) => {
                        tracing::warn!(%error, width, height, "failed to create VA-API encoder");
                        let _ = ready_tx.send(false);
                        return;
                    }
                };
                let mut pts = 0i64;
                while let Ok(job) = rx.recv() {
                    let Job {
                        y,
                        uv,
                        padded,
                        reply,
                    } = job;
                    let frame = InputFrame::packed(padded.0, padded.1, &y, &uv);
                    let mut result = encoder.encode(&frame, pts);
                    if let Err(error) = &result {
                        // iHD 在连续编码约 110 帧后会偶发 internal encoding
                        // error；重建 session 后从 IDR 继续，避免整条链路
                        // 回退到软件编码。
                        tracing::warn!(%error, "VA-API encode failed; recreating encoder");
                        match make_encoder(&vacc_config) {
                            Ok(fresh) => {
                                encoder = fresh;
                                result = encoder.encode(&frame, pts);
                            }
                            Err(error) => {
                                let _ = reply.send((Err(error), y, uv));
                                continue;
                            }
                        }
                    }
                    let result = result
                        .map(|aus| {
                            aus.into_iter().next().map(|au| EncodedPacket {
                                width,
                                height,
                                data: au.data,
                                keyframe: au.is_idr,
                                prepare_us: 0,
                                submit_us: 0,
                            })
                        })
                        .map_err(|error| error.to_string());
                    let _ = reply.send((result, y, uv));
                    pts += 1_000_000_000 / fps;
                }
            });

        if let Err(error) = spawned {
            tracing::warn!(%error, "failed to spawn VA-API encoder thread");
            return None;
        }
        match ready_rx.recv() {
            Ok(true) => {
                tracing::info!(backend = "vaapi", width, height, "video encoder ready");
                let y_len = (padded_width * padded_height) as usize;
                let uv_len = y_len / 2;
                Some(Self {
                    tx,
                    width,
                    height,
                    padded: (padded_width, padded_height),
                    buffers: vec![(vec![0u8; y_len], vec![0u8; uv_len])],
                    failed: false,
                })
            }
            _ => None,
        }
    }
}

impl VideoEncoder for VaapiEncoder {
    fn backend(&self) -> Backend {
        Backend::Vaapi
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn healthy(&self) -> bool {
        !self.failed
    }

    fn encode(&mut self, frame: EncodeFrame<'_>) -> Option<EncodedPacket> {
        if self.failed || (frame.width, frame.height) != (self.width, self.height) {
            return None;
        }
        let prepare_started = std::time::Instant::now();
        let (width, height) = even_dimensions(frame.width, frame.height);
        if width == 0 || height == 0 {
            return None;
        }
        let (padded_width, padded_height) = self.padded;
        let (mut y, mut uv) = self
            .buffers
            .pop()
            .unwrap_or_else(|| {
                let y_len = (padded_width * padded_height) as usize;
                (vec![0u8; y_len], vec![0u8; y_len / 2])
            });
        {
            let span = tracing::trace_span!(
                target: "litway.trace",
                "server_convert",
                backend = "vaapi",
                window = frame.window,
                serial = frame.serial,
                width = frame.width,
                height = frame.height
            );
            let _guard = span.enter();
            if !frame_to_nv12_padded_into(
                frame.pixels,
                frame.format,
                frame.width,
                frame.height,
                width,
                height,
                padded_width,
                padded_height,
                &mut y,
                &mut uv,
            ) {
                tracing::warn!(
                    width = frame.width,
                    height = frame.height,
                    ?frame.format,
                    pixels = frame.pixels.len(),
                    "invalid VA-API h264 input"
                );
                self.buffers.push((y, uv));
                return None;
            }
        }
        let prepare_us = prepare_started.elapsed().as_micros() as u64;
        let submit_started = std::time::Instant::now();
        let span = tracing::trace_span!(
            target: "litway.trace",
            "server_encode",
            backend = "vaapi",
            window = frame.window,
            serial = frame.serial,
            width,
            height
        );
        let _guard = span.enter();

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let job = Job {
            y,
            uv,
            padded: (padded_width, padded_height),
            reply: reply_tx,
        };
        if let Err(error) = self.tx.send(job) {
            let Job { y, uv, .. } = error.0;
            self.buffers.push((y, uv));
            tracing::warn!("VA-API encoder thread stopped");
            self.failed = true;
            return None;
        }
        match reply_rx.recv() {
            Ok((Ok(Some(mut packet)), y, uv)) => {
                self.buffers.push((y, uv));
                packet.prepare_us = prepare_us;
                packet.submit_us = submit_started.elapsed().as_micros() as u64;
                Some(packet)
            }
            Ok((Ok(None), y, uv)) => {
                self.buffers.push((y, uv));
                None
            }
            Ok((Err(error), y, uv)) => {
                self.buffers.push((y, uv));
                tracing::warn!(%error, "VA-API encode failed");
                self.failed = true;
                None
            }
            Err(_) => {
                tracing::warn!("VA-API encoder thread exited");
                self.failed = true;
                None
            }
        }
    }
}

fn make_encoder(config: &VaccConfig) -> Result<VaccVaapiEncoder, String> {
    VaccVaapiEncoder::new(config).map_err(|error| error.to_string())
}

fn padded_dimensions(width: u32, height: u32) -> (u32, u32) {
    (width.div_ceil(16) * 16, height.div_ceil(16) * 16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BackendChoice, new_encoder};

    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn creates_encoder_on_supported_device() {
        let encoder = new_encoder(EncoderConfig::new(
            320,
            240,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        assert_eq!(encoder.backend(), Backend::Vaapi);
    }

    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn encodes_decodable_h264() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let (width, height) = (320u32, 240u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        assert_eq!(encoder.backend(), Backend::Vaapi);

        let mut decoder = Decoder::new().expect("openh264 decoder");
        let mut decoded = 0;
        for n in 0..3u32 {
            let pixels = test_pixels(width, height, n);
            let packet = encoder
                .encode(EncodeFrame {
                    width,
                    height,
                    pixels: &pixels,
                    format: litway_protocol::PixelFormat::Argb8888,
                    window: 0,
                    serial: 0,
                })
                .expect("packet");
            assert_eq!((packet.width, packet.height), (width, height));
            assert!(packet.data.starts_with(&[0, 0, 1]));
            if let Some(frame) = decoder.decode(&packet.data).expect("decode") {
                assert_eq!(frame.dimensions(), (width as usize, height as usize));
                decoded += 1;
            }
        }
        assert!(decoded > 0, "no packet decoded");
    }

    /// 1080p 不是 16 对齐；编码器补到 1088，码流解码为 1088，
    /// 但发送尺寸仍是 1080，由 client 裁剪。
    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn pads_unaligned_dimensions() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let (width, height) = (318u32, 238u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        let pixels = test_pixels(width, height, 0);
        let packet = encoder
            .encode(EncodeFrame {
                width,
                height,
                pixels: &pixels,
                format: litway_protocol::PixelFormat::Argb8888,
                window: 0,
                serial: 0,
            })
            .expect("packet");
        assert_eq!((packet.width, packet.height), (width, height));
        let mut decoder = Decoder::new().expect("openh264 decoder");
        let frame = decoder
            .decode(&packet.data)
            .expect("decode")
            .expect("decoded frame");
        assert_eq!(frame.dimensions(), (320, 240), "padded decode size");
    }

    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn recovers_from_long_run_driver_error() {
        let (width, height) = (320u32, 240u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        let mut packets = 0;
        let mut keyframes = 0;
        for n in 0..250u32 {
            let pixels = test_pixels(width, height, n);
            if let Some(packet) = encoder.encode(EncodeFrame {
                width,
                height,
                pixels: &pixels,
                format: litway_protocol::PixelFormat::Argb8888,
                window: 0,
                serial: 0,
            }) {
                packets += 1;
                keyframes += u32::from(packet.keyframe);
            }
        }
        assert!(packets >= 240, "only {packets} packets");
        assert!(
            keyframes >= 2,
            "expected initial + recovery IDR, got {keyframes}"
        );
    }

    /// 奇数窗口会被裁到偶数再补 16；encoder 和提交尺寸必须一致。
    #[test]
    #[ignore = "需要 VA-API H.264 编码设备"]
    fn handles_odd_dimensions_without_fallback() {
        use openh264::decoder::Decoder;
        use openh264::formats::YUVSource;

        let (width, height) = (319u32, 239u32);
        let mut encoder = new_encoder(EncoderConfig::new(
            width,
            height,
            30,
            2_000_000,
            BackendChoice::Vaapi,
        ))
        .expect("encoder");
        assert_eq!(encoder.backend(), Backend::Vaapi);
        let pixels = test_pixels(width, height, 0);
        let packet = encoder
            .encode(EncodeFrame {
                width,
                height,
                pixels: &pixels,
                format: litway_protocol::PixelFormat::Argb8888,
                window: 1,
                serial: 0,
            })
            .expect("packet");
        // 对外仍报告原始尺寸；client 解码后裁剪补边。
        assert_eq!((packet.width, packet.height), (319, 239));
        let mut decoder = Decoder::new().expect("openh264 decoder");
        let frame = decoder
            .decode(&packet.data)
            .expect("decode")
            .expect("decoded frame");
        assert_eq!(frame.dimensions(), (320, 240));
    }

    fn test_pixels(width: u32, height: u32, n: u32) -> Vec<u8> {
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
        pixels
    }
}
