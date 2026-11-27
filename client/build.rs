//! 编译期平台限制：litway-client 支持 Windows 与 Linux。
//!
//! 其他 target 明确拒绝，避免出现半可用的构建。

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" && target_os != "windows" {
        panic!(
            "litway-client 仅支持 Windows 与 Linux target（当前 target_os = {}）",
            target_os
        );
    }
}
