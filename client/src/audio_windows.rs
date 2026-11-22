//! Windows WASAPI 播放（cpal）。
//!
//! 输入是 server 推来的 s16le 48kHz stereo PCM（Opus 不可用时为 raw），
//! 转成 f32 后放入抖动缓冲，由 cpal 输出回调消费。
//!
//! 先预缓冲约 120ms 再开始播放，避免网络/调度抖动造成一卡一卡；
//! 缓冲超过 1 秒时裁到 240ms，控制端到端延迟。

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::mpsc;

const QUEUE_LEN: usize = 8;
/// 预缓冲 120ms：48k * 0.12s * 2ch。
const PREBUFFER_SAMPLES: usize = 48_000 * 120 / 1000 * 2;
/// 最多缓存 1 秒。
const MAX_SAMPLES: usize = 48_000 * 2 * 2;
/// 超过上限时裁到 240ms。
const TRIM_SAMPLES: usize = 48_000 * 240 / 1000 * 2;

struct AudioQueue {
    samples: Mutex<VecDeque<f32>>,
    playing: AtomicBool,
    underruns: AtomicU64,
}

impl AudioQueue {
    fn new() -> Self {
        Self {
            samples: Mutex::new(VecDeque::with_capacity(MAX_SAMPLES)),
            playing: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
        }
    }

    fn push(&self, values: impl Iterator<Item = f32>) {
        let mut queue = self.samples.lock().expect("audio queue poisoned");
        queue.extend(values);
        if !self.playing.load(Ordering::Acquire) && queue.len() >= PREBUFFER_SAMPLES {
            self.playing.store(true, Ordering::Release);
            tracing::info!(buffered_samples = queue.len(), "audio prebuffer ready");
        }
        if queue.len() > MAX_SAMPLES {
            let drop = queue.len() - TRIM_SAMPLES;
            queue.drain(..drop);
        }
    }

    fn pop_frame(&self) -> Option<(f32, f32)> {
        if !self.playing.load(Ordering::Acquire) {
            return None;
        }
        let mut queue = self.samples.lock().expect("audio queue poisoned");
        if queue.len() < 2 {
            drop(queue);
            self.playing.store(false, Ordering::Release);
            let count = self.underruns.fetch_add(1, Ordering::Relaxed) + 1;
            if count == 1 || count.is_multiple_of(50) {
                tracing::warn!(underruns = count, "WASAPI audio underrun");
            }
            return None;
        }
        Some((
            queue.pop_front().unwrap_or(0.0),
            queue.pop_front().unwrap_or(0.0),
        ))
    }
}

pub async fn spawn_player() -> Option<mpsc::Sender<Vec<u8>>> {
    let queue = Arc::new(AudioQueue::new());
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<bool>();
    let stream_queue = queue.clone();

    std::thread::spawn(move || match build_stream(stream_queue) {
        Ok(_stream) => {
            let _ = ready_tx.send(true);
            // cpal 的 Stream 必须在该线程上保持存活。
            loop {
                std::thread::sleep(Duration::from_secs(1));
            }
        }
        Err(error) => {
            tracing::warn!(%error, "failed to start WASAPI audio output");
            let _ = ready_tx.send(false);
        }
    });

    let ready = tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or(false)
    })
    .await
    .ok()?;
    if !ready {
        return None;
    }

    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(QUEUE_LEN);
    tokio::spawn(async move {
        while let Some(bytes) = rx.recv().await {
            let mut samples = Vec::with_capacity(bytes.len() / 2);
            for sample in bytes.chunks_exact(2) {
                samples.push(i16::from_le_bytes([sample[0], sample[1]]) as f32 / 32768.0);
            }
            queue.push(samples.into_iter());
        }
    });
    tracing::info!("audio player started program=cpal-wasapi");
    Some(tx)
}

fn build_stream(queue: Arc<AudioQueue>) -> Result<cpal::Stream, Box<dyn std::error::Error>> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or("no default Windows audio output device")?;
    let (config, sample_format) = choose_config(&device)?;
    let channels = config.channels as usize;

    let err_fn = |error| tracing::warn!(%error, "WASAPI stream error");
    let stream = match sample_format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            &config,
            move |data: &mut [f32], _| fill_f32(data, channels, &queue),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::I16 => device.build_output_stream(
            &config,
            move |data: &mut [i16], _| fill_i16(data, channels, &queue),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U16 => device.build_output_stream(
            &config,
            move |data: &mut [u16], _| fill_u16(data, channels, &queue),
            err_fn,
            None,
        )?,
        cpal::SampleFormat::U8 => device.build_output_stream(
            &config,
            move |data: &mut [u8], _| fill_u8(data, channels, &queue),
            err_fn,
            None,
        )?,
        other => return Err(format!("unsupported WASAPI sample format {other:?}").into()),
    };
    tracing::info!(
        device = %device.name().unwrap_or_else(|_| "unknown".into()),
        rate = config.sample_rate.0,
        channels = config.channels,
        format = ?sample_format,
        "WASAPI output config"
    );
    stream.play()?;
    Ok(stream)
}

fn choose_config(
    device: &cpal::Device,
) -> Result<(cpal::StreamConfig, cpal::SampleFormat), Box<dyn std::error::Error>> {
    if let Ok(configs) = device.supported_output_configs() {
        for config in configs {
            if config.channels() == 2
                && config.min_sample_rate().0 <= 48_000
                && config.max_sample_rate().0 >= 48_000
                && is_supported_format(config.sample_format())
            {
                let chosen = config.with_sample_rate(cpal::SampleRate(48_000));
                let format = chosen.sample_format();
                return Ok((chosen.config(), format));
            }
        }
    }
    let default = device.default_output_config()?;
    if !is_supported_format(default.sample_format()) {
        return Err(format!(
            "default WASAPI format {:?} is not supported",
            default.sample_format()
        )
        .into());
    }
    if default.sample_rate().0 != 48_000 {
        tracing::warn!(
            rate = default.sample_rate().0,
            "default WASAPI rate is not 48000; audio pitch may be wrong"
        );
    }
    Ok((default.config(), default.sample_format()))
}

fn is_supported_format(format: cpal::SampleFormat) -> bool {
    matches!(
        format,
        cpal::SampleFormat::F32
            | cpal::SampleFormat::I16
            | cpal::SampleFormat::U16
            | cpal::SampleFormat::U8
    )
}

fn frame_values(queue: &AudioQueue, frame: &mut [f32]) {
    let (left, right) = queue.pop_frame().unwrap_or((0.0, 0.0));
    match frame.len() {
        0 => {}
        1 => frame[0] = (left + right) * 0.5,
        _ => {
            frame[0] = left;
            frame[1] = right;
            frame[2..].fill(0.0);
        }
    }
}

fn fill_f32(data: &mut [f32], channels: usize, queue: &AudioQueue) {
    for frame in data.chunks_mut(channels.max(1)) {
        frame_values(queue, frame);
    }
}

fn fill_i16(data: &mut [i16], channels: usize, queue: &AudioQueue) {
    for frame in data.chunks_mut(channels.max(1)) {
        let (left, right) = queue.pop_frame().unwrap_or((0.0, 0.0));
        for (index, out) in frame.iter_mut().enumerate() {
            let value = match index {
                0 => left,
                1 => right,
                _ => 0.0,
            };
            *out = (value.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        }
    }
}

fn fill_u16(data: &mut [u16], channels: usize, queue: &AudioQueue) {
    for frame in data.chunks_mut(channels.max(1)) {
        let (left, right) = queue.pop_frame().unwrap_or((0.0, 0.0));
        for (index, out) in frame.iter_mut().enumerate() {
            let value = match index {
                0 => left,
                1 => right,
                _ => 0.0,
            };
            let sample = (value.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
            *out = (sample as i32 + 32768) as u16;
        }
    }
}

fn fill_u8(data: &mut [u8], channels: usize, queue: &AudioQueue) {
    for frame in data.chunks_mut(channels.max(1)) {
        let (left, right) = queue.pop_frame().unwrap_or((0.0, 0.0));
        for (index, out) in frame.iter_mut().enumerate() {
            let value = match index {
                0 => left,
                1 => right,
                _ => 0.0,
            };
            *out = ((value.clamp(-1.0, 1.0) * 0.5 + 0.5) * u8::MAX as f32) as u8;
        }
    }
}
