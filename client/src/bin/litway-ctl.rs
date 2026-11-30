//! litway-ctl：观察/控制正在运行的 litway-client。
//!
//! 独立于 `litway-client` 的本地控制工具。run 时加 `--monitor` 才会创建
//! endpoint；本工具自身不创建，只连接。

use std::path::PathBuf;

use anyhow::Result;
use clap::Parser;

use litway_client::ctl_cli::{self, CtlCommand};

#[derive(Debug, Parser)]
#[command(name = "litway-ctl", version, about = "litway local monitor/control")]
struct Cli {
    /// 覆盖 monitor endpoint 路径（默认 XDG_RUNTIME_DIR/litway-client.sock）；
    /// 空字符串表示使用默认路径。
    #[arg(long, global = true, value_name = "PATH")]
    monitor_path: Option<PathBuf>,

    #[command(subcommand)]
    command: CtlCommand,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let endpoint = ctl_cli::query_endpoint(&cli.monitor_path);
    ctl_cli::execute(&endpoint, cli.command).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("litway-ctl").chain(args.iter().copied()))
    }

    #[test]
    fn parses_list_and_targets() {
        let cli = parse(&["list", "--windows"]).unwrap();
        assert!(matches!(
            cli.command,
            CtlCommand::List { windows: true }
        ));

        let cli = parse(&["screenshot", "--window", "5", "out.png"]).unwrap();
        match cli.command {
            CtlCommand::Screenshot { target, out } => {
                assert_eq!(target.window, Some(5));
                assert_eq!(out, PathBuf::from("out.png"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = parse(&[
            "configure",
            "--app",
            "demo",
            "--width",
            "10",
            "--height",
            "20",
            "--fps",
            "30",
        ])
        .unwrap();
        match cli.command {
            CtlCommand::Configure { target, width, .. } => {
                assert_eq!(target.app.as_deref(), Some("demo"));
                assert_eq!(width, 10);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn parses_debug_commands() {
        let cli = parse(&["close", "--window", "7"]).unwrap();
        assert!(matches!(
            cli.command,
            CtlCommand::Close { window: 7 }
        ));

        let cli = parse(&["key", "--window", "7", "--keycode", "30"]).unwrap();
        match cli.command {
            CtlCommand::Key {
                window,
                keycode,
                pressed,
                ..
            } => {
                assert_eq!(window, 7);
                assert_eq!(keycode, 30);
                assert!(pressed, "pressed 默认为 true");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(matches!(
            parse(&["pointer", "--window", "7", "--x", "1", "--y", "2"])
                .unwrap()
                .command,
            CtlCommand::Pointer { .. }
        ));
        assert!(matches!(
            parse(&["move", "--window", "7", "--x", "1", "--y", "2"])
                .unwrap()
                .command,
            CtlCommand::Move { .. }
        ));
        assert!(matches!(
            parse(&["ime-commit", "--window", "7", "hi"]).unwrap().command,
            CtlCommand::ImeCommit { .. }
        ));
        assert!(matches!(
            parse(&["clipboard-set", "hi"]).unwrap().command,
            CtlCommand::ClipboardSet { .. }
        ));
    }

    #[test]
    fn app_and_window_are_mutually_exclusive() {
        assert!(parse(&["screenshot", "out.png"]).is_err());
        assert!(parse(&["screenshot", "--app", "a", "--window", "1", "out.png"]).is_err());
    }

    #[test]
    fn monitor_path_is_global() {
        let cli = parse(&["--monitor-path", "/tmp/x.sock", "list"]).unwrap();
        assert_eq!(cli.monitor_path, Some(PathBuf::from("/tmp/x.sock")));
        assert!(matches!(
            cli.command,
            CtlCommand::List { windows: false }
        ));

        let cli = parse(&["list", "--monitor-path", "/tmp/y.sock"]).unwrap();
        assert_eq!(cli.monitor_path, Some(PathBuf::from("/tmp/y.sock")));
    }
}
