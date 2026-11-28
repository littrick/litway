//! client 侧按 app 保存最新帧。
//!
//! reader 整帧替换 `ArcSwapOption`，截图/控制读取同一份 `Arc`，不会看到半帧。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU16, AtomicU32, AtomicU64, Ordering,
};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use arc_swap::{ArcSwap, ArcSwapOption};

use litway_protocol::{
    AppConfig, AppId, AppMeta, ClientMsg, CursorShape, Frame, ImeState, Metrics, PixelFormat,
    ServerEnv, Traffic, WindowId, WindowKind,
};

use crate::audio::AudioCommand;

#[derive(Debug)]
pub struct AppSlot {
    pub meta: Mutex<AppMeta>,
    pub config: Mutex<AppConfig>,
    pub latest: ArcSwapOption<Frame>,
}

impl AppSlot {
    fn new() -> Self {
        Self {
            meta: Mutex::new(AppMeta::default()),
            config: Mutex::new(AppConfig::default()),
            latest: ArcSwapOption::empty(),
        }
    }
}

/// server 转发的 APP 窗口状态请求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowRequest {
    Minimize,
    Maximize(bool),
    Fullscreen(bool),
    /// server 的状态快照：同时应用最大化/全屏，避免两次请求互相覆盖。
    State {
        maximized: bool,
        fullscreen: bool,
    },
    Move,
}

/// 单个 toplevel 窗口在 client 侧的状态。
/// 已转换好的窗口帧；像素转换在解码/网络线程完成，UI 线程只创建
/// `RenderImage`，避免占用 GPUI 主循环。
#[derive(Debug)]
pub struct PreparedFrame {
    pub serial: u64,
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

impl PreparedFrame {
    pub fn from_frame(frame: &Frame) -> Option<Self> {
        let width = frame.meta.width;
        let height = frame.meta.height;
        let expected = width as usize * height as usize * 4;
        if width == 0 || height == 0 || frame.pixels.len() != expected {
            return None;
        }
        let mut bgra = Vec::with_capacity(expected);
        for pixel in frame.pixels.as_chunks::<4>().0 {
            match frame.meta.format {
                PixelFormat::Xrgb8888 => {
                    bgra.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255])
                }
                PixelFormat::Argb8888 => bgra.extend_from_slice(&pixel[0..4]),
                PixelFormat::Xbgr8888 => {
                    bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], 255])
                }
                PixelFormat::Abgr8888 => {
                    bgra.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]])
                }
            }
        }
        Some(Self {
            serial: frame.meta.serial,
            width,
            height,
            bgra,
        })
    }
}

#[derive(Debug)]
pub struct WindowSlot {
    pub app: AppId,
    pub title: Mutex<Option<String>>,
    pub width: AtomicU32,
    pub height: AtomicU32,
    pub fps: AtomicU16,
    /// popup 的父窗口；toplevel 为 None。
    pub parent: Option<WindowId>,
    /// popup 相对父窗口左上角的坐标。
    pub position: (i32, i32),
    pub kind: WindowKind,
    /// 当前 pointer focus 下 server 下发的光标形状。
    cursor_shape: Mutex<CursorShape>,
    /// 远端 text_input_v3 的文本输入状态。
    ime_state: Mutex<ImeState>,
    pub latest: ArcSwapOption<Frame>,
    /// 最新一帧已转换的 BGRA 像素，等待 UI 线程取走。
    prepared: Mutex<Option<PreparedFrame>>,
    render_times: Mutex<VecDeque<Instant>>,
    /// 从 TCP 收到帧的时间（解码前），用于到达速率。
    arrival_times: Mutex<VecDeque<Instant>>,
    receive_gaps: Mutex<VecDeque<(Instant, u32)>>,
    received: AtomicU64,
    arrived: AtomicU64,
    decode_queue_dropped: AtomicU64,
    prepared_overwritten: AtomicU64,
    rendered: AtomicU64,
    dropped: AtomicU64,
    last_serial: AtomicU64,
    received_at: Mutex<Option<Instant>>,
    render_us: AtomicU64,
    decode_samples: Mutex<VecDeque<(Instant, u64)>>,
    network_samples: Mutex<VecDeque<(Instant, u64)>>,
    /// UI 线程创建 RenderImage + 释放旧图的耗时样本（不含 GPUI 绘制）。
    ui_work_samples: Mutex<VecDeque<(Instant, u64)>>,
    requests: Mutex<Vec<WindowRequest>>,
}

impl WindowSlot {
    fn new(
        app: AppId,
        title: Option<String>,
        width: u32,
        height: u32,
        parent: Option<WindowId>,
        position: (i32, i32),
        kind: WindowKind,
    ) -> Self {
        Self {
            app,
            title: Mutex::new(title),
            width: AtomicU32::new(width),
            height: AtomicU32::new(height),
            fps: AtomicU16::new(0),
            parent,
            position,
            kind,
            cursor_shape: Mutex::new(CursorShape::Default),
            ime_state: Mutex::new(ImeState::default()),
            latest: ArcSwapOption::empty(),
            prepared: Mutex::new(None),
            render_times: Mutex::new(VecDeque::new()),
            arrival_times: Mutex::new(VecDeque::new()),
            receive_gaps: Mutex::new(VecDeque::new()),
            received: AtomicU64::new(0),
            arrived: AtomicU64::new(0),
            decode_queue_dropped: AtomicU64::new(0),
            prepared_overwritten: AtomicU64::new(0),
            rendered: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            last_serial: AtomicU64::new(0),
            received_at: Mutex::new(None),
            render_us: AtomicU64::new(0),
            decode_samples: Mutex::new(VecDeque::new()),
            network_samples: Mutex::new(VecDeque::new()),
            ui_work_samples: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        }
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

    pub fn title(&self) -> Option<String> {
        self.title.lock().expect("window title poisoned").clone()
    }

    pub fn size(&self) -> (u32, u32) {
        (
            self.width.load(Ordering::Relaxed),
            self.height.load(Ordering::Relaxed),
        )
    }

    pub fn fps(&self) -> u16 {
        self.fps.load(Ordering::Relaxed)
    }

    pub fn kind(&self) -> WindowKind {
        self.kind
    }

    pub fn cursor_shape(&self) -> CursorShape {
        *self.cursor_shape.lock().expect("cursor shape poisoned")
    }

    pub fn set_cursor_shape(&self, shape: CursorShape) {
        *self.cursor_shape.lock().expect("cursor shape poisoned") = shape;
    }

    pub fn ime_state(&self) -> ImeState {
        self.ime_state
            .lock()
            .expect("ime state poisoned")
            .clone()
    }

    pub fn set_ime_state(&self, state: ImeState) {
        *self.ime_state.lock().expect("ime state poisoned") = state;
    }

    pub fn parent(&self) -> Option<WindowId> {
        self.parent
    }

    pub fn position(&self) -> (i32, i32) {
        self.position
    }

    pub fn record_received(&self, serial: u64) {
        let previous = self.last_serial.swap(serial, Ordering::Relaxed);
        let gap = if previous > 0 && serial > previous + 1 {
            let gap = (serial - previous - 1).min(u64::from(u32::MAX)) as u32;
            self.dropped.fetch_add(u64::from(gap), Ordering::Relaxed);
            gap
        } else {
            0
        };
        push_gap(&self.receive_gaps, gap);
        self.received.fetch_add(1, Ordering::Relaxed);
        *self.received_at.lock().expect("received_at poisoned") = Some(Instant::now());
    }

    /// 记录一帧从 TCP 到达（解码前）；用于到达速率。
    pub fn record_arrival(&self) {
        self.arrived.fetch_add(1, Ordering::Relaxed);
        push_tick(&self.arrival_times);
    }

    /// 最近 2 秒 TCP 到达帧率（解码前）。
    pub fn arrival_fps(&self) -> f32 {
        tick_fps(&self.arrival_times)
    }

    /// 解码队列满导致的丢弃帧数（累计）。
    pub fn record_decode_queue_drop(&self) {
        self.decode_queue_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn decode_queue_dropped(&self) -> u64 {
        self.decode_queue_dropped.load(Ordering::Relaxed)
    }

    /// 最近 2 秒解码完成帧率。
    pub fn decoded_fps(&self) -> f32 {
        gap_fps(&self.receive_gaps)
    }

    /// 记录 UI 线程 CPU 工作耗时：取帧 + 创建 RenderImage + 释放旧图。
    pub fn record_ui_work(&self, us: u64) {
        push_sample(&self.ui_work_samples, us);
    }

    pub fn ui_work_avg_us(&self) -> u64 {
        sample_average(&self.ui_work_samples)
    }

    /// 最近 2 秒按 serial 跳号估算的丢帧率（百分比）。
    pub fn drop_rate_percent(&self) -> f64 {
        let now = Instant::now();
        let cutoff = now - std::time::Duration::from_secs(2);
        let mut samples = self.receive_gaps.lock().expect("receive gaps poisoned");
        samples.retain(|(at, _)| *at >= cutoff);
        let received = samples.len() as u64;
        let dropped: u64 = samples.iter().map(|(_, gap)| u64::from(*gap)).sum();
        let total = received + dropped;
        if total == 0 {
            0.0
        } else {
            dropped as f64 * 100.0 / total as f64
        }
    }

    pub fn record_rendered(&self) {
        self.rendered.fetch_add(1, Ordering::Relaxed);
        push_tick(&self.render_times);
        if let Some(at) = *self.received_at.lock().expect("received_at poisoned") {
            self.render_us
                .store(at.elapsed().as_micros() as u64, Ordering::Relaxed);
        }
    }

    /// 最近 2 秒该窗口实际创建 RenderImage 的频率。
    pub fn render_fps(&self) -> f32 {
        tick_fps(&self.render_times)
    }

    pub fn store_prepared(&self, prepared: PreparedFrame) {
        let mut slot = self.prepared.lock().expect("prepared frame poisoned");
        if slot.is_some() {
            // UI 还没取走上一帧就被新帧覆盖：UI 侧本地丢帧。
            self.prepared_overwritten.fetch_add(1, Ordering::Relaxed);
        }
        *slot = Some(prepared);
    }

    pub fn prepared_overwritten(&self) -> u64 {
        self.prepared_overwritten.load(Ordering::Relaxed)
    }

    pub fn prepared_serial(&self) -> Option<u64> {
        self.prepared
            .lock()
            .expect("prepared frame poisoned")
            .as_ref()
            .map(|prepared| prepared.serial)
    }

    pub fn take_prepared(&self) -> Option<PreparedFrame> {
        self.prepared
            .lock()
            .expect("prepared frame poisoned")
            .take()
    }

    pub fn record_decode(&self, us: u64) {
        push_sample(&self.decode_samples, us);
    }

    pub fn record_network(&self, us: u64) {
        push_sample(&self.network_samples, us);
    }

    pub fn decode_avg_us(&self) -> u64 {
        sample_average(&self.decode_samples)
    }

    pub fn network_avg_us(&self) -> u64 {
        sample_average(&self.network_samples)
    }

    pub fn client_metrics(&self) -> (u64, u64, u64, u64) {
        (
            self.received.load(Ordering::Relaxed),
            self.rendered.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
            self.render_us.load(Ordering::Relaxed),
        )
    }

    pub fn set_config(&self, width: u32, height: u32, fps: u16) {
        self.width.store(width, Ordering::Relaxed);
        self.height.store(height, Ordering::Relaxed);
        self.fps.store(fps, Ordering::Relaxed);
    }
}

fn push_gap(samples: &Mutex<VecDeque<(Instant, u32)>>, gap: u32) {
    let mut samples = samples.lock().expect("gap queue poisoned");
    let now = Instant::now();
    samples.push_back((now, gap));
    let cutoff = now - std::time::Duration::from_secs(2);
    while samples.front().is_some_and(|(at, _)| *at < cutoff) {
        samples.pop_front();
    }
    while samples.len() > 512 {
        samples.pop_front();
    }
}

fn push_tick(ticks: &Mutex<VecDeque<Instant>>) {
    let mut ticks = ticks.lock().expect("tick queue poisoned");
    let now = Instant::now();
    ticks.push_back(now);
    let cutoff = now - std::time::Duration::from_secs(2);
    while ticks.front().is_some_and(|at| *at < cutoff) {
        ticks.pop_front();
    }
    while ticks.len() > 512 {
        ticks.pop_front();
    }
}

fn tick_fps(ticks: &Mutex<VecDeque<Instant>>) -> f32 {
    let mut ticks = ticks.lock().expect("tick queue poisoned");
    let now = Instant::now();
    let cutoff = now - std::time::Duration::from_secs(2);
    ticks.retain(|at| *at >= cutoff);
    if ticks.len() < 2 {
        return 0.0;
    }
    let span = ticks
        .back()
        .expect("ticks not empty")
        .duration_since(*ticks.front().expect("ticks not empty"))
        .as_secs_f32();
    if span <= 0.0 {
        0.0
    } else {
        (ticks.len() - 1) as f32 / span
    }
}

/// 用 `receive_gaps` 的到达时间戳计算最近 2 秒解码完成帧率。
fn gap_fps(samples: &Mutex<VecDeque<(Instant, u32)>>) -> f32 {
    let mut samples = samples.lock().expect("gap queue poisoned");
    let now = Instant::now();
    let cutoff = now - std::time::Duration::from_secs(2);
    samples.retain(|(at, _)| *at >= cutoff);
    if samples.len() < 2 {
        return 0.0;
    }
    let span = samples
        .back()
        .expect("samples not empty")
        .0
        .duration_since(samples.front().expect("samples not empty").0)
        .as_secs_f32();
    if span <= 0.0 {
        0.0
    } else {
        (samples.len() - 1) as f32 / span
    }
}

fn push_sample(samples: &Mutex<VecDeque<(Instant, u64)>>, value: u64) {
    let mut samples = samples.lock().expect("sample queue poisoned");
    let now = Instant::now();
    samples.push_back((now, value));
    let cutoff = now - std::time::Duration::from_secs(2);
    while samples.front().is_some_and(|(at, _)| *at < cutoff) {
        samples.pop_front();
    }
    while samples.len() > 512 {
        samples.pop_front();
    }
}

fn sample_average(samples: &Mutex<VecDeque<(Instant, u64)>>) -> u64 {
    let now = Instant::now();
    let cutoff = now - std::time::Duration::from_secs(2);
    let mut samples = samples.lock().expect("sample queue poisoned");
    samples.retain(|(at, _)| *at >= cutoff);
    if samples.is_empty() {
        return 0;
    }
    samples.iter().map(|(_, value)| *value).sum::<u64>() / samples.len() as u64
}

/// 所有已知 app/window 的最新帧 + 最近一次流量快照。
#[derive(Debug)]
pub struct ClientState {
    apps: RwLock<BTreeMap<AppId, Arc<AppSlot>>>,
    windows: RwLock<BTreeMap<WindowId, Arc<WindowSlot>>>,
    input_tx: Mutex<Option<tokio::sync::mpsc::Sender<ClientMsg>>>,
    /// 收到的 APP 音频块/静音状态，交给本地播放器。
    audio_tx: Mutex<Option<tokio::sync::mpsc::Sender<AudioCommand>>>,
    /// 本地播放队列满而丢弃的音频块数（诊断用）。
    audio_dropped: AtomicU64,
    /// 已经在本地关闭的窗口；GPUI 重启后不能把这些窗口重新打开。
    closed_windows: Mutex<BTreeSet<WindowId>>,
    /// server 连接已断开的原因；GUI 主循环据此退出。
    connection_error: Mutex<Option<String>>,
    launch_exited: AtomicBool,
    launch_code: AtomicI32,
    /// Launch 进程退出时刻；用于给“launcher 退出后 GUI 才建窗口”留缓冲。
    launch_exited_at: Mutex<Option<Instant>>,
    launch_notify: tokio::sync::Notify,
    launch_error: Mutex<Option<String>>,
    /// LaunchAccepted 返回的 session id；未 Launch 时为 0。
    session: AtomicU64,
    /// 最近一次发出、尚未收到 Pong 的 nonce、发送时刻和 client 时钟。
    ping: Mutex<Option<(u64, Instant, u64)>>,
    /// 最近一次测得的 TCP 往返时延（µs）。
    rtt_us: AtomicU64,
    /// server_clock - client_clock（ns）；由最小 RTT 的 Pong 估计。
    clock_offset_ns: AtomicI64,
    /// clock sync 样本中的最小网络 RTT（ns）。
    clock_best_rtt_ns: AtomicU64,
    clock_ready: AtomicBool,
    /// 是否已经向 server 发送 TraceStart。
    trace_started: AtomicBool,
    /// client 指定的 session 帧率上限；0 表示沿用 server 默认。
    fps_cap: AtomicU16,
    /// server 握手时下发的环境快照（GPU/编码后端/音频能力）。
    server_env: Mutex<Option<ServerEnv>>,
    traffic: ArcSwap<Traffic>,
    traffic_epoch: AtomicU64,
    metrics: ArcSwap<Metrics>,
    ui_ticks: Mutex<VecDeque<Instant>>,
    change: tokio::sync::Notify,
    process_path: Mutex<Option<String>>,
}

impl Default for ClientState {
    fn default() -> Self {
        Self {
            apps: RwLock::new(BTreeMap::new()),
            windows: RwLock::new(BTreeMap::new()),
            input_tx: Mutex::new(None),
            audio_tx: Mutex::new(None),
            audio_dropped: AtomicU64::new(0),
            closed_windows: Mutex::new(BTreeSet::new()),
            connection_error: Mutex::new(None),
            launch_exited: AtomicBool::new(false),
            launch_code: AtomicI32::new(0),
            launch_exited_at: Mutex::new(None),
            launch_notify: tokio::sync::Notify::new(),
            launch_error: Mutex::new(None),
            session: AtomicU64::new(0),
            ping: Mutex::new(None),
            rtt_us: AtomicU64::new(0),
            clock_offset_ns: AtomicI64::new(0),
            clock_best_rtt_ns: AtomicU64::new(u64::MAX),
            clock_ready: AtomicBool::new(false),
            trace_started: AtomicBool::new(false),
            fps_cap: AtomicU16::new(0),
            server_env: Mutex::new(None),
            traffic: ArcSwap::from_pointee(Traffic::default()),
            traffic_epoch: AtomicU64::new(0),
            metrics: ArcSwap::from_pointee(Metrics::default()),
            ui_ticks: Mutex::new(VecDeque::new()),
            change: tokio::sync::Notify::new(),
            process_path: Mutex::new(None),
        }
    }
}

impl ClientState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn open_window(
        &self,
        window: WindowId,
        app: AppId,
        title: Option<String>,
        width: u32,
        height: u32,
    ) -> Arc<WindowSlot> {
        self.open_window_ext(
            window,
            app,
            title,
            width,
            height,
            None,
            (0, 0),
            WindowKind::Toplevel,
        )
    }

    /// 带 popup 元数据的窗口创建入口。
    #[allow(clippy::too_many_arguments)]
    pub fn open_window_ext(
        &self,
        window: WindowId,
        app: AppId,
        title: Option<String>,
        width: u32,
        height: u32,
        parent: Option<WindowId>,
        position: (i32, i32),
        kind: WindowKind,
    ) -> Arc<WindowSlot> {
        let mut windows = self.windows.write().expect("client state poisoned");
        if let Some(slot) = windows.get(&window) {
            *slot.title.lock().expect("window title poisoned") = title;
            slot.width.store(width, Ordering::Relaxed);
            slot.height.store(height, Ordering::Relaxed);
            return slot.clone();
        }
        let slot = Arc::new(WindowSlot::new(
            app, title, width, height, parent, position, kind,
        ));
        windows.insert(window, slot.clone());
        slot
    }

    pub fn window(&self, window: WindowId) -> Option<Arc<WindowSlot>> {
        self.windows
            .read()
            .expect("client state poisoned")
            .get(&window)
            .cloned()
    }

    pub fn windows(&self) -> Vec<(WindowId, Arc<WindowSlot>)> {
        self.windows
            .read()
            .expect("client state poisoned")
            .iter()
            .map(|(id, slot)| (*id, slot.clone()))
            .collect()
    }

    pub fn remove_window(&self, window: WindowId) -> Option<Arc<WindowSlot>> {
        // 服务端 WindowClosed 之后不能再把 closed 标记清掉：否则关闭窗口时
        // 已经在途的帧/WindowOpened 会重新 open_window，UI 循环再创建一个
        // 没有后续帧的静态窗口。窗口 ID 在本 session 内单调递增、不复用，
        // 因此保留标记是安全的。
        self.closed_windows
            .lock()
            .expect("closed windows poisoned")
            .insert(window);
        self.windows
            .write()
            .expect("client state poisoned")
            .remove(&window)
    }

    pub fn mark_window_closed(&self, window: WindowId) {
        self.closed_windows
            .lock()
            .expect("closed windows poisoned")
            .insert(window);
    }

    pub fn is_window_closed(&self, window: WindowId) -> bool {
        self.closed_windows
            .lock()
            .expect("closed windows poisoned")
            .contains(&window)
    }

    /// 是否还有未关闭的窗口。Launch 进程退出后，只要还有窗口就继续会话。
    pub fn has_open_windows(&self) -> bool {
        let ids: Vec<WindowId> = self
            .windows
            .read()
            .expect("client state poisoned")
            .keys()
            .copied()
            .collect();
        let closed = self.closed_windows.lock().expect("closed windows poisoned");
        ids.iter().any(|id| !closed.contains(id))
    }

    pub fn remove_app_windows(&self, app: AppId) {
        let removed: Vec<WindowId> = self
            .windows
            .read()
            .expect("client state poisoned")
            .iter()
            .filter_map(|(id, slot)| (slot.app == app).then_some(*id))
            .collect();
        if !removed.is_empty() {
            let mut closed = self.closed_windows.lock().expect("closed windows poisoned");
            closed.extend(removed);
        }
        self.windows
            .write()
            .expect("client state poisoned")
            .retain(|_, slot| slot.app != app);
    }

    pub fn set_input_sender(&self, tx: tokio::sync::mpsc::Sender<ClientMsg>) {
        *self.input_tx.lock().expect("input sender poisoned") = Some(tx);
    }

    pub fn set_audio_sender(&self, tx: tokio::sync::mpsc::Sender<AudioCommand>) {
        *self.audio_tx.lock().expect("audio sender poisoned") = Some(tx);
    }

    /// 非阻塞投递音频块；播放器跟不上时丢弃，保证画面/输入优先。
    pub fn send_audio(&self, data: Vec<u8>) {
        let guard = self.audio_tx.lock().expect("audio sender poisoned");
        if let Some(tx) = guard.as_ref()
            && tx.try_send(AudioCommand::Pcm(data)).is_err()
        {
            let count = self.audio_dropped.fetch_add(1, Ordering::Relaxed) + 1;
            if count == 1 || count.is_multiple_of(100) {
                tracing::warn!(
                    audio_dropped = count,
                    "local audio queue full; chunk dropped"
                );
            }
        }
    }

    /// server 静音门控状态：false 时暂停发送音频，播放器持续输出静音。
    pub fn set_audio_active(&self, active: bool) {
        tracing::debug!(active, "server audio state");
        let guard = self.audio_tx.lock().expect("audio sender poisoned");
        if let Some(tx) = guard.as_ref()
            && tx.try_send(AudioCommand::Active(active)).is_err()
        {
            tracing::debug!(active, "audio state update dropped");
        }
    }

    pub fn send_input(&self, msg: ClientMsg) {
        let guard = self.input_tx.lock().expect("input sender poisoned");
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send(msg);
        }
    }

    pub fn set_connection_closed(&self, reason: String) {
        let mut slot = self
            .connection_error
            .lock()
            .expect("connection error poisoned");
        if slot.is_none() {
            *slot = Some(reason);
        }
    }

    pub fn connection_error(&self) -> Option<String> {
        self.connection_error
            .lock()
            .expect("connection error poisoned")
            .clone()
    }

    pub fn set_launch_exited(&self, code: Option<i32>) {
        self.launch_code
            .store(code.unwrap_or(-1), Ordering::Release);
        *self
            .launch_exited_at
            .lock()
            .expect("launch exited_at poisoned") = Some(Instant::now());
        self.launch_exited.store(true, Ordering::Release);
        self.launch_notify.notify_one();
    }

    /// Launch 退出后是否已过缓冲期。
    ///
    /// `code`、浏览器等 launcher 可能在 GUI 创建窗口前就 exit 0；给窗口
    /// 一点出现时间，避免刚收到 LaunchExited 就退出。
    pub fn launch_exit_grace_elapsed(&self) -> bool {
        self.launch_exited_at
            .lock()
            .expect("launch exited_at poisoned")
            .is_some_and(|at| at.elapsed() >= std::time::Duration::from_secs(2))
    }

    pub fn set_launch_error(&self, error: String) {
        *self.launch_error.lock().expect("launch error poisoned") = Some(error);
        self.launch_notify.notify_one();
    }

    pub fn launch_error(&self) -> Option<String> {
        self.launch_error
            .lock()
            .expect("launch error poisoned")
            .clone()
    }

    pub fn launch_exited(&self) -> bool {
        self.launch_exited.load(Ordering::Acquire)
    }

    pub fn launch_code(&self) -> i32 {
        self.launch_code.load(Ordering::Acquire)
    }

    pub async fn wait_launch_exited(&self) {
        if self.launch_exited() {
            return;
        }
        self.launch_notify.notified().await;
    }

    pub fn set_session(&self, session: u64) {
        self.session.store(session, Ordering::Release);
    }

    pub fn session(&self) -> u64 {
        self.session.load(Ordering::Acquire)
    }

    /// 记录一次 Ping 的 nonce、发送时刻和 client 时钟；新的 Ping 会覆盖
    /// 未完成的旧 Ping。
    pub fn begin_ping(&self, nonce: u64, client_ns: u64) {
        *self.ping.lock().expect("ping poisoned") = Some((nonce, Instant::now(), client_ns));
    }

    /// 收到 Pong 时更新 RTT 和时钟偏移；迟到的旧 nonce 直接忽略。
    ///
    /// 偏移用 4 时间戳的 NTP 公式估计，只接受网络 RTT 更小的样本。
    pub fn note_pong(
        &self,
        nonce: u64,
        client_recv_ns: u64,
        server_recv_ns: u64,
        server_send_ns: u64,
    ) -> Option<i64> {
        let mut guard = self.ping.lock().expect("ping poisoned");
        let (sent, at, client_send_ns) = (*guard)?;
        if sent != nonce {
            return None;
        }
        self.rtt_us
            .store(at.elapsed().as_micros() as u64, Ordering::Relaxed);
        *guard = None;
        drop(guard);

        if client_recv_ns < client_send_ns || server_send_ns < server_recv_ns {
            return None;
        }
        let network_rtt_ns =
            (client_recv_ns - client_send_ns).saturating_sub(server_send_ns - server_recv_ns);
        if network_rtt_ns >= self.clock_best_rtt_ns.load(Ordering::Relaxed) {
            return None;
        }
        let offset = ((i128::from(server_recv_ns) - i128::from(client_send_ns))
            + (i128::from(server_send_ns) - i128::from(client_recv_ns)))
            / 2;
        let offset = i64::try_from(offset).unwrap_or(0);
        self.clock_best_rtt_ns
            .store(network_rtt_ns, Ordering::Relaxed);
        self.clock_offset_ns.store(offset, Ordering::Relaxed);
        self.clock_ready.store(true, Ordering::Release);
        Some(offset)
    }

    pub fn rtt_us(&self) -> u64 {
        self.rtt_us.load(Ordering::Relaxed)
    }

    pub fn clock_offset_ns(&self) -> i64 {
        self.clock_offset_ns.load(Ordering::Relaxed)
    }

    pub fn clock_ready(&self) -> bool {
        self.clock_ready.load(Ordering::Acquire)
    }

    /// 第一次调用返回 true，用于只发一次 TraceStart。
    pub fn take_trace_start(&self) -> bool {
        !self.trace_started.swap(true, Ordering::AcqRel)
    }

    pub fn set_process_path(&self, path: Option<String>) {
        *self.process_path.lock().expect("process path poisoned") = path;
    }

    pub fn process_path(&self) -> Option<String> {
        self.process_path
            .lock()
            .expect("process path poisoned")
            .clone()
    }

    pub fn notify_change(&self) {
        self.change.notify_one();
    }

    pub async fn changed(&self) {
        self.change.notified().await;
    }

    pub fn record_ui_tick(&self) {
        let mut ticks = self.ui_ticks.lock().expect("ui ticks poisoned");
        let now = Instant::now();
        ticks.push_back(now);
        let cutoff = now - std::time::Duration::from_secs(2);
        while ticks.front().is_some_and(|at| *at < cutoff) {
            ticks.pop_front();
        }
        while ticks.len() > 512 {
            ticks.pop_front();
        }
    }

    /// 最近 2 秒 client UI loop 的实际 tick 率。
    pub fn ui_fps(&self) -> f32 {
        let mut ticks = self.ui_ticks.lock().expect("ui ticks poisoned");
        let now = Instant::now();
        let cutoff = now - std::time::Duration::from_secs(2);
        ticks.retain(|at| *at >= cutoff);
        if ticks.len() < 2 {
            return 0.0;
        }
        let span = ticks
            .back()
            .expect("ticks not empty")
            .duration_since(*ticks.front().expect("ticks not empty"))
            .as_secs_f32();
        if span <= 0.0 {
            0.0
        } else {
            (ticks.len() - 1) as f32 / span
        }
    }

    pub fn set_fps_cap(&self, fps: u16) {
        self.fps_cap.store(fps, Ordering::Relaxed);
    }

    pub fn fps_cap(&self) -> u16 {
        self.fps_cap.load(Ordering::Relaxed)
    }

    pub fn set_traffic(&self, traffic: Traffic) {
        self.traffic.store(Arc::new(traffic));
        self.traffic_epoch.fetch_add(1, Ordering::Release);
    }

    pub fn traffic(&self) -> Traffic {
        *self.traffic.load_full()
    }

    pub fn traffic_epoch(&self) -> u64 {
        self.traffic_epoch.load(Ordering::Acquire)
    }

    /// 保存 server 环境快照；HUD 显示 GPU/编码后端/音频能力。
    pub fn set_server_env(&self, env: ServerEnv) {
        *self.server_env.lock().expect("server env poisoned") = Some(env);
    }

    pub fn server_env(&self) -> Option<ServerEnv> {
        self.server_env.lock().expect("server env poisoned").clone()
    }

    pub fn set_metrics(&self, metrics: Metrics) {
        self.metrics.store(Arc::new(metrics));
    }

    pub fn metrics(&self) -> Metrics {
        (**self.metrics.load()).clone()
    }

    /// 返回已有 slot；没有则创建。
    pub fn open(&self, app: AppId) -> Arc<AppSlot> {
        let mut apps = self.apps.write().expect("client state poisoned");
        if let Some(slot) = apps.get(&app) {
            return slot.clone();
        }
        let slot = Arc::new(AppSlot::new());
        apps.insert(app, slot.clone());
        slot
    }

    pub fn get(&self, app: AppId) -> Option<Arc<AppSlot>> {
        self.apps
            .read()
            .expect("client state poisoned")
            .get(&app)
            .cloned()
    }

    pub fn remove(&self, app: AppId) -> Option<Arc<AppSlot>> {
        self.apps
            .write()
            .expect("client state poisoned")
            .remove(&app)
    }

    pub fn list(&self) -> Vec<(AppId, Arc<AppSlot>)> {
        self.apps
            .read()
            .expect("client state poisoned")
            .iter()
            .map(|(id, slot)| (*id, slot.clone()))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.apps.read().expect("client state poisoned").len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_offset_uses_lowest_rtt_sample() {
        let state = ClientState::new();
        state.begin_ping(1, 1_000);
        // 上行 100ns、下行 100ns、server 处理 50ns：偏移为 0。
        assert_eq!(state.note_pong(1, 1_250, 1_100, 1_150), Some(0));
        assert!(state.clock_ready());
        assert_eq!(state.clock_offset_ns(), 0);

        // 更大的网络 RTT 不应覆盖更优样本。
        state.begin_ping(2, 10_000);
        assert_eq!(state.note_pong(2, 10_500, 10_400, 10_450), None);
        assert_eq!(state.clock_offset_ns(), 0);

        // 更小 RTT、server 快 1ms 的样本应被接受。
        state.begin_ping(3, 20_000);
        assert_eq!(state.note_pong(3, 20_100, 21_050, 21_060), Some(1_005));
        assert_eq!(state.clock_offset_ns(), 1_005);
    }

    #[test]
    fn rolling_stage_averages_track_recent_samples() {
        let slot = WindowSlot::new(7, None, 640, 480, None, (0, 0), WindowKind::Toplevel);
        slot.record_decode(1_000);
        slot.record_decode(3_000);
        assert_eq!(slot.decode_avg_us(), 2_000);
        slot.record_network(400);
        slot.record_network(600);
        assert_eq!(slot.network_avg_us(), 500);
        slot.record_rendered();
        std::thread::sleep(std::time::Duration::from_millis(10));
        slot.record_rendered();
        assert!(slot.render_fps() > 0.0);
        for serial in [1, 2, 4, 5] {
            slot.record_received(serial);
        }
        assert!((slot.drop_rate_percent() - 20.0).abs() < 0.01);
    }

    #[test]
    fn rate_chain_counters_are_distinct() {
        let slot = WindowSlot::new(7, None, 640, 480, None, (0, 0), WindowKind::Toplevel);
        slot.record_arrival();
        std::thread::sleep(std::time::Duration::from_millis(10));
        slot.record_arrival();
        assert!(slot.arrival_fps() > 0.0);

        for serial in [1, 2] {
            slot.record_received(serial);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
        for serial in [3, 4] {
            slot.record_received(serial);
        }
        assert!(slot.decoded_fps() > 0.0);

        let prepared = |serial| PreparedFrame {
            serial,
            width: 1,
            height: 1,
            bgra: vec![0; 4],
        };
        slot.store_prepared(prepared(1));
        assert_eq!(slot.prepared_overwritten(), 0);
        slot.store_prepared(prepared(2));
        assert_eq!(slot.prepared_overwritten(), 1);
        assert_eq!(slot.take_prepared().expect("prepared").serial, 2);
        slot.store_prepared(prepared(3));
        assert_eq!(slot.prepared_overwritten(), 1);

        slot.record_decode_queue_drop();
        slot.record_decode_queue_drop();
        assert_eq!(slot.decode_queue_dropped(), 2);

        slot.record_ui_work(1_000);
        slot.record_ui_work(3_000);
        assert_eq!(slot.ui_work_avg_us(), 2_000);
    }

    #[test]
    fn popup_slot_keeps_parent_and_position() {
        let state = ClientState::new();
        let slot =
            state.open_window_ext(9, 1, None, 200, 120, Some(2), (40, 60), WindowKind::Popup);
        assert_eq!(slot.kind(), WindowKind::Popup);
        assert_eq!(slot.parent(), Some(2));
        assert_eq!(slot.position(), (40, 60));
        assert_eq!(slot.size(), (200, 120));
    }

    #[test]
    fn open_windows_track_closed_state() {
        let state = ClientState::new();
        assert!(!state.has_open_windows());
        state.open_window(7, 1, None, 640, 480);
        assert!(state.has_open_windows());
        state.mark_window_closed(7);
        assert!(!state.has_open_windows());
        state.remove_window(7);
        assert!(!state.has_open_windows());

        // server 关闭的窗口也会被标记为 closed。
        state.open_window(8, 1, None, 640, 480);
        state.remove_window(8);
        assert!(!state.has_open_windows());
    }

    #[test]
    fn server_close_keeps_window_closed() {
        let state = ClientState::new();
        state.open_window(7, 1, None, 640, 480);
        state.mark_window_closed(7);
        // 服务端 WindowClosed 只移除 slot，不能清掉 closed 标记。
        state.remove_window(7);
        assert!(state.window(7).is_none());
        assert!(
            state.is_window_closed(7),
            "server WindowClosed must not clear the closed mark"
        );
        // 没有用户关闭、直接由服务端移除的窗口也应标记为关闭。
        state.open_window(8, 1, None, 640, 480);
        state.remove_window(8);
        assert!(state.is_window_closed(8));
    }

    #[test]
    fn app_close_marks_windows_closed() {
        let state = ClientState::new();
        state.open_window(1, 10, None, 640, 480);
        state.open_window(2, 10, None, 640, 480);
        state.open_window(3, 11, None, 640, 480);
        state.remove_app_windows(10);
        assert!(state.is_window_closed(1));
        assert!(state.is_window_closed(2));
        assert!(!state.is_window_closed(3));
        assert!(state.window(1).is_none());
        assert!(state.window(3).is_some());
    }

    #[test]
    fn ui_fps_tracks_recent_ticks() {
        let state = ClientState::new();
        state.record_ui_tick();
        std::thread::sleep(std::time::Duration::from_millis(10));
        state.record_ui_tick();
        assert!(state.ui_fps() > 0.0);
    }
}
