//! 生成 litway 的 Windows MSI 安装包（x64 / arm64）。
//!
//! 流程参考 `litSinkNexus/wix-package`：先用 cargo 构建 `litway` 与
//! `litway-ctl`，再调用 WiX 把 `wix/` 下的 `.wxs` 编成 MSI。
//!
//! 安装内容只有两个可执行文件与 LICENSE；不创建任何快捷方式，唯一的环境
//! 集成是把安装目录追加到系统 PATH。
//!
//! 用法（在仓库根目录执行）：
//!
//! ```text
//! cargo run --manifest-path wix-package/Cargo.toml             # 构建 x64 + arm64 两个 MSI
//! cargo run --manifest-path wix-package/Cargo.toml -- x64      # 只构建 x64
//! cargo run --manifest-path wix-package/Cargo.toml -- arm64    # 只构建 arm64
//! ```
//!
//! 前置条件：安装对应 Rust target、ARM64 MSVC 工具链，以及 WiX（默认取
//! `LITWAY_WIX`/`WIX`、`%USERPROFILE%\.dotnet\tools\wix.exe` 或 PATH 中的
//! `wix`）。输出在 `litway/` workspace 的 `target/litway-<version>-<arch>.msi`。

use std::env;
use std::error::Error;
use std::fs;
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
    let repo_root = manifest_dir
        .parent()
        .ok_or("wix-package 必须位于 litway 仓库内")?
        .to_path_buf();
    // litway 的 cargo workspace 位于仓库根目录的 litway/ 子目录。
    let workspace = repo_root.join("litway");
    let wix_dir = manifest_dir.join("wix");
    let license = repo_root.join("LICENSE");
    let version = workspace_version(&workspace.join("Cargo.toml"))?;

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
            &version,
            &upgrade_code,
            &output,
        )?;
        println!("已生成 {}", output.display());
    }

    Ok(())
}

/// 从 litway workspace 的 Cargo.toml 读取 `[workspace.package]` 版本号。
fn workspace_version(manifest: &Path) -> Result<String, Box<dyn Error>> {
    let text = fs::read_to_string(manifest)?;
    let mut in_workspace_package = false;
    for line in text.lines() {
        let line = line.trim();
        if line == "[workspace.package]" {
            in_workspace_package = true;
            continue;
        }
        if !in_workspace_package {
            continue;
        }
        if line.starts_with('[') {
            break;
        }
        if let Some(rest) = line.strip_prefix("version = ") {
            let version = rest.trim().trim_matches('"');
            if !version.is_empty() {
                return Ok(version.to_string());
            }
        }
    }
    Err(format!(
        "{} 中缺少 [workspace.package] version",
        manifest.display()
    )
    .into())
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
    println!(
        "== WiX {arch}（{}）→ {} ==",
        wix.display(),
        output.display()
    );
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
        .status()
        .map_err(|error| format!("无法执行 {}: {error}", wix.display()))?;
    if !status.success() {
        return Err(format!("WiX 构建 {arch} 失败（{}）", wix.display()).into());
    }
    Ok(())
}

/// 查找 wix 可执行文件。
///
/// 注意：Windows 上 WiX v3 的安装程序会设置 `WIX` 环境变量为**安装目录**
/// （例如 `C:\Program Files (x86)\WiX Toolset v3.11\`），直接把它当程序
/// 路径会得到 “program path has no file name”。因此：
/// 优先 `LITWAY_WIX`（显式文件）和 dotnet global tool，最后才看 `WIX`，
/// 且目录形式只接受其中的 `wix.exe`。
fn wix_binary() -> PathBuf {
    let explicit = env::var_os("LITWAY_WIX")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty());
    let home_tool = env::var_os("USERPROFILE").map(|home| {
        Path::new(&home)
            .join(".dotnet")
            .join("tools")
            .join("wix.exe")
    });
    let wix_env = env::var_os("WIX")
        .map(PathBuf::from)
        .filter(|path| !path.as_os_str().is_empty());
    pick_wix(explicit, home_tool, wix_env)
}

fn pick_wix(
    explicit: Option<PathBuf>,
    home_tool: Option<PathBuf>,
    wix_env: Option<PathBuf>,
) -> PathBuf {
    if let Some(path) = explicit {
        return path;
    }
    if let Some(path) = home_tool
        && path.is_file()
    {
        return path;
    }
    if let Some(path) = wix_env {
        if path.is_file() {
            return path;
        }
        let candidate = path.join("wix.exe");
        if candidate.is_file() {
            return candidate;
        }
    }
    PathBuf::from("wix")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);

    fn temp_dir() -> PathBuf {
        let dir = env::temp_dir().join(format!(
            "wix-package-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn explicit_wix_wins() {
        let path = PathBuf::from("/opt/wix");
        assert_eq!(
            pick_wix(Some(path.clone()), Some(PathBuf::from("/home/x/wix.exe")), None),
            path
        );
    }

    #[test]
    fn dotnet_tool_preferred_over_wix_env() {
        let dir = temp_dir();
        let tool = dir.join("wix.exe");
        std::fs::write(&tool, b"").unwrap();
        let env_dir = dir.join("v3");
        std::fs::create_dir_all(&env_dir).unwrap();
        assert_eq!(pick_wix(None, Some(tool.clone()), Some(env_dir)), tool);
    }

    #[test]
    fn wix_env_directory_resolves_wix_exe() {
        let dir = temp_dir();
        let candidate = dir.join("wix.exe");
        std::fs::write(&candidate, b"").unwrap();
        assert_eq!(pick_wix(None, None, Some(dir.clone())), candidate);
    }

    #[test]
    fn wix_env_directory_without_exe_falls_back_to_path() {
        let dir = temp_dir();
        assert_eq!(
            pick_wix(None, None, Some(dir)),
            PathBuf::from("wix"),
            "目录里没有 wix.exe 时不应把目录当程序"
        );
    }

    #[test]
    fn wix_env_file_is_used() {
        let dir = temp_dir();
        let file = dir.join("wix.exe");
        std::fs::write(&file, b"").unwrap();
        assert_eq!(pick_wix(None, None, Some(file.clone())), file);
    }

    #[test]
    fn workspace_version_parsed() {
        let dir = temp_dir();
        let manifest = dir.join("Cargo.toml");
        std::fs::write(
            &manifest,
            r#"[workspace]
members = ["client"]

[workspace.package]
version = "1.2.3"
edition = "2024"
"#,
        )
        .unwrap();
        assert_eq!(workspace_version(&manifest).unwrap(), "1.2.3");
    }

    #[test]
    fn workspace_version_missing_errors() {
        let dir = temp_dir();
        let manifest = dir.join("Cargo.toml");
        std::fs::write(&manifest, "[workspace]\nmembers = []\n").unwrap();
        assert!(workspace_version(&manifest).is_err());
    }
}
