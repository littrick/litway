//! client 侧 trace 文件句柄。
//!
//! `LITWAY_TRACE` 启用时由 `init_logging` 安装；server 的原始 Perfetto
//! packet 通过 `ServerMsg::TraceChunk` 到达后直接追加到同一文件。

use std::sync::OnceLock;

use litway_trace::TraceHandle;

static HANDLE: OnceLock<TraceHandle> = OnceLock::new();

pub fn install(handle: TraceHandle) {
    let _ = HANDLE.set(handle);
}

pub fn handle() -> Option<&'static TraceHandle> {
    HANDLE.get()
}

pub fn enabled() -> bool {
    HANDLE.get().is_some()
}

/// 本地 trace 的时间原点（UNIX epoch ns）。
pub fn base_ns() -> u64 {
    HANDLE.get().map(TraceHandle::base_ns).unwrap_or(0)
}
