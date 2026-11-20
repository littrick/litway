//! client 侧 Wayland 透传统计。
//!
//! SF-3.5.1 只做计数与 `seq` 缺口检测；落盘在 SF-3.5.2 扩展。

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::protocol::{AppId, WaylandDir, WaylandMeta};

#[derive(Debug, Default)]
pub struct WaylandDump {
    received: AtomicU64,
    gaps: AtomicU64,
    last_seq: Mutex<HashMap<(AppId, WaylandDir), u64>>,
}

impl WaylandDump {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记录一个 chunk，并检测 `(app, dir)` 维度上的 seq 缺口。
    pub fn on_chunk(&self, meta: &WaylandMeta) {
        self.received.fetch_add(1, Ordering::Relaxed);

        let key = (meta.app, meta.dir);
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

    pub fn received(&self) -> u64 {
        self.received.load(Ordering::Relaxed)
    }

    pub fn gaps(&self) -> u64 {
        self.gaps.load(Ordering::Relaxed)
    }
}
