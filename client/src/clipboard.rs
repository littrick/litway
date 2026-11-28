//! 客户端系统剪贴板同步（当前只同步文本）。
//!
//! - 本地剪贴板变化：轮询系统剪贴板序列号，变化后把文本发给 server；
//! - 收到 server 的剪贴板内容：写入本地剪贴板，并记录内容以抑制回声。
//!
//! 目前只有 Windows 实现了系统剪贴板读写；其他平台仅记录日志。

use std::sync::{Arc, Mutex, OnceLock};

use litway_protocol::ClientMsg;

use crate::store::ClientState;

/// 与 server 约定的文本 mime。
pub const TEXT_MIME: &str = "text/plain;charset=utf-8";
/// 本地剪贴板轮询间隔。
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// 最近一次由远端写入本地剪贴板的内容；本地变化与之相同时不回声。
fn last_applied() -> &'static Mutex<Option<String>> {
    static LAST: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

/// 监听线程只启动一次。
fn watcher_started() -> &'static Mutex<bool> {
    static STARTED: OnceLock<Mutex<bool>> = OnceLock::new();
    STARTED.get_or_init(|| Mutex::new(false))
}

/// 是否是同步的文本 mime。
fn is_text_mime(mime: &str) -> bool {
    mime.eq_ignore_ascii_case(TEXT_MIME) || mime.eq_ignore_ascii_case("text/plain")
}

/// 收到远端剪贴板内容时写入本地剪贴板。
pub fn apply_remote(mime: &str, data: &[u8]) {
    if !is_text_mime(mime) {
        tracing::debug!(mime, "忽略不支持的远端剪贴板 mime");
        return;
    }
    let Ok(text) = std::str::from_utf8(data) else {
        tracing::warn!("远端剪贴板不是 UTF-8 文本，忽略");
        return;
    };
    if text.is_empty() {
        return;
    }
    *last_applied().lock().expect("clipboard applied poisoned") = Some(text.to_string());
    platform::write_text(text);
    tracing::debug!(bytes = data.len(), "已写入远端剪贴板内容");
}

/// 远端清空 selection；本地剪贴板保持不动（系统没有“清空”的语义）。
pub fn remote_cleared() {
    tracing::debug!("远端剪贴板已清空");
}

/// 启动本地剪贴板监听线程（进程内只启动一次）。
pub fn spawn_watcher(state: Arc<ClientState>) {
    {
        let mut started = watcher_started().lock().expect("clipboard started poisoned");
        if *started {
            return;
        }
        *started = true;
    }
    let result = std::thread::Builder::new()
        .name("litway-clipboard".into())
        .spawn(move || {
            let mut last_seq = platform::sequence();
            loop {
                std::thread::sleep(POLL_INTERVAL);
                let seq = platform::sequence();
                if seq == last_seq {
                    continue;
                }
                last_seq = seq;
                let Some(text) = platform::read_text() else {
                    continue;
                };
                if text.is_empty() {
                    continue;
                }
                if last_applied()
                    .lock()
                    .expect("clipboard applied poisoned")
                    .as_deref()
                    == Some(text.as_str())
                {
                    // 本地变化来自远端写入，不回声。
                    continue;
                }
                state.send_input(ClientMsg::ClipboardSet {
                    mime: TEXT_MIME.to_string(),
                    data: text.into_bytes(),
                });
            }
        });
    if let Err(error) = result {
        tracing::warn!(%error, "启动剪贴板监听线程失败");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_mime_matches_common_aliases() {
        assert!(is_text_mime(TEXT_MIME));
        assert!(is_text_mime("text/plain"));
        assert!(is_text_mime("TEXT/PLAIN"));
        assert!(!is_text_mime("image/png"));
    }
}

#[cfg(windows)]
mod platform {
    use windows::Win32::Foundation::{HANDLE, HGLOBAL};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

    /// CF_UNICODETEXT 的数值（winuser.h）。
    const CF_UNICODETEXT: u32 = 13;

    pub(super) fn sequence() -> u32 {
        // 读取不会失败；序列号变化即代表剪贴板内容/所有者变化。
        unsafe { GetClipboardSequenceNumber() }
    }

    pub(super) fn read_text() -> Option<String> {
        unsafe {
            // 剪贴板可能被其他进程短暂占用，重试几次。
            let mut opened = false;
            for _ in 0..5 {
                if OpenClipboard(None).is_ok() {
                    opened = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if !opened {
                return None;
            }
            let text = (|| {
                IsClipboardFormatAvailable(CF_UNICODETEXT).ok()?;
                let handle = GetClipboardData(CF_UNICODETEXT).ok()?;
                let ptr = GlobalLock(HGLOBAL(handle.0)) as *const u16;
                if ptr.is_null() {
                    return None;
                }
                let mut len = 0usize;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(ptr, len);
                let text = String::from_utf16_lossy(slice);
                let _ = GlobalUnlock(HGLOBAL(handle.0));
                Some(text)
            })();
            let _ = CloseClipboard();
            text
        }
    }

    pub(super) fn write_text(text: &str) {
        unsafe {
            let mut opened = false;
            for _ in 0..5 {
                if OpenClipboard(None).is_ok() {
                    opened = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            if !opened {
                tracing::warn!("打开本地剪贴板失败");
                return;
            }
            let _ = EmptyClipboard();
            let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
            if let Ok(handle) = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2) {
                let ptr = GlobalLock(handle) as *mut u16;
                if !ptr.is_null() {
                    std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
                    let _ = GlobalUnlock(handle);
                    let _ = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(handle.0)));
                }
            }
            let _ = CloseClipboard();
        }
    }
}

#[cfg(not(windows))]
mod platform {
    pub(super) fn sequence() -> u32 {
        0
    }

    pub(super) fn read_text() -> Option<String> {
        None
    }

    pub(super) fn write_text(_text: &str) {
        tracing::debug!("当前平台尚未实现剪贴板同步");
    }
}
