//! litway 联调用的 GPUI demo APP。
//!
//! 一个进程里同时提供：
//! - **画面**：GPUI 窗口持续重绘（移动色块 + 扫描线 + 帧号），作为
//!   server 的视频源；`--windows N` 可以一次打开多个窗口。
//! - **声音**：启动 `pacat` 子进程循环播放测试音，经 PulseAudio 输出到
//!   默认 sink，server 再从 monitor 采集推给 client。
//! - **新进程**：`pacat` 本身是子进程；另外每 10 秒 spawn 一个 shell
//!   worker 打印 PID/心跳，用来验证 server 的进程创建与 stdio 转发。

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use gpui::{
    App, Application, Bounds, Context, Hsla, Render, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, point, prelude::*, px, rgb, size,
};

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
/// 10ms 一块，和 server 的采集块大小一致。
const CHUNK_FRAMES: usize = 480;
/// 测试音音量（相对满幅）。
const AMPLITUDE: f64 = 0.28;
/// 轮换的音符，每 0.5 秒换一个。
const NOTES: [f64; 4] = [440.0, 554.37, 659.25, 880.0];

#[derive(Debug, Clone)]
struct Args {
    width: u32,
    height: u32,
    windows: usize,
    title: String,
    audio: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            width: 960,
            height: 540,
            windows: 1,
            title: "litway gpui demo".into(),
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
            "--no-audio" => args.audio = false,
            "--help" | "-h" => {
                println!(
                    "usage: gpui_demo [--width N] [--height N] [--windows N] [--title TEXT] [--no-audio]"
                );
                std::process::exit(0);
            }
            other => eprintln!("gpui_demo: ignoring unknown argument {other}"),
        }
    }
    args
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
        "gpui demo starting"
    );

    if args.audio {
        spawn_audio();
    }
    spawn_worker();

    Application::new().run(move |cx: &mut App| {
        for index in 0..args.windows {
            let origin = point(px(40. * index as f32), px(40. * index as f32));
            let bounds = Bounds::new(origin, size(px(args.width as f32), px(args.height as f32)));
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(format!("{} #{}", args.title, index + 1).into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let label = format!("window {}/{}", index + 1, args.windows);
            cx.open_window(options, move |_, cx| cx.new(|_| DemoView::new(label)))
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
fn spawn_audio() {
    std::thread::Builder::new()
        .name("demo-audio".into())
        .spawn(|| {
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
                buffer.clear();
                for _ in 0..CHUNK_FRAMES {
                    let sample = (phase * std::f64::consts::TAU).sin() * AMPLITUDE;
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

struct DemoView {
    label: String,
    started: Instant,
    frame: u64,
}

impl DemoView {
    fn new(label: String) -> Self {
        Self {
            label,
            started: Instant::now(),
            frame: 0,
        }
    }
}

impl Render for DemoView {
    fn render(&mut self, window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.frame += 1;
        // 持续请求下一帧：server 侧按自己的 fps 采样窗口内容。
        window.request_animation_frame();

        let now = self.started.elapsed().as_secs_f64();
        let width = f64::from(window.bounds().size.width);
        let height = f64::from(window.bounds().size.height);

        let ball_x = (now * 260.0).rem_euclid((width - 140.0).max(1.0));
        let ball_y = ((now * 1.7).sin() * 0.5 + 0.5) * (height - 140.0).max(1.0);
        let square_x = ((now * 1.1 + 2.0).sin() * 0.5 + 0.5) * (width - 110.0).max(1.0);
        let square_y = (now * 190.0).rem_euclid((height - 110.0).max(1.0));
        let scan = (now * 180.0).rem_euclid(height.max(1.0));
        let pulse = ((now * 2.0).sin() * 0.5 + 0.5) as f32;
        let accent = Hsla::from(rgb(0x4d6fff)).opacity(0.35 + 0.55 * pulse);

        div()
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(rgb(0x101820))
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
            .child(
                div()
                    .absolute()
                    .left(px(20.))
                    .top(px(20.))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_size(px(26.))
                    .text_color(rgb(0xffffff))
                    .child(format!("litway gpui demo · {}", self.label))
                    .child(format!("frame {} · {:.1}s", self.frame, now))
                    .child(
                        div()
                            .text_size(px(18.))
                            .text_color(rgb(0x9fb4ff))
                            .child("video: GPUI animation · audio: pacat 440/554/659/880Hz"),
                    ),
            )
    }
}
