//! 生成并验证 litway / litwayd 的 Ubuntu deb 安装包。
//!
//! 用法：
//!
//! ```text
//! deb-pack build              # 在 Ubuntu 18.04 容器内构建 deb
//! deb-pack verify [deb 目录]  # 在 Ubuntu 18.04–26.04 容器内验证安装与启动
//! ```
//!
//! `build` 以 Ubuntu 18.04（glibc 2.27）为构建基线，产物兼容
//! Ubuntu 18.04–26.04。默认把 deb 输出到 `litway/target/debian`。
//!
//! `build` 支持环境变量：
//! - `IMAGE`：构建镜像名，默认 `litway-ubuntu18-build:local`
//! - `CARGO_VOLUME`：cargo registry 缓存卷，默认 `litway-u18-cargo`
//! - `TARGET_VOLUME`：target 缓存卷，默认 `litway-u18-target`
//! - `DEB_OUT`：产物输出目录，默认 `<workspace>/target/debian`
//! - `REBUILD_IMAGE=1`：强制重建镜像
//! - `RUSTUP_DIST_SERVER` / `RUSTUP_UPDATE_ROOT` / `CARGO_MIRROR` /
//!   `UBUNTU_MIRROR` / `LIBVA_HEADERS_VERSION`：可选镜像源与头文件版本
//!
//! `verify` 支持环境变量 `VERSIONS` 覆盖测试版本，例如
//! `VERSIONS="18.04 24.04"`。

use std::env;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

type AnyResult<T> = Result<T, Box<dyn Error>>;

const USAGE: &str = "\
用法：
  deb-pack build              在 Ubuntu 18.04 容器内构建 litway/litwayd deb
  deb-pack verify [deb 目录]  在 Ubuntu 18.04–26.04 容器内验证 deb 安装与启动

环境变量：
  IMAGE / CARGO_VOLUME / TARGET_VOLUME / DEB_OUT / REBUILD_IMAGE   build 配置
  VERSIONS                                                         verify 版本列表";

/// 构建时支持透传给 Dockerfile 的镜像源相关环境变量。
const BUILD_ARG_ENVS: [&str; 5] = [
    "RUSTUP_DIST_SERVER",
    "RUSTUP_UPDATE_ROOT",
    "CARGO_MIRROR",
    "UBUNTU_MIRROR",
    "LIBVA_HEADERS_VERSION",
];

fn main() {
    if let Err(error) = run() {
        eprintln!("错误：{error}");
        std::process::exit(1);
    }
}

fn run() -> AnyResult<()> {
    let mut args = env::args().skip(1);
    let Some(command) = args.next() else {
        return Err(format!("缺少子命令\n{USAGE}").into());
    };
    match command.as_str() {
        "-h" | "--help" | "help" => {
            println!("{USAGE}");
            Ok(())
        }
        "build" => {
            if args.next().is_some() {
                return Err(format!("build 不接受额外参数\n{USAGE}").into());
            }
            build()
        }
        "verify" => {
            let deb_dir = args.next();
            if args.next().is_some() {
                return Err(format!("verify 参数过多\n{USAGE}").into());
            }
            verify(deb_dir.as_deref())
        }
        other => Err(format!("未知子命令 {other:?}\n{USAGE}").into()),
    }
}

fn env_or(name: &str, default: &str) -> String {
    env::var(name).unwrap_or_else(|_| default.to_string())
}

fn env_nonempty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.is_empty())
}

fn run_checked(command: &mut Command, what: &str) -> AnyResult<()> {
    let status = command
        .status()
        .map_err(|error| format!("无法执行 {what}: {error}"))?;
    if !status.success() {
        return Err(format!("{what} 失败（{status}）").into());
    }
    Ok(())
}

fn output_trimmed(program: &str, arg: &str) -> AnyResult<String> {
    let output = Command::new(program)
        .arg(arg)
        .output()
        .map_err(|error| format!("无法执行 {program} {arg}: {error}"))?;
    if !output.status.success() {
        return Err(format!("{program} {arg} 失败（{}）", output.status).into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn build() -> AnyResult<()> {
    let repo_root = pack::repo_root();
    let workspace = pack::workspace_dir();
    let dockerfile_dir = pack::deb_dockerfile_dir();
    let image = env_or("IMAGE", "litway-ubuntu18-build:local");
    let cargo_volume = env_or("CARGO_VOLUME", "litway-u18-cargo");
    let target_volume = env_or("TARGET_VOLUME", "litway-u18-target");
    let deb_out = match env_nonempty("DEB_OUT") {
        Some(path) => PathBuf::from(path),
        None => workspace.join("target").join("debian"),
    };

    let image_exists = Command::new("docker")
        .args(["image", "inspect", &image])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    let rebuild = env::var("REBUILD_IMAGE").map(|v| v == "1").unwrap_or(false);
    if rebuild || !image_exists {
        println!("== build image {image} ==");
        let mut command = Command::new("docker");
        command.arg("build");
        for name in BUILD_ARG_ENVS {
            if let Some(value) = env_nonempty(name) {
                command.args(["--build-arg", &format!("{name}={value}")]);
            }
        }
        command.args(["-t", &image]);
        command.arg(&dockerfile_dir);
        run_checked(&mut command, "docker build")?;
    }

    for volume in [&cargo_volume, &target_volume] {
        let mut command = Command::new("docker");
        command
            .args(["volume", "create", volume])
            .stdout(Stdio::null());
        run_checked(&mut command, "docker volume create")?;
    }

    // 先以当前用户创建 workspace/target 与输出目录：Docker 嵌套挂载
    // volume 时若宿主机上 target 不存在，会由 daemon 以 root 创建，
    // 导致后续在 GitHub Actions 等非 root 环境写 deb 目录报 Permission denied。
    fs::create_dir_all(workspace.join("target"))?;
    fs::create_dir_all(&deb_out)?;
    let deb_out = fs::canonicalize(&deb_out)?;

    println!("== build litway / litwayd in ubuntu:18.04 ==");
    let repo_mount = format!("{}:/repo", repo_root.display());
    let cargo_mount = format!("{cargo_volume}:/usr/local/cargo/registry");
    let target_mount = format!("{target_volume}:/repo/litway/target");
    let build_script = "\
set -euo pipefail
cd /repo/litway
rustc -V
cargo build --release --locked -p litway-client --bins
cargo build --release --locked -p litway-server
cargo deb --no-build -p litway-client
cargo deb --no-build -p litway-server
ls -l target/debian/litway_*_amd64.deb target/debian/litwayd_*_amd64.deb
";
    let mut command = Command::new("docker");
    command.args([
        "run",
        "--rm",
        "-v",
        &repo_mount,
        "-v",
        &cargo_mount,
        "-v",
        &target_mount,
        &image,
        "bash",
        "-euo",
        "pipefail",
        "-c",
        build_script,
    ]);
    run_checked(&mut command, "ubuntu 18.04 容器内构建")?;

    println!("== collect debs to {} ==", deb_out.display());
    let (uid, gid) = (output_trimmed("id", "-u")?, output_trimmed("id", "-g")?);
    let user = format!("{uid}:{gid}");
    let target_ro = format!("{target_volume}:/repo/litway/target:ro");
    let out_mount = format!("{}:/out", deb_out.display());
    let copy_script = "cp /repo/litway/target/debian/litway_*_amd64.deb \
        /repo/litway/target/debian/litwayd_*_amd64.deb /out/";
    let mut command = Command::new("docker");
    command.args([
        "run",
        "--rm",
        "--user",
        &user,
        "-v",
        &target_ro,
        "-v",
        &out_mount,
        &image,
        "sh",
        "-c",
        copy_script,
    ]);
    run_checked(&mut command, "拷出 deb")?;

    let collected = list_debs(&deb_out, &["litway", "litwayd"])?;
    for path in collected {
        println!("{}", path.display());
    }
    Ok(())
}

fn verify(deb_dir: Option<&str>) -> AnyResult<()> {
    let workspace = pack::workspace_dir();
    let deb_dir = match deb_dir {
        Some(path) => PathBuf::from(path),
        None => workspace.join("target").join("debian"),
    };
    let deb_dir = fs::canonicalize(&deb_dir)
        .map_err(|error| format!("deb 目录不可用 {}: {error}", deb_dir.display()))?;
    if !deb_dir.is_dir() {
        return Err(format!("不是目录：{}", deb_dir.display()).into());
    }
    // 仅检查必需的两个包，避免误把 litwayd-static 当成 litwayd。
    list_debs(&deb_dir, &["litway", "litwayd"])?;

    let versions: Vec<String> = env_or("VERSIONS", "18.04 20.04 22.04 24.04 26.04")
        .split_whitespace()
        .map(String::from)
        .collect();
    if versions.is_empty() {
        return Err("VERSIONS 为空".into());
    }

    const VERIFY_SCRIPT: &str = r#"set -euo pipefail
. /etc/os-release
echo "release=$PRETTY_NAME glibc=$(ldd --version | head -1)"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends /debs/litway_*_amd64.deb /debs/litwayd_*_amd64.deb

echo -n "litway --version: "; litway --version
echo -n "litway-ctl --version: "; litway-ctl --version
echo -n "litwayd --version: "; litwayd --version
litway --help >/dev/null

# 启动监听并确认 TCP 监听成功（2 秒后由 timeout 终止）。
log="$(timeout 2 litwayd --listen 127.0.0.1:17878 2>&1 || true)"
if ! grep -q "tcp listening" <<<"$log"; then
    echo "litwayd 启动失败：" >&2
    echo "$log" >&2
    exit 1
fi
echo "litwayd listen smoke: OK"
"#;

    let deb_mount = format!("{}:/debs:ro", deb_dir.display());
    for version in &versions {
        println!("################ ubuntu:{version}");
        let image = format!("ubuntu:{version}");
        let mut command = Command::new("docker");
        command.args([
            "run",
            "--rm",
            "-v",
            &deb_mount,
            &image,
            "bash",
            "-euo",
            "pipefail",
            "-c",
            VERIFY_SCRIPT,
        ]);
        run_checked(&mut command, &format!("ubuntu:{version} 验证"))?;
        println!("RESULT ubuntu:{version} PASS");
    }
    println!("全部发行版验证通过：{}", versions.join(" "));
    Ok(())
}

/// 列出目录中的指定包 amd64 deb；缺少任意一个包时报错。
fn list_debs(dir: &Path, packages: &[&str]) -> AnyResult<Vec<PathBuf>> {
    let entries = fs::read_dir(dir)
        .map_err(|error| format!("无法读取 deb 目录 {}: {error}", dir.display()))?;
    let mut names: Vec<String> = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();

    let mut result = Vec::new();
    for package in packages {
        let matches: Vec<&String> = names
            .iter()
            .filter(|name| pack::is_amd64_deb(package, name))
            .collect();
        if matches.is_empty() {
            return Err(format!("{} 中找不到 {package} 的 amd64 deb", dir.display()).into());
        }
        for name in matches {
            result.push(dir.join(name));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_debs_ignores_static_variant() {
        let dir = temp_dir("list");
        fs::write(dir.join("litway_0.1.0-1_amd64.deb"), b"").unwrap();
        fs::write(dir.join("litwayd_0.1.0-1_amd64.deb"), b"").unwrap();
        fs::write(dir.join("litwayd-static_0.1.0-1_amd64.deb"), b"").unwrap();
        fs::write(dir.join("litway_0.1.0-1_arm64.deb"), b"").unwrap();

        let found = list_debs(&dir, &["litway", "litwayd"]).unwrap();
        let names: Vec<String> = found
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["litway_0.1.0-1_amd64.deb", "litwayd_0.1.0-1_amd64.deb"]
        );
    }

    #[test]
    fn list_debs_requires_both_packages() {
        let dir = temp_dir("missing");
        fs::write(dir.join("litway_0.1.0-1_amd64.deb"), b"").unwrap();
        assert!(list_debs(&dir, &["litway", "litwayd"]).is_err());
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("deb-pack-test-{}-{}", std::process::id(), tag));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }
}
