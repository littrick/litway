//! xdg-shell 的最小服务端实现。
//!
//! SF-2.3.1 先提供 `xdg_wm_base` / `xdg_surface` / `xdg_positioner` 的对象骨架；
//! SF-2.3.2 补 `xdg_toplevel` 的 configure 与元信息；SF-2.3.3 补 popup。

use std::sync::{Arc, Mutex};

use wayland_protocols::xdg::shell::server::{
    xdg_popup, xdg_positioner, xdg_surface, xdg_toplevel, xdg_wm_base,
};
use wayland_server::protocol::wl_surface;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use crate::registry::{AppRegistry, WindowRequest, WindowSyncState};
use litway_protocol::{AppId, WindowId};

use super::state::{AppClientData, CompositorState};
use super::surface::{SurfaceRole, set_role, set_window};

/// `xdg_wm_base` 全局。
pub(super) fn create_globals(handle: &DisplayHandle) {
    handle.create_global::<CompositorState, xdg_wm_base::XdgWmBase, ()>(5, ());
}

/// xdg_surface 保存的上下文。
pub(super) struct XdgSurfaceState {
    pub surface: wl_surface::WlSurface,
    pub app_id: AppId,
    pub registry: Option<Arc<AppRegistry>>,
}

/// xdg_positioner 的约束参数。
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct PositionerState {
    pub width: i32,
    pub height: i32,
    pub anchor_rect: (i32, i32, i32, i32),
    /// xdg_positioner.anchor（0..=8）。
    pub anchor: u32,
    /// xdg_positioner.gravity（0..=8）。
    pub gravity: u32,
    /// xdg_positioner.constraint_adjustment 位掩码。
    pub constraint: u32,
    pub offset: (i32, i32),
}

/// popup 的对象上下文，用于关闭时清理窗口。
pub(super) struct PopupState {
    pub window: WindowId,
    pub parent: WindowId,
}

/// popup 的呈现与输入状态；不再对应独立 client 窗口。
pub(super) struct PopupRecord {
    /// 直接父对象（toplevel 或另一个 popup）。
    pub parent: WindowId,
    /// 最终承载合成画面的 toplevel 窗口。
    pub root: WindowId,
    /// 相对 root 可见区域左上角的坐标（物理像素）。
    pub position: (i32, i32),
    /// xdg_surface.set_window_geometry：surface buffer 内的可见区域。
    pub geometry: (i32, i32, u32, u32),
    /// 是否调用过 xdg_popup.grab；grab 期间键盘焦点在 popup 上。
    pub grabbed: bool,
}

/// 水平镜像 anchor/gravity：left ↔ right，center/top/bottom 不变。
fn flip_horizontal(value: u32) -> u32 {
    match value {
        3 => 4,
        4 => 3,
        5 => 7,
        6 => 8,
        7 => 5,
        8 => 6,
        _ => value,
    }
}

/// 垂直镜像 anchor/gravity：top ↔ bottom，center/left/right 不变。
fn flip_vertical(value: u32) -> u32 {
    match value {
        1 => 2,
        2 => 1,
        5 => 6,
        6 => 5,
        7 => 8,
        8 => 7,
        _ => value,
    }
}

impl PositionerState {
    fn anchor_point(anchor: u32, ax: i32, ay: i32, aw: i32, ah: i32) -> (i32, i32) {
        match anchor {
            1 => (ax + aw / 2, ay),      // top
            2 => (ax + aw / 2, ay + ah), // bottom
            3 => (ax, ay + ah / 2),      // left
            4 => (ax + aw, ay + ah / 2), // right
            5 => (ax, ay),               // top_left
            6 => (ax, ay + ah),          // bottom_left
            7 => (ax + aw, ay),          // top_right
            8 => (ax + aw, ay + ah),     // bottom_right
            _ => (ax + aw / 2, ay + ah / 2),
        }
    }

    fn gravity_offset(&self, gravity: u32) -> (i32, i32) {
        match gravity {
            1 => (-self.width / 2, -self.height),     // top
            2 => (-self.width / 2, 0),                // bottom
            3 => (-self.width, -self.height / 2),     // left
            4 => (0, -self.height / 2),               // right
            5 => (-self.width, -self.height),         // top_left
            6 => (-self.width, 0),                    // bottom_left
            7 => (0, -self.height),                   // top_right
            8 => (0, 0),                              // bottom_right
            _ => (-self.width / 2, -self.height / 2), // center
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn raw_position(
        &self,
        anchor: u32,
        gravity: u32,
        ax: i32,
        ay: i32,
        aw: i32,
        ah: i32,
        origin: (i32, i32),
    ) -> (i32, i32) {
        let (anchor_x, anchor_y) = Self::anchor_point(anchor, ax, ay, aw, ah);
        let (dx, dy) = self.gravity_offset(gravity);
        (
            origin.0 + anchor_x + dx + self.offset.0,
            origin.1 + anchor_y + dy + self.offset.1,
        )
    }

    /// 计算 popup 在 root 可见区域内的绝对位置。
    ///
    /// `parent_width/height` 是 anchor rect 的坐标系尺寸（直接父对象
    /// 的 window geometry）；`bounds_width/height` 是 root 可见区域，
    /// 用于 flip/slide；`origin` 是直接父对象 surface 原点在 root 中的
    /// 坐标。未设置 anchor rect 时退回整个父窗口。
    ///
    /// 按协议优先级实现 flip_x/flip_y 与 slide_x/slide_y；resize 暂不
    /// 模拟（flip 后仍放不下时交给 slide 夹紧）。
    pub(super) fn popup_position(
        &self,
        parent_width: i32,
        parent_height: i32,
        bounds_width: i32,
        bounds_height: i32,
        origin: (i32, i32),
    ) -> (i32, i32) {
        let (mut ax, mut ay, mut aw, mut ah) = self.anchor_rect;
        if aw <= 0 || ah <= 0 {
            (ax, ay, aw, ah) = (0, 0, parent_width.max(1), parent_height.max(1));
        }

        let (mut x, mut y) = self.raw_position(self.anchor, self.gravity, ax, ay, aw, ah, origin);

        // constraint_adjustment 优先级：flip → slide → resize。
        if self.constraint & 4 != 0 && (x < 0 || x + self.width > bounds_width) {
            let (flipped_x, _) = self.raw_position(
                flip_horizontal(self.anchor),
                flip_horizontal(self.gravity),
                ax,
                ay,
                aw,
                ah,
                origin,
            );
            // 翻转后仍被约束时保留翻转前的位置（协议语义）。
            if flipped_x >= 0 && flipped_x + self.width <= bounds_width {
                x = flipped_x;
            }
        }
        if self.constraint & 8 != 0 && (y < 0 || y + self.height > bounds_height) {
            let (_, flipped_y) = self.raw_position(
                flip_vertical(self.anchor),
                flip_vertical(self.gravity),
                ax,
                ay,
                aw,
                ah,
                origin,
            );
            if flipped_y >= 0 && flipped_y + self.height <= bounds_height {
                y = flipped_y;
            }
        }
        if self.constraint & 1 != 0 {
            let max_x = (bounds_width - self.width).max(0);
            x = x.clamp(0, max_x);
        }
        if self.constraint & 2 != 0 {
            let max_y = (bounds_height - self.height).max(0);
            y = y.clamp(0, max_y);
        }
        (x, y)
    }
}

/// xdg_toplevel 保存的上下文，用于更新 app 元信息。
pub(super) struct XdgToplevelState {
    pub app_id: AppId,
    pub window: WindowId,
    pub registry: Option<Arc<AppRegistry>>,
}

impl GlobalDispatch<xdg_wm_base::XdgWmBase, ()> for CompositorState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<xdg_wm_base::XdgWmBase>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<xdg_wm_base::XdgWmBase, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        client: &Client,
        _resource: &xdg_wm_base::XdgWmBase,
        request: xdg_wm_base::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_wm_base::Request::CreatePositioner { id } => {
                data_init.init(id, Arc::new(Mutex::new(PositionerState::default())));
            }
            xdg_wm_base::Request::GetXdgSurface { id, surface } => {
                let (app_id, registry) = match client.get_data::<AppClientData>() {
                    Some(data) => (data.app_id, Some(data.registry.clone())),
                    None => {
                        tracing::warn!("xdg_surface 创建时找不到 app client data");
                        (0, None)
                    }
                };
                data_init.init(
                    id,
                    XdgSurfaceState {
                        surface,
                        app_id,
                        registry,
                    },
                );
            }
            xdg_wm_base::Request::Pong { .. } | xdg_wm_base::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<xdg_positioner::XdgPositioner, Arc<Mutex<PositionerState>>> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &xdg_positioner::XdgPositioner,
        request: xdg_positioner::Request,
        data: &Arc<Mutex<PositionerState>>,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mut state = data.lock().expect("positioner poisoned");
        match request {
            xdg_positioner::Request::SetSize { width, height } => {
                state.width = width.max(1);
                state.height = height.max(1);
            }
            xdg_positioner::Request::SetAnchorRect {
                x,
                y,
                width,
                height,
            } => {
                state.anchor_rect = (x, y, width.max(0), height.max(0));
            }
            xdg_positioner::Request::SetAnchor { anchor } => {
                state.anchor = anchor.into();
            }
            xdg_positioner::Request::SetGravity { gravity } => {
                state.gravity = gravity.into();
            }
            xdg_positioner::Request::SetConstraintAdjustment {
                constraint_adjustment,
            } => {
                state.constraint = constraint_adjustment.into();
            }
            xdg_positioner::Request::SetOffset { x, y } => {
                state.offset = (x, y);
            }
            xdg_positioner::Request::SetReactive
            | xdg_positioner::Request::SetParentSize { .. }
            | xdg_positioner::Request::SetParentConfigure { .. }
            | xdg_positioner::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<xdg_surface::XdgSurface, XdgSurfaceState> for CompositorState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &xdg_surface::XdgSurface,
        request: xdg_surface::Request,
        data: &XdgSurfaceState,
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            xdg_surface::Request::GetToplevel { id } => {
                let config = data
                    .registry
                    .as_ref()
                    .and_then(|registry| registry.get(data.app_id))
                    .map(|app| *app.config.lock().expect("app config poisoned"))
                    .unwrap_or_default();

                set_role(&data.surface, SurfaceRole::Toplevel);
                let window = data
                    .registry
                    .as_ref()
                    .map(|registry| registry.alloc_window_id())
                    .unwrap_or(0);
                if let Some(registry) = &data.registry
                    && let Some(app) = registry.get(data.app_id)
                {
                    app.add_window(window);
                }
                set_window(&data.surface, window);
                state
                    .window_surfaces
                    .lock()
                    .expect("window surfaces poisoned")
                    .insert(window, (data.app_id, data.surface.clone()));
                let toplevel = data_init.init(
                    id,
                    XdgToplevelState {
                        app_id: data.app_id,
                        window,
                        registry: data.registry.clone(),
                    },
                );
                let handles = state
                    .apps
                    .lock()
                    .expect("app handles poisoned")
                    .entry(data.app_id)
                    .or_default()
                    .clone();
                let mut handles = handles;
                handles.toplevel = Some(toplevel.clone());
                handles.xdg_surface = Some(resource.clone());
                state
                    .apps
                    .lock()
                    .expect("app handles poisoned")
                    .insert(data.app_id, handles);
                state
                    .window_toplevels
                    .lock()
                    .expect("window toplevels poisoned")
                    .insert(window, toplevel.clone());
                state
                    .window_xdg_surfaces
                    .lock()
                    .expect("window surfaces poisoned")
                    .insert(window, resource.clone());
                state.set_window_maximized(window, false);

                toplevel.configure(config.width as i32, config.height as i32, Vec::new());
                resource.configure(state.next_configure_serial());

                tracing::debug!(
                    app = data.app_id,
                    surface = ?data.surface.id(),
                    width = config.width,
                    height = config.height,
                    "发送初始 xdg_toplevel.configure"
                );
            }
            xdg_surface::Request::GetPopup {
                id,
                positioner,
                parent,
            } => {
                let positioner = positioner
                    .data::<Arc<Mutex<PositionerState>>>()
                    .map(|positioner| *positioner.lock().expect("positioner poisoned"))
                    .unwrap_or_default();
                let width = positioner.width.max(1);
                let height = positioner.height.max(1);

                // popup 的父窗口及其尺寸（positioner 坐标系）。
                let parent_window = parent.and_then(|parent| {
                    parent
                        .data::<XdgSurfaceState>()
                        .and_then(|xdg| {
                            xdg.surface
                                .data::<Arc<Mutex<super::surface::SurfaceState>>>()
                        })
                        .and_then(|state| state.lock().expect("surface poisoned").window)
                });
                // 父对象可能是 toplevel，也可能是另一个 popup；后者需要
                // 把相对坐标换算到最终承载画面的 root toplevel 上。
                let popup_parent = parent_window.and_then(|window| {
                    state
                        .popups
                        .lock()
                        .expect("popups poisoned")
                        .get(&window)
                        .map(|popup| (popup.root, popup.position, popup.geometry))
                });
                let parent_config = parent_window
                    .and_then(|window| {
                        data.registry
                            .as_ref()
                            .and_then(|registry| registry.get(data.app_id))
                            .and_then(|app| app.window(window))
                            .map(|window| *window.config.lock().expect("window config poisoned"))
                    })
                    .unwrap_or_default();
                let (root, parent_origin, parent_geometry) =
                    if let Some((root, position, geometry)) = popup_parent {
                        (root, position, geometry)
                    } else if let Some(window) = parent_window {
                        let geometry = data
                            .registry
                            .as_ref()
                            .and_then(|registry| registry.get(data.app_id))
                            .and_then(|app| app.window(window))
                            .map(|window| window.geometry())
                            .unwrap_or((0, 0, parent_config.width, parent_config.height));
                        (window, (0, 0), geometry)
                    } else {
                        (0, (0, 0), (0, 0, 0, 0))
                    };
                // root 可见区域用于 flip/slide；直接父对象可能只是另一个
                // popup，所以约束边界不能取 parent_geometry。
                let root_geometry = data
                    .registry
                    .as_ref()
                    .and_then(|registry| registry.get(data.app_id))
                    .and_then(|app| app.window(root))
                    .map(|window| window.geometry())
                    .unwrap_or(parent_geometry);
                let bounds_width = root_geometry.2.max(1) as i32;
                let bounds_height = root_geometry.3.max(1) as i32;
                // 返回的是相对 root 可见区域的绝对坐标。
                let (x, y) = positioner.popup_position(
                    parent_geometry.2.max(1) as i32,
                    parent_geometry.3.max(1) as i32,
                    bounds_width,
                    bounds_height,
                    parent_origin,
                );
                // xdg_popup.configure 要求相对直接父对象的 window geometry。
                let configure_x = x - parent_origin.0;
                let configure_y = y - parent_origin.1;

                set_role(&data.surface, SurfaceRole::Popup);
                let window_id = data
                    .registry
                    .as_ref()
                    .map(|registry| registry.alloc_window_id())
                    .unwrap_or(0);
                set_window(&data.surface, window_id);
                state
                    .window_surfaces
                    .lock()
                    .expect("window surfaces poisoned")
                    .insert(window_id, (data.app_id, data.surface.clone()));
                state.popups.lock().expect("popups poisoned").insert(
                    window_id,
                    PopupRecord {
                        parent: parent_window.unwrap_or(0),
                        root,
                        position: (x, y),
                        geometry: (0, 0, width as u32, height as u32),
                        grabbed: false,
                    },
                );

                let popup = data_init.init(
                    id,
                    PopupState {
                        window: window_id,
                        parent: parent_window.unwrap_or(0),
                    },
                );
                state
                    .popup_resources
                    .lock()
                    .expect("popup resources poisoned")
                    .insert(window_id, popup.clone());
                popup.configure(configure_x, configure_y, width, height);
                resource.configure(state.next_configure_serial());

                tracing::debug!(
                    app = data.app_id,
                    surface = ?data.surface.id(),
                    window = window_id,
                    anchor_rect = ?positioner.anchor_rect,
                    anchor = positioner.anchor,
                    gravity = positioner.gravity,
                    constraint = positioner.constraint,
                    offset = ?positioner.offset,
                    parent_geometry = ?parent_geometry,
                    root,
                    root_geometry = ?root_geometry,
                    configure_x,
                    configure_y,
                    x,
                    y,
                    width,
                    height,
                    "发送初始 xdg_popup.configure"
                );
            }
            xdg_surface::Request::SetWindowGeometry {
                x,
                y,
                width,
                height,
            } => {
                let target = data
                    .surface
                    .data::<Arc<Mutex<super::surface::SurfaceState>>>()
                    .map(|state| {
                        let state = state.lock().expect("surface poisoned");
                        (state.window, state.role)
                    });
                let geometry = (x, y, width.max(1) as u32, height.max(1) as u32);
                match target {
                    Some((Some(window_id), SurfaceRole::Popup)) => {
                        if let Some(popup) = state
                            .popups
                            .lock()
                            .expect("popups poisoned")
                            .get_mut(&window_id)
                        {
                            popup.geometry = geometry;
                        }
                    }
                    Some((Some(window_id), _)) => {
                        if let Some(registry) = &data.registry
                            && let Some(app) = registry.get(data.app_id)
                            && let Some(window) = app.window(window_id)
                        {
                            window.set_geometry(geometry);
                            tracing::debug!(
                                window = window_id,
                                ?geometry,
                                "xdg_surface.set_window_geometry"
                            );
                        }
                    }
                    _ => {}
                }
            }
            xdg_surface::Request::AckConfigure { .. } | xdg_surface::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<xdg_toplevel::XdgToplevel, XdgToplevelState> for CompositorState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &xdg_toplevel::XdgToplevel,
        request: xdg_toplevel::Request,
        data: &XdgToplevelState,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let Some(app) = data
            .registry
            .as_ref()
            .and_then(|registry| registry.get(data.app_id))
        else {
            return;
        };

        match request {
            xdg_toplevel::Request::SetTitle { title } => {
                app.meta.lock().expect("app meta poisoned").title = Some(title.clone());
                if let Some(window) = app.window(data.window) {
                    *window.title.lock().expect("window title poisoned") = Some(title);
                }
                if let Some(registry) = &data.registry {
                    registry.bump();
                }
            }
            xdg_toplevel::Request::SetAppId { app_id } => {
                app.meta.lock().expect("app meta poisoned").app_id = Some(app_id);
                if let Some(registry) = &data.registry {
                    registry.bump();
                }
            }
            xdg_toplevel::Request::SetMinSize { width, height } => {
                if let Some(window) = app.window(data.window) {
                    window.set_min_size(width.max(0) as u32, height.max(0) as u32);
                }
                tracing::debug!(
                    window = data.window,
                    width,
                    height,
                    "xdg_toplevel.set_min_size"
                );
            }
            xdg_toplevel::Request::SetMaxSize { width, height } => {
                if let Some(window) = app.window(data.window) {
                    window.set_max_size(width.max(0) as u32, height.max(0) as u32);
                }
                tracing::debug!(
                    window = data.window,
                    width,
                    height,
                    "xdg_toplevel.set_max_size"
                );
            }
            xdg_toplevel::Request::SetParent { parent } => {
                let parent_window = parent.and_then(|surface| {
                    surface
                        .data::<Arc<Mutex<super::surface::SurfaceState>>>()
                        .and_then(|state| state.lock().expect("surface poisoned").window)
                });
                if let Some(window) = app.window(data.window) {
                    window.set_toplevel_parent(parent_window);
                }
                tracing::debug!(
                    window = data.window,
                    parent = ?parent_window,
                    "xdg_toplevel.set_parent"
                );
            }
            // headless compositor 没有自己的 window menu；忽略位置参数。
            xdg_toplevel::Request::ShowWindowMenu { .. } => {}
            // headless compositor 没有自己的窗口管理 UI；把 APP 的
            // 最小化/最大化请求转发给 client 的本地窗口。
            // APP 拖动自身标题栏/菜单栏时请求 move；headless compositor
            // 无法移动远端 surface，转给 client 移动本地窗口。
            xdg_toplevel::Request::Move { .. } => {
                if let Some(window) = app.window(data.window) {
                    window.push_request(WindowRequest::Move);
                    if let Some(registry) = &data.registry {
                        registry.bump();
                    }
                }
            }
            xdg_toplevel::Request::SetMinimized => {
                if let Some(window) = app.window(data.window) {
                    let mut requested = window.requested();
                    requested.minimized = true;
                    window.set_requested(requested);
                    window.push_request(WindowRequest::Minimize);
                    if let Some(registry) = &data.registry {
                        registry.bump();
                    }
                }
            }
            xdg_toplevel::Request::SetMaximized => {
                state.set_window_maximized(data.window, true);
                state.set_window_fullscreen(data.window, false);
                if let Some(window) = app.window(data.window) {
                    let config = *window.config.lock().expect("window config poisoned");
                    window.set_requested(WindowSyncState {
                        maximized: true,
                        fullscreen: false,
                        minimized: false,
                    });
                    // 先让 APP 知道它已经最大化，否则自己的最大化按钮会
                    // 一直重复 set_maximized，无法切换回还原。
                    state.configure_toplevel(
                        data.window,
                        config.width as i32,
                        config.height as i32,
                        true,
                        false,
                    );
                    window.push_request(WindowRequest::Maximize(true));
                    if let Some(registry) = &data.registry {
                        registry.bump();
                    }
                }
            }
            xdg_toplevel::Request::UnsetMaximized => {
                state.set_window_maximized(data.window, false);
                if let Some(window) = app.window(data.window) {
                    let config = *window.config.lock().expect("window config poisoned");
                    window.set_requested(WindowSyncState {
                        maximized: false,
                        fullscreen: false,
                        minimized: false,
                    });
                    state.configure_toplevel(
                        data.window,
                        config.width as i32,
                        config.height as i32,
                        false,
                        false,
                    );
                    window.push_request(WindowRequest::Maximize(false));
                    if let Some(registry) = &data.registry {
                        registry.bump();
                    }
                }
            }
            xdg_toplevel::Request::SetFullscreen { .. } => {
                state.set_window_fullscreen(data.window, true);
                state.set_window_maximized(data.window, false);
                if let Some(window) = app.window(data.window) {
                    let config = *window.config.lock().expect("window config poisoned");
                    window.set_requested(WindowSyncState {
                        maximized: false,
                        fullscreen: true,
                        minimized: false,
                    });
                    state.configure_toplevel(
                        data.window,
                        config.width as i32,
                        config.height as i32,
                        false,
                        true,
                    );
                    window.push_request(WindowRequest::Fullscreen(true));
                    if let Some(registry) = &data.registry {
                        registry.bump();
                    }
                }
            }
            xdg_toplevel::Request::UnsetFullscreen => {
                state.set_window_fullscreen(data.window, false);
                if let Some(window) = app.window(data.window) {
                    let config = *window.config.lock().expect("window config poisoned");
                    window.set_requested(WindowSyncState {
                        maximized: false,
                        fullscreen: false,
                        minimized: false,
                    });
                    state.configure_toplevel(
                        data.window,
                        config.width as i32,
                        config.height as i32,
                        false,
                        false,
                    );
                    window.push_request(WindowRequest::Fullscreen(false));
                    if let Some(registry) = &data.registry {
                        registry.bump();
                    }
                }
            }
            xdg_toplevel::Request::Destroy => {
                // 父窗口销毁时，挂在其上的 popup/子 popup/subsurface
                // 一并清理，否则叠加层会残留在基础帧上。
                state.destroy_popups_for_parent(data.window);
                state.destroy_subsurfaces_for_parent(data.window);
                state
                    .window_toplevels
                    .lock()
                    .expect("window toplevels poisoned")
                    .remove(&data.window);
                state
                    .window_surfaces
                    .lock()
                    .expect("window surfaces poisoned")
                    .remove(&data.window);
                state
                    .window_xdg_surfaces
                    .lock()
                    .expect("window surfaces poisoned")
                    .remove(&data.window);
                state
                    .window_maximized
                    .lock()
                    .expect("window maximized poisoned")
                    .remove(&data.window);
                // surface 即将失效，清掉 focus，避免后续 leave 打到已销毁对象。
                if state
                    .pointer_focus
                    .lock()
                    .expect("pointer focus poisoned")
                    .is_some_and(|(_, window)| window == data.window)
                {
                    *state.pointer_focus.lock().expect("pointer focus poisoned") = None;
                }
                if state
                    .keyboard_focus
                    .lock()
                    .expect("keyboard focus poisoned")
                    .is_some_and(|(_, window)| window == data.window)
                {
                    *state
                        .keyboard_focus
                        .lock()
                        .expect("keyboard focus poisoned") = None;
                }
                if let Some(window) = app.window(data.window)
                    && let Some(parent) = window.aux_parent().and_then(|parent| app.window(parent))
                {
                    parent.remove_popup_overlay(data.window);
                }
                app.remove_window(data.window);
                if let Some(registry) = &data.registry {
                    registry.bump();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, PopupState> for CompositorState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &xdg_popup::XdgPopup,
        request: xdg_popup::Request,
        data: &PopupState,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            // 显式 grab：键盘焦点转到 popup，点击 popup 外时由 compositor
            // 发送 popup_done 并关闭。
            xdg_popup::Request::Grab { .. } if data.parent != 0 => {
                if let Some(popup) = state
                    .popups
                    .lock()
                    .expect("popups poisoned")
                    .get_mut(&data.window)
                {
                    popup.grabbed = true;
                }
            }
            xdg_popup::Request::Destroy => state.destroy_popup(data.window),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn positioner(anchor: u32, gravity: u32, offset: (i32, i32)) -> PositionerState {
        PositionerState {
            width: 100,
            height: 50,
            anchor_rect: (10, 20, 40, 20),
            anchor,
            gravity,
            constraint: 0,
            offset,
        }
    }

    #[test]
    fn popup_position_respects_anchor_and_gravity() {
        // bottom_left 锚点 (10,40)，top_right gravity → (10, -10)，再偏移 (5,5)。
        let state = positioner(6, 7, (5, 5));
        assert_eq!(state.popup_position(800, 600, 800, 600, (0, 0)), (15, -5));

        // 无 anchor/gravity：锚定 anchor rect 中心，popup 居中。
        let state = positioner(0, 0, (0, 0));
        assert_eq!(state.popup_position(800, 600, 800, 600, (0, 0)), (-20, 5));

        // top 锚点 + bottom gravity：水平居中、向下展开。
        let state = positioner(1, 2, (0, 0));
        assert_eq!(state.popup_position(800, 600, 800, 600, (0, 0)), (-20, 20));
    }

    #[test]
    fn popup_position_slides_inside_parent() {
        let mut state = positioner(6, 7, (5, 5));
        state.constraint = 3;
        // 未约束时 (15,-5)；slide 后 y 被夹到 0。
        assert_eq!(state.popup_position(800, 600, 800, 600, (0, 0)), (15, 0));

        // popup 大于父窗口时夹到 0。
        state.width = 900;
        state.height = 700;
        assert_eq!(state.popup_position(800, 600, 800, 600, (0, 0)), (0, 0));
    }

    #[test]
    fn popup_position_flips_nested_menu_inside_root() {
        // Edge「更多工具」子菜单：父 popup 在 root (2467,81)，子项贴右边缘，
        // constraint=flip_x|flip_y|resize_x|resize_y|slide_y。
        let mut state = PositionerState {
            width: 361,
            height: 402,
            anchor_rect: (0, 593, 409, 1),
            anchor: 7,  // top_right
            gravity: 8, // bottom_right
            constraint: 54,
            offset: (0, 0),
        };
        // 未翻转会落在 root 右侧之外 (2876)，flip_x 后贴到父 popup 左侧。
        assert_eq!(
            state.popup_position(409, 761, 2880, 1620, (2467, 81)),
            (2106, 674)
        );

        // flip_y：贴近底部的 popup 向上翻。
        state.anchor_rect = (0, 1300, 409, 1);
        state.constraint = 8;
        let (_, y) = state.popup_position(409, 761, 2880, 1620, (0, 0));
        // anchor 7(top_right)→8(bottom_right)，gravity 8→7，锚点下移 1px。
        assert_eq!(y, 899);
    }
}
