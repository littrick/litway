//! `wl_data_device_manager`：只实现剪贴板（selection）子集。
//!
//! 数据流：
//! - app 复制：app 创建 `wl_data_source` 并 `set_selection`，server 主动把文本
//!   读进共享缓存（source app 退出后仍可粘贴）；
//! - app 粘贴：server 用缓存内容创建 `wl_data_offer` 发给当前键盘焦点的 app，
//!   app `receive` 时把数据写进它给的 fd。
//!
//! 暂不支持 drag-and-drop（`start_drag` 忽略）。

use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::unistd::{pipe, read, write};
use wayland_server::protocol::{
    wl_data_device, wl_data_device_manager, wl_data_offer, wl_data_source,
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use litway_protocol::AppId;

use super::state::{AppClientData, CompositorState};

/// 单次剪贴板传输的上限；超出直接丢弃，避免恶意 app 卡住合成线程。
const MAX_CLIPBOARD_BYTES: usize = 1 << 20;
/// 从 app 读取/向 app 写入数据的超时。
const TRANSFER_TIMEOUT: Duration = Duration::from_millis(500);

/// 支持的文本 mime，按优先级排列。
const TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "text/plain",
    "UTF8_STRING",
    "TEXT",
    "STRING",
];

/// `wl_data_source` 的附加状态：app 声明的 mime 列表。
pub(super) struct SourceData {
    pub mimes: Arc<Mutex<Vec<String>>>,
}

/// 服务端主动创建的 `wl_data_offer` 不需要额外状态，内容从 registry 读。
#[derive(Default)]
pub(super) struct OfferData;

pub(super) fn create_globals(handle: &DisplayHandle) {
    // 只做剪贴板：v1 足够，避免 DnD actions 的版本协商。
    handle.create_global::<CompositorState, wl_data_device_manager::WlDataDeviceManager, ()>(1, ());
}

impl GlobalDispatch<wl_data_device_manager::WlDataDeviceManager, ()> for CompositorState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wl_data_device_manager::WlDataDeviceManager>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<wl_data_device_manager::WlDataDeviceManager, ()> for CompositorState {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &wl_data_device_manager::WlDataDeviceManager,
        request: wl_data_device_manager::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_data_device_manager::Request::CreateDataSource { id } => {
                data_init.init(
                    id,
                    SourceData {
                        mimes: Arc::new(Mutex::new(Vec::new())),
                    },
                );
            }
            wl_data_device_manager::Request::GetDataDevice { id, seat: _ } => {
                let Some(app_id) = client.get_data::<AppClientData>().map(|data| data.app_id)
                else {
                    data_init.init(id, ());
                    return;
                };
                let device = data_init.init(id, ());
                state
                    .data_devices
                    .lock()
                    .expect("data devices poisoned")
                    .insert(app_id, device);
                // 新绑定 data device 的 app 立即收到当前 selection。
                sync_clipboard_to_app(state, app_id);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_source::WlDataSource, SourceData> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _source: &wl_data_source::WlDataSource,
        request: wl_data_source::Request,
        data: &SourceData,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_data_source::Request::Offer { mime_type } => {
                data.mimes
                    .lock()
                    .expect("source mimes poisoned")
                    .push(mime_type);
            }
            wl_data_source::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<wl_data_device::WlDataDevice, ()> for CompositorState {
    fn request(
        state: &mut Self,
        client: &Client,
        _device: &wl_data_device::WlDataDevice,
        request: wl_data_device::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_data_device::Request::SetSelection { source, serial } => {
                set_selection(state, client, serial, source);
            }
            wl_data_device::Request::StartDrag { .. } => {
                tracing::debug!("忽略 wl_data_device.start_drag（暂不支持 DnD）");
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_data_offer::WlDataOffer, OfferData> for CompositorState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _offer: &wl_data_offer::WlDataOffer,
        request: wl_data_offer::Request,
        _data: &OfferData,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_data_offer::Request::Receive { mime_type, fd } => {
                let Some(content) = state.registry.clipboard_content() else {
                    return;
                };
                if !mime_compatible(&content.mime, &mime_type) {
                    tracing::debug!(requested = mime_type, cached = content.mime, "忽略不兼容的剪贴板请求");
                    return;
                }
                tracing::debug!(mime = %mime_type, bytes = content.data.len(), "app 请求剪贴板数据");
                let data = content.data;
                std::thread::Builder::new()
                    .name("litway-clipboard-write".into())
                    .spawn(move || {
                        if write_pipe(fd, &data) {
                            tracing::debug!(bytes = data.len(), "剪贴板数据写入完成");
                        } else {
                            tracing::warn!("写入剪贴板超时或失败");
                        }
                    })
                    .ok();
            }
            _ => {}
        }
    }
}

/// app 设置/清空 selection 时调用。
pub(super) fn set_selection(
    state: &mut CompositorState,
    client: &Client,
    _serial: u32,
    source: Option<wl_data_source::WlDataSource>,
) {
    let app_id = client
        .get_data::<AppClientData>()
        .map(|data| data.app_id)
        .unwrap_or(0);

    let Some(source) = source else {
        state.registry.clear_clipboard();
        tracing::debug!(app = app_id, "剪贴板已清空");
        state.registry.notify_clipboard_changed();
        return;
    };

    let mimes = source
        .data::<SourceData>()
        .map(|data| data.mimes.lock().expect("source mimes poisoned").clone())
        .unwrap_or_default();
    let Some(mime) = preferred_text_mime(&mimes) else {
        tracing::debug!(app = app_id, ?mimes, "剪贴板没有可用的文本 mime，忽略");
        return;
    };

    // 主动把内容读出来缓存；读取在独立线程完成，避免阻塞合成线程。
    let Ok((read_fd, write_fd)) = pipe() else {
        tracing::warn!(app = app_id, "创建剪贴板 pipe 失败");
        return;
    };
    source.send(mime.clone(), write_fd.as_fd());
    drop(write_fd);

    let registry = state.registry.clone();
    let mime_for_log = mime.clone();
    let result = std::thread::Builder::new()
        .name("litway-clipboard-read".into())
        .spawn(move || {
            match read_pipe(read_fd, MAX_CLIPBOARD_BYTES) {
                Some(data) if !data.is_empty() => {
                    let bytes = data.len();
                    registry.set_clipboard_content(Some(app_id), mime, data);
                    tracing::debug!(
                        app = app_id,
                        mime = %mime_for_log,
                        bytes,
                        "剪贴板内容已缓存"
                    );
                }
                Some(_) => tracing::debug!(app = app_id, "剪贴板内容为空"),
                None => tracing::warn!(app = app_id, "读取剪贴板超时或超限"),
            }
            registry.notify_clipboard_changed();
        });
    if let Err(error) = result {
        tracing::warn!(app = app_id, %error, "启动剪贴板读取线程失败");
    }
}

/// 把当前 selection 同步给指定 app 的 `wl_data_device`。
///
/// 同一 app 在同一个剪贴板版本上只发一次；内容所有者自己不回灌。
pub(super) fn sync_clipboard_to_app(state: &CompositorState, app_id: AppId) {
    let serial = state.registry.clipboard_serial();
    {
        let synced = state
            .clipboard_synced
            .lock()
            .expect("clipboard synced poisoned");
        if synced.get(&app_id) == Some(&serial) {
            return;
        }
    }

    let device = state
        .data_devices
        .lock()
        .expect("data devices poisoned")
        .get(&app_id)
        .cloned();
    let Some(device) = device else {
        return;
    };
    if !device.is_alive() {
        state
            .data_devices
            .lock()
            .expect("data devices poisoned")
            .remove(&app_id);
        return;
    }

    state
        .clipboard_synced
        .lock()
        .expect("clipboard synced poisoned")
        .insert(app_id, serial);

    let Some(content) = state.registry.clipboard_content() else {
        device.selection(None);
        return;
    };
    if content.owner == Some(app_id) {
        return;
    }

    let Some(client) = device.client() else {
        return;
    };
    let Ok(offer) =
        client.create_resource::<wl_data_offer::WlDataOffer, OfferData, CompositorState>(
            &state.display_handle,
            1,
            OfferData,
        )
    else {
        tracing::warn!(app = app_id, "创建 wl_data_offer 失败");
        return;
    };
    device.data_offer(&offer);
    for mime in offer_mimes(&content.mime) {
        offer.offer(mime.to_string());
    }
    device.selection(Some(&offer));
    tracing::debug!(app = app_id, mime = %content.mime, "已向 app 下发剪贴板 selection");
}

/// 选择 app 提供的 mime 中最合适的文本类型。
fn preferred_text_mime(mimes: &[String]) -> Option<String> {
    for candidate in TEXT_MIMES {
        if let Some(mime) = mimes
            .iter()
            .find(|mime| candidate.eq_ignore_ascii_case(mime))
        {
            return Some(mime.clone());
        }
    }
    None
}

/// 该 mime 是否是文本。
fn is_text_mime(mime: &str) -> bool {
    TEXT_MIMES
        .iter()
        .any(|candidate| candidate.eq_ignore_ascii_case(mime))
}

/// 把缓存内容提供给其他 app 时使用的 mime 列表。
fn offer_mimes(stored: &str) -> Vec<&'static str> {
    if is_text_mime(stored) {
        vec!["text/plain;charset=utf-8", "text/plain"]
    } else {
        Vec::new()
    }
}

/// 请求的 mime 与缓存内容是否兼容（当前只支持文本）。
fn mime_compatible(cached: &str, requested: &str) -> bool {
    is_text_mime(cached) && is_text_mime(requested)
}

/// 从 pipe 读取数据；超时或超过 `limit` 时返回 `None`。
fn read_pipe(fd: OwnedFd, limit: usize) -> Option<Vec<u8>> {
    let deadline = Instant::now() + TRANSFER_TIMEOUT;
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let timeout = PollTimeout::try_from(deadline - now).unwrap_or(PollTimeout::ZERO);
        let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        match poll(&mut fds, timeout) {
            Ok(0) => return None,
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(error) => {
                tracing::warn!(%error, "轮询剪贴板 pipe 失败");
                return None;
            }
        }
        match read(fd.as_fd(), &mut buf) {
            Ok(0) => return Some(data),
            Ok(count) => {
                if data.len() + count > limit {
                    tracing::warn!(limit, "剪贴板内容超过上限，丢弃");
                    return None;
                }
                data.extend_from_slice(&buf[..count]);
            }
            Err(Errno::EINTR) | Err(Errno::EAGAIN) => continue,
            Err(error) => {
                tracing::warn!(%error, "读取剪贴板 pipe 失败");
                return None;
            }
        }
    }
}

/// 把数据写进 app 提供的 fd；超时/失败返回 false。
fn write_pipe(fd: OwnedFd, data: &[u8]) -> bool {
    let deadline = Instant::now() + TRANSFER_TIMEOUT;
    let mut written = 0;
    while written < data.len() {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let timeout = PollTimeout::try_from(deadline - now).unwrap_or(PollTimeout::ZERO);
        let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLOUT)];
        match poll(&mut fds, timeout) {
            Ok(0) => return false,
            Ok(_) => {}
            Err(Errno::EINTR) => continue,
            Err(_) => return false,
        }
        match write(fd.as_fd(), &data[written..]) {
            Ok(0) => return false,
            Ok(count) => written += count,
            Err(Errno::EINTR) | Err(Errno::EAGAIN) => continue,
            Err(_) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mimes(list: &[&str]) -> Vec<String> {
        list.iter().map(|mime| mime.to_string()).collect()
    }

    #[test]
    fn prefers_utf8_then_plain_text() {
        assert_eq!(
            preferred_text_mime(&mimes(&["text/html", "text/plain", "text/plain;charset=utf-8"])),
            Some("text/plain;charset=utf-8".to_string())
        );
        assert_eq!(
            preferred_text_mime(&mimes(&["image/png", "text/plain"])),
            Some("text/plain".to_string())
        );
        assert_eq!(
            preferred_text_mime(&mimes(&["STRING"])),
            Some("STRING".to_string())
        );
        assert_eq!(preferred_text_mime(&mimes(&["image/png"])), None);
        assert_eq!(preferred_text_mime(&[]), None);
    }

    #[test]
    fn text_mime_is_case_insensitive() {
        assert!(is_text_mime("UTF8_STRING"));
        assert!(is_text_mime("utf8_string"));
        assert!(is_text_mime("TEXT/PLAIN"));
        assert!(!is_text_mime("image/png"));
    }

    #[test]
    fn offers_text_mimes_only() {
        assert_eq!(
            offer_mimes("text/plain;charset=utf-8"),
            vec!["text/plain;charset=utf-8", "text/plain"]
        );
        assert!(offer_mimes("image/png").is_empty());
    }

    #[test]
    fn mime_compatibility_only_text() {
        assert!(mime_compatible("text/plain", "UTF8_STRING"));
        assert!(!mime_compatible("text/plain", "image/png"));
        assert!(!mime_compatible("image/png", "text/plain"));
    }
}
