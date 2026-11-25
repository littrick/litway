//! litway 联调用的 GPUI demo APP。
//!
//! 独立运行：只依赖 server 提供的 Wayland socket（`WAYLAND_DISPLAY` +
//! `XDG_RUNTIME_DIR`）和音频 socket（`PULSE_SERVER`），不向 server 读取
//! 任何配置。
//!
//! - **画面**：GPUI 窗口持续重绘；HUD 显示自己的 surface 分辨率和实测
//!   渲染帧率（也就是它交给 litway 合成的分辨率/节奏）。
//! - **声音**：`pacat` 子进程循环播放 440/554/659/880Hz 测试音，HUD 显示
//!   48kHz/s16le/stereo、当前正弦频率、输出音量，并提供播放/暂停和可拖动
//!   的音量条。
//! - **交互**：新建同样的窗口、fork 同样的进程、文字输入框、随机旋转的
//!   二十面体。
//! - **进程**：`pacat` 是子进程；另外每 10 秒 spawn 一个 shell worker 打印
//!   PID 心跳。

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gpui::{
    App, Application, Bounds, ClickEvent, Context, FocusHandle, Hsla, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, PathBuilder, Pixels, Point, Render, ScrollDelta,
    ScrollWheelEvent, TitlebarOptions, Window, WindowBounds, WindowOptions, canvas, div, point,
    prelude::*, px, rgb, size,
};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// 10ms 一块，和 server 的采集块大小一致。
const CHUNK_FRAMES: usize = 480;
/// 滑块 100% 时对应的正弦幅度（留出余量，避免削波）。
const MAX_AMPLITUDE: f64 = 0.6;
/// 音量条范围：-20 dB ~ 0 dB，滑条位置按 dB 线性分布。
const MIN_VOLUME_DB: f32 = -20.0;
const MAX_VOLUME_DB: f32 = 0.0;
const DEFAULT_VOLUME_DB: f32 = -15.0;
/// 音量条在窗口中的几何位置；鼠标事件是窗口坐标，用它换算音量。
const SLIDER_LEFT: f32 = 20.0;
const SLIDER_WIDTH: f32 = 320.0;

/// dB → 正弦幅度；0 dB 对应 MAX_AMPLITUDE，-20 dB 约 0.1 倍。
fn amplitude_from_db(db: f32) -> f64 {
    MAX_AMPLITUDE * 10f64.powf(f64::from(db) / 20.0)
}

/// 滑条 0..=1 位置 → dB。
fn db_from_fraction(fraction: f32) -> f32 {
    MIN_VOLUME_DB + fraction.clamp(0.0, 1.0) * (MAX_VOLUME_DB - MIN_VOLUME_DB)
}

/// dB → 滑条 0..=1 位置。
fn volume_fraction(db: f32) -> f32 {
    ((db - MIN_VOLUME_DB) / (MAX_VOLUME_DB - MIN_VOLUME_DB)).clamp(0.0, 1.0)
}

/// 吸附到 1 dB 挡位；滑条只能得到 -20、-19、…、0 dB。
fn quantize_db(db: f32) -> f32 {
    db.round().clamp(MIN_VOLUME_DB, MAX_VOLUME_DB)
}
/// 每 0.5 秒换一个音符。
const NOTES: [f64; 4] = [440.0, 554.37, 659.25, 880.0];
/// 二十面体顶点使用的黄金比例。
///
/// 不同 clippy 版本对“近似常量”的判定不一致（stable 1.93 还没有
/// `f32::consts::GOLDEN_RATIO`，nightly 1.101 又会报 approx_constant），
/// 这里用字面量并显式允许该 lint，保证新旧工具链都能编译。
#[allow(clippy::approx_constant)]
const RADIO_LABELS: [&str; 3] = ["red", "green", "blue"];
const RADIO_COLORS: [u32; 3] = [0xff5a5f, 0x3ddc97, 0x4d6fff];
const RADIO_IDS: [&str; 3] = ["radio-red", "radio-green", "radio-blue"];
const PHI: f32 = 1.618_034;
const ICOSAHEDRON: [[f32; 3]; 12] = [
    [0.0, 1.0, PHI],
    [0.0, -1.0, PHI],
    [0.0, 1.0, -PHI],
    [0.0, -1.0, -PHI],
    [1.0, PHI, 0.0],
    [-1.0, PHI, 0.0],
    [1.0, -PHI, 0.0],
    [-1.0, -PHI, 0.0],
    [PHI, 0.0, 1.0],
    [-PHI, 0.0, 1.0],
    [PHI, 0.0, -1.0],
    [-PHI, 0.0, -1.0],
];

#[derive(Debug, Clone)]
struct Args {
    width: u32,
    height: u32,
    windows: usize,
    title: String,
    app_id: String,
    /// 兼容旧 gpui_demo 的 --mode（all/blocks/random/multi/input），当前忽略。
    mode: String,
    audio: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            width: 960,
            height: 540,
            windows: 1,
            title: "litway gpui demo".into(),
            app_id: "gpui-demo".into(),
            mode: "all".into(),
            audio: true,
        }
    }
}

fn parse_args() -> Args {
    let mut args = Args::default();
    let mut iter = std::env::args().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--width" => {
                args.width = iter
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(args.width)
            }
            "--height" => {
                args.height = iter
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(args.height)
            }
            "--windows" => {
                args.windows = iter
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(args.windows)
                    .max(1)
            }
            "--title" => args.title = iter.next().unwrap_or(args.title),
            "--app-id" => args.app_id = iter.next().unwrap_or(args.app_id),
            // 旧 gpui_demo 的 --mode；保留参数兼容测试脚本，当前统一用 HUD 布局。
            "--mode" => args.mode = iter.next().unwrap_or(args.mode),
            "--no-audio" => args.audio = false,
            "--help" | "-h" => {
                println!(
                    "usage: gpui_demo [--width N] [--height N] [--windows N] [--title TEXT] \
                     [--app-id ID] [--mode MODE] [--no-audio]"
                );
                std::process::exit(0);
            }
            other => eprintln!("gpui_demo: ignoring unknown argument {other}"),
        }
    }
    args
}

/// 所有窗口共享的 demo 状态；音频线程也读写它。
struct Shared {
    width: u32,
    height: u32,
    app_id: String,
    /// 音量 dB（-20 ~ 0），按 f32 bits 存。
    volume_db: AtomicU32,
    playing: AtomicBool,
    /// 当前正弦频率（Hz）。
    note: AtomicU32,
    /// 下一个新窗口的编号。
    next_window: AtomicU32,
    status: Mutex<String>,
    edges: Vec<(usize, usize)>,
}

impl Shared {
    fn new(width: u32, height: u32, windows: usize, app_id: String) -> Self {
        Self {
            width,
            height,
            app_id,
            volume_db: AtomicU32::new(DEFAULT_VOLUME_DB.to_bits()),
            playing: AtomicBool::new(true),
            note: AtomicU32::new(NOTES[0] as u32),
            next_window: AtomicU32::new(windows as u32),
            status: Mutex::new(format!("started with {windows} window(s)")),
            edges: icosahedron_edges(),
        }
    }

    fn volume_db(&self) -> f32 {
        f32::from_bits(self.volume_db.load(Ordering::Relaxed))
    }

    fn set_status(&self, status: impl Into<String>) {
        *self.status.lock().expect("status poisoned") = status.into();
    }

    fn status(&self) -> String {
        self.status.lock().expect("status poisoned").clone()
    }
}

fn icosahedron_edges() -> Vec<(usize, usize)> {
    let mut edges = Vec::new();
    for (a, p) in ICOSAHEDRON.iter().enumerate() {
        for (b, q) in ICOSAHEDRON.iter().enumerate().skip(a + 1) {
            let distance_squared =
                (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2) + (p[2] - q[2]).powi(2);
            if (distance_squared - 4.0).abs() < 0.01 {
                edges.push((a, b));
            }
        }
    }
    edges
}

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    ensure_vulkan_fallback();

    let args = parse_args();
    tracing::info!(
        width = args.width,
        height = args.height,
        windows = args.windows,
        audio = args.audio,
        app_id = %args.app_id,
        mode = %args.mode,
        pulse_server = ?std::env::var("PULSE_SERVER").ok(),
        wayland_display = ?std::env::var("WAYLAND_DISPLAY").ok(),
        "gpui demo starting"
    );

    let shared = Arc::new(Shared::new(
        args.width,
        args.height,
        args.windows,
        args.app_id.clone(),
    ));
    if args.audio {
        spawn_audio(shared.clone());
    }
    spawn_worker();

    Application::new().run(move |cx: &mut App| {
        for index in 0..args.windows {
            let window_shared = shared.clone();
            let label = format!("window {}/{}", index + 1, args.windows);
            let seed = index as f32 * 1.7 + 0.35;
            let offset = index as f32 * 28.0;
            let bounds = Bounds::new(
                point(px(40.0 + offset), px(40.0 + offset)),
                size(px(args.width as f32), px(args.height as f32)),
            );
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                app_id: Some(args.app_id.clone()),
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("{} #{}", args.title, index + 1).into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            cx.open_window(options, move |window, cx| {
                let view = cx.new(|cx| DemoView::new(window_shared, label, seed, cx));
                let focus = view.read(cx).focus.clone();
                window.focus(&focus);
                view
            })
            .expect("failed to open demo window");
            tracing::info!(window = index + 1, "gpui window created");
        }
        cx.activate(true);
    });
}

/// 没有 DRI 设备时强制走 Lavapipe，WSL/无 GPU 环境也能起 GPUI。
#[cfg(target_os = "linux")]
fn ensure_vulkan_fallback() {
    const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";
    let configured = std::env::var_os("VK_ICD_FILENAMES").is_some_and(|value| !value.is_empty());
    let has_dri = std::path::Path::new("/dev/dri").exists();
    let has_icd = std::path::Path::new(LAVAPIPE_ICD).exists();
    if !configured && !has_dri && has_icd {
        // SAFETY: 在 GPUI 初始化 Vulkan 之前设置，进程仍是单线程启动阶段。
        unsafe { std::env::set_var("VK_ICD_FILENAMES", LAVAPIPE_ICD) };
        tracing::info!("using Lavapipe Vulkan ICD");
    }
}

#[cfg(not(target_os = "linux"))]
fn ensure_vulkan_fallback() {}

/// 启动 `pacat` 子进程，持续写入 48kHz 双声道测试音。
fn spawn_audio(shared: Arc<Shared>) {
    std::thread::Builder::new()
        .name("demo-audio".into())
        .spawn(move || {
            let mut child = match Command::new("pacat")
                .args([
                    "--raw",
                    "--format=s16le",
                    "--rate=48000",
                    "--channels=2",
                    "--latency-msec=20",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
            {
                Ok(child) => child,
                Err(error) => {
                    tracing::warn!(%error, "failed to spawn pacat; audio disabled");
                    return;
                }
            };
            tracing::info!(pid = child.id(), "pacat child process started");
            let Some(mut stdin) = child.stdin.take() else {
                return;
            };
            let started = Instant::now();
            let mut phase = 0.0f64;
            let mut buffer = Vec::with_capacity(CHUNK_FRAMES * CHANNELS * 2);
            loop {
                let note = NOTES[((started.elapsed().as_secs_f64() * 2.0) as usize) % NOTES.len()];
                shared.note.store(note as u32, Ordering::Relaxed);
                let playing = shared.playing.load(Ordering::Relaxed);
                let amplitude = if playing {
                    amplitude_from_db(shared.volume_db())
                } else {
                    0.0
                };
                buffer.clear();
                for _ in 0..CHUNK_FRAMES {
                    let sample = (phase * std::f64::consts::TAU).sin() * amplitude;
                    let value = (sample * i16::MAX as f64) as i16;
                    for _ in 0..CHANNELS {
                        buffer.extend_from_slice(&value.to_le_bytes());
                    }
                    phase = (phase + note / SAMPLE_RATE as f64).fract();
                }
                if stdin.write_all(&buffer).is_err() {
                    tracing::warn!("pacat stdin closed; audio stopped");
                    break;
                }
            }
            let _ = child.wait();
        })
        .expect("failed to spawn audio thread");
}

/// 每 10 秒创建一个新的 shell 子进程，验证 server 对 APP 子进程/stdio 的处理。
fn spawn_worker() {
    std::thread::Builder::new()
        .name("demo-worker".into())
        .spawn(|| {
            loop {
                match Command::new("sh")
                    .arg("-c")
                    .arg("echo \"[gpui_demo] worker process pid=$$ alive\"")
                    .status()
                {
                    Ok(_) => {}
                    Err(error) => {
                        tracing::warn!(%error, "failed to spawn worker process");
                        return;
                    }
                }
                std::thread::sleep(Duration::from_secs(10));
            }
        })
        .expect("failed to spawn worker thread");
}

// ---- GPU 能力（APP 沙盒视角）----

/// demo 进程自身看到的 GPU 环境：设备节点是否可读写，以及 server 注入的
/// VA-API/Vulkan 环境。用于在 HUD 里区分 host / container、硬件 / 软件。
#[derive(Debug, Clone)]
struct GpuView {
    container: bool,
    devices: Vec<GpuNode>,
    vaapi_driver: Option<String>,
    vaapi_path: Option<String>,
    vulkan_icd: Option<String>,
    vulkan_software: bool,
}

#[derive(Debug, Clone)]
struct GpuNode {
    name: String,
    render: bool,
    accessible: bool,
    vendor: Option<&'static str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GpuStatus {
    Available,
    Blocked,
    None,
}

impl GpuView {
    fn detect() -> Self {
        let container =
            Path::new("/.dockerenv").exists() || Path::new("/run/.containerenv").exists();
        let mut devices = Vec::new();

        if let Ok(entries) = fs::read_dir("/dev/dri") {
            let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                let render = name.starts_with("renderD");
                let card = name.strip_prefix("card").is_some_and(|rest| {
                    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
                });
                if render || card {
                    devices.push(gpu_node(name, render, &entry.path()));
                }
            }
        }
        if let Ok(entries) = fs::read_dir("/dev") {
            let mut entries: Vec<_> = entries.filter_map(Result::ok).collect();
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name == "nvidiactl"
                    || name == "nvidia-modeset"
                    || name == "nvidia-uvm"
                    || name.strip_prefix("nvidia").is_some_and(|rest| {
                        !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit())
                    })
                {
                    devices.push(gpu_node(name, false, &entry.path()));
                }
            }
        }

        let vulkan_icd = std::env::var("VK_DRIVER_FILES")
            .ok()
            .filter(|value| !value.is_empty())
            .or_else(|| {
                std::env::var("VK_ICD_FILENAMES")
                    .ok()
                    .filter(|value| !value.is_empty())
            });
        let vulkan_software = vulkan_icd.as_deref().is_some_and(|icd| {
            let icd = icd.to_ascii_lowercase();
            icd.contains("lvp") || icd.contains("swiftshader")
        });

        Self {
            container,
            devices,
            vaapi_driver: std::env::var("LIBVA_DRIVER_NAME").ok(),
            vaapi_path: std::env::var("LIBVA_DRIVERS_PATH").ok(),
            vulkan_icd,
            vulkan_software,
        }
    }

    fn render_node(&self) -> Option<&GpuNode> {
        self.devices
            .iter()
            .find(|node| node.render && node.accessible)
    }

    fn status(&self) -> GpuStatus {
        if self.render_node().is_some() {
            GpuStatus::Available
        } else if self.devices.is_empty() {
            GpuStatus::None
        } else {
            GpuStatus::Blocked
        }
    }

    /// HUD 两行文本：(环境/设备, VA-API/Vulkan)。
    fn lines(&self) -> (String, String) {
        let sandbox = if self.container { "container" } else { "host" };
        let first = match self.status() {
            GpuStatus::Available => {
                let node = self.render_node().expect("status 已确认存在");
                let vendor = node.vendor.unwrap_or("gpu");
                format!("sandbox: {sandbox} · gpu: {vendor} {} (rw)", node.name)
            }
            GpuStatus::Blocked => {
                let names = self
                    .devices
                    .iter()
                    .map(|node| node.name.as_str())
                    .collect::<Vec<_>>()
                    .join("/");
                format!("sandbox: {sandbox} · gpu: {names} (blocked)")
            }
            GpuStatus::None => format!("sandbox: {sandbox} · gpu: none"),
        };
        let vaapi = match (&self.vaapi_driver, &self.vaapi_path) {
            (Some(driver), Some(path)) => format!("{driver} ({path})"),
            (Some(driver), None) => driver.clone(),
            (None, _) => "none".into(),
        };
        let vulkan = match &self.vulkan_icd {
            Some(icd) => {
                let name = Path::new(icd)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(icd);
                if self.vulkan_software {
                    format!("{name} (sw)")
                } else {
                    name.to_string()
                }
            }
            None => "none".into(),
        };
        (first, format!("vaapi: {vaapi} · vulkan: {vulkan}"))
    }
}

fn gpu_node(name: String, render: bool, path: &Path) -> GpuNode {
    // 只做一次 O_RDWR 打开再关闭；DRM 设备在 ioctl 前不会有副作用。
    let accessible = OpenOptions::new().read(true).write(true).open(path).is_ok();
    let vendor = gpu_vendor(&name);
    GpuNode {
        name,
        render,
        accessible,
        vendor,
    }
}

fn gpu_vendor(name: &str) -> Option<&'static str> {
    let vendor_path = Path::new("/sys/class/drm").join(name).join("device/vendor");
    let raw = fs::read_to_string(&vendor_path).ok().or_else(|| {
        // 有些内核只在 card* 下暴露 vendor，单 GPU 时按唯一厂商补全。
        let entries = fs::read_dir("/sys/class/drm").ok()?;
        let mut vendors: Vec<String> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| fs::read_to_string(entry.path().join("device/vendor")).ok())
            .map(|raw| raw.trim().to_string())
            .collect();
        vendors.sort();
        vendors.dedup();
        (vendors.len() == 1).then(|| vendors.remove(0))
    })?;
    Some(match raw.trim() {
        "0x8086" => "intel",
        "0x1002" => "amd",
        "0x10de" => "nvidia",
        _ => "other",
    })
}

struct DemoView {
    shared: Arc<Shared>,
    label: String,
    seed: f32,
    focus: FocusHandle,
    started: Instant,
    frame: u64,
    fps: f32,
    fps_frames: u32,
    fps_at: Instant,
    text: String,
    // ---- 测试组件状态 ----
    checked: bool,
    radio: usize,
    mode_index: usize,
    clicks: u64,
    scroll: f32,
    /// HUD 缩放系数，随窗口尺寸在 0.4..=1.0 之间变化。
    hud_scale: f32,
    /// 启动时探测到的 GPU 能力（沙盒视角）。
    gpu: GpuView,
}

impl DemoView {
    fn new(shared: Arc<Shared>, label: String, seed: f32, cx: &mut Context<Self>) -> Self {
        Self {
            shared,
            label,
            seed,
            focus: cx.focus_handle(),
            started: Instant::now(),
            frame: 0,
            fps: 0.0,
            fps_frames: 0,
            fps_at: Instant::now(),
            text: String::new(),
            checked: false,
            radio: 0,
            mode_index: 0,
            clicks: 0,
            scroll: 0.0,
            hud_scale: 1.0,
            gpu: GpuView::detect(),
        }
    }

    fn set_volume(&mut self, x: Pixels, cx: &mut Context<Self>) {
        // HUD 整体缩放后，滑条的窗口坐标与宽度同样按 hud_scale 缩放。
        let scale = self.hud_scale.max(f32::EPSILON);
        let x = f32::from(x);
        let fraction = ((x - SLIDER_LEFT * scale) / (SLIDER_WIDTH * scale)).clamp(0.0, 1.0);
        let db = quantize_db(db_from_fraction(fraction));
        self.shared
            .volume_db
            .store(db.to_bits(), Ordering::Relaxed);
        cx.notify();
    }

    fn on_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // APP 侧窗口控制快捷键，和 HUD 按钮等价。
        match event.keystroke.key.as_str() {
            "F5" => {
                window.zoom_window();
                return;
            }
            "F6" => {
                window.toggle_fullscreen();
                return;
            }
            "F7" => {
                window.minimize_window();
                return;
            }
            _ => {}
        }
        if event.keystroke.modifiers.control || event.keystroke.modifiers.alt {
            return;
        }
        match event.keystroke.key.as_str() {
            "backspace" => {
                self.text.pop();
            }
            "space" => {
                if self.text.chars().count() < 48 {
                    self.text.push(' ');
                }
            }
            key if key.chars().count() == 1 => {
                if self.text.chars().count() < 48 {
                    self.text.push_str(key);
                }
            }
            _ => return,
        }
        cx.notify();
    }

    fn open_new_window(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let shared = self.shared.clone();
        let index = shared.next_window.fetch_add(1, Ordering::Relaxed) + 1;
        let label = format!("window {index}");
        let seed = index as f32 * 1.7 + 0.9;
        let (width, height) = (shared.width, shared.height);
        let offset = (index as f32 % 6.0) * 28.0;
        let bounds = Bounds::new(
            point(px(40.0 + offset), px(40.0 + offset)),
            size(px(width as f32), px(height as f32)),
        );
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            app_id: Some(shared.app_id.clone()),
            titlebar: Some(TitlebarOptions {
                title: Some(format!("litway gpui demo #{index}").into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let result = cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| DemoView::new(shared, label, seed, cx));
            let focus = view.read(cx).focus.clone();
            window.focus(&focus);
            view
        });
        match result {
            Ok(_) => {
                let status = format!("opened window {index}");
                tracing::info!(window = index, "new window created");
                self.shared.set_status(status);
            }
            Err(error) => {
                tracing::warn!(%error, "failed to open window");
                self.shared
                    .set_status(format!("open window failed: {error}"));
            }
        }
        cx.notify();
    }

    fn fork_process(&mut self, cx: &mut Context<Self>) {
        let status = match std::env::current_exe() {
            Ok(exe) => {
                let args: Vec<String> = std::env::args().skip(1).collect();
                match Command::new(&exe).args(&args).spawn() {
                    Ok(child) => {
                        tracing::info!(pid = child.id(), "forked identical process");
                        format!("forked identical process pid={}", child.id())
                    }
                    Err(error) => {
                        tracing::warn!(%error, "fork failed");
                        format!("fork failed: {error}")
                    }
                }
            }
            Err(error) => format!("fork failed: {error}"),
        };
        self.shared.set_status(status);
        cx.notify();
    }

    fn toggle_audio(&mut self, cx: &mut Context<Self>) {
        let playing = !self.shared.playing.load(Ordering::Relaxed);
        self.shared.playing.store(playing, Ordering::Relaxed);
        self.shared.set_status(if playing {
            "audio: playing"
        } else {
            "audio: paused (silence)"
        });
        cx.notify();
    }
}

impl Render for DemoView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.frame += 1;
        self.fps_frames += 1;
        let now = Instant::now();
        let fps_elapsed = now.duration_since(self.fps_at);
        if fps_elapsed >= Duration::from_secs(1) {
            self.fps = self.fps_frames as f32 / fps_elapsed.as_secs_f32();
            self.fps_frames = 0;
            self.fps_at = now;
        }
        // 持续请求下一帧：server 按自己的 fps 采样窗口内容。
        window.request_animation_frame();

        let elapsed = self.started.elapsed().as_secs_f64();
        let t = elapsed as f32;
        let width = f64::from(window.bounds().size.width);
        let height = f64::from(window.bounds().size.height);

        let ball_x = (elapsed * 260.0).rem_euclid((width - 140.0).max(1.0));
        let ball_y = ((elapsed * 1.7).sin() * 0.5 + 0.5) * (height - 140.0).max(1.0);
        let square_x = ((elapsed * 1.1 + 2.0).sin() * 0.5 + 0.5) * (width - 110.0).max(1.0);
        let square_y = (elapsed * 190.0).rem_euclid((height - 110.0).max(1.0));
        let scan = (elapsed * 180.0).rem_euclid(height.max(1.0));
        let pulse = ((elapsed * 2.0).sin() * 0.5 + 0.5) as f32;
        let accent = Hsla::from(rgb(0x4d6fff)).opacity(0.35 + 0.55 * pulse);

        let shared = self.shared.clone();
        let volume_db = shared.volume_db();
        let volume_pos = volume_fraction(volume_db);
        let playing = shared.playing.load(Ordering::Relaxed);
        let note = shared.note.load(Ordering::Relaxed);
        let status = shared.status();
        let edges = shared.edges.clone();
        let seed = self.seed;

        let panel = Hsla::from(rgb(0x0b1220)).opacity(0.88);
        let border = rgb(0x2b3d61);
        let text = rgb(0xdbe7ff);
        let dim = rgb(0x8fa3c7);
        let (gpu_line1, gpu_line2) = self.gpu.lines();
        let gpu_color = match self.gpu.status() {
            GpuStatus::Available => rgb(0x3ddc97),
            GpuStatus::Blocked => rgb(0xff8a80),
            GpuStatus::None => dim,
        };

        // HUD 随窗口等比缩放：任意窗口尺寸下保持同样的排版比例，
        // 避免缩小窗口后右侧面板被裁切、底部控件互相重叠。
        let scale = (width as f32 / 1280.0)
            .min(height as f32 / 720.0)
            .clamp(0.25, 1.0);
        self.hud_scale = scale;
        // 缩放变化后旧的滚动量可能超出新的上限，这里收敛一次。
        self.scroll = self.scroll.min((30.0 * 24.0 - 130.0) * scale);
        let u = |value: f32| px(value * scale);

        let mut radio_row = div().flex().gap(u(12.));
        for index in 0..RADIO_LABELS.len() {
            let selected = self.radio == index;
            radio_row = radio_row.child(
                div()
                    .id(RADIO_IDS[index])
                    .flex()
                    .items_center()
                    .gap(u(4.))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.radio = index;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .size(u(14.))
                            .rounded_full()
                            .border_1()
                            .border_color(border)
                            .bg(if selected {
                                rgb(RADIO_COLORS[index])
                            } else {
                                rgb(0x18233a)
                            }),
                    )
                    .child(RADIO_LABELS[index]),
            );
        }

        div()
            .id("demo-root")
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x101820))
            .track_focus(&self.focus)
            .on_key_down(
                cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    this.on_key(event, window, cx)
                }),
            )
            .child(
                div()
                    .absolute()
                    .left(px(ball_x as f32))
                    .top(px(ball_y as f32))
                    .size(px(140.))
                    .rounded_full()
                    .bg(rgb(0xff5a5f)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(square_x as f32))
                    .top(px(square_y as f32))
                    .size(px(110.))
                    .rounded_lg()
                    .bg(rgb(0x3ddc97)),
            )
            .child(
                div()
                    .absolute()
                    .left(px(0.))
                    .top(px(scan as f32))
                    .w_full()
                    .h(px(8.))
                    .bg(accent),
            )
            // ---- HUD：左上信息面板 ----
            .child(
                div()
                    .absolute()
                    .left(u(20.))
                    .top(u(20.))
                    .w(u(430.))
                    .p(u(14.))
                    .rounded_lg()
                    .bg(panel)
                    .border_1()
                    .border_color(border)
                    .flex()
                    .flex_col()
                    .gap(u(4.))
                    .text_size(u(14.))
                    .text_color(text)
                    .child(format!("litway gpui demo · {}", self.label))
                    .child(div().text_size(u(12.)).text_color(dim).child(format!(
                        "push surface {}×{} · render {:.0} fps · frame {} · {:.1}s",
                        width as u32, height as u32, self.fps, self.frame, elapsed
                    )))
                    .child(div().text_size(u(12.)).text_color(dim).child(format!(
                        "audio {} Hz · s16le · stereo · sine {} Hz · volume {:.0} dB · {}",
                        SAMPLE_RATE,
                        note,
                        volume_db,
                        if playing { "playing" } else { "paused" }
                    )))
                    .child(div().text_size(u(12.)).text_color(dim).child(format!(
                            "audio socket: {}",
                            std::env::var("PULSE_SERVER")
                                .unwrap_or_else(|_| "default PulseAudio".into())
                        )))
                    .child(div().text_size(u(12.)).text_color(dim).child(format!(
                        "app window: {}×{} · {}",
                        f32::from(window.bounds().size.width) as u32,
                        f32::from(window.bounds().size.height) as u32,
                        if window.is_fullscreen() {
                            "fullscreen"
                        } else if window.is_maximized() {
                            "maximized"
                        } else {
                            "normal"
                        }
                    )))
                    .child(
                        div()
                            .text_size(u(12.))
                            .text_color(gpu_color)
                            .child(gpu_line1),
                    )
                    .child(
                        div()
                            .text_size(u(12.))
                            .text_color(gpu_color)
                            .child(gpu_line2),
                    )
                    .child(
                        div()
                            .text_size(u(12.))
                            .text_color(rgb(0x9ad0ff))
                            .child(status),
                    ),
            )
            // ---- HUD：随机旋转的二十面体 ----
            .child(
                div()
                    .absolute()
                    .right(u(24.))
                    .top(u(24.))
                    .size(u(260.))
                    .child(
                        canvas(
                            |_, _, _| (),
                            move |bounds, _, window, _| {
                                paint_polyhedron(bounds, window, t, seed, &edges)
                            },
                        )
                        .size_full(),
                    ),
            )
            // ---- HUD：测试组件 ----
            .child(
                div()
                    .absolute()
                    .right(u(24.))
                    .top(u(300.))
                    .w(u(320.))
                    .p(u(12.))
                    .rounded_lg()
                    .bg(panel)
                    .border_1()
                    .border_color(border)
                    .flex()
                    .flex_col()
                    .gap(u(8.))
                    .text_size(u(13.))
                    .text_color(text)
                    .child(
                        div()
                            .text_size(u(12.))
                            .text_color(dim)
                            .child("test widgets"),
                    )
                    // 复选框：测试点击/状态更新
                    .child(
                        div()
                            .id("test-checkbox")
                            .flex()
                            .items_center()
                            .gap(u(8.))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.checked = !this.checked;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .size(u(16.))
                                    .rounded_md()
                                    .border_1()
                                    .border_color(border)
                                    .bg(if self.checked {
                                        rgb(0x4d6fff)
                                    } else {
                                        rgb(0x18233a)
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(if self.checked { "✓" } else { "" }),
                            )
                            .child("checkbox"),
                    )
                    // 单选组：测试多元素点击与状态切换
                    .child(radio_row)
                    // 模式切换 + 点击计数
                    .child(
                        div()
                            .flex()
                            .gap(u(8.))
                            .child(
                                div()
                                    .id("test-cycle")
                                    .px(u(10.))
                                    .py(u(4.))
                                    .rounded_md()
                                    .bg(rgb(0x1d2b45))
                                    .border_1()
                                    .border_color(border)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.mode_index = (this.mode_index + 1) % 3;
                                        cx.notify();
                                    }))
                                    .child(format!("mode: {}", ["A", "B", "C"][self.mode_index])),
                            )
                            .child(
                                div()
                                    .id("test-click")
                                    .px(u(10.))
                                    .py(u(4.))
                                    .rounded_md()
                                    .bg(rgb(0x1d2b45))
                                    .border_1()
                                    .border_color(border)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.clicks += 1;
                                        cx.notify();
                                    }))
                                    .child(format!("clicks: {}", self.clicks)),
                            ),
                    )
                    // 选中颜色的预览块
                    .child(
                        div()
                            .h(u(18.))
                            .w_full()
                            .rounded_md()
                            .bg(rgb(RADIO_COLORS[self.radio])),
                    )
                    // 可滚动列表：测试鼠标滚轮转发
                    .child(
                        div()
                            .id("test-scroll")
                            .relative()
                            .h(u(130.))
                            .w_full()
                            .overflow_hidden()
                            .rounded_md()
                            .bg(rgb(0x111b2e))
                            .border_1()
                            .border_color(border)
                            .on_scroll_wheel(cx.listener(
                                |this, event: &ScrollWheelEvent, _, cx| {
                                    let scale = this.hud_scale;
                                    let delta = match event.delta {
                                        ScrollDelta::Lines(point) => point.y * 24.0 * scale,
                                        ScrollDelta::Pixels(point) => f32::from(point.y),
                                    };
                                    this.scroll = (this.scroll - delta)
                                        .clamp(0.0, (30.0 * 24.0 - 130.0) * scale);
                                    cx.notify();
                                },
                            ))
                            .child(
                                div()
                                    .absolute()
                                    .left(px(0.))
                                    .top(px(-self.scroll))
                                    .w_full()
                                    .flex()
                                    .flex_col()
                                    .children((0..30).map(|index| {
                                        div()
                                            .h(u(24.))
                                            .px(u(8.))
                                            .flex()
                                            .items_center()
                                            .text_size(u(12.))
                                            .child(format!("scroll row {index}"))
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .text_size(u(11.))
                            .text_color(dim)
                            .child(format!("scroll offset: {:.0}", self.scroll)),
                    ),
            )
            // ---- HUD：音量条 ----
            .child(
                div()
                    .absolute()
                    .left(u(SLIDER_LEFT))
                    .bottom(u(118.))
                    .w(u(SLIDER_WIDTH))
                    .flex()
                    .flex_col()
                    .gap(u(4.))
                    .child(
                        div()
                            .text_size(u(12.))
                            .text_color(dim)
                            .child(format!("output volume {volume_db:.0} dB")),
                    )
                    .child(
                        div()
                            .id("volume-track")
                            .relative()
                            .h(u(18.))
                            .w_full()
                            .rounded_full()
                            .overflow_hidden()
                            .bg(rgb(0x18233a))
                            .border_1()
                            .border_color(border)
                            .cursor_pointer()
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                    this.set_volume(event.position.x, cx)
                                }),
                            )
                            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                                if event.pressed_button == Some(MouseButton::Left) {
                                    this.set_volume(event.position.x, cx);
                                }
                            }))
                            .child(
                                div()
                                    .absolute()
                                    .left(px(0.))
                                    .top(px(0.))
                                    .h_full()
                                    .w(u(SLIDER_WIDTH * volume_pos))
                                    .bg(rgb(0x4d6fff)),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .flex_row()
                            .justify_between()
                            .text_size(u(10.))
                            .text_color(dim)
                            .child("-20 dB")
                            .child("0 dB"),
                    ),
            )
            // ---- HUD：文字输入框 ----
            .child(
                div()
                    .id("text-input")
                    .absolute()
                    .left(u(20.))
                    .bottom(u(64.))
                    .w(u(340.))
                    .h(u(34.))
                    .px(u(10.))
                    .flex()
                    .items_center()
                    .rounded_md()
                    .bg(rgb(0x111b2e))
                    .border_1()
                    .border_color(border)
                    .text_size(u(13.))
                    .text_color(if self.text.is_empty() { dim } else { text })
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        window.focus(&this.focus);
                        cx.notify();
                    }))
                    .child(if self.text.is_empty() {
                        "click here and type…".to_string()
                    } else {
                        format!("{}|", self.text)
                    }),
            )
            // ---- HUD：按钮行 ----
            .child(
                div()
                    .absolute()
                    .left(u(20.))
                    .bottom(u(20.))
                    .flex()
                    .gap(u(8.))
                    .text_size(u(13.))
                    .child(
                        div()
                            .id("hud-new-window")
                            .px(u(12.))
                            .py(u(6.))
                            .rounded_md()
                            .bg(rgb(0x1d2b45))
                            .border_1()
                            .border_color(border)
                            .text_color(text)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.open_new_window(window, cx)
                            }))
                            .child("New window"),
                    )
                    .child(
                        div()
                            .id("hud-fork")
                            .px(u(12.))
                            .py(u(6.))
                            .rounded_md()
                            .bg(rgb(0x1d2b45))
                            .border_1()
                            .border_color(border)
                            .text_color(text)
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| this.fork_process(cx)),
                            )
                            .child("Fork process"),
                    )
                    .child(
                        div()
                            .id("hud-audio")
                            .px(u(12.))
                            .py(u(6.))
                            .rounded_md()
                            .bg(if playing {
                                rgb(0x1d2b45)
                            } else {
                                rgb(0x3a2030)
                            })
                            .border_1()
                            .border_color(border)
                            .text_color(text)
                            .cursor_pointer()
                            .on_click(
                                cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_audio(cx)),
                            )
                            .child(if playing {
                                "Audio: On"
                            } else {
                                "Audio: Paused"
                            }),
                    )
                    // APP 侧窗口控制：向 litway compositor 发 xdg_toplevel
                    // 请求，再由 server 透传给 client 的本地窗口。
                    .child(
                        div()
                            .id("hud-app-max")
                            .px(u(12.))
                            .py(u(6.))
                            .rounded_md()
                            .bg(rgb(0x1d2b45))
                            .border_1()
                            .border_color(border)
                            .text_color(text)
                            .cursor_pointer()
                            .on_click(cx.listener(|_, _: &ClickEvent, window, _| {
                                window.zoom_window();
                            }))
                            .child(if window.is_maximized() {
                                "App max ✓"
                            } else {
                                "App max"
                            }),
                    )
                    .child(
                        div()
                            .id("hud-app-fullscreen")
                            .px(u(12.))
                            .py(u(6.))
                            .rounded_md()
                            .bg(rgb(0x1d2b45))
                            .border_1()
                            .border_color(border)
                            .text_color(text)
                            .cursor_pointer()
                            .on_click(cx.listener(|_, _: &ClickEvent, window, _| {
                                window.toggle_fullscreen();
                            }))
                            .child(if window.is_fullscreen() {
                                "App full ✓"
                            } else {
                                "App full"
                            }),
                    )
                    .child(
                        div()
                            .id("hud-app-minimize")
                            .px(u(12.))
                            .py(u(6.))
                            .rounded_md()
                            .bg(rgb(0x1d2b45))
                            .border_1()
                            .border_color(border)
                            .text_color(text)
                            .cursor_pointer()
                            .on_click(cx.listener(|_, _: &ClickEvent, window, _| {
                                window.minimize_window();
                            }))
                            .child("App min"),
                    ),
            )
    }
}

/// 画一个绕三轴随机速度旋转的二十面体线框。
fn paint_polyhedron(
    bounds: Bounds<Pixels>,
    window: &mut Window,
    t: f32,
    seed: f32,
    edges: &[(usize, usize)],
) {
    let center = bounds.center();
    let origin_x = f32::from(center.x);
    let origin_y = f32::from(center.y);
    let extent = f32::from(bounds.size.width).min(f32::from(bounds.size.height));
    let radius = extent * 0.36;

    // 三个轴用不同频率 + 每窗口随机相位，看起来像随机翻滚。
    let ax = t * 0.9 + seed;
    let ay = t * 1.25 + seed * 1.7;
    let az = t * 0.45 + seed * 0.6;
    let (sx, cx) = ax.sin_cos();
    let (sy, cy) = ay.sin_cos();
    let (sz, cz) = az.sin_cos();
    let normalizer = 1.0 / (1.0 + PHI * PHI).sqrt();

    let project = |v: [f32; 3]| -> Point<Pixels> {
        let (x, y, z) = (v[0] * normalizer, v[1] * normalizer, v[2] * normalizer);
        let (x, y, z) = (x, y * cx - z * sx, y * sx + z * cx);
        let (x, z) = (x * cy + z * sy, -x * sy + z * cy);
        let (x, y) = (x * cz - y * sz, x * sz + y * cz);
        let scale = radius * (1.0 + z * 0.22);
        point(px(origin_x + x * scale), px(origin_y + y * scale))
    };

    let mut path = PathBuilder::stroke(px(1.5));
    for &(a, b) in edges {
        path.move_to(project(ICOSAHEDRON[a]));
        path.line_to(project(ICOSAHEDRON[b]));
    }
    let color = Hsla::from(rgb(0x74c0fc))
        .opacity(0.55 + 0.35 * ((t * 1.6).sin() * 0.5 + 0.5))
        .to_rgb();
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_slider_maps_linearly_in_db() {
        assert!((volume_fraction(MIN_VOLUME_DB) - 0.0).abs() < 1e-6);
        assert!((volume_fraction(-10.0) - 0.5).abs() < 1e-6);
        assert!((volume_fraction(MAX_VOLUME_DB) - 1.0).abs() < 1e-6);
        assert!((db_from_fraction(0.0) - MIN_VOLUME_DB).abs() < 1e-6);
        assert!((db_from_fraction(0.5) + 10.0).abs() < 1e-6);
        assert!((db_from_fraction(1.0) - MAX_VOLUME_DB).abs() < 1e-6);
        assert_eq!(db_from_fraction(-1.0), MIN_VOLUME_DB);
        assert_eq!(db_from_fraction(2.0), MAX_VOLUME_DB);
    }

    #[test]
    fn volume_snaps_to_1db_steps() {
        assert_eq!(quantize_db(-19.6), -20.0);
        assert_eq!(quantize_db(-19.4), -19.0);
        assert_eq!(quantize_db(-0.6), -1.0);
        assert_eq!(quantize_db(-0.4), 0.0);
        assert_eq!(quantize_db(-30.0), MIN_VOLUME_DB);
        assert_eq!(quantize_db(3.0), MAX_VOLUME_DB);
        // 滑条 52% ≈ -9.6 dB → -10；53% ≈ -9.4 dB → -9。
        assert_eq!(quantize_db(db_from_fraction(0.52)), -10.0);
        assert_eq!(quantize_db(db_from_fraction(0.53)), -9.0);
    }

    #[test]
    fn amplitude_matches_db() {
        assert!((amplitude_from_db(0.0) - MAX_AMPLITUDE).abs() < 1e-6);
        assert!((amplitude_from_db(-20.0) - MAX_AMPLITUDE * 0.1).abs() < 1e-6);
        assert!(
            (amplitude_from_db(-10.0) - MAX_AMPLITUDE * 0.316_227_77).abs() < 1e-5
        );
        assert_eq!(DEFAULT_VOLUME_DB, -15.0);
        assert!((volume_fraction(DEFAULT_VOLUME_DB) - 0.25).abs() < 1e-6);
    }
}
