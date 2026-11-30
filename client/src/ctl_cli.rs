//! `litway-ctl` 与 `litway-client` 共用的本地 monitor 控制命令。
//!
//! 观察/控制命令（list/screenshot/configure/...）现在独立成 `litway-ctl`
//! 二进制；这里存放两者共用的 CLI 形状、endpoint 解析、请求封装与文本输出。

use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use clap::{Args, Subcommand};

use crate::control;
use litway_protocol::{
    AppSummary, CtlReq, CtlRes, CtlTarget, Metrics, WindowSummary, format_bytes, format_latency,
    format_rate,
};

/// app / window 二选一的目标。
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
pub struct Target {
    /// 按 app_id 选择。
    #[arg(long, value_name = "APP", help_heading = "目标")]
    pub app: Option<String>,

    /// 按窗口 id 选择。
    #[arg(long, value_name = "WINDOW", help_heading = "目标")]
    pub window: Option<u64>,
}

impl Target {
    pub fn ctl_target(&self) -> CtlTarget {
        match (&self.app, self.window) {
            (Some(app), None) => CtlTarget::App(app.clone()),
            (None, Some(window)) => CtlTarget::Window(window),
            _ => unreachable!("clap 保证 --app / --window 二选一"),
        }
    }
}

/// `litway-ctl` 的子命令。
#[derive(Debug, Subcommand)]
pub enum CtlCommand {
    /// 列出 app；`--windows` 同时列出窗口 id。
    List {
        #[arg(long)]
        windows: bool,
    },

    /// 打印流量与指标快照。
    Traffic,

    /// 截图到 PNG：`--app <APP>` 或 `--window <ID>`。
    Screenshot {
        #[command(flatten)]
        target: Target,
        out: PathBuf,
    },

    /// 调整尺寸/帧率：`--app <APP>` 或 `--window <ID>`。
    Configure {
        #[command(flatten)]
        target: Target,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
        #[arg(long)]
        fps: u16,
    },

    /// 请求远端 APP 关闭窗口。
    Close {
        #[arg(long)]
        window: u64,
    },

    /// 设置窗口最大化/全屏（调试/远程控制）。
    State {
        #[arg(long)]
        window: u64,
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        maximized: bool,
        #[arg(long, default_value_t = false, action = clap::ArgAction::Set)]
        fullscreen: bool,
    },

    /// 注入键盘事件（调试/远程控制）。
    Key {
        #[arg(long)]
        window: u64,
        #[arg(long)]
        keycode: u32,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pressed: bool,
        #[arg(long, default_value_t = 0)]
        modifiers: u32,
    },

    /// 注入鼠标按键（调试/远程控制）。
    Pointer {
        #[arg(long)]
        window: u64,
        #[arg(long)]
        x: f32,
        #[arg(long)]
        y: f32,
        #[arg(long, default_value_t = 0x110)]
        button: u32,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pressed: bool,
    },

    /// 注入鼠标移动（调试/远程控制，用于 hover）。
    Move {
        #[arg(long)]
        window: u64,
        #[arg(long)]
        x: f32,
        #[arg(long)]
        y: f32,
    },

    /// 注入 IME 上屏文本（调试/远程控制）。
    ImeCommit {
        #[arg(long)]
        window: u64,
        text: String,
    },

    /// 注入 IME 预编辑文本（调试/远程控制）。
    ImePreedit {
        #[arg(long)]
        window: u64,
        text: String,
        #[arg(long, default_value_t = 0)]
        cursor_begin: i32,
        #[arg(long, default_value_t = 0)]
        cursor_end: i32,
    },

    /// 模拟本地剪贴板文本变化。
    ClipboardSet { text: String },
}

/// monitor endpoint 的默认路径：Unix socket 或 Windows 端口文件。
pub fn default_endpoint_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let name = if cfg!(windows) {
            "litway-client.port"
        } else {
            "litway-client.sock"
        };
        return PathBuf::from(dir).join(name);
    }
    let name = if cfg!(windows) {
        "litway-client.port"
    } else {
        "litway-client.sock"
    };
    std::env::temp_dir().join(name)
}

/// run 模式：`--monitor` 或 `--monitor-path` 才创建；默认关闭。
/// 空路径（`--monitor-path ""`）使用默认路径。
pub fn endpoint_path(enabled: bool, explicit: &Option<PathBuf>) -> Option<PathBuf> {
    match explicit {
        Some(path) if path.as_os_str().is_empty() => Some(default_endpoint_path()),
        Some(path) => Some(path.clone()),
        None if enabled => Some(default_endpoint_path()),
        None => None,
    }
}

/// 查询命令：不传也连接默认路径（但不会创建 socket）。
pub fn query_endpoint(explicit: &Option<PathBuf>) -> PathBuf {
    match explicit {
        Some(path) if path.as_os_str().is_empty() => default_endpoint_path(),
        Some(path) => path.clone(),
        None => default_endpoint_path(),
    }
}

/// 向 monitor endpoint 发送请求；连不上时给出可操作的提示。
pub async fn request(path: &Path, req: CtlReq) -> anyhow::Result<CtlRes> {
    control::request(path, req).await.with_context(|| {
        format!(
            "cannot reach monitor endpoint {}; start the client with --monitor",
            path.display()
        )
    })
}

/// 执行一个 monitor 子命令并打印结果。
pub async fn execute(endpoint: &Path, command: CtlCommand) -> anyhow::Result<()> {
    match command {
        CtlCommand::List {
            windows: show_windows,
        } => {
            let res = request(
                endpoint,
                CtlReq::List {
                    windows: show_windows,
                },
            )
            .await?;
            if let CtlRes::List { apps, windows } = &res {
                print_list(apps, windows, show_windows);
            } else {
                print_res(res)?;
            }
        }
        CtlCommand::Traffic => {
            let res = request(endpoint, CtlReq::Traffic).await?;
            print_res(res)?;
            // traffic 同时给出 session/app/window 详细指标。
            let res = request(endpoint, CtlReq::Metrics).await?;
            print_res(res)?;
        }
        CtlCommand::Close { window } => {
            let res = request(endpoint, CtlReq::CloseWindow { window }).await?;
            print_res(res)?;
        }
        CtlCommand::Key {
            window,
            keycode,
            pressed,
            modifiers,
        } => {
            let res = request(
                endpoint,
                CtlReq::Key {
                    window,
                    keycode,
                    pressed,
                    modifiers,
                },
            )
            .await?;
            print_res(res)?;
        }
        CtlCommand::State {
            window,
            maximized,
            fullscreen,
        } => {
            let res = request(
                endpoint,
                CtlReq::SetWindowState {
                    window,
                    maximized,
                    fullscreen,
                },
            )
            .await?;
            print_res(res)?;
        }
        CtlCommand::ClipboardSet { text } => {
            let res = request(
                endpoint,
                CtlReq::ClipboardSet {
                    mime: "text/plain;charset=utf-8".to_string(),
                    data: text.as_bytes().to_vec(),
                },
            )
            .await?;
            print_res(res)?;
        }
        CtlCommand::Move { window, x, y } => {
            let res =
                request(endpoint, CtlReq::PointerMotion { window, x, y }).await?;
            print_res(res)?;
        }
        CtlCommand::Pointer {
            window,
            x,
            y,
            button,
            pressed,
        } => {
            let res = request(
                endpoint,
                CtlReq::Pointer {
                    window,
                    x,
                    y,
                    button,
                    pressed,
                },
            )
            .await?;
            print_res(res)?;
        }
        CtlCommand::ImeCommit { window, text } => {
            let res = request(endpoint, CtlReq::ImeCommit { window, text }).await?;
            print_res(res)?;
        }
        CtlCommand::ImePreedit {
            window,
            text,
            cursor_begin,
            cursor_end,
        } => {
            let res = request(
                endpoint,
                CtlReq::ImePreedit {
                    window,
                    text,
                    cursor_begin,
                    cursor_end,
                },
            )
            .await?;
            print_res(res)?;
        }
        CtlCommand::Screenshot { target, out } => {
            let res = request(
                endpoint,
                CtlReq::Screenshot {
                    target: target.ctl_target(),
                    path: out.to_string_lossy().into_owned(),
                },
            )
            .await?;
            print_res(res)?;
        }
        CtlCommand::Configure {
            target,
            width,
            height,
            fps,
        } => {
            let res = request(
                endpoint,
                CtlReq::Configure {
                    target: target.ctl_target(),
                    width,
                    height,
                    fps,
                },
            )
            .await?;
            print_res(res)?;
        }
    }
    Ok(())
}

fn print_metrics(metrics: &Metrics) {
    if metrics.sessions.is_empty() && metrics.apps.is_empty() {
        println!("(no metrics yet)");
        return;
    }
    for session in &metrics.sessions {
        println!(
            "SESSION {:<4} apps={} windows={} A2S={} S2A={} C2S={} S2C={} frames={} bytes={} coalesced={} fps={:.1} latency={}",
            session.session,
            session.apps,
            session.windows,
            format_rate(session.app_to_server_bps),
            format_rate(session.server_to_app_bps),
            format_rate(session.client_to_server_bps),
            format_rate(session.server_to_client_bps),
            session.frames_published,
            format_bytes(session.frame_bytes),
            session.coalesced,
            session.fps_milli as f64 / 1000.0,
            if session.latency_us > 0 {
                format_latency(session.latency_us)
            } else {
                "-".to_string()
            }
        );
        for app in metrics
            .apps
            .iter()
            .filter(|app| app.owner.unwrap_or(0) == session.session)
        {
            println!(
                "  APP {:<4} title={:?} A2S={} S2A={} frames={} bytes={} coalesced={} fps={:.1}",
                app.app,
                app.title,
                format_rate(app.app_to_server_bps),
                format_rate(app.server_to_app_bps),
                app.frames_published,
                format_bytes(app.frame_bytes),
                app.coalesced,
                app.fps_milli as f64 / 1000.0
            );
            for window in &app.windows {
                println!(
                    "    WIN {:<4} {}x{}@{} frames={} bytes={} rate={} fps={:.1} coalesced={} pub→tcp={}us recv={} draw={} drop={} recv→draw={}us",
                    window.window,
                    window.width,
                    window.height,
                    window.fps,
                    window.frames_published,
                    format_bytes(window.frame_bytes),
                    format_rate(window.frame_bytes_bps),
                    window.fps_milli as f64 / 1000.0,
                    window.coalesced,
                    window.publish_to_write_us,
                    window.client_received,
                    window.client_rendered,
                    window.client_dropped,
                    window.client_render_us
                );
            }
        }
    }
}

fn print_list(apps: &[AppSummary], windows: &[WindowSummary], show_windows: bool) {
    println!("ID  APP_ID  TITLE            SIZE      FPS  WIN  FRAME  SERIAL");
    for app in apps {
        println!(
            "{:<3} {:<7} {:<16} {:<9} {:<4} {:<3} {:<6} {}",
            app.app,
            app.app_id.as_deref().unwrap_or("-"),
            app.title.as_deref().unwrap_or("-"),
            format!("{}x{}", app.width, app.height),
            app.fps,
            app.window_count,
            if app.has_frame { "yes" } else { "no" },
            app.last_serial,
        );
    }
    if show_windows {
        println!();
        if windows.is_empty() {
            println!("(no windows)");
        } else {
            println!("WINDOW APP APP_ID  TITLE            SIZE      FPS  SERIAL  KIND");
            for window in windows {
                println!(
                    "{:<6} {:<3} {:<7} {:<16} {:<9} {:<4} {:<7} {:?}",
                    window.window,
                    window.app,
                    window.app_id.as_deref().unwrap_or("-"),
                    window.title.as_deref().unwrap_or("-"),
                    format!("{}x{}", window.width, window.height),
                    window.fps,
                    window.serial,
                    window.kind,
                );
            }
        }
    }
}

fn print_res(res: CtlRes) -> anyhow::Result<()> {
    match res {
        CtlRes::List { apps, windows } => {
            print_list(&apps, &windows, !windows.is_empty());
        }
        CtlRes::Traffic(traffic) => {
            println!(
                "A2S APP→SERVER    {:>10}  {:>12}",
                format_bytes(traffic.app_to_server),
                format_rate(traffic.app_to_server_bps)
            );
            println!(
                "S2A SERVER→APP    {:>10}  {:>12}",
                format_bytes(traffic.server_to_app),
                format_rate(traffic.server_to_app_bps)
            );
            println!(
                "S2C SERVER→CLIENT {:>10}  {:>12}",
                format_bytes(traffic.server_to_client),
                format_rate(traffic.server_to_client_bps)
            );
            println!(
                "C2S CLIENT→SERVER {:>10}  {:>12}",
                format_bytes(traffic.client_to_server),
                format_rate(traffic.client_to_server_bps)
            );
        }
        CtlRes::Metrics(metrics) => print_metrics(&metrics),
        CtlRes::Ok => println!("ok"),
        CtlRes::Err(error) => bail!("{error}"),
    }
    Ok(())
}
