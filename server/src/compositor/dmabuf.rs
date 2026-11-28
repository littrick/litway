//! `zwp_linux_dmabuf_v1`：LINEAR mmap 与 EGL tiled/多 plane 导入。
//!
//! - v4 客户端通过 `zwp_linux_dmabuf_feedback_v1` 获取格式表（memfd）、
//!   主设备与单个 tranche；v1-v3 使用 format/modifier announce 事件；
//! - LINEAR（或 legacy INVALID）走 mmap + poll/cache sync；
//! - 其余已广告的 modifier（tiled/CCS 多 plane）保留 plane fd，在 commit
//!   时交给 EGL importer 读回（仅非 musl 构建）；
//! - params 的可变状态放在 `CompositorState`（递增 slot 为键），Dispatch
//!   的 UserData 只保存 slot，避开 rustc 1.93 的 ObjectId/Mutex ICE。

use std::ffi::CString;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use memmap2::{Mmap, MmapOptions};
use wayland_protocols::wp::linux_dmabuf::zv1::server::{
    zwp_linux_buffer_params_v1, zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1,
};
use wayland_server::protocol::wl_buffer;
use wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
};

use litway_protocol::PixelFormat;
use litway_protocol::codec::MAX_DIMENSION;
use litway_video::{DmaBufFrame, DmaBufPlane};

use super::shm::Layout;
use super::state::CompositorState;

/// DRM fourcc：ARGB8888 / XRGB8888 / ABGR8888 / XBGR8888。
const FOURCC_ARGB8888: u32 = 0x3432_5241;
const FOURCC_XRGB8888: u32 = 0x3432_5258;
const FOURCC_ABGR8888: u32 = 0x3432_4241;
const FOURCC_XBGR8888: u32 = 0x3432_4258;

/// 只支持线性布局。
const DRM_FORMAT_MOD_LINEAR: u64 = 0;
/// legacy：客户端未显式使用 modifier；仍尝试按线性映射。
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

const SUPPORTED_FORMATS: [(u32, PixelFormat); 4] = [
    (FOURCC_ARGB8888, PixelFormat::Argb8888),
    (FOURCC_XRGB8888, PixelFormat::Xrgb8888),
    (FOURCC_ABGR8888, PixelFormat::Abgr8888),
    (FOURCC_XBGR8888, PixelFormat::Xbgr8888),
];

/// 当前实际可导入的 `(fourcc, modifier)`；LINEAR 始终可用。
///
/// 零拷贝（VA-API 直接导入）只支持 LINEAR：iHD 对 tiled/CCS RGB 的
/// DRM_PRIME_2 导入会静默产生错误像素（实测绿色竖条纹）。开启零拷贝时
/// 只广告 LINEAR，其余情况保持原来的 EGL/CPU 路径。
pub(super) fn advertised_modifiers(state: &CompositorState) -> Vec<(u32, u64)> {
    // musl 构建没有 EGL，state 不参与格式计算。
    #[cfg(target_env = "musl")]
    let _ = state;
    let zero_copy = state.registry.zero_copy();
    let mut pairs = Vec::new();
    for (fourcc, _) in SUPPORTED_FORMATS {
        pairs.push((fourcc, DRM_FORMAT_MOD_LINEAR));
        #[cfg(not(target_env = "musl"))]
        if !zero_copy
            && let Some(egl) = &state.egl
        {
            for &(format, modifier) in &egl.capabilities().modifiers {
                if format == fourcc && modifier != DRM_FORMAT_MOD_LINEAR {
                    pairs.push((fourcc, modifier));
                }
            }
        }
    }
    pairs.sort_unstable();
    pairs.dedup();
    pairs
}

impl Dispatch<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        _request: zwp_linux_dmabuf_feedback_v1::Request,
        _data: &(),
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

/// 发送一次完整的 feedback（format_table + main_device + 单个 tranche）。
fn send_feedback(
    feedback: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
    pairs: &[(u32, u64)],
) {
    if let Some((fd, size)) = create_format_table(pairs) {
        feedback.format_table(fd.as_fd(), size);
    }
    let device = main_device();
    feedback.main_device(device.clone());
    feedback.tranche_target_device(device);
    let mut indices = Vec::with_capacity(pairs.len() * 2);
    for index in 0..pairs.len() as u16 {
        indices.extend_from_slice(&index.to_ne_bytes());
    }
    feedback.tranche_formats(indices);
    feedback.tranche_done();
    feedback.done();
}

/// 主设备 dev_t（native endian 的 8 字节数组）；找不到 DRM 节点时用 0。
fn main_device() -> Vec<u8> {
    use std::os::unix::fs::MetadataExt;
    for path in ["/dev/dri/renderD128", "/dev/dri/card0"] {
        if let Ok(metadata) = std::fs::metadata(path) {
            return metadata.rdev().to_ne_bytes().to_vec();
        }
    }
    vec![0; 8]
}

/// 把 (format, modifier) 列表写成 16 字节一项的 memfd。
fn create_format_table(pairs: &[(u32, u64)]) -> Option<(OwnedFd, u32)> {
    let name = CString::new("litway-dmabuf-feedback").ok()?;
    let fd = unsafe { nix::libc::memfd_create(name.as_ptr(), 1) };
    if fd < 0 {
        return None;
    }
    // SAFETY：fd 由 memfd_create 返回，所有权转交给 File。
    let mut file = unsafe { File::from_raw_fd(fd) };
    for (format, modifier) in pairs {
        file.write_all(&format.to_ne_bytes()).ok()?;
        file.write_all(&[0u8; 4]).ok()?;
        file.write_all(&modifier.to_ne_bytes()).ok()?;
    }
    // 客户端的 read 型消费者从 offset 0 读取；mmap 不受影响。
    file.seek(SeekFrom::Start(0)).ok()?;
    Some((file.into(), (pairs.len() as u32) * 16))
}

pub(super) fn create_globals(handle: &DisplayHandle) {
    // v4 = feedback 对象；v3 及以下使用 format/modifier 事件。
    handle.create_global::<CompositorState, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()>(4, ());
}

impl GlobalDispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for CompositorState {
    fn bind(
        state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let dmabuf = data_init.init(resource, ());
        let version = dmabuf.version();
        let modifiers = advertised_modifiers(state);
        // v4 客户端通过 feedback 获取格式；只有 v1-v3 需要 announce 事件。
        if version < 4 {
            for (fourcc, _) in SUPPORTED_FORMATS {
                if version >= 3 {
                    for &(format, modifier) in &modifiers {
                        if format == fourcc {
                            dmabuf.modifier(
                                fourcc,
                                (modifier >> 32) as u32,
                                (modifier & 0xffff_ffff) as u32,
                            );
                        }
                    }
                } else {
                    dmabuf.format(fourcc);
                }
            }
        }
        tracing::debug!(
            version,
            modifiers = modifiers.len(),
            "linux-dmabuf global bound"
        );
    }
}

impl Dispatch<zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1, ()> for CompositorState {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        request: zwp_linux_dmabuf_v1::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwp_linux_dmabuf_v1::Request::CreateParams { params_id } => {
                let slot = state.dmabuf_slot.fetch_add(1, Ordering::Relaxed);
                state
                    .dmabuf_params
                    .lock()
                    .expect("dmabuf params poisoned")
                    .insert(slot, DmabufParams::default());
                data_init.init(params_id, Arc::new(ParamsData { slot }));
            }
            zwp_linux_dmabuf_v1::Request::GetDefaultFeedback { id } => {
                let feedback = data_init.init(id, ());
                send_feedback(&feedback, &advertised_modifiers(state));
            }
            zwp_linux_dmabuf_v1::Request::GetSurfaceFeedback { id, .. } => {
                let feedback = data_init.init(id, ());
                send_feedback(&feedback, &advertised_modifiers(state));
            }
            _ => {}
        }
    }
}

/// params 对象在 `CompositorState.dmabuf_params` 中的 slot。
struct ParamsData {
    slot: u64,
}

/// 单个 params 对象收集到的 plane 与使用状态。
#[derive(Default)]
pub(super) struct DmabufParams {
    planes: Vec<Plane>,
    used: bool,
}

pub(super) struct Plane {
    fd: i32,
    plane_idx: u32,
    offset: u32,
    stride: u32,
    modifier: u64,
}

impl Drop for DmabufParams {
    fn drop(&mut self) {
        // 未被 create 取走的 fd 在 params 销毁时关闭，避免泄漏。
        for plane in &mut self.planes {
            if plane.fd >= 0 {
                let fd = std::mem::replace(&mut plane.fd, -1);
                // SAFETY：fd 所有权仍在 params 手里。
                unsafe {
                    drop(<std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd));
                }
            }
        }
    }
}

impl Dispatch<zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1, Arc<ParamsData>>
    for CompositorState
{
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        request: zwp_linux_buffer_params_v1::Request,
        data: &Arc<ParamsData>,
        handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            zwp_linux_buffer_params_v1::Request::Add {
                fd,
                plane_idx,
                offset,
                stride,
                modifier_hi,
                modifier_lo,
            } => {
                let modifier = (u64::from(modifier_hi) << 32) | u64::from(modifier_lo);
                let mut params = state.dmabuf_params.lock().expect("dmabuf params poisoned");
                let entry = params.entry(data.slot).or_default();
                if entry.used {
                    tracing::warn!("dmabuf params 已使用，忽略 add");
                    return;
                }
                entry.planes.push(Plane {
                    fd: fd.into_raw_fd(),
                    plane_idx,
                    offset,
                    stride,
                    modifier,
                });
            }
            zwp_linux_buffer_params_v1::Request::Create {
                width,
                height,
                format,
                flags,
            } => {
                let entry = state
                    .dmabuf_params
                    .lock()
                    .expect("dmabuf params poisoned")
                    .remove(&data.slot);
                let flags = flags_value(flags);
                let advertised = advertised_modifiers(state);
                let parsed = entry.ok_or("params not found").and_then(|mut params| {
                    build_buffer(&mut params, width, height, format, flags, &advertised)
                });
                match parsed {
                    Ok(import) => {
                        // create 的 wl_buffer 由服务端创建，并通过 created 事件下发。
                        match client.create_resource::<wl_buffer::WlBuffer, Arc<DmabufData>, Self>(
                            handle,
                            1,
                            Arc::new(import),
                        ) {
                            Ok(buffer) => resource.created(&buffer),
                            Err(error) => {
                                tracing::warn!(?error, "dmabuf create_resource failed");
                                resource.failed();
                            }
                        }
                    }
                    Err(reason) => {
                        tracing::debug!(reason, "dmabuf create failed");
                        resource.failed();
                    }
                }
            }
            zwp_linux_buffer_params_v1::Request::CreateImmed {
                width,
                height,
                format,
                flags,
                buffer_id,
            } => {
                let entry = state
                    .dmabuf_params
                    .lock()
                    .expect("dmabuf params poisoned")
                    .remove(&data.slot);
                let flags = flags_value(flags);
                let advertised = advertised_modifiers(state);
                let parsed = entry.ok_or("params not found").and_then(|mut params| {
                    build_buffer(&mut params, width, height, format, flags, &advertised)
                });
                let (import, failed) = match parsed {
                    Ok(import) => (import, false),
                    Err(reason) => {
                        tracing::debug!(reason, "dmabuf create_immed failed");
                        (DmabufData::failed(), true)
                    }
                };
                // create_immed 没有 created 事件，但必须初始化 wl_buffer。
                let _ = data_init.init(buffer_id, Arc::new(import));
                if failed {
                    resource.failed();
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: wayland_server::backend::ClientId,
        _resource: &zwp_linux_buffer_params_v1::ZwpLinuxBufferParamsV1,
        data: &Arc<ParamsData>,
    ) {
        state
            .dmabuf_params
            .lock()
            .expect("dmabuf params poisoned")
            .remove(&data.slot);
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<DmabufData>> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_buffer::WlBuffer,
        _request: wl_buffer::Request,
        _data: &Arc<DmabufData>,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

/// 已导入（或导入失败）的 dmabuf buffer。
pub(super) struct DmabufData {
    /// LINEAR mmap 路径：保持 fd 存活并做 fence wait/cache sync。
    file: Option<File>,
    map: Option<Mmap>,
    /// EGL 路径（tiled 等）：保留 plane fd，在 commit 时导入。
    planes: Vec<EglPlane>,
    // 只在非 musl 的 EGL 读回路径使用。
    #[cfg_attr(target_env = "musl", allow(dead_code))]
    fourcc: u32,
    offset: usize,
    width: usize,
    height: usize,
    stride: usize,
    format: Option<PixelFormat>,
}

#[cfg_attr(target_env = "musl", allow(dead_code))]
struct EglPlane {
    file: File,
    offset: u32,
    stride: u32,
    modifier: u64,
}

impl DmabufData {
    fn failed() -> Self {
        Self {
            file: None,
            map: None,
            planes: Vec::new(),
            fourcc: 0,
            offset: 0,
            width: 0,
            height: 0,
            stride: 0,
            format: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn imported(
        fourcc: u32,
        file: File,
        map: Mmap,
        offset: usize,
        width: usize,
        height: usize,
        stride: usize,
        format: PixelFormat,
    ) -> Self {
        Self {
            file: Some(file),
            map: Some(map),
            planes: Vec::new(),
            fourcc,
            offset,
            width,
            height,
            stride,
            format: Some(format),
        }
    }

    fn egl_import(
        fourcc: u32,
        planes: Vec<EglPlane>,
        width: usize,
        height: usize,
        format: PixelFormat,
    ) -> Self {
        Self {
            file: None,
            map: None,
            offset: planes
                .first()
                .map(|plane| plane.offset as usize)
                .unwrap_or(0),
            stride: planes
                .first()
                .map(|plane| plane.stride as usize)
                .unwrap_or(0),
            planes,
            fourcc,
            width,
            height,
            format: Some(format),
        }
    }

    pub(super) fn dimensions(&self) -> (u32, u32) {
        (self.width as u32, self.height as u32)
    }

    pub(super) fn has_map(&self) -> bool {
        self.map.is_some()
    }

    pub(super) fn plane_count(&self) -> usize {
        self.planes.len()
    }

    /// 复制出硬件编码器可直接导入的 plane 描述。
    ///
    /// fd 用 `try_clone` 复制，描述的生命周期与 `DmabufData` 独立：后者
    /// 随 wl_buffer 销毁，描述随编码完成释放。导入失败（无 mmap 也无
    /// plane）返回 None。
    // P3 编码路径（SF-36.16.4）接入前只被单测使用。
    #[allow(dead_code)]
    pub(super) fn descriptor(&self) -> Option<DmaBufFrame> {
        let format = self.format?;
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let mut planes = Vec::new();
        if self.planes.is_empty() {
            // LINEAR mmap 路径：单 plane，modifier 固定 LINEAR。
            let file = self.file.as_ref()?;
            planes.push(DmaBufPlane {
                fd: file.try_clone().ok()?.into(),
                offset: u32::try_from(self.offset).ok()?,
                stride: u32::try_from(self.stride).ok()?,
                modifier: DRM_FORMAT_MOD_LINEAR,
            });
        } else {
            // EGL/tiled 路径：保留每个 plane 的 fd 与真实 modifier。
            for plane in &self.planes {
                planes.push(DmaBufPlane {
                    fd: plane.file.try_clone().ok()?.into(),
                    offset: plane.offset,
                    stride: plane.stride,
                    modifier: normalize_modifier(plane.modifier),
                });
            }
        }
        Some(DmaBufFrame {
            width: u32::try_from(self.width).ok()?,
            height: u32::try_from(self.height).ok()?,
            format,
            fourcc: self.fourcc,
            planes,
        })
    }

    /// EGL 导入 tiled/非可映射 buffer 并读回 top-down 像素。
    #[cfg(not(target_env = "musl"))]
    pub(super) fn egl_pixels(&self, importer: &crate::egl::Importer) -> Option<(Layout, Vec<u8>)> {
        let format = self.format?;
        if self.planes.is_empty() {
            return None;
        }
        let planes: Vec<crate::egl::DmabufPlane> = self
            .planes
            .iter()
            .map(|plane| crate::egl::DmabufPlane {
                fd: plane.file.as_raw_fd(),
                offset: plane.offset,
                stride: plane.stride,
                modifier: plane.modifier,
            })
            .collect();
        let row = self.width.checked_mul(format.bytes_per_pixel())?;
        let pixels = importer.read_pixels(
            self.width as u32,
            self.height as u32,
            self.fourcc,
            &planes,
            format,
        )?;
        Some((
            Layout {
                offset: 0,
                width: self.width,
                height: self.height,
                stride: row,
                format,
            },
            pixels,
        ))
    }

    /// 与 wl_shm 的 `BufferData::copy_pixels` 输出一致：去掉 stride padding。
    pub(super) fn copy_pixels(&self) -> Option<(Layout, Vec<u8>)> {
        let format = self.format?;
        let map = self.map.as_ref()?;
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let row = self.width.checked_mul(format.bytes_per_pixel())?;
        if self.stride < row {
            return None;
        }
        let total = row.checked_mul(self.height)?;
        let mut out = vec![0u8; total];

        // dma-buf 的隐式 fence 不会阻塞 CPU mmap 读；poll 等待渲染完成，
        // 再做一次 cache sync，避免读到半帧（硬件 Vulkan 客户端会撕裂）。
        let fd = self
            .file
            .as_ref()
            .map(|file| file.as_raw_fd())
            .unwrap_or(-1);
        if fd >= 0 {
            wait_and_sync_read(fd, true);
        }
        for y in 0..self.height {
            let src = self.offset.checked_add(y.checked_mul(self.stride)?)?;
            out[y * row..(y + 1) * row].copy_from_slice(map.get(src..src + row)?);
        }
        if fd >= 0 {
            wait_and_sync_read(fd, false);
        }
        Some((
            Layout {
                offset: 0,
                width: self.width,
                height: self.height,
                stride: row,
                format,
            },
            out,
        ))
    }
}

/// 校验 params 并 mmap；失败返回错误描述。
fn build_buffer(
    params: &mut DmabufParams,
    width: i32,
    height: i32,
    format: u32,
    flags: u32,
    advertised: &[(u32, u64)],
) -> Result<DmabufData, &'static str> {
    if params.used {
        return Err("params already used");
    }
    params.used = true;

    // 只支持默认方向；y_invert/interlaced 暂不处理。
    if flags != 0 {
        return Err("unsupported flags");
    }
    let pixel_format = map_fourcc(format).ok_or("unsupported format")?;
    if width <= 0 || height <= 0 || width as u32 > MAX_DIMENSION || height as u32 > MAX_DIMENSION {
        return Err("invalid dimensions");
    }
    let width = width as usize;
    let height = height as usize;

    if params.planes.is_empty() {
        return Err("no plane added");
    }
    // plane 必须从 0 连续编号；多 plane 常见于带 CCS 的 tiled modifier。
    params.planes.sort_by_key(|plane| plane.plane_idx);
    for (index, plane) in params.planes.iter().enumerate() {
        if plane.plane_idx != index as u32 {
            return Err("plane indices must be contiguous from 0");
        }
        if plane.fd < 0 {
            return Err("plane fd missing");
        }
    }
    let plane0 = &params.planes[0];
    let egl_modifier =
        plane0.modifier != DRM_FORMAT_MOD_LINEAR && plane0.modifier != DRM_FORMAT_MOD_INVALID;
    // 所有 format/modifier 都必须已广告：零拷贝模式下 LINEAR 也只开放
    // ARGB/ABGR（见 advertised_modifiers）。
    let effective_modifier = if egl_modifier {
        plane0.modifier
    } else {
        DRM_FORMAT_MOD_LINEAR
    };
    if !advertised.contains(&(format, effective_modifier)) {
        return Err("format/modifier not advertised");
    }
    let stride = plane0.stride as usize;
    let offset = plane0.offset as usize;
    let row = width * pixel_format.bytes_per_pixel();
    if stride < row {
        return Err("stride smaller than row");
    }

    if egl_modifier {
        let mut planes = Vec::with_capacity(params.planes.len());
        for plane in params.planes.iter_mut() {
            let raw_fd = std::mem::replace(&mut plane.fd, -1);
            // SAFETY：fd 所有权从 params 转交给 File。
            let file = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(raw_fd) };
            planes.push(EglPlane {
                file,
                offset: plane.offset,
                stride: plane.stride,
                modifier: plane.modifier,
            });
        }
        return Ok(DmabufData::egl_import(
            format,
            planes,
            width,
            height,
            pixel_format,
        ));
    }
    if params.planes.len() != 1 {
        return Err("LINEAR buffers must have exactly one plane");
    }
    let plane = &mut params.planes[0];
    let raw_fd = std::mem::replace(&mut plane.fd, -1);
    // SAFETY：fd 所有权从 params 转交给 File。
    let file = unsafe { <File as std::os::fd::FromRawFd>::from_raw_fd(raw_fd) };
    let end = offset
        .checked_add(
            height
                .checked_sub(1)
                .ok_or("invalid height")?
                .checked_mul(stride)
                .ok_or("buffer size overflow")?,
        )
        .and_then(|value| value.checked_add(row))
        .ok_or("buffer size overflow")?;

    // SAFETY：dmabuf 由客户端提供，内容可能并发变化；只在 commit 时读取一次，
    // 不长期引用。mmap 长度按客户端给的 stride/offset 计算。
    let map =
        unsafe { MmapOptions::new().len(end).map(&file) }.map_err(|_| "failed to mmap dmabuf")?;

    Ok(DmabufData::imported(
        format,
        file,
        map,
        offset,
        width,
        height,
        stride,
        pixel_format,
    ))
}

fn flags_value(flags: WEnum<zwp_linux_buffer_params_v1::Flags>) -> u32 {
    match flags {
        WEnum::Value(value) => value.bits(),
        WEnum::Unknown(raw) => raw,
    }
}

/// 等待 dmabuf 的隐式 fence，并在 CPU 访问前后做 cache sync。
fn wait_and_sync_read(fd: i32, begin: bool) {
    if begin {
        let mut pollfd = nix::libc::pollfd {
            fd,
            events: nix::libc::POLLIN,
            revents: 0,
        };
        // 最多等 50ms；超时也继续读，避免合成线程被慢客户端卡死。
        // SAFETY：pollfd 数组有效，超时参数合法。
        unsafe {
            nix::libc::poll(&mut pollfd, 1, 50);
        }
    }
    #[repr(C)]
    struct DmaBufSync {
        flags: u64,
    }
    // musl 的 ioctl request 参数是 c_int，glibc 是 c_ulong。
    #[cfg(target_env = "musl")]
    let request: nix::libc::c_int = 0x4008_6202;
    #[cfg(not(target_env = "musl"))]
    let request: nix::libc::c_ulong = 0x4008_6202;
    const DMA_BUF_SYNC_READ: u64 = 1;
    const DMA_BUF_SYNC_END: u64 = 4;
    let mut sync = DmaBufSync {
        flags: DMA_BUF_SYNC_READ | if begin { 0 } else { DMA_BUF_SYNC_END },
    };
    // SAFETY：ioctl 参数是合法的 dma_buf_sync；普通文件会返回 ENOTTY，忽略。
    unsafe {
        nix::libc::ioctl(fd, request, &mut sync);
    }
}

/// legacy INVALID modifier 等价于线性布局，VA-API 只认识 LINEAR(0)。
#[allow(dead_code)]
fn normalize_modifier(modifier: u64) -> u64 {
    if modifier == DRM_FORMAT_MOD_INVALID {
        DRM_FORMAT_MOD_LINEAR
    } else {
        modifier
    }
}

fn map_fourcc(fourcc: u32) -> Option<PixelFormat> {
    SUPPORTED_FORMATS
        .iter()
        .find(|(code, _)| *code == fourcc)
        .map(|(_, format)| *format)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom, Write};
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_file(size: usize) -> (File, PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("litway-dmabuf-unit-{}-{nanos}", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        let data: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
        file.write_all(&data).unwrap();
        file.flush().unwrap();
        (file, path)
    }

    fn params_with_plane(file: File, offset: u32, stride: u32, modifier: u64) -> DmabufParams {
        DmabufParams {
            planes: vec![Plane {
                fd: std::os::fd::IntoRawFd::into_raw_fd(file),
                plane_idx: 0,
                offset,
                stride,
                modifier,
            }],
            used: false,
        }
    }

    #[test]
    fn linear_import_strips_stride_padding() {
        let (file, path) = temp_file(32 * 3);
        let mut params = params_with_plane(file, 0, 32, DRM_FORMAT_MOD_LINEAR);
        let advertised = [(FOURCC_ARGB8888, DRM_FORMAT_MOD_LINEAR)];
        let data =
            build_buffer(&mut params, 4, 3, FOURCC_ARGB8888, 0, &advertised).expect("import");
        let _ = std::fs::remove_file(path);

        let (layout, pixels) = data.copy_pixels().expect("copy");
        assert_eq!((layout.width, layout.height, layout.stride), (4, 3, 16));
        assert_eq!(pixels.len(), 48);
        for y in 0..3 {
            for x in 0..16 {
                assert_eq!(pixels[y * 16 + x], ((y * 32 + x) % 251) as u8);
            }
        }
    }

    #[test]
    fn legacy_invalid_modifier_is_accepted() {
        let (file, path) = temp_file(4 * 4);
        let mut params = params_with_plane(file, 0, 16, DRM_FORMAT_MOD_INVALID);
        let advertised = [(FOURCC_XRGB8888, DRM_FORMAT_MOD_LINEAR)];
        let data =
            build_buffer(&mut params, 4, 1, FOURCC_XRGB8888, 0, &advertised).expect("import");
        let _ = std::fs::remove_file(path);
        assert_eq!(data.copy_pixels().expect("copy").0.width, 4);
    }

    #[test]
    fn tiled_modifier_is_rejected() {
        let (file, path) = temp_file(4 * 4);
        let mut params = params_with_plane(file, 0, 16, 0x0100_0000_0000_0000);
        assert!(build_buffer(&mut params, 4, 1, FOURCC_ARGB8888, 0, &[]).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn multi_plane_and_unknown_format_are_rejected() {
        let (file, path) = temp_file(64);
        let fd = std::os::fd::IntoRawFd::into_raw_fd(file);
        let mut params = DmabufParams {
            planes: vec![
                Plane {
                    fd,
                    plane_idx: 0,
                    offset: 0,
                    stride: 16,
                    modifier: 0,
                },
                Plane {
                    fd: -1,
                    plane_idx: 1,
                    offset: 0,
                    stride: 16,
                    modifier: 0,
                },
            ],
            used: false,
        };
        assert!(build_buffer(&mut params, 4, 1, FOURCC_ARGB8888, 0, &[]).is_err());
        let _ = std::fs::remove_file(path);

        let (file, path) = temp_file(64);
        let mut params = params_with_plane(file, 0, 16, 0);
        assert!(build_buffer(&mut params, 4, 1, 0x3231_564e, 0, &[]).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn non_zero_flags_are_rejected() {
        let (file, path) = temp_file(64);
        let mut params = params_with_plane(file, 0, 16, 0);
        assert!(build_buffer(&mut params, 4, 1, FOURCC_ARGB8888, 1, &[]).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn fourcc_mapping_covers_supported_formats() {
        assert_eq!(map_fourcc(FOURCC_ARGB8888), Some(PixelFormat::Argb8888));
        assert_eq!(map_fourcc(FOURCC_XRGB8888), Some(PixelFormat::Xrgb8888));
        assert_eq!(map_fourcc(FOURCC_ABGR8888), Some(PixelFormat::Abgr8888));
        assert_eq!(map_fourcc(FOURCC_XBGR8888), Some(PixelFormat::Xbgr8888));
        assert_eq!(map_fourcc(0x3231_564e), None);
    }

    #[test]
    fn linear_descriptor_outlives_dmabuf_data() {
        let (file, path) = temp_file(32 * 3);
        let mut params = params_with_plane(file, 0, 32, DRM_FORMAT_MOD_LINEAR);
        let advertised = [(FOURCC_ARGB8888, DRM_FORMAT_MOD_LINEAR)];
        let data =
            build_buffer(&mut params, 4, 3, FOURCC_ARGB8888, 0, &advertised).expect("import");
        let descriptor = data.descriptor().expect("descriptor");
        assert_eq!(
            (descriptor.width, descriptor.height),
            (4, 3),
            "尺寸来自 buffer"
        );
        assert_eq!(descriptor.format, PixelFormat::Argb8888);
        assert_eq!(descriptor.fourcc, FOURCC_ARGB8888);
        assert_eq!(descriptor.planes.len(), 1);
        let plane = &descriptor.planes[0];
        assert_eq!((plane.offset, plane.stride, plane.modifier), (0, 32, 0));

        // DmabufData 先销毁，描述里的 fd 仍然可用且指向同一份内容。
        drop(data);
        let _ = std::fs::remove_file(path);
        let mut file = File::from(plane.fd.try_clone().expect("dup plane fd"));
        file.seek(SeekFrom::Start(0)).expect("rewind dup fd");
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut file, &mut bytes).expect("read dup fd");
        assert_eq!(bytes.len(), 32 * 3);
        assert_eq!(bytes[31], 31);
        assert_eq!(bytes[32], 32);
    }

    #[test]
    fn tiled_descriptor_keeps_plane_layout() {
        const TILED: u64 = 0x0100_0000_0000_0000;
        let (file0, path0) = temp_file(64);
        let (file1, path1) = temp_file(64);
        let mut params = DmabufParams {
            planes: vec![
                Plane {
                    fd: std::os::fd::IntoRawFd::into_raw_fd(file0),
                    plane_idx: 0,
                    offset: 0,
                    stride: 16,
                    modifier: TILED,
                },
                Plane {
                    fd: std::os::fd::IntoRawFd::into_raw_fd(file1),
                    plane_idx: 1,
                    offset: 8,
                    stride: 16,
                    modifier: TILED,
                },
            ],
            used: false,
        };
        let advertised = [(FOURCC_XRGB8888, TILED)];
        let data =
            build_buffer(&mut params, 4, 4, FOURCC_XRGB8888, 0, &advertised).expect("import");
        let _ = std::fs::remove_file(path0);
        let _ = std::fs::remove_file(path1);
        let descriptor = data.descriptor().expect("descriptor");
        assert_eq!(descriptor.planes.len(), 2);
        assert_eq!(descriptor.planes[0].modifier, TILED);
        assert_eq!(descriptor.planes[1].offset, 8);
        assert_eq!(descriptor.planes[1].stride, 16);

        // legacy INVALID modifier 归一化成 LINEAR。
        let (file, path) = temp_file(64);
        let mut params = params_with_plane(file, 0, 16, DRM_FORMAT_MOD_INVALID);
        let advertised = [(FOURCC_XRGB8888, DRM_FORMAT_MOD_LINEAR)];
        let data =
            build_buffer(&mut params, 4, 2, FOURCC_XRGB8888, 0, &advertised).expect("import");
        let _ = std::fs::remove_file(path);
        let descriptor = data.descriptor().expect("descriptor");
        assert_eq!(descriptor.planes[0].modifier, DRM_FORMAT_MOD_LINEAR);
    }

    #[test]
    fn failed_buffer_has_no_descriptor() {
        let data = DmabufData::failed();
        assert!(data.descriptor().is_none());
    }
}
