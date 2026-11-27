use std::collections::HashMap;
use std::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wayland_protocols::xdg::shell::server::{xdg_surface, xdg_toplevel};
use wayland_server::Resource;
use wayland_server::backend::{ClientData, ClientId, DisconnectReason};
use wayland_server::protocol::{wl_keyboard, wl_output, wl_pointer, wl_surface};

use crate::registry::{AppConfig, AppRegistry, SessionId};
use litway_protocol::AppId;

use super::CompositorCmd;
use super::output;
use super::surface::{SurfaceState, publish_pending};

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
}

/// 编码耗时的采样间隔；1ms tick 不必每次都加锁读滑动均值。
const PACING_SAMPLE: Duration = Duration::from_millis(250);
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
                let fps = self
                    .registry
                    .find_window(window)
                    .map(|(_, window)| window.config.lock().expect("window config poisoned").fps)
                    .unwrap_or(60);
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

    fn key_event(
        &self,
        window: litway_protocol::WindowId,
        keycode: u32,
        pressed: bool,
        modifiers: u32,
    ) {
        let Some((app_id, surface)) = self
            .window_surfaces
            .lock()
            .expect("window surfaces poisoned")
            .get(&window)
            .cloned()
        else {
            return;
        };
        let serial = self.next_configure_serial();
        let previous = *self.keyboard_focus.lock().expect("keyboard focus poisoned");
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
                    if let Some(keyboard) = &old_handles.keyboard
                        && let Some(old_surface) = old_surface
                    {
                        keyboard.leave(serial, &old_surface);
                    }
                    old_handles.keyboard_window = None;
                }
            }
            let mut apps = self.apps.lock().expect("app handles poisoned");
            let Some(handles) = apps.get_mut(&app_id) else {
                return;
            };
            let Some(keyboard) = &handles.keyboard else {
                return;
            };
            keyboard.enter(serial, &surface, Vec::new());
            handles.keyboard_window = Some(window);
            *self.keyboard_focus.lock().expect("keyboard focus poisoned") = Some((app_id, window));
        }
        let mut apps = self.apps.lock().expect("app handles poisoned");
        let Some(handles) = apps.get_mut(&app_id) else {
            return;
        };
        let Some(keyboard) = &handles.keyboard else {
            return;
        };
        keyboard.modifiers(serial, modifiers, 0, 0, 0);
        let state = if pressed {
            wl_keyboard::KeyState::Pressed
        } else {
            wl_keyboard::KeyState::Released
        };
        keyboard.key(serial, 0, keycode, state);
        tracing::debug!(
            window,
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
        let Some((app_id, pointer)) = self.ensure_pointer_focus(window, x, y) else {
            return;
        };
        let serial = self.next_configure_serial();
        pointer.motion(0, x as f64, y as f64);
        if let Some((button, pressed)) = button {
            let state = if pressed {
                wl_pointer::ButtonState::Pressed
            } else {
                wl_pointer::ButtonState::Released
            };
            pointer.button(serial, 0, button, state);
        }
        pointer.frame();
        tracing::debug!(
            window,
            app = app_id,
            x,
            y,
            ?button,
            "injected pointer input"
        );
    }

    fn pointer_axis(&self, window: litway_protocol::WindowId, axis: u8, value: f32) {
        let Some((app_id, pointer)) = self.ensure_pointer_focus(window, 0.0, 0.0) else {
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
        pointer.axis(0, axis, value as f64);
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
    }

    /// 按每个 app 的 fps 发布 pending 帧并发送 frame callback。
    pub(super) fn tick_surfaces(&self) {
        self.cleanup_missing();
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

            let fps = state
                .window
                .and_then(|window| app.window(window))
                .map(|window| window.config.lock().expect("window config poisoned").fps)
                .unwrap_or_else(|| app.config.lock().expect("app config poisoned").fps)
                .max(1);
            let publish_interval = Duration::from_secs_f64(1.0 / f64::from(fps));
            let now = Instant::now();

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
