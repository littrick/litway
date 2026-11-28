//! `wl_seat` 与 `wl_subcompositor` 的最小 stub。
//!
//! 本阶段不处理输入：seat 的 capabilities 为空；subsurface 只保证协议不报错，
//! 其内容不参与截图。

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::AsFd;
use std::sync::{Arc, Mutex};

use nix::sys::memfd::{MFdFlags, memfd_create};
use wayland_protocols::wp::cursor_shape::v1::server::{
    wp_cursor_shape_device_v1, wp_cursor_shape_manager_v1,
};
use wayland_server::protocol::{
    wl_keyboard, wl_pointer, wl_seat, wl_subcompositor, wl_subsurface, wl_touch,
};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use litway_protocol::{AppId, CursorShape, WindowId};

use super::state::{AppClientData, CompositorState, SubsurfaceRecord};
use super::surface::{SurfaceRole, SurfaceState, set_role, set_window};

pub(super) fn create_globals(handle: &DisplayHandle) {
    handle.create_global::<CompositorState, wl_seat::WlSeat, ()>(5, ());
    handle.create_global::<CompositorState, wl_subcompositor::WlSubcompositor, ()>(1, ());
    handle
        .create_global::<CompositorState, wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, ()>(
            1,
            (),
        );
}

impl GlobalDispatch<wl_seat::WlSeat, ()> for CompositorState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wl_seat::WlSeat>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let seat = data_init.init(resource, ());
        seat.capabilities(wl_seat::Capability::Pointer | wl_seat::Capability::Keyboard);
        seat.name("litway-seat".to_string());
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for CompositorState {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &wl_seat::WlSeat,
        request: wl_seat::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_seat::Request::GetPointer { id } => {
                let pointer = data_init.init(id, ());
                if let Some(data) = client.get_data::<super::state::AppClientData>() {
                    state
                        .apps
                        .lock()
                        .expect("app handles poisoned")
                        .entry(data.app_id)
                        .or_default()
                        .pointer = Some(pointer);
                }
            }
            wl_seat::Request::GetKeyboard { id } => {
                let keyboard = data_init.init(id, ());
                send_keymap(&keyboard);
                if let Some(data) = client.get_data::<super::state::AppClientData>() {
                    state
                        .apps
                        .lock()
                        .expect("app handles poisoned")
                        .entry(data.app_id)
                        .or_default()
                        .keyboard = Some(keyboard);
                }
            }
            wl_seat::Request::GetTouch { id } => {
                data_init.init(id, ());
            }
            wl_seat::Request::Release => {}
            _ => {}
        }
    }
}

const KEYMAP: &str = include_str!("../keymap.xkb");

fn send_keymap(keyboard: &wl_keyboard::WlKeyboard) {
    let Ok(fd) = memfd_create(
        "litway-keymap",
        MFdFlags::MFD_CLOEXEC | MFdFlags::MFD_ALLOW_SEALING,
    ) else {
        tracing::warn!("failed to create keymap memfd");
        return;
    };
    let mut file = File::from(fd);
    if file.write_all(KEYMAP.as_bytes()).is_err() || file.seek(SeekFrom::Start(0)).is_err() {
        tracing::warn!("failed to write keymap");
        return;
    }
    keyboard.keymap(
        wl_keyboard::KeymapFormat::XkbV1,
        file.as_fd(),
        KEYMAP.len() as u32,
    );
    keyboard.repeat_info(25, 600);
}

impl Dispatch<wl_pointer::WlPointer, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_pointer::WlPointer,
        _request: wl_pointer::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_keyboard::WlKeyboard,
        _request: wl_keyboard::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl Dispatch<wl_touch::WlTouch, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_touch::WlTouch,
        _request: wl_touch::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

impl GlobalDispatch<wl_subcompositor::WlSubcompositor, ()> for CompositorState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wl_subcompositor::WlSubcompositor>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

/// wl_subsurface 对象保存的上下文。
pub(super) struct SubsurfaceState {
    pub window: WindowId,
}

impl Dispatch<wl_subcompositor::WlSubcompositor, ()> for CompositorState {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &wl_subcompositor::WlSubcompositor,
        request: wl_subcompositor::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_subcompositor::Request::GetSubsurface {
            id,
            surface,
            parent,
        } = request
        {
            let parent_window = parent
                .data::<Arc<Mutex<SurfaceState>>>()
                .and_then(|state| state.lock().expect("surface poisoned").window);
            let window = state.registry.alloc_window_id();
            let root = parent_window
                .and_then(|parent| state.subsurface_root(parent).map(|(root, _)| root))
                .or(parent_window)
                .unwrap_or(0);
            set_role(&surface, SurfaceRole::Subsurface);
            set_window(&surface, window);
            // 即使父 surface 还没有窗口（测试/未映射 surface），也必须
            // 初始化 wl_subsurface 对象，否则 libwayland 会视为协议错误。
            if let Some(parent_window) = parent_window {
                state
                    .subsurfaces
                    .lock()
                    .expect("subsurfaces poisoned")
                    .insert(
                        window,
                        SubsurfaceRecord {
                            parent: parent_window,
                            root,
                            position: (0, 0),
                            sync: true,
                        },
                    );
            } else {
                tracing::warn!("get_subsurface 的父 surface 尚未关联窗口");
            }
            // 记录 surface，输入命中测试/pointer focus 需要按 window 查回 surface。
            if let Some(data) = client.get_data::<AppClientData>() {
                state
                    .window_surfaces
                    .lock()
                    .expect("window surfaces poisoned")
                    .insert(window, (data.app_id, surface.clone()));
            }
            let resource = data_init.init(id, SubsurfaceState { window });
            state
                .subsurface_resources
                .lock()
                .expect("subsurface resources poisoned")
                .insert(window, resource);
            tracing::debug!(window, parent = ?parent_window, root, "wl_subsurface 已关联父窗口");
        }
    }
}

impl Dispatch<wl_subsurface::WlSubsurface, SubsurfaceState> for CompositorState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &wl_subsurface::WlSubsurface,
        request: wl_subsurface::Request,
        data: &SubsurfaceState,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_subsurface::Request::SetPosition { x, y } => {
                if let Some(subsurface) = state
                    .subsurfaces
                    .lock()
                    .expect("subsurfaces poisoned")
                    .get_mut(&data.window)
                {
                    subsurface.position = (x, y);
                }
            }
            wl_subsurface::Request::SetSync => {
                if let Some(subsurface) = state
                    .subsurfaces
                    .lock()
                    .expect("subsurfaces poisoned")
                    .get_mut(&data.window)
                {
                    subsurface.sync = true;
                }
            }
            wl_subsurface::Request::SetDesync => {
                if let Some(subsurface) = state
                    .subsurfaces
                    .lock()
                    .expect("subsurfaces poisoned")
                    .get_mut(&data.window)
                {
                    subsurface.sync = false;
                }
            }
            // 叠放顺序暂按创建顺序；popup/subsurface 的常见用法不依赖显式
            // place_above/below。
            wl_subsurface::Request::PlaceAbove { .. }
            | wl_subsurface::Request::PlaceBelow { .. } => {}
            wl_subsurface::Request::Destroy => state.destroy_subsurface(data.window),
            _ => {}
        }
    }
}

/// cursor-shape device 的上下文：记录它属于哪个 app，避免把别的 app 的
/// set_shape 应用到当前 pointer focus。
pub(super) struct CursorShapeDevice {
    app_id: AppId,
}

impl GlobalDispatch<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, ()> for CompositorState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<wp_cursor_shape_manager_v1::WpCursorShapeManagerV1, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        client: &Client,
        _resource: &wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
        request: wp_cursor_shape_manager_v1::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wp_cursor_shape_manager_v1::Request::GetPointer {
            cursor_shape_device,
            ..
        } = request
        {
            let app_id = client
                .get_data::<AppClientData>()
                .map(|data| data.app_id)
                .unwrap_or(0);
            data_init.init(cursor_shape_device, CursorShapeDevice { app_id });
        }
    }
}

impl Dispatch<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1, CursorShapeDevice>
    for CompositorState
{
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &wp_cursor_shape_device_v1::WpCursorShapeDeviceV1,
        request: wp_cursor_shape_device_v1::Request,
        data: &CursorShapeDevice,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if let wp_cursor_shape_device_v1::Request::SetShape { shape, .. } = request {
            let Some((app_id, focus)) =
                *state.pointer_focus.lock().expect("pointer focus poisoned")
            else {
                return;
            };
            if app_id != data.app_id {
                return;
            }
            // popup/submass 的 surface 没有 WindowState；光标样式作用于
            // 最终承载画面的 root toplevel 本地窗口。
            let root = state.cursor_root_window(focus);
            let Some((_, window)) = state.registry.find_window(root) else {
                return;
            };
            let shape = cursor_shape_from_wayland(shape.into());
            if window.set_cursor_shape(shape) {
                state.registry.bump();
                tracing::debug!(window = root, ?shape, "wp_cursor_shape.set_shape");
            }
        }
    }
}

/// `wp_cursor_shape_device_v1.shape` 枚举值 → litway 协议枚举。
fn cursor_shape_from_wayland(value: u32) -> CursorShape {
    match value {
        2 => CursorShape::ContextMenu,
        3 => CursorShape::Help,
        4 => CursorShape::Pointer,
        5 => CursorShape::Progress,
        6 => CursorShape::Wait,
        7 => CursorShape::Cell,
        8 => CursorShape::Crosshair,
        9 => CursorShape::Text,
        10 => CursorShape::VerticalText,
        11 => CursorShape::Alias,
        12 => CursorShape::Copy,
        13 => CursorShape::Move,
        14 => CursorShape::NoDrop,
        15 => CursorShape::NotAllowed,
        16 => CursorShape::Grab,
        17 => CursorShape::Grabbing,
        18 => CursorShape::EResize,
        19 => CursorShape::NResize,
        20 => CursorShape::NeResize,
        21 => CursorShape::NwResize,
        22 => CursorShape::SResize,
        23 => CursorShape::SeResize,
        24 => CursorShape::SwResize,
        25 => CursorShape::WResize,
        26 => CursorShape::EwResize,
        27 => CursorShape::NsResize,
        28 => CursorShape::NeswResize,
        29 => CursorShape::NwseResize,
        30 => CursorShape::ColResize,
        31 => CursorShape::RowResize,
        32 => CursorShape::AllScroll,
        33 => CursorShape::ZoomIn,
        34 => CursorShape::ZoomOut,
        _ => CursorShape::Default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_cursor_shapes_map_to_protocol_enum() {
        assert_eq!(cursor_shape_from_wayland(1), CursorShape::Default);
        assert_eq!(cursor_shape_from_wayland(4), CursorShape::Pointer);
        assert_eq!(cursor_shape_from_wayland(9), CursorShape::Text);
        assert_eq!(cursor_shape_from_wayland(18), CursorShape::EResize);
        assert_eq!(cursor_shape_from_wayland(34), CursorShape::ZoomOut);
        assert_eq!(cursor_shape_from_wayland(0), CursorShape::Default);
    }
}
