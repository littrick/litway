//! Length-delimited framing for the litway TCP channel.
//!
//! ```text
//! +------------------+----------+----------------------------+
//! | total_len: u32   | kind: u8 | body: [u8; total_len - 1]  |
//! +------------------+----------+----------------------------+
//! ```
//!
//! `total_len` is big-endian and includes the `kind` byte. Control messages
//! are postcard-encoded in the body; frame messages put postcard metadata
//! first and raw pixels afterwards.

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{AudioCodec, FrameMeta};

pub const KIND_CONTROL: u8 = 0;
pub const KIND_FRAME: u8 = 1;
/// stdio 字节流：body = `[stream: u8][data...]`。
pub const KIND_STDIO: u8 = 2;
/// 音频 PCM：body = raw s16le 48kHz stereo。
pub const KIND_AUDIO: u8 = 3;

/// client → server：APP 的 stdin。
pub const STDIO_STDIN: u8 = 0;
/// server → client：APP 的 stdout。
pub const STDIO_STDOUT: u8 = 1;
/// server → client：APP 的 stderr。
pub const STDIO_STDERR: u8 = 2;

/// 单条 stdio 消息的最大数据量，避免一次分配过大。
pub const MAX_STDIO_CHUNK: usize = 64 * 1024;

/// 单条音频消息上限（约 0.3 秒 s16le 立体声 48kHz）。
pub const MAX_AUDIO_CHUNK: usize = 64 * 1024;

/// 音频格式：s16le、48kHz、双声道。
pub const AUDIO_SAMPLE_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u8 = 2;
/// 10ms 一块，便于低延迟传输。
pub const AUDIO_CHUNK_BYTES: usize =
    (AUDIO_SAMPLE_RATE as usize / 100) * AUDIO_CHANNELS as usize * 2;

/// Upper bound for a single framed message.
///
/// 与 server 的 256 MiB shm pool 上限对齐；8K RGBA（约 127 MiB）可传输，
/// 更大的帧在 `validate_frame_meta` 阶段返回错误，而不是写到一半断开连接。
pub const MAX_FRAME_BYTES: usize = 256 * 1024 * 1024;
/// 给 postcard 元数据和 framing 预留的空间。
const FRAME_HEADER_SLACK: usize = 4096;
/// Maximum accepted frame width/height.
pub const MAX_DIMENSION: u32 = 16384;

#[derive(Debug, thiserror::Error)]
pub enum CodecError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("postcard error: {0}")]
    Postcard(#[from] postcard::Error),
    #[error("empty message")]
    EmptyMessage,
    #[error("message too large: {len} > {max}")]
    MessageTooLarge { len: usize, max: usize },
    #[error("trailing bytes after control message: {0}")]
    TrailingBytes(usize),
    #[error("invalid frame dimensions: {width}x{height}")]
    BadDimensions { width: u32, height: u32 },
    #[error("invalid stdio stream: {0}")]
    BadStdioStream(u8),
    #[error("invalid audio codec: {0}")]
    BadAudioCodec(u8),
    #[error("pixel length mismatch: declared={declared}, expected={expected}, actual={actual}")]
    PixelLenMismatch {
        declared: u32,
        expected: u64,
        actual: usize,
    },
    #[error("frame too large: pixel_len={pixel_len}, max_frame={max}")]
    FrameTooLarge { pixel_len: u64, max: usize },
    #[error("message length does not fit u32: {0}")]
    LengthOverflow(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Framed {
    pub kind: u8,
    pub body: Vec<u8>,
}

/// Read one framed message. `max_total_len` includes the `kind` byte.
pub async fn read_framed<R>(reader: &mut R, max_total_len: usize) -> Result<Framed, CodecError>
where
    R: AsyncRead + Unpin,
{
    // 一次读满 5 字节头（total_len BE + kind），避免两次小 read 系统调用。
    let mut head = [0u8; 5];
    reader.read_exact(&mut head).await?;
    let total_len = u32::from_be_bytes(head[..4].try_into().expect("4 bytes")) as usize;
    if total_len == 0 {
        return Err(CodecError::EmptyMessage);
    }
    if total_len > max_total_len {
        return Err(CodecError::MessageTooLarge {
            len: total_len,
            max: max_total_len,
        });
    }

    let kind = head[4];
    let mut body = vec![0u8; total_len - 1];
    reader.read_exact(&mut body).await?;
    Ok(Framed { kind, body })
}

/// Write one framed message without copying the payload into an intermediate
/// buffer.
pub async fn write_framed<W>(
    writer: &mut W,
    kind: u8,
    meta: &[u8],
    payload: &[u8],
) -> Result<(), CodecError>
where
    W: AsyncWrite + Unpin,
{
    let total_len = 1usize
        .checked_add(meta.len())
        .and_then(|n| n.checked_add(payload.len()))
        .ok_or(CodecError::LengthOverflow(usize::MAX))?;

    if total_len > MAX_FRAME_BYTES {
        return Err(CodecError::MessageTooLarge {
            len: total_len,
            max: MAX_FRAME_BYTES,
        });
    }

    let total_len = u32::try_from(total_len).map_err(|_| CodecError::LengthOverflow(total_len))?;

    // 头部 5 字节与较小的 meta 合并成一次写；帧消息的 meta 只有几十字节，
    // 常见的“帧”和短控制消息因此从 4 次写降到 2 次。
    if meta.len() <= 59 {
        let mut head = [0u8; 64];
        head[..4].copy_from_slice(&total_len.to_be_bytes());
        head[4] = kind;
        head[5..5 + meta.len()].copy_from_slice(meta);
        writer.write_all(&head[..5 + meta.len()]).await?;
        writer.write_all(payload).await?;
    } else {
        let mut head = [0u8; 5];
        head[..4].copy_from_slice(&total_len.to_be_bytes());
        head[4] = kind;
        writer.write_all(&head).await?;
        writer.write_all(meta).await?;
        writer.write_all(payload).await?;
    }
    Ok(())
}

pub async fn write_control<W, T>(writer: &mut W, msg: &T) -> Result<(), CodecError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let body = postcard::to_stdvec(msg)?;
    write_framed(writer, KIND_CONTROL, &body, &[]).await
}

pub fn decode_control<T>(body: &[u8]) -> Result<T, CodecError>
where
    T: DeserializeOwned,
{
    let (msg, rest) = postcard::take_from_bytes::<T>(body)?;
    if !rest.is_empty() {
        return Err(CodecError::TrailingBytes(rest.len()));
    }
    Ok(msg)
}

/// 写一条 stdio 消息；`data` 为空表示 stdin EOF（仅 stdin 方向有效）。
pub async fn write_stdio<W>(writer: &mut W, stream: u8, data: &[u8]) -> Result<(), CodecError>
where
    W: AsyncWrite + Unpin,
{
    if stream > STDIO_STDERR {
        return Err(CodecError::BadStdioStream(stream));
    }
    if data.len() > MAX_STDIO_CHUNK {
        return Err(CodecError::MessageTooLarge {
            len: 1 + data.len(),
            max: 1 + MAX_STDIO_CHUNK,
        });
    }
    write_framed(writer, KIND_STDIO, &[stream], data).await
}

/// 写一块 PCM 音频。
pub async fn write_audio<W>(
    writer: &mut W,
    codec: AudioCodec,
    data: &[u8],
) -> Result<(), CodecError>
where
    W: AsyncWrite + Unpin,
{
    if data.is_empty() {
        return Ok(());
    }
    if data.len() > MAX_AUDIO_CHUNK {
        return Err(CodecError::MessageTooLarge {
            len: data.len(),
            max: MAX_AUDIO_CHUNK,
        });
    }
    write_framed(writer, KIND_AUDIO, &[codec as u8], data).await
}

/// 拆出 audio codec 与负载。
pub fn split_audio(body: &[u8]) -> Result<(AudioCodec, &[u8]), CodecError> {
    let Some((&codec, data)) = body.split_first() else {
        return Err(CodecError::EmptyMessage);
    };
    let codec = match codec {
        0 => AudioCodec::Raw,
        1 => AudioCodec::Opus,
        other => return Err(CodecError::BadAudioCodec(other)),
    };
    if data.len() > MAX_AUDIO_CHUNK {
        return Err(CodecError::MessageTooLarge {
            len: body.len(),
            max: 1 + MAX_AUDIO_CHUNK,
        });
    }
    Ok((codec, data))
}

/// 拆出 `kind=2` body 的 stream 与数据。
pub fn split_stdio(body: &[u8]) -> Result<(u8, &[u8]), CodecError> {
    let Some((&stream, data)) = body.split_first() else {
        return Err(CodecError::EmptyMessage);
    };
    if stream > STDIO_STDERR {
        return Err(CodecError::BadStdioStream(stream));
    }
    if data.len() > MAX_STDIO_CHUNK {
        return Err(CodecError::MessageTooLarge {
            len: body.len(),
            max: 1 + MAX_STDIO_CHUNK,
        });
    }
    Ok((stream, data))
}

/// Validate dimensions/format and return the expected pixel byte length.
pub fn validate_frame_meta(meta: &FrameMeta) -> Result<u64, CodecError> {
    if meta.width == 0
        || meta.height == 0
        || meta.width > MAX_DIMENSION
        || meta.height > MAX_DIMENSION
    {
        return Err(CodecError::BadDimensions {
            width: meta.width,
            height: meta.height,
        });
    }

    if meta.codec == super::FrameCodec::H264 {
        let len = meta.pixel_len as u64;
        if len > 0 && len <= (MAX_FRAME_BYTES - FRAME_HEADER_SLACK) as u64 {
            return Ok(len);
        }
        return Err(CodecError::FrameTooLarge {
            pixel_len: len,
            max: MAX_FRAME_BYTES,
        });
    }

    let expected = (meta.width as u64)
        .checked_mul(meta.height as u64)
        .and_then(|n| n.checked_mul(meta.format.bytes_per_pixel() as u64))
        .ok_or(CodecError::BadDimensions {
            width: meta.width,
            height: meta.height,
        })?;

    if expected > u32::MAX as u64 || meta.pixel_len as u64 != expected {
        return Err(CodecError::PixelLenMismatch {
            declared: meta.pixel_len,
            expected,
            actual: meta.pixel_len as usize,
        });
    }

    if expected > (MAX_FRAME_BYTES - FRAME_HEADER_SLACK) as u64 {
        return Err(CodecError::FrameTooLarge {
            pixel_len: expected,
            max: MAX_FRAME_BYTES,
        });
    }

    Ok(expected)
}

pub async fn write_frame<W>(
    writer: &mut W,
    meta: &FrameMeta,
    pixels: &[u8],
) -> Result<(), CodecError>
where
    W: AsyncWrite + Unpin,
{
    let expected = validate_frame_meta(meta)?;
    if pixels.len() as u64 != expected {
        return Err(CodecError::PixelLenMismatch {
            declared: meta.pixel_len,
            expected,
            actual: pixels.len(),
        });
    }

    // FrameMeta 是固定的小结构，用栈缓冲序列化，避免每帧一次 Vec 分配。
    let mut meta_buf = [0u8; 128];
    let meta_bytes = postcard::to_slice(meta, &mut meta_buf)?;
    write_framed(writer, KIND_FRAME, meta_bytes, pixels).await
}

/// Split a `kind=1` body into metadata and the raw pixel slice.
pub fn split_frame(body: &[u8]) -> Result<(FrameMeta, &[u8]), CodecError> {
    let (meta, rest) = postcard::take_from_bytes::<FrameMeta>(body)?;
    let expected = validate_frame_meta(&meta)?;
    if rest.len() as u64 != expected {
        return Err(CodecError::PixelLenMismatch {
            declared: meta.pixel_len,
            expected,
            actual: rest.len(),
        });
    }
    Ok((meta, rest))
}
