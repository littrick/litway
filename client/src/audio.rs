//! 接收 server 推送的 PCM，用本地播放器播放。
//!
//! 音频格式固定为 s16le、48kHz、双声道；优先使用 pw-play，其次
//! paplay/pacat，最后 aplay。找不到播放器时静默禁用音频，不影响画面。

#[cfg(not(windows))]
use std::process::Stdio;

#[cfg(not(windows))]
use tokio::io::AsyncWriteExt;
#[cfg(not(windows))]
use tokio::process::Command;
use tokio::sync::mpsc;

#[cfg(not(windows))]
use litway_protocol::codec::{AUDIO_CHANNELS, AUDIO_SAMPLE_RATE};

#[cfg(not(windows))]
const AUDIO_QUEUE: usize = 8;

#[cfg(not(windows))]
const PLAYERS: &[(&str, &[&str])] = &[
    (
        "pw-play",
        &["--format=s16", "--rate=48000", "--channels=2", "-"],
    ),
    (
        "paplay",
        &["--raw", "--format=s16le", "--rate=48000", "--channels=2"],
    ),
    (
        "aplay",
        &["-q", "-t", "raw", "-f", "S16_LE", "-r", "48000", "-c", "2"],
    ),
];

/// client 是否能解码 Opus；没有 libopus 时请求 server 发 raw PCM。
pub fn opus_available() -> bool {
    litway_protocol::opus::OpusDecoder::new().is_some()
}

/// 启动本地播放器；返回音频块发送端。没有可用播放器时返回 None。
#[cfg(not(windows))]
pub async fn spawn_player() -> Option<mpsc::Sender<Vec<u8>>> {
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(AUDIO_QUEUE);

    for (program, args) in PLAYERS {
        let mut command = Command::new(program);
        command
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                tracing::debug!(program, %error, "failed to start audio player");
                continue;
            }
        };
        tracing::info!(
            program,
            rate = AUDIO_SAMPLE_RATE,
            channels = AUDIO_CHANNELS,
            "audio player started"
        );
        tokio::spawn(async move {
            let mut child = child;
            let Some(mut stdin) = child.stdin.take() else {
                return;
            };
            while let Some(data) = rx.recv().await {
                if stdin.write_all(&data).await.is_err() {
                    break;
                }
            }
            let _ = child.kill().await;
        });
        return Some(tx);
    }

    tracing::warn!("no local audio player found (pw-play/paplay/aplay)");
    None
}

/// Windows 使用 cpal/WASAPI 播放。
#[cfg(windows)]
pub async fn spawn_player() -> Option<mpsc::Sender<Vec<u8>>> {
    crate::audio_windows::spawn_player().await
}
