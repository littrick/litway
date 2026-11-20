//! client 侧 Wayland 透传计数与落盘。
//!
//! 默认只计数与检测 `seq` 缺口；`--wayland-dump DIR` 时按
//! `app-<id>-c2s.bin` / `s2c.bin` 追加写入，并可用 `--max-wayland-bytes`
//! 限制单文件大小。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::protocol::{AppId, WaylandDir, WaylandMeta};

#[derive(Debug)]
struct DumpFile {
    file: File,
    written: u64,
}

#[derive(Debug, Default)]
struct DumpState {
    files: HashMap<(AppId, WaylandDir), DumpFile>,
}

#[derive(Debug)]
struct DumpConfig {
    dir: PathBuf,
    max_bytes: u64,
}

#[derive(Debug, Default)]
pub struct WaylandDump {
    received: AtomicU64,
    gaps: AtomicU64,
    last_seq: Mutex<HashMap<(AppId, WaylandDir), u64>>,
    config: Option<DumpConfig>,
    state: Mutex<DumpState>,
}

impl WaylandDump {
    /// 只计数，不落盘。
    pub fn new() -> Self {
        Self::default()
    }

    /// 计数 + 落盘；`max_bytes = 0` 表示不限制。
    pub fn new_with_dump(dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            config: Some(DumpConfig { dir, max_bytes }),
            ..Self::default()
        }
    }

    /// 记录一个 chunk：更新计数、检查 `seq` 缺口，并按需落盘。
    pub fn on_chunk(&self, meta: &WaylandMeta, bytes: &[u8]) {
        self.received.fetch_add(1, Ordering::Relaxed);

        let key = (meta.app, meta.dir);
        {
            let mut last_seq = self.last_seq.lock().expect("wayland dump poisoned");
            let gap = last_seq
                .get(&key)
                .is_some_and(|last| meta.seq > last.wrapping_add(1));
            if gap {
                self.gaps.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(
                    app = meta.app,
                    dir = ?meta.dir,
                    last = last_seq.get(&key),
                    seq = meta.seq,
                    "wayland 透传 chunk 出现缺口"
                );
            }
            last_seq.insert(key, meta.seq);
        }

        if let Some(config) = &self.config {
            self.write_chunk(config, meta, bytes);
        }
    }

    fn write_chunk(&self, config: &DumpConfig, meta: &WaylandMeta, bytes: &[u8]) {
        let mut state = self.state.lock().expect("wayland dump poisoned");
        let key = (meta.app, meta.dir);
        let entry = state.files.entry(key).or_insert_with(|| {
            let suffix = match meta.dir {
                WaylandDir::C2s => "c2s",
                WaylandDir::S2c => "s2c",
            };
            let path = config.dir.join(format!("app-{}-{suffix}.bin", meta.app));
            match OpenOptions::new().create(true).append(true).open(&path) {
                Ok(file) => DumpFile { file, written: 0 },
                Err(error) => {
                    tracing::warn!(path = %path.display(), %error, "无法创建 wayland dump 文件");
                    // 用一个不可写的占位，后续写入会失败并记录一次。
                    DumpFile {
                        file: File::open(&path)
                            .unwrap_or_else(|_| File::open("/dev/null").expect("open /dev/null")),
                        written: u64::MAX,
                    }
                }
            }
        });

        if entry.written == u64::MAX {
            return;
        }

        let remaining = if config.max_bytes == 0 {
            bytes.len() as u64
        } else {
            config.max_bytes.saturating_sub(entry.written)
        };
        let take = (bytes.len() as u64).min(remaining) as usize;
        if take == 0 {
            return;
        }
        if let Err(error) = entry.file.write_all(&bytes[..take]) {
            tracing::warn!(app = meta.app, dir = ?meta.dir, %error, "写 wayland dump 失败");
            entry.written = u64::MAX;
            return;
        }
        entry.written = entry.written.saturating_add(take as u64);
    }

    /// app 关闭时关闭并移除它的 dump 文件句柄。
    pub fn close_app(&self, app: AppId) {
        let mut state = self.state.lock().expect("wayland dump poisoned");
        state.files.retain(|(id, _), _| *id != app);
    }

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    pub fn gaps(&self) -> u64 {
        self.gaps.load(Ordering::Relaxed)
    }
}
