//! `wl_compositor`、`wl_surface`、`wl_region` 与 `wl_callback` 的基础实现。
//!
//! SF-2.2.4 在 `commit` 时拷贝当前 buffer、发布到 `AppRegistry` 并发送
//! `wl_buffer.release`。主 toplevel 判定与 frame callback 定时在后续 MF 完善。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_server::protocol::{wl_buffer, wl_callback, wl_compositor, wl_region, wl_surface};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use crate::registry::{AppRegistry, AppState, Frame, FrameRelease, PopupOverlay, WindowState};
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
    Subsurface,
}

/// 输入区域矩形 (x, y, width, height)，surface 本地坐标。
pub(super) type InputRect = (i32, i32, i32, i32);

/// 每个 surface 的可变状态。
pub(super) struct SurfaceState {
    pub app_id: AppId,
    pub registry: Option<Arc<AppRegistry>>,
    pub role: SurfaceRole,
    pub window: Option<WindowId>,
    pub current_buffer: Option<wl_buffer::WlBuffer>,
    pub pending_attach: Option<Option<wl_buffer::WlBuffer>>,
    pub scale: u8,
    /// `wl_surface.set_input_region`：`None` 表示整个 surface，空列表表示
    /// 不接收输入（与协议默认值一致）。
    pub input_region: Option<Vec<InputRect>>,
    /// 最近一次 commit 的 buffer 尺寸，默认输入区域按它裁剪。
    pub last_size: (u32, u32),
    pub pending_callbacks: Vec<wl_callback::WlCallback>,
    pub last_frame_callback: Option<Instant>,
    pub pending_frame: Option<PendingFrame>,
    pub last_publish: Option<Instant>,
    /// 自适应节流：最近一次读取编码耗时的时间与结果。
    pub pacing_sampled_at: Option<Instant>,
    pub pacing_frame_time: Option<Duration>,
    /// 最近一次记录的节流间隔（毫秒），避免均值抖动导致重复日志。
    pub pacing_logged_ms: Option<u128>,
    /// 缓存的每秒帧数（来自 window/app config），每 250ms 重新采样。
    pub fps: u16,
    pub fps_sampled_at: Option<Instant>,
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
            input_region: None,
            last_size: (0, 0),
            pending_callbacks: Vec::new(),
            last_frame_callback: None,
            pending_frame: None,
            last_publish: None,
            pacing_sampled_at: None,
            pacing_frame_time: None,
            pacing_logged_ms: None,
            fps: 60,
            fps_sampled_at: None,
        }
    }
}

/// 由 xdg-shell 设置 surface 角色；toplevel 发布窗口帧，popup 只作为
/// 父窗口上的叠加层参与合成。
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
                data_init.init(id, Arc::new(Mutex::new(Vec::new())));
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
            wl_surface::Request::SetInputRegion { region } => {
                // 简化：region 内容在 set 时立即快照（Wayland 要求 commit 时
                // 生效，但 Chromium 的 bubble 创建后不再修改它）。
                let rects = region
                    .and_then(|region| region.data::<Arc<Mutex<Vec<InputRect>>>>().cloned())
                    .map(|rects| rects.lock().expect("region poisoned").clone());
                data.lock().expect("surface poisoned").input_region = rects;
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

impl Dispatch<wl_region::WlRegion, Arc<Mutex<Vec<InputRect>>>> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_region::WlRegion,
        request: wl_region::Request,
        data: &Arc<Mutex<Vec<InputRect>>>,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_region::Request::Add {
                x,
                y,
                width,
                height,
            } => data.lock().expect("region poisoned").push((x, y, width, height)),
            // 仅支持整块移除（Chromium 只做 Add，不需要精确布尔运算）。
            wl_region::Request::Subtract {
                x,
                y,
                width,
                height,
            } => data
                .lock()
                .expect("region poisoned")
                .retain(|rect| *rect != (x, y, width, height)),
            wl_region::Request::Destroy => {}
            _ => {}
        }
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

    let unmapped = matches!(state.pending_attach, Some(None));
    if let Some(attach) = state.pending_attach.take() {
        state.current_buffer = attach;
    }

    // 取出后清空：buffer 在本轮拷贝完成后会立即 release，避免后续无 attach 的
    // commit 再次读取一个客户端可能已经复用的 buffer。
    let Some(buffer) = state.current_buffer.take() else {
        // 辅助 tooltip 通过 attach(null) 隐藏时，父窗口上的叠加层也要撤掉。
        if unmapped
            && state.role == SurfaceRole::Toplevel
            && let Some(window_id) = state.window
            && let Some(app) = state
                .registry
                .as_ref()
                .and_then(|registry| registry.get(state.app_id))
            && app
                .window(window_id)
                .is_some_and(|window| window.is_auxiliary_candidate())
        {
            clear_auxiliary_overlay(&state, &app, window_id);
        }
        return;
    };

    // 记录 surface 尺寸：默认（无限）输入区域按实际大小裁剪。
    if let Some(data) = buffer.data::<Arc<BufferData>>() {
        state.last_size = (data.width as u32, data.height as u32);
    } else if let Some(data) = buffer.data::<Arc<DmabufData>>() {
        state.last_size = data.dimensions();
    }

    // popup 不再创建独立窗口，像素直接叠加到父窗口帧上。
    if state.role == SurfaceRole::Popup {
        commit_popup_surface(&state, compositor, &buffer);
        release_buffer(&buffer);
        return;
    }

    // subsurface 同样作为父窗口帧的叠加层参与编码/显示。
    if state.role == SurfaceRole::Subsurface {
        commit_subsurface(&state, compositor, &buffer);
        release_buffer(&buffer);
        return;
    }

    // 裸 surface 不发布画面，但也要 release，否则客户端可能拿不到 buffer。
    if state.role != SurfaceRole::Toplevel {
        release_buffer(&buffer);
        return;
    }

    let Some(app) = state
        .registry
        .as_ref()
        .and_then(|registry| registry.get(state.app_id))
    else {
        release_buffer(&buffer);
        return;
    };

    // 有 popup/subsurface 叠加时不能走 dmabuf 直连，否则编码路径拿不到
    // 可合成的 CPU 像素；等叠加层关闭后的下一帧再恢复零拷贝。
    let has_overlays = state
        .window
        .and_then(|window| app.window(window))
        .is_some_and(|window| window.has_overlays());

    // P3：dmabuf 直连。开启零拷贝时跳过 CPU 读回，帧里只带 plane fd，
    // wl_buffer 等编码完成后再释放（FrameRelease drop）。
    let zero_copy = state
        .registry
        .as_ref()
        .is_some_and(|registry| registry.zero_copy());
    if zero_copy
        && !has_overlays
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

    let Some((layout, pixels)) = read_buffer_pixels(&buffer, compositor) else {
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

/// 读取 wl_shm / linux-dmabuf buffer 的 CPU 像素；两者输出都是去 padding
/// 的 32 位像素。
fn read_buffer_pixels(
    buffer: &wl_buffer::WlBuffer,
    compositor: &CompositorState,
) -> Option<(super::shm::Layout, Vec<u8>)> {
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

    copied
}

/// popup commit：裁剪到 popup window geometry，再叠加到父窗口基础帧上。
fn commit_popup_surface(
    state: &SurfaceState,
    compositor: &CompositorState,
    buffer: &wl_buffer::WlBuffer,
) {
    let Some(popup_window) = state.window else {
        return;
    };
    let popup = compositor
        .popups
        .lock()
        .expect("popups poisoned")
        .get(&popup_window)
        .map(|popup| (popup.root, popup.position, popup.geometry));
    let Some((root, position, geometry)) = popup else {
        tracing::debug!(
            app = state.app_id,
            popup_window,
            "popup 已销毁，丢弃 commit"
        );
        return;
    };
    let Some(app) = state
        .registry
        .as_ref()
        .and_then(|registry| registry.get(state.app_id))
    else {
        return;
    };
    let Some(parent) = app.window(root) else {
        return;
    };

    // popup 必须 CPU 读回：零拷贝 dmabuf 无法和父窗口帧做像素级合成。
    let Some((layout, pixels)) = read_buffer_pixels(buffer, compositor) else {
        tracing::debug!(app = state.app_id, popup_window, "popup buffer 读回失败");
        return;
    };
    let (width, height, pixels, _) =
        crop_to_window_geometry(layout.width, layout.height, pixels, geometry);
    parent.set_popup_overlay(
        popup_window,
        PopupOverlay {
            position,
            width: width as u32,
            height: height as u32,
            format: layout.format,
            pixels: pixels.into(),
        },
    );
    if let Some(registry) = &state.registry {
        registry.bump();
    }
    tracing::debug!(
        app = state.app_id,
        parent = root,
        popup = popup_window,
        x = position.0,
        y = position.1,
        width,
        height,
        "popup 已合成到父窗口"
    );
}

/// subsurface commit：按 set_position 叠加到父 toplevel 的 base 帧上。
///
/// 简化实现：sync/desync 都立即生效；位置相对父 surface，换算到父窗口
/// 可见区域坐标（父窗口帧已按 window geometry 裁剪）。
fn commit_subsurface(
    state: &SurfaceState,
    compositor: &CompositorState,
    buffer: &wl_buffer::WlBuffer,
) {
    let Some(subsurface_window) = state.window else {
        return;
    };
    let record = compositor
        .subsurfaces
        .lock()
        .expect("subsurfaces poisoned")
        .get(&subsurface_window)
        .map(|subsurface| (subsurface.parent, subsurface.position));
    let Some((parent, position)) = record else {
        tracing::debug!(
            app = state.app_id,
            subsurface_window,
            "subsurface 已销毁，丢弃 commit"
        );
        return;
    };
    let Some((root, origin)) = compositor.subsurface_root(parent) else {
        return;
    };
    let Some(app) = state
        .registry
        .as_ref()
        .and_then(|registry| registry.get(state.app_id))
    else {
        return;
    };
    let Some(parent_window) = app.window(root) else {
        return;
    };

    let Some((layout, pixels)) = read_buffer_pixels(buffer, compositor) else {
        tracing::debug!(
            app = state.app_id,
            subsurface_window,
            "subsurface buffer 读回失败"
        );
        return;
    };
    parent_window.set_subsurface_overlay(
        subsurface_window,
        PopupOverlay {
            position: (origin.0 + position.0, origin.1 + position.1),
            width: layout.width as u32,
            height: layout.height as u32,
            format: layout.format,
            pixels: pixels.into(),
        },
    );
    if let Some(registry) = &state.registry {
        registry.bump();
    }
    tracing::debug!(
        app = state.app_id,
        parent = root,
        subsurface = subsurface_window,
        x = origin.0 + position.0,
        y = origin.1 + position.1,
        width = layout.width,
        height = layout.height,
        "subsurface 已合成到父窗口"
    );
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
    let PendingFrame {
        width: buffer_width,
        height: buffer_height,
        format,
        transform,
        scale,
        pixels,
        dmabuf,
        release,
    } = pending;
    // xdg_surface.set_window_geometry 定义可见区域；surface buffer 可能带
    // 阴影/边距，client 只应显示 geometry 部分。
    let (width, height, pixels, frame_origin) =
        crop_to_window_geometry(buffer_width, buffer_height, pixels, window.geometry());
    // client 显示的是裁剪后的帧，输入坐标要加回裁剪偏移才能得到
    // surface 本地坐标。
    window.set_frame_origin(frame_origin);
    let meta = FrameMeta {
        app: state.app_id,
        window: window_id,
        serial: window.next_serial(),
        width: width as u32,
        height: height as u32,
        format,
        transform,
        scale,
        pixel_len: pixels.len() as u32,
        codec: litway_protocol::FrameCodec::Raw,
    };
    if window.is_auxiliary_candidate() {
        publish_auxiliary(
            state, app, &window, window_id, format, width, height, &pixels,
        );
        return;
    }
    tracing::debug!(
        app = state.app_id,
        window = window_id,
        serial = meta.serial,
        width = meta.width,
        height = meta.height,
        bytes = meta.pixel_len,
        origin = ?frame_origin,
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
    let frame = Arc::new(match dmabuf {
        Some(dmabuf) => Frame::dmabuf(meta, dmabuf, release),
        None => Frame::cpu(meta, pixels.into()),
    });
    // base 保留未叠加 popup 的版本；publish_frame 会按需合成 latest。
    window.publish_frame(frame);
    // app.latest 保留给 list/screenshot 兼容：取最近发布的窗口帧。
    if let Some(latest) = window.latest.load_full() {
        app.latest.store(Some(latest));
    }
    state.last_publish = Some(Instant::now());
}

/// tooltip 相对指针的垂直偏移（像素）。
const TOOLTIP_OFFSET_Y: u32 = 20;
/// 从整屏辅助 surface 裁 tooltip 时保留的横向内边距。
const TOOLTIP_PADDING_X: usize = 9;
/// 从整屏辅助 surface 裁 tooltip 时保留的纵向内边距。
const TOOLTIP_PADDING_Y: usize = 6;

/// 发布辅助 toplevel（Chromium 的 tooltip 窗口）。
///
/// 这类窗口不创建独立本地窗口：把内容叠加到父窗口的指针位置。
/// Chromium 把 tooltip 画在一整块统一背景的 surface 上（最外圈还有 1px
/// 窗口描边），文本位置由 Chromium 自己决定；这里按内容包围盒裁出
/// tooltip 区域，尺寸与父窗口大小无关（最大化/全屏时同样适用）。
fn publish_auxiliary(
    state: &SurfaceState,
    app: &AppState,
    window: &WindowState,
    window_id: WindowId,
    format: PixelFormat,
    width: usize,
    height: usize,
    pixels: &[u8],
) {
    let Some(parent) = app
        .windows()
        .into_iter()
        .filter(|candidate| candidate.id != window_id && !candidate.is_auxiliary_candidate())
        .max_by_key(|candidate| {
            let (width, height) = candidate.frame_size();
            u64::from(width) * u64::from(height)
        })
    else {
        return;
    };
    if let Some(old_parent) = window.aux_parent()
        && old_parent != parent.id
        && let Some(old_parent) = app.window(old_parent)
    {
        old_parent.remove_popup_overlay(window_id);
    }
    window.set_aux_parent(Some(parent.id));

    let (parent_width, parent_height) = parent.frame_size();
    let tooltip = extract_tooltip(format, width, height, pixels);

    // 没有指针位置时不猜测位置，宁可不显示。
    let pointer = app
        .last_pointer()
        .filter(|(pointer_window, _, _)| *pointer_window == parent.id);

    let overlay = pointer.zip(tooltip).map(
        |((_, pointer_x, pointer_y), (tip_width, tip_height, tip_pixels))| {
            let x = (pointer_x.max(0.0) as u32).min(parent_width.saturating_sub(tip_width));
            let y = ((pointer_y.max(0.0) as u32) + TOOLTIP_OFFSET_Y)
                .min(parent_height.saturating_sub(tip_height));
            (x as i32, y as i32, tip_width, tip_height, tip_pixels)
        },
    );

    if let Some((x, y, tip_width, tip_height, tip_pixels)) = overlay {
        parent.set_popup_overlay(
            window_id,
            PopupOverlay {
                position: (x, y),
                width: tip_width,
                height: tip_height,
                format,
                pixels: tip_pixels.into(),
            },
        );
        tracing::debug!(
            window = window_id,
            parent = parent.id,
            x,
            y,
            width = tip_width,
            height = tip_height,
            "tooltip 已叠加到父窗口"
        );
    } else {
        parent.remove_popup_overlay(window_id);
    }
    if let Some(registry) = &state.registry {
        registry.bump();
    }
}

/// 辅助 tooltip 通过 `attach(null)` 隐藏时清掉父窗口上的叠加层。
fn clear_auxiliary_overlay(state: &SurfaceState, app: &AppState, window_id: WindowId) {
    let Some(window) = app.window(window_id) else {
        return;
    };
    let Some(parent) = window.aux_parent().and_then(|parent| app.window(parent)) else {
        return;
    };
    if parent.remove_popup_overlay(window_id)
        && let Some(registry) = &state.registry
    {
        registry.bump();
    }
}

/// 从辅助 surface 中裁出 tooltip 区域。
///
/// 取采样众数作为背景色，忽略最外圈 1px 描边，剩下的差异像素就是
/// tooltip 内容；按内容包围盒加内边距裁剪。没有内容时返回 `None`
/// （tooltip 已隐藏）。判断完全不依赖 surface/父窗口尺寸，最大化或
/// 全屏时行为一致。
fn extract_tooltip(
    format: PixelFormat,
    width: usize,
    height: usize,
    pixels: &[u8],
) -> Option<(u32, u32, Vec<u8>)> {
    if !matches!(format, PixelFormat::Argb8888 | PixelFormat::Abgr8888)
        || width < 3
        || height < 3
        || pixels.len() != width.checked_mul(height)?.checked_mul(4)?
    {
        return None;
    }
    let stride = (width.min(height) / 32).max(1);
    let mut counts: HashMap<[u8; 4], usize> = HashMap::new();
    for y in (0..height).step_by(stride) {
        for x in (0..width).step_by(stride) {
            let index = (y * width + x) * 4;
            let mut pixel = [0u8; 4];
            pixel.copy_from_slice(&pixels[index..index + 4]);
            *counts.entry(pixel).or_default() += 1;
        }
    }
    let background = *counts.iter().max_by_key(|(_, count)| **count)?.0;

    let (mut min_x, mut min_y) = (usize::MAX, usize::MAX);
    let (mut max_x, mut max_y) = (0usize, 0usize);
    for y in 1..height - 1 {
        for x in 1..width - 1 {
            let index = (y * width + x) * 4;
            if pixels[index..index + 4] == background {
                continue;
            }
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
    }
    if min_x > max_x || min_y > max_y {
        return None;
    }

    let left = min_x.saturating_sub(TOOLTIP_PADDING_X);
    let top = min_y.saturating_sub(TOOLTIP_PADDING_Y);
    let right = (max_x + TOOLTIP_PADDING_X).min(width - 1);
    let bottom = (max_y + TOOLTIP_PADDING_Y).min(height - 1);
    let tip_width = right - left + 1;
    let tip_height = bottom - top + 1;
    let mut cropped = Vec::with_capacity(tip_width * tip_height * 4);
    for row in top..=bottom {
        let start = (row * width + left) * 4;
        cropped.extend_from_slice(&pixels[start..start + tip_width * 4]);
    }
    Some((tip_width as u32, tip_height as u32, cropped))
}

/// 按 window geometry 裁剪 32 位像素；geometry 越界时保持原图。
///
/// 返回裁剪后帧左上角对应的 surface 坐标（未裁剪时为 `(0, 0)`）。
fn crop_to_window_geometry(
    width: usize,
    height: usize,
    pixels: Vec<u8>,
    geometry: (i32, i32, u32, u32),
) -> (usize, usize, Vec<u8>, (i32, i32)) {
    let (x, y, crop_w, crop_h) = (
        geometry.0.max(0) as usize,
        geometry.1.max(0) as usize,
        geometry.2 as usize,
        geometry.3 as usize,
    );
    if crop_w == 0
        || crop_h == 0
        || x + crop_w > width
        || y + crop_h > height
        || pixels.len() != width * height * 4
    {
        return (width, height, pixels, (0, 0));
    }
    if (x, y, crop_w, crop_h) == (0, 0, width, height) {
        return (width, height, pixels, (0, 0));
    }
    let mut out = vec![0u8; crop_w * crop_h * 4];
    for row in 0..crop_h {
        let src = ((y + row) * width + x) * 4;
        let dst = row * crop_w * 4;
        out[dst..dst + crop_w * 4].copy_from_slice(&pixels[src..src + crop_w * 4]);
    }
    (crop_w, crop_h, out, (x as i32, y as i32))
}

fn release_buffer(buffer: &wl_buffer::WlBuffer) {
    if buffer.is_alive() {
        buffer.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crops_pixels_to_window_geometry() {
        // 4x4 像素，每像素 4 字节，按 (1,1,2,2) 裁剪。
        let pixels: Vec<u8> = (0..4 * 4 * 4).map(|n| n as u8).collect();
        let (width, height, cropped, origin) = crop_to_window_geometry(4, 4, pixels, (1, 1, 2, 2));
        assert_eq!((width, height), (2, 2));
        assert_eq!(origin, (1, 1));
        assert_eq!(cropped.len(), 2 * 2 * 4);
        // 原 (1,1) 像素 → 裁剪后 (0,0)。
        assert_eq!(&cropped[0..4], &[20, 21, 22, 23]);
        assert_eq!(&cropped[4..8], &[24, 25, 26, 27]);
    }

    #[test]
    fn invalid_geometry_keeps_frame() {
        let pixels = vec![7u8; 4 * 4 * 4];
        let (width, height, kept, origin) = crop_to_window_geometry(4, 4, pixels, (3, 3, 2, 2));
        assert_eq!((width, height), (4, 4));
        assert_eq!(origin, (0, 0));
        assert_eq!(kept.len(), 4 * 4 * 4);
    }

    /// 构造整屏辅助 tooltip 的 buffer：统一半透明黑背景 + 1px 白描边。
    fn fullscreen_tooltip_buffer(width: usize, height: usize) -> Vec<u8> {
        let mut pixels = vec![0u8; width * height * 4];
        for (index, pixel) in pixels.chunks_exact_mut(4).enumerate() {
            let (x, y) = (index % width, index / width);
            let border = x == 0 || y == 0 || x == width - 1 || y == height - 1;
            pixel.copy_from_slice(if border {
                &[255, 255, 255, 255]
            } else {
                &[0, 0, 0, 204]
            });
        }
        pixels
    }

    fn paint_text(
        pixels: &mut [u8],
        width: usize,
        x: usize,
        y: usize,
        text_width: usize,
        text_height: usize,
    ) {
        for row in y..y + text_height {
            for column in x..x + text_width {
                let index = (row * width + column) * 4;
                pixels[index..index + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
    }

    #[test]
    fn crops_text_from_auxiliary_surface() {
        let (width, height) = (60, 40);
        let mut pixels = fullscreen_tooltip_buffer(width, height);
        // 文本 3x2，位于 (10..12, 12..13)。
        paint_text(&mut pixels, width, 10, 12, 3, 2);
        let (tip_width, tip_height, cropped) =
            extract_tooltip(PixelFormat::Abgr8888, width, height, &pixels).expect("tooltip");

        // 文本包围盒 + 内边距（横 9、纵 6）；最外圈描边不参与。
        assert_eq!((tip_width, tip_height), (21, 14));
        assert_eq!(cropped.len(), 21 * 14 * 4);
        // 裁剪区域左上角对应原 (1, 6)；文本像素在裁剪后的 (9, 6) 开始。
        let index = (6 * 21 + 9) * 4;
        assert_eq!(&cropped[index..index + 4], &[255, 255, 255, 255]);
    }

    #[test]
    fn empty_auxiliary_surface_is_none() {
        let (width, height) = (60, 40);
        let pixels = fullscreen_tooltip_buffer(width, height);
        // 只有背景和 1px 描边时视为隐藏。
        assert!(extract_tooltip(PixelFormat::Abgr8888, width, height, &pixels).is_none());
        // 全透明 buffer 同样视为隐藏。
        let transparent = vec![0u8; width * height * 4];
        assert!(extract_tooltip(PixelFormat::Abgr8888, width, height, &transparent).is_none());
    }

    #[test]
    fn crops_small_auxiliary_surface() {
        // 小 surface（32x20）只有一段文本，结果按文本 + 内边距裁剪。
        let (width, height) = (32, 20);
        let mut pixels = vec![0u8; width * height * 4];
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&[0, 0, 0, 204]);
        }
        paint_text(&mut pixels, width, 5, 8, 2, 1);
        let (tip_width, tip_height, _) =
            extract_tooltip(PixelFormat::Argb8888, width, height, &pixels).expect("tooltip");
        // 文本 2x1 → 横向被左边界夹紧后 16px，纵向 1+12=13px。
        assert_eq!((tip_width, tip_height), (16, 13));
    }
}
