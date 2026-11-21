//! `litway-sandbox-exec`：建立 unshare 沙盒后 exec 目标命令。
//!
//! 由 `litway-server` 以 argv 方式启动，不经过 shell。

use std::path::PathBuf;

use litway_server::sandbox::{SandboxKind, SandboxSpec, exec_unshare};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let spec = match parse(&args) {
        Ok(spec) => spec,
        Err(error) => {
            eprintln!("litway-sandbox-exec: {error}");
            eprintln!(
                "usage: litway-sandbox-exec --runtime DIR --wayland-display NAME \
                 [--ro-bind PATH]... [--allow-net] [--allow-dri] -- CMD [ARGS...]"
            );
            std::process::exit(2);
        }
    };
    exec_unshare(&spec);
}

fn parse(args: &[String]) -> Result<SandboxSpec, String> {
    let mut runtime_dir: Option<PathBuf> = None;
    let mut wayland_display: Option<String> = None;
    let mut ro_binds = Vec::new();
    let mut allow_net = false;
    let mut allow_dri = false;
    let mut env = Vec::new();
    let mut command = Vec::new();
    let mut index = 0;

    while index < args.len() {
        match args[index].as_str() {
            "--runtime" => {
                runtime_dir = Some(PathBuf::from(next(args, &mut index, "--runtime")?));
            }
            "--wayland-display" => {
                wayland_display = Some(next(args, &mut index, "--wayland-display")?);
            }
            "--ro-bind" => {
                ro_binds.push(PathBuf::from(next(args, &mut index, "--ro-bind")?));
            }
            "--allow-net" => allow_net = true,
            "--allow-dri" => allow_dri = true,
            "--env" => {
                let value = next(args, &mut index, "--env")?;
                let (key, value) = value
                    .split_once('=')
                    .ok_or_else(|| "--env expects KEY=VALUE".to_string())?;
                env.push((key.to_string(), value.to_string()));
            }
            "--" => {
                command.extend_from_slice(&args[index + 1..]);
                index = args.len();
            }
            other => return Err(format!("unknown argument: {other}")),
        }
        index += 1;
    }

    let runtime_dir = runtime_dir.ok_or("missing --runtime")?;
    let wayland_display = wayland_display.ok_or("missing --wayland-display")?;
    if command.is_empty() {
        return Err("missing command after --".into());
    }

    Ok(SandboxSpec {
        kind: SandboxKind::Unshare,
        runtime_dir,
        wayland_display,
        ro_binds,
        allow_net,
        allow_dri,
        env,
        command,
    })
}

fn next(args: &[String], index: &mut usize, flag: &str) -> Result<String, String> {
    *index += 1;
    args.get(*index)
        .cloned()
        .ok_or_else(|| format!("{flag} requires a value"))
}
