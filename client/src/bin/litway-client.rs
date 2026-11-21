use std::path::PathBuf;
use std::sync::Arc;

use anyhow::bail;
use clap::{Parser, Subcommand};

use litway_client::control::{self, ControlContext};
use litway_protocol::{CtlReq, CtlRes};

#[derive(Debug, Parser)]
#[command(
    name = "litway-client",
    version,
    about = "Frame client + local screenshot control"
)]
struct Cli {
    /// Local control socket path.
    #[arg(long, global = true)]
    control: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Connect to a litway-server and keep the latest frame per app.
    Run {
        #[arg(long)]
        connect: String,

        #[arg(long)]
        token: Option<String>,

        /// 为每个 app 打开 GPUI 窗口（需要以 `--features gpui` 构建）。
        #[arg(long)]
        gui: bool,

        /// 不发送 Launch；只观察 server 上已有的 app（回归/调试模式）。
        #[arg(long)]
        no_launch: bool,

        /// 在 server 沙盒内启动的命令；放在 `--` 之后。
        #[arg(last = true, num_args = 0..)]
        command: Vec<String>,
    },

    /// List known applications.
    List,

    /// Show the latest traffic snapshot pushed by the server.
    Traffic,

    /// Configure a single window's size/fps.
    ConfigureWindow {
        window: u64,
        #[arg(long)]
        width: u32,
        #[arg(long)]
        height: u32,
        #[arg(long)]
        fps: u16,
    },

    /// Inject a keyboard event into a window (testing/remote control).
    Key {
        window: u64,
        #[arg(long)]
        keycode: u32,
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        pressed: bool,
        #[arg(long, default_value_t = 0)]
        modifiers: u32,
    },

    /// Inject a pointer press/release into a window (testing/remote control).
    Pointer {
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

    /// Write the latest frame of one app as PNG.
    Screenshot { app: String, out: PathBuf },

    /// Suggest a size/fps for an app.
    Configure {
        app: String,

        #[arg(long)]
        width: u32,

        #[arg(long)]
        height: u32,

        #[arg(long)]
        fps: u16,
    },
}

fn control_path(explicit: &Option<PathBuf>) -> PathBuf {
    if let Some(path) = explicit {
        return path.clone();
    }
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

fn print_res(res: CtlRes) -> anyhow::Result<()> {
    match res {
        CtlRes::Apps(apps) => {
            println!("ID  APP_ID  TITLE            SIZE      FPS  FRAME  SERIAL");
            for app in apps {
                println!(
                    "{:<3} {:<7} {:<16} {:<9} {:<4} {:<6} {}",
                    app.app,
                    app.app_id.as_deref().unwrap_or("-"),
                    app.title.as_deref().unwrap_or("-"),
                    format!("{}x{}", app.width, app.height),
                    app.fps,
                    if app.has_frame { "yes" } else { "no" },
                    app.last_serial,
                );
            }
        }
        CtlRes::Traffic(traffic) => {
            println!("APP→SERVER        {} bytes", traffic.app_to_server);
            println!("SERVER→APP        {} bytes", traffic.server_to_app);
            println!("CLIENT→SERVER     {} bytes", traffic.client_to_server);
            println!("SERVER→CLIENT     {} bytes", traffic.server_to_client);
            println!("SYSTEM READ       {} bytes", traffic.system_read);
            println!("SYSTEM WRITE      {} bytes", traffic.system_write);
        }
        CtlRes::Ok => println!("ok"),
        CtlRes::Err(error) => bail!("{error}"),
    }
    Ok(())
}

/// 初始化 tracing；重复调用安全。
fn init_logging() {
    use tracing_subscriber::{EnvFilter, fmt};

    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = fmt().with_env_filter(filter).try_init();
}

/// TCP 连接 + 本地控制 socket 的常驻逻辑。
async fn run_network(
    connect: &str,
    token: Option<String>,
    control_path: PathBuf,
    state: Arc<litway_client::store::ClientState>,
    command: Vec<String>,
    launch: bool,
) -> anyhow::Result<()> {
    let stream = litway_client::net::connect(connect, token).await?;

    let (reader_half, writer_half) = stream.into_split();
    let (server_tx, server_rx) = tokio::sync::mpsc::channel(16);
    let launch_tx = server_tx.clone();
    state.set_input_sender(server_tx.clone());
    let shutdown = Arc::new(tokio::sync::Notify::new());
    let control_task = tokio::spawn(control::serve(
        control_path.clone(),
        ControlContext {
            state: state.clone(),
            server_tx,
            shutdown: shutdown.clone(),
        },
    ));
    let reader_task = tokio::spawn(litway_client::net::read_loop(reader_half, state.clone()));
    let writer_task = tokio::spawn(litway_client::net::write_loop(writer_half, server_rx));

    if launch {
        launch_tx
            .send(litway_protocol::ClientMsg::Launch { command })
            .await
            .map_err(|_| anyhow::anyhow!("failed to send Launch to server"))?;
    }

    tracing::info!("connected; control socket {}", control_path.display());
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = shutdown.notified() => {}
        result = reader_task => { result??; }
        result = writer_task => { result??; }
        result = control_task => { result??; }
        _ = state.wait_launch_exited(), if launch => {
            tracing::info!(code = state.launch_code(), "client launch process exited");
        }
    }
    let _ = std::fs::remove_file(&control_path);
    Ok(())
}

#[cfg(feature = "gpui")]
fn spawn_network_thread(
    connect: String,
    token: Option<String>,
    control_path: PathBuf,
    state: Arc<litway_client::store::ClientState>,
    command: Vec<String>,
    launch: bool,
) -> anyhow::Result<()> {
    std::thread::Builder::new()
        .name("litway-client-net".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    tracing::error!(%error, "创建 client 网络 runtime 失败");
                    return;
                }
            };
            if let Err(error) = runtime.block_on(run_network(
                &connect,
                token,
                control_path,
                state,
                command,
                launch,
            )) {
                tracing::error!(%error, "client 网络循环退出");
            }
        })?;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_logging();
    let cli = Cli::parse();
    let control_path = control_path(&cli.control);

    match &cli.command {
        Command::Run {
            connect,
            token,
            gui,
            no_launch,
            command,
        } => {
            tracing::info!(
                connect = %connect,
                token = token.is_some(),
                gui = *gui,
                command = ?command,
                control = %control_path.display(),
                "litway-client run"
            );

            if *gui {
                #[cfg(feature = "gpui")]
                {
                    let state = Arc::new(litway_client::store::ClientState::new());
                    spawn_network_thread(
                        connect.clone(),
                        token.clone(),
                        control_path.clone(),
                        state.clone(),
                        command.clone(),
                        !*no_launch,
                    )?;
                    return litway_client::ui::run(state, !*no_launch);
                }
                #[cfg(not(feature = "gpui"))]
                {
                    anyhow::bail!(
                        "--gui 需要启用 gpui feature：cargo run -p litway-client --features gpui -- run --gui ..."
                    );
                }
            }

            let state = Arc::new(litway_client::store::ClientState::new());
            run_network(
                connect,
                token.clone(),
                control_path.clone(),
                state,
                command.clone(),
                !*no_launch,
            )
            .await?;
        }
        Command::List => {
            let res = control::request(&control_path, CtlReq::List).await?;
            print_res(res)?;
        }
        Command::Traffic => {
            let res = control::request(&control_path, CtlReq::Traffic).await?;
            print_res(res)?;
        }
        Command::ConfigureWindow {
            window,
            width,
            height,
            fps,
        } => {
            let res = control::request(
                &control_path,
                CtlReq::ConfigureWindow {
                    window: *window,
                    width: *width,
                    height: *height,
                    fps: *fps,
                },
            )
            .await?;
            print_res(res)?;
        }
        Command::Key {
            window,
            keycode,
            pressed,
            modifiers,
        } => {
            let res = control::request(
                &control_path,
                CtlReq::Key {
                    window: *window,
                    keycode: *keycode,
                    pressed: *pressed,
                    modifiers: *modifiers,
                },
            )
            .await?;
            print_res(res)?;
        }
        Command::Pointer {
            window,
            x,
            y,
            button,
            pressed,
        } => {
            let res = control::request(
                &control_path,
                CtlReq::Pointer {
                    window: *window,
                    x: *x,
                    y: *y,
                    button: *button,
                    pressed: *pressed,
                },
            )
            .await?;
            print_res(res)?;
        }
        Command::Screenshot { app, out } => {
            let res = control::request(
                &control_path,
                CtlReq::Screenshot {
                    app: app.clone(),
                    path: out.to_string_lossy().into_owned(),
                },
            )
            .await?;
            print_res(res)?;
        }
        Command::Configure {
            app,
            width,
            height,
            fps,
        } => {
            let res = control::request(
                &control_path,
                CtlReq::Configure {
                    app: app.clone(),
                    width: *width,
                    height: *height,
                    fps: *fps,
                },
            )
            .await?;
            print_res(res)?;
        }
    }

    Ok(())
}
