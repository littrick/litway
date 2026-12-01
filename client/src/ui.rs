//! GPUI 客户端窗口。
//!
//! 每个 toplevel 窗口一个 GPUI window；窗口内容来自 `ClientState` 中该
//! window 的最新帧，不做合成，也不依赖 Wayland。

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    App, Application, Bounds, Context, CursorStyle, FocusHandle, ImageSource, InputHandler,
    IntoElement, KeyDownEvent, KeyUpEvent, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PathBuilder, Pixels, Point, Render, RenderImage, ResizeEdge, ScrollDelta,
    ScrollWheelEvent, SharedString, TitlebarOptions, UTF16Selection, Window, WindowBounds,
    WindowControlArea, WindowDecorations, WindowHandle, WindowKind as GpuiWindowKind, WindowOptions,
    canvas, div, img, point, prelude::*, px, rgb, rgba, size,
};
use litway_protocol::{
    ClientMsg, CursorShape, ImeRect, WindowId, WindowKind as ProtocolWindowKind, format_latency,
    format_rate,
};

use crate::store::{ClientState, PreparedFrame, WindowRequest, WindowSlot};

/// 标题栏字号；标题栏高度以它为基准，改字号时整体等比变化。
const HEADER_FONT_SIZE: f32 = 14.0;

/// 自绘 titlebar 高度 = 字号 × 2.0（当前 28px，容纳单行标题/信息）。
/// 窗口内容区仍保持 APP framebuffer 尺寸。
const HEADER_HEIGHT: f32 = HEADER_FONT_SIZE * 2.0;

/// 标题栏左右内边距。
const HEADER_PADDING: f32 = 12.0;

/// 全屏时右侧额外留白，避免 4 个按钮贴着屏幕边缘。
const HEADER_FULLSCREEN_RIGHT_PADDING: f32 = 28.0;

/// 标题栏控制按钮的尺寸。
const TITLE_BUTTON_SIZE: f32 = 30.0;

/// 标题栏控制按钮图标的绘制区域。
const TITLE_ICON_SIZE: f32 = 16.0;

/// 单个窗口两次上传图像的最小间隔；单窗口最高 60fps，降低显示延迟。
const MIN_UPLOAD_INTERVAL: Duration = Duration::from_micros(16_667);

/// 所有窗口共享的 GPU 上传预算：约 240 帧/秒。
///
/// 每个 RenderImage 都会在 GPUI atlas 里分配纹理；窗口多时按
/// `1s × 窗口数 / 240` 作为单窗口间隔，8 窗口时每窗口仍有约 30fps
/// 的显示上限（原先 60/s 总预算会让 8 窗口只剩 ~7.5fps）。
const MAX_UPLOADS_PER_SECOND: u32 = 240;

/// 远端画面最小尺寸。
///
/// 窗口被拖到接近 0 时 GPUI/Blade 会绘制零尺寸或极小的 Wayland surface，
/// Intel Arc 驱动会直接 `ERROR_DEVICE_LOST`。用 xdg min_size 阻止用户
/// 缩到该阈值以下，同时避免 server 下发 0/1 像素尺寸时窗口被缩没。
const MIN_CONTENT_WIDTH: u32 = 160;
const MIN_CONTENT_HEIGHT: u32 = 120;

fn upload_interval(window_count: usize) -> Duration {
    let windows = window_count.max(1) as u64;
    MIN_UPLOAD_INTERVAL.max(Duration::from_micros(
        1_000_000 * windows / MAX_UPLOADS_PER_SECOND as u64,
    ))
}

/// 从右下角开始窗口 resize。
///
/// Windows 的 GPUI 没有实现 `start_window_resize`（默认是 no-op），且它会
/// 拦截 `WM_NCLBUTTONDOWN` 当成 GPUI 点击。这里用
/// `WM_SYSCOMMAND | SC_SIZE | WMSZ_BOTTOMRIGHT`（GPUI 对该消息返回 None，
/// 交给 DefWindowProc 进入原生缩放循环）；其他平台仍走 GPUI 的
/// `start_window_resize`。
fn start_bottom_right_resize(window: &mut Window) {
    #[cfg(windows)]
    if let Some(hwnd) = win32_hwnd(window) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
        use windows::Win32::UI::WindowsAndMessaging::{
            PostMessageW, SC_SIZE, WMSZ_BOTTOMRIGHT, WM_SYSCOMMAND,
        };
        // SAFETY: hwnd 来自当前窗口；ReleaseCapture 让系统缩放循环接管
        // 鼠标，PostMessage 只投递系统命令。
        unsafe {
            let _ = ReleaseCapture();
            let _ = PostMessageW(
                Some(hwnd),
                WM_SYSCOMMAND,
                WPARAM((SC_SIZE | WMSZ_BOTTOMRIGHT) as usize),
                LPARAM(0),
            );
        }
        return;
    }
    window.start_window_resize(ResizeEdge::BottomRight);
}

/// 内容区边缘 12px 内视为窗口 resize 命中区。
fn content_resize_edge(x: f32, y: f32, width: f32, height: f32) -> Option<ResizeEdge> {
    let left = x <= 12.0;
    let right = x >= width - 12.0;
    let bottom = y >= height - 12.0;
    match (left, right, bottom) {
        (true, _, true) => Some(ResizeEdge::BottomLeft),
        (_, true, true) => Some(ResizeEdge::BottomRight),
        (_, _, true) => Some(ResizeEdge::Bottom),
        (true, _, _) => Some(ResizeEdge::Left),
        (_, true, _) => Some(ResizeEdge::Right),
        _ => None,
    }
}

/// 关闭一个 GPUI 窗口。
///
/// Windows 上 GPUI 的 `Window::drop` 把 `DestroyWindow` 投递到 foreground
/// executor。若这是最后一个窗口，`Application::run` 会在任务执行前返回、
/// executor 随 Application 丢弃，HWND 就泄漏成僵尸窗口（进程仍在、窗口
/// 永远关不掉）。这里改成先标记关闭，再投递 `WM_CLOSE` 让原生窗口销毁；
/// `on_window_should_close` 对已标记的窗口返回 true，GPUI 的 WM_DESTROY
/// 路径会同步把窗口从 app 中移除。
fn close_gpui_window(window: &mut Window, state: &ClientState, id: WindowId) {
    state.mark_window_closed(id);
    #[cfg(windows)]
    if let Some(hwnd) = win32_hwnd(window) {
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_CLOSE};
        // SAFETY: hwnd 来自当前窗口；这里只投递 WM_CLOSE 消息。
        if unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok() {
            tracing::debug!(window = id, "close via WM_CLOSE");
            return;
        }
    }
    tracing::debug!(window = id, "close via remove_window");
    window.remove_window();
}

#[cfg(windows)]
fn win32_hwnd(window: &Window) -> Option<windows::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let handle = HasWindowHandle::window_handle(window).ok()?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win) => Some(windows::Win32::Foundation::HWND(
            win.hwnd.get() as *mut core::ffi::c_void,
        )),
        _ => None,
    }
}

/// 首个窗口创建失败时视为致命：显示环境不可用，重试只会刷日志。
/// popup 依赖父窗口，不应单独触发退出。
fn first_window_failure_is_fatal(opened_any: bool, is_popup: bool) -> bool {
    !opened_any && !is_popup
}

/// 启动 GPUI 主循环。调用方应在主线程调用，tokio 网络任务在后台运行。
pub fn run(
    state: Arc<ClientState>,
    exit_when_empty: bool,
    show_titlebar: bool,
    show_hud: bool,
) -> anyhow::Result<()> {
    loop {
        run_gui(state.clone(), exit_when_empty, show_titlebar, show_hud);
        // GPUI 在最后一个窗口移除后会返回；若 Launch 仍存活，等待新窗口
        // 出现后重新启动 Application。
        std::thread::sleep(Duration::from_millis(50));
        // 无法创建首批窗口属于环境问题（缺少显示服务等），重试没有意义，
        // 直接以错误退出，避免进程无限重试。
        if let Some(error) = state.ui_error() {
            anyhow::bail!(error);
        }
        if let Some(error) = state.connection_error() {
            anyhow::bail!(error);
        }
        if exit_when_empty
            && state.launch_exited()
            && !state.has_open_windows()
            && state.launch_exit_grace_elapsed()
        {
            break;
        }
        if !wait_for_window(&state, exit_when_empty) {
            break;
        }
    }
    Ok(())
}

/// 运行一轮 GPUI 事件循环；窗口为空时 GPUI 会自行返回。
/// UI 循环代数。
///
/// GPUI 的 foreground executor 在 `Application::run` 返回后仍可能继续
/// 执行旧任务。若旧循环不清退，它会和新循环同时为同一个 window 建窗口，
/// 留下无人管理的僵尸 HWND（关闭最后一个窗口后的“窗口残留”）。
static UI_GENERATION: AtomicU64 = AtomicU64::new(0);

fn run_gui(
    state: Arc<ClientState>,
    exit_when_empty: bool,
    show_titlebar: bool,
    show_hud: bool,
) {
    let generation = UI_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    Application::new().run(move |cx: &mut App| {
        let state = state.clone();
        cx.spawn(async move |cx| {
            let mut windows: HashMap<WindowId, WindowHandle<WindowView>> = HashMap::new();
            // 是否成功打开过任何窗口；首个窗口就失败说明显示环境不可用。
            let mut opened_any = false;
            loop {
                // 新的 Application 已经启动（或本 Application 已退出）：旧循环
                // 必须立即退出，不能再碰 state/建窗。
                if UI_GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                let current = state.window_ids();
                // Launch 进程先退出但仍有窗口时继续显示（code/browser 等
                // launcher 会在 GUI 窗口创建后立刻 exit 0）；等最后一个窗口
                // 关闭后再退出。
                if exit_when_empty
                    && state.launch_exited()
                    && !state.has_open_windows()
                    && state.launch_exit_grace_elapsed()
                {
                    tracing::info!(
                        code = state.launch_code(),
                        "launch process exited; exiting client"
                    );
                    let _ = cx.update(|cx| cx.quit());
                    return;
                }
                if let Some(error) = state.connection_error() {
                    tracing::error!(%error, "server connection closed; exiting client");
                    let _ = cx.update(|cx| cx.quit());
                    return;
                }

                for id in &current {
                    // 建窗是异步循环里最重的操作；再次确认代数，避免旧循环
                    // 在切代中途创建重复窗口。
                    if UI_GENERATION.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    // current 是循环开始时的 id 快照；server 可能已发 WindowClosed，
                    // 不能只靠 closed 标记，必须确认 slot 仍然存在，否则会从
                    // 旧快照重新打开一个没有后续帧的静态窗口。
                    if windows.contains_key(id) || state.is_window_closed(*id) {
                        continue;
                    }
                    let Some(slot) = state.window(*id) else {
                        continue;
                    };
                    let id = *id;
                    let view_state = state.clone();
                    let (width, height) = slot.size();
                    let is_popup = slot.kind() == ProtocolWindowKind::Popup;
                    // popup 需要父窗口在屏幕上；父窗口还没创建时下一拍再试。
                    let parent_info = slot.parent().and_then(|parent| {
                        windows.get(&parent).and_then(|handle| {
                            handle
                                .update(cx, |_, window, _| {
                                    // window_bounds/calculate_client_rect 给出内容区
                                    // 原点；bounds() 是创建时的外框参数，带标题栏偏移。
                                    (
                                        window.window_bounds().get_bounds(),
                                        window.scale_factor(),
                                    )
                                })
                                .ok()
                        })
                    });
                    if is_popup && slot.parent().is_some() && parent_info.is_none() {
                        continue;
                    }
                    // APP 尺寸/坐标是物理像素，GPUI 窗口是逻辑像素；
                    // popup 必须按父窗口的 DPI 缩放换算，否则位置和大小都会偏大。
                    // 优先用“父 surface 物理宽 / GPUI 逻辑宽”，比
                    // window.scale_factor() 更可靠；后者在部分 Windows
                    // 环境下返回 1.0。
                    let parent_surface_size = slot
                        .parent()
                        .and_then(|parent| state.window(parent))
                        .map(|slot| slot.size())
                        .unwrap_or((0, 0));
                    let display_scale = if is_popup {
                        parent_info
                            .and_then(|(bounds, scale)| {
                                let surface_width = parent_surface_size.0 as f32;
                                let logical_width = f32::from(bounds.size.width);
                                (logical_width > 0.0)
                                    .then_some((surface_width / logical_width).max(0.01))
                                    .or(Some(scale.max(0.01)))
                            })
                            .unwrap_or(1.0)
                    } else {
                        1.0
                    };
                    // Wayland 下窗口位置由合成器决定。GPUI 会把这里的
                    // origin 带进 xdg_surface.set_window_geometry；如果保留
                    // (80,80)，合成器会把内容偏移 80px，拖动缩放时表现为
                    // 窗口位置跳变。X11/Windows 仍用 80,80 作为初始位置。
                    // 多个 toplevel 都用同一个默认原点会完全重叠，看起来像
                    // 新 surface 覆盖了旧窗口；按已开窗口数做简单级联。
                    let cascade = (windows.len().min(8) as f32) * 32.0;
                    let origin = if let Some((parent_bounds, _)) = parent_info {
                        let (x, y) = slot.position();
                        parent_bounds.origin
                            + point(
                                px(x as f32 / display_scale),
                                px(y as f32 / display_scale),
                            )
                    } else if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                        point(px(0.), px(0.))
                    } else {
                        point(px(80. + cascade), px(80. + cascade))
                    };
                    let header = if show_titlebar && !is_popup {
                        HEADER_HEIGHT
                    } else {
                        0.0
                    };
                    let (content_width, content_height) = if is_popup {
                        (
                            (width as f32 / display_scale).max(1.0),
                            (height as f32 / display_scale).max(1.0),
                        )
                    } else if width > 0 {
                        (width.max(MIN_CONTENT_WIDTH) as f32, height.max(MIN_CONTENT_HEIGHT) as f32)
                    } else {
                        (800., 600.)
                    };
                    let bounds = Bounds::new(
                        origin,
                        size(px(content_width), px(content_height + header)),
                    );
                    let min_size = if is_popup {
                        size(px(content_width), px(content_height))
                    } else {
                        size(
                            px(MIN_CONTENT_WIDTH as f32),
                            px((MIN_CONTENT_HEIGHT as f32) + header),
                        )
                    };
                    let options = WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds)),
                        window_min_size: Some(min_size),
                        kind: if is_popup {
                            GpuiWindowKind::PopUp
                        } else {
                            GpuiWindowKind::Normal
                        },
                        is_resizable: !is_popup,
                        is_minimizable: !is_popup,
                        is_movable: !is_popup,
                        // 显示自绘标题栏时隐藏平台默认标题栏；关闭自绘
                        // 标题栏时交回系统装饰，窗口仍可拖动/关闭。
                        titlebar: (show_titlebar && !is_popup).then(|| TitlebarOptions {
                            appears_transparent: true,
                            ..Default::default()
                        }),
                        window_decorations: Some(if is_popup {
                            WindowDecorations::Client
                        } else if show_titlebar {
                            WindowDecorations::Client
                        } else {
                            WindowDecorations::Server
                        }),
                        ..Default::default()
                    };
                    match cx.open_window(options, move |_, cx| {
                        cx.new(|cx| {
                            WindowView::new(
                                view_state,
                                id,
                                slot,
                                show_titlebar && !is_popup,
                                show_hud && !is_popup,
                                is_popup,
                                display_scale,
                                cx,
                            )
                        })
                    }) {
                        Ok(handle) => {
                            let close_state = state.clone();
                            let _ = handle.update(cx, |view, window, cx| {
                                window.set_window_title(&view.title());
                                window.focus(&view.focus_handle);
                                // 系统标题栏关闭（Windows 关闭按钮 / Alt+F4）与自绘
                                // × 效果一致：请求 server 向 APP 发
                                // xdg_toplevel.close，并标记窗口已关闭。
                                // 否则本地窗口被平台直接销毁，远端 APP 收不到
                                // close，进程会一直挂着。
                                window.on_window_should_close(cx, move |_window, _cx| {
                                    if !close_state.is_window_closed(id) {
                                        close_state
                                            .send_input(ClientMsg::CloseWindow { window: id });
                                        close_state.mark_window_closed(id);
                                        // 首次关闭先吞掉这次 WM_CLOSE，由 UI
                                        // 循环下一拍统一走 close_gpui_window。
                                        // 这样窗口销毁前排队里的激活/尺寸消息
                                        // 仍能落到有效窗口上。
                                        return false;
                                    }
                                    // 已标记关闭（程序化关闭或重复 WM_CLOSE）：
                                    // 允许原生销毁，避免 GPUI 异步 DestroyWindow
                                    // 在最后一个窗口时被丢失。
                                    true
                                });
                            });
                            windows.insert(id, handle);
                            opened_any = true;
                            tracing::info!(window = id, "opened GPUI window");
                        }
                        Err(error) => {
                            tracing::error!(window = id, %error, "打开 GPUI 窗口失败");
                            // 一个窗口都没成功过时，多半是 DISPLAY/WAYLAND_DISPLAY
                            // 缺失或显示服务不可用；继续重试只会刷日志，直接退出。
                            if first_window_failure_is_fatal(opened_any, is_popup) {
                                state.set_ui_error(format!("无法创建 GPUI 窗口: {error}"));
                                let _ = cx.update(|cx| cx.quit());
                                return;
                            }
                        }
                    }
                }

                // 已关闭但还留着的窗口（系统标题栏关闭）：延迟到这里真正
                // remove_window，避免在 WM_CLOSE 处理中销毁窗口、让随后
                // 排队的激活/尺寸消息打到已移除的窗口上。
                let closed: Vec<WindowId> = windows
                    .keys()
                    .copied()
                    .filter(|id| state.is_window_closed(*id))
                    .collect();
                for id in closed {
                    if let Some(handle) = windows.remove(&id) {
                        let _ = handle.update(cx, |_, window, _| {
                            // 不在这里 drop_image：刚提交过的纹理可能仍在 GPU
                            // 队列中，立即销毁会让 Intel 驱动报 GPU hung。
                            // GPUI 的 renderer destroy 会先 wait_for_gpu。
                            close_gpui_window(window, &state, id);
                        });
                    }
                }

                let upload_interval = upload_interval(windows.len());
                for (id, handle) in &windows {
                    // 自绘 × 已经同步移除窗口，这里只跳过失效句柄。
                    if state.is_window_closed(*id) {
                        continue;
                    }
                    if handle
                        .update(cx, |view, window, cx| {
                            // 应用 APP 通过 xdg_toplevel 请求的最小化/最大化。
                            for request in view
                                .state
                                .window(view.window)
                                .map(|slot| slot.take_requests())
                                .unwrap_or_default()
                            {
                                match request {
                                    WindowRequest::Minimize => {
                                        view.minimized = true;
                                        window.minimize_window();
                                    }
                                    WindowRequest::Maximize(maximized) => {
                                        set_maximized(window, maximized)
                                    }
                                    WindowRequest::Fullscreen(fullscreen) => {
                                        set_fullscreen(window, fullscreen)
                                    }
                                    WindowRequest::State {
                                        maximized,
                                        fullscreen,
                                    } => apply_window_state(window, maximized, fullscreen),
                                    WindowRequest::Move => start_remote_window_move(window),
                                }
                            }
                            // 最大化/全屏切换后给窗口 400ms 稳定时间，避免把
                            // 过渡期的中间尺寸（含装饰/动画）回报成 resize，
                            // 导致远端 APP 反复重排、暂停绘制。
                            let fullscreen = window.is_fullscreen();
                            let maximized = window.is_maximized();
                            if fullscreen != view.last_fullscreen
                                || maximized != view.last_maximized
                            {
                                view.last_fullscreen = fullscreen;
                                view.last_maximized = maximized;
                                view.settle_until = Instant::now() + Duration::from_millis(400);
                            }
                            // 窗口重新激活视为已从最小化恢复。
                            if window.is_window_active() {
                                view.minimized = false;
                            }
                            // 把本地实际状态回报给 server，供双向同步/校验。
                            let actual = (
                                window.is_maximized(),
                                window.is_fullscreen(),
                                view.minimized,
                            );
                            if view.reported_state != Some(actual) {
                                view.reported_state = Some(actual);
                                view.state
                                    .send_input(litway_protocol::ClientMsg::WindowState {
                                        window: view.window,
                                        maximized: actual.0,
                                        fullscreen: actual.1,
                                        minimized: actual.2,
                                    });
                            }
                            let mut changed = view.refresh(Some(window), upload_interval);
                            // 先检测用户/合成器改尺寸，再应用 server 尺寸；
                            // 最大化/还原的第一帧不会被滞后配置回写。
                            view.detect_user_resize(window);
                            changed |= view.apply_size(window);
                            changed |= view.refresh_meta();
                            if changed {
                                cx.notify();
                            }
                        })
                        .is_err()
                    {
                        state.mark_window_closed(*id);
                    }
                }
                // 不要在这里用 retain 直接丢弃已关闭窗口的句柄：若窗口恰好在
                // 上面的 closed 快照之后才被标记关闭，retain 会跳过
                // close_gpui_window，HWND 就泄漏了。留给下一轮 closed 处理。

                let removed: Vec<WindowId> = windows
                    .keys()
                    .copied()
                    .filter(|id| !current.contains(id))
                    .collect();
                for id in removed {
                    if let Some(handle) = windows.remove(&id) {
                        let _ = handle.update(cx, |_, window, _| {
                            // 同上：交给 renderer destroy 先等待 GPU 完成。
                            close_gpui_window(window, &state, id);
                        });
                    }
                }

                // 帧/状态到达时立即刷新；没有事件时每 250ms 刷新 HUD。
                tokio::select! {
                    _ = state.changed() => {}
                    _ = gpui::Timer::after(Duration::from_millis(250)) => {}
                }
            }
        })
        .detach();

        cx.activate(true);
    });
    // Application 已退出：旧循环即使还挂在共享 executor 上，也必须失效，
    // 不能在新 Application 等待期间继续建窗。
    UI_GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// 等一个未被用户关闭的远端窗口。
///
/// Launch 进程退出不代表会话结束：launcher（code/browser）可能已经退出，
/// 但 GUI 窗口仍在。只有无窗口且超过缓冲期后才返回 false。
fn wait_for_window(state: &ClientState, exit_when_empty: bool) -> bool {
    loop {
        if state.connection_error().is_some() {
            return false;
        }
        if state.has_open_windows() {
            return true;
        }
        if exit_when_empty && state.launch_exited() && state.launch_exit_grace_elapsed() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct HudLine {
    text: SharedString,
    severity: HudSeverity,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HudSeverity {
    Normal,
    Muted,
    Bottleneck,
    Secondary,
}

impl HudSeverity {
    fn color(self) -> u32 {
        match self {
            Self::Normal => 0xffffff,
            Self::Muted => 0x8a8f98,
            Self::Bottleneck => 0xff5c5c,
            Self::Secondary => 0xffd166,
        }
    }
}

/// HUD 管线中的一行对应一个速率边界。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    App,
    Convert,
    Encode,
    Network,
    Decode,
    Ui,
}

/// 端到端速率链的瓶颈。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Bottleneck {
    None,
    App,
    ServerEncode,
    Network,
    ClientDecode,
    ClientUi,
}

impl Bottleneck {
    /// 该瓶颈会点亮哪些 HUD 行；server encode 同时包含 CPU 转换和 GPU 编码。
    fn stages(self) -> &'static [Stage] {
        match self {
            Self::None => &[],
            Self::App => &[Stage::App],
            Self::ServerEncode => &[Stage::Convert, Stage::Encode],
            Self::Network => &[Stage::Network],
            Self::ClientDecode => &[Stage::Decode],
            Self::ClientUi => &[Stage::Ui],
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::None => "-",
            Self::App => "APP publish",
            Self::ServerEncode => "server encode",
            Self::Network => "network/backpressure",
            Self::ClientDecode => "client decode",
            Self::ClientUi => "UI display",
        }
    }
}

/// 最近 2 秒各级速率（fps），用于按“哪一级掉速最多”判定瓶颈。
///
/// 不直接比较各阶段耗时：下游的帧间隔会被上游产帧速率封顶，和上游
/// 的每帧工作时间不是同一量纲。
#[derive(Clone, Copy, Debug, Default)]
struct RateChain {
    publish_fps: f64,
    encoded_fps: f64,
    arrived_fps: f64,
    decoded_fps: f64,
    displayed_fps: f64,
    target_fps: f64,
    /// UI 上传/显示上限（单窗口 60fps，多窗口按预算降低）。
    display_cap_fps: f64,
    /// 编码线程 busy；只用来区分「编码器饱和」还是「写出/网络背压」。
    encode_busy: f64,
}

/// 相对掉速：`out < input` 时返回 0..1。
fn stage_deficit(out: f64, input: f64) -> f64 {
    if input <= 0.0 || out <= 0.0 {
        0.0
    } else {
        ((input - out) / input).clamp(0.0, 1.0)
    }
}

/// 返回 (瓶颈, 次瓶颈)。阈值内视为正常。
fn detect_bottleneck(chain: &RateChain) -> (Bottleneck, Bottleneck) {
    const THRESHOLD: f64 = 0.05;
    let mut candidates: Vec<(Bottleneck, f64)> = Vec::new();

    // APP 没到目标帧率：源头供给不足。
    candidates.push((
        Bottleneck::App,
        stage_deficit(chain.publish_fps, chain.target_fps),
    ));

    // server 输出不足：busy 高说明编码器饱和，busy 低说明卡在写出/背压。
    let encoded_deficit = stage_deficit(chain.encoded_fps, chain.publish_fps);
    if encoded_deficit > 0.0 {
        let stage = if chain.encode_busy >= 0.85 {
            Bottleneck::ServerEncode
        } else {
            Bottleneck::Network
        };
        candidates.push((stage, encoded_deficit));
    }
    candidates.push((
        Bottleneck::Network,
        stage_deficit(chain.arrived_fps, chain.encoded_fps),
    ));

    candidates.push((
        Bottleneck::ClientDecode,
        stage_deficit(chain.decoded_fps, chain.arrived_fps),
    ));

    let ui_input = if chain.display_cap_fps > 0.0 {
        chain.decoded_fps.min(chain.display_cap_fps)
    } else {
        chain.decoded_fps
    };
    candidates.push((
        Bottleneck::ClientUi,
        stage_deficit(chain.displayed_fps, ui_input),
    ));

    // 同一 stage 可能由多条边界产生（例如 network 出现两次），保留最大。
    candidates.sort_by(|left, right| {
        right
            .1
            .partial_cmp(&left.1)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut ranked: Vec<Bottleneck> = Vec::new();
    for (stage, deficit) in candidates {
        if deficit > THRESHOLD && !ranked.contains(&stage) {
            ranked.push(stage);
        }
    }
    (
        ranked.first().copied().unwrap_or(Bottleneck::None),
        ranked.get(1).copied().unwrap_or(Bottleneck::None),
    )
}

struct WindowView {
    state: Arc<ClientState>,
    window: WindowId,
    image: Option<Arc<RenderImage>>,
    /// 已替换下来的图，按 FIFO 延迟释放。
    ///
    /// Blade 的 `destroy_texture` 没有等待 GPU 完成，如果刚替换就
    /// `drop_image`，上一帧可能仍在 GPU 队列中引用该纹理，Intel 驱动会
    /// 报 `ERROR_DEVICE_LOST`/`GPU hung`。单窗口保留 3 代（约 300ms），
    /// 多窗口时保留 1 代以控制显存。
    retired_images: Vec<Arc<RenderImage>>,
    serial: u64,
    title: SharedString,
    size: (u32, u32),
    applied_size: (u32, u32),
    /// server 主动下发了新的窗口尺寸，等待 apply_size 应用。
    server_size_pending: bool,
    resize_grace: Instant,
    last_requested: Option<(u32, u32)>,
    last_bounds: (u32, u32),
    last_user_activity: Instant,
    user_resizing: bool,
    last_upload: Instant,
    /// 上次重绘时看到的流量 epoch / RTT，用于静态画面下也更新标题栏。
    last_traffic_epoch: u64,
    last_rtt_us: u64,
    /// 是否绘制 client 自绘标题栏/菜单栏。
    show_titlebar: bool,
    /// 是否绘制调试 HUD（`--hud`）。
    show_hud: bool,
    /// xdg_popup 窗口：无标题栏/HUD/resize。
    is_popup: bool,
    /// popup 的物理像素→GPUI 逻辑像素比例。
    display_scale: f32,
    focus_handle: FocusHandle,
    /// 上次回报给 server 的窗口状态：(maximized, fullscreen, minimized)。
    reported_state: Option<(bool, bool, bool)>,
    /// minimize 请求/本地最小化后置位；窗口重新激活时清零。
    minimized: bool,
    /// 最大化/全屏切换后的稳定截止时间；过渡期不要上报 resize。
    settle_until: Instant,
    last_fullscreen: bool,
    last_maximized: bool,
    /// HUD 文本刷新节流。
    last_hud_at: Instant,
    /// 缓存的 HUD 文本；每 250ms 重建一次，render 只做克隆/排版。
    hud: Vec<HudLine>,
    hud_built_at: Option<Instant>,
    /// 右下角 resize 手柄最近一次按下的时刻（双击关闭判定）。
    grip_last_click: Option<Instant>,
    /// 手柄按下后等待拖动；移动超过阈值才启动系统 resize。
    grip_press: Option<(Instant, Point<Pixels>)>,
    /// 已应用到本地窗口的光标形状，避免每帧重复设置。
    cursor_shape: CursorShape,
    /// 本地 IME 组词状态；InputHandler 与键盘转发共用。
    ime_local: Arc<Mutex<ImeLocal>>,
    /// 已经转发过 keydown 的键；对应 keyup 必须送达，避免远端误判为长按。
    forwarded_keys: Mutex<HashSet<u32>>,
    /// 最近一次左键按下的位置；通常就是文本框 caret 的位置。
    last_ime_click: Mutex<Option<(f32, f32)>>,
    /// 已经直接设置过候选框的远端 cursor_rect，避免重复调用 IMM。
    applied_ime_rect: Option<ImeRect>,
}

impl WindowView {
    fn new(
        state: Arc<ClientState>,
        window: WindowId,
        slot: Arc<WindowSlot>,
        show_titlebar: bool,
        show_hud: bool,
        is_popup: bool,
        display_scale: f32,
        cx: &mut Context<Self>,
    ) -> Self {
        let title = window_title(window, &slot);
        let cursor_shape = slot.cursor_shape();
        let mut view = Self {
            state,
            window,
            show_titlebar,
            show_hud,
            is_popup,
            display_scale: display_scale.max(0.01),
            image: None,
            retired_images: Vec::new(),
            serial: 0,
            title,
            size: slot.size(),
            applied_size: slot.size(),
            server_size_pending: false,
            resize_grace: Instant::now() + Duration::from_millis(300),
            last_requested: None,
            last_bounds: slot.size(),
            last_user_activity: Instant::now(),
            user_resizing: false,
            last_upload: Instant::now(),
            last_traffic_epoch: 0,
            last_rtt_us: 0,
            focus_handle: cx.focus_handle(),
            reported_state: None,
            minimized: false,
            settle_until: Instant::now(),
            last_fullscreen: false,
            last_maximized: false,
            last_hud_at: Instant::now(),
            hud: Vec::new(),
            hud_built_at: None,
            grip_last_click: None,
            grip_press: None,
            cursor_shape,
            ime_local: Arc::new(Mutex::new(ImeLocal::default())),
            forwarded_keys: Mutex::new(HashSet::new()),
            last_ime_click: Mutex::new(None),
            applied_ime_rect: None,
        };
        // 首帧不受预算限制；否则窗口打开后会先空白 100ms。
        view.refresh(None, Duration::ZERO);
        view
    }

    /// 把最新帧上传为 GPUI 图像；返回 true 表示界面需要重绘。
    fn refresh(&mut self, window: Option<&mut Window>, min_interval: Duration) -> bool {
        let Some(slot) = self.state.window(self.window) else {
            return false;
        };
        let title = window_title(self.window, &slot);
        let title_changed = title != self.title;
        self.title = title;
        let slot_size = slot.size();
        if slot_size != self.size {
            self.server_size_pending = true;
        }
        self.size = slot_size;
        let Some(serial) = slot.prepared_serial() else {
            return title_changed;
        };
        if serial == self.serial {
            return title_changed;
        }
        let now = Instant::now();
        // 用户正在拖动窗口时暂停上传新图像：GPUI 会缩放上一帧，
        // 避免在连续 configure/resize 期间反复替换 atlas 纹理。
        if window.is_some()
            && self.user_resizing
            && now.duration_since(self.last_user_activity) < Duration::from_millis(200)
        {
            return title_changed;
        }
        // 多窗口时按共享预算降低上传频率，避免 GPUI atlas 纹理创建风暴。
        if window.is_some() && now.duration_since(self.last_upload) < min_interval {
            return title_changed;
        }
        let work_start = Instant::now();
        let Some(prepared) = slot.take_prepared() else {
            return title_changed;
        };
        if prepared.serial == self.serial {
            return title_changed;
        }
        let serial = prepared.serial;
        let width = prepared.width;
        let height = prepared.height;
        self.last_upload = now;
        let display_span = tracing::trace_span!(
            target: "litway.trace",
            "ui_display",
            window = self.window,
            serial,
            width,
            height
        );
        let image = {
            let _guard = display_span.enter();
            let image = frame_image(prepared);
            let Some(image) = image else {
                return title_changed;
            };
            if let Some(window) = window {
                // 当前图降级为 retired，延后若干代再释放，给 GPU 留出完成时间。
                if let Some(old) = self.image.take() {
                    self.retired_images.push(old);
                }
                let retire_depth = if min_interval <= MIN_UPLOAD_INTERVAL {
                    3
                } else {
                    1
                };
                while self.retired_images.len() > retire_depth {
                    let old = self.retired_images.remove(0);
                    let _ = window.drop_image(old);
                }
            }
            image
        };
        tracing::debug!(
            window = self.window,
            serial,
            width,
            height,
            "created RenderImage"
        );
        self.serial = serial;
        self.image = Some(image);
        // 复用函数开头取到的 slot，避免每帧再锁一次窗口表。
        // UI 线程 CPU 工作：取 prepared + 创建 RenderImage + 释放旧图。
        // GPUI 的绘制/上传不在这里，HUD 单列为 paint/display。
        slot.record_ui_work(work_start.elapsed().as_micros() as u64);
        slot.record_rendered();
        true
    }

    /// HUD 的 2 秒平均指标；server 数据来自周期 Metrics，client 数据来自
    /// WindowSlot 滚动样本。
    fn hud_lines(&self) -> Vec<HudLine> {
        if !self.show_hud || self.is_popup {
            return Vec::new();
        }
        let slot = self.state.window(self.window);
        let decode_us = slot.as_ref().map(|slot| slot.decode_avg_us()).unwrap_or(0);
        let network_us = slot.as_ref().map(|slot| slot.network_avg_us()).unwrap_or(0);
        let metrics = self.state.metrics();
        let window_metrics = metrics
            .apps
            .iter()
            .flat_map(|app| app.windows.iter())
            .find(|metrics| metrics.window == self.window);
        let target_fps = slot
            .as_ref()
            .map(|slot| slot.fps())
            .filter(|fps| *fps > 0)
            .or_else(|| {
                slot.as_ref().and_then(|slot| {
                    self.state
                        .get(slot.app)
                        .map(|app| app.config.lock().expect("app config poisoned").fps)
                })
            })
            .unwrap_or(0);
        let publish = window_metrics
            .map(|metrics| f64::from(metrics.fps_milli) / 1000.0)
            .unwrap_or(0.0);
        let prepare_us = window_metrics
            .map(|metrics| metrics.encode_prepare_us_avg)
            .unwrap_or(0);
        let submit_us = window_metrics
            .map(|metrics| metrics.encode_submit_us_avg)
            .unwrap_or(0);
        let encoded_raw = window_metrics
            .map(|metrics| f64::from(metrics.encoded_fps_milli) / 1000.0)
            .unwrap_or(0.0);
        let arrived = slot
            .as_ref()
            .map(|slot| f64::from(slot.arrival_fps()))
            .unwrap_or(0.0);
        let decoded = slot
            .as_ref()
            .map(|slot| f64::from(slot.decoded_fps()))
            .unwrap_or(0.0);
        // server 的 encoded 速率晚一拍到达；缺失时用 client 到达速率兜底，
        // 避免把“还没采样”误判成 100% 掉速。
        let encoded = if encoded_raw > 0.0 {
            encoded_raw
        } else {
            arrived
        };
        // metrics 晚一拍时同理，避免误报 APP 没产帧。
        let publish_eff = publish.max(encoded);
        let displayed = f64::from(slot.as_ref().map(|slot| slot.render_fps()).unwrap_or(0.0));
        let ui_work_us = slot.as_ref().map(|slot| slot.ui_work_avg_us()).unwrap_or(0);
        let display_cap_fps =
            1_000_000.0 / upload_interval(self.state.windows().len()).as_micros() as f64;
        let encode_busy = window_metrics
            .map(|metrics| {
                let busy = f64::from(metrics.encode_busy_pm) / 1000.0;
                if busy > 0.0 {
                    busy
                } else if encoded > 0.0 {
                    (metrics.encode_prepare_us_avg + metrics.encode_submit_us_avg) as f64
                        / 1_000_000.0
                        * encoded
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0);
        let convert_busy = prepare_us as f64 / 1_000_000.0 * encoded;
        let submit_busy = submit_us as f64 / 1_000_000.0 * encoded;
        let decode_busy = decode_us as f64 / 1_000_000.0 * decoded;
        let ui_busy = ui_work_us as f64 / 1_000_000.0 * displayed;
        let chain = RateChain {
            publish_fps: publish_eff,
            encoded_fps: encoded,
            arrived_fps: arrived,
            decoded_fps: decoded,
            displayed_fps: displayed,
            target_fps: f64::from(target_fps),
            display_cap_fps,
            encode_busy,
        };
        let (bottleneck, secondary) = detect_bottleneck(&chain);
        let session_id = self.state.session();
        let session_text = if session_id > 0 {
            session_id.to_string()
        } else {
            "-".to_string()
        };
        let session_metrics = metrics
            .sessions
            .iter()
            .find(|metrics| metrics.session == session_id);
        let traffic = self.state.traffic();
        let s2c_bps = session_metrics
            .map(|metrics| metrics.server_to_client_bps)
            .unwrap_or(traffic.server_to_client_bps);
        let rtt_us = session_metrics
            .map(|metrics| metrics.latency_us)
            .filter(|us| *us > 0)
            .unwrap_or_else(|| self.state.rtt_us());
        let latency = if rtt_us > 0 {
            format_latency(rtt_us)
        } else {
            "-".to_string()
        };
        let (stream_width, stream_height) = slot.as_ref().map(|slot| slot.size()).unwrap_or((0, 0));

        let millis = |us: u64| {
            if us == 0 {
                "-".to_string()
            } else {
                format!("{:.1} ms", us as f64 / 1000.0)
            }
        };
        let fps_text = |fps: f64| {
            if fps <= 0.0 {
                "-".to_string()
            } else {
                format!("{fps:.1} fps")
            }
        };
        let pct = |fraction: f64| {
            if fraction <= 0.0 {
                "-".to_string()
            } else {
                format!("{:.0}%", fraction * 100.0)
            }
        };
        let rows: [(Stage, &str, String); 6] = [
            (Stage::App, "APP publish", fps_text(publish)),
            (
                Stage::Convert,
                "server convert",
                format!("{} · {}", millis(prepare_us), pct(convert_busy)),
            ),
            (
                Stage::Encode,
                "server encode",
                format!(
                    "{} · {} · out {}",
                    millis(submit_us),
                    pct(submit_busy),
                    fps_text(encoded)
                ),
            ),
            (
                Stage::Network,
                "network S→C",
                format!("{} · {}", fps_text(arrived), millis(network_us)),
            ),
            (
                Stage::Decode,
                "client decode",
                format!(
                    "{} · {} · out {}",
                    millis(decode_us),
                    pct(decode_busy),
                    fps_text(decoded)
                ),
            ),
            (
                Stage::Ui,
                "UI display",
                format!(
                    "{} · cpu {} · {}",
                    fps_text(displayed),
                    millis(ui_work_us),
                    pct(ui_busy)
                ),
            ),
        ];
        let mut lines = Vec::with_capacity(rows.len() + 10);
        let separator = || HudLine {
            text: "────────────────────".into(),
            severity: HudSeverity::Muted,
        };
        let metadata = |label: &str, value: String| HudLine {
            text: format!("{label:<15} {value}").into(),
            severity: HudSeverity::Normal,
        };

        lines.push(HudLine {
            text: format!(
                "window {} · app {} · session {}",
                self.window,
                slot.as_ref().map(|slot| slot.app).unwrap_or(0),
                session_text
            )
            .into(),
            severity: HudSeverity::Normal,
        });
        let process = self.state.process_path().unwrap_or_else(|| "-".into());
        lines.push(metadata("process", process));
        lines.push(metadata(
            "server env",
            format_server_env(self.state.server_env().as_ref()),
        ));
        lines.push(metadata(
            "stream",
            format!("{stream_width}x{stream_height} @ {target_fps}fps"),
        ));
        lines.push(metadata("S→C rate", format_rate(s2c_bps)));
        lines.push(metadata("latency", latency));
        lines.push(separator());

        for (index, (stage, label, value)) in rows.into_iter().enumerate() {
            let severity = if bottleneck.stages().contains(&stage) {
                HudSeverity::Bottleneck
            } else if secondary.stages().contains(&stage) {
                HudSeverity::Secondary
            } else {
                HudSeverity::Normal
            };
            lines.push(HudLine {
                text: format!("{:>2}. {:<13} {value}", index + 1, label).into(),
                severity,
            });
        }

        let bottleneck_text = match bottleneck {
            Bottleneck::None => "none (target cap)".to_string(),
            Bottleneck::App => format!(
                "{} · {} / {} fps",
                Bottleneck::App.label(),
                fps_text(publish),
                target_fps
            ),
            Bottleneck::ServerEncode => format!(
                "{} · {} busy · out {}",
                Bottleneck::ServerEncode.label(),
                pct(encode_busy),
                fps_text(encoded)
            ),
            Bottleneck::Network => format!(
                "{} · arrived {}",
                Bottleneck::Network.label(),
                fps_text(arrived)
            ),
            Bottleneck::ClientDecode => format!(
                "{} · {} busy · out {}",
                Bottleneck::ClientDecode.label(),
                pct(decode_busy),
                fps_text(decoded)
            ),
            Bottleneck::ClientUi => format!(
                "{} · {} · cpu {}",
                Bottleneck::ClientUi.label(),
                fps_text(displayed),
                millis(ui_work_us)
            ),
        };
        lines.push(HudLine {
            text: format!("{:<15} {bottleneck_text}", "bottleneck").into(),
            severity: if bottleneck == Bottleneck::None {
                HudSeverity::Muted
            } else {
                HudSeverity::Bottleneck
            },
        });

        lines.push(separator());
        let drop = slot
            .as_ref()
            .map(|slot| format!("{:.1}%", slot.drop_rate_percent()))
            .unwrap_or_else(|| "-".to_string());
        lines.push(metadata("drop rate", drop));
        // 累计丢弃计数：用于区分 serial 跳号里的 server 跳过、解码队列满
        // 和 UI 来不及取帧；只在出现时显示。
        let (qdrop, overwritten) = slot
            .as_ref()
            .map(|slot| (slot.decode_queue_dropped(), slot.prepared_overwritten()))
            .unwrap_or((0, 0));
        if qdrop > 0 || overwritten > 0 {
            lines.push(metadata(
                "drops",
                format!("decq {qdrop} · ui {overwritten}"),
            ));
        }
        lines
    }

    /// 流量/RTT/HUD 更新时触发重绘；画面静止时标题栏和 HUD 也能刷新。
    fn refresh_meta(&mut self) -> bool {
        let epoch = self.state.traffic_epoch();
        let rtt = self.state.rtt_us();
        let traffic_changed = epoch != self.last_traffic_epoch || rtt != self.last_rtt_us;
        if traffic_changed {
            self.last_traffic_epoch = epoch;
            self.last_rtt_us = rtt;
        }
        // HUD 关闭时不必为它 4Hz 触发重绘；标题栏的流量/RTT 仍按需刷新。
        let hud_due = self.show_hud && self.last_hud_at.elapsed() >= Duration::from_millis(250);
        if hud_due {
            self.last_hud_at = Instant::now();
        }
        traffic_changed || hud_due
    }

    fn apply_size(&mut self, window: &mut Window) -> bool {
        // 用户拖动期间不要用 server 回传的（可能滞后的）尺寸回写窗口，
        // 否则窗口会被拉回旧尺寸，表现为跳变/卡死。
        if self.user_resizing {
            if self.applied_size == self.size {
                self.server_size_pending = false;
            }
            return false;
        }
        // 最大化/全屏时窗口尺寸由本地合成器控制；此时再调用
        // window.resize 会让 GPUI 把 set_window_geometry 设成旧尺寸，
        // Weston 等合成器会以 invalid_surface_state 断开连接。
        if window.is_maximized() || window.is_fullscreen() {
            self.applied_size = self.size;
            self.server_size_pending = false;
            return false;
        }
        let (width, height) = self.size;
        if width > 0 && height > 0 && self.applied_size != self.size {
            // server 的尺寸以物理像素为单位；GPUI 的 window.resize 用逻辑
            // 像素，这里按当前显示器缩放系数换回来。server 可能下发 1x1
            // 等极小尺寸；GPUI/Blade 在极小 surface 上可能触发 GPU device
            // lost，这里兜底到最小可绘制尺寸。
            let scale = if self.is_popup {
                self.display_scale
            } else {
                window.scale_factor().max(0.01)
            };
            let min_width = if self.is_popup { 1 } else { MIN_CONTENT_WIDTH };
            let min_height = if self.is_popup { 1 } else { MIN_CONTENT_HEIGHT };
            window.resize(size(
                px(width.max(min_width) as f32 / scale),
                px(height.max(min_height) as f32 / scale + self.header_height()),
            ));
            self.applied_size = self.size;
            self.server_size_pending = false;
            self.resize_grace = Instant::now() + Duration::from_millis(300);
            return true;
        }
        self.server_size_pending = false;
        false
    }

    fn detect_user_resize(&mut self, window: &Window) {
        if self.is_popup {
            // popup 不支持用户 resize；避免把物理/逻辑换算回写给 server。
            return;
        }
        let now = Instant::now();
        let bounds = window.bounds().size;
        // GPUI 坐标是逻辑像素（DIP）；APP surface 按物理像素渲染，才能
        // 在 150%/200% 缩放的显示器上做到 1:1，不再由本地 GPU 放大。
        let scale = window.scale_factor().max(0.01);
        let mut width = (f32::from(bounds.width) * scale).round() as u32;
        let mut height = ((f32::from(bounds.height) - self.header_height()) * scale)
            .round()
            .max(0.0) as u32;
        if width == 0 || height == 0 {
            return;
        }
        // 逻辑↔物理换算的取整可能差 1px，视为与 server 尺寸一致，
        // 避免窗口和 server 之间无休止地来回 configure。
        if width.abs_diff(self.size.0) <= 1 && height.abs_diff(self.size.1) <= 1 {
            width = self.size.0;
            height = self.size.1;
        }
        if now < self.settle_until {
            // 最大化/全屏过渡期：先记录，稳定后再回报最终尺寸。
            self.last_bounds = (width, height);
            self.last_user_activity = now;
            return;
        }
        // server 主动改尺寸时，不要把这帧的旧 bounds 当成用户拖动回写。
        // 如果新尺寸已经应用（applied_size 或 bounds 与 server 一致），
        // 就清掉 pending 并继续走正常流程，避免 pending/user_resizing 互锁。
        if self.server_size_pending {
            if self.applied_size == self.size || (width, height) == self.size {
                self.server_size_pending = false;
            } else {
                self.last_bounds = (width, height);
                self.last_user_activity = now;
                return;
            }
        }
        if (width, height) != self.last_bounds {
            self.last_bounds = (width, height);
            self.last_user_activity = now;
            // 一旦窗口尺寸被用户拖动改变，立即进入 resize 状态，
            // 不能等 120ms 去抖后才设置；否则拖动过程中 server 回传的
            // 旧尺寸仍会通过 apply_size 把窗口拉回去（跳变）。
            if now >= self.resize_grace && (width, height) != self.size {
                self.user_resizing = true;
            }
        }
        if now < self.resize_grace {
            return;
        }
        // 不把 0/极小尺寸发给 server；低于阈值时按阈值提交。
        let requested = (width.max(MIN_CONTENT_WIDTH), height.max(MIN_CONTENT_HEIGHT));
        if requested == self.size {
            // server 已接受尺寸，且用户停止拖动一段时间后结束本次 resize。
            if self.user_resizing
                && now.duration_since(self.last_user_activity) >= Duration::from_millis(150)
            {
                self.user_resizing = false;
                self.last_requested = None;
                // 强制下一轮 apply_size 重新校正窗口；用户可能把窗口拖到
                // 比阈值还小，而 server 尺寸仍等于阈值。
                self.applied_size = (0, 0);
            }
            return;
        }
        // 等拖动暂停再提交，避免拖动过程中不断 configure/回写。
        if now.duration_since(self.last_user_activity) < Duration::from_millis(120) {
            return;
        }
        if self.last_requested != Some(requested) {
            tracing::debug!(
                width = requested.0,
                height = requested.1,
                "user resize detected"
            );
            self.last_requested = Some(requested);
            self.user_resizing = true;
            self.state.send_input(ClientMsg::WindowResize {
                window: self.window,
                width: requested.0,
                height: requested.1,
            });
        }
    }

    fn title(&self) -> String {
        self.title.to_string()
    }

    fn key(&self, key: &str, pressed: bool, modifiers: Modifiers) {
        let Some(keycode) = keycode_for_key(key) else {
            tracing::debug!(key, "unmapped key");
            return;
        };
        let ime_enabled = self
            .state
            .window(self.window)
            .is_some_and(|slot| slot.ime_enabled());
        let composing = !self
            .ime_local
            .lock()
            .expect("ime local poisoned")
            .preedit
            .is_empty();
        let shortcut = modifiers.control || modifiers.alt || modifiers.platform;
        if ime_enabled && !shortcut {
            // 组词期间所有普通按键交给本地 IME；非组词时字母/数字也可能
            // 是组词的第一个键，同样不能先转给远端，否则远端会收到
            // keydown 而 keyup 被 IME 吃掉，表现为一直 ssssss。
            let first_composition_key = !composing && is_ime_composition_key(key);
            let already_forwarded = self
                .forwarded_keys
                .lock()
                .expect("forwarded keys poisoned")
                .contains(&keycode);
            // 已经转发过 keydown 的键，keyup 必须补发，避免远端卡键重复。
            if (composing || first_composition_key) && !(!pressed && already_forwarded) {
                tracing::trace!(key, composing, pressed, "ime owns key");
                return;
            }
        }
        {
            let mut forwarded = self
                .forwarded_keys
                .lock()
                .expect("forwarded keys poisoned");
            if pressed {
                forwarded.insert(keycode);
            } else {
                forwarded.remove(&keycode);
            }
        }
        tracing::trace!(key, keycode, pressed, "forward key");
        let mut mask = 0;
        // 部分平台把 shift 符号直接作为 key 返回，且不一定带 shift 修饰；
        // 对这些字符强制带 shift，远端 xkb 才会得到对应符号。
        if modifiers.shift || is_shifted_symbol(key) {
            mask |= 1;
        }
        if modifiers.control {
            mask |= 4;
        }
        if modifiers.alt {
            mask |= 8;
        }
        if modifiers.platform {
            mask |= 64;
        }
        self.state.send_input(ClientMsg::KeyEvent {
            window: self.window,
            keycode,
            pressed,
            modifiers: mask,
        });
    }

    fn pointer(
        &self,
        position: Point<Pixels>,
        scale: f32,
        button: Option<MouseButton>,
        pressed: bool,
    ) {
        if button == Some(MouseButton::Left) && pressed {
            *self.last_ime_click.lock().expect("last ime click poisoned") =
                Some((f32::from(position.x), f32::from(position.y)));
        }
        // 输入坐标和 APP surface 一样换算成物理像素。
        let scale = scale.max(0.01);
        let x = f32::from(position.x) * scale;
        let y = ((f32::from(position.y) - self.header_height()) * scale).max(0.0);
        let msg = if let Some(button) = button {
            ClientMsg::PointerButton {
                window: self.window,
                x,
                y,
                button: match button {
                    MouseButton::Left => 0x110,
                    MouseButton::Right => 0x111,
                    MouseButton::Middle => 0x112,
                    _ => 0x110,
                },
                pressed,
            }
        } else {
            ClientMsg::PointerMotion {
                window: self.window,
                x,
                y,
            }
        };
        self.state.send_input(msg);
    }

    fn scroll(&self, event: &ScrollWheelEvent, scale: f32) {
        // GPUI Wayland 会把 axis 值乘 3 变成像素，且 ScrollDelta 的正负
        // 与 Wayland axis 相反；这里换算回 wl_pointer.axis 的值，并按
        // 显示器缩放换算到 APP 的物理像素坐标。
        let scale = scale.max(0.01);
        let (x, y) = match event.delta {
            ScrollDelta::Pixels(delta) => (
                -f32::from(delta.x) / 3.0 * scale,
                -f32::from(delta.y) / 3.0 * scale,
            ),
            ScrollDelta::Lines(delta) => (-delta.x * 5.0 * scale, -delta.y * 5.0 * scale),
        };
        tracing::debug!(x, y, "forward scroll");
        for (axis, value) in [(0u8, y), (1u8, x)] {
            if value.abs() > 0.01 {
                self.state.send_input(ClientMsg::PointerAxis {
                    window: self.window,
                    axis,
                    value,
                });
            }
        }
    }

    fn request_close(&mut self, window: &mut Window) {
        // 把关闭请求转给远端 APP，并真正移除本地窗口。
        // GPUI 返回后由 run() 等新窗口再重启。
        self.state.send_input(ClientMsg::CloseWindow {
            window: self.window,
        });
        // 不显式 drop_image：交给 renderer destroy 先等待 GPU 完成，
        // 避免销毁仍在队列中的纹理导致 Intel GPU hung。
        close_gpui_window(window, &self.state, self.window);
    }

    fn header_height(&self) -> f32 {
        if self.show_titlebar {
            HEADER_HEIGHT
        } else {
            0.0
        }
    }
}

impl Render for WindowView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // server 根据远端 pointer focus 下发形状；这里只在变化时更新
        // 本地窗口光标，避免每帧重设。
        let cursor_shape = self
            .state
            .window(self.window)
            .map(|slot| slot.cursor_shape())
            .unwrap_or_default();
        if cursor_shape != self.cursor_shape {
            self.cursor_shape = cursor_shape;
            tracing::debug!(window = self.window, ?cursor_shape, "apply cursor shape");
            apply_window_cursor(cursor_shape);
        }
        let (ime_enabled, ime_cursor_rect) = self
            .state
            .window(self.window)
            .map(|slot| slot.ime_view())
            .unwrap_or((false, None));
        let header = if self.show_titlebar { HEADER_HEIGHT } else { 0.0 };
        let logical_width = f32::from(window.viewport_size().width);
        let ime_scale = if logical_width > 0.0 && self.size.0 > 0 {
            self.size.0 as f32 / logical_width
        } else {
            self.display_scale.max(0.01)
        };
        if ime_enabled {
            if let Some(rect) = ime_cursor_rect
                && self.applied_ime_rect != Some(rect)
            {
                self.applied_ime_rect = Some(rect);
                // 远端 rect 可能在首次 WM_IME_STARTCOMPOSITION 之后才到；
                // 直接调用 IMM 把已经显示的候选框挪到真实 caret。
                reposition_ime_candidate(window, rect, header, ime_scale);
            }
        } else {
            self.applied_ime_rect = None;
        }
        let ime_handler = if ime_enabled {
            Some(RemoteImeHandler {
                state: self.state.clone(),
                window: self.window,
                local: self.ime_local.clone(),
                scale: ime_scale,
                header,
                fallback_cursor: *self.last_ime_click.lock().expect("last ime click poisoned"),
            })
        } else {
            self.ime_local.lock().expect("ime local poisoned").preedit.clear();
            None
        };
        let ime_focus = self.focus_handle.clone();
        let image = self.image.clone();
        // HUD 统计按 250ms 刷新即可；每帧重建会深克隆 Metrics 并产生约
        // 20 条 format! 字符串。未开 `--hud` 时完全不构建。
        if self.show_hud
            && self
                .hud_built_at
                .is_none_or(|at| at.elapsed() >= Duration::from_millis(250))
        {
            self.hud = self.hud_lines();
            self.hud_built_at = Some(Instant::now());
        }
        let right_padding = header_right_padding(window);
        let action_state = self.state.clone();
        let action_window = self.window;
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, cx| {
                        // InputHandler 必须在 paint 阶段注册；在 render/
                        // request_layout 里注册不会被平台窗口采用。
                        if let Some(handler) = ime_handler {
                            window.handle_input(&ime_focus, handler, cx);
                        }
                    },
                )
                .absolute()
                .top(px(0.))
                .left(px(0.))
                .size(px(1.)),
            )
            .bg(rgb(0x181818))
            .text_color(rgb(0xeeeeee))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, _| {
                this.key(&event.keystroke.key, true, event.keystroke.modifiers);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, _, _| {
                this.key(&event.keystroke.key, false, event.keystroke.modifiers);
            }))
            .when(self.show_titlebar, |el| {
                el.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .h(px(HEADER_HEIGHT))
                        .pl(px(HEADER_PADDING))
                        .pr(px(right_padding))
                        .bg(rgb(0x2a2a2a))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                                // 子元素 hitbox 在 Wayland 下可能未命中；右侧按钮区兜底。
                                // 从右到左：关闭、真全屏、最大化、最小化，每格 22px。
                                let width = f32::from(window.bounds().size.width);
                                let x = f32::from(event.position.x);
                                let right = width - header_right_padding(window);
                                if x >= right - TITLE_BUTTON_SIZE {
                                    this.request_close(window);
                                    cx.stop_propagation();
                                } else if x >= right - 2.0 * TITLE_BUTTON_SIZE {
                                    user_toggle_fullscreen(window, &this.state, this.window);
                                    cx.stop_propagation();
                                } else if x >= right - 3.0 * TITLE_BUTTON_SIZE {
                                    user_toggle_maximize(window, &this.state, this.window);
                                    cx.stop_propagation();
                                } else if x >= right - 4.0 * TITLE_BUTTON_SIZE {
                                    user_minimize(window, &this.state, this.window);
                                    cx.stop_propagation();
                                } else if x <= HEADER_PADDING {
                                    window.start_window_resize(ResizeEdge::Left);
                                    cx.stop_propagation();
                                }
                            }),
                        )
                        .child(
                            div()
                                .id("title-drag")
                                // 隐藏系统标题栏后，Windows 靠这个标记把该区域
                                // 当作 HTCAPTION 交给系统拖拽。
                                .window_control_area(WindowControlArea::Drag)
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .flex_1()
                                .w(px(0.))
                                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                                    begin_window_drag(window, cx);
                                })
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_size(px(HEADER_FONT_SIZE))
                                        .truncate()
                                        .child(self.title.clone()),
                                ),
                        )
                        .child(title_button("minimize", WindowIcon::Minimize, {
                            let state = action_state.clone();
                            move |window| user_minimize(window, &state, action_window)
                        }))
                        .child(title_button("maximize", WindowIcon::Maximize, {
                            let state = action_state.clone();
                            move |window| user_toggle_maximize(window, &state, action_window)
                        }))
                        .child(title_button("fullscreen", WindowIcon::Fullscreen, {
                            let state = action_state.clone();
                            move |window| user_toggle_fullscreen(window, &state, action_window)
                        }))
                        .child(
                            div()
                                .id("close")
                                .flex_shrink_0()
                                .size(px(TITLE_BUTTON_SIZE))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(window_icon(WindowIcon::Close))
                                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                    cx.stop_propagation();
                                })
                                .on_click(cx.listener(|this, _, window, _| {
                                    this.request_close(window);
                                })),
                        ),
                )
            })
            .child(
                div()
                    .flex_1()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .id("content")
                            // 焦点只挂在内容区：根节点挂 focus 会在标题栏
                            // 点击时触发 GPUI 的 prevent_default，吞掉
                            // HTCAPTION 的非客户区拖拽。
                            .track_focus(&self.focus_handle)
                            .size_full()
                            // 远端 cursor-shape 映射到内容区 hitbox；鼠标在
                            // 本地标题栏时该 hitbox 不命中，不会误用远端光标。
                            .when(
                                matches!(
                                    cursor_shape,
                                    CursorShape::Default
                                        | CursorShape::Help
                                        | CursorShape::Progress
                                        | CursorShape::Wait
                                        | CursorShape::ZoomIn
                                        | CursorShape::ZoomOut
                                ),
                                |el| el.cursor_default(),
                            )
                            .when(cursor_shape == CursorShape::Pointer, |el| el.cursor_pointer())
                            .when(cursor_shape == CursorShape::ContextMenu, |el| {
                                el.cursor_context_menu()
                            })
                            .when(cursor_shape == CursorShape::Text, |el| el.cursor_text())
                            .when(cursor_shape == CursorShape::VerticalText, |el| {
                                el.cursor_vertical_text()
                            })
                            .when(
                                matches!(cursor_shape, CursorShape::Cell | CursorShape::Crosshair),
                                |el| el.cursor_crosshair(),
                            )
                            .when(cursor_shape == CursorShape::Alias, |el| el.cursor_alias())
                            .when(cursor_shape == CursorShape::Copy, |el| el.cursor_copy())
                            .when(
                                matches!(
                                    cursor_shape,
                                    CursorShape::Move | CursorShape::AllScroll
                                ),
                                |el| el.cursor_move(),
                            )
                            .when(cursor_shape == CursorShape::NoDrop, |el| el.cursor_no_drop())
                            .when(cursor_shape == CursorShape::NotAllowed, |el| {
                                el.cursor_not_allowed()
                            })
                            .when(cursor_shape == CursorShape::Grab, |el| el.cursor_grab())
                            .when(cursor_shape == CursorShape::Grabbing, |el| {
                                el.cursor_grabbing()
                            })
                            .when(cursor_shape == CursorShape::EResize, |el| el.cursor_e_resize())
                            .when(cursor_shape == CursorShape::NResize, |el| el.cursor_n_resize())
                            .when(
                                matches!(
                                    cursor_shape,
                                    CursorShape::NeResize
                                        | CursorShape::SwResize
                                        | CursorShape::NeswResize
                                ),
                                |el| el.cursor_nesw_resize(),
                            )
                            .when(
                                matches!(
                                    cursor_shape,
                                    CursorShape::NwResize
                                        | CursorShape::SeResize
                                        | CursorShape::NwseResize
                                ),
                                |el| el.cursor_nwse_resize(),
                            )
                            .when(cursor_shape == CursorShape::SResize, |el| el.cursor_s_resize())
                            .when(cursor_shape == CursorShape::WResize, |el| el.cursor_w_resize())
                            .when(cursor_shape == CursorShape::EwResize, |el| el.cursor_ew_resize())
                            .when(cursor_shape == CursorShape::NsResize, |el| el.cursor_ns_resize())
                            .when(cursor_shape == CursorShape::ColResize, |el| {
                                el.cursor_col_resize()
                            })
                            .when(cursor_shape == CursorShape::RowResize, |el| {
                                el.cursor_row_resize()
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .on_mouse_move(cx.listener(
                                |this, event: &MouseMoveEvent, window, _| {
                                    this.pointer(
                                        event.position,
                                        window.scale_factor(),
                                        None,
                                        false,
                                    );
                                },
                            ))
                            .on_scroll_wheel(cx.listener(
                                |this, event: &ScrollWheelEvent, window, _| {
                                    this.scroll(event, window.scale_factor());
                                },
                            ))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseDownEvent, window, _| {
                                    // 远端文本输入依赖本地窗口 focus；点击内容区
                                    // 时主动把焦点挂回内容元素。
                                    window.focus(&this.focus_handle);
                                    if this.is_popup {
                                        this.pointer(
                                            event.position,
                                            window.scale_factor(),
                                            Some(MouseButton::Left),
                                            true,
                                        );
                                        return;
                                    }
                                    let size = window.bounds().size;
                                    let width = f32::from(size.width);
                                    let height = f32::from(size.height);
                                    let x = f32::from(event.position.x);
                                    let y = f32::from(event.position.y);
                                    let edge = content_resize_edge(x, y, width, height);
                                    tracing::trace!(
                                        x,
                                        y,
                                        width,
                                        height,
                                        ?edge,
                                        "content mouse down"
                                    );
                                    // 全屏时点击一律转发；系统装饰的窗口由系统
                                    // 边框负责 resize，避免内容边缘 12px 吞掉
                                    // APP 的点击（如右侧滚动条/关闭按钮）。
                                    let allow_edge_resize = !window.is_fullscreen()
                                        && (this.show_titlebar || !cfg!(windows));
                                    if let Some(edge) = edge.filter(|_| allow_edge_resize) {
                                        if window.is_maximized() {
                                            restore_window(window);
                                        }
                                        window.start_window_resize(edge);
                                    } else {
                                        this.pointer(
                                            event.position,
                                            window.scale_factor(),
                                            Some(MouseButton::Left),
                                            true,
                                        );
                                    }
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseUpEvent, window, _| {
                                    this.pointer(
                                        event.position,
                                        window.scale_factor(),
                                        Some(MouseButton::Left),
                                        false,
                                    );
                                }),
                            )
                            // 右键/中键同样要转发给远端 APP（右键菜单、
                            // 中键粘贴等）；之前只注册了 Left，远端收不到。
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|this, event: &MouseDownEvent, window, _| {
                                    window.focus(&this.focus_handle);
                                    this.pointer(
                                        event.position,
                                        window.scale_factor(),
                                        Some(MouseButton::Right),
                                        true,
                                    );
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Right,
                                cx.listener(|this, event: &MouseUpEvent, window, _| {
                                    this.pointer(
                                        event.position,
                                        window.scale_factor(),
                                        Some(MouseButton::Right),
                                        false,
                                    );
                                }),
                            )
                            .on_mouse_down(
                                MouseButton::Middle,
                                cx.listener(|this, event: &MouseDownEvent, window, _| {
                                    window.focus(&this.focus_handle);
                                    this.pointer(
                                        event.position,
                                        window.scale_factor(),
                                        Some(MouseButton::Middle),
                                        true,
                                    );
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Middle,
                                cx.listener(|this, event: &MouseUpEvent, window, _| {
                                    this.pointer(
                                        event.position,
                                        window.scale_factor(),
                                        Some(MouseButton::Middle),
                                        false,
                                    );
                                }),
                            )
                            .child(match image {
                                // 软编可能把 4K 缩到 1080p 传输；图像铺满
                                // 窗口（Contain 保持宽高比），由 client 放大。
                                Some(image) => img(ImageSource::Render(image))
                                    .w_full()
                                    .h_full()
                                    .into_any_element(),
                                None => div()
                                    .text_sm()
                                    .child("waiting for the first frame")
                                    .into_any_element(),
                            }),
                    )
                    .when(self.show_hud && !self.hud.is_empty(), |el| {
                        el.child(
                            div()
                                .id("hud")
                                .absolute()
                                .top(px(8.))
                                .left(px(8.))
                                .flex()
                                .flex_col()
                                .gap(px(2.))
                                .p(px(8.))
                                .rounded(px(4.))
                                .bg(rgba(0x0000004d))
                                .text_size(px(11.))
                                .text_color(rgb(0xffffff))
                                .children(self.hud.iter().map(|line| {
                                    div()
                                        .text_color(rgb(line.severity.color()))
                                        .child(line.text.clone())
                                })),
                        )
                    })
                    // 右下角 resize 手柄：拖拽缩放，双击关闭窗口。
                    .when(!self.is_popup, |el| {
                        el.child(
                            div()
                                .id("resize")
                                .absolute()
                                .bottom_0()
                                .right_0()
                                .size(px(16.))
                                .bg(rgb(0x444444))
                                .cursor_nwse_resize()
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, event: &MouseDownEvent, window, _| {
                                        tracing::debug!(
                                            click_count = event.click_count,
                                            x = f32::from(event.position.x),
                                            y = f32::from(event.position.y),
                                            "resize grip down"
                                        );
                                        let now = Instant::now();
                                        // 双击关闭：不依赖 GPUI click_count——
                                        // 首次按下若立即进入系统缩放循环，UI
                                        // 忙时第二次点击可能被循环吞掉。
                                        let double = this.grip_last_click.is_some_and(|at| {
                                            now.duration_since(at) <= Duration::from_millis(400)
                                        });
                                        this.grip_last_click = Some(now);
                                        if double {
                                            tracing::info!("resize grip double-click; closing");
                                            this.grip_last_click = None;
                                            this.grip_press = None;
                                            this.request_close(window);
                                            return;
                                        }
                                        // 先只记录按下；等真的拖动再进入 resize。
                                        this.grip_press = Some((now, event.position));
                                    }),
                                )
                                .on_mouse_move(cx.listener(
                                    |this, event: &MouseMoveEvent, window, _| {
                                        let Some((pressed_at, start)) = this.grip_press else {
                                            return;
                                        };
                                        if pressed_at.elapsed() > Duration::from_secs(2) {
                                            this.grip_press = None;
                                            return;
                                        }
                                        let dx = f32::from(event.position.x - start.x).abs();
                                        let dy = f32::from(event.position.y - start.y).abs();
                                        if dx < 2.0 && dy < 2.0 {
                                            return;
                                        }
                                        this.grip_press = None;
                                        this.grip_last_click = None;
                                        if window.is_fullscreen() {
                                            return;
                                        }
                                        tracing::debug!("resize grip drag start");
                                        if window.is_maximized() {
                                            restore_window(window);
                                        }
                                        start_bottom_right_resize(window);
                                    },
                                ))
                                .on_mouse_up(
                                    MouseButton::Left,
                                    cx.listener(|this, _event: &MouseUpEvent, _, _| {
                                        this.grip_press = None;
                                    }),
                                ),
                        )
                    }),
            )
    }
}

/// 标题栏窗口控制图标。
#[derive(Clone, Copy)]
enum WindowIcon {
    Minimize,
    Maximize,
    Fullscreen,
    Close,
}

/// 用矢量线条绘制窗口按钮，避免不同字体下 `– □ ⛶ ×` 字号/基线不一致。
fn window_icon(icon: WindowIcon) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let origin = bounds.origin;
            let point_at = |x: f32, y: f32| point(origin.x + px(x), origin.y + px(y));
            let mut path = PathBuilder::stroke(px(1.5));
            match icon {
                WindowIcon::Minimize => {
                    path.move_to(point_at(4.0, 8.0));
                    path.line_to(point_at(12.0, 8.0));
                }
                WindowIcon::Maximize => {
                    path.move_to(point_at(4.0, 4.0));
                    path.line_to(point_at(12.0, 4.0));
                    path.line_to(point_at(12.0, 12.0));
                    path.line_to(point_at(4.0, 12.0));
                    path.close();
                }
                WindowIcon::Fullscreen => {
                    // 四个角括号。
                    path.move_to(point_at(7.0, 4.0));
                    path.line_to(point_at(4.0, 4.0));
                    path.line_to(point_at(4.0, 7.0));
                    path.move_to(point_at(9.0, 4.0));
                    path.line_to(point_at(12.0, 4.0));
                    path.line_to(point_at(12.0, 7.0));
                    path.move_to(point_at(4.0, 9.0));
                    path.line_to(point_at(4.0, 12.0));
                    path.line_to(point_at(7.0, 12.0));
                    path.move_to(point_at(12.0, 9.0));
                    path.line_to(point_at(12.0, 12.0));
                    path.line_to(point_at(9.0, 12.0));
                }
                WindowIcon::Close => {
                    path.move_to(point_at(4.5, 4.5));
                    path.line_to(point_at(11.5, 11.5));
                    path.move_to(point_at(11.5, 4.5));
                    path.line_to(point_at(4.5, 11.5));
                }
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, rgb(0xeeeeee));
            }
        },
    )
    .size(px(TITLE_ICON_SIZE))
}

/// 标题栏窗口控制按钮；点击时阻止事件冒泡到标题栏父级。
fn title_button(
    id: &'static str,
    icon: WindowIcon,
    on_press: impl Fn(&mut Window) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .flex_shrink_0()
        .size(px(TITLE_BUTTON_SIZE))
        .flex()
        .items_center()
        .justify_center()
        .child(window_icon(icon))
        .on_mouse_down(MouseButton::Left, move |_, window, cx| {
            cx.stop_propagation();
            on_press(window);
        })
}

/// 标题栏右侧内边距：全屏时多留一点，避免按钮贴住屏幕边缘。
fn header_right_padding(window: &Window) -> f32 {
    if window.is_fullscreen() {
        HEADER_FULLSCREEN_RIGHT_PADDING
    } else {
        HEADER_PADDING
    }
}

/// 按 APP 的 xdg_toplevel.set_fullscreen/unset_fullscreen 请求设置真全屏。
fn set_fullscreen(window: &mut Window, fullscreen: bool) {
    tracing::debug!(
        fullscreen,
        current = window.is_fullscreen(),
        maximized = window.is_maximized(),
        "set fullscreen"
    );
    if window.is_fullscreen() == fullscreen {
        return;
    }
    // 不要先手动 restore 最大化：Windows 的 restore_window 使用
    // ShowWindowAsync，异步 restore 可能在 toggle_fullscreen 之后落地，
    // 把刚进入的全屏又还原掉。GPUI 的 toggle 会处理最大化过渡。
    window.toggle_fullscreen();
}

/// 应用 server 的状态快照：先保证最大化/全屏互斥，再设置目标状态。
fn apply_window_state(window: &mut Window, maximized: bool, fullscreen: bool) {
    tracing::debug!(
        maximized,
        fullscreen,
        current_maximized = window.is_maximized(),
        current_fullscreen = window.is_fullscreen(),
        "apply window state"
    );
    if fullscreen {
        if !window.is_fullscreen() {
            window.toggle_fullscreen();
        }
    } else if maximized {
        if window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        if !window.is_maximized() {
            window.zoom_window();
        }
    } else {
        if window.is_fullscreen() {
            window.toggle_fullscreen();
        }
        if window.is_maximized() {
            restore_window(window);
        }
    }
}

/// 按 APP 的 xdg_toplevel.set_maximized/unset_maximized 请求设置状态。
fn set_maximized(window: &mut Window, maximized: bool) {
    if window.is_maximized() == maximized {
        return;
    }
    if window.is_fullscreen() {
        window.toggle_fullscreen();
    }
    if maximized {
        window.zoom_window();
    } else {
        restore_window(window);
    }
}

/// 用户点击 client 标题栏：先应用本地动作，再把用户意图发给 server。
///
/// 与 `WindowState` 不同，server 会把这里的目标状态写成 APP 的 requested
/// 并 configure APP，避免被“APP 状态优先”的同步逻辑拉回。
fn user_toggle_maximize(window: &mut Window, state: &Arc<ClientState>, id: WindowId) {
    let target = if window.is_fullscreen() || window.is_maximized() {
        (false, false)
    } else {
        (true, false)
    };
    toggle_maximize(window);
    state.send_input(ClientMsg::WindowAction {
        window: id,
        maximized: target.0,
        fullscreen: target.1,
        minimized: false,
    });
}

fn user_toggle_fullscreen(window: &mut Window, state: &Arc<ClientState>, id: WindowId) {
    let target = !window.is_fullscreen();
    tracing::debug!(
        target,
        fullscreen = window.is_fullscreen(),
        maximized = window.is_maximized(),
        "user toggle fullscreen"
    );
    set_fullscreen(window, target);
    state.send_input(ClientMsg::WindowAction {
        window: id,
        maximized: false,
        fullscreen: target,
        minimized: false,
    });
}

fn user_minimize(window: &mut Window, state: &Arc<ClientState>, id: WindowId) {
    let maximized = window.is_maximized();
    let fullscreen = window.is_fullscreen();
    window.minimize_window();
    state.send_input(ClientMsg::WindowAction {
        window: id,
        maximized,
        fullscreen,
        minimized: true,
    });
}

/// 最大化/还原切换。Windows 的 `zoom_window` 只会最大化，不会还原。
fn toggle_maximize(window: &mut Window) {
    tracing::debug!(
        maximized = window.is_maximized(),
        fullscreen = window.is_fullscreen(),
        "toggle maximize"
    );
    if window.is_fullscreen() {
        window.toggle_fullscreen();
    } else if window.is_maximized() {
        restore_window(window);
    } else {
        window.zoom_window();
    }
}

#[cfg(windows)]
fn restore_window(window: &mut Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{SW_RESTORE, ShowWindowAsync};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    unsafe {
        // 必须用 Async 版本：同步 ShowWindow 会在当前 App 借用期间
        // 派发 WM_SIZE/WM_ACTIVATE，GPUI 回调 Update 失败会刷
        // "RefCell already borrowed"。
        let _ = ShowWindowAsync(HWND(win32.hwnd.get() as *mut core::ffi::c_void), SW_RESTORE);
    }
}

#[cfg(not(windows))]
fn restore_window(window: &mut Window) {
    // 非 Windows 平台 GPUI 未暴露独立还原接口；macOS 的 zoom 本身是
    // 切换语义，Wayland/X11 保持原行为。
    window.zoom_window();
}

/// 标题栏左键按下。
///
/// Windows 上该区域由 [`TitlebarOptions`] 隐藏系统标题栏后，靠
/// `WindowControlArea::Drag` 让 WM_NCHITTEST 返回 HTCAPTION，再由
/// DefWindowProc 完成原生拖动。这里必须 `propagate`，否则 GPUI 会把
/// 非客户区鼠标事件当成已处理，系统收不到拖动。
///
/// Wayland/X11 没有该机制，继续用 `start_window_move`。
fn begin_window_drag(_window: &mut Window, _cx: &mut App) {
    #[cfg(not(windows))]
    _window.start_window_move();
    #[cfg(windows)]
    _cx.propagate();
}

/// 远端 APP 通过 xdg_toplevel.move 请求拖动窗口。
///
/// Windows 的 GPUI 没有实现 `start_window_move`（默认 trait 空实现），
/// 需要直接向 HWND 投递非客户区左键按下，让 DefWindowProc 进入系统
/// 拖动循环。必须放在 mouse-down 处理之后、用户松开左键之前执行。
#[cfg(windows)]
fn start_remote_window_move(window: &mut Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
    use windows::Win32::UI::WindowsAndMessaging::{HTCAPTION, PostMessageW, WM_NCLBUTTONDOWN};

    let Ok(handle) = HasWindowHandle::window_handle(window) else {
        return;
    };
    let RawWindowHandle::Win32(win32) = handle.as_raw() else {
        return;
    };
    let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
    unsafe {
        // 标准做法：先释放 GPUI 的鼠标捕获，再模拟点击标题栏。
        let _ = ReleaseCapture();
        let _ = PostMessageW(
            Some(hwnd),
            WM_NCLBUTTONDOWN,
            WPARAM(HTCAPTION as usize),
            LPARAM(0),
        );
    }
}

#[cfg(not(windows))]
fn start_remote_window_move(window: &mut Window) {
    window.start_window_move();
}

/// 应用远端下发的光标形状。
///
/// GPUI 在 Windows 上更新 `current_cursor` 后只在 None↔Some 变化时调用
/// `SetCursor`，图形之间切换不会立即生效；这里额外直接 SetCursor，
/// 保证 hover 时马上变化。
/// GPUI 在 Windows 上从 Some→Some 切换 cursor 时不会立即 SetCursor；
/// 形状变化时直接调用 Win32，保证 hover 立刻生效。持续移动时的光标由
/// 内容元素的 hitbox cursor style 维持。
fn apply_window_cursor(shape: CursorShape) {
    #[cfg(windows)]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            IDC_APPSTARTING, IDC_ARROW, IDC_CROSS, IDC_HAND, IDC_HELP, IDC_IBEAM, IDC_NO,
            IDC_SIZEALL, IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, IDC_WAIT, LoadCursorW,
            SetCursor,
        };
        let cursor = match shape {
            CursorShape::Default
            | CursorShape::ContextMenu
            | CursorShape::ZoomIn
            | CursorShape::ZoomOut => IDC_ARROW,
            CursorShape::Help => IDC_HELP,
            CursorShape::Pointer
            | CursorShape::Alias
            | CursorShape::Copy
            | CursorShape::Grab
            | CursorShape::Grabbing => IDC_HAND,
            CursorShape::Text | CursorShape::VerticalText => IDC_IBEAM,
            CursorShape::Cell | CursorShape::Crosshair => IDC_CROSS,
            CursorShape::Progress => IDC_APPSTARTING,
            CursorShape::Wait => IDC_WAIT,
            CursorShape::Move | CursorShape::AllScroll => IDC_SIZEALL,
            CursorShape::NoDrop | CursorShape::NotAllowed => IDC_NO,
            CursorShape::EResize
            | CursorShape::WResize
            | CursorShape::EwResize
            | CursorShape::ColResize => IDC_SIZEWE,
            CursorShape::NResize
            | CursorShape::SResize
            | CursorShape::NsResize
            | CursorShape::RowResize => IDC_SIZENS,
            CursorShape::NeResize | CursorShape::SwResize | CursorShape::NeswResize => {
                IDC_SIZENESW
            }
            CursorShape::NwResize | CursorShape::SeResize | CursorShape::NwseResize => {
                IDC_SIZENWSE
            }
        };
        if let Ok(cursor) = unsafe { LoadCursorW(None, cursor) } {
            unsafe {
                SetCursor(Some(cursor));
            }
        }
    }
    let _ = shape;
}

/// 远端 cursor_rect 晚到（首次组词之后）时，直接调用 IMM 把候选框/
/// 组词窗口挪到真实 caret，不依赖 GPUI 只在 STARTCOMPOSITION 时定位。
fn reposition_ime_candidate(window: &mut Window, rect: ImeRect, header: f32, ime_scale: f32) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows::Win32::Foundation::{HWND, POINT, RECT};
        use windows::Win32::UI::Input::Ime::{
            CANDIDATEFORM, CFS_CANDIDATEPOS, CFS_POINT, COMPOSITIONFORM, ImmGetContext,
            ImmReleaseContext, ImmSetCandidateWindow, ImmSetCompositionWindow,
        };

        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return;
        };
        let RawWindowHandle::Win32(win32) = handle.as_raw() else {
            return;
        };
        let hwnd = HWND(win32.hwnd.get() as *mut core::ffi::c_void);
        let dpi = window.scale_factor().max(0.01);
        let x = (rect.x as f32 / ime_scale.max(0.01) * dpi) as i32;
        let y = ((rect.y as f32 / ime_scale.max(0.01) + header) * dpi) as i32;
        unsafe {
            let context = ImmGetContext(hwnd);
            if context.0.is_null() {
                return;
            }
            let point = POINT { x, y };
            let composition = COMPOSITIONFORM {
                dwStyle: CFS_POINT,
                ptCurrentPos: point,
                rcArea: RECT::default(),
            };
            let _ = ImmSetCompositionWindow(context, &composition);
            let candidate = CANDIDATEFORM {
                dwIndex: 0,
                dwStyle: CFS_CANDIDATEPOS,
                ptCurrentPos: point,
                rcArea: RECT::default(),
            };
            let _ = ImmSetCandidateWindow(context, &candidate);
            let _ = ImmReleaseContext(hwnd, context);
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (window, rect, header, ime_scale);
    }
}

/// Wayland cursor-shape → GPUI 本地光标。GPUI 没有 Help/Wait/Zoom 等
/// 变体，取最接近的形状；生产路径用元素 cursor_* 方法，本函数供映射测试。
#[allow(dead_code)]
fn cursor_style(shape: CursorShape) -> CursorStyle {
    match shape {
        CursorShape::Default
        | CursorShape::Help
        | CursorShape::Progress
        | CursorShape::Wait
        | CursorShape::Move
        | CursorShape::AllScroll
        | CursorShape::ZoomIn
        | CursorShape::ZoomOut => CursorStyle::Arrow,
        CursorShape::ContextMenu => CursorStyle::ContextualMenu,
        CursorShape::Pointer => CursorStyle::PointingHand,
        CursorShape::Cell | CursorShape::Crosshair => CursorStyle::Crosshair,
        CursorShape::Text => CursorStyle::IBeam,
        CursorShape::VerticalText => CursorStyle::IBeamCursorForVerticalLayout,
        CursorShape::Alias => CursorStyle::DragLink,
        CursorShape::Copy => CursorStyle::DragCopy,
        CursorShape::NoDrop | CursorShape::NotAllowed => CursorStyle::OperationNotAllowed,
        CursorShape::Grab => CursorStyle::OpenHand,
        CursorShape::Grabbing => CursorStyle::ClosedHand,
        CursorShape::EResize => CursorStyle::ResizeRight,
        CursorShape::NResize => CursorStyle::ResizeUp,
        CursorShape::NeResize => CursorStyle::ResizeUpLeftDownRight,
        CursorShape::NwResize => CursorStyle::ResizeUpRightDownLeft,
        CursorShape::SResize => CursorStyle::ResizeDown,
        CursorShape::SeResize => CursorStyle::ResizeUpRightDownLeft,
        CursorShape::SwResize => CursorStyle::ResizeUpLeftDownRight,
        CursorShape::WResize => CursorStyle::ResizeLeft,
        CursorShape::EwResize => CursorStyle::ResizeLeftRight,
        CursorShape::NsResize => CursorStyle::ResizeUpDown,
        CursorShape::NeswResize => CursorStyle::ResizeUpLeftDownRight,
        CursorShape::NwseResize => CursorStyle::ResizeUpRightDownLeft,
        CursorShape::ColResize => CursorStyle::ResizeColumn,
        CursorShape::RowResize => CursorStyle::ResizeRow,
    }
}

#[derive(Default)]
struct ImeLocal {
    preedit: String,
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// UTF-16 索引 → UTF-8 字节索引；越界时夹到字符串末尾。
fn utf16_to_byte(text: &str, target: usize) -> usize {
    let mut units = 0;
    for (byte, ch) in text.char_indices() {
        if units >= target {
            return byte;
        }
        units += ch.len_utf16();
        if units > target {
            return byte;
        }
    }
    text.len()
}

/// UTF-8 字节索引 → UTF-16 长度；落在多字节字符中间时向前取整。
fn byte_to_utf16(text: &str, byte: usize) -> usize {
    let byte = byte.min(text.len());
    let boundary = text.floor_char_boundary(byte);
    utf16_len(&text[..boundary])
}

struct RemoteImeHandler {
    state: Arc<ClientState>,
    window: WindowId,
    local: Arc<Mutex<ImeLocal>>,
    /// 物理像素 / GPUI 逻辑像素。
    scale: f32,
    header: f32,
    /// 远端还没上报 cursor_rectangle 时的本地鼠标位置。
    fallback_cursor: Option<(f32, f32)>,
}

impl RemoteImeHandler {
    fn ime_state(&self) -> litway_protocol::ImeState {
        self.state
            .window(self.window)
            .map(|slot| slot.ime_state())
            .unwrap_or_default()
    }

    fn cursor_bounds(&self) -> Option<Bounds<Pixels>> {
        if let Some(ImeRect {
            x,
            y,
            width,
            height,
        }) = self.state.window(self.window).and_then(|slot| slot.ime_cursor_rect())
        {
            let scale = self.scale.max(0.01);
            return Some(Bounds::new(
                point(
                    px(x as f32 / scale),
                    px(y as f32 / scale + self.header),
                ),
                size(
                    px((width.max(1) as f32) / scale),
                    px((height.max(1) as f32) / scale),
                ),
            ));
        }
        // Chromium 首次 enable 时通常还没有 cursor_rectangle；用最近鼠标
        // 位置兜底，至少让候选框出现在用户点击/输入的位置附近。
        let (x, y) = self.fallback_cursor?;
        Some(Bounds::new(
            point(px(x), px(y)),
            size(px(1.), px(20.)),
        ))
    }
}

impl InputHandler for RemoteImeHandler {
    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<UTF16Selection> {
        let state = self.ime_state();
        let text = state.surrounding.as_deref().unwrap_or("");
        let cursor = byte_to_utf16(text, state.cursor.max(0) as usize);
        let anchor = byte_to_utf16(text, state.anchor.max(0) as usize);
        Some(UTF16Selection {
            range: cursor.min(anchor)..cursor.max(anchor),
            reversed: anchor > cursor,
        })
    }

    fn marked_text_range(
        &mut self,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<Range<usize>> {
        let local = self.local.lock().expect("ime local poisoned");
        (!local.preedit.is_empty()).then(|| 0..utf16_len(&local.preedit))
    }

    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<String> {
        let state = self.ime_state();
        let text = state.surrounding?;
        let start = utf16_to_byte(&text, range_utf16.start);
        let end = utf16_to_byte(&text, range_utf16.end).max(start);
        *adjusted_range = Some(range_utf16);
        Some(text[start..end].to_string())
    }

    fn replace_text_in_range(
        &mut self,
        _replacement_range: Option<Range<usize>>,
        text: &str,
        _window: &mut Window,
        _cx: &mut App,
    ) {
        if !text.is_empty() {
            self.state.send_input(ClientMsg::ImeCommit {
                window: self.window,
                text: text.to_string(),
            });
        }
        self.local.lock().expect("ime local poisoned").preedit.clear();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        _range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range: Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut App,
    ) {
        let default_end = new_text.len();
        let (begin, end) = new_selected_range
            .map(|range| {
                (
                    utf16_to_byte(new_text, range.start),
                    utf16_to_byte(new_text, range.end),
                )
            })
            .unwrap_or((default_end, default_end));
        let begin = begin.min(new_text.len()) as i32;
        let end = end.min(new_text.len()) as i32;
        self.local.lock().expect("ime local poisoned").preedit = new_text.to_string();
        self.state.send_input(ClientMsg::ImePreedit {
            window: self.window,
            text: new_text.to_string(),
            cursor_begin: begin,
            cursor_end: end,
        });
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut App) {
        self.local.lock().expect("ime local poisoned").preedit.clear();
        self.state.send_input(ClientMsg::ImePreedit {
            window: self.window,
            text: String::new(),
            cursor_begin: 0,
            cursor_end: 0,
        });
    }

    fn bounds_for_range(
        &mut self,
        _range_utf16: Range<usize>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<Bounds<Pixels>> {
        self.cursor_bounds()
    }

    fn character_index_for_point(
        &mut self,
        _point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Option<usize> {
        None
    }
}

/// 字母/数字键可能是 IME 组词的第一个键。
fn is_ime_composition_key(key: &str) -> bool {
    key.chars().count() == 1 && key.chars().next().is_some_and(|ch| ch.is_ascii_alphanumeric())
}

fn is_shifted_symbol(key: &str) -> bool {
    matches!(
        key,
        "!" | "@"
            | "#"
            | "$"
            | "%"
            | "^"
            | "&"
            | "*"
            | "("
            | ")"
            | "_"
            | "+"
            | "{"
            | "}"
            | "|"
            | ":"
            | "\""
            | "<"
            | ">"
            | "?"
            | "~"
    )
}

fn keycode_for_key(key: &str) -> Option<u32> {
    let code = match key {
        "a" => 30,
        "b" => 48,
        "c" => 46,
        "d" => 32,
        "e" => 18,
        "f" => 33,
        "g" => 34,
        "h" => 35,
        "i" => 23,
        "j" => 36,
        "k" => 37,
        "l" => 38,
        "m" => 50,
        "n" => 49,
        "o" => 24,
        "p" => 25,
        "q" => 16,
        "r" => 19,
        "s" => 31,
        "t" => 20,
        "u" => 22,
        "v" => 47,
        "w" => 17,
        "x" => 45,
        "y" => 21,
        "z" => 44,
        "1" => 2,
        "2" => 3,
        "3" => 4,
        "4" => 5,
        "5" => 6,
        "6" => 7,
        "7" => 8,
        "8" => 9,
        "9" => 10,
        "0" => 11,
        "return" | "enter" => 28,
        "escape" => 1,
        "backspace" => 14,
        "tab" => 15,
        "space" => 57,
        "left" => 105,
        "right" => 106,
        "up" => 103,
        "down" => 108,
        "home" => 102,
        "end" => 107,
        "pageup" => 104,
        "pagedown" => 109,
        "insert" => 110,
        "delete" => 111,
        // 功能键：server keymap 的 FK01..FK12。
        "F1" => 67,
        "F2" => 68,
        "F3" => 69,
        "F4" => 70,
        "F5" => 71,
        "F6" => 72,
        "F7" => 73,
        "F8" => 74,
        "F9" => 75,
        "F10" => 76,
        "F11" => 95,
        "F12" => 96,
        // 标点与符号（xkb keysym 名，小写）。
        "minus" => 12,
        "equal" => 13,
        "bracketleft" => 26,
        "bracketright" => 27,
        "backslash" => 43,
        "semicolon" => 39,
        "apostrophe" => 40,
        "grave" => 41,
        "comma" => 51,
        "period" => 52,
        "slash" => 53,
        "exclam" => 2,
        "at" => 3,
        "numbersign" => 4,
        "dollar" => 5,
        "percent" => 6,
        "asciicircum" => 7,
        "ampersand" => 8,
        "asterisk" => 9,
        "parenleft" => 10,
        "parenright" => 11,
        "underscore" => 12,
        "plus" => 13,
        "braceleft" => 26,
        "braceright" => 27,
        "bar" => 43,
        "colon" => 39,
        "quotedbl" => 40,
        "less" => 51,
        "greater" => 52,
        "question" => 53,
        "asciitilde" => 41,
        // 部分平台直接给字符本身而不是 keysym 名。
        "." => 52,
        "/" => 53,
        "-" => 12,
        "=" => 13,
        "[" => 26,
        "]" => 27,
        "\\" => 43,
        ";" => 39,
        "'" => 40,
        "`" => 41,
        "," => 51,
        "!" => 2,
        "@" => 3,
        "#" => 4,
        "$" => 5,
        "%" => 6,
        "^" => 7,
        "&" => 8,
        "*" => 9,
        "(" => 10,
        ")" => 11,
        "_" => 12,
        "+" => 13,
        "{" => 26,
        "}" => 27,
        "|" => 43,
        ":" => 39,
        "\"" => 40,
        "<" => 51,
        ">" => 52,
        "?" => 53,
        "~" => 41,
        "prior" => 104,
        "next" => 109,
        "menu" => 127,
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        _ => return None,
    };
    Some(code)
}

fn window_title(window: WindowId, slot: &WindowSlot) -> SharedString {
    let name = slot.title().unwrap_or_else(|| format!("window {window}"));
    name.into()
}

/// HUD 的 server 环境行：GPU、编码后端与音频采集能力。
fn format_server_env(env: Option<&litway_protocol::ServerEnv>) -> String {
    let Some(env) = env else {
        return "-".to_string();
    };
    let gpu = match (env.gpu, env.gpu_name.as_deref()) {
        (true, Some(name)) => format!("GPU {name}"),
        (true, None) => "GPU yes".to_string(),
        (false, _) => "no GPU".to_string(),
    };
    format!(
        "{gpu} · {} · audio {}",
        env.video_backend,
        if env.audio { "on" } else { "off" }
    )
}

/// 把已经转换好的 BGRA 像素包装成 GPUI `RenderImage`；像素转换已在
/// 解码/网络线程完成，这里只做所有权转移和图像对象构造。
fn frame_image(prepared: PreparedFrame) -> Option<Arc<RenderImage>> {
    let buffer = image::RgbaImage::from_raw(prepared.width, prepared.height, prepared.bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use litway_protocol::{AppId, Frame, PixelFormat};

    #[test]
    fn first_window_failure_is_fatal_only_before_any_window() {
        assert!(first_window_failure_is_fatal(false, false));
        // 已经成功开过窗口时，后续窗口失败可能是瞬时的，不应退出。
        assert!(!first_window_failure_is_fatal(true, false));
        // popup 依赖父窗口，失败不单独触发退出。
        assert!(!first_window_failure_is_fatal(false, true));
    }

    #[test]
    fn content_resize_edge_hits_only_edges() {
        assert_eq!(
            content_resize_edge(0.0, 50.0, 800.0, 600.0),
            Some(ResizeEdge::Left)
        );
        assert_eq!(
            content_resize_edge(788.0, 50.0, 800.0, 600.0),
            Some(ResizeEdge::Right)
        );
        assert_eq!(content_resize_edge(787.0, 50.0, 800.0, 600.0), None);
        assert_eq!(
            content_resize_edge(400.0, 588.0, 800.0, 600.0),
            Some(ResizeEdge::Bottom)
        );
        assert_eq!(content_resize_edge(400.0, 300.0, 800.0, 600.0), None);
    }

    #[test]
    fn ime_composition_keys_are_letters_and_digits() {
        assert!(is_ime_composition_key("s"));
        assert!(is_ime_composition_key("S"));
        assert!(is_ime_composition_key("1"));
        assert!(!is_ime_composition_key("space"));
        assert!(!is_ime_composition_key("return"));
        assert!(!is_ime_composition_key("."));
        assert!(!is_ime_composition_key("F1"));
    }

    #[test]
    fn ime_utf16_offsets_roundtrip() {
        let text = "a你👩‍💻b";
        assert_eq!(utf16_len(text), 8);
        assert_eq!(utf16_to_byte(text, 2), "a你".len());
        // 4 个 UTF-16 单元 = a + 你 + 👩 的代理对，接下来是 ZWJ。
        assert_eq!(utf16_to_byte(text, 4), "a你👩".len());
        assert_eq!(utf16_to_byte(text, 5), "a你👩‍".len());
        assert_eq!(byte_to_utf16(text, "a你".len()), 2);
        assert_eq!(byte_to_utf16(text, text.len()), 8);
        // 多字节字符中间向前取整。
        assert_eq!(byte_to_utf16(text, 2), 1);
    }

    #[test]
    fn maps_cursor_shapes_to_gpui_styles() {
        assert_eq!(cursor_style(CursorShape::Default), CursorStyle::Arrow);
        assert_eq!(
            cursor_style(CursorShape::Pointer),
            CursorStyle::PointingHand
        );
        assert_eq!(cursor_style(CursorShape::Text), CursorStyle::IBeam);
        assert_eq!(cursor_style(CursorShape::Grab), CursorStyle::OpenHand);
        assert_eq!(cursor_style(CursorShape::Grabbing), CursorStyle::ClosedHand);
        assert_eq!(
            cursor_style(CursorShape::NeswResize),
            CursorStyle::ResizeUpLeftDownRight
        );
        assert_eq!(
            cursor_style(CursorShape::NwseResize),
            CursorStyle::ResizeUpRightDownLeft
        );
        assert_eq!(
            cursor_style(CursorShape::NotAllowed),
            CursorStyle::OperationNotAllowed
        );
    }

    #[test]
    fn formats_server_env() {
        let env = litway_protocol::ServerEnv {
            gpu: true,
            gpu_name: Some("Intel".into()),
            video_backend: "vaapi".into(),
            audio: true,
        };
        assert_eq!(
            format_server_env(Some(&env)),
            "GPU Intel · vaapi · audio on"
        );

        let env = litway_protocol::ServerEnv {
            gpu: false,
            gpu_name: None,
            video_backend: "openh264".into(),
            audio: false,
        };
        assert_eq!(
            format_server_env(Some(&env)),
            "no GPU · openh264 · audio off"
        );
        assert_eq!(format_server_env(None), "-");
    }

    #[test]
    fn maps_punctuation_keys() {
        assert_eq!(keycode_for_key("period"), Some(52));
        assert_eq!(keycode_for_key("slash"), Some(53));
        assert_eq!(keycode_for_key("colon"), Some(39));
        assert_eq!(keycode_for_key("question"), Some(53));
        assert_eq!(keycode_for_key("f1"), Some(59));
    }

    #[test]
    fn upload_budget_scales_with_window_count() {
        // 单窗口最高 60fps；窗口变多后总上传速率封顶在约 240/s。
        assert_eq!(upload_interval(0), MIN_UPLOAD_INTERVAL);
        assert_eq!(upload_interval(1), MIN_UPLOAD_INTERVAL);
        assert_eq!(
            upload_interval(10),
            Duration::from_micros(1_000_000 * 10 / MAX_UPLOADS_PER_SECOND as u64)
        );
    }

    #[test]
    fn converts_xrgb_to_bgra_with_opaque_alpha() {
        let frame = Frame {
            meta: litway_protocol::FrameMeta {
                app: 1 as AppId,
                window: 1,
                serial: 1,
                width: 1,
                height: 1,
                format: PixelFormat::Xrgb8888,
                transform: 0,
                scale: 1,
                pixel_len: 4,
                codec: litway_protocol::FrameCodec::Raw,
            },
            pixels: vec![1, 2, 3, 0].into(),
        };
        let prepared = PreparedFrame::from_frame(&frame).expect("prepared");
        let image = frame_image(prepared).expect("image");
        let bytes = image.as_bytes(0).expect("frame bytes");
        assert_eq!(bytes, &[1, 2, 3, 255]);
    }

    fn chain(publish: f64, encoded: f64, arrived: f64, decoded: f64, displayed: f64) -> RateChain {
        RateChain {
            publish_fps: publish,
            encoded_fps: encoded,
            arrived_fps: arrived,
            decoded_fps: decoded,
            displayed_fps: displayed,
            target_fps: 60.0,
            display_cap_fps: 60.0,
            encode_busy: 0.0,
        }
    }

    #[test]
    fn classifies_server_encode_bottleneck() {
        // 4K：APP 35.3fps，server 编码只输出 17.1fps；APP 是第二限制。
        let mut chain = chain(35.3, 17.1, 17.1, 17.1, 17.1);
        chain.encode_busy = 0.96;
        let (bottleneck, secondary) = detect_bottleneck(&chain);
        assert_eq!(bottleneck, Bottleneck::ServerEncode);
        assert_eq!(secondary, Bottleneck::App);
    }

    #[test]
    fn classifies_app_bottleneck() {
        // 720p：下游都跟得上，APP publish 只有 54.8/60。
        let (bottleneck, secondary) = detect_bottleneck(&chain(54.8, 54.3, 54.3, 54.3, 54.3));
        assert_eq!(bottleneck, Bottleneck::App);
        assert_eq!(secondary, Bottleneck::None);
    }

    #[test]
    fn classifies_client_decode_bottleneck() {
        let (bottleneck, secondary) = detect_bottleneck(&chain(60.0, 60.0, 60.0, 30.0, 30.0));
        assert_eq!(bottleneck, Bottleneck::ClientDecode);
        assert_eq!(secondary, Bottleneck::None);
    }

    #[test]
    fn classifies_client_ui_bottleneck() {
        let (bottleneck, secondary) = detect_bottleneck(&chain(60.0, 60.0, 60.0, 60.0, 45.0));
        assert_eq!(bottleneck, Bottleneck::ClientUi);
        assert_eq!(secondary, Bottleneck::None);
    }

    #[test]
    fn classifies_network_bottleneck() {
        let (bottleneck, secondary) = detect_bottleneck(&chain(60.0, 60.0, 30.0, 30.0, 30.0));
        assert_eq!(bottleneck, Bottleneck::Network);
        assert_eq!(secondary, Bottleneck::None);
    }

    #[test]
    fn ui_upload_cap_is_not_a_bottleneck() {
        // 解码 120fps，但 UI 预算只允许 60fps：这是有意限速，不是瓶颈。
        let (bottleneck, _) = detect_bottleneck(&chain(60.0, 60.0, 60.0, 120.0, 60.0));
        assert_eq!(bottleneck, Bottleneck::None);
    }

    #[test]
    fn healthy_chain_has_no_bottleneck() {
        let (bottleneck, secondary) = detect_bottleneck(&chain(60.0, 60.0, 60.0, 60.0, 60.0));
        assert_eq!(bottleneck, Bottleneck::None);
        assert_eq!(secondary, Bottleneck::None);
    }
}
