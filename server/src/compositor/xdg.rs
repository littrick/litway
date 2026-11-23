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

/// positioner 的最小状态；目前只记录 size。
#[derive(Debug, Default)]
pub(super) struct PositionerState {
    pub width: i32,
    pub height: i32,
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
        state: &mut Self,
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
                let xdg_surface = data_init.init(
                    id,
                    XdgSurfaceState {
                        surface,
                        app_id,
                        registry,
                    },
                );
                state
                    .apps
                    .lock()
                    .expect("app handles poisoned")
                    .entry(app_id)
                    .or_default()
                    .xdg_surface = Some(xdg_surface);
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
        if let xdg_positioner::Request::SetSize { width, height } = request {
            let mut state = data.lock().expect("positioner poisoned");
            state.width = width;
            state.height = height;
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
                state
                    .apps
                    .lock()
                    .expect("app handles poisoned")
                    .entry(data.app_id)
                    .or_default()
                    .toplevel = Some(toplevel.clone());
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
            xdg_surface::Request::GetPopup { id, positioner, .. } => {
                let (width, height) = positioner
                    .data::<Arc<Mutex<PositionerState>>>()
                    .map(|positioner| {
                        let state = positioner.lock().expect("positioner poisoned");
                        (state.width.max(1), state.height.max(1))
                    })
                    .unwrap_or((1, 1));

                set_role(&data.surface, SurfaceRole::Popup);
                let popup = data_init.init(id, ());
                popup.configure(0, 0, width, height);
                resource.configure(state.next_configure_serial());

                tracing::debug!(
                    app = data.app_id,
                    surface = ?data.surface.id(),
                    width,
                    height,
                    "发送初始 xdg_popup.configure"
                );
            }
            xdg_surface::Request::SetWindowGeometry { .. }
            | xdg_surface::Request::AckConfigure { .. }
            | xdg_surface::Request::Destroy => {}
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
                app.remove_window(data.window);
                if let Some(registry) = &data.registry {
                    registry.bump();
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<xdg_popup::XdgPopup, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &xdg_popup::XdgPopup,
        _request: xdg_popup::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}
