//! Length-delimited framing for the litway TCP channel.
//!
//! ```text
//! +------------------+----------+----------------------------+
//! | total_len: u32   | kind: u8 | body: [u8; total_len - 1]  |
//! +------------------+----------+----------------------------+
//! ```
//!
//! `total_len` is big-endian and includes the `kind` byte. Control messages
//! are postcard-encoded in the body; frame and Wayland messages put postcard
//! metadata first and raw bytes afterwards.

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use super::{FrameMeta, WaylandMeta};

pub const KIND_CONTROL: u8 = 0;
pub const KIND_FRAME: u8 = 1;
pub const KIND_WAYLAND: u8 = 2;

/// Upper bound for a single framed message (4K RGBA is ~33 MiB).
pub const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;
/// Upper bound for one Wayland passthrough chunk.
pub const MAX_WAYLAND_CHUNK: usize = 64 * 1024;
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
    #[error("pixel length mismatch: declared={declared}, expected={expected}, actual={actual}")]
    PixelLenMismatch {
        declared: u32,
        expected: u64,
        actual: usize,
    },
    #[error("invalid wayland chunk length: {len}")]
    BadWaylandLen { len: u32 },
    #[error("wayland chunk length mismatch: declared={declared}, actual={actual}")]
    WaylandLenMismatch { declared: u32, actual: usize },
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
    let total_len = reader.read_u32().await? as usize;
    if total_len == 0 {
        return Err(CodecError::EmptyMessage);
    }
    if total_len > max_total_len {
        return Err(CodecError::MessageTooLarge {
            len: total_len,
            max: max_total_len,
        });
    }

    let kind = reader.read_u8().await?;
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

    writer.write_u32(total_len).await?;
    writer.write_u8(kind).await?;
    writer.write_all(meta).await?;
    writer.write_all(payload).await?;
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

    let meta_bytes = postcard::to_stdvec(meta)?;
    write_framed(writer, KIND_FRAME, &meta_bytes, pixels).await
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

pub fn validate_wayland_meta(meta: &WaylandMeta) -> Result<(), CodecError> {
    if meta.len == 0 || meta.len as usize > MAX_WAYLAND_CHUNK {
        return Err(CodecError::BadWaylandLen { len: meta.len });
    }
    Ok(())
}

pub async fn write_wayland<W>(
    writer: &mut W,
    meta: &WaylandMeta,
    bytes: &[u8],
) -> Result<(), CodecError>
where
    W: AsyncWrite + Unpin,
{
    validate_wayland_meta(meta)?;
    if bytes.len() != meta.len as usize {
        return Err(CodecError::WaylandLenMismatch {
            declared: meta.len,
            actual: bytes.len(),
        });
    }

    let meta_bytes = postcard::to_stdvec(meta)?;
    write_framed(writer, KIND_WAYLAND, &meta_bytes, bytes).await
}

/// Split a `kind=2` body into metadata and the raw Wayland byte slice.
pub fn split_wayland(body: &[u8]) -> Result<(WaylandMeta, &[u8]), CodecError> {
    let (meta, rest) = postcard::take_from_bytes::<WaylandMeta>(body)?;
    validate_wayland_meta(&meta)?;
    if rest.len() != meta.len as usize {
        return Err(CodecError::WaylandLenMismatch {
            declared: meta.len,
            actual: rest.len(),
        });
    }
    Ok((meta, rest))
}
