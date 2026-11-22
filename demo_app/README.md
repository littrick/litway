# litway-demo（gpui_demo）

联调用的 GPUI APP：一个进程同时提供

- **视频**：GPUI 动画窗口（移动色块、扫描线、帧号），供 server 采集编码；
- **音频**：`pacat` 子进程循环播放 440/554/659/880Hz 测试音，经 PulseAudio
  输出到默认 sink，server 从 monitor 采集后推给 client；
- **进程创建**：`pacat` 是子进程，另外每 10 秒 spawn 一个 shell worker 打印
  PID 心跳，用来验证 server 的进程创建和 stdio 转发；
- **多窗口**：`--windows N` 一次打开 N 个窗口。

## 构建

```sh
cargo build --release -p litway-demo --bin gpui_demo
```

## 运行（与 litway-server 同一台机器）

```sh
WAYLAND_DISPLAY=litway-0 XDG_RUNTIME_DIR=/run/user/1000 \
    ./target/release/gpui_demo --width 960 --height 540 --windows 1
```

参数：

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--width` / `--height` | 960 / 540 | 窗口尺寸 |
| `--windows` | 1 | 同时打开的窗口数 |
| `--title` | `litway gpui demo` | 窗口标题前缀 |
| `--no-audio` | 关 | 不启动 `pacat` |

依赖：`pulseaudio-utils`（提供 `pacat`）；没有 `/dev/dri` 时自动使用
Lavapipe 软件 Vulkan。

## 验证音频链路

```sh
LITWAY_PROBE_ADDR=<server>:7878 LITWAY_PROBE_OPUS=0 \
    cargo test -p litway-client --test audio_probe -- --ignored --nocapture
```
