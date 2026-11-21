//! `wl_shm` 的 pool / buffer 处理。
//!
//! pool fd 通过 `memmap2` 映射；buffer 参数在这里解析、校验并标记是否可用。
//! 像素拷贝与 `wl_buffer.release` 在 SF-2.2.4 实现。

use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};

use memmap2::{MmapMut, MmapOptions};
use wayland_server::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, WEnum};

use litway_protocol::PixelFormat;
use litway_protocol::codec::MAX_DIMENSION;

use super::state::CompositorState;

/// `WL_SHM_ERROR_INVALID_FD`。
const WL_SHM_ERROR_INVALID_FD: u32 = 2;
/// 单个 pool 映射的防御性上限。
const MAX_POOL_BYTES: usize = 256 * 1024 * 1024;

pub(super) fn create_globals(handle: &DisplayHandle) {
    handle.create_global::<CompositorState, wl_shm::WlShm, ()>(1, ());
}

pub(super) struct PoolData {
    file: File,
    inner: Mutex<PoolInner>,
}

struct PoolInner {
    size: usize,
    map: MmapMut,
}

impl PoolData {
    fn new(file: File, size: usize) -> io::Result<Self> {
        // SAFETY：客户端可能随时通过自己的映射写入。这里只在单次操作内读取，
        // 不长期持有映射上的引用。
        let map = unsafe { MmapOptions::new().len(size).map_mut(&file)? };
        Ok(Self {
            file,
            inner: Mutex::new(PoolInner { size, map }),
        })
    }

    fn resize(&self, size: usize) -> io::Result<()> {
        // SAFETY：同 `PoolData::new`。
        let map = unsafe { MmapOptions::new().len(size).map_mut(&self.file)? };
        let mut inner = self.inner.lock().expect("shm pool poisoned");
        inner.size = size;
        inner.map = map;
        Ok(())
    }

    fn size(&self) -> usize {
        self.inner.lock().expect("shm pool poisoned").size
    }
}

/// 一个 buffer 的原始参数与解析后的格式。
pub(super) struct BufferData {
    pub pool: Arc<PoolData>,
    pub offset: usize,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    /// `None` 表示格式不受支持，buffer 仍创建但不发布。
    pub format: Option<PixelFormat>,
}

/// 通过校验的紧凑布局，供 SF-2.2.4 拷贝像素使用。
#[allow(dead_code)] // SF-2.2.4 读取这些字段
#[derive(Debug, Clone, Copy)]
pub(super) struct Layout {
    pub offset: usize,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub format: PixelFormat,
}

impl BufferData {
    /// 校验尺寸、stride、偏移与格式；任一不合法返回 `None`。
    pub(super) fn layout(&self) -> Option<Layout> {
        let format = self.format?;
        if self.width == 0
            || self.height == 0
            || self.width > MAX_DIMENSION as usize
            || self.height > MAX_DIMENSION as usize
        {
            return None;
        }

        let row = self.width.checked_mul(format.bytes_per_pixel())?;
        if self.stride < row {
            return None;
        }

        let last_row = self.height.checked_sub(1)?.checked_mul(self.stride)?;
        let end = self.offset.checked_add(last_row)?.checked_add(row)?;
        if end > self.pool.size() {
            return None;
        }

        Some(Layout {
            offset: self.offset,
            width: self.width,
            height: self.height,
            stride: self.stride,
            format,
        })
    }

    /// 按行拷贝并去掉 stride padding；布局不可用时返回 `None`。
    pub(super) fn copy_pixels(&self) -> Option<(Layout, Vec<u8>)> {
        let layout = self.layout()?;
        let inner = self.pool.inner.lock().expect("shm pool poisoned");
        let row = layout.width.checked_mul(layout.format.bytes_per_pixel())?;
        let total = row.checked_mul(layout.height)?;
        let mut out = vec![0u8; total];

        for y in 0..layout.height {
            let src = layout.offset.checked_add(y.checked_mul(layout.stride)?)?;
            let dst = y.checked_mul(row)?;
            out[dst..dst + row].copy_from_slice(&inner.map[src..src + row]);
        }

        Some((layout, out))
    }
}

/// 只接受 4 种 32 位格式；其他格式返回 `None`。
fn map_format(format: &WEnum<wl_shm::Format>) -> Option<PixelFormat> {
    match format {
        WEnum::Value(wl_shm::Format::Xrgb8888) => Some(PixelFormat::Xrgb8888),
        WEnum::Value(wl_shm::Format::Argb8888) => Some(PixelFormat::Argb8888),
        WEnum::Value(wl_shm::Format::Xbgr8888) => Some(PixelFormat::Xbgr8888),
        WEnum::Value(wl_shm::Format::Abgr8888) => Some(PixelFormat::Abgr8888),
        _ => None,
    }
}

impl GlobalDispatch<wl_shm::WlShm, ()> for CompositorState {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<wl_shm::WlShm>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let shm = data_init.init(resource, ());
        // wl_shm.format 是客户端选择 buffer 格式的依据；即使服务端只支持
        // shm，也必须把这些格式显式发给客户端。
        for format in [
            wl_shm::Format::Xrgb8888,
            wl_shm::Format::Argb8888,
            wl_shm::Format::Xbgr8888,
            wl_shm::Format::Abgr8888,
        ] {
            shm.format(format);
        }
    }
}

impl Dispatch<wl_shm::WlShm, ()> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_shm::WlShm,
        request: wl_shm::Request,
        _data: &(),
        _handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let wl_shm::Request::CreatePool { id, fd, size } = request else {
            return;
        };

        if size <= 0 {
            data_init.post_error(id, WL_SHM_ERROR_INVALID_FD, "invalid shm pool size");
            return;
        }
        let size = size as usize;
        if size > MAX_POOL_BYTES {
            data_init.post_error(id, WL_SHM_ERROR_INVALID_FD, "shm pool too large");
            return;
        }

        let file = File::from(fd);
        match PoolData::new(file, size) {
            Ok(pool) => {
                data_init.init(id, Arc::new(pool));
            }
            Err(error) => {
                data_init.post_error(
                    id,
                    WL_SHM_ERROR_INVALID_FD,
                    format!("failed to map shm pool: {error}"),
                );
            }
        }
    }
}

impl Dispatch<wl_shm_pool::WlShmPool, Arc<PoolData>> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        resource: &wl_shm_pool::WlShmPool,
        request: wl_shm_pool::Request,
        pool: &Arc<PoolData>,
        handle: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            wl_shm_pool::Request::CreateBuffer {
                id,
                offset,
                width,
                height,
                stride,
                format,
            } => {
                let pixel_format = map_format(&format);
                if pixel_format.is_none() {
                    tracing::warn!(?format, "不支持的 wl_shm 格式，buffer 不参与发布");
                }

                let data = Arc::new(BufferData {
                    pool: pool.clone(),
                    offset: offset.max(0) as usize,
                    width: width.max(0) as usize,
                    height: height.max(0) as usize,
                    stride: stride.max(0) as usize,
                    format: pixel_format,
                });

                if data.layout().is_none() {
                    tracing::debug!(
                        offset = data.offset,
                        width = data.width,
                        height = data.height,
                        stride = data.stride,
                        "buffer 布局当前不可用，发布时会跳过"
                    );
                }

                data_init.init(id, data);
            }
            wl_shm_pool::Request::Resize { size } => {
                let resized = size > 0
                    && (size as usize) <= MAX_POOL_BYTES
                    && pool.resize(size as usize).is_ok();
                if !resized {
                    handle.post_error(
                        resource,
                        WL_SHM_ERROR_INVALID_FD,
                        "failed to resize shm pool".to_string(),
                    );
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_buffer::WlBuffer, Arc<BufferData>> for CompositorState {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &wl_buffer::WlBuffer,
        _request: wl_buffer::Request,
        _data: &Arc<BufferData>,
        _handle: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_pool(size: usize) -> Arc<PoolData> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path =
            std::env::temp_dir().join(format!("litway-shm-unit-{}-{nanos}", std::process::id()));
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        file.set_len(size as u64).unwrap();
        let pool = Arc::new(PoolData::new(file, size).unwrap());
        let _ = std::fs::remove_file(&path);
        pool
    }

    fn buffer(
        pool: Arc<PoolData>,
        offset: usize,
        width: usize,
        height: usize,
        stride: usize,
        format: Option<PixelFormat>,
    ) -> BufferData {
        BufferData {
            pool,
            offset,
            width,
            height,
            stride,
            format,
        }
    }

    #[test]
    fn 支持格式的合法布局通过校验() {
        let data = buffer(temp_pool(4096), 0, 4, 4, 16, Some(PixelFormat::Xrgb8888));
        let layout = data.layout().expect("layout should be valid");
        assert_eq!(layout.width, 4);
        assert_eq!(layout.height, 4);
        assert_eq!(layout.stride, 16);
        assert_eq!(layout.format, PixelFormat::Xrgb8888);
    }

    #[test]
    fn 不支持的格式返回_none() {
        let data = buffer(temp_pool(4096), 0, 4, 4, 16, None);
        assert!(data.layout().is_none());
    }

    #[test]
    fn stride_小于行宽返回_none() {
        let data = buffer(temp_pool(4096), 0, 4, 1, 8, Some(PixelFormat::Argb8888));
        assert!(data.layout().is_none());
    }

    #[test]
    fn 超出_pool_范围返回_none() {
        let data = buffer(temp_pool(4096), 4096, 4, 4, 16, Some(PixelFormat::Argb8888));
        assert!(data.layout().is_none());
    }

    #[test]
    fn 零尺寸返回_none() {
        let data = buffer(temp_pool(4096), 0, 0, 4, 16, Some(PixelFormat::Argb8888));
        assert!(data.layout().is_none());
    }

    #[test]
    fn 拷贝时去除_stride_padding() {
        let pool = temp_pool(128);
        {
            let mut inner = pool.inner.lock().unwrap();
            for (index, byte) in inner.map.iter_mut().enumerate() {
                *byte = index as u8;
            }
        }

        let data = buffer(pool, 0, 4, 4, 32, Some(PixelFormat::Xrgb8888));
        let (layout, pixels) = data.copy_pixels().expect("copy should succeed");
        assert_eq!(layout.width, 4);
        assert_eq!(layout.height, 4);
        assert_eq!(pixels.len(), 4 * 4 * 4);

        for y in 0..4 {
            let src: Vec<u8> = (y * 32..y * 32 + 16).map(|n| n as u8).collect();
            assert_eq!(&pixels[y * 16..(y + 1) * 16], &src[..]);
        }
    }

    #[test]
    fn 格式映射只接受四种_32_位格式() {
        assert_eq!(
            map_format(&WEnum::Value(wl_shm::Format::Xrgb8888)),
            Some(PixelFormat::Xrgb8888)
        );
        assert_eq!(
            map_format(&WEnum::Value(wl_shm::Format::Argb8888)),
            Some(PixelFormat::Argb8888)
        );
        assert_eq!(
            map_format(&WEnum::Value(wl_shm::Format::Xbgr8888)),
            Some(PixelFormat::Xbgr8888)
        );
        assert_eq!(
            map_format(&WEnum::Value(wl_shm::Format::Abgr8888)),
            Some(PixelFormat::Abgr8888)
        );
        assert_eq!(map_format(&WEnum::Value(wl_shm::Format::Rgb565)), None);
        let unknown: WEnum<wl_shm::Format> = WEnum::Unknown(99);
        assert_eq!(map_format(&unknown), None);
    }
}
