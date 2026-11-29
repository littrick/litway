use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel};
use wayland_server::Resource;
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::protocol::{wl_keyboard, wl_output, wl_pointer, wl_surface};

use crate::registry::{AppConfig, AppRegistry, SessionId};
use litway_protocol::{AppId, CursorShape};

use super::CompositorCmd;
use super::output;
use super::surface::{SurfaceState, publish_pending};

/// 一个 wl_subsurface 的呈现状态。
pub(super) struct SubsurfaceRecord {
    /// 直接父对象（toplevel/popup/另一个 subsurface）。
    pub parent: litway_protocol::WindowId,
    /// 最终承载合成画面的 toplevel。
    pub root: litway_protocol::WindowId,
    /// `wl_subsurface.set_position`，相对父 surface 原点。
    pub position: (i32, i32),
}

/// 每个 app 需要用于动态配置的资源句柄。
#[derive(Default, Clone)]
pub(super) struct AppHandles {
    pub output: Option<wl_output::WlOutput>,
    pub xdg_surface: Option<xdg_surface::XdgSurface>,
    pub toplevel: Option<xdg_toplevel::XdgToplevel>,
    pub pointer: Option<wl_pointer::WlPointer>,
    pub pointer_window: Option<litway_protocol::WindowId>,
    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub keyboard_window: Option<litway_protocol::WindowId>,
}

/// 传给 `wayland-server` 请求处理器的全局状态。
pub(super) struct CompositorState {
    pub registry: Arc<AppRegistry>,
    /// 本 compositor 归属的 client；legacy 全局 compositor 为 None。
    pub owner: Option<SessionId>,
    /// 本 compositor 的命令发送端，写入新 AppState。
    pub cmd_tx: calloop::channel::Sender<CompositorCmd>,
    pub default_config: AppConfig,
    /// client 指定的 session 帧率上限；0 表示沿用 default_config。
    pub session_fps: AtomicU16,
    /// xdg-shell configure 使用的单调 serial。
    pub configure_serial: AtomicU32,
    /// 1ms timer 的 tick 计数；用于把 cleanup 等慢操作降到 250ms 一次。
    pub tick_count: AtomicU64,
    /// 所有存活 surface，供定时器发送 frame callback。
    pub surfaces: Mutex<Vec<Arc<Mutex<SurfaceState>>>>,
    /// app → 动态配置需要的资源句柄。
    pub apps: Mutex<HashMap<AppId, AppHandles>>,
    /// window → surface / app，用于注入 pointer 事件。
    pub window_surfaces: Mutex<HashMap<litway_protocol::WindowId, (AppId, wl_surface::WlSurface)>>,
    /// window → xdg_toplevel，用于发送 close。
    pub window_toplevels: Mutex<HashMap<litway_protocol::WindowId, xdg_toplevel::XdgToplevel>>,
    /// window → xdg_surface，用于给指定窗口发 configure。
    pub window_xdg_surfaces: Mutex<HashMap<litway_protocol::WindowId, xdg_surface::XdgSurface>>,
    /// 当前处于最大化状态的窗口。
    pub window_maximized: Mutex<HashMap<litway_protocol::WindowId, bool>>,
    /// 当前处于（真）全屏状态的窗口。
    pub window_fullscreen: Mutex<HashMap<litway_protocol::WindowId, bool>>,
    /// linux-dmabuf params 状态，以单调递增 slot 为键。
    pub dmabuf_params: Mutex<HashMap<u64, super::dmabuf::DmabufParams>>,
    /// 下一个 dmabuf params slot。
    pub dmabuf_slot: AtomicU64,
    /// EGL dmabuf 导入器（仅非 musl；没有 GPU/EGL 时为 None）。
    #[cfg(not(target_env = "musl"))]
    pub egl: Option<crate::egl::Importer>,
    /// 全局 pointer focus；切换窗口/APP 前必须先给旧 surface 发 leave。
    pub pointer_focus: Mutex<Option<(AppId, litway_protocol::WindowId)>>,
    /// 全局 keyboard focus，处理方式同 pointer。
    pub keyboard_focus: Mutex<Option<(AppId, litway_protocol::WindowId)>>,
    /// 所有存活 popup 的呈现/输入状态；popup 不再对应独立 client 窗口。
    pub popups: Mutex<HashMap<litway_protocol::WindowId, super::xdg::PopupRecord>>,
    /// 所有存活 wl_subsurface 的呈现状态。
    pub subsurfaces: Mutex<HashMap<litway_protocol::WindowId, SubsurfaceRecord>>,
    /// subsurface window → wl_subsurface，用于 destroy 清理。
    pub subsurface_resources: Mutex<
        HashMap<litway_protocol::WindowId, wayland_server::protocol::wl_subsurface::WlSubsurface>,
    >,
    /// popup window → xdg_popup，用于发送 `popup_done`。
    pub popup_resources: Mutex<
        HashMap<
            litway_protocol::WindowId,
            wayland_protocols::xdg::shell::server::xdg_popup::XdgPopup,
        >,
    >,
    /// 所有 text_input_v3 对象。
    pub text_inputs: Mutex<Vec<super::text_input::TextInputHandle>>,
    /// root window → 当前启用的 text_input，用于接收本地 IME 事件。
    pub ime_targets: Mutex<HashMap<litway_protocol::WindowId, super::text_input::TextInputHandle>>,
    /// app → wl_data_device（剪贴板）。
    pub data_devices: Mutex<HashMap<AppId, wayland_server::protocol::wl_data_device::WlDataDevice>>,
    /// app → 已同步过的剪贴板版本号，避免重复下发 selection。
    pub clipboard_synced: Mutex<HashMap<AppId, u64>>,
    /// Wayland display handle；服务端主动创建 wl_data_offer 等对象时需要。
    pub display_handle: wayland_server::DisplayHandle,
}

/// 编码耗时的采样间隔；1ms tick 不必每次都加锁读滑动均值。
const PACING_SAMPLE: Duration = Duration::from_millis(250);
/// 存活对象清理间隔（以 1ms tick 计）。
const CLEANUP_INTERVAL_TICKS: u64 = 250;
/// 每窗口 fps 的重新采样间隔；配置变化最迟 250ms 后生效于帧节奏。
const FPS_SAMPLE: Duration = Duration::from_millis(250);
/// 自适应节流给编码单帧耗时留的余量：耗时 × 11/10。
const PACING_MARGIN_NUM: u32 = 11;
const PACING_MARGIN_DEN: u32 = 10;

/// frame callback 间隔：取配置 fps 与“编码单帧耗时 × 余量”的较大者。
///
/// 只降速不加速：编码比配置 fps 快或没有编码样本（raw / 尚未出帧）时，
/// 保持配置 fps 的间隔。节流后 APP 不再产生注定被 latest-wins 丢弃的帧，
/// 也减少 lavapipe / convert 与编码线程抢 CPU。
fn callback_interval(configured: Duration, encode_frame: Option<Duration>) -> Duration {
    let Some(encode_frame) = encode_frame.filter(|frame| !frame.is_zero()) else {
        return configured;
    };
    let paced = encode_frame.saturating_mul(PACING_MARGIN_NUM) / PACING_MARGIN_DEN;
    paced.max(configured)
}

/// 把 client 帧坐标换算成父 surface 本地坐标。
fn surface_pointer_coords(origin: (i32, i32), x: f32, y: f32) -> (f32, f32) {
    (x + origin.0 as f32, y + origin.1 as f32)
}

/// 输入事件时间戳（毫秒，自进程启动）。
///
/// Chromium 用 wl_pointer 的时间戳判断双击、以及“点击是否就是打开菜单的
/// 那一下”；时间戳恒为 0 时这些判断会出错（菜单一点就关）。
fn input_time() -> u32 {
    use std::sync::OnceLock;
    use std::time::Instant;
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u32
}

/// 输入区域命中测试：`None` 表示整个 surface（按实际尺寸裁剪）。
fn input_region_contains(
    region: &Option<Vec<super::surface::InputRect>>,
    size: (u32, u32),
    x: f32,
    y: f32,
) -> bool {
    if x < 0.0 || y < 0.0 {
        return false;
    }
    let px = x.floor() as i32;
    let py = y.floor() as i32;
    match region {
        None => (px as u32) < size.0 && (py as u32) < size.1,
        Some(rects) => rects
            .iter()
            .any(|(rx, ry, width, height)| {
                px >= *rx && py >= *ry && px < rx + width && py < ry + height
            }),
    }
}

/// 把 root 坐标换算成 popup surface 本地坐标；点不在 popup 内时返回 None。
fn popup_local_coords(popup: &super::xdg::PopupRecord, x: f32, y: f32) -> Option<(f32, f32)> {
    let (geometry_x, geometry_y, width, height) = popup.geometry;
    if width == 0 || height == 0 {
        return None;
    }
    let local_x = x - popup.position.0 as f32;
    let local_y = y - popup.position.1 as f32;
    if local_x < 0.0 || local_y < 0.0 || local_x >= width as f32 || local_y >= height as f32 {
        return None;
    }
    // 叠加层从 window geometry 左上角开始裁剪，surface 坐标要加回偏移。
    Some((local_x + geometry_x as f32, local_y + geometry_y as f32))
}

impl CompositorState {
    #[cfg(not(target_env = "musl"))]
    pub(super) fn egl_available(&self) -> bool {
        self.egl.is_some()
    }

    #[cfg(target_env = "musl")]
    pub(super) fn egl_available(&self) -> bool {
        false
    }

    /// 生成一个非零的 configure serial。
    pub(super) fn next_configure_serial(&self) -> u32 {
        self.configure_serial.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 给指定窗口发送 xdg_toplevel/xdg_surface configure。
    pub(super) fn configure_toplevel(
        &self,
        window: litway_protocol::WindowId,
        width: i32,
        height: i32,
        maximized: bool,
        fullscreen: bool,
    ) {
        // xdg_toplevel.configure 的 states 是 native-endian u32 数组。
        let mut states = Vec::new();
        if maximized {
            states.extend_from_slice(&(xdg_toplevel::State::Maximized as u32).to_ne_bytes());
        }
        if fullscreen {
            states.extend_from_slice(&(xdg_toplevel::State::Fullscreen as u32).to_ne_bytes());
        }
        let toplevel = self
            .window_toplevels
            .lock()
            .expect("window toplevels poisoned")
            .get(&window)
            .cloned();
        if let Some(toplevel) = toplevel {
            toplevel.configure(width, height, states);
        }
        let surface = self
            .window_xdg_surfaces
            .lock()
            .expect("window surfaces poisoned")
            .get(&window)
            .cloned();
        if let Some(surface) = surface {
            surface.configure(self.next_configure_serial());
        }
    }

    pub(super) fn set_window_maximized(&self, window: litway_protocol::WindowId, maximized: bool) {
        self.window_maximized
            .lock()
            .expect("window maximized poisoned")
            .insert(window, maximized);
    }

    pub(super) fn window_is_maximized(&self, window: litway_protocol::WindowId) -> bool {
        *self
            .window_maximized
            .lock()
            .expect("window maximized poisoned")
            .get(&window)
            .unwrap_or(&false)
    }

    pub(super) fn set_window_fullscreen(
        &self,
        window: litway_protocol::WindowId,
        fullscreen: bool,
    ) {
        self.window_fullscreen
            .lock()
            .expect("window fullscreen poisoned")
            .insert(window, fullscreen);
    }

    pub(super) fn window_is_fullscreen(&self, window: litway_protocol::WindowId) -> bool {
        *self
            .window_fullscreen
            .lock()
            .expect("window fullscreen poisoned")
            .get(&window)
            .unwrap_or(&false)
    }

    pub(super) fn apply_cmd(&self, cmd: CompositorCmd) {
        match cmd {
            CompositorCmd::ApplyConfig(app) => self.apply_config(app),
            CompositorCmd::ClipboardChanged => self.sync_clipboard_to_all(),
            CompositorCmd::SetSessionFps { fps } => {
                self.session_fps.store(fps, Ordering::Relaxed);
                let updated = self.registry.set_session_fps(self.owner, fps);
                self.registry.bump();
                tracing::info!(owner = ?self.owner, fps, apps = updated, "session fps cap applied");
            }
            CompositorCmd::PointerMotion { window, x, y } => {
                self.pointer_motion(window, x, y, None)
            }
            CompositorCmd::PointerButton {
                window,
                x,
                y,
                button,
                pressed,
            } => self.pointer_motion(window, x, y, Some((button, pressed))),
            CompositorCmd::KeyEvent {
                window,
                keycode,
                pressed,
                modifiers,
            } => self.key_event(window, keycode, pressed, modifiers),
            CompositorCmd::ImePreedit {
                window,
                text,
                cursor_begin,
                cursor_end,
            } => super::text_input::send_preedit(
                self,
                window,
                text,
                cursor_begin,
                cursor_end,
            ),
            CompositorCmd::ImeCommit { window, text } => {
                super::text_input::send_commit(self, window, text)
            }
            CompositorCmd::SyncWindowState {
                window,
                maximized,
                fullscreen,
            } => {
                self.set_window_maximized(window, maximized);
                self.set_window_fullscreen(window, fullscreen);
                let (width, height) = self
                    .registry
                    .find_window(window)
                    .map(|(_, state)| {
                        let config = *state.config.lock().expect("window config poisoned");
                        (config.width, config.height)
                    })
                    .unwrap_or((1280, 720));
                self.configure_toplevel(window, width as i32, height as i32, maximized, fullscreen);
            }
            CompositorCmd::PointerAxis {
                window,
                axis,
                value,
            } => self.pointer_axis(window, axis, value),
            CompositorCmd::ApplyWindowConfig {
                window,
                width,
                height,
                fps,
            } => self.apply_window_config(window, width, height, fps),
            CompositorCmd::ResizeWindow {
                window,
                width,
                height,
            } => {
                let (fps, owner) = self
                    .registry
                    .find_window(window)
                    .map(|(app, window)| {
                        (
                            window.config.lock().expect("window config poisoned").fps,
                            app.owner,
                        )
                    })
                    .unwrap_or((60, None));
                // 最大化/全屏是 server 触发的 resize，按默认策略上限收紧。
                let (width, height, fps) = self.registry.cap_resize(owner, width, height, fps);
                self.apply_window_config(window, width, height, fps);
            }
            CompositorCmd::CloseWindow { window } => {
                if let Some(toplevel) = self
                    .window_toplevels
                    .lock()
                    .expect("window toplevels poisoned")
                    .remove(&window)
                {
                    toplevel.close();
                    tracing::info!(window, "sent xdg_toplevel.close");
                }
            }
        }
    }

    /// popup/subsurface 没有 WindowState；光标样式落到 root toplevel。
    pub(super) fn cursor_root_window(
        &self,
        window: litway_protocol::WindowId,
    ) -> litway_protocol::WindowId {
        self.popups
            .lock()
            .expect("popups poisoned")
            .get(&window)
            .map(|popup| popup.root)
            .unwrap_or(window)
    }

    /// 直接父对象 surface 原点在 root 可见区域中的坐标。
    pub(super) fn window_origin_in_root(
        &self,
        window: litway_protocol::WindowId,
    ) -> (i32, i32) {
        if let Some(popup) = self.popups.lock().expect("popups poisoned").get(&window) {
            return (
                popup.position.0 - popup.geometry.0,
                popup.position.1 - popup.geometry.1,
            );
        }
        if let Some((_, window)) = self.registry.find_window(window) {
            let (x, y, _, _) = window.geometry();
            return (-x, -y);
        }
        (0, 0)
    }

    fn reset_cursor_shape(&self, window: litway_protocol::WindowId) {
        let root = self.cursor_root_window(window);
        if let Some((_, window)) = self.registry.find_window(root)
            && window.set_cursor_shape(CursorShape::Default)
        {
            self.registry.bump();
        }
    }

    /// 返回某个 toplevel 上最上层 popup 的 window id；没有时返回 None。
    fn popup_keyboard_target(
        &self,
        root: litway_protocol::WindowId,
    ) -> Option<litway_protocol::WindowId> {
        self.popups
            .lock()
            .expect("popups poisoned")
            .iter()
            .filter(|(_, popup)| popup.root == root)
            .map(|(window, _)| *window)
            .max()
    }

    /// 命中测试：返回点所在的最上层 popup 及其 surface 本地坐标。
    ///
    /// popup 的 position 相对 root 可见区域；本地坐标要加回 popup 自己的
    /// window geometry 偏移，因为叠加层是从 geometry 左上角裁剪出来的。
    fn popup_target(
        &self,
        root: litway_protocol::WindowId,
        x: f32,
        y: f32,
    ) -> Option<(litway_protocol::WindowId, f32, f32)> {
        let popups = self.popups.lock().expect("popups poisoned");
        let mut best: Option<(litway_protocol::WindowId, f32, f32)> = None;
        for (window, popup) in popups.iter() {
            if popup.root != root {
                continue;
            }
            if let Some((local_x, local_y)) = popup_local_coords(popup, x, y)
                && best
                    .as_ref()
                    .is_none_or(|(best_window, _, _)| window > best_window)
            {
                best = Some((*window, local_x, local_y));
            }
        }
        best
    }

    /// 命中测试：返回点所在的最上层 subsurface（按其输入区域判断）及
    /// surface 本地坐标。Chromium 的 bubble（如“还原页面”）是 subsurface，
    /// 只有把输入转发给它才能点击。
    fn subsurface_input_target(
        &self,
        root: litway_protocol::WindowId,
        x: f32,
        y: f32,
    ) -> Option<(litway_protocol::WindowId, f32, f32)> {
        // 先在锁外收集记录，subsurface_root 内部还要再取 subsurfaces 锁。
        let records: Vec<(litway_protocol::WindowId, litway_protocol::WindowId, (i32, i32))> = self
            .subsurfaces
            .lock()
            .expect("subsurfaces poisoned")
            .iter()
            .filter(|(_, record)| record.root == root)
            .map(|(window, record)| (*window, record.parent, record.position))
            .collect();
        let candidates: Vec<(litway_protocol::WindowId, (i32, i32))> = records
            .into_iter()
            .filter_map(|(window, parent, position)| {
                // 子 surface 原点 = 父 surface 原点 + set_position。
                let (_, parent_origin) = self.subsurface_root(parent)?;
                Some((
                    window,
                    (
                        parent_origin.0 + position.0,
                        parent_origin.1 + position.1,
                    ),
                ))
            })
            .collect();

        let mut best: Option<(litway_protocol::WindowId, f32, f32)> = None;
        for (window, origin) in candidates {
            let Some((_, surface)) = self
                .window_surfaces
                .lock()
                .expect("window surfaces poisoned")
                .get(&window)
                .cloned()
            else {
                continue;
            };
            let Some(state) = surface.data::<Arc<Mutex<super::surface::SurfaceState>>>() else {
                continue;
            };
            let state = state.lock().expect("surface poisoned");
            if state.role != super::surface::SurfaceRole::Subsurface {
                continue;
            }
            let local_x = x - origin.0 as f32;
            let local_y = y - origin.1 as f32;
            // Chromium 给状态栏等非交互 subsurface 设置空输入区域（0,0,0,0），
            // 这类 surface 必须让点击穿透到父窗口。
            if !input_region_contains(&state.input_region, state.last_size, local_x, local_y) {
                continue;
            }
            if best
                .as_ref()
                .is_none_or(|(best_window, _, _)| window > *best_window)
            {
                best = Some((window, local_x, local_y));
            }
        }
        best
    }

    /// 确保键盘焦点在目标窗口；同时驱动 text_input_v3 的 enter/leave。
    fn ensure_keyboard_focus(
        &self,
        target: litway_protocol::WindowId,
    ) -> Option<(AppId, wl_keyboard::WlKeyboard)> {
        let (app_id, surface) = self
            .window_surfaces
            .lock()
            .expect("window surfaces poisoned")
            .get(&target)
            .cloned()?;
        let serial = self.next_configure_serial();
        let previous = *self.keyboard_focus.lock().expect("keyboard focus poisoned");
        if previous != Some((app_id, target)) {
            let old = previous.and_then(|(old_app, old_window)| {
                self.window_surfaces
                    .lock()
                    .expect("window surfaces poisoned")
                    .get(&old_window)
                    .map(|(_, surface)| (old_app, surface.clone()))
            });
            if let Some((old_app, old_surface)) = &old {
                let mut apps = self.apps.lock().expect("app handles poisoned");
                if let Some(old_handles) = apps.get_mut(old_app) {
                    if let Some(keyboard) = &old_handles.keyboard {
                        keyboard.leave(serial, old_surface);
                    }
                    old_handles.keyboard_window = None;
                }
            }
            let mut apps = self.apps.lock().expect("app handles poisoned");
            let handles = apps.get_mut(&app_id)?;
            let keyboard = handles.keyboard.as_ref()?;
            keyboard.enter(serial, &surface, Vec::new());
            handles.keyboard_window = Some(target);
            *self.keyboard_focus.lock().expect("keyboard focus poisoned") = Some((app_id, target));
            drop(apps);

            super::text_input::update_focus(self, old, Some((app_id, surface)));
            // 新获得焦点的 app 需要收到当前剪贴板 selection。
            super::data_device::sync_clipboard_to_app(self, app_id);
        }
        let apps = self.apps.lock().expect("app handles poisoned");
        let keyboard = apps.get(&app_id)?.keyboard.clone()?;
        Some((app_id, keyboard))
    }

    /// 剪贴板变化后，把当前 selection 同步给所有已绑定 data device 的 app。
    ///
    /// 不限于焦点 app：`wl-paste` 这类没有窗口的工具也要能拿到 selection。
    /// 每个 app 按剪贴板版本号去重，重复命令不会重复发 offer。
    fn sync_clipboard_to_all(&self) {
        let apps: Vec<AppId> = self
            .data_devices
            .lock()
            .expect("data devices poisoned")
            .keys()
            .copied()
            .collect();
        for app_id in apps {
            super::data_device::sync_clipboard_to_app(self, app_id);
        }
    }

    fn key_event(
        &self,
        window: litway_protocol::WindowId,
        keycode: u32,
        pressed: bool,
        modifiers: u32,
    ) {
        // popup 打开时键盘焦点在 popup surface 上，否则菜单键盘导航失效。
        let target = self.popup_keyboard_target(window).unwrap_or(window);
        let Some((app_id, keyboard)) = self.ensure_keyboard_focus(target) else {
            return;
        };
        let serial = self.next_configure_serial();
        keyboard.modifiers(serial, modifiers, 0, 0, 0);
        let state = if pressed {
            wl_keyboard::KeyState::Pressed
        } else {
            wl_keyboard::KeyState::Released
        };
        keyboard.key(serial, 0, keycode, state);
        tracing::debug!(
            window = target,
            app = app_id,
            keycode,
            pressed,
            modifiers,
            "injected key"
        );
    }

    fn apply_window_config(
        &self,
        window: litway_protocol::WindowId,
        width: u32,
        height: u32,
        fps: u16,
    ) {
        let Some((app, window_state)) = self.registry.find_window(window) else {
            return;
        };
        // xdg_toplevel.set_min_size/set_max_size 约束由客户端发起 resize
        // 时也要生效，避免 APP 被配置到违反自身约束的尺寸。
        let (width, height) = window_state.clamp_size(width, height);
        // 这里的调用方要么是 client 显式配置，要么已由 cap_resize 收紧。
        *window_state.config.lock().expect("window config poisoned") =
            AppConfig { width, height, fps };
        let maximized = self.window_is_maximized(window);
        let fullscreen = self.window_is_fullscreen(window);
        self.configure_toplevel(window, width as i32, height as i32, maximized, fullscreen);
        tracing::info!(window, app = app.id, width, height, fps, "应用窗口配置");
    }

    /// 确保 pointer focus 在目标 window，按 Wayland 要求先 leave 再 enter。
    fn ensure_pointer_focus(
        &self,
        window: litway_protocol::WindowId,
        x: f32,
        y: f32,
    ) -> Option<(AppId, wl_pointer::WlPointer)> {
        let (app_id, surface) = self
            .window_surfaces
            .lock()
            .expect("window surfaces poisoned")
            .get(&window)
            .cloned()?;
        let serial = self.next_configure_serial();
        let previous = *self.pointer_focus.lock().expect("pointer focus poisoned");
        if previous != Some((app_id, window)) {
            if let Some((old_app, old_window)) = previous {
                let old_surface = self
                    .window_surfaces
                    .lock()
                    .expect("window surfaces poisoned")
                    .get(&old_window)
                    .map(|(_, surface)| surface.clone());
                let mut apps = self.apps.lock().expect("app handles poisoned");
                if let Some(old_handles) = apps.get_mut(&old_app) {
                    if let Some(pointer) = &old_handles.pointer
                        && let Some(old_surface) = old_surface
                    {
                        pointer.leave(serial, &old_surface);
                    }
                    old_handles.pointer_window = None;
                }
            }
            let mut apps = self.apps.lock().expect("app handles poisoned");
            let handles = apps.get_mut(&app_id)?;
            let pointer = handles.pointer.as_ref()?;
            pointer.enter(serial, &surface, x as f64, y as f64);
            handles.pointer_window = Some(window);
            *self.pointer_focus.lock().expect("pointer focus poisoned") = Some((app_id, window));
            // 进入新 surface 时先恢复默认光标；APP 会在事件后重新发
            // set_shape（cursor-shape 的 serial 也来自这次 enter）。
            self.reset_cursor_shape(window);
        }
        let apps = self.apps.lock().expect("app handles poisoned");
        let pointer = apps.get(&app_id)?.pointer.clone()?;
        Some((app_id, pointer))
    }

    fn pointer_motion(
        &self,
        window: litway_protocol::WindowId,
        x: f32,
        y: f32,
        button: Option<(u32, bool)>,
    ) {
        // 记录指针位置：Chromium tooltip 不提供位置，由 server 按指针摆放。
        // 同一次 motion 后面还要读 frame_origin，合并为一次查找。
        let found = self.registry.find_window(window);
        if let Some((app, _)) = &found {
            app.set_last_pointer(window, x, y);
        }
        // popup 已合成进父窗口；点在 popup 上时把事件转发给 popup
        // surface，点在 popup 外则按 grab 语义关闭 popup 后再交给父窗口。
        let (target, target_x, target_y) = if let Some(target) = self.popup_target(window, x, y) {
            target
        } else if let Some(target) = self.subsurface_input_target(window, x, y) {
            // bubble 等 subsurface 有输入区域时，事件转发给它的 surface。
            target
        } else {
            if button.is_some_and(|(_, pressed)| pressed) {
                self.dismiss_popups_for_parent(window);
            }
            // client 看到的是按 window geometry 裁剪后的帧；转发给父
            // surface 时必须加回裁剪偏移，否则鼠标会偏左上。
            let origin = found
                .as_ref()
                .map(|(_, window)| window.frame_origin())
                .unwrap_or((0, 0));
            let (surface_x, surface_y) = surface_pointer_coords(origin, x, y);
            (window, surface_x, surface_y)
        };
        if button.is_some_and(|(_, pressed)| pressed) {
            // 点击 popup/subsurface 时不能把键盘焦点从父窗口移走：Chromium
            // 的菜单在父 toplevel 收到 keyboard leave 时会关闭，导致点击
            // 菜单项/bubble 无效。
            let target_has_parent_window = self
                .popups
                .lock()
                .expect("popups poisoned")
                .contains_key(&target)
                || self
                    .subsurfaces
                    .lock()
                    .expect("subsurfaces poisoned")
                    .contains_key(&target);
            if !target_has_parent_window {
                // 点击窗口同时给它键盘焦点；text_input_v3 的 enter 依赖这个。
                self.ensure_keyboard_focus(target);
            }
        }
        let Some((app_id, pointer)) = self.ensure_pointer_focus(target, target_x, target_y) else {
            return;
        };
        let serial = self.next_configure_serial();
        let now = input_time();
        pointer.motion(now, target_x as f64, target_y as f64);
        if let Some((button, pressed)) = button {
            let state = if pressed {
                wl_pointer::ButtonState::Pressed
            } else {
                wl_pointer::ButtonState::Released
            };
            pointer.button(serial, now, button, state);
        }
        pointer.frame();
        tracing::debug!(
            window = target,
            app = app_id,
            x = target_x,
            y = target_y,
            ?button,
            "injected pointer input"
        );
    }

    fn pointer_axis(&self, window: litway_protocol::WindowId, axis: u8, value: f32) {
        // 滚轮跟随当前 pointer focus：popup 打开时应滚动 popup 内容。
        let target = self
            .pointer_focus
            .lock()
            .expect("pointer focus poisoned")
            .map(|(_, window)| window)
            .unwrap_or(window);
        let Some((app_id, pointer)) = self.ensure_pointer_focus(target, 0.0, 0.0) else {
            return;
        };
        let axis = if axis == 0 {
            wl_pointer::Axis::VerticalScroll
        } else {
            wl_pointer::Axis::HorizontalScroll
        };
        // GPUI 等客户端在 axis_source=Wheel 时忽略连续 axis，只处理
        // axis_discrete；因此同时发送离散 notch 和连续值。
        let notches = (value / 15.0).round() as i32;
        let notches = if notches == 0 && value != 0.0 {
            value.signum() as i32
        } else {
            notches
        };
        pointer.axis_discrete(axis, notches);
        pointer.axis(input_time(), axis, value as f64);
        pointer.frame();
        tracing::debug!(window, app = app_id, ?axis, value, "injected pointer axis");
    }

    /// 把 registry 里的新配置通知到 output/toplevel；fps 由 timer 每 tick 读取。
    fn apply_config(&self, app: AppId) {
        let Some(app_state) = self.registry.get(app) else {
            return;
        };
        let config = *app_state.config.lock().expect("app config poisoned");
        let handles = self
            .apps
            .lock()
            .expect("app handles poisoned")
            .get(&app)
            .cloned();
        let Some(handles) = handles else {
            return;
        };

        if let Some(output) = &handles.output {
            output::send_output_config(output, config);
        }
        if let Some(toplevel) = &handles.toplevel {
            toplevel.configure(config.width as i32, config.height as i32, Vec::new());
        }
        if let Some(surface) = &handles.xdg_surface {
            surface.configure(self.next_configure_serial());
        }
        tracing::info!(
            app,
            width = config.width,
            height = config.height,
            fps = config.fps,
            "应用动态配置"
        );
    }

    /// 计算 subsurface 最终合成到哪个 toplevel，以及父 surface 原点在
    /// root 可见区域中的坐标。嵌套 subsurface 最多解析 8 层，避免恶意
    /// 客户端构造环形父链导致栈溢出。
    pub(super) fn subsurface_root(
        &self,
        parent: litway_protocol::WindowId,
    ) -> Option<(litway_protocol::WindowId, (i32, i32))> {
        self.subsurface_root_depth(parent, 0)
    }

    fn subsurface_root_depth(
        &self,
        parent: litway_protocol::WindowId,
        depth: usize,
    ) -> Option<(litway_protocol::WindowId, (i32, i32))> {
        if depth > 8 {
            tracing::warn!(parent, "subsurface 父链过深，忽略");
            return None;
        }
        let nested = self
            .subsurfaces
            .lock()
            .expect("subsurfaces poisoned")
            .get(&parent)
            .map(|subsurface| (subsurface.parent, subsurface.position));
        if let Some((nested_parent, position)) = nested {
            let (root, origin) = self.subsurface_root_depth(nested_parent, depth + 1)?;
            return Some((root, (origin.0 + position.0, origin.1 + position.1)));
        }

        let popup = self
            .popups
            .lock()
            .expect("popups poisoned")
            .get(&parent)
            .map(|popup| (popup.root, popup.position, popup.geometry));
        if let Some((root, position, geometry)) = popup {
            // popup.position 是 window geometry 左上角；surface 原点还要
            // 减去 geometry 内的偏移。
            return Some((root, (position.0 - geometry.0, position.1 - geometry.1)));
        }

        let (_, window) = self.registry.find_window(parent)?;
        let (geometry_x, geometry_y, _, _) = window.geometry();
        Some((parent, (-geometry_x, -geometry_y)))
    }

    /// 销毁一个 subsurface 及其子 subsurface，并移除父窗口叠加层。
    pub(super) fn destroy_subsurface(&self, window: litway_protocol::WindowId) {
        let record = self
            .subsurfaces
            .lock()
            .expect("subsurfaces poisoned")
            .remove(&window);
        self.subsurface_resources
            .lock()
            .expect("subsurface resources poisoned")
            .remove(&window);
        self.window_surfaces
            .lock()
            .expect("window surfaces poisoned")
            .remove(&window);
        let children: Vec<_> = self
            .subsurfaces
            .lock()
            .expect("subsurfaces poisoned")
            .iter()
            .filter(|(_, subsurface)| subsurface.parent == window)
            .map(|(child, _)| *child)
            .collect();
        for child in children {
            self.destroy_subsurface(child);
        }
        if let Some(record) = record
            && let Some((_, root)) = self.registry.find_window(record.root)
            && root.remove_subsurface_overlay(window)
        {
            self.registry.bump();
        }
    }

    /// 父窗口/popup 销毁时清理挂在其上的所有 subsurface。
    pub(super) fn destroy_subsurfaces_for_parent(&self, parent: litway_protocol::WindowId) {
        let ids: Vec<_> = self
            .subsurfaces
            .lock()
            .expect("subsurfaces poisoned")
            .iter()
            .filter(|(_, subsurface)| subsurface.parent == parent || subsurface.root == parent)
            .map(|(window, _)| *window)
            .collect();
        for window in ids {
            self.destroy_subsurface(window);
        }
    }

    /// 销毁一个 popup 并清理协议/输入/叠加层状态。
    pub(super) fn destroy_popup(&self, window: litway_protocol::WindowId) {
        // popup 上可能挂着 subsurface；先清掉，避免残留叠加层。
        self.destroy_subsurfaces_for_parent(window);
        self.window_surfaces
            .lock()
            .expect("window surfaces poisoned")
            .remove(&window);
        let record = self.popups.lock().expect("popups poisoned").remove(&window);
        self.popup_resources
            .lock()
            .expect("popup resources poisoned")
            .remove(&window);
        if self
            .pointer_focus
            .lock()
            .expect("pointer focus poisoned")
            .is_some_and(|(_, focused)| focused == window)
        {
            *self.pointer_focus.lock().expect("pointer focus poisoned") = None;
        }
        if self
            .keyboard_focus
            .lock()
            .expect("keyboard focus poisoned")
            .is_some_and(|(_, focused)| focused == window)
        {
            *self.keyboard_focus.lock().expect("keyboard focus poisoned") = None;
        }

        // 子 popup 以当前 popup 为直接父对象，需要一起销毁。
        let children: Vec<_> = self
            .popups
            .lock()
            .expect("popups poisoned")
            .iter()
            .filter(|(_, popup)| popup.parent == window)
            .map(|(child, _)| *child)
            .collect();
        for child in children {
            self.destroy_popup(child);
        }

        // 移除父窗口上的叠加层，并让 writer 重发去掉 popup 的画面。
        if let Some(record) = record
            && let Some((_, parent)) = self.registry.find_window(record.root)
            && parent.remove_popup_overlay(window)
        {
            self.registry.bump();
        }
    }

    /// 点击 root 窗口上 popup 之外的区域时关闭所有 popup。
    fn dismiss_popups_for_parent(&self, parent: litway_protocol::WindowId) {
        let popups: Vec<_> = {
            let records = self.popups.lock().expect("popups poisoned");
            let resources = self
                .popup_resources
                .lock()
                .expect("popup resources poisoned");
            records
                .iter()
                .filter(|(_, popup)| popup.root == parent || popup.parent == parent)
                .map(|(window, _)| (*window, resources.get(window).cloned()))
                .collect()
        };
        for (window, popup) in popups {
            if !self
                .popups
                .lock()
                .expect("popups poisoned")
                .contains_key(&window)
            {
                continue;
            }
            if let Some(popup) = popup
                && popup.is_alive()
            {
                popup.popup_done();
            }
            self.destroy_popup(window);
        }
    }

    /// root 窗口销毁时清理挂在其上的所有 popup（含嵌套子 popup）。
    pub(super) fn destroy_popups_for_parent(&self, parent: litway_protocol::WindowId) {
        self.dismiss_popups_for_parent(parent);
    }

    /// 清理已从 registry 消失的 app 对应的 surface 与资源句柄。
    fn cleanup_missing(&self) {
        self.surfaces
            .lock()
            .expect("surfaces poisoned")
            .retain(|surface| {
                let state = surface.lock().expect("surface poisoned");
                state
                    .registry
                    .as_ref()
                    .is_some_and(|registry| registry.get(state.app_id).is_some())
            });

        self.apps
            .lock()
            .expect("app handles poisoned")
            .retain(|app, _| self.registry.get(*app).is_some());
        self.text_inputs
            .lock()
            .expect("text inputs poisoned")
            .retain(|handle| self.registry.get(handle.app_id).is_some());
        self.ime_targets
            .lock()
            .expect("ime targets poisoned")
            .retain(|_, handle| self.registry.get(handle.app_id).is_some());
        self.data_devices
            .lock()
            .expect("data devices poisoned")
            .retain(|_, device| device.is_alive());
        self.clipboard_synced
            .lock()
            .expect("clipboard synced poisoned")
            .retain(|app, _| self.registry.get(*app).is_some());
    }

    /// 按每个 app 的 fps 发布 pending 帧并发送 frame callback。
    pub(super) fn tick_surfaces(&self) {
        // 存活对象变化很慢；每 250 个 1ms tick 清理一次即可，避免每毫秒
        // 遍历 6 个 map 并逐个 registry.get。
        let tick = self.tick_count.fetch_add(1, Ordering::Relaxed) + 1;
        if tick == 1 || tick.is_multiple_of(CLEANUP_INTERVAL_TICKS) {
            self.cleanup_missing();
        }
        let surfaces = self.surfaces.lock().expect("surfaces poisoned").clone();

        for surface in surfaces {
            let mut state = surface.lock().expect("surface poisoned");
            let Some(app) = state
                .registry
                .as_ref()
                .and_then(|registry| registry.get(state.app_id))
            else {
                state.pending_frame = None;
                state.pending_callbacks.clear();
                continue;
            };

            let now = Instant::now();
            // fps 由配置决定、变化很少；每 250ms 重新读一次，避免每毫秒
            // 锁 window/app config。
            if state
                .fps_sampled_at
                .is_none_or(|at| now.saturating_duration_since(at) >= FPS_SAMPLE)
            {
                state.fps = state
                    .window
                    .and_then(|window| app.window(window))
                    .map(|window| window.config.lock().expect("window config poisoned").fps)
                    .unwrap_or_else(|| app.config.lock().expect("app config poisoned").fps)
                    .max(1);
                state.fps_sampled_at = Some(now);
            }
            let fps = state.fps.max(1);
            let publish_interval = Duration::from_secs_f64(1.0 / f64::from(fps));

            // 每 250ms 采样一次 convert+encode 单帧耗时：APP 若快于编码
            // 吞吐，就按编码节奏放行 frame callback，避免渲染会被丢弃的帧。
            let sample_due = state
                .pacing_sampled_at
                .is_none_or(|at| now.saturating_duration_since(at) >= PACING_SAMPLE);
            if sample_due {
                state.pacing_sampled_at = Some(now);
                state.pacing_frame_time = state
                    .window
                    .and_then(|window| app.window(window))
                    .and_then(|window| window.metrics.encode_frame_time());
                let paced = callback_interval(publish_interval, state.pacing_frame_time);
                // 只在节流间隔按毫秒变化时记录，避免均值抖动刷屏。
                let paced_ms = (paced > publish_interval).then(|| paced.as_millis());
                if paced_ms != state.pacing_logged_ms {
                    if let Some(paced_ms) = paced_ms {
                        tracing::debug!(
                            app = state.app_id,
                            window = state.window,
                            configured_ms = publish_interval.as_millis(),
                            encode_us = state.pacing_frame_time.map(|time| time.as_micros() as u64),
                            paced_ms,
                            "adaptive frame pacing"
                        );
                    }
                    state.pacing_logged_ms = paced_ms;
                }
            }

            if let Some(pending) = state.pending_frame.take() {
                let due = state
                    .last_publish
                    .map(|last| now.saturating_duration_since(last) >= publish_interval)
                    .unwrap_or(true);
                if due {
                    let window = state.window;
                    publish_pending(&mut state, &app, window, pending);
                    self.registry.bump();
                } else {
                    state.pending_frame = Some(pending);
                }
            }

            if state.pending_callbacks.is_empty() {
                continue;
            }
            let callback_interval = callback_interval(publish_interval, state.pacing_frame_time);
            let due = state
                .last_frame_callback
                .map(|last| now.saturating_duration_since(last) >= callback_interval)
                .unwrap_or(true);
            if !due {
                continue;
            }

            let count = state.pending_callbacks.len();
            for callback in state.pending_callbacks.drain(..) {
                if callback.is_alive() {
                    callback.done(0);
                }
            }
            tracing::debug!(app = state.app_id, count, "sent frame callbacks");
            state.last_frame_callback = Some(now);
        }
    }
}

/// 每个 Wayland client 的数据：记录它属于哪个 app。
pub(super) struct AppClientData {
    pub app_id: AppId,
    pub registry: Arc<AppRegistry>,
}

impl ClientData for AppClientData {
    fn initialized(&self, client_id: ClientId) {
        tracing::debug!(app = self.app_id, ?client_id, "wayland client initialized");
    }

    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        self.registry.remove(self.app_id);
        tracing::info!(
            app = self.app_id,
            ?client_id,
            ?reason,
            "wayland client disconnected"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的 DisplayHandle；Display 被 forget，避免测试期间关闭 socket。
    fn test_display_handle() -> wayland_server::DisplayHandle {
        let display =
            wayland_server::Display::<CompositorState>::new().expect("test display");
        let handle = display.handle();
        std::mem::forget(display);
        handle
    }

    #[test]
    fn callback_interval_only_slows_down() {
        let configured = Duration::from_millis(33);
        // 没有样本 / 编码更快时保持配置 fps。
        assert_eq!(callback_interval(configured, None), configured);
        assert_eq!(
            callback_interval(configured, Some(Duration::ZERO)),
            configured
        );
        assert_eq!(
            callback_interval(configured, Some(Duration::from_millis(8))),
            configured
        );
        // 编码慢于配置 fps 时按“单帧耗时 × 1.1”放行。
        assert_eq!(
            callback_interval(configured, Some(Duration::from_millis(50))),
            Duration::from_millis(55)
        );
        assert_eq!(
            callback_interval(configured, Some(Duration::from_micros(60_900))),
            Duration::from_micros(66_990)
        );
    }

    #[test]
    fn surface_pointer_coords_add_frame_origin() {
        assert_eq!(surface_pointer_coords((0, 0), 100.0, 50.0), (100.0, 50.0));
        assert_eq!(surface_pointer_coords((12, 34), 100.0, 50.0), (112.0, 84.0));
    }

    #[test]
    fn popup_local_coords_clip_and_apply_geometry_offset() {
        let popup = super::super::xdg::PopupRecord {
            parent: 1,
            root: 1,
            position: (100, 50),
            geometry: (2, 3, 80, 40),
        };
        // 点 (101,52) 在 popup 内，surface 坐标 = 叠加层坐标 + geometry 偏移。
        assert_eq!(popup_local_coords(&popup, 101.0, 52.0), Some((3.0, 5.0)));
        // 左下角 (179,89) 在范围内；(180,90) 已在右/下边界外。
        assert_eq!(popup_local_coords(&popup, 179.0, 89.0), Some((81.0, 42.0)));
        assert_eq!(popup_local_coords(&popup, 180.0, 89.0), None);
        assert_eq!(popup_local_coords(&popup, 179.0, 90.0), None);
        assert_eq!(popup_local_coords(&popup, 99.0, 50.0), None);
    }

    #[test]
    fn input_region_hit_tests() {
        // 未设置输入区域：整个 surface 可接收输入。
        assert!(input_region_contains(&None, (100, 50), 10.0, 10.0));
        assert!(input_region_contains(&None, (100, 50), 99.9, 49.9));
        assert!(!input_region_contains(&None, (100, 50), 100.0, 10.0));
        assert!(!input_region_contains(&None, (100, 50), -1.0, 10.0));

        // 显式矩形：命中矩形内部，边界右下开区间。
        let rects = Some(vec![(10, 5, 30, 20)]);
        assert!(input_region_contains(&rects, (100, 50), 10.0, 5.0));
        assert!(input_region_contains(&rects, (100, 50), 39.9, 24.9));
        assert!(!input_region_contains(&rects, (100, 50), 40.0, 10.0));
        assert!(!input_region_contains(&rects, (100, 50), 10.0, 25.0));

        // 空区域：不接收输入（bubble 关闭后 Chromium 会这样设置）。
        assert!(!input_region_contains(&Some(Vec::new()), (100, 50), 10.0, 10.0));
    }

    #[test]
    fn subsurface_root_tracks_window_geometry_and_nesting() {
        let registry = Arc::new(AppRegistry::new());
        let app = registry.add(
            1,
            AppConfig {
                width: 100,
                height: 50,
                fps: 60,
            },
        );
        let window = app.add_window(1);
        window.set_geometry((10, 20, 80, 30));
        let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
        let state = CompositorState {
            registry,
            owner: None,
            cmd_tx,
            default_config: AppConfig::default(),
            configure_serial: AtomicU32::new(0),
            tick_count: AtomicU64::new(0),
            session_fps: AtomicU16::new(0),
            #[cfg(not(target_env = "musl"))]
            egl: None,
            surfaces: Mutex::new(Vec::new()),
            apps: Mutex::new(HashMap::new()),
            window_surfaces: Mutex::new(HashMap::new()),
            window_toplevels: Mutex::new(HashMap::new()),
            window_xdg_surfaces: Mutex::new(HashMap::new()),
            window_maximized: Mutex::new(HashMap::new()),
            window_fullscreen: Mutex::new(HashMap::new()),
            dmabuf_params: Mutex::new(HashMap::new()),
            dmabuf_slot: AtomicU64::new(1),
            pointer_focus: Mutex::new(None),
            keyboard_focus: Mutex::new(None),
            popups: Mutex::new(HashMap::new()),
            subsurfaces: Mutex::new(HashMap::new()),
            popup_resources: Mutex::new(HashMap::new()),
            subsurface_resources: Mutex::new(HashMap::new()),
            text_inputs: Mutex::new(Vec::new()),
            ime_targets: Mutex::new(HashMap::new()),
            data_devices: Mutex::new(HashMap::new()),
            clipboard_synced: Mutex::new(HashMap::new()),
            display_handle: test_display_handle(),
        };

        // toplevel 帧已按 geometry 裁剪，surface 原点在 (-10,-20)。
        assert_eq!(state.subsurface_root(1), Some((1, (-10, -20))));

        // 嵌套 subsurface 累积父级 position。
        state.subsurfaces.lock().expect("subsurfaces").insert(
            2,
            SubsurfaceRecord {
                parent: 1,
                root: 1,
                position: (5, 6),
            },
        );
        assert_eq!(state.subsurface_root(2), Some((1, (-5, -14))));

        // popup 的 position 对应 geometry 左上角，surface 原点要减掉偏移。
        state.popups.lock().expect("popups").insert(
            3,
            super::super::xdg::PopupRecord {
                parent: 1,
                root: 1,
                position: (40, 50),
                geometry: (4, 6, 30, 20),
            },
        );
        assert_eq!(state.subsurface_root(3), Some((1, (36, 44))));
    }

    #[test]
    fn cleanup_removes_surfaces_and_handles_for_missing_apps() {
        let registry = Arc::new(AppRegistry::new());
        registry.add(1, AppConfig::default());
        let surface = Arc::new(Mutex::new(SurfaceState::new(1, Some(registry.clone()))));
        let (cmd_tx, _cmd_rx) = calloop::channel::channel::<CompositorCmd>();
        let state = CompositorState {
            registry: registry.clone(),
            owner: None,
            cmd_tx,
            default_config: AppConfig::default(),
            configure_serial: AtomicU32::new(0),
            tick_count: AtomicU64::new(0),
            session_fps: AtomicU16::new(0),
            #[cfg(not(target_env = "musl"))]
            egl: None,
            surfaces: Mutex::new(vec![surface]),
            apps: Mutex::new(HashMap::from([(1, AppHandles::default())])),
            window_surfaces: Mutex::new(HashMap::new()),
            window_toplevels: Mutex::new(HashMap::new()),
            window_xdg_surfaces: Mutex::new(HashMap::new()),
            window_maximized: Mutex::new(HashMap::new()),
            window_fullscreen: Mutex::new(HashMap::new()),
            dmabuf_params: Mutex::new(HashMap::new()),
            dmabuf_slot: AtomicU64::new(1),
            pointer_focus: Mutex::new(None),
            keyboard_focus: Mutex::new(None),
            popups: Mutex::new(HashMap::new()),
            subsurfaces: Mutex::new(HashMap::new()),
            popup_resources: Mutex::new(HashMap::new()),
            subsurface_resources: Mutex::new(HashMap::new()),
            text_inputs: Mutex::new(Vec::new()),
            ime_targets: Mutex::new(HashMap::new()),
            data_devices: Mutex::new(HashMap::new()),
            clipboard_synced: Mutex::new(HashMap::new()),
            display_handle: test_display_handle(),
        };

        state.cleanup_missing();
        assert_eq!(state.surfaces.lock().unwrap().len(), 1);
        assert_eq!(state.apps.lock().unwrap().len(), 1);

        registry.remove(1);
        state.cleanup_missing();
        assert!(state.surfaces.lock().unwrap().is_empty());
        assert!(state.apps.lock().unwrap().is_empty());
    }
}
