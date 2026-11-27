//! 每个 app 的共享状态。
//!
//! Wayland 线程写、TCP task 读；这里只放可廉价克隆的句柄，像素数据在 `Arc` 后面。

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use arc_swap::ArcSwapOption;
use tokio::sync::watch;
use wayland_server::Resource as _;

use crate::compositor::CompositorCmd;
use crate::traffic::TrafficCounters;
use litway_protocol::{
    AppId, AppMetrics, FrameCodec, FrameMeta, Metrics, ServerEnv, SessionMetrics, WindowId,
    WindowMetrics,
};
use litway_trace::TraceStreamHandle;
use litway_video::{
    BackendChoice, EncoderConfig, VideoEncoder, bitrate_for, fit_dimensions, new_encoder,
};

/// server 内部 client 标识；每个 TCP 连接一个。
pub type SessionId = u64;

/// 软件编码（OpenH264）的输出分辨率上限。
///
/// 无 GPU 时 `auto` 会解析到 OpenH264；超过上限的窗口先由 server 等比
/// 缩小编码，client 再按窗口尺寸放大显示，避免软编直接吃 4K 像素。
pub const SOFTWARE_VIDEO_MAX: (u32, u32) = (1920, 1080);

// 兼容旧调用点：共享类型已经下沉到 protocol，但 server 内部与测试仍可从
// registry 引用。
pub use litway_protocol::{AppConfig, AppMeta};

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
    pub pixels: Arc<[u8]>,
    /// P3：dmabuf 直连；非空时 pixels 为空。
    pub dmabuf: Option<Arc<litway_video::DmaBufFrame>>,
    /// 编码完成后由 net 取走并 drop，触发 `wl_buffer.release`。
    release: Mutex<Option<Arc<FrameRelease>>>,
}

impl Frame {
    /// CPU 像素帧（wl_shm 或 dmabuf 读回）。
    pub fn cpu(meta: FrameMeta, pixels: Arc<[u8]>) -> Self {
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
            pixels: Arc::from([]),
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
    fn new(id: WindowId, app: AppId, config: AppConfig) -> Self {
        Self {
            id,
            app,
            title: Mutex::new(None),
            config: Mutex::new(config),
            latest: ArcSwapOption::empty(),
            metrics: WindowMetricsCounters::default(),
            requested: Mutex::new(WindowSyncState::default()),
            confirmed: Mutex::new(None),
            sync_attempts: AtomicU64::new(0),
            serial: AtomicU64::new(0),
            requests: Mutex::new(Vec::new()),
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
    pub serial: AtomicU64,
    pub app_to_server: AtomicU64,
    pub server_to_app: AtomicU64,
    pub windows: Mutex<BTreeMap<WindowId, Arc<WindowState>>>,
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
            serial: AtomicU64::new(0),
            app_to_server: AtomicU64::new(0),
            server_to_app: AtomicU64::new(0),
            windows: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn next_serial(&self) -> u64 {
        self.serial.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn add_window(&self, id: WindowId) -> Arc<WindowState> {
        let config = *self.config.lock().expect("app config poisoned");
        let window = Arc::new(WindowState::new(id, self.id, config));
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
    video_codec: Mutex<FrameCodec>,
    video_encoder: Mutex<BackendChoice>,
    /// P3 零拷贝状态：0 未探测，1 启用，2 禁用。
    zero_copy: AtomicU8,
    trace_stream: Mutex<Option<TraceStreamHandle>>,
    /// server 环境快照；握手后发给 client 显示在 HUD。
    server_env: Mutex<Option<ServerEnv>>,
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
            video_codec: Mutex::new(FrameCodec::Raw),
            video_encoder: Mutex::new(BackendChoice::OpenH264),
            zero_copy: AtomicU8::new(0),
            trace_stream: Mutex::new(None),
            server_env: Mutex::new(None),
        }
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

    /// 编码输出尺寸：软编限制在 1080p 内，硬件编码保持源尺寸。
    ///
    /// client 的窗口尺寸仍来自原始帧，由 client 负责放大显示。
    pub fn video_output_dimensions(&self, width: u32, height: u32) -> (u32, u32) {
        if self.software_video() {
            fit_dimensions(width, height, SOFTWARE_VIDEO_MAX.0, SOFTWARE_VIDEO_MAX.1)
        } else {
            (width, height)
        }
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
            config = config.with_max_dimensions(SOFTWARE_VIDEO_MAX);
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
        for app in self.list() {
            if let Some(window_state) = app.window(window) {
                return Some((app, window_state));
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
    fn software_video_caps_output_dimensions() {
        let registry = AppRegistry::new();
        registry.set_video_codec(FrameCodec::H264);
        registry.set_video_encoder(BackendChoice::OpenH264);
        assert!(registry.software_video());
        // 超过 1080p 的窗口等比缩小，未超过的保持原尺寸。
        assert_eq!(
            registry.video_output_dimensions(3840, 2160),
            SOFTWARE_VIDEO_MAX
        );
        assert_eq!(registry.video_output_dimensions(1280, 720), (1280, 720));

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
}
