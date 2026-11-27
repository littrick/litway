//! 编译期平台限制：litway-video 只作为 litway-server 的依赖，仅支持 Linux。
//!
//! 依赖 libva/Vulkan/dmabuf 等 Linux 专属设施；其他 target 直接构建失败。

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" {
        panic!(
            "litway-video 是 litway-server 的依赖，仅支持 Linux target（当前 target_os = {}）",
            target_os
        );
    }
}
