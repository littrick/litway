//! 编译期平台限制：litway-server 只在 Linux 上有效。
//!
//! Cargo 不提供“按 target_os 排除 package”的配置项；在 build script
//! 里检查 `CARGO_CFG_TARGET_OS` 是最接近 manifest 级别的做法，构建其他
//! target 时直接失败并给出明确原因。

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "linux" {
        panic!(
            "litway-server 仅支持 Linux target（当前 target_os = {}）",
            target_os
        );
    }
}
