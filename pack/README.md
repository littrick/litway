# pack（wix-pack / deb-pack）

同一个 crate 提供两个打包工具（不同 bin）：

- `wix-pack`：生成 litway 的 Windows MSI 安装包（x64 / arm64）
- `deb-pack`：在 Ubuntu 18.04 容器内构建 `litway`/`litwayd` 的 deb，
  并在 Ubuntu 18.04–26.04 容器内验证安装与启动

## 安装内容

- `litway.exe`（帧客户端）
- `litway-ctl.exe`（本地监控/控制）
- `LICENSE`
- **不创建任何快捷方式**（开始菜单、桌面都没有）
- 唯一的环境集成：把安装目录追加到**系统 PATH**（卸载时移除）

默认安装目录：`C:\Program Files\litway`。

## 前置条件

1. Rust targets：

   ```sh
   rustup target add x86_64-pc-windows-msvc aarch64-pc-windows-msvc
   ```

2. Visual Studio 2022 的 ARM64 生成工具（openh264 的 C 代码需要
   `Hostx64/arm64/cl.exe` 与 `lib/arm64`）。

3. WiX Toolset v6（dotnet global tool）：

   ```sh
   dotnet tool install -g wix
   ```

   `wix` 不在 PATH 时可用环境变量指定（必须是 `wix.exe` 文件路径）：

   ```sh
   set LITWAY_WIX=%USERPROFILE%\.dotnet\tools\wix.exe
   ```

   查找顺序：`LITWAY_WIX` → `%USERPROFILE%\.dotnet\tools\wix.exe` →
   `WIX`（仅文件，或包含 `wix.exe` 的目录）→ PATH 中的 `wix`。
   Windows 上 WiX v3 会把 `WIX` 设为**安装目录**，不能直接当程序路径使用。

## Windows MSI 构建

在仓库根目录执行：

```sh
# 两个架构
cargo run --manifest-path pack/Cargo.toml --bin wix-pack

# 只构建其中一个
cargo run --manifest-path pack/Cargo.toml --bin wix-pack -- x64
cargo run --manifest-path pack/Cargo.toml --bin wix-pack -- arm64
```

输出（`litway/` workspace 的 target 目录，版本号取 litway workspace 版本）：

```text
litway/target/litway-0.1.0-x64.msi
litway/target/litway-0.1.0-arm64.msi
```

## 验证

```sh
# 解包检查文件与表
wix msi decompile -x out -o out/out.wxs litway/target/litway-0.1.0-x64.msi
wix msi validate litway/target/litway-0.1.0-x64.msi
```

已确认：

- Summary Template：`x64;0` / `Arm64;0`
- MSI 内 `litway.exe` / `litway-ctl.exe` 分别为 PE x86-64 / Aarch64
- `Environment` 表：`PATH`，`Action=set`，`Part=last`，`System=yes`
- 没有 `Shortcut` 表/快捷方式组件

## Ubuntu deb 构建与验证

需要本机有 Docker。构建镜像的 Dockerfile 位于
`pack/deb/ubuntu18/Dockerfile`。

```sh
# 在 Ubuntu 18.04 容器内构建，产出到 litway/target/debian/
cargo run --manifest-path pack/Cargo.toml --bin deb-pack -- build

# 在 Ubuntu 18.04–26.04 容器内安装并验证
cargo run --manifest-path pack/Cargo.toml --bin deb-pack -- verify
```

`build` 可选环境变量：`IMAGE`、`CARGO_VOLUME`、`TARGET_VOLUME`、
`DEB_OUT`、`REBUILD_IMAGE=1`，以及镜像源
`RUSTUP_DIST_SERVER`、`RUSTUP_UPDATE_ROOT`、`CARGO_MIRROR`、
`UBUNTU_MIRROR`、`LIBVA_HEADERS_VERSION`。
`verify` 可用 `VERSIONS="18.04 24.04"` 覆盖测试版本列表，或传入
`verify <deb目录>`。

## 说明

- `x64` 指 64 位 x86（`x86_64-pc-windows-msvc`）；当前没有 32 位 x86 构建。
- 安装包是 per-machine，安装/卸载需要管理员权限。
- 两个架构使用不同的 UpgradeCode，可独立升级；不建议在同一系统同时安装。
