//! `wl_compositor`、`wl_surface`、`wl_region` 与 `wl_callback` 的基础实现。
//!
//! SF-2.2.4 在 `commit` 时拷贝当前 buffer、发布到 `AppRegistry` 并发送
//! `wl_buffer.release`。主 toplevel 判定与 frame callback 定时在后续 MF 完善。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_server::protocol::{wl_buffer, wl_callback, wl_compositor, wl_region, wl_surface};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use crate::registry::{AppRegistry, AppState, Frame, FrameRelease};
use litway_protocol::{AppId, FrameMeta, PixelFormat, WindowId};

use super::dmabuf::DmabufData;
use super::shm::BufferData;
use super::state::{AppClientData, CompositorState};

/// surface 在协议层承担的角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SurfaceRole {
    None,
    Toplevel,
    Popup,
}

/// 每个 surface 的可变状态。
pub(super) struct SurfaceState {
    pub app_id: AppId,
    pub registry: Option<Arc<AppRegistry>>,
    pub role: SurfaceRole,
    pub window: Option<WindowId>,
    pub current_buffer: Option<wl_buffer::WlBuffer>,
    pub pending_attach: Option<Option<wl_buffer::WlBuffer>>,
    pub scale: u8,
    pub pending_callbacks: Vec<wl_callback::WlCallback>,
    pub last_frame_callback: Option<Instant>,
    pub pending_frame: Option<PendingFrame>,
    pub last_publish: Option<Instant>,
    /// 自适应节流：最近一次读取编码耗时的时间与结果。
    pub pacing_sampled_at: Option<Instant>,
    pub pacing_frame_time: Option<Duration>,
    /// 最近一次记录的节流间隔（毫秒），避免均值抖动导致重复日志。
    pub pacing_logged_ms: Option<u128>,
}

/// 已拷贝（或 dmabuf 直连）但尚未到发布时间的帧；新帧会覆盖旧帧。
pub(super) struct PendingFrame {
    pub width: usize,
    pub height: usize,
    pub format: PixelFormat,
    pub transform: u8,
    pub scale: u8,
    pub pixels: Vec<u8>,
    /// P3：dmabuf 直连；非空时 pixels 为空。
    pub dmabuf: Option<Arc<litway_video::DmaBufFrame>>,
    /// 编码完成后释放的 wl_buffer；CPU 路径为 None（已提前释放）。
    pub release: Option<Arc<FrameRelease>>,
}

impl SurfaceState {
    pub(super) fn new(app_id: AppId, registry: Option<Arc<AppRegistry>>) -> Self {
        Self {
            app_id,
            registry,
            role: SurfaceRole::None,
            window: None,
            current_buffer: None,
            pending_attach: None,
            scale: 1,
            pending_callbacks: Vec::new(),
            last_frame_callback: None,
            pending_frame: None,
            last_publish: None,
            pacing_sampled_at: None,
            pacing_frame_time: None,
            pacing_logged_ms: None,
        }
    }
}

/// 由 xdg-shell 设置 surface 角色，只有 Toplevel 会发布画面。
pub(super) fn set_role(surface: &wl_surface::WlSurface, role: SurfaceRole) {
    if let Some(data) = surface.data::<Arc<Mutex<SurfaceState>>>() {
        data.lock().expect("surface poisoned").role = role;
    }
}

pub(super) fn set_window(surface: &wl_surface::WlSurface, window: WindowId) {
    if let Some(data) = surface.data::<Arc<Mutex<SurfaceState>>>() {
        data.lock().expect("surface poisoned").window = Some(window);
    }
}

pub(super) fn create_globals(handle: &DisplayHandle) {
    handle.create_global::<CompositorState, wl_compositor::WlCompositor, ()>(4, ());
}

impl GlobalDispatch<wl_compositor::WlCompositor, ()> for CompositorState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wl_compositor::WlCompositor>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for CompositorState {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &wl_compositor::WlCompositor,
        request: wl_compositor::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_compositor::Request::CreateSurface { id } => {
                let (app_id, registry) = match client.get_data::<AppClientData>() {
                    Some(data) => (data.app_id, Some(data.registry.clone())),
                    None => {
                        tracing::warn!("surface 创建时找不到 app client data");
                        (0, None)
                    }
                };
                let surface = Arc::new(Mutex::new(SurfaceState::new(app_id, registry)));
                state
                    .surfaces
                    .lock()
                    .expect("surfaces poisoned")
                    .push(surface.clone());
                data_init.init(id, surface);
            }
            wl_compositor::Request::CreateRegion { id } => {
                data_init.init(id, ());
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_surface::WlSurface, Arc<Mutex<SurfaceState>>> for CompositorState {
    fn request(
        compositor: &mut Self,
        _client: &Client,
        _resource: &wl_surface::WlSurface,
        request: wl_surface::Request,
        data: &Arc<Mutex<SurfaceState>>,
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_surface::Request::Attach { buffer, .. } => {
                data.lock().expect("surface poisoned").pending_attach = Some(buffer);
            }
            wl_surface::Request::SetBufferScale { scale } => {
                data.lock().expect("surface poisoned").scale = scale.clamp(1, 4) as u8;
            }
            wl_surface::Request::Commit => {
                commit_surface(data, compositor);
            }
            wl_surface::Request::Frame { callback } => {
                let callback = data_init.init(callback, ());
                let mut state = data.lock().expect("surface poisoned");
                tracing::debug!(
                    app = state.app_id,
                    pending = state.pending_callbacks.len() + 1,
                    "frame callback registered"
                );
                state.pending_callbacks.push(callback);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_region::WlRegion, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_region::WlRegion,
        _request: wl_region::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_callback::WlCallback,
        _request: <wl_callback::WlCallback as Resource>::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

/// 应用一次 attach/commit，把像素发布到 app 的最新帧。
fn commit_surface(data: &Arc<Mutex<SurfaceState>>, compositor: &CompositorState) {
    let mut state = data.lock().expect("surface poisoned");

    if let Some(attach) = state.pending_attach.take() {
        state.current_buffer = attach;
    }

    // 非主 toplevel（popup/subsurface/裸 surface）不发布画面，但仍要 release，
    // 否则客户端可能因为拿不到 buffer 而卡住。
    if state.role != SurfaceRole::Toplevel {
        if let Some(buffer) = state.current_buffer.take() {
            release_buffer(&buffer);
        }
        return;
    }

    // 取出后清空：buffer 在本轮拷贝完成后会立即 release，避免后续无 attach 的
    // commit 再次读取一个客户端可能已经复用的 buffer。
    let Some(buffer) = state.current_buffer.take() else {
        return;
    };

    let Some(app) = state
        .registry
        .as_ref()
        .and_then(|registry| registry.get(state.app_id))
    else {
        release_buffer(&buffer);
        return;
    };

    // P3：dmabuf 直连。开启零拷贝时跳过 CPU 读回，帧里只带 plane fd，
    // wl_buffer 等编码完成后再释放（FrameRelease drop）。
    let zero_copy = state
        .registry
        .as_ref()
        .is_some_and(|registry| registry.zero_copy());
    if zero_copy
        && let Some(descriptor) = buffer
            .data::<Arc<DmabufData>>()
            .and_then(|data| data.descriptor())
    {
        let scale = state.scale.max(1);
        let pending = PendingFrame {
            width: descriptor.width as usize,
            height: descriptor.height as usize,
            format: descriptor.format,
            transform: 0,
            scale,
            pixels: Vec::new(),
            dmabuf: Some(Arc::new(descriptor)),
            release: Some(Arc::new(FrameRelease::new(buffer.clone()))),
        };
        publish_or_coalesce(&mut state, &app, pending);
        return;
    }

    // wl_shm 与 linux-dmabuf 的 buffer 都走同一条发布路径；两者输出都是
    // 去 padding 的 32 位像素。
    let copied = buffer
        .data::<Arc<BufferData>>()
        .and_then(|data| data.copy_pixels())
        .or_else(|| {
            buffer
                .data::<Arc<DmabufData>>()
                .and_then(|data| data.copy_pixels())
        });

    #[cfg(not(target_env = "musl"))]
    let copied = copied.or_else(|| {
        buffer.data::<Arc<DmabufData>>().and_then(|data| {
            compositor
                .egl
                .as_ref()
                .and_then(|importer| data.egl_pixels(importer))
        })
    });

    let Some((layout, pixels)) = copied else {
        if let Some(data) = buffer.data::<Arc<DmabufData>>() {
            tracing::debug!(
                app = state.app_id,
                has_map = data.has_map(),
                planes = data.plane_count(),
                egl = compositor.egl_available(),
                "dmabuf 读回失败，跳过发布"
            );
        } else {
            tracing::debug!(app = state.app_id, "buffer 布局不可用，跳过发布");
        }
        release_buffer(&buffer);
        return;
    };

    let pending = PendingFrame {
        width: layout.width,
        height: layout.height,
        format: layout.format,
        transform: 0,
        scale: state.scale.max(1),
        pixels,
        dmabuf: None,
        release: None,
    };
    publish_or_coalesce(&mut state, &app, pending);
    release_buffer(&buffer);
}

/// 按窗口 fps 决定立即发布还是 latest-wins 暂存；暂存帧被覆盖时
/// 其 `FrameRelease` 会立即释放 dmabuf 的 wl_buffer。
fn publish_or_coalesce(state: &mut SurfaceState, app: &AppState, pending: PendingFrame) {
    let fps = state
        .window
        .and_then(|window| app.window(window))
        .map(|window| window.config.lock().expect("window config poisoned").fps)
        .unwrap_or_else(|| app.config.lock().expect("app config poisoned").fps)
        .max(1);
    let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
    let now = Instant::now();
    let due = state
        .last_publish
        .map(|last| now.saturating_duration_since(last) >= interval)
        .unwrap_or(true);

    if due {
        let window = state.window;
        publish_pending(state, app, window, pending);
        if let Some(registry) = &state.registry {
            registry.bump();
        }
    } else {
        // latest-wins：旧 pending 直接被覆盖。
        if state.pending_frame.is_some()
            && let Some(id) = state.window
            && let Some(window) = app.window(id)
        {
            window.metrics.record_coalesced();
        }
        state.pending_frame = Some(pending);
    }
}

/// 把 pending 帧写入 app 的最新帧，并推进 serial。
pub(super) fn publish_pending(
    state: &mut SurfaceState,
    app: &AppState,
    window: Option<WindowId>,
    pending: PendingFrame,
) {
    let Some(window_id) = window else {
        return;
    };
    let Some(window) = app.window(window_id) else {
        return;
    };
    let meta = FrameMeta {
        app: state.app_id,
        window: window_id,
        serial: window.next_serial(),
        width: pending.width as u32,
        height: pending.height as u32,
        format: pending.format,
        transform: pending.transform,
        scale: pending.scale,
        pixel_len: pending.pixels.len() as u32,
        codec: litway_protocol::FrameCodec::Raw,
    };
    tracing::debug!(
        app = state.app_id,
        window = window_id,
        serial = meta.serial,
        width = meta.width,
        height = meta.height,
        bytes = meta.pixel_len,
        "frame published"
    );
    // HUD 的 APP publish 阶段；与 encode/network/decode 共享 flow id。
    tracing::event!(
        name: "app_publish",
        target: "litway.trace",
        tracing::Level::TRACE,
        app = state.app_id,
        window = window_id,
        serial = meta.serial,
        width = meta.width,
        height = meta.height,
        bytes = meta.pixel_len,
    );
    window.metrics.record_publish(meta.pixel_len as u64);
    let frame = Arc::new(match pending.dmabuf {
        Some(dmabuf) => Frame::dmabuf(meta, dmabuf, pending.release),
        None => Frame::cpu(meta, pending.pixels.into()),
    });
    window.latest.store(Some(frame.clone()));
    // app.latest 保留给 list/screenshot 兼容：取最近发布的窗口帧。
    app.latest.store(Some(frame));
    state.last_publish = Some(Instant::now());
}

fn release_buffer(buffer: &wl_buffer::WlBuffer) {
    if buffer.is_alive() {
        buffer.release();
    }
}
