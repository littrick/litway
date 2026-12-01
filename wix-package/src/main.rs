//! 生成 litway 的 Windows MSI 安装包（x64 / arm64）。
//!
//! 流程参考 `litSinkNexus/wix-package`：先用 cargo 构建 `litway` 与
//! `litway-ctl`，再调用 WiX 把 `wix/` 下的 `.wxs` 编成 MSI。
//!
//! 安装内容只有两个可执行文件与 LICENSE；不创建任何快捷方式，唯一的环境
//! 集成是把安装目录追加到系统 PATH。
//!
//! 用法：
//!
//! ```text
//! cargo run -p wix-package             # 构建 x64 + arm64 两个 MSI
//! cargo run -p wix-package -- x64      # 只构建 x64
//! cargo run -p wix-package -- arm64    # 只构建 arm64
//! ```
//!
//! 前置条件：安装对应 Rust target、ARM64 MSVC 工具链，以及 WiX（默认取
//! `LITWAY_WIX`/`WIX`、`%USERPROFILE%\.dotnet\tools\wix.exe` 或 PATH 中的
//! `wix`）。输出在 workspace 的 `target/litway-<version>-<arch>.msi`。

use std::env;
use std::error::Error;
use std::path::{Path, PathBuf};
use std::process::Command;

const APP_NAME: &str = "litway";
const MANUFACTURER: &str = "littrick";

/// (MSI 架构名, Rust target triple)
const TARGETS: &[(&str, &str)] = &[
    ("x64", "x86_64-pc-windows-msvc"),
    ("arm64", "aarch64-pc-windows-msvc"),
];

fn main() -> Result<(), Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR")?);
    let workspace = manifest_dir
        .parent()
        .ok_or("wix-package 必须位于 cargo workspace 内")?
        .to_path_buf();
    let wix_dir = manifest_dir.join("wix");
    let license = workspace.join("LICENSE");
    let version = env!("CARGO_PKG_VERSION");

    let selected: Vec<(&str, &str)> = match env::args().nth(1).as_deref() {
        None | Some("all") => TARGETS.to_vec(),
        Some("x64") => vec![TARGETS[0]],
        Some("arm64") => vec![TARGETS[1]],
        Some(other) => {
            return Err(format!("未知架构 {other:?}（可选 x64 / arm64 / all）").into());
        }
    };

    if !license.exists() {
        return Err(format!("缺少 LICENSE：{}", license.display()).into());
    }

    for (arch, triple) in selected {
        build_client(&workspace, triple)?;

        let bin_dir = workspace.join("target").join(triple).join("release");
        for exe in ["litway.exe", "litway-ctl.exe"] {
            let path = bin_dir.join(exe);
            if !path.exists() {
                return Err(format!("缺少构建产物：{}", path.display()).into());
            }
        }

        // UpgradeCode 必须跨版本稳定；不同架构各用一个，避免同一台机器
        // 安装两个架构时互相触发 major upgrade。
        let upgrade_code = uuid::Uuid::new_v5(
            &uuid::Uuid::NAMESPACE_X500,
            format!("{APP_NAME}-{arch}").as_bytes(),
        )
        .to_string();

        let output = workspace
            .join("target")
            .join(format!("{APP_NAME}-{version}-{arch}.msi"));
        wix_build(
            &wix_dir,
            arch,
            &bin_dir,
            &license,
            version,
            &upgrade_code,
            &output,
        )?;
        println!("已生成 {}", output.display());
    }

    Ok(())
}

fn build_client(workspace: &Path, triple: &str) -> Result<(), Box<dyn Error>> {
    println!("== 构建 litway / litway-ctl（{triple}）==");
    let status = Command::new("cargo")
        .args([
            "build",
            "--release",
            "-p",
            "litway-client",
            "--bin",
            "litway",
            "--bin",
            "litway-ctl",
            "--target",
            triple,
        ])
        .current_dir(workspace)
        .status()?;
    if !status.success() {
        return Err(format!("cargo build --target {triple} 失败").into());
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn wix_build(
    wix_dir: &Path,
    arch: &str,
    bin_dir: &Path,
    license: &Path,
    version: &str,
    upgrade_code: &str,
    output: &Path,
) -> Result<(), Box<dyn Error>> {
    let wix = wix_binary();
    println!("== WiX {arch} → {} ==", output.display());
    let status = Command::new(&wix)
        .current_dir(wix_dir)
        .args(["build", "package.wxs", "directories.wxs"])
        .args(["-arch", arch])
        .args(["-d", &format!("BinDir={}", bin_dir.display())])
        .args(["-d", &format!("LicenseFile={}", license.display())])
        .args(["-d", &format!("AppVersion={version}")])
        .args(["-d", &format!("Manufacturer={MANUFACTURER}")])
        .args(["-d", &format!("UpgradeCode={upgrade_code}")])
        .args(["-o", &output.to_string_lossy()])
        .status()?;
    if !status.success() {
        return Err(format!("WiX 构建 {arch} 失败").into());
    }
    Ok(())
}

/// 查找 wix 可执行文件：`LITWAY_WIX`/`WIX` > dotnet global tool > PATH。
fn wix_binary() -> PathBuf {
    for key in ["LITWAY_WIX", "WIX"] {
        if let Ok(path) = env::var(key)
            && !path.is_empty()
        {
            return PathBuf::from(path);
        }
    }
    if let Ok(home) = env::var("USERPROFILE") {
        let candidate = Path::new(&home)
            .join(".dotnet")
            .join("tools")
            .join("wix.exe");
        if candidate.exists() {
            return candidate;
        }
    }
    PathBuf::from("wix")
}
