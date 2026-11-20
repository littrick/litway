use std::path::PathBuf;
use std::sync::Arc;

use anyhow::bail;
use clap::{Parser, Subcommand};

use litway::client::control::{self, ControlContext};
use litway::protocol::{CtlReq, CtlRes};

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

        /// Dump raw Wayland passthrough bytes into this directory.
        #[arg(long)]
        wayland_dump: Option<PathBuf>,

        /// Do not ask the server for Wayland passthrough bytes.
        #[arg(long)]
        no_wayland: bool,

        /// Cap for each per-app dump file (0 = unlimited).
        #[arg(long, default_value_t = 256 * 1024 * 1024)]
        max_wayland_bytes: u64,
    },

    /// List known applications.
    List,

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
        return PathBuf::from(dir).join("litway-client.sock");
    }
    std::env::temp_dir().join("litway-client.sock")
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
        CtlRes::Ok => println!("ok"),
        CtlRes::Err(error) => bail!("{error}"),
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    litway::logging::init();
    let cli = Cli::parse();
    let control_path = control_path(&cli.control);

    match &cli.command {
        Command::Run {
            connect,
            token,
            wayland_dump,
            no_wayland,
            max_wayland_bytes,
        } => {
            tracing::info!(
                connect = %connect,
                token = token.is_some(),
                ?wayland_dump,
                no_wayland,
                max_wayland_bytes,
                control = %control_path.display(),
                "litway-client run"
            );

            let stream = litway::client::net::connect(connect, token.clone(), !no_wayland).await?;
            let state = Arc::new(litway::client::store::ClientState::new());
            let dump = Arc::new(match wayland_dump {
                Some(dir) => litway::client::wayland_dump::WaylandDump::new_with_dump(
                    dir.clone(),
                    *max_wayland_bytes,
                ),
                None => litway::client::wayland_dump::WaylandDump::new(),
            });

            let (reader_half, writer_half) = stream.into_split();
            let (server_tx, server_rx) = tokio::sync::mpsc::channel(16);
            let control_task = tokio::spawn(control::serve(
                control_path.clone(),
                ControlContext {
                    state: state.clone(),
                    server_tx,
                },
            ));
            let reader_task = tokio::spawn(litway::client::net::read_loop(
                reader_half,
                state.clone(),
                dump,
            ));
            let writer_task = tokio::spawn(litway::client::net::write_loop(writer_half, server_rx));

            tracing::info!("connected; control socket {}", control_path.display());
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                result = reader_task => { result??; }
                result = writer_task => { result??; }
                result = control_task => { result??; }
            }
            let _ = std::fs::remove_file(&control_path);
        }
        Command::List => {
            let res = control::request(&control_path, CtlReq::List).await?;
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
