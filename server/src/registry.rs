//! 每个 app 的共享状态。
//!
//! Wayland 线程写、TCP task 读；这里只放可廉价克隆的句柄，像素数据在 `Arc` 后面。

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use arc_swap::ArcSwapOption;
use tokio::sync::watch;
use wayland_server::Resource as _;

use crate::compositor::CompositorCmd;
use crate::traffic::TrafficCounters;
use litway_protocol::{
    AppId, AppMetrics, CursorShape, FrameCodec, FrameMeta, ImeState, Metrics, PixelFormat,
    ServerEnv, SessionMetrics, WindowId, WindowKind, WindowMetrics,
};
use litway_trace::TraceStreamHandle;
use litway_video::{
    BackendChoice, EncoderConfig, VideoEncoder, bitrate_for, fit_dimensions, new_encoder,
};

/// server 内部 client 标识；每个 TCP 连接一个。
pub type SessionId = u64;

/// 软件编码（OpenH264）场景下的默认 APP 输出分辨率上限。
///
/// 无 GPU 时 `auto` 会解析到 OpenH264；未显式配置时 APP 的窗口配置与
/// 帧回调按这个上限（见 [`AppRegistry::resolve_app_output`]）约束，
/// 避免 APP 先按 4K 渲染再被丢掉 3/4 像素。显式配置可突破该上限。
pub const SOFTWARE_VIDEO_MAX: (u32, u32) = (1920, 1080);

/// 软件编码（OpenH264）时 APP 输出的帧率上限。
pub const SOFTWARE_VIDEO_FPS: u16 = 30;

/// 非软编场景（raw / 硬件编码 / 本地 socket）的输出上限（不是默认初始值）。
pub const DEFAULT_OUTPUT_MAX: (u32, u32) = (3840, 2160);
/// 非软编场景的默认输出帧率上限。
pub const DEFAULT_OUTPUT_MAX_FPS: u16 = 60;

/// 新 APP 的默认初始输出尺寸（client/server 都未显式指定时）。
pub const DEFAULT_OUTPUT: (u32, u32) = (1280, 720);

/// 新 APP 的默认初始配置：1280x720@60。
pub fn default_app_config() -> AppConfig {
    AppConfig {
        width: DEFAULT_OUTPUT.0,
        height: DEFAULT_OUTPUT.1,
        fps: DEFAULT_OUTPUT_MAX_FPS,
    }
}

// 兼容旧调用点：共享类型已经下沉到 protocol，但 server 内部与测试仍可从
// registry 引用。
pub use litway_protocol::{AppConfig, AppMeta};

/// server 命令行显式给出的输出配置；`None` 表示该项未显式指定。
#[derive(Debug, Clone, Copy, Default)]
pub struct ServerOutput {
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u16>,
}

/// 单个 client session 的显式配置与传输属性。
#[derive(Debug, Clone, Copy, Default)]
pub struct SessionOutput {
    /// 是否本地 unix socket。
    pub local: bool,
    /// client 显式请求的尺寸/帧率（最高优先级）。
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u16>,
}

/// 全 app 共享的剪贴板内容。
///
/// 当前只缓存文本：server 在 app `set_selection` 后主动把内容读出来，这样
/// source app 退出后仍能服务其他 app / client。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardContent {
    /// 内容的首选 mime（文本）。
    pub mime: String,
    pub data: Vec<u8>,
    /// 内容来源 app；`None` 表示 selection 已被清空。
    pub owner: Option<AppId>,
}

/// 编码完成后才释放 `wl_buffer` 的守卫；client 可以继续复用输入 buffer
/// 之前必须看到 release 事件。
pub struct FrameRelease(wayland_server::protocol::wl_buffer::WlBuffer);

impl FrameRelease {
    pub fn new(buffer: wayland_server::protocol::wl_buffer::WlBuffer) -> Self {
        Self(buffer)
    }
}

impl Drop for FrameRelease {
    fn drop(&mut self) {
        if self.0.is_alive() {
            self.0.release();
        }
    }
}

/// server 侧帧：CPU 像素或 dmabuf，dmabuf 帧额外持有 buffer 释放句柄。
pub struct Frame {
    pub meta: FrameMeta,
    /// CPU 像素。用 `Arc<Vec<u8>>` 而不是 `Arc<[u8]>`，避免从 `Vec` 转换时
    /// 再分配并整帧复制一次（1080p 约 8 MB/帧）。
    pub pixels: Arc<Vec<u8>>,
    /// P3：dmabuf 直连；非空时 pixels 为空。
    pub dmabuf: Option<Arc<litway_video::DmaBufFrame>>,
    /// 编码完成后由 net 取走并 drop，触发 `wl_buffer.release`。
    release: Mutex<Option<Arc<FrameRelease>>>,
}

impl Frame {
    /// CPU 像素帧（wl_shm 或 dmabuf 读回）。
    pub fn cpu(meta: FrameMeta, pixels: Arc<Vec<u8>>) -> Self {
        Self {
            meta,
            pixels,
            dmabuf: None,
            release: Mutex::new(None),
        }
    }

    /// dmabuf 帧；`release` 在编码完成后释放。
    pub fn dmabuf(
        meta: FrameMeta,
        dmabuf: Arc<litway_video::DmaBufFrame>,
        release: Option<Arc<FrameRelease>>,
    ) -> Self {
        Self {
            meta,
            pixels: Arc::new(Vec::new()),
            dmabuf: Some(dmabuf),
            release: Mutex::new(release),
        }
    }

    /// 取走释放句柄；只有真正送去编码的路径需要调用。
    pub fn take_release(&self) -> Option<Arc<FrameRelease>> {
        self.release.lock().expect("frame release poisoned").take()
    }
}

impl std::fmt::Debug for Frame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Frame")
            .field("meta", &self.meta)
            .field("pixels", &self.pixels.len())
            .field("dmabuf", &self.dmabuf.is_some())
            .finish()
    }
}

/// popup 在父窗口上的叠加层。
///
/// 像素已按 popup 的 `xdg_surface.set_window_geometry` 裁剪；`position`
/// 是相对父窗口可见区域左上角的坐标。server 不再把 popup 作为独立窗口
/// 发给 client，而是在父窗口帧上合成，位置/尺寸天然跟随父窗口。
#[derive(Debug, Clone)]
pub struct PopupOverlay {
    pub position: (i32, i32),
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub pixels: Arc<[u8]>,
}

/// 每窗口累计指标。
#[derive(Debug, Default)]
pub struct WindowMetricsCounters {
    pub frames_published: AtomicU64,
    pub frame_bytes: AtomicU64,
    pub coalesced: AtomicU64,
    pub publish_to_write_us: AtomicU64,
    /// 已输出到 TCP 的帧数（H.264 编码完成 / raw 写出）。
    pub frames_encoded: AtomicU64,
    /// 编码线程累计忙碌时间（prepare + submit，微秒）。
    pub encode_busy_us: AtomicU64,
    published_at: Mutex<Option<Instant>>,
    /// 最近 2 秒的 (时间, CPU 转换 us, GPU 上传/编码 us)。
    encode_timings: Mutex<VecDeque<(Instant, u64, u64)>>,
}

impl WindowMetricsCounters {
    pub fn record_publish(&self, bytes: u64) {
        self.frames_published.fetch_add(1, Ordering::Relaxed);
        self.frame_bytes.fetch_add(bytes, Ordering::Relaxed);
        *self.published_at.lock().expect("window metrics poisoned") = Some(Instant::now());
    }

    pub fn record_coalesced(&self) {
        self.coalesced.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_write(&self) {
        if let Some(at) = *self.published_at.lock().expect("window metrics poisoned") {
            self.publish_to_write_us
                .store(at.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }

    pub fn record_encode_timing(&self, prepare_us: u64, submit_us: u64) {
        let mut samples = self
            .encode_timings
            .lock()
            .expect("window encode timings poisoned");
        samples.push_back((Instant::now(), prepare_us, submit_us));
        while samples.len() > 512 {
            samples.pop_front();
        }
    }

    /// 记录一帧已输出（H.264 编码完成或 raw 写出）。
    ///
    /// `prepare_us`/`submit_us` 是这一帧占用的编码线程时间；raw 路径传 0。
    /// 与 `record_encode_timing` 分开：timing 只维护 2 秒均值，本方法维护
    /// 累计输出数和忙时间，用来计算吞吐与 busy 比例。
    pub fn record_output(&self, prepare_us: u64, submit_us: u64) {
        self.frames_encoded.fetch_add(1, Ordering::Relaxed);
        self.encode_busy_us
            .fetch_add(prepare_us.saturating_add(submit_us), Ordering::Relaxed);
    }

    /// 最近 2 秒的编码阶段平均耗时。
    pub fn encode_averages(&self) -> (u64, u64) {
        let cutoff = Instant::now() - std::time::Duration::from_secs(2);
        let mut samples = self
            .encode_timings
            .lock()
            .expect("window encode timings poisoned");
        samples.retain(|(at, _, _)| *at > cutoff);
        if samples.is_empty() {
            return (0, 0);
        }
        let count = samples.len() as u64;
        let prepare = samples.iter().map(|(_, prepare, _)| prepare).sum::<u64>();
        let submit = samples.iter().map(|(_, _, submit)| submit).sum::<u64>();
        (prepare / count, submit / count)
    }

    /// 编码一帧的平均耗时（convert + encode）；没有近期样本时返回 None。
    ///
    /// compositor 用它把 frame callback 限制到“编码器能吃下”的节奏，
    /// 避免 APP 在编码饱和时继续渲染会被 latest-wins 丢弃的帧。
    pub fn encode_frame_time(&self) -> Option<std::time::Duration> {
        let (prepare, submit) = self.encode_averages();
        let total = prepare.saturating_add(submit);
        (total > 0).then(|| std::time::Duration::from_micros(total))
    }
}

/// APP 通过 xdg_toplevel 请求的窗口状态变更，由 net writer 转发给 client。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowRequest {
    Minimize,
    Maximize(bool),
    Fullscreen(bool),
    Move,
}

/// 窗口状态的同步值：server 记录 APP 请求的目标状态和 client 回报的实际状态。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowSyncState {
    pub maximized: bool,
    pub fullscreen: bool,
    pub minimized: bool,
}

/// 单个 toplevel 窗口的可变状态。
#[derive(Debug)]
pub struct WindowState {
    pub id: WindowId,
    pub app: AppId,
    pub title: Mutex<Option<String>>,
    pub config: Mutex<AppConfig>,
    pub latest: ArcSwapOption<Frame>,
    /// 未叠加 popup 的父窗口基础帧；popup 关闭时用它恢复画面。
    base: ArcSwapOption<Frame>,
    /// 当前叠加在父窗口上的 popup；按 WindowId 排序，后创建的显示在上层。
    popup_overlays: Mutex<BTreeMap<WindowId, PopupOverlay>>,
    /// 当前叠加在父窗口上的 wl_subsurface；绘制在 popup 下方。
    subsurface_overlays: Mutex<BTreeMap<WindowId, PopupOverlay>>,
    /// 两类叠加层总数；用于无外层时快速跳过 recompose 的加锁与遍历。
    overlay_count: AtomicUsize,
    /// popup 的父窗口；toplevel 为 None。
    pub parent: Option<WindowId>,
    /// popup 相对父窗口左上角的坐标。
    pub position: (i32, i32),
    pub kind: WindowKind,
    /// xdg_surface.set_window_geometry：可见区域在 surface buffer 内的偏移与尺寸。
    pub geometry: Mutex<(i32, i32, u32, u32)>,
    /// 最近发布帧左上角对应的 surface 坐标；client 输入要加回该偏移。
    frame_origin: Mutex<(i32, i32)>,
    /// 当前 pointer focus 生效的光标形状（wp_cursor_shape_v1）。
    cursor_shape: Mutex<CursorShape>,
    /// 当前文本输入状态（zwp_text_input_v3）。
    ime_state: Mutex<ImeState>,
    /// 辅助 toplevel 叠加到哪个父窗口。
    aux_parent: Mutex<Option<WindowId>>,
    /// xdg_toplevel.set_min_size；0 表示无约束。
    min_size: Mutex<(u32, u32)>,
    /// xdg_toplevel.set_max_size；0 表示无约束。
    max_size: Mutex<(u32, u32)>,
    /// xdg_toplevel.set_parent 指向的窗口。
    toplevel_parent: Mutex<Option<WindowId>>,
    pub metrics: WindowMetricsCounters,
    /// APP 通过 xdg_toplevel 请求的目标状态。
    requested: Mutex<WindowSyncState>,
    /// client 最近一次回报的实际状态；None 表示尚未确认。
    confirmed: Mutex<Option<WindowSyncState>>,
    /// 状态不一致时重新下发快照的次数，用于限制重试。
    sync_attempts: AtomicU64,
    serial: AtomicU64,
    requests: Mutex<Vec<WindowRequest>>,
}

impl WindowState {
    fn new(
        id: WindowId,
        app: AppId,
        config: AppConfig,
        parent: Option<WindowId>,
        position: (i32, i32),
        kind: WindowKind,
    ) -> Self {
        Self {
            id,
            app,
            title: Mutex::new(None),
            config: Mutex::new(config),
            latest: ArcSwapOption::empty(),
            base: ArcSwapOption::empty(),
            popup_overlays: Mutex::new(BTreeMap::new()),
            subsurface_overlays: Mutex::new(BTreeMap::new()),
            overlay_count: AtomicUsize::new(0),
            parent,
            position,
            kind,
            geometry: Mutex::new((0, 0, config.width, config.height)),
            frame_origin: Mutex::new((0, 0)),
            cursor_shape: Mutex::new(CursorShape::Default),
            ime_state: Mutex::new(ImeState::default()),
            aux_parent: Mutex::new(None),
            min_size: Mutex::new((0, 0)),
            max_size: Mutex::new((0, 0)),
            toplevel_parent: Mutex::new(None),
            metrics: WindowMetricsCounters::default(),
            requested: Mutex::new(WindowSyncState::default()),
            confirmed: Mutex::new(None),
            sync_attempts: AtomicU64::new(0),
            serial: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
        }
    }

    pub fn geometry(&self) -> (i32, i32, u32, u32) {
        *self.geometry.lock().expect("window geometry poisoned")
    }

    pub fn set_geometry(&self, geometry: (i32, i32, u32, u32)) {
        *self.geometry.lock().expect("window geometry poisoned") = geometry;
    }

    /// 已发布帧左上角在 surface 坐标中的位置。
    pub fn frame_origin(&self) -> (i32, i32) {
        *self
            .frame_origin
            .lock()
            .expect("window frame origin poisoned")
    }

    pub fn set_frame_origin(&self, origin: (i32, i32)) {
        *self
            .frame_origin
            .lock()
            .expect("window frame origin poisoned") = origin;
    }

    pub fn cursor_shape(&self) -> CursorShape {
        *self
            .cursor_shape
            .lock()
            .expect("window cursor shape poisoned")
    }

    /// 更新光标形状；返回是否发生变化，供 registry 决定是否通知 writer。
    pub fn set_cursor_shape(&self, shape: CursorShape) -> bool {
        let mut current = self
            .cursor_shape
            .lock()
            .expect("window cursor shape poisoned");
        if *current == shape {
            return false;
        }
        *current = shape;
        true
    }

    pub fn ime_state(&self) -> ImeState {
        self.ime_state
            .lock()
            .expect("window ime state poisoned")
            .clone()
    }

    /// 更新 IME 状态；返回是否变化。
    pub fn set_ime_state(&self, state: ImeState) -> bool {
        let mut current = self.ime_state.lock().expect("window ime state poisoned");
        if *current == state {
            return false;
        }
        *current = state;
        true
    }

    pub fn set_min_size(&self, width: u32, height: u32) {
        *self.min_size.lock().expect("window min size poisoned") = (width, height);
    }

    pub fn set_max_size(&self, width: u32, height: u32) {
        *self.max_size.lock().expect("window max size poisoned") = (width, height);
    }

    /// 无标题、min size 1×1、没有 transient parent 的 toplevel，很像
    /// Chromium 为 tooltip/overlay 创建的辅助窗口。
    pub fn is_auxiliary_candidate(&self) -> bool {
        let (min_width, min_height) = *self.min_size.lock().expect("window min size poisoned");
        let no_title = self
            .title
            .lock()
            .expect("window title poisoned")
            .as_deref()
            .is_none_or(str::is_empty);
        // Chromium 的辅助窗口显式设 min size 1x1；0 表示“无约束”，普通窗口
        // 没设过 min size 时也是 0，不能当成辅助窗口。
        no_title
            && min_width == 1
            && min_height == 1
            && self.toplevel_parent().is_none()
    }

    /// 当前帧（没有帧时用 config）的宽高，用于判断是否全屏辅助窗口。
    pub fn aux_parent(&self) -> Option<WindowId> {
        *self.aux_parent.lock().expect("window aux parent poisoned")
    }

    pub fn set_aux_parent(&self, parent: Option<WindowId>) {
        *self.aux_parent.lock().expect("window aux parent poisoned") = parent;
    }

    pub fn frame_size(&self) -> (u32, u32) {
        self.latest
            .load_full()
            .map(|frame| (frame.meta.width, frame.meta.height))
            .unwrap_or_else(|| {
                let config = *self.config.lock().expect("window config poisoned");
                (config.width, config.height)
            })
    }

    pub fn set_toplevel_parent(&self, parent: Option<WindowId>) {
        *self
            .toplevel_parent
            .lock()
            .expect("window toplevel parent poisoned") = parent;
    }

    pub fn toplevel_parent(&self) -> Option<WindowId> {
        *self
            .toplevel_parent
            .lock()
            .expect("window toplevel parent poisoned")
    }

    /// 按 xdg_toplevel 的 min/max 约束夹紧用户请求的尺寸。
    ///
    /// max 的宽或高为 0 表示该方向无上限。
    pub fn clamp_size(&self, width: u32, height: u32) -> (u32, u32) {
        let (min_width, min_height) = *self.min_size.lock().expect("window min size poisoned");
        let (max_width, max_height) = *self.max_size.lock().expect("window max size poisoned");
        let clamp = |value: u32, min: u32, max: u32| {
            let value = value.max(min);
            if max > 0 { value.min(max) } else { value }
        };
        (
            clamp(width, min_width, max_width),
            clamp(height, min_height, max_height),
        )
    }

    /// 当前是否有 popup 或 subsurface 叠加在窗口上。
    pub fn has_overlays(&self) -> bool {
        self.overlay_count.load(Ordering::Relaxed) > 0
    }

    /// 发布父窗口的基础画面；存在叠加层时立刻合成出新帧。
    ///
    /// `base` 保留未叠加的像素，popup/subsurface 关闭时无需等待 APP
    /// 重绘即可恢复。
    pub fn publish_frame(&self, frame: Arc<Frame>) {
        self.base.store(Some(frame));
        self.recompose(false);
    }

    /// 更新一个 popup 叠加层并重新合成父窗口画面。
    pub fn set_popup_overlay(&self, popup: WindowId, overlay: PopupOverlay) {
        let added = self
            .popup_overlays
            .lock()
            .expect("popup overlays poisoned")
            .insert(popup, overlay)
            .is_none();
        if added {
            self.overlay_count.fetch_add(1, Ordering::Relaxed);
        }
        self.recompose(true);
    }

    /// 移除 popup 叠加层；返回是否确有此层。
    pub fn remove_popup_overlay(&self, popup: WindowId) -> bool {
        let removed = self
            .popup_overlays
            .lock()
            .expect("popup overlays poisoned")
            .remove(&popup)
            .is_some();
        if removed {
            let previous = self.overlay_count.fetch_sub(1, Ordering::Relaxed);
            debug_assert!(previous > 0, "popup overlay 计数下溢");
            self.recompose(true);
        }
        removed
    }

    /// 更新一个 subsurface 叠加层并重新合成父窗口画面。
    pub fn set_subsurface_overlay(&self, subsurface: WindowId, overlay: PopupOverlay) {
        let added = self
            .subsurface_overlays
            .lock()
            .expect("subsurface overlays poisoned")
            .insert(subsurface, overlay)
            .is_none();
        if added {
            self.overlay_count.fetch_add(1, Ordering::Relaxed);
        }
        self.recompose(true);
    }

    /// 移除 subsurface 叠加层；返回是否确有此层。
    pub fn remove_subsurface_overlay(&self, subsurface: WindowId) -> bool {
        let removed = self
            .subsurface_overlays
            .lock()
            .expect("subsurface overlays poisoned")
            .remove(&subsurface)
            .is_some();
        if removed {
            let previous = self.overlay_count.fetch_sub(1, Ordering::Relaxed);
            debug_assert!(previous > 0, "subsurface overlay 计数下溢");
            self.recompose(true);
        }
        removed
    }

    /// 用 base + 叠加层重建 `latest`。
    ///
    /// `force` 为 true 时即使没有叠加层也生成新 serial，让 writer 把
    /// “去掉叠加层后的画面”重新发给 client。
    fn recompose(&self, force: bool) {
        let Some(base) = self.base.load_full() else {
            return;
        };
        // 无叠加层是最常见路径：只读一个原子，避免每帧锁两个 map。
        if self.overlay_count.load(Ordering::Relaxed) == 0 {
            self.publish_recomposed(base, force);
            return;
        }
        // subsurface 在 popup 下方；同一类内按 WindowId（创建顺序）叠放。
        let mut overlays: Vec<PopupOverlay> = self
            .subsurface_overlays
            .lock()
            .expect("subsurface overlays poisoned")
            .values()
            .cloned()
            .collect();
        overlays.extend(
            self.popup_overlays
                .lock()
                .expect("popup overlays poisoned")
                .values()
                .cloned(),
        );

        if overlays.is_empty() {
            // 计数与 map 理论上一致；这里保留兜底。
            self.publish_recomposed(base, force);
            return;
        }

        // dmabuf 基础帧无法在 CPU 上叠加；等下一次 CPU 发布后再显示叠加层。
        if base.pixels.is_empty() {
            self.latest.store(Some(base));
            return;
        }
        let Some(pixels) = compose_overlays(&base, &overlays) else {
            self.latest.store(Some(base));
            return;
        };
        let meta = FrameMeta {
            serial: self.next_serial(),
            pixel_len: pixels.len() as u32,
            ..base.meta.clone()
        };
        self.latest
            .store(Some(Arc::new(Frame::cpu(meta, pixels.into()))));
    }

    /// 无叠加层时发布 base；`force` 会生成新 serial 让 client 刷新。
    fn publish_recomposed(&self, base: Arc<Frame>, force: bool) {
        if force && base.dmabuf.is_none() {
            let meta = FrameMeta {
                serial: self.next_serial(),
                ..base.meta.clone()
            };
            self.latest
                .store(Some(Arc::new(Frame::cpu(meta, base.pixels.clone()))));
        } else {
            self.latest.store(Some(base));
        }
    }

    pub fn set_requested(&self, requested: WindowSyncState) {
        *self.requested.lock().expect("window requested poisoned") = requested;
        // 新的请求需要完整的重试预算；否则旧冲突的计数会让它立即被
        // “接受 client 状态”的分支覆盖。
        self.sync_attempts.store(0, Ordering::Relaxed);
    }

    pub fn requested(&self) -> WindowSyncState {
        *self.requested.lock().expect("window requested poisoned")
    }

    /// 记录 client 回报的实际状态；状态一致时清零重试计数。
    pub fn set_confirmed(&self, confirmed: WindowSyncState) {
        *self.confirmed.lock().expect("window confirmed poisoned") = Some(confirmed);
        if confirmed == self.requested() {
            self.sync_attempts.store(0, Ordering::Relaxed);
        }
    }

    pub fn confirmed(&self) -> Option<WindowSyncState> {
        *self.confirmed.lock().expect("window confirmed poisoned")
    }

    pub fn next_sync_attempt(&self) -> u64 {
        self.sync_attempts.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn push_request(&self, request: WindowRequest) {
        self.requests
            .lock()
            .expect("window requests poisoned")
            .push(request);
    }

    pub fn take_requests(&self) -> Vec<WindowRequest> {
        std::mem::take(&mut *self.requests.lock().expect("window requests poisoned"))
    }

    pub fn next_serial(&self) -> u64 {
        self.serial.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// 把 popup 叠加层合成到父窗口像素上；基础帧布局非法时返回 `None`。
fn compose_overlays(base: &Frame, overlays: &[PopupOverlay]) -> Option<Vec<u8>> {
    let width = base.meta.width as usize;
    let height = base.meta.height as usize;
    let expected = width.checked_mul(height)?.checked_mul(4)?;
    if width == 0 || height == 0 || base.pixels.len() != expected {
        return None;
    }
    let mut pixels = base.pixels.to_vec();
    for overlay in overlays {
        blend_overlay(&mut pixels, width, height, base.meta.format, overlay);
    }
    Some(pixels)
}

/// 按 popup 的 alpha 做 source-over 合成；超出父窗口的部分裁剪掉。
fn blend_overlay(
    dst: &mut [u8],
    dst_width: usize,
    dst_height: usize,
    dst_format: PixelFormat,
    overlay: &PopupOverlay,
) {
    let src_width = overlay.width as usize;
    let src_height = overlay.height as usize;
    let Some(src_expected) = src_width
        .checked_mul(src_height)
        .and_then(|pixels| pixels.checked_mul(4))
    else {
        return;
    };
    if src_width == 0 || src_height == 0 || overlay.pixels.len() != src_expected {
        return;
    }

    for src_y in 0..src_height {
        let dst_y = overlay.position.1 + src_y as i32;
        if dst_y < 0 || dst_y >= dst_height as i32 {
            continue;
        }
        for src_x in 0..src_width {
            let dst_x = overlay.position.0 + src_x as i32;
            if dst_x < 0 || dst_x >= dst_width as i32 {
                continue;
            }
            let src_index = (src_y * src_width + src_x) * 4;
            let src = &overlay.pixels[src_index..src_index + 4];
            let (red, green, blue, alpha) = channels(src, overlay.format);
            if alpha == 0 {
                continue;
            }
            let dst_index = (dst_y as usize * dst_width + dst_x as usize) * 4;
            let dst_pixel = &mut dst[dst_index..dst_index + 4];
            if alpha == 255 {
                write_channels(dst_pixel, dst_format, red, green, blue, 255);
                continue;
            }
            let (dst_red, dst_green, dst_blue, dst_alpha) = channels(dst_pixel, dst_format);
            let src_alpha = u32::from(alpha);
            let dst_weight = 255 - src_alpha;
            let blend = |src: u8, dst: u8| {
                ((u32::from(src) * src_alpha + u32::from(dst) * dst_weight) / 255) as u8
            };
            let out_alpha = ((src_alpha * 255 + u32::from(dst_alpha) * dst_weight) / 255) as u8;
            write_channels(
                dst_pixel,
                dst_format,
                blend(red, dst_red),
                blend(green, dst_green),
                blend(blue, dst_blue),
                out_alpha,
            );
        }
    }
}

/// 按内存字节序解析为 (R, G, B, A)；X 格式视为不透明。
fn channels(pixel: &[u8], format: PixelFormat) -> (u8, u8, u8, u8) {
    match format {
        PixelFormat::Xrgb8888 => (pixel[2], pixel[1], pixel[0], 255),
        PixelFormat::Argb8888 => (pixel[2], pixel[1], pixel[0], pixel[3]),
        PixelFormat::Xbgr8888 => (pixel[0], pixel[1], pixel[2], 255),
        PixelFormat::Abgr8888 => (pixel[0], pixel[1], pixel[2], pixel[3]),
    }
}

fn write_channels(pixel: &mut [u8], format: PixelFormat, red: u8, green: u8, blue: u8, alpha: u8) {
    let bytes = match format {
        PixelFormat::Xrgb8888 => [blue, green, red, 255],
        PixelFormat::Argb8888 => [blue, green, red, alpha],
        PixelFormat::Xbgr8888 => [red, green, blue, 255],
        PixelFormat::Abgr8888 => [red, green, blue, alpha],
    };
    pixel.copy_from_slice(&bytes);
}

/// 单个 app 的可变状态。
#[derive(Debug)]
pub struct AppState {
    pub id: AppId,
    /// 该 app 属于哪个 client 会话；`None` 为 legacy/全局 app。
    pub owner: Option<SessionId>,
    /// 用于把动态配置送回该 app 所属的 compositor 线程。
    pub cmd_tx: Option<calloop::channel::Sender<CompositorCmd>>,
    pub meta: Mutex<AppMeta>,
    pub config: Mutex<AppConfig>,
    pub latest: ArcSwapOption<Frame>,
    pub app_to_server: AtomicU64,
    pub server_to_app: AtomicU64,
    pub windows: Mutex<BTreeMap<WindowId, Arc<WindowState>>>,
    /// 最近一次 pointer 在 app 某个窗口内的位置（root 可见区域坐标）。
    last_pointer: Mutex<Option<(WindowId, f32, f32)>>,
}

impl AppState {
    fn new(
        id: AppId,
        config: AppConfig,
        owner: Option<SessionId>,
        cmd_tx: Option<calloop::channel::Sender<CompositorCmd>>,
    ) -> Self {
        Self {
            id,
            owner,
            cmd_tx,
            meta: Mutex::new(AppMeta::default()),
            config: Mutex::new(config),
            latest: ArcSwapOption::empty(),
            app_to_server: AtomicU64::new(0),
            server_to_app: AtomicU64::new(0),
            windows: Mutex::new(BTreeMap::new()),
            last_pointer: Mutex::new(None),
        }
    }

    pub fn set_last_pointer(&self, window: WindowId, x: f32, y: f32) {
        *self.last_pointer.lock().expect("last pointer poisoned") = Some((window, x, y));
    }

    pub fn last_pointer(&self) -> Option<(WindowId, f32, f32)> {
        *self.last_pointer.lock().expect("last pointer poisoned")
    }

    pub fn add_window(&self, id: WindowId) -> Arc<WindowState> {
        self.add_window_with(id, None, (0, 0), WindowKind::Toplevel, None)
    }

    /// 添加窗口；popup 需要父窗口、相对坐标与尺寸。
    pub fn add_window_with(
        &self,
        id: WindowId,
        parent: Option<WindowId>,
        position: (i32, i32),
        kind: WindowKind,
        config: Option<AppConfig>,
    ) -> Arc<WindowState> {
        let config = config.unwrap_or_else(|| *self.config.lock().expect("app config poisoned"));
        let window = Arc::new(WindowState::new(
            id, self.id, config, parent, position, kind,
        ));
        self.windows
            .lock()
            .expect("windows poisoned")
            .insert(id, window.clone());
        window
    }

    pub fn window(&self, id: WindowId) -> Option<Arc<WindowState>> {
        self.windows
            .lock()
            .expect("windows poisoned")
            .get(&id)
            .cloned()
    }

    pub fn windows(&self) -> Vec<Arc<WindowState>> {
        self.windows
            .lock()
            .expect("windows poisoned")
            .values()
            .cloned()
            .collect()
    }

    pub fn remove_window(&self, id: WindowId) {
        self.windows.lock().expect("windows poisoned").remove(&id);
    }
}

/// 单个 TCP 会话的字节计数。
#[derive(Debug, Default)]
pub struct SessionTrafficCounters {
    pub client_to_server: AtomicU64,
    pub server_to_client: AtomicU64,
    /// client 上报的本 session TCP RTT（微秒）。
    pub latency_us: AtomicU64,
}

impl SessionTrafficCounters {
    pub fn add_client_to_server(&self, bytes: u64) {
        self.client_to_server.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn add_server_to_client(&self, bytes: u64) {
        self.server_to_client.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn set_latency(&self, rtt_us: u64) {
        self.latency_us.store(rtt_us, Ordering::Relaxed);
    }
}

/// 所有 app 的注册表，同时承载 TCP 侧的变更通知。
pub struct AppRegistry {
    apps: RwLock<BTreeMap<AppId, Arc<AppState>>>,
    next_app: AtomicU64,
    next_window: AtomicU64,
    epoch: watch::Sender<u64>,
    pub traffic: Arc<TrafficCounters>,
    sessions: Mutex<BTreeMap<SessionId, Arc<SessionTrafficCounters>>>,
    /// 每个 session 的显式输出配置与传输属性。
    session_output: Mutex<BTreeMap<SessionId, SessionOutput>>,
    /// server 命令行的显式输出配置（覆盖默认策略上限）。
    server_output: Mutex<ServerOutput>,
    video_codec: Mutex<FrameCodec>,
    video_encoder: Mutex<BackendChoice>,
    /// P3 零拷贝状态：0 未探测，1 启用，2 禁用。
    zero_copy: AtomicU8,
    trace_stream: Mutex<Option<TraceStreamHandle>>,
    /// server 环境快照；握手后发给 client 显示在 HUD。
    server_env: Mutex<Option<ServerEnv>>,
    /// 当前 selection 内容（全 app 共享）。
    clipboard: Mutex<Option<ClipboardContent>>,
    /// 剪贴板版本号；每次内容变化递增，用于去重/后续 client 同步。
    clipboard_serial: AtomicU64,
}

impl AppRegistry {
    pub fn new() -> Self {
        let (epoch, _) = watch::channel(0);
        Self {
            apps: RwLock::new(BTreeMap::new()),
            next_app: AtomicU64::new(1),
            next_window: AtomicU64::new(1),
            epoch,
            traffic: Arc::new(TrafficCounters::default()),
            sessions: Mutex::new(BTreeMap::new()),
            session_output: Mutex::new(BTreeMap::new()),
            server_output: Mutex::new(ServerOutput::default()),
            video_codec: Mutex::new(FrameCodec::Raw),
            video_encoder: Mutex::new(BackendChoice::OpenH264),
            zero_copy: AtomicU8::new(0),
            trace_stream: Mutex::new(None),
            server_env: Mutex::new(None),
            clipboard: Mutex::new(None),
            clipboard_serial: AtomicU64::new(0),
        }
    }

    /// 记录新的 selection 内容，返回新的版本号。
    pub fn set_clipboard_content(
        &self,
        owner: Option<AppId>,
        mime: String,
        data: Vec<u8>,
    ) -> u64 {
        *self.clipboard.lock().expect("clipboard poisoned") = Some(ClipboardContent {
            mime,
            data,
            owner,
        });
        self.clipboard_serial.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 清空 selection（app 主动 `set_selection(null)`）。
    pub fn clear_clipboard(&self) -> u64 {
        *self.clipboard.lock().expect("clipboard poisoned") = None;
        self.clipboard_serial.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn clipboard_content(&self) -> Option<ClipboardContent> {
        self.clipboard.lock().expect("clipboard poisoned").clone()
    }

    pub fn clipboard_serial(&self) -> u64 {
        self.clipboard_serial.load(Ordering::SeqCst)
    }

    /// 剪贴板变化后唤醒各 app 的 compositor 线程刷新 selection。
    ///
    /// 同一 compositor 线程可能承载多个 app（多个连接共享一个 calloop
    /// sender），接收侧会按版本号去重。
    pub fn notify_clipboard_changed(&self) {
        let senders: Vec<calloop::channel::Sender<CompositorCmd>> = self
            .apps
            .read()
            .expect("apps poisoned")
            .values()
            .filter_map(|app| app.cmd_tx.clone())
            .collect();
        for sender in senders {
            let _ = sender.send(CompositorCmd::ClipboardChanged);
        }
        // 同时唤醒 TCP writer，把新 selection 同步给 client。
        self.bump();
    }

    /// 记录 server 环境；握手时发给 client。
    pub fn set_server_env(&self, env: ServerEnv) {
        *self.server_env.lock().expect("server env poisoned") = Some(env);
    }

    pub fn server_env(&self) -> Option<ServerEnv> {
        self.server_env.lock().expect("server env poisoned").clone()
    }

    /// 是否把 dmabuf 直接交给 VA-API VPP 编码（首次调用探测并缓存）。
    ///
    /// 条件：显式设置 `LITWAY_DMABUF_VA=1`（实验开关）、H.264 传输、
    /// 解析后的后端是 VA-API、驱动支持 VideoProc。
    ///
    /// 默认关闭：iHD 对 GPU 本地 dmabuf 的 RGB 通道解释与 Mesa/EGL
    /// 不一致（XR24 被按 R,G,B 读，R/B 互换），颜色会错；EGL 转换
    /// 路径解决前不默认启用。
    pub fn zero_copy(&self) -> bool {
        match self.zero_copy.load(Ordering::Acquire) {
            1 => true,
            2 => false,
            _ => {
                let choice = self.video_encoder();
                let resolved = if choice == BackendChoice::Auto {
                    litway_video::auto_backend()
                } else {
                    choice
                };
                // 实验开关：默认关闭，需显式设置 LITWAY_DMABUF_VA=1。
                // 环境变量由运维/测试显式设置，不是攻击面。
                let experimental = std::env::var_os("LITWAY_DMABUF_VA").is_some();
                let enabled = experimental
                    && self.video_codec() == FrameCodec::H264
                    && resolved == BackendChoice::Vaapi
                    && litway_video::dmabuf_available();
                tracing::info!(enabled, experimental, "dmabuf zero-copy");
                self.zero_copy
                    .store(if enabled { 1 } else { 2 }, Ordering::Release);
                enabled
            }
        }
    }

    /// 运行时关闭零拷贝：编码器不支持 dmabuf 或回退到软编时调用。
    pub fn disable_zero_copy(&self) {
        if self.zero_copy.swap(2, Ordering::AcqRel) != 2 {
            tracing::warn!("dmabuf zero-copy disabled at runtime");
        }
    }

    /// 全局唯一的 app id；多个 per-client compositor 共用。
    pub fn alloc_app_id(&self) -> AppId {
        self.next_app.fetch_add(1, Ordering::SeqCst)
    }

    pub fn alloc_window_id(&self) -> WindowId {
        self.next_window.fetch_add(1, Ordering::SeqCst)
    }

    pub fn set_video_codec(&self, codec: FrameCodec) {
        *self.video_codec.lock().expect("video codec poisoned") = codec;
    }

    pub fn video_codec(&self) -> FrameCodec {
        *self.video_codec.lock().expect("video codec poisoned")
    }

    pub fn set_trace_stream(&self, handle: TraceStreamHandle) {
        *self.trace_stream.lock().expect("trace stream poisoned") = Some(handle);
    }

    pub fn trace_stream(&self) -> Option<TraceStreamHandle> {
        self.trace_stream
            .lock()
            .expect("trace stream poisoned")
            .clone()
    }

    pub fn set_video_encoder(&self, choice: BackendChoice) {
        *self.video_encoder.lock().expect("video encoder poisoned") = choice;
    }

    pub fn video_encoder(&self) -> BackendChoice {
        *self.video_encoder.lock().expect("video encoder poisoned")
    }

    /// 硬件编码器运行失败后切到 OpenH264；后续新窗口/重建都走软件。
    pub fn fallback_video_encoder(&self) {
        let mut choice = self.video_encoder.lock().expect("video encoder poisoned");
        if *choice != BackendChoice::OpenH264 {
            tracing::warn!(
                from = ?*choice,
                "hardware video encoder failed; switching to OpenH264"
            );
            *choice = BackendChoice::OpenH264;
        }
    }

    /// `auto` 按启动探测结果解析后的编码后端。
    fn resolved_video_backend(&self) -> BackendChoice {
        let choice = self.video_encoder();
        if choice == BackendChoice::Auto {
            litway_video::auto_backend()
        } else {
            choice
        }
    }

    /// 是否走软件编码（H.264 + OpenH264）。无 GPU 时 auto 会落到这里。
    pub fn software_video(&self) -> bool {
        self.video_codec() == FrameCodec::H264
            && self.resolved_video_backend() == BackendChoice::OpenH264
    }

    /// 编码输出尺寸。
    ///
    /// 软编只保留 4K 安全上限兜底；1080p30 的下采样策略已经前移到 APP
    /// 输出（`resolve_app_output`），显式配置可以真正得到更高的编码尺寸。
    pub fn video_output_dimensions(&self, width: u32, height: u32) -> (u32, u32) {
        if self.software_video() {
            fit_dimensions(width, height, DEFAULT_OUTPUT_MAX.0, DEFAULT_OUTPUT_MAX.1)
        } else {
            (width, height)
        }
    }

    /// 记录 server 命令行的显式输出配置。
    pub fn set_server_output(&self, output: ServerOutput) {
        *self.server_output.lock().expect("server output poisoned") = output;
    }

    /// 记录某个 session 的显式配置与传输属性。
    pub fn set_session_output(&self, session: SessionId, output: SessionOutput) {
        self.session_output
            .lock()
            .expect("session output poisoned")
            .insert(session, output);
    }

    pub fn remove_session_output(&self, session: SessionId) {
        self.session_output
            .lock()
            .expect("session output poisoned")
            .remove(&session);
    }

    fn session_output(&self, owner: Option<SessionId>) -> SessionOutput {
        owner
            .and_then(|owner| {
                self.session_output
                    .lock()
                    .expect("session output poisoned")
                    .get(&owner)
                    .copied()
            })
            .unwrap_or_default()
    }

    /// 默认策略上限：软编且非本地 socket 为 1080p30，其余 4K60。
    ///
    /// 只约束“client 与 server 都没有显式指定”的字段。
    pub fn default_output_max(&self, owner: Option<SessionId>) -> (u32, u32, u16) {
        let local = self.session_output(owner).local;
        if self.software_video() && !local {
            (
                SOFTWARE_VIDEO_MAX.0,
                SOFTWARE_VIDEO_MAX.1,
                SOFTWARE_VIDEO_FPS,
            )
        } else {
            (
                DEFAULT_OUTPUT_MAX.0,
                DEFAULT_OUTPUT_MAX.1,
                DEFAULT_OUTPUT_MAX_FPS,
            )
        }
    }

    /// 解析 APP 输出配置，优先级：
    /// client 显式 > server 显式 > 默认策略上限。
    ///
    /// `requested` 是 server 的默认配置（CLI 未显式指定时即 4K60）。
    pub fn resolve_app_output(&self, owner: Option<SessionId>, requested: AppConfig) -> AppConfig {
        let session = self.session_output(owner);
        let server = *self.server_output.lock().expect("server output poisoned");

        let mut width = session
            .width
            .or(server.width)
            .unwrap_or(requested.width);
        let mut height = session
            .height
            .or(server.height)
            .unwrap_or(requested.height);
        let mut fps = session.fps.or(server.fps).unwrap_or(requested.fps);

        let width_explicit = session.width.is_some() || server.width.is_some();
        let height_explicit = session.height.is_some() || server.height.is_some();
        let fps_explicit = session.fps.is_some() || server.fps.is_some();
        let (max_w, max_h, max_fps) = self.default_output_max(owner);

        // 尺寸：两项都未显式时等比缩进上限；只有一项未显式时单独夹紧，
        // 避免把显式值一起缩放。
        if !width_explicit && !height_explicit {
            (width, height) = fit_dimensions(width, height, max_w, max_h);
        } else {
            if !width_explicit {
                width = width.min(max_w);
            }
            if !height_explicit {
                height = height.min(max_h);
            }
        }
        if !fps_explicit {
            fps = fps.min(max_fps);
        }

        AppConfig {
            width: width.max(1),
            height: height.max(1),
            fps: fps.max(1),
        }
    }

    /// 服务端自己发起的 resize（最大化/全屏）按默认策略上限收紧。
    pub fn cap_resize(
        &self,
        owner: Option<SessionId>,
        width: u32,
        height: u32,
        fps: u16,
    ) -> (u32, u32, u16) {
        let (max_w, max_h, max_fps) = self.default_output_max(owner);
        let (width, height) = fit_dimensions(width, height, max_w, max_h);
        (width, height, fps.min(max_fps))
    }

    /// 为窗口创建编码器；尺寸/fps 来自窗口当前配置。
    pub fn new_video_encoder(
        &self,
        width: u32,
        height: u32,
        fps: u16,
    ) -> Option<Box<dyn VideoEncoder>> {
        // 软编按缩放后的尺寸选码率；硬件路径尺寸不变。
        let (out_width, out_height) = self.video_output_dimensions(width, height);
        let mut config = EncoderConfig::new(
            width,
            height,
            fps,
            bitrate_for(out_width, out_height),
            self.video_encoder(),
        );
        if self.software_video() {
            // 1080p 策略已经作用在 APP 输出上；编码器只保留 4K 兜底，
            // 显式配置高于 1080p 时不再被静默降采样。
            config = config.with_max_dimensions(DEFAULT_OUTPUT_MAX);
        }
        let encoder = new_encoder(config);
        if let Some(encoder) = &encoder {
            tracing::info!(
                backend = %encoder.backend(),
                width,
                height,
                out_width,
                out_height,
                fps,
                "video encoder created"
            );
        }
        encoder
    }

    pub fn traffic_snapshot(&self) -> litway_protocol::Traffic {
        self.traffic.snapshot()
    }

    pub fn traffic_latest(&self) -> Option<litway_protocol::Traffic> {
        self.traffic.latest()
    }

    pub fn session_traffic(&self, session: SessionId) -> Arc<SessionTrafficCounters> {
        self.sessions
            .lock()
            .expect("session traffic poisoned")
            .entry(session)
            .or_default()
            .clone()
    }

    pub fn remove_session_traffic(&self, session: SessionId) {
        self.sessions
            .lock()
            .expect("session traffic poisoned")
            .remove(&session);
    }

    /// 把某个 client session 下所有 APP/窗口的 fps 上限设为 `fps`。
    /// `owner=None` 表示所有 APP（legacy/global compositor）。
    /// 把某个 client session 下所有 APP/窗口的 fps 设为 `fps`。
    ///
    /// 这是 client 的显式配置（`--fps`），优先级最高，不再套用默认上限。
    pub fn set_session_fps(&self, owner: Option<SessionId>, fps: u16) -> usize {
        let mut updated = 0;
        for app in self.list() {
            if owner.is_some() && app.owner != owner {
                continue;
            }
            app.config.lock().expect("app config poisoned").fps = fps;
            for window in app.windows() {
                window.config.lock().expect("window config poisoned").fps = fps;
            }
            updated += 1;
        }
        updated
    }

    /// 标记 app 列表/元信息/配置/帧发生变化。
    pub fn bump(&self) {
        self.epoch
            .send_modify(|value| *value = value.wrapping_add(1));
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.epoch.subscribe()
    }

    pub fn add(&self, id: AppId, config: AppConfig) -> Arc<AppState> {
        self.add_owned(id, config, None, None)
    }

    pub fn add_owned(
        &self,
        id: AppId,
        config: AppConfig,
        owner: Option<SessionId>,
        cmd_tx: Option<calloop::channel::Sender<CompositorCmd>>,
    ) -> Arc<AppState> {
        // 按 client 显式 > server 显式 > 默认策略上限解析 APP 输出。
        let config = self.resolve_app_output(owner, config);
        let state = Arc::new(AppState::new(id, config, owner, cmd_tx));
        self.apps
            .write()
            .expect("app registry poisoned")
            .insert(id, state.clone());
        self.bump();
        state
    }

    pub fn remove(&self, id: AppId) -> Option<Arc<AppState>> {
        let removed = self
            .apps
            .write()
            .expect("app registry poisoned")
            .remove(&id);
        if removed.is_some() {
            self.bump();
        }
        removed
    }

    pub fn get(&self, id: AppId) -> Option<Arc<AppState>> {
        self.apps
            .read()
            .expect("app registry poisoned")
            .get(&id)
            .cloned()
    }

    pub fn list(&self) -> Vec<Arc<AppState>> {
        self.apps
            .read()
            .expect("app registry poisoned")
            .values()
            .cloned()
            .collect()
    }

    pub fn find_window(&self, window: WindowId) -> Option<(Arc<AppState>, Arc<WindowState>)> {
        // 直接在 registry 读锁下遍历，避免 `list()` 把所有 app clone 成 Vec；
        // 只 clone 命中的那个 app。
        let apps = self.apps.read().expect("app registry poisoned");
        for app in apps.values() {
            if let Some(window_state) = app.window(window) {
                return Some((app.clone(), window_state));
            }
        }
        None
    }

    /// 生成按 session/app/window 聚合的累计指标；速度字段由 writer 填。
    pub fn metrics_snapshot(&self) -> Metrics {
        let mut sessions: BTreeMap<u64, SessionMetrics> = BTreeMap::new();
        for (session, stats) in self
            .sessions
            .lock()
            .expect("session traffic poisoned")
            .iter()
        {
            sessions.entry(*session).or_default().session = *session;
            let item = sessions.get_mut(session).expect("session metrics inserted");
            item.client_to_server = stats.client_to_server.load(Ordering::Relaxed);
            item.server_to_client = stats.server_to_client.load(Ordering::Relaxed);
            item.latency_us = stats.latency_us.load(Ordering::Relaxed);
        }

        let mut apps = Vec::new();
        for app in self.list() {
            let meta = app.meta.lock().expect("app meta poisoned").clone();
            let app_to_server = app.app_to_server.load(Ordering::Relaxed);
            let server_to_app = app.server_to_app.load(Ordering::Relaxed);
            let mut app_metrics = AppMetrics {
                app: app.id,
                owner: app.owner,
                app_id: meta.app_id,
                title: meta.title,
                app_to_server,
                server_to_app,
                ..AppMetrics::default()
            };
            let session_id = app.owner.unwrap_or(0);
            let session = sessions.entry(session_id).or_default();
            session.session = session_id;
            session.apps = session.apps.saturating_add(1);
            session.app_to_server = session.app_to_server.saturating_add(app_to_server);
            session.server_to_app = session.server_to_app.saturating_add(server_to_app);

            for window in app.windows() {
                let config = *window.config.lock().expect("window config poisoned");
                let latest = window.latest.load_full();
                let last_serial = latest.as_ref().map(|frame| frame.meta.serial).unwrap_or(0);
                let frames_published = window.metrics.frames_published.load(Ordering::Relaxed);
                let frame_bytes = window.metrics.frame_bytes.load(Ordering::Relaxed);
                let coalesced = window.metrics.coalesced.load(Ordering::Relaxed);
                app_metrics.frames_published = app_metrics
                    .frames_published
                    .saturating_add(frames_published);
                app_metrics.frame_bytes = app_metrics.frame_bytes.saturating_add(frame_bytes);
                app_metrics.coalesced = app_metrics.coalesced.saturating_add(coalesced);
                session.windows = session.windows.saturating_add(1);
                session.frames_published =
                    session.frames_published.saturating_add(frames_published);
                session.frame_bytes = session.frame_bytes.saturating_add(frame_bytes);
                session.coalesced = session.coalesced.saturating_add(coalesced);
                let (prepare_avg, submit_avg) = window.metrics.encode_averages();
                let frames_encoded = window.metrics.frames_encoded.load(Ordering::Relaxed);
                let encode_busy_us = window.metrics.encode_busy_us.load(Ordering::Relaxed);
                app_metrics.windows.push(WindowMetrics {
                    window: window.id,
                    app: app.id,
                    width: latest
                        .as_ref()
                        .map(|frame| frame.meta.width)
                        .unwrap_or(config.width),
                    height: latest
                        .as_ref()
                        .map(|frame| frame.meta.height)
                        .unwrap_or(config.height),
                    fps: config.fps,
                    last_serial,
                    frames_published,
                    frame_bytes,
                    coalesced,
                    publish_to_write_us: window.metrics.publish_to_write_us.load(Ordering::Relaxed),
                    encode_prepare_us_avg: prepare_avg,
                    encode_submit_us_avg: submit_avg,
                    frames_encoded,
                    encode_busy_us,
                    ..WindowMetrics::default()
                });
            }
            apps.push(app_metrics);
        }

        Metrics {
            sessions: sessions.into_values().collect(),
            apps,
        }
    }

    pub fn remove_owner(&self, owner: SessionId) {
        self.apps
            .write()
            .expect("app registry poisoned")
            .retain(|_, app| app.owner != Some(owner));
        self.bump();
    }

    pub fn ids(&self) -> Vec<AppId> {
        self.apps
            .read()
            .expect("app registry poisoned")
            .keys()
            .copied()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.apps.read().expect("app registry poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Default for AppRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auxiliary_candidate_requires_min_size_1x1() {
        let registry = AppRegistry::new();
        let app = registry.add(1, AppConfig::default());
        let window = app.add_window(1);
        // 没设过 min size（0,0）的普通窗口不能被当成辅助窗口。
        assert!(!window.is_auxiliary_candidate());
        window.set_min_size(1, 1);
        assert!(window.is_auxiliary_candidate());
        *window.title.lock().expect("title") = Some("标题".into());
        assert!(!window.is_auxiliary_candidate());
    }

    #[test]
    fn clipboard_content_and_serial() {
        let registry = AppRegistry::new();
        assert!(registry.clipboard_content().is_none());
        assert_eq!(registry.clipboard_serial(), 0);

        let serial = registry.set_clipboard_content(
            Some(1),
            "text/plain;charset=utf-8".to_string(),
            "hello".as_bytes().to_vec(),
        );
        assert_eq!(serial, 1);
        let content = registry.clipboard_content().expect("clipboard content");
        assert_eq!(content.mime, "text/plain;charset=utf-8");
        assert_eq!(content.data, b"hello");
        assert_eq!(content.owner, Some(1));

        // 清空后版本号继续递增。
        assert_eq!(registry.clear_clipboard(), 2);
        assert!(registry.clipboard_content().is_none());
        assert_eq!(registry.clipboard_serial(), 2);
    }

    #[test]
    fn software_video_caps_output_dimensions() {
        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::H264);
        registry.set_video_encoder(BackendChoice::OpenH264);
        assert!(registry.software_video());
        // 软编只保留 4K 兜底：1080p 限制已前移到 APP 输出，显式配置
        // 高于 1080p 时编码尺寸不再被静默降采样。
        assert_eq!(
            registry.video_output_dimensions(3840, 2160),
            (3840, 2160)
        );
        assert_eq!(registry.video_output_dimensions(1280, 720), (1280, 720));
        assert_eq!(
            registry.video_output_dimensions(7680, 4320),
            DEFAULT_OUTPUT_MAX
        );

        // 硬件编码不缩放。
        registry.set_video_encoder(BackendChoice::Vaapi);
        assert!(!registry.software_video());
        assert_eq!(registry.video_output_dimensions(3840, 2160), (3840, 2160));
    }

    #[test]
    fn raw_codec_is_not_treated_as_software_video() {
        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::Raw);
        registry.set_video_encoder(BackendChoice::OpenH264);
        assert!(!registry.software_video());
        assert_eq!(registry.video_output_dimensions(3840, 2160), (3840, 2160));
    }

    /// 软编时 APP 输出直接限制为 1080p30；新建 APP 与 session fps 都生效。
    /// 优先级：client 显式 > server 显式 > 默认策略上限。
    #[test]
    fn output_priority_client_then_server_then_policy() {
        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::H264);
        registry.set_video_encoder(BackendChoice::OpenH264);
        assert!(registry.software_video());
        let requested = AppConfig {
            width: 3840,
            height: 2160,
            fps: 60,
        };

        // 默认策略：软编 + 非本地 socket → 1080p30。
        registry.set_session_output(
            1,
            SessionOutput {
                local: false,
                ..Default::default()
            },
        );
        assert_eq!(
            registry.resolve_app_output(Some(1), requested),
            AppConfig {
                width: 1920,
                height: 1080,
                fps: 30,
            }
        );
        // 软编 + 本地 socket → 默认 4K60。
        registry.set_session_output(
            2,
            SessionOutput {
                local: true,
                ..Default::default()
            },
        );
        assert_eq!(registry.resolve_app_output(Some(2), requested), requested);
        // 未知/legacy owner 按非本地处理。
        assert_eq!(
            registry.resolve_app_output(None, requested),
            AppConfig {
                width: 1920,
                height: 1080,
                fps: 30,
            }
        );

        // client 显式优先于默认策略（软编非本地也保留 4K60）。
        registry.set_session_output(
            3,
            SessionOutput {
                local: false,
                width: Some(3840),
                height: Some(2160),
                fps: Some(60),
            },
        );
        assert_eq!(registry.resolve_app_output(Some(3), requested), requested);

        // server 显式优先于默认策略。
        registry.set_server_output(ServerOutput {
            width: Some(2560),
            height: Some(1440),
            fps: Some(50),
        });
        assert_eq!(
            registry.resolve_app_output(Some(1), requested),
            AppConfig {
                width: 2560,
                height: 1440,
                fps: 50,
            }
        );
        registry.set_server_output(ServerOutput::default());

        // APP 创建时按同一优先级解析。
        let app = registry.add_owned(10, requested, Some(1), None);
        assert_eq!(
            *app.config.lock().expect("app config poisoned"),
            AppConfig {
                width: 1920,
                height: 1080,
                fps: 30,
            }
        );

        // client --fps 是显式配置，不套默认上限。
        assert_eq!(registry.set_session_fps(Some(1), 45), 1);
        assert_eq!(app.config.lock().expect("app config poisoned").fps, 45);

        // 最大化/全屏 resize 由 server 触发，按默认策略收紧。
        assert_eq!(
            registry.cap_resize(Some(1), 3840, 2160, 60),
            (1920, 1080, 30)
        );
        assert_eq!(
            registry.cap_resize(Some(2), 3840, 2160, 60),
            (3840, 2160, 60)
        );

        // 非软编（硬件/raw）默认上限 4K60。
        registry.set_video_encoder(BackendChoice::Vaapi);
        assert_eq!(registry.resolve_app_output(Some(1), requested), requested);
        registry.set_video_codec(FrameCodec::Raw);
        assert_eq!(registry.resolve_app_output(Some(1), requested), requested);
    }

    #[test]
    fn set_session_fps_only_updates_owned_apps() {
        let registry = AppRegistry::new();
        let owned = registry.add_owned(
            1,
            AppConfig {
                width: 10,
                height: 10,
                fps: 30,
            },
            Some(7),
            None,
        );
        let other = registry.add_owned(
            2,
            AppConfig {
                width: 10,
                height: 10,
                fps: 30,
            },
            Some(8),
            None,
        );
        assert_eq!(registry.set_session_fps(Some(7), 10), 1);
        assert_eq!(owned.config.lock().expect("config").fps, 10);
        assert_eq!(other.config.lock().expect("config").fps, 30);
    }

    #[test]
    fn metrics_snapshot_includes_session_latency() {
        let registry = AppRegistry::new();
        registry.session_traffic(7).set_latency(1234);
        let metrics = registry.metrics_snapshot();
        let session = metrics
            .sessions
            .iter()
            .find(|session| session.session == 7)
            .expect("session metrics");
        assert_eq!(session.latency_us, 1234);
    }

    #[test]
    fn server_env_roundtrips() {
        let registry = AppRegistry::new();
        assert_eq!(registry.server_env(), None);
        let env = ServerEnv {
            gpu: true,
            gpu_name: Some("Intel".into()),
            video_backend: "vaapi".into(),
            audio: true,
        };
        registry.set_server_env(env.clone());
        assert_eq!(registry.server_env(), Some(env));
    }

    #[test]
    fn encode_frame_time_uses_recent_samples() {
        let metrics = WindowMetricsCounters::default();
        assert_eq!(metrics.encode_frame_time(), None);
        metrics.record_encode_timing(2_000, 3_000);
        assert_eq!(
            metrics.encode_frame_time(),
            Some(std::time::Duration::from_micros(5_000))
        );
    }

    fn frame_meta(width: u32, height: u32, format: PixelFormat, serial: u64) -> FrameMeta {
        FrameMeta {
            app: 1,
            window: 9,
            serial,
            width,
            height,
            format,
            transform: 0,
            scale: 1,
            pixel_len: width * height * 4,
            codec: FrameCodec::Raw,
        }
    }

    #[test]
    fn popup_overlay_composites_and_restores() {
        let registry = AppRegistry::new();
        let app = registry.add(
            1,
            AppConfig {
                width: 2,
                height: 2,
                fps: 60,
            },
        );
        let window = app.add_window(9);
        let base = vec![10u8, 20, 30, 255].repeat(4);
        let base_serial = window.next_serial();
        window.publish_frame(Arc::new(Frame::cpu(
            frame_meta(2, 2, PixelFormat::Xrgb8888, base_serial),
            base.clone().into(),
        )));
        assert_eq!(
            window.latest.load_full().expect("base").meta.serial,
            base_serial
        );

        // 1x1 不透明红色叠加到 (1,0)。
        window.set_popup_overlay(
            100,
            PopupOverlay {
                position: (1, 0),
                width: 1,
                height: 1,
                format: PixelFormat::Argb8888,
                pixels: Arc::from(vec![0u8, 0, 255, 255]),
            },
        );
        let composited = window.latest.load_full().expect("composited");
        assert_eq!(composited.meta.serial, 2);
        assert_eq!(&composited.pixels[4..8], &[0, 0, 255, 255]);
        // 未覆盖区域保持基础帧。
        assert_eq!(&composited.pixels[0..4], &base[0..4]);

        // 移除 popup 后恢复到基础帧，但 serial 继续前进以触发重发。
        assert!(window.remove_popup_overlay(100));
        let restored = window.latest.load_full().expect("restored");
        assert_eq!(restored.meta.serial, 3);
        assert_eq!(&restored.pixels[..], &base[..]);
    }

    #[test]
    fn popup_overlay_blends_alpha_and_clips() {
        let registry = AppRegistry::new();
        let app = registry.add(
            1,
            AppConfig {
                width: 4,
                height: 4,
                fps: 60,
            },
        );
        let window = app.add_window(9);
        let base = vec![0u8, 0, 0, 255].repeat(16);
        window.publish_frame(Arc::new(Frame::cpu(
            frame_meta(4, 4, PixelFormat::Xrgb8888, 1),
            base.into(),
        )));

        // 2x2 红色（alpha=128）放在右下角，只应覆盖 (3,3)。
        window.set_popup_overlay(
            100,
            PopupOverlay {
                position: (3, 3),
                width: 2,
                height: 2,
                format: PixelFormat::Argb8888,
                pixels: Arc::from(vec![0u8, 0, 255, 128].repeat(4)),
            },
        );
        let composited = window.latest.load_full().expect("composited");
        let pixel = &composited.pixels[(3 * 4 + 3) * 4..(3 * 4 + 4) * 4];
        assert_eq!(&pixel[0..2], &[0, 0]);
        assert_eq!(pixel[2], 128);
        // 裁剪区域之外的像素保持原样。
        assert_eq!(
            &composited.pixels[(2 * 4 + 3) * 4..(2 * 4 + 4) * 4],
            &[0, 0, 0, 255]
        );
    }

    #[test]
    fn size_constraints_clamp_window_config() {
        let registry = AppRegistry::new();
        let app = registry.add(1, AppConfig::default());
        let window = app.add_window(9);
        assert_eq!(window.clamp_size(100, 100), (100, 100));

        window.set_min_size(640, 480);
        window.set_max_size(1920, 1080);
        assert_eq!(window.clamp_size(100, 100), (640, 480));
        assert_eq!(window.clamp_size(3000, 2000), (1920, 1080));
        assert_eq!(window.clamp_size(800, 600), (800, 600));

        // max 为 0 表示该方向无上限。
        window.set_max_size(0, 0);
        assert_eq!(window.clamp_size(3000, 2000), (3000, 2000));

        window.set_toplevel_parent(Some(7));
        assert_eq!(window.toplevel_parent(), Some(7));

        window.set_frame_origin((12, 34));
        assert_eq!(window.frame_origin(), (12, 34));

        assert_eq!(window.cursor_shape(), CursorShape::Default);
        assert!(!window.set_cursor_shape(CursorShape::Default));
        assert!(window.set_cursor_shape(CursorShape::Pointer));
        assert_eq!(window.cursor_shape(), CursorShape::Pointer);
    }

    #[test]
    fn subsurface_overlay_composites_and_restores() {
        let registry = AppRegistry::new();
        let app = registry.add(
            1,
            AppConfig {
                width: 2,
                height: 2,
                fps: 60,
            },
        );
        let window = app.add_window(9);
        let base = vec![0u8, 0, 0, 255].repeat(4);
        let base_serial = window.next_serial();
        window.publish_frame(Arc::new(Frame::cpu(
            frame_meta(2, 2, PixelFormat::Xrgb8888, base_serial),
            base.clone().into(),
        )));

        window.set_subsurface_overlay(
            200,
            PopupOverlay {
                position: (0, 1),
                width: 1,
                height: 1,
                format: PixelFormat::Argb8888,
                pixels: Arc::from(vec![0u8, 255, 0, 255]),
            },
        );
        let composited = window.latest.load_full().expect("composited");
        assert_eq!(&composited.pixels[8..12], &[0, 255, 0, 255]);
        assert_eq!(&composited.pixels[0..4], &base[0..4]);

        assert!(window.remove_subsurface_overlay(200));
        let restored = window.latest.load_full().expect("restored");
        assert_eq!(&restored.pixels[..], &base[..]);
    }

    #[test]
    fn metrics_snapshot_includes_encode_averages() {
        let registry = AppRegistry::new();
        let app = registry.add(
            1,
            AppConfig {
                width: 10,
                height: 10,
                fps: 30,
            },
        );
        let window = app.add_window(9);
        window.metrics.record_encode_timing(1_000, 2_000);
        window.metrics.record_encode_timing(3_000, 4_000);
        let metrics = registry.metrics_snapshot();
        let window = metrics
            .apps
            .iter()
            .flat_map(|app| app.windows.iter())
            .find(|window| window.window == 9)
            .expect("window metrics");
        assert_eq!(window.encode_prepare_us_avg, 2_000);
        assert_eq!(window.encode_submit_us_avg, 3_000);
    }

    /// 新 APP 默认初始输出为 1280x720@60；默认值不是上限，显式 1080p 仍允许。
    #[test]
    fn default_initial_output_is_1280x720() {
        let config = default_app_config();
        assert_eq!((config.width, config.height, config.fps), (1280, 720, 60));
        assert_eq!(DEFAULT_OUTPUT, (1280, 720));

        let registry = AppRegistry::new();
        registry.set_session_output(
            1,
            SessionOutput {
                local: false,
                width: Some(1920),
                height: Some(1080),
                fps: Some(60),
            },
        );
        assert_eq!(
            registry.resolve_app_output(Some(1), config),
            AppConfig {
                width: 1920,
                height: 1080,
                fps: 60,
            }
        );
    }
}
