//! Wire protocol shared by `litway-server` and `litway-client`.
//!
//! 私有协议只承载三类消息：
//! - `kind=0`：控制消息（postcard 编码的枚举）
//! - `kind=1`：帧元数据（postcard）后跟裸像素
//! - `kind=2`：stdio 字节流（1 字节 stream + 原始数据）
//!
//! 协议不传输 Wayland 字节，client 也不依赖 Wayland 类型。

pub mod codec;
pub mod opus;

use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Bump on any incompatible wire change.
///
/// v4：新增 `kind=2` stdio 字节流；v5：Launch 增加 PTY/终端尺寸；
/// v6：新增 CloseWindow；v7：Launch 转发 TERM；v8：Traffic 增加速度；
/// v9：移除 system IO 指标；v10：新增 per-session/app/window Metrics。
/// v22：Ping/Pong 携带时钟戳；新增 TraceStart/TraceStop/TraceChunk；
/// v23：WindowMetrics 增加编码阶段耗时；新增 FrameSent；
/// v28：新增 CursorShape（wp_cursor_shape_v1 的标准化光标形状）；
/// v29：新增 IME 状态与 preedit/commit/delete 消息；
/// v33：移除无生产端的 ListApps/Apps、TraceStop、ImeDeleteSurrounding，
/// 以及只写不读的 `ImeState::content_hint/content_purpose`。
pub const PROTOCOL_VERSION: u16 = 33;

/// Stable per-connection application identifier assigned by the server.
pub type AppId = u64;

/// 每个 xdg_toplevel 的稳定窗口标识。
pub type WindowId = u64;

/// 窗口角色：普通 toplevel 或 xdg_popup。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum WindowKind {
    #[default]
    Toplevel,
    Popup,
}

/// Wayland `wp_cursor_shape_v1` 的标准化光标形状。
///
/// 只承载形状名；Windows client 再映射到本地系统光标。自定义位图光标
/// 仍需要 `wl_pointer.set_cursor`，不在本枚举内。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CursorShape {
    #[default]
    Default,
    ContextMenu,
    Help,
    Pointer,
    Progress,
    Wait,
    Cell,
    Crosshair,
    Text,
    VerticalText,
    Alias,
    Copy,
    Move,
    NoDrop,
    NotAllowed,
    Grab,
    Grabbing,
    EResize,
    NResize,
    NeResize,
    NwResize,
    SResize,
    SeResize,
    SwResize,
    WResize,
    EwResize,
    NsResize,
    NeswResize,
    NwseResize,
    ColResize,
    RowResize,
    AllScroll,
    ZoomIn,
    ZoomOut,
}

/// 远端文本输入光标矩形（相对 root 窗口可见区域，物理像素）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImeRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// 远端 APP 当前的文本输入状态。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ImeState {
    pub enabled: bool,
    pub cursor_rect: Option<ImeRect>,
    /// `zwp_text_input_v3.set_surrounding_text`，索引为 UTF-8 字节。
    pub surrounding: Option<String>,
    pub cursor: i32,
    pub anchor: i32,
}

/// 远端 PTY 的终端尺寸（字符行列）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalSize {
    pub rows: u16,
    pub cols: u16,
}

impl TerminalSize {
    /// 常用兜底尺寸。
    pub const DEFAULT: Self = Self { rows: 24, cols: 80 };
}

/// app 的展示元信息。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppMeta {
    /// `xdg_toplevel.set_app_id`。
    pub app_id: Option<String>,
    /// `xdg_toplevel.set_title`。
    pub title: Option<String>,
}

/// server 向 app 建议的分辨率/帧率。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u16,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 60,
        }
    }
}

/// 已发布的帧：紧凑像素，4 字节/像素。
///
/// 用 `Arc<Vec<u8>>` 承载像素：解码/读包得到的 `Vec<u8>` 可以直接交给
/// `Arc::new` 接管，避免 `Vec -> Arc<[u8]>` 的整帧复制。
#[derive(Debug, Clone)]
pub struct Frame {
    pub meta: FrameMeta,
    pub pixels: Arc<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ClientMsg {
    Hello {
        version: u16,
        token: Option<String>,
        /// 是否请求 server 编码本会话的视频/音频；`None` 由 server 按传输
        /// 类型决定（本地 unix socket 不编码，TCP 编码）。
        #[serde(default)]
        encode: Option<bool>,
        /// 本会话的显式输出配置（最高优先级）：宽、高、fps。
        ///
        /// `None` 表示未指定，由 server 的显式配置或默认策略决定。
        #[serde(default)]
        width: Option<u32>,
        #[serde(default)]
        height: Option<u32>,
        #[serde(default)]
        fps: Option<u16>,
    },
    /// 在 server 的 client 沙盒里启动一个 APP。
    ///
    /// `tty` 为 `Some` 时使用 PTY（支持 Ctrl-C/Ctrl-Z、行编辑、窗口尺寸）；
    /// 为 `None` 时使用普通管道，保持重定向/脚本语义。
    Launch {
        command: Vec<String>,
        tty: Option<TerminalSize>,
        /// client 的 TERM；PTY 下用于远程 readline/全屏程序。
        term: Option<String>,
    },
    /// 本地终端窗口变化；server 更新 PTY winsize 并触发 SIGWINCH。
    TerminalResize {
        rows: u16,
        cols: u16,
    },
    /// 鼠标移动（窗口内坐标）。
    PointerMotion {
        window: WindowId,
        x: f32,
        y: f32,
    },
    /// 鼠标按键；button 使用 Linux BTN_* 编号（左键 0x110）。
    PointerButton {
        window: WindowId,
        x: f32,
        y: f32,
        button: u32,
        pressed: bool,
    },
    /// 键盘事件；keycode 使用 Linux evdev keycode。
    KeyEvent {
        window: WindowId,
        keycode: u32,
        pressed: bool,
        modifiers: u32,
    },
    /// 滚轮：axis 0=垂直，1=水平；value 为 Wayland axis 值。
    PointerAxis {
        window: WindowId,
        axis: u8,
        value: f32,
    },
    /// 本地 IME 组词中的预编辑文本；索引为 UTF-8 字节。
    ImePreedit {
        window: WindowId,
        text: String,
        cursor_begin: i32,
        cursor_end: i32,
    },
    /// 本地 IME 最终上屏文本。
    ImeCommit { window: WindowId, text: String },
    /// client 本地系统剪贴板变化（当前只同步文本）。
    ClipboardSet { mime: String, data: Vec<u8> },
    /// Suggest a size/fps for an app. The app may ignore it.
    Configure {
        app: AppId,
        width: u32,
        height: u32,
        fps: u16,
    },
    /// 调整单个窗口的尺寸/fps。
    ConfigureWindow {
        window: WindowId,
        width: u32,
        height: u32,
        fps: u16,
    },
    /// client 窗口被用户 resize，通知 server。
    WindowResize {
        window: WindowId,
        width: u32,
        height: u32,
    },
    /// client 测得的本 session TCP 往返延迟（微秒），用于 per-session 统计。
    SessionLatency {
        session: u64,
        rtt_us: u64,
    },
    /// 本 client session 的帧率上限；由 client 决定，server 按 session 应用。
    SessionFps {
        fps: u16,
    },
    /// 用户在本机 client 窗口上发起的窗口动作（标题栏最大化/全屏/最小化）。
    ///
    /// 与 `WindowState` 不同：这是用户意图，server 会把它写成 APP 的
    /// requested 状态并 configure APP，而不是当作 client 的瞬时状态回退。
    WindowAction {
        window: WindowId,
        maximized: bool,
        fullscreen: bool,
        minimized: bool,
    },
    /// 用户关闭 client 窗口，请求 server 向 APP 发送 xdg_toplevel.close。
    CloseWindow {
        window: WindowId,
    },
    /// client 本地窗口的实际状态回报，用于和 APP/server 侧同步。
    WindowState {
        window: WindowId,
        maximized: bool,
        fullscreen: bool,
        minimized: bool,
    },
    /// 请求 server 立即回一份流量快照。
    GetTraffic,
    /// 开启/关闭 APP 音频推流；client 有本地播放器时才开启。
    /// opus=false 时 server 发送 raw PCM（client 没有 Opus 解码器）。
    SetAudio {
        enabled: bool,
        opus: bool,
    },
    Ping {
        nonce: u64,
        /// client 发送时的 UNIX epoch 纳秒。
        client_ns: u64,
    },
    /// client 请求把 server 全进程 trace 流到本连接。
    TraceStart {
        /// server 端 trace 时间原点（server 时钟的 UNIX epoch ns），
        /// 由 client 的 trace base + clock offset 计算。
        server_base_ns: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMsg {
    Welcome {
        version: u16,
    },
    /// server 的环境快照，握手后紧跟着 Welcome 发送。
    ServerEnv {
        env: ServerEnv,
    },
    /// server 音频静音门控状态切换：`active=false` 时暂停发送音频，
    /// client 应输出静音且不要把空档当成 underrun。
    AudioActive {
        active: bool,
    },
    /// Launch 已被 server 接受并 spawn；session 当前为 0（会话隔离后续接入）。
    LaunchAccepted {
        session: u64,
    },
    /// client 启动的（直接）进程已退出。
    LaunchExited {
        session: u64,
        code: Option<i32>,
    },
    AppOpened {
        app: AppId,
    },
    AppMeta {
        app: AppId,
        app_id: Option<String>,
        title: Option<String>,
    },
    AppConfig {
        app: AppId,
        width: u32,
        height: u32,
        fps: u16,
    },
    AppClosed {
        app: AppId,
    },
    WindowOpened {
        window: WindowId,
        app: AppId,
        title: Option<String>,
        width: u32,
        height: u32,
        /// popup 的父窗口；toplevel 为 None。
        parent: Option<WindowId>,
        /// popup 相对父窗口左上角的坐标；toplevel 为 0。
        x: i32,
        y: i32,
        kind: WindowKind,
    },
    /// 当前 pointer focus 上生效的光标形状。
    CursorShape {
        window: WindowId,
        shape: CursorShape,
    },
    /// 当前窗口的文本输入状态。
    ImeState {
        window: WindowId,
        state: ImeState,
    },
    /// 远端剪贴板内容（当前只同步文本）。
    ClipboardData { mime: String, data: Vec<u8> },
    /// 远端剪贴板 selection 被清空。
    ClipboardCleared,
    WindowMeta {
        window: WindowId,
        title: Option<String>,
    },
    WindowResized {
        window: WindowId,
        width: u32,
        height: u32,
    },
    /// server 应用了窗口配置。
    WindowConfig {
        window: WindowId,
        width: u32,
        height: u32,
        fps: u16,
    },
    WindowClosed {
        window: WindowId,
    },
    /// APP 通过 xdg_toplevel.set_minimized 请求最小化。
    WindowMinimize {
        window: WindowId,
    },
    /// APP 请求最大化/还原。
    WindowMaximize {
        window: WindowId,
        maximized: bool,
    },
    /// APP 通过 xdg_toplevel.set_fullscreen/unset_fullscreen 请求真全屏。
    WindowFullscreen {
        window: WindowId,
        fullscreen: bool,
    },
    /// server 的窗口状态快照（新窗口/重连/校验）；client 应用后回报实际状态。
    WindowState {
        window: WindowId,
        maximized: bool,
        fullscreen: bool,
    },
    /// APP 请求移动窗口（拖动自身标题栏/菜单栏）。
    WindowMove {
        window: WindowId,
    },
    /// 三类双向流量快照；server 每秒推送一次，也可由 GetTraffic 触发。
    Traffic {
        traffic: Traffic,
    },
    /// 按 session/app/window 拆分的帧与流量指标。
    Metrics {
        metrics: Metrics,
    },
    Error {
        code: ErrorCode,
        message: String,
    },
    Pong {
        nonce: u64,
        /// 原样返回 client 的发送时间。
        client_ns: u64,
        /// server 收到 Ping 的时间（server 时钟 UNIX epoch ns）。
        server_recv_ns: u64,
        /// server 发出 Pong 的时间（server 时钟 UNIX epoch ns）。
        server_send_ns: u64,
    },
    /// server 全进程 trace 的一段原始 Perfetto Trace 消息，client 直接
    /// 追加到本地 `.pftrace` 文件。
    TraceChunk {
        data: Vec<u8>,
    },
    /// 一帧视频写完 TCP 的 server 时间，client 用来计算网络耗时。
    FrameSent {
        window: u64,
        serial: u64,
        server_ns: u64,
    },
}

/// 以 B/KiB/MiB/GiB/TiB 自适应格式化字节数。
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.2} {}", UNITS[unit])
}

/// 以自适应单位格式化速度（bytes/s）。
pub fn format_rate(bytes_per_sec: u64) -> String {
    format!("{}/s", format_bytes(bytes_per_sec))
}

/// 以 µs/ms/s 自适应格式化延迟。
pub fn format_latency(micros: u64) -> String {
    if micros < 1_000 {
        format!("{micros} µs")
    } else if micros < 1_000_000 {
        format!("{:.2} ms", micros as f64 / 1_000.0)
    } else {
        format!("{:.2} s", micros as f64 / 1_000_000.0)
    }
}

/// 按 session / app / window 拆分的指标快照。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metrics {
    pub sessions: Vec<SessionMetrics>,
    pub apps: Vec<AppMetrics>,
}

/// 单个 server 会话（TCP 连接）的聚合指标。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMetrics {
    pub session: u64,
    pub apps: u32,
    pub windows: u32,
    pub app_to_server: u64,
    pub server_to_app: u64,
    pub client_to_server: u64,
    pub server_to_client: u64,
    pub frames_published: u64,
    pub frame_bytes: u64,
    pub coalesced: u64,
    pub app_to_server_bps: u64,
    pub server_to_app_bps: u64,
    pub client_to_server_bps: u64,
    pub server_to_client_bps: u64,
    pub frame_bytes_bps: u64,
    /// 采样窗口内的实际发布 fps × 1000。
    pub fps_milli: u32,
    /// client 上报的本 session TCP RTT（微秒）；0 表示尚未上报。
    pub latency_us: u64,
}

/// 单个 APP 的指标。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppMetrics {
    pub app: AppId,
    pub owner: Option<u64>,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub app_to_server: u64,
    pub server_to_app: u64,
    pub frames_published: u64,
    pub frame_bytes: u64,
    pub coalesced: u64,
    pub app_to_server_bps: u64,
    pub server_to_app_bps: u64,
    pub frame_bytes_bps: u64,
    pub fps_milli: u32,
    pub windows: Vec<WindowMetrics>,
}

/// 单个窗口的指标。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowMetrics {
    pub window: WindowId,
    pub app: AppId,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub last_serial: u64,
    pub frames_published: u64,
    pub frame_bytes: u64,
    pub coalesced: u64,
    pub frame_bytes_bps: u64,
    pub fps_milli: u32,
    /// 最近一帧从 publish 到写出 TCP 的耗时。
    pub publish_to_write_us: u64,
    /// 2 秒窗口内 server CPU 像素转换平均耗时（微秒）。
    pub encode_prepare_us_avg: u64,
    /// 2 秒窗口内 server GPU 上传/编码平均耗时（微秒）。
    pub encode_submit_us_avg: u64,
    /// 累计 server 已输出（编码完成或 raw 写出）的帧数，用于计算输出速率。
    pub frames_encoded: u64,
    /// 累计编码线程忙碌时间（prepare + submit，微秒）。
    pub encode_busy_us: u64,
    /// 最近 2 秒 server 编码输出 fps（milli）。raw 路径也计入。
    pub encoded_fps_milli: u32,
    /// 最近 2 秒编码线程忙碌比例（per mille，可超过 1000）。
    pub encode_busy_pm: u32,
    /// client 已接收的帧数。
    pub client_received: u64,
    /// client 已创建 RenderImage 的帧数。
    pub client_rendered: u64,
    /// client 检测到的 serial 跳号数量。
    pub client_dropped: u64,
    /// client 最近一帧 receive → RenderImage 的耗时。
    pub client_render_us: u64,
}

/// 流量统计，单位字节。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Traffic {
    /// A2S：app → server（Wayland socket 收到的字节）。
    pub app_to_server: u64,
    /// S2A：server → app（Wayland socket 发出的字节）。
    pub server_to_app: u64,
    /// C2S：client → server（私有协议 TCP 收到的字节）。
    pub client_to_server: u64,
    /// S2C：server → client（私有协议 TCP 发出的字节）。
    pub server_to_client: u64,
    /// 最近一个采样窗口内的 A2S 速度（bytes/s）。
    pub app_to_server_bps: u64,
    /// 最近一个采样窗口内的 S2A 速度（bytes/s）。
    pub server_to_app_bps: u64,
    /// 最近一个采样窗口内的 C2S 速度（bytes/s）。
    pub client_to_server_bps: u64,
    /// 最近一个采样窗口内的 S2C 速度（bytes/s）。
    pub server_to_client_bps: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSummary {
    pub app: AppId,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    /// 该 app 当前的窗口数；>1 时用 `list --windows` 查看具体窗口 id。
    pub window_count: u32,
    pub has_frame: bool,
    pub last_serial: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum ErrorCode {
    BadVersion = 1,
    Unauthorized = 2,
    BadMessage = 3,
    AppNotFound = 4,
    Internal = 5,
}

/// server 进程的软硬件环境快照；握手后发给 client 显示在 HUD。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerEnv {
    /// 是否有可访问的 GPU 设备（决定 APP 渲染和编码后端）。
    pub gpu: bool,
    /// GPU 厂商描述（Intel/AMD/NVIDIA/Other）；无 GPU 时 None。
    pub gpu_name: Option<String>,
    /// 解析后的视频编码后端：vaapi / vulkan / openh264。
    pub video_backend: String,
    /// 是否具备音频采集条件（采集程序 + 音频 socket）。
    pub audio: bool,
}

/// 音频负载格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum AudioCodec {
    /// 交错 s16le PCM。
    #[default]
    Raw = 0,
    /// Opus 包。
    Opus = 1,
}

/// 帧负载格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum FrameCodec {
    /// 原始像素，由 `format` 描述。
    #[default]
    Raw = 0,
    /// H.264 Annex B 字节流；`width`/`height` 为编码尺寸。
    H264 = 1,
}

/// Supported `wl_shm` formats (32-bit, little-endian hosts only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum PixelFormat {
    Xrgb8888 = 0,
    Argb8888 = 1,
    Xbgr8888 = 2,
    Abgr8888 = 3,
}

impl PixelFormat {
    /// Bytes per pixel. All supported formats are 4 bytes.
    pub const fn bytes_per_pixel(self) -> usize {
        4
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameMeta {
    pub app: AppId,
    /// 所属窗口；0 表示旧版 per-app frame（兼容测试）。
    pub window: WindowId,
    /// Monotonic per window; gaps mean intermediate frames were superseded.
    pub serial: u64,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    /// `wl_output.transform`; demo assumes 0.
    pub transform: u8,
    /// `wl_surface` buffer scale; demo assumes 1.
    pub scale: u8,
    /// Raw 帧必须等于 `width * height * 4`；H264 为编码字节数。
    pub pixel_len: u32,
    /// 像素格式或编码格式。
    pub codec: FrameCodec,
}

/// 控制命令的目标：按 app_id 字符串或按窗口 id。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CtlTarget {
    App(String),
    Window(WindowId),
}

/// 单个窗口的控制摘要（`list --windows` 输出）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowSummary {
    pub window: WindowId,
    pub app: AppId,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub width: u32,
    pub height: u32,
    pub fps: u16,
    pub serial: u64,
    pub kind: WindowKind,
}

/// client 本地控制 socket 的请求。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum CtlReq {
    /// 列出 app；`windows` 为 true 时同时返回窗口摘要。
    List { windows: bool },
    Screenshot {
        target: CtlTarget,
        path: String,
    },
    Configure {
        target: CtlTarget,
        width: u32,
        height: u32,
        fps: u16,
    },
    /// 设置远端窗口的最大化/全屏状态（仅测试/远程控制）。
    SetWindowState {
        window: WindowId,
        maximized: bool,
        fullscreen: bool,
    },
    /// 模拟 client 本地剪贴板变化（仅测试/远程控制）。
    ClipboardSet { mime: String, data: Vec<u8> },
    /// 向某个窗口注入一次鼠标移动（仅测试/远程控制，用于 hover 行为验证）。
    PointerMotion {
        window: WindowId,
        x: f32,
        y: f32,
    },
    /// 向某个窗口注入一次鼠标按键（主要用于测试/远程控制）。
    Pointer {
        window: WindowId,
        x: f32,
        y: f32,
        button: u32,
        pressed: bool,
    },
    /// 向某个窗口注入一次键盘事件。
    Key {
        window: WindowId,
        keycode: u32,
        pressed: bool,
        modifiers: u32,
    },
    /// 测试/远程控制：注入 IME 组词预编辑。
    ImePreedit {
        window: WindowId,
        text: String,
        cursor_begin: i32,
        cursor_end: i32,
    },
    /// 测试/远程控制：注入 IME 上屏文本。
    ImeCommit { window: WindowId, text: String },
    /// 请求关闭某个远端窗口（测试/调试）。
    CloseWindow {
        window: WindowId,
    },
    /// 返回 client 最近一次从 server 收到的流量快照。
    Traffic,
    /// 返回 client 最近一次收到的 per-session/app/window 指标。
    Metrics,
    Shutdown,
}

/// client 本地控制 socket 的响应。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CtlRes {
    List {
        apps: Vec<AppSummary>,
        windows: Vec<WindowSummary>,
    },
    Traffic(Traffic),
    Metrics(Metrics),
    Ok,
    Err(String),
}
