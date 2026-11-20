use std::path::PathBuf;
use std::sync::Arc;

use clap::{Parser, Subcommand};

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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    litway::logging::init();
    let cli = Cli::parse();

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
                control = ?cli.control,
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
            let reader = tokio::spawn(litway::client::net::read_loop(stream, state.clone(), dump));
            tracing::info!("connected; press Ctrl-C to stop");

            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                result = reader => { result??; }
            }
        }
        Command::List => {
            tracing::info!(control = ?cli.control, "litway-client list (skeleton)");
        }
        Command::Screenshot { app, out } => {
            tracing::info!(control = ?cli.control, %app, ?out, "litway-client screenshot (skeleton)");
        }
        Command::Configure {
            app,
            width,
            height,
            fps,
        } => {
            tracing::info!(
                control = ?cli.control,
                %app,
                width,
                height,
                fps,
                "litway-client configure (skeleton)"
            );
        }
    }

    Ok(())
}
