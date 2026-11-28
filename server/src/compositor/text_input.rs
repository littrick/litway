//! `zwp_text_input_manager_v3` / `zwp_text_input_v3` 服务端实现。
//!
//! server 充当 compositor/input-method 侧：应用通过 text_input_v3 上报
//! 文本输入状态，client 的本地 IME 通过私有协议发来 preedit/commit，
//! 这里再转成 text_input_v3 事件。

use std::sync::{Arc, Mutex};

use wayland_protocols::wp::text_input::zv3::server::{
    zwp_text_input_manager_v3, zwp_text_input_v3,
};
use wayland_server::protocol::wl_surface;
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource};

use litway_protocol::{AppId, ImeRect, ImeState, WindowId};

use super::state::{AppClientData, CompositorState};

/// 一次待提交（double-buffered）的 text_input 状态。
#[derive(Debug, Clone, Default)]
pub(super) struct ImeRequest {
    pub enabled: bool,
    pub surrounding: Option<(String, i32, i32)>,
    pub cursor_rect: Option<(i32, i32, u32, u32)>,
    pub content_hint: u32,
    pub content_purpose: u32,
}

pub(super) struct TextInputState {
    pub app_id: AppId,
    /// 最近一次 enter 的 surface；leave 后为 None。
    pub entered_surface: Option<wl_surface::WlSurface>,
    pending: ImeRequest,
    committed: ImeRequest,
    /// 已收到的 commit 请求数；`done(serial)` 使用该值。
    pub commit_count: u32,
    /// enable 后关联的 root toplevel。
    pub root: Option<WindowId>,
    /// 是否已经用空 preedit 触发过 APP 补 cursor_rectangle。
    primed_rect: bool,
}

impl TextInputState {
    fn new(app_id: AppId) -> Self {
        Self {
            app_id,
            entered_surface: None,
            pending: ImeRequest::default(),
            committed: ImeRequest::default(),
            commit_count: 0,
            root: None,
            primed_rect: false,
        }
    }

    pub fn commit_serial(&self) -> u32 {
        self.commit_count
    }

    fn reset_state(&mut self) {
        self.pending = ImeRequest::default();
        self.committed = ImeRequest::default();
        self.root = None;
        self.primed_rect = false;
    }
}

#[derive(Clone)]
pub(super) struct TextInputHandle {
    pub app_id: AppId,
    pub state: Arc<Mutex<TextInputState>>,
    pub resource: zwp_text_input_v3::ZwpTextInputV3,
}

pub(super) fn create_globals(handle: &DisplayHandle) {
    handle.create_global::<CompositorState, zwp_text_input_manager_v3::ZwpTextInputManagerV3, ()>(
        1,
        (),
    );
}

impl GlobalDispatch<zwp_text_input_manager_v3::ZwpTextInputManagerV3, ()> for CompositorState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<zwp_text_input_manager_v3::ZwpTextInputManagerV3>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<zwp_text_input_manager_v3::ZwpTextInputManagerV3, ()> for CompositorState {
    fn request(
        state: &mut Self,
        client: &Client,
        _resource: &zwp_text_input_manager_v3::ZwpTextInputManagerV3,
        request: zwp_text_input_manager_v3::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zwp_text_input_manager_v3::Request::GetTextInput { id, .. } = request {
            let app_id = client
                .get_data::<AppClientData>()
                .map(|data| data.app_id)
                .unwrap_or(0);
            let input_state = Arc::new(Mutex::new(TextInputState::new(app_id)));
            let resource = data_init.init(id, input_state.clone());
            let focus = *state
                .keyboard_focus
                .lock()
                .expect("keyboard focus poisoned");
            let focus_surface = focus.and_then(|(focus_app, focus_window)| {
                (focus_app == app_id)
                    .then(|| {
                        state
                            .window_surfaces
                            .lock()
                            .expect("window surfaces poisoned")
                            .get(&focus_window)
                            .map(|(_, surface)| surface.clone())
                    })
                    .flatten()
            });
            if let Some(surface) = &focus_surface {
                resource.enter(surface);
                input_state
                    .lock()
                    .expect("text input state poisoned")
                    .entered_surface = Some(surface.clone());
            }
            state
                .text_inputs
                .lock()
                .expect("text inputs poisoned")
                .push(TextInputHandle {
                    app_id,
                    state: input_state,
                    resource,
                });
        }
    }
}

impl Dispatch<zwp_text_input_v3::ZwpTextInputV3, Arc<Mutex<TextInputState>>> for CompositorState {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &zwp_text_input_v3::ZwpTextInputV3,
        request: zwp_text_input_v3::Request,
        data: &Arc<Mutex<TextInputState>>,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let mut text_state = data.lock().expect("text input state poisoned");
        // leave 后、下一次 enter 前忽略所有状态请求。
        if text_state.entered_surface.is_none() {
            if matches!(request, zwp_text_input_v3::Request::Destroy) {
                drop(text_state);
                remove_text_input(state, data, resource);
            }
            return;
        }

        match request {
            zwp_text_input_v3::Request::Enable => {
                text_state.pending = ImeRequest {
                    enabled: true,
                    ..ImeRequest::default()
                };
            }
            zwp_text_input_v3::Request::Disable => {
                text_state.pending = ImeRequest::default();
            }
            zwp_text_input_v3::Request::SetSurroundingText {
                text,
                cursor,
                anchor,
            } => {
                text_state.pending.surrounding = Some((text, cursor, anchor));
            }
            zwp_text_input_v3::Request::SetTextChangeCause { .. } => {}
            zwp_text_input_v3::Request::SetContentType { hint, purpose } => {
                text_state.pending.content_hint = hint.into();
                text_state.pending.content_purpose = purpose.into();
            }
            zwp_text_input_v3::Request::SetCursorRectangle {
                x,
                y,
                width,
                height,
            } => {
                text_state.pending.cursor_rect =
                    Some((x, y, width.max(0) as u32, height.max(0) as u32));
            }
            zwp_text_input_v3::Request::Commit => {
                text_state.commit_count = text_state.commit_count.wrapping_add(1);
                text_state.committed = text_state.pending.clone();

                let committed = text_state.committed.clone();
                let serial = text_state.commit_count;
                let surface = text_state.entered_surface.clone();
                tracing::debug!(
                    app = text_state.app_id,
                    enabled = committed.enabled,
                    cursor_rect = ?committed.cursor_rect,
                    surrounding_len = committed.surrounding.as_ref().map(|(text, _, _)| text.len()),
                    "text_input_v3 commit"
                );
                drop(text_state);
                apply_committed(state, data, resource, surface, committed, serial);
            }
            zwp_text_input_v3::Request::Destroy => {
                drop(text_state);
                remove_text_input(state, data, resource);
            }
            _ => {}
        }
    }
}

fn remove_text_input(
    state: &mut CompositorState,
    data: &Arc<Mutex<TextInputState>>,
    resource: &zwp_text_input_v3::ZwpTextInputV3,
) {
    let _ = resource;
    let mut inputs = state.text_inputs.lock().expect("text inputs poisoned");
    inputs.retain(|handle| !Arc::ptr_eq(&handle.state, data));
    drop(inputs);

    let mut targets = state.ime_targets.lock().expect("ime targets poisoned");
    targets.retain(|_, target| !Arc::ptr_eq(&target.state, data));
}

fn apply_committed(
    state: &CompositorState,
    data: &Arc<Mutex<TextInputState>>,
    resource: &zwp_text_input_v3::ZwpTextInputV3,
    surface: Option<wl_surface::WlSurface>,
    committed: ImeRequest,
    serial: u32,
) {
    let Some(surface) = surface else {
        return;
    };
    let direct_window = surface
        .data::<Arc<Mutex<super::surface::SurfaceState>>>()
        .and_then(|surface| surface.lock().expect("surface poisoned").window);
    let Some(direct_window) = direct_window else {
        return;
    };
    let root = state.cursor_root_window(direct_window);

    {
        let mut text_state = data.lock().expect("text input state poisoned");
        text_state.root = Some(root).filter(|_| committed.enabled);
    }

    if !committed.enabled {
        state
            .ime_targets
            .lock()
            .expect("ime targets poisoned")
            .retain(|_, target| !Arc::ptr_eq(&target.state, data));
        if let Some((_, window)) = state.registry.find_window(root)
            && window.set_ime_state(ImeState::default())
        {
            state.registry.bump();
        }
        return;
    }

    let origin = state.window_origin_in_root(direct_window);
    let cursor_rect = committed.cursor_rect.map(|(x, y, width, height)| ImeRect {
        x: x + origin.0,
        y: y + origin.1,
        width,
        height,
    });
    let ime = ImeState {
        enabled: true,
        cursor_rect,
        surrounding: committed
            .surrounding
            .as_ref()
            .map(|(text, _, _)| text.clone()),
        cursor: committed
            .surrounding
            .as_ref()
            .map_or(0, |(_, cursor, _)| *cursor),
        anchor: committed
            .surrounding
            .as_ref()
            .map_or(0, |(_, _, anchor)| *anchor),
        content_hint: committed.content_hint,
        content_purpose: committed.content_purpose,
    };

    state
        .ime_targets
        .lock()
        .expect("ime targets poisoned")
        .insert(
            root,
            TextInputHandle {
                app_id: data.lock().expect("text input state poisoned").app_id,
                state: data.clone(),
                resource: resource.clone(),
            },
        );
    if let Some((_, window)) = state.registry.find_window(root)
        && window.set_ime_state(ime)
    {
        state.registry.bump();
    }

    // Chromium 首次 enable 往往不带 cursor_rectangle。主动发一次空 preedit，
    // 促使它在用户敲第一个键之前补 set_cursor_rectangle。
    let should_prime = {
        let mut text_state = data.lock().expect("text input state poisoned");
        if committed.cursor_rect.is_none() && !text_state.primed_rect {
            text_state.primed_rect = true;
            true
        } else {
            false
        }
    };
    if should_prime && resource.is_alive() {
        tracing::debug!(app = data.lock().expect("text input state poisoned").app_id, "prime cursor rect");
        resource.preedit_string(Some(String::new()), 0, 0);
        resource.done(serial);
    }
}

/// 键盘焦点变化时，给旧/新 app 的 text_input 发 leave/enter。
pub(super) fn update_focus(
    state: &CompositorState,
    previous: Option<(AppId, wl_surface::WlSurface)>,
    current: Option<(AppId, wl_surface::WlSurface)>,
) {
    let handles = state
        .text_inputs
        .lock()
        .expect("text inputs poisoned")
        .clone();
    for handle in handles {
        let should_leave = previous.as_ref().is_some_and(|(old_app, _)| {
            *old_app == handle.app_id
                && handle
                    .state
                    .lock()
                    .expect("text input state poisoned")
                    .entered_surface
                    .is_some()
        });
        if should_leave {
            let (root, old_surface) = {
                let mut text_state = handle.state.lock().expect("text input state poisoned");
                let root = text_state.root;
                let old_surface = text_state.entered_surface.clone();
                text_state.entered_surface = None;
                text_state.reset_state();
                (root, old_surface)
            };
            if let Some(old_surface) = old_surface
                && handle.resource.is_alive()
            {
                handle.resource.leave(&old_surface);
            }
            tracing::debug!(app = handle.app_id, "text_input_v3 leave");
            if let Some(root) = root {
                state
                    .ime_targets
                    .lock()
                    .expect("ime targets poisoned")
                    .remove(&root);
                if let Some((_, window)) = state.registry.find_window(root)
                    && window.set_ime_state(ImeState::default())
                {
                    state.registry.bump();
                }
            }
        }

        if let Some((new_app, new_surface)) = &current
            && *new_app == handle.app_id
        {
            let mut text_state = handle.state.lock().expect("text input state poisoned");
            text_state.entered_surface = Some(new_surface.clone());
            text_state.reset_state();
            drop(text_state);
            if handle.resource.is_alive() {
                handle.resource.enter(new_surface);
            }
            tracing::debug!(app = handle.app_id, "text_input_v3 enter");
        }
    }
}

/// 把本地 IME 的 preedit 发给当前 root 窗口对应的 text_input。
pub(super) fn send_preedit(
    state: &CompositorState,
    window: WindowId,
    text: String,
    cursor_begin: i32,
    cursor_end: i32,
) {
    let Some(handle) = state
        .ime_targets
        .lock()
        .expect("ime targets poisoned")
        .get(&window)
        .cloned()
    else {
        return;
    };
    let serial = handle
        .state
        .lock()
        .expect("text input state poisoned")
        .commit_serial();
    if handle.resource.is_alive() {
        handle
            .resource
            .preedit_string(Some(text), cursor_begin, cursor_end);
        handle.resource.done(serial);
    }
}

pub(super) fn send_commit(state: &CompositorState, window: WindowId, text: String) {
    let Some(handle) = state
        .ime_targets
        .lock()
        .expect("ime targets poisoned")
        .get(&window)
        .cloned()
    else {
        return;
    };
    let serial = handle
        .state
        .lock()
        .expect("text input state poisoned")
        .commit_serial();
    if handle.resource.is_alive() {
        handle.resource.commit_string(Some(text));
        handle.resource.done(serial);
    }
}

pub(super) fn send_delete(state: &CompositorState, window: WindowId, before: u32, after: u32) {
    let Some(handle) = state
        .ime_targets
        .lock()
        .expect("ime targets poisoned")
        .get(&window)
        .cloned()
    else {
        return;
    };
    let serial = handle
        .state
        .lock()
        .expect("text input state poisoned")
        .commit_serial();
    if handle.resource.is_alive() {
        handle.resource.delete_surrounding_text(before, after);
        handle.resource.done(serial);
    }
}
