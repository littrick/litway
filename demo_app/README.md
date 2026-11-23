# litway-demo（gpui_demo）

联调用的 GPUI APP。**独立运行**：只需要 server 提供的 Wayland socket
（`WAYLAND_DISPLAY` + `XDG_RUNTIME_DIR`）和音频 socket（`PULSE_SERVER`），
不向 server 读取任何配置。

## 提供的信号

- **视频**：GPUI 动画窗口持续重绘（移动色块、扫描线、HUD），供 server
  采集编码；HUD 显示自己的 surface 分辨率和实测渲染帧率。
- **音频**：`pacat` 子进程循环播放 440/554/659/880Hz 测试音（48kHz、
  s16le、双声道），经 PulseAudio 输出到默认 sink，server 从 monitor 采集。
- **进程**：`pacat` 是子进程；另外每 10 秒 spawn 一个 shell worker 打印
  PID 心跳，用来验证 server 的进程创建和 stdio 转发。

## HUD

左上信息面板：

```text
litway gpui demo · window 1/1
push surface 1280×720 · render 30 fps · frame 168 · 5.9s
audio 48000 Hz · s16le · stereo · sine 880 Hz · volume 47% · playing
audio socket: unix:/audio/native
started with 1 window(s)
```

| 元素 | 说明 |
| --- | --- |
| 信息面板 | surface 分辨率、实测渲染 fps、帧号；音频格式/频率/音量/PulseAudio socket |
| 二十面体 | 绕三轴随机速度旋转的线框多面体 |
| New window | 新建一个同样的窗口（共享音频状态） |
| Fork process | 用 `current_exe` + 原参数 fork 一个同样的进程 |
| 文字输入框 | 点击后输入（窗口创建时已自动聚焦） |
| Audio 按钮 | 播放 / 暂停（暂停时输出静音，stream 保持） |
| 音量条 | 0–100%，按住拖动实时改变正弦幅度 |
| App max / App full / App min | APP 侧窗口控制：从 APP 发起 xdg_toplevel 最大化/真全屏/最小化；server 透传给 client，client 应用后回报实际状态，server 再 configure 回 APP |

快捷键：`F5` 最大化、`F6` 真全屏、`F7` 最小化（和 HUD 按钮等价）。
HUD 的 `app window` 显示 APP 自己收到的窗口状态，可用来验证
APP → server → client → server → APP 的双向同步。

## 构建

```sh
cargo build --release -p litway-demo --bin gpui_demo
```

## 运行（由 litway client `Launch` 启动，推荐）

client 会把它放进自己的 session compositor（指针/键盘输入只对该
compositor 生效）：

```sh
litway-client run --connect 127.0.0.1:7878 --audio on \
    -- /work/target/release/gpui_demo --width 960 --height 540
```

独立手动启动（只能看画面，点击/键盘不会生效，因为输入被发给 client 的
session compositor）：

```sh
WAYLAND_DISPLAY=litway-0 XDG_RUNTIME_DIR=/run/user/1000 \
    ./target/release/gpui_demo --width 960 --height 540 --windows 1
```

参数：

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--width` / `--height` | 960 / 540 | 窗口尺寸（compositor 可能按输出 size 调整） |
| `--windows` | 1 | 启动时打开的窗口数 |
| `--title` | `litway gpui demo` | 窗口标题前缀 |
| `--no-audio` | 关 | 不启动 `pacat` |

依赖：`pulseaudio-utils`（提供 `pacat`）；没有 `/dev/dri` 时自动使用
Lavapipe 软件 Vulkan。

## 验证音频链路

```sh
LITWAY_PROBE_ADDR=<server>:7878 LITWAY_PROBE_OPUS=0 \
    cargo test -p litway-client --test audio_probe -- --ignored --nocapture
```
