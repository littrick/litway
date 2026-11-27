//! Windows WASAPI 播放（cpal）。
//!
//! 输入是 server 推来的 s16le 48kHz stereo PCM（Opus 不可用时为 raw），
//! 转成 f32 后放入抖动缓冲，由 cpal 输出回调消费。

use std::sync::Arc;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::mpsc;

use crate::audio::AudioCommand;
use crate::audio_buffer::AudioBuffer;

const QUEUE_LEN: usize = 8;

pub async fn spawn_player() -> Option<mpsc::Sender<AudioCommand>> {
    let queue = Arc::new(AudioBuffer::new());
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

    let (tx, mut rx) = mpsc::channel::<AudioCommand>(QUEUE_LEN);
    let push_queue = queue.clone();
    tokio::spawn(async move {
        while let Some(command) = rx.recv().await {
            match command {
                AudioCommand::Pcm(bytes) => {
                    let mut samples = Vec::with_capacity(bytes.len() / 2);
                    for sample in bytes.as_chunks::<2>().0 {
                        samples.push(i16::from_le_bytes(*sample) as f32 / 32768.0);
                    }
                    push_queue.push(samples);
                }
                AudioCommand::Active(active) => push_queue.set_silent(!active),
            }
        }
    });
    let stats_queue = queue.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(2));
        let mut last_pushed = 0u64;
        let mut last_popped = 0u64;
        loop {
            ticker.tick().await;
            let pushed = stats_queue.pushed_frames();
            let popped = stats_queue.popped_frames();
            tracing::debug!(
                pushed_fps = (pushed - last_pushed) / 2,
                popped_fps = (popped - last_popped) / 2,
                depth = stats_queue.depth(),
                target_ms = stats_queue.target_ms(),
                playing = stats_queue.playing(),
                silent = stats_queue.silent(),
                underruns = stats_queue.underruns(),
                "WASAPI audio stats"
            );
            last_pushed = pushed;
            last_popped = popped;
        }
    });
    tracing::info!("audio player started program=cpal-wasapi");
    Some(tx)
}

fn build_stream(queue: Arc<AudioBuffer>) -> Result<cpal::Stream, Box<dyn std::error::Error>> {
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

fn frame_values(queue: &AudioBuffer, frame: &mut [f32]) {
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

fn fill_f32(data: &mut [f32], channels: usize, queue: &AudioBuffer) {
    for frame in data.chunks_mut(channels.max(1)) {
        frame_values(queue, frame);
    }
}

fn fill_i16(data: &mut [i16], channels: usize, queue: &AudioBuffer) {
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

fn fill_u16(data: &mut [u16], channels: usize, queue: &AudioBuffer) {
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

fn fill_u8(data: &mut [u8], channels: usize, queue: &AudioBuffer) {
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
