//! litway 打包工具公共模块。
//!
//! 同一个 crate 提供两个 bin：
//! - `wix-pack`：生成 Windows MSI 安装包；
//! - `deb-pack`：在 Ubuntu 18.04 容器内构建并验证 `litway`/`litwayd` deb。

use std::path::PathBuf;

/// 当前 crate 目录（编译期确定）。
pub fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// 仓库根目录（crate 的上一级）。
pub fn repo_root() -> PathBuf {
    manifest_dir()
        .parent()
        .expect("pack 必须位于 litway 仓库根目录下")
        .to_path_buf()
}

/// litway 的 Cargo workspace 目录（`<repo>/litway`）。
pub fn workspace_dir() -> PathBuf {
    repo_root().join("litway")
}

/// Ubuntu 18.04 deb 构建镜像的 Dockerfile 所在目录。
pub fn deb_dockerfile_dir() -> PathBuf {
    manifest_dir().join("deb").join("ubuntu18")
}

/// 判断文件名是否为指定包的 amd64 deb。
pub fn is_amd64_deb(package: &str, file_name: &str) -> bool {
    let prefix = format!("{package}_");
    file_name.starts_with(&prefix) && file_name.ends_with("_amd64.deb")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_paths() {
        let manifest = manifest_dir();
        assert_eq!(repo_root(), manifest.parent().unwrap());
        assert_eq!(workspace_dir(), repo_root().join("litway"));
        assert_eq!(deb_dockerfile_dir(), manifest.join("deb/ubuntu18"));
    }

    #[test]
    fn matches_amd64_deb() {
        assert!(is_amd64_deb("litway", "litway_0.1.0-1_amd64.deb"));
        assert!(is_amd64_deb("litwayd", "litwayd_0.1.0-1_amd64.deb"));
        assert!(!is_amd64_deb("litwayd", "litwayd-static_0.1.0-1_amd64.deb"));
        assert!(!is_amd64_deb("litway", "litway_0.1.0-1_arm64.deb"));
    }
}
