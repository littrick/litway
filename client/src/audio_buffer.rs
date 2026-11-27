//! 平台无关的音频抖动缓冲。
//!
//! 输入是固定 48kHz 双声道交错 f32，输出按帧（左右声道）消费。
//! Windows 的 WASAPI 回调直接从这里取数据；放在独立模块里是为了
//! 能在任意平台上做单元测试。
//!
//! 缓冲策略：
//! - 初始目标 120ms；不足目标时暂停播放（预缓冲），避免一卡一卡；
//! - 发生 underrun 时目标增加 80ms，最多 400ms，吸收网络/调度抖动；
//! - 大约 10 秒没有 underrun 后，目标每次回落 40ms，逐步降低延迟；
//! - 缓冲超过 1 秒时裁到当前目标，控制端到端延迟。

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const SAMPLE_RATE: usize = 48_000;
const CHANNELS: usize = 2;

const fn ms_samples(ms: usize) -> usize {
    SAMPLE_RATE * ms / 1000 * CHANNELS
}

/// 初始/最小预缓冲：120ms。
pub const MIN_TARGET: usize = ms_samples(120);
/// 抖动严重时最多加深到 400ms。
pub const MAX_TARGET: usize = ms_samples(400);
const TARGET_STEP: usize = ms_samples(80);
const DECAY_STEP: usize = ms_samples(40);
/// 100 块/秒，约 10 秒没有 underrun 后开始回落。
const PUSHES_PER_DECAY: u64 = 1000;
/// 最多缓存 1 秒（交错双声道）。
const MAX_SAMPLES: usize = SAMPLE_RATE * CHANNELS;
/// 超过上限时至少裁到 240ms。
const TRIM_SAMPLES: usize = ms_samples(240);

pub struct AudioBuffer {
    samples: Mutex<VecDeque<f32>>,
    playing: AtomicBool,
    /// server 静音门控：静音时持续输出 0，且不把空档算成 underrun。
    silent: AtomicBool,
    underruns: AtomicU64,
    /// 当前预缓冲目标（交错 f32 个数）。
    target: AtomicUsize,
    /// 距离上次 underrun 的 push 次数，用于回落目标。
    pushes_since_underrun: AtomicU64,
    pushed_frames: AtomicU64,
    popped_frames: AtomicU64,
}

impl Default for AudioBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBuffer {
    pub fn new() -> Self {
        Self {
            samples: Mutex::new(VecDeque::with_capacity(MAX_SAMPLES)),
            playing: AtomicBool::new(false),
            silent: AtomicBool::new(false),
            underruns: AtomicU64::new(0),
            target: AtomicUsize::new(MIN_TARGET),
            pushes_since_underrun: AtomicU64::new(0),
            pushed_frames: AtomicU64::new(0),
            popped_frames: AtomicU64::new(0),
        }
    }

    pub fn push(&self, values: Vec<f32>) {
        // 收到真实 PCM 说明声音已经恢复；控制消息迟到也不影响。
        if self.silent.load(Ordering::Acquire) {
            self.set_silent(false);
        }
        self.pushed_frames
            .fetch_add((values.len() / 2) as u64, Ordering::Relaxed);
        {
            let mut queue = self.samples.lock().expect("audio queue poisoned");
            queue.extend(values);
            let target = self.target.load(Ordering::Relaxed);
            if !self.playing.load(Ordering::Acquire) && queue.len() >= target {
                self.playing.store(true, Ordering::Release);
                tracing::info!(
                    buffered_samples = queue.len(),
                    target_ms = target_ms(target),
                    "audio prebuffer ready"
                );
            }
            if queue.len() > MAX_SAMPLES {
                let keep = target.max(TRIM_SAMPLES);
                let drop = queue.len() - keep;
                queue.drain(..drop);
            }
        }
        self.decay_target();
    }

    /// 进入/退出 server 静音模式。
    ///
    /// 静音时 `pop_frame` 输出 0 且不计 underrun；退出时如果缓冲不足
    /// 目标，重新走一次预缓冲，避免恢复瞬间立刻 underrun。
    pub fn set_silent(&self, silent: bool) {
        self.silent.store(silent, Ordering::Release);
        if !silent && self.depth() < self.target.load(Ordering::Relaxed) {
            self.playing.store(false, Ordering::Release);
        }
    }

    pub fn silent(&self) -> bool {
        self.silent.load(Ordering::Relaxed)
    }

    pub fn pop_frame(&self) -> Option<(f32, f32)> {
        let silent = self.silent.load(Ordering::Acquire);
        if !silent && !self.playing.load(Ordering::Acquire) {
            return None;
        }
        let mut queue = self.samples.lock().expect("audio queue poisoned");
        if queue.len() < 2 {
            drop(queue);
            if silent {
                // 静音模式按设备节奏持续输出 0；既不暂停，也不加深
                // 抖动缓冲，恢复时不需要重新预缓冲。
                return Some((0.0, 0.0));
            }
            self.playing.store(false, Ordering::Release);
            self.on_underrun();
            return None;
        }
        self.popped_frames.fetch_add(1, Ordering::Relaxed);
        Some((
            queue.pop_front().unwrap_or(0.0),
            queue.pop_front().unwrap_or(0.0),
        ))
    }

    fn on_underrun(&self) {
        let count = self.underruns.fetch_add(1, Ordering::Relaxed) + 1;
        self.pushes_since_underrun.store(0, Ordering::Relaxed);
        // 用 CAS 循环而不是 fetch_update：新版 rustc 已把它改名/废弃，
        // CAS 版本在旧工具链上同样可用。
        let target = loop {
            let current = self.target.load(Ordering::Relaxed);
            let next = (current + TARGET_STEP).min(MAX_TARGET);
            match self.target.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => break next,
                Err(_) => continue,
            }
        };
        if count == 1 || count.is_multiple_of(50) {
            tracing::warn!(
                underruns = count,
                target_ms = target_ms(target),
                "WASAPI audio underrun; deepening jitter buffer"
            );
        }
    }

    /// 稳定一段时间后把目标慢慢降回最小延迟。
    fn decay_target(&self) {
        let pushes = self.pushes_since_underrun.fetch_add(1, Ordering::Relaxed) + 1;
        if pushes < PUSHES_PER_DECAY {
            return;
        }
        self.pushes_since_underrun.store(0, Ordering::Relaxed);
        loop {
            let current = self.target.load(Ordering::Relaxed);
            if current <= MIN_TARGET {
                return;
            }
            let next = current.saturating_sub(DECAY_STEP);
            match self.target.compare_exchange_weak(
                current,
                next,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    tracing::debug!(
                        from_ms = target_ms(current),
                        to_ms = target_ms(next),
                        "audio jitter buffer target decreased"
                    );
                    return;
                }
                Err(_) => continue,
            }
        }
    }

    pub fn depth(&self) -> usize {
        self.samples.lock().expect("audio queue poisoned").len()
    }

    pub fn playing(&self) -> bool {
        self.playing.load(Ordering::Relaxed)
    }

    pub fn underruns(&self) -> u64 {
        self.underruns.load(Ordering::Relaxed)
    }

    pub fn target_ms(&self) -> usize {
        target_ms(self.target.load(Ordering::Relaxed))
    }

    pub fn pushed_frames(&self) -> u64 {
        self.pushed_frames.load(Ordering::Relaxed)
    }

    pub fn popped_frames(&self) -> u64 {
        self.popped_frames.load(Ordering::Relaxed)
    }
}

fn target_ms(samples: usize) -> usize {
    samples / CHANNELS * 1000 / SAMPLE_RATE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: usize) -> Vec<f32> {
        vec![0.0; ms_samples(ms)]
    }

    fn drain(buffer: &AudioBuffer) {
        while buffer.pop_frame().is_some() {}
    }

    #[test]
    fn waits_for_initial_target_before_playing() {
        let buffer = AudioBuffer::new();
        buffer.push(ms(100));
        assert!(!buffer.playing());
        assert!(buffer.pop_frame().is_none());

        buffer.push(ms(30));
        assert!(buffer.playing());
        assert!(buffer.pop_frame().is_some());
    }

    #[test]
    fn underrun_deepens_target_and_repauses() {
        let buffer = AudioBuffer::new();
        buffer.push(ms(130));
        drain(&buffer);
        assert_eq!(buffer.underruns(), 1);
        assert!(!buffer.playing());
        assert_eq!(buffer.target_ms(), 200);

        // 只补到旧的 120ms 目标不应恢复播放。
        buffer.push(ms(120));
        assert!(!buffer.playing());
        buffer.push(ms(90));
        assert!(buffer.playing());
    }

    #[test]
    fn target_is_capped() {
        let buffer = AudioBuffer::new();
        for _ in 0..20 {
            buffer.push(ms(130));
            drain(&buffer);
        }
        assert_eq!(buffer.target_ms(), 400);
    }

    #[test]
    fn target_decays_after_stable_period() {
        let buffer = AudioBuffer::new();
        buffer.push(ms(130));
        drain(&buffer);
        assert_eq!(buffer.target_ms(), 200);

        for _ in 0..PUSHES_PER_DECAY {
            buffer.push(vec![0.0; 2]);
        }
        assert_eq!(buffer.target_ms(), 160);
    }

    #[test]
    fn silent_mode_outputs_zeros_without_underrun() {
        let buffer = AudioBuffer::new();
        buffer.set_silent(true);
        // 没有音频数据时持续输出静音：不暂停、不计 underrun、不加深目标。
        for _ in 0..1000 {
            assert_eq!(buffer.pop_frame(), Some((0.0, 0.0)));
        }
        assert_eq!(buffer.underruns(), 0);
        assert_eq!(buffer.target_ms(), 120);

        // 退出静音后按目标预缓冲，再继续播放。
        buffer.set_silent(false);
        buffer.push(ms(130));
        assert!(buffer.playing());
        assert_eq!(buffer.underruns(), 0);
        assert!(buffer.pop_frame().is_some());
    }

    #[test]
    fn pcm_push_resumes_from_silent_mode() {
        let buffer = AudioBuffer::new();
        buffer.set_silent(true);
        assert_eq!(buffer.pop_frame(), Some((0.0, 0.0)));
        buffer.push(ms(130));
        assert!(!buffer.silent());
        assert!(buffer.playing());
        assert_eq!(buffer.underruns(), 0);
    }

    #[test]
    fn oversized_buffer_is_trimmed_near_target() {
        let buffer = AudioBuffer::new();
        buffer.push(ms(1500));
        assert!(buffer.playing());
        assert!(buffer.depth() <= ms_samples(400));
    }
}
