# litway fork of vacc-vaapi-encode

Upstream: https://github.com/andreytkachenko/vacc
Version: 0.1.2 (`vacc-vaapi-encode`)
License: MIT OR Apache-2.0 (upstream crate metadata)

litway 的改动：

- coded buffer 池：复用 `VAEncCodedBufferType`，避免 4K 每帧分配/释放 ~16.7MB；
- H.264 `level_idc` 按分辨率和帧率计算（修复 4K/1080p60 固定 level 3.1）；
- 延迟 sync 流水线与统一 `submit_picture`（P2.2）；
- VPP（`VAProfileNone`/`VideoProc`）：新增 `encode_va_surface`，把已有
  VA surface 的 RGB 帧在 GPU 上转成 NV12 后编码；直接调用原始 libva，
  保证 pipeline 参数/region 存活到 `vaEndPicture`（P3）；
- `pub use libva` 供集成测试构造/读取 surface。

本目录只包含上游 0.1.2 的 `src/`、`tests/` 和 `Cargo.toml`；未修改
`vacc-libva`/`vacc-core`。上游版权归 Andrey Tkachenko 等贡献者。
