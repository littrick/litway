//! Minimal Wayland compositor endpoint.
//!
//! This module only owns the transport skeleton: a `UnixListener`, the
//! `wayland-server` display, client registration and disconnect cleanup. The
//! actual globals (compositor/shm/xdg-shell) are added in later tasks.

mod data_device;
mod dmabuf;
mod output;
pub mod relay;
mod seat;
mod shm;
mod state;
mod surface;
mod text_input;
mod xdg;

use std::collections::HashMap;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use calloop::generic::Generic;
use calloop::ping::{Ping, make_ping};
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, Mode, PostAction};
use wayland_server::backend::ClientData;
use wayland_server::{Display, DisplayHandle};

use crate::registry::{AppConfig, AppRegistry, SessionId};
use litway_protocol::AppId;

use state::{AppClientData, CompositorState};

/// surface tick 的全局粒度。
///
/// 1ms 足够覆盖 240fps 的配置（受调度量化影响，实际接近 200fps），
/// 同时避免为每个 app 单独维护 calloop Timer。
const TICK: Duration = Duration::from_millis(1);

/// tokio 侧发给 Wayland 线程的命令。
#[derive(Debug, Clone)]
pub enum CompositorCmd {
    /// 重新把 registry 中的配置下发到 output / xdg_toplevel。
    ApplyConfig(AppId),
    PointerMotion {
        window: litway_protocol::WindowId,
        x: f32,
        y: f32,
    },
    PointerButton {
        window: litway_protocol::WindowId,
        x: f32,
        y: f32,
        button: u32,
        pressed: bool,
    },
    KeyEvent {
        window: litway_protocol::WindowId,
        keycode: u32,
        pressed: bool,
        modifiers: u32,
    },
    /// 本地 IME 组词/上屏/删除上下文。
    ImePreedit {
        window: litway_protocol::WindowId,
        text: String,
        cursor_begin: i32,
        cursor_end: i32,
    },
    ImeCommit {
        window: litway_protocol::WindowId,
        text: String,
    },
    ImeDeleteSurrounding {
        window: litway_protocol::WindowId,
        before: u32,
        after: u32,
    },
    /// client 本地窗口状态变化（用户最大化/全屏）；同步 configure 给 APP。
    SyncWindowState {
        window: litway_protocol::WindowId,
        maximized: bool,
        fullscreen: bool,
    },
    PointerAxis {
        window: litway_protocol::WindowId,
        axis: u8,
        value: f32,
    },
    ApplyWindowConfig {
        window: litway_protocol::WindowId,
        width: u32,
        height: u32,
        fps: u16,
    },
    ResizeWindow {
        window: litway_protocol::WindowId,
        width: u32,
        height: u32,
    },
    /// 向 APP 发送 xdg_toplevel.close。
    CloseWindow { window: litway_protocol::WindowId },
    /// client 指定的 session 帧率上限；应用到已有窗口与后续新窗口。
    SetSessionFps { fps: u16 },
    /// 剪贴板内容变化；各 compositor 刷新当前焦点 app 的 selection。
    ClipboardChanged,
}

/// Handle to the Wayland thread. Dropping it stops the event loop and joins.
pub struct WaylandHandle {
    stop_flag: Arc<AtomicBool>,
    ping: Ping,
    cmd_tx: calloop::channel::Sender<CompositorCmd>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl WaylandHandle {
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.ping.ping();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }

    /// 供 TCP 侧发送动态配置命令。
    pub fn command_sender(&self) -> calloop::channel::Sender<CompositorCmd> {
        self.cmd_tx.clone()
    }
}

impl Drop for WaylandHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct LoopData {
    display: Display<CompositorState>,
    state: CompositorState,
    display_handle: DisplayHandle,
    listener: UnixListener,
}

impl LoopData {
    fn dispatch(&mut self) -> io::Result<PostAction> {
        match self.display.dispatch_clients(&mut self.state) {
            Ok(0) => {}
            Ok(count) => tracing::trace!(count, "dispatched wayland requests"),
            Err(error) => tracing::warn!(%error, "wayland dispatch error"),
        }
        if let Err(error) = self.display.flush_clients() {
            tracing::warn!(%error, "wayland flush error");
        }
        Ok(PostAction::Continue)
    }

    fn accept_all(&mut self) -> io::Result<PostAction> {
        loop {
            match self.listener.accept() {
                Ok((stream, _addr)) => {
                    let app_id = self.state.registry.alloc_app_id();
                    let mut config = self.state.default_config;
                    let session_fps = self.state.session_fps.load(Ordering::Relaxed);
                    if session_fps > 0 {
                        config.fps = session_fps;
                    }
                    let app_state = self.state.registry.add_owned(
                        app_id,
                        config,
                        self.state.owner,
                        Some(self.state.cmd_tx.clone()),
                    );

                    let wayland_stream = match relay::spawn_relay(
                        stream,
                        app_id,
                        app_state,
                        self.state.registry.traffic.clone(),
                    ) {
                        Ok(stream) => stream,
                        Err(error) => {
                            self.state.registry.remove(app_id);
                            tracing::warn!(app = app_id, %error, "relay setup failed");
                            continue;
                        }
                    };

                    let data: Arc<dyn ClientData> = Arc::new(AppClientData {
                        app_id,
                        registry: self.state.registry.clone(),
                    });

                    match self.display_handle.insert_client(wayland_stream, data) {
                        Ok(_) => tracing::info!(app = app_id, "app connected"),
                        Err(error) => {
                            self.state.registry.remove(app_id);
                            tracing::warn!(app = app_id, %error, "insert_client failed");
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => return Err(error),
            }
        }

        if let Err(error) = self.display_handle.flush_clients() {
            tracing::warn!(%error, "flush after accept failed");
        }
        Ok(PostAction::Continue)
    }
}

/// Start the Wayland event loop on a dedicated thread.
///
/// `listener` must already be bound to the display socket. The returned handle
/// stops and joins the thread when dropped.
pub fn start(
    listener: UnixListener,
    registry: Arc<AppRegistry>,
    default_config: AppConfig,
) -> io::Result<WaylandHandle> {
    start_with_dmabuf(listener, registry, default_config, true)
}

/// 测试/工具用：可显式关闭 dmabuf 全局。
pub fn start_with_dmabuf(
    listener: UnixListener,
    registry: Arc<AppRegistry>,
    default_config: AppConfig,
    dmabuf: bool,
) -> io::Result<WaylandHandle> {
    start_owned(listener, registry, default_config, None, dmabuf)
}

/// 启动一个归属某个 client 的 compositor；`None` 表示 legacy 全局 compositor。
pub fn start_owned(
    listener: UnixListener,
    registry: Arc<AppRegistry>,
    default_config: AppConfig,
    owner: Option<SessionId>,
    dmabuf: bool,
) -> io::Result<WaylandHandle> {
    type Ready = Result<(Ping, Arc<AtomicBool>), String>;
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Ready>(1);
    let (cmd_tx, cmd_rx) = calloop::channel::channel::<CompositorCmd>();
    let thread_cmd_tx = cmd_tx.clone();

    let join = std::thread::Builder::new()
        .name("litway-wayland".into())
        .spawn(move || {
            match init(
                listener,
                registry,
                default_config,
                owner,
                dmabuf,
                thread_cmd_tx,
                cmd_rx,
            ) {
                Ok((mut event_loop, mut data, ping, stop_flag)) => {
                    let _ = ready_tx.send(Ok((ping, stop_flag.clone())));
                    while !stop_flag.load(Ordering::Acquire) {
                        if let Err(error) = event_loop.dispatch(None, &mut data) {
                            tracing::error!(%error, "wayland event loop stopped");
                            break;
                        }
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "failed to initialize wayland loop");
                    let _ = ready_tx.send(Err(error));
                }
            }
        })?;

    match ready_rx.recv() {
        Ok(Ok((ping, stop_flag))) => Ok(WaylandHandle {
            stop_flag,
            ping,
            cmd_tx,
            join: Some(join),
        }),
        Ok(Err(error)) => {
            let _ = join.join();
            Err(io::Error::other(error))
        }
        Err(_) => {
            let _ = join.join();
            Err(io::Error::other("wayland thread exited before setup"))
        }
    }
}

type InitResult = Result<
    (
        EventLoop<'static, LoopData>,
        LoopData,
        Ping,
        Arc<AtomicBool>,
    ),
    String,
>;

fn init(
    listener: UnixListener,
    registry: Arc<AppRegistry>,
    default_config: AppConfig,
    owner: Option<SessionId>,
    dmabuf: bool,
    cmd_tx: calloop::channel::Sender<CompositorCmd>,
    cmd_rx: calloop::channel::Channel<CompositorCmd>,
) -> InitResult {
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;

    let display = Display::<CompositorState>::new().map_err(|error| error.to_string())?;
    let display_handle = display.handle();
    // 每个 compositor 在自己的线程上创建 EGL 上下文；失败时只广告 LINEAR。
    #[cfg(not(target_env = "musl"))]
    let egl = if dmabuf {
        crate::egl::Importer::new()
    } else {
        None
    };
    surface::create_globals(&display_handle);
    shm::create_globals(&display_handle);
    text_input::create_globals(&display_handle);
    // 没有可访问 GPU 时不注册 dmabuf，避免软件 Vulkan 客户端误用后失败。
    if dmabuf {
        dmabuf::create_globals(&display_handle);
    }
    output::create_globals(&display_handle);
    seat::create_globals(&display_handle);
    data_device::create_globals(&display_handle);
    xdg::create_globals(&display_handle);

    // Duplicate the fds for calloop; the originals stay owned by `LoopData`.
    let listener_fd = listener
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| error.to_string())?;
    let display_fd = display
        .as_fd()
        .try_clone_to_owned()
        .map_err(|error| error.to_string())?;

    let event_loop: EventLoop<LoopData> =
        EventLoop::try_new().map_err(|error| error.to_string())?;
    let (ping, ping_source) = make_ping().map_err(|error| error.to_string())?;
    let stop_flag = Arc::new(AtomicBool::new(false));

    {
        let handle = event_loop.handle();
        handle
            .insert_source(
                Generic::new(display_fd, Interest::READ, Mode::Level),
                |_readiness, _fd, data: &mut LoopData| data.dispatch(),
            )
            .map_err(|error| error.to_string())?;
        handle
            .insert_source(
                Generic::new(listener_fd, Interest::READ, Mode::Level),
                |_readiness, _fd, data: &mut LoopData| data.accept_all(),
            )
            .map_err(|error| error.to_string())?;
        handle
            .insert_source(ping_source, |_, _, _data: &mut LoopData| {})
            .map_err(|error| error.to_string())?;
        handle
            .insert_source(cmd_rx, |event, _, data: &mut LoopData| {
                if let calloop::channel::Event::Msg(cmd) = event {
                    data.state.apply_cmd(cmd);
                    if let Err(error) = data.display.flush_clients() {
                        tracing::warn!(%error, "flush after apply_cmd failed");
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        handle
            .insert_source(
                Timer::from_duration(TICK),
                |_deadline, _, data: &mut LoopData| {
                    data.state.tick_surfaces();
                    if let Err(error) = data.display.flush_clients() {
                        tracing::warn!(%error, "flush after timer tick failed");
                    }
                    TimeoutAction::ToDuration(TICK)
                },
            )
            .map_err(|error| error.to_string())?;
    }

    let data = LoopData {
        display,
        state: CompositorState {
            registry,
            owner,
            cmd_tx,
            default_config,
            configure_serial: AtomicU32::new(0),
            session_fps: AtomicU16::new(0),
            #[cfg(not(target_env = "musl"))]
            egl,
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
            display_handle: display_handle.clone(),
        },
        display_handle,
        listener,
    };

    Ok((event_loop, data, ping, stop_flag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tick_is_fine_enough_for_240_fps() {
        assert!(TICK <= Duration::from_secs_f64(1.0 / 240.0));
    }
}
