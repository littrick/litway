//! 端到端音频探针（默认忽略，需要真实 server）。
//!
//! 连接已有的 litway-server，请求音频流，统计到达节奏、解码出的采样数
//! 和音量，用来区分“传输断续”“丢块”“静音”三类问题。
//!
//! ```text
//! # server 侧先播放测试音（例如 pw-play /tmp/tone.wav）
//! LITWAY_PROBE_ADDR=192.168.1.13:7878 LITWAY_PROBE_SECS=8 \
//!     cargo test -p litway-client --test audio_probe -- --ignored --nocapture
//! ```
//!
//! 环境变量：
//! - `LITWAY_PROBE_ADDR`：server 地址，默认 `127.0.0.1:7878`；
//! - `LITWAY_PROBE_SECS`：采样时长秒数，默认 8；
//! - `LITWAY_PROBE_OPUS`：`0` 时请求 raw PCM，默认请求 Opus；
//! - `LITWAY_PROBE_TONE`：`0` 时跳过“必须有声音”的断言。

use std::time::{Duration, Instant};

use litway_client::net::connect;
use litway_protocol::codec::{
    KIND_AUDIO, KIND_CONTROL, KIND_FRAME, MAX_FRAME_BYTES, decode_control, read_framed,
    split_audio, write_control,
};
use litway_protocol::{AudioCodec, ClientMsg, ServerMsg};
use tokio::time::timeout;

const AUDIO_FRAMES_PER_CHUNK: usize = 480;
/// 纯静音块的 RMS 上限（s16 幅度）。
const SILENCE_RMS: f64 = 8.0;
/// 有测试音时，整体 RMS 至少要达到这个值。
const TONE_RMS: f64 = 500.0;
/// 单块到达间隔超过它就算一次卡顿。
const MAX_GAP: Duration = Duration::from_millis(300);

struct ChunkStats {
    at: Instant,
    frames: usize,
    rms: f64,
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires a running litway server"]
async fn audio_stream_is_continuous() {
    let addr = std::env::var("LITWAY_PROBE_ADDR").unwrap_or_else(|_| "127.0.0.1:7878".into());
    let seconds: f64 = std::env::var("LITWAY_PROBE_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8.0);
    let want_opus = std::env::var("LITWAY_PROBE_OPUS")
        .map(|value| value != "0")
        .unwrap_or(true);
    let expect_tone = std::env::var("LITWAY_PROBE_TONE")
        .map(|value| value != "0")
        .unwrap_or(true);

    let mut stream = connect(&addr, None, litway_client::net::SessionRequest::default()).await.expect("connect to server");
    write_control(
        &mut stream,
        &ClientMsg::SetAudio {
            enabled: true,
            opus: want_opus,
        },
    )
    .await
    .expect("send SetAudio");

    let mut decoder = want_opus
        .then(litway_protocol::opus::OpusDecoder::new)
        .flatten();
    if want_opus && decoder.is_none() {
        panic!("LITWAY_PROBE_OPUS=1 但本机没有可用的 libopus");
    }

    let started = Instant::now();
    let deadline = started + Duration::from_secs_f64(seconds);
    let mut chunks: Vec<ChunkStats> = Vec::new();
    let mut frame_histogram: std::collections::BTreeMap<usize, usize> = Default::default();

    while Instant::now() < deadline {
        let framed = timeout(
            Duration::from_secs(3),
            read_framed(&mut stream, MAX_FRAME_BYTES),
        )
        .await
        .expect("no message for 3s")
        .expect("read framed");
        match framed.kind {
            KIND_AUDIO => {
                let (codec, data) = split_audio(&framed.body).expect("split audio");
                let (pcm, frames) = match codec {
                    AudioCodec::Opus => {
                        let decoder = decoder.as_mut().expect("opus decoder");
                        let pcm = decoder.decode(data).expect("opus decode");
                        let frames = pcm.len() / 2;
                        (pcm, frames)
                    }
                    AudioCodec::Raw => {
                        let pcm: Vec<i16> = data
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|bytes| i16::from_le_bytes(*bytes))
                            .collect();
                        let frames = pcm.len() / 2;
                        (pcm, frames)
                    }
                };
                frame_histogram
                    .entry(frames)
                    .and_modify(|count| *count += 1)
                    .or_insert(1);
                chunks.push(ChunkStats {
                    at: Instant::now(),
                    frames,
                    rms: rms(&pcm),
                });
            }
            KIND_CONTROL => {
                let _: ServerMsg = decode_control(&framed.body).expect("control");
            }
            KIND_FRAME => {}
            other => panic!("unexpected message kind {other}"),
        }
    }

    let elapsed = started.elapsed();
    // 前 10 块属于连接/采集启动阶段，不参与稳态统计（否则短测的
    // 解码采样数会平白少几个百分点）。
    let warmup = 10.min(chunks.len());
    let steady = &chunks[warmup..];
    assert!(!steady.is_empty(), "没有收到音频块");
    let steady_elapsed = {
        let first = steady.first().expect("steady first");
        let last = steady.last().expect("steady last");
        last.at.duration_since(first.at) + Duration::from_millis(10)
    };
    let mut gaps: Vec<Duration> = steady
        .windows(2)
        .map(|pair| pair[1].at.duration_since(pair[0].at))
        .collect();
    gaps.sort();
    let max_gap = gaps.last().copied().unwrap_or_default();
    let p95_gap = gaps.get(gaps.len() * 95 / 100).copied().unwrap_or_default();

    let total_frames: usize = steady.iter().map(|chunk| chunk.frames).sum();
    let expected_frames = (48_000.0 * steady_elapsed.as_secs_f64()) as usize;
    let decoded_ratio = total_frames as f64 / expected_frames as f64;
    let rate = steady.len() as f64 / steady_elapsed.as_secs_f64();
    let silent = steady
        .iter()
        .filter(|chunk| chunk.rms < SILENCE_RMS)
        .count();
    let silent_ratio = silent as f64 / steady.len().max(1) as f64;
    let overall_rms = (steady
        .iter()
        .map(|chunk| chunk.rms * chunk.rms)
        .sum::<f64>()
        / steady.len().max(1) as f64)
        .sqrt();

    println!("== audio probe ==");
    println!("address        : {addr}");
    println!(
        "codec          : {}",
        if want_opus { "opus" } else { "raw" }
    );
    println!("elapsed        : {:.3}s", elapsed.as_secs_f64());
    println!("chunks         : {}", chunks.len());
    println!("chunk rate     : {rate:.1}/s (expect ~100/s)");
    println!(
        "frames/chunk   : {:?} (expect {} mostly)",
        frame_histogram, AUDIO_FRAMES_PER_CHUNK
    );
    println!("decoded frames : {total_frames} ({decoded_ratio:.3} of steady window)");
    println!(
        "gaps           : p95={:.1}ms max={:.1}ms (limit {}ms)",
        p95_gap.as_secs_f64() * 1000.0,
        max_gap.as_secs_f64() * 1000.0,
        MAX_GAP.as_millis()
    );
    println!("overall rms    : {overall_rms:.1} (silence < {SILENCE_RMS})");
    println!(
        "silent chunks  : {silent}/{} ({:.1}%)",
        steady.len(),
        silent_ratio * 100.0
    );

    assert!(
        rate >= 90.0,
        "音频块速率 {rate:.1}/s 明显低于 100/s：传输断续"
    );
    assert!(
        max_gap <= MAX_GAP,
        "最大到达间隔 {:.0}ms 超过 {}ms：传输卡顿",
        max_gap.as_secs_f64() * 1000.0,
        MAX_GAP.as_millis()
    );
    assert!(
        (0.95..=1.05).contains(&decoded_ratio),
        "解码采样数 {decoded_ratio:.3} 倍于墙钟时间：丢块或重复"
    );
    if expect_tone {
        assert!(
            overall_rms >= TONE_RMS,
            "整体 RMS {overall_rms:.1} 低于 {TONE_RMS}：没有收到有效音频"
        );
        assert!(
            silent_ratio < 0.3,
            "静音块比例 {:.1}% 过高：音频断续",
            silent_ratio * 100.0
        );
    }
}

fn rms(pcm: &[i16]) -> f64 {
    if pcm.is_empty() {
        return 0.0;
    }
    let sum: f64 = pcm
        .iter()
        .map(|sample| {
            let value = *sample as f64 / i16::MAX as f64;
            value * value
        })
        .sum();
    (sum / pcm.len() as f64).sqrt() * i16::MAX as f64
}
