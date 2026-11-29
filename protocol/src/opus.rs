//! 通过 libloading 使用系统 libopus，避免构建期依赖 pkg-config/头文件。
//!
//! 找不到 `libopus` 时返回 None，调用方回退到 raw PCM。编码输入/输出
//! 固定为 48kHz 双声道 16-bit，帧长由调用方决定（当前 10ms）。

use std::ffi::c_void;
use std::sync::Arc;

use libloading::Library;

const OPUS_APPLICATION_AUDIO: i32 = 2049;
const OPUS_SET_BITRATE_REQUEST: i32 = 4002;
const OPUS_SET_VBR_REQUEST: i32 = 4006;
const OPUS_SET_COMPLEXITY_REQUEST: i32 = 4010;
const OPUS_SET_SIGNAL_REQUEST: i32 = 4024;
const OPUS_SIGNAL_MUSIC: i32 = 3002;

type Create = unsafe extern "C" fn(i32, i32, i32, *mut i32) -> *mut c_void;
type Encode = unsafe extern "C" fn(*mut c_void, *const i16, i32, *mut u8, i32) -> i32;
type Ctl = unsafe extern "C" fn(*mut c_void, i32, i32) -> i32;
type Destroy = unsafe extern "C" fn(*mut c_void);
type DecoderCreate = unsafe extern "C" fn(i32, i32, *mut i32) -> *mut c_void;
type Decode = unsafe extern "C" fn(*mut c_void, *const u8, i32, *mut i16, i32, i32) -> i32;

#[derive(Clone)]
struct Lib(Arc<Library>);

impl Lib {
    fn load() -> Option<Self> {
        for name in [
            "libopus.so.0",
            "libopus.so",
            "libopus.dylib",
            "opus.dll",
            "libopus.dll",
        ] {
            // SAFETY: 只加载动态库，不调用其中的代码。
            if let Ok(library) = unsafe { Library::new(name) } {
                return Some(Self(Arc::new(library)));
            }
        }
        None
    }
}

/// Opus 编码器；Drop 时销毁。
pub struct OpusEncoder {
    lib: Lib,
    encoder: *mut c_void,
    encode: Encode,
    ctl: Ctl,
    destroy: Destroy,
    /// 复用的输出暂存区，避免每包都分配/清零 4 KB。
    scratch: Vec<u8>,
}

// SAFETY: encoder 只在单个音频任务里使用；libopus 的 encoder 允许跨线程
// 移动（不允许并发调用）。
unsafe impl Send for OpusEncoder {}

impl OpusEncoder {
    pub fn new(bitrate: i32) -> Option<Self> {
        let lib = Lib::load()?;
        // SAFETY: 函数签名与 libopus C API 一致。
        unsafe {
            let create: Create = *lib.0.get(b"opus_encoder_create\0").ok()?;
            let encode: Encode = *lib.0.get(b"opus_encode\0").ok()?;
            let ctl: Ctl = *lib.0.get(b"opus_encoder_ctl\0").ok()?;
            let destroy: Destroy = *lib.0.get(b"opus_encoder_destroy\0").ok()?;
            let mut error = 0;
            let encoder = create(48_000, 2, OPUS_APPLICATION_AUDIO, &mut error);
            if encoder.is_null() || error != 0 {
                return None;
            }
            let this = Self {
                lib,
                encoder,
                encode,
                ctl,
                destroy,
                scratch: vec![0u8; 4000],
            };
            let _ = (this.ctl)(this.encoder, OPUS_SET_BITRATE_REQUEST, bitrate.max(16_000));
            let _ = (this.ctl)(this.encoder, OPUS_SET_VBR_REQUEST, 1);
            let _ = (this.ctl)(this.encoder, OPUS_SET_COMPLEXITY_REQUEST, 5);
            let _ = (this.ctl)(this.encoder, OPUS_SET_SIGNAL_REQUEST, OPUS_SIGNAL_MUSIC);
            Some(this)
        }
    }

    /// 编码一帧交错立体声 PCM；返回 Opus 包。
    pub fn encode(&mut self, pcm: &[i16]) -> Option<Vec<u8>> {
        let frame_size = (pcm.len() / 2) as i32;
        if frame_size <= 0 {
            return None;
        }
        // SAFETY: 输入/输出缓冲区长度由调用方和 libopus 约定。
        let len = unsafe {
            (self.encode)(
                self.encoder,
                pcm.as_ptr(),
                frame_size,
                self.scratch.as_mut_ptr(),
                self.scratch.len() as i32,
            )
        };
        if len <= 0 {
            return None;
        }
        // 只分配实际包长，避免复用 scratch 后仍复制整块 4 KB。
        Some(self.scratch[..len as usize].to_vec())
    }
}

impl Drop for OpusEncoder {
    fn drop(&mut self) {
        let _ = &self.lib;
        // SAFETY: encoder 由本对象创建，且只在这里销毁一次。
        unsafe { (self.destroy)(self.encoder) };
    }
}

/// Opus 解码器；Drop 时销毁。
pub struct OpusDecoder {
    lib: Lib,
    decoder: *mut c_void,
    decode: Decode,
    destroy: Destroy,
    /// 复用的 PCM 暂存区（max 120ms 立体声）。
    scratch: Vec<i16>,
}

// SAFETY: 同 OpusEncoder。
unsafe impl Send for OpusDecoder {}

impl OpusDecoder {
    pub fn new() -> Option<Self> {
        let lib = Lib::load()?;
        // SAFETY: 函数签名与 libopus C API 一致。
        unsafe {
            let create: DecoderCreate = *lib.0.get(b"opus_decoder_create\0").ok()?;
            let decode: Decode = *lib.0.get(b"opus_decode\0").ok()?;
            let destroy: Destroy = *lib.0.get(b"opus_decoder_destroy\0").ok()?;
            let mut error = 0;
            let decoder = create(48_000, 2, &mut error);
            if decoder.is_null() || error != 0 {
                return None;
            }
            Some(Self {
                lib,
                decoder,
                decode,
                destroy,
                scratch: vec![0i16; 5760 * 2],
            })
        }
    }

    /// 解码一个 Opus 包，返回交错立体声 PCM（最多 120ms）。
    pub fn decode(&mut self, packet: &[u8]) -> Option<Vec<i16>> {
        // SAFETY: 输出缓冲区长度为 libopus 允许的最大帧。
        let samples = unsafe {
            (self.decode)(
                self.decoder,
                packet.as_ptr(),
                packet.len() as i32,
                self.scratch.as_mut_ptr(),
                5760,
                0,
            )
        };
        if samples <= 0 {
            return None;
        }
        Some(self.scratch[..samples as usize * 2].to_vec())
    }
}

impl Drop for OpusDecoder {
    fn drop(&mut self) {
        let _ = &self.lib;
        // SAFETY: decoder 由本对象创建，且只在这里销毁一次。
        unsafe { (self.destroy)(self.decoder) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip_when_opus_is_available() {
        let Some(mut encoder) = OpusEncoder::new(96_000) else {
            return;
        };
        let Some(mut decoder) = OpusDecoder::new() else {
            return;
        };
        let pcm = vec![0i16; 480 * 2];
        let packet = encoder.encode(&pcm).expect("opus encode");
        let decoded = decoder.decode(&packet).expect("opus decode");
        assert_eq!(decoded.len(), pcm.len());
    }
}
