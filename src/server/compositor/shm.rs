//! `wl_shm` pool and buffer plumbing.
//!
//! The pool fd is mapped with `memmap2`; buffer parameters are stored for the
//! copy/release work in later SFs. No pixel access happens here yet.

use std::fs::File;
use std::io;
use std::sync::{Arc, Mutex};

use memmap2::{MmapMut, MmapOptions};
use wayland_server::protocol::{wl_buffer, wl_shm, wl_shm_pool};
use wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, WEnum};

use super::state::CompositorState;

/// Error code `WL_SHM_ERROR_INVALID_FD`.
const WL_SHM_ERROR_INVALID_FD: u32 = 2;
/// Defensive upper bound for a single pool mapping.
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
        // SAFETY: the client owns the backing file and may write through its own
        // mapping at any time. We only read pixels in later SFs, and never hold
        // references to the mapping beyond a single operation.
        let map = unsafe { MmapOptions::new().len(size).map_mut(&file)? };
        Ok(Self {
            file,
            inner: Mutex::new(PoolInner { size, map }),
        })
    }

    fn resize(&self, size: usize) -> io::Result<()> {
        // SAFETY: see `PoolData::new`.
        let map = unsafe { MmapOptions::new().len(size).map_mut(&self.file)? };
        let mut inner = self.inner.lock().expect("shm pool poisoned");
        inner.size = size;
        inner.map = map;
        Ok(())
    }

    #[allow(dead_code)]
    fn size(&self) -> usize {
        self.inner.lock().expect("shm pool poisoned").size
    }
}

#[allow(dead_code)]
pub(super) struct BufferData {
    pub pool: Arc<PoolData>,
    pub offset: usize,
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub format: WEnum<wl_shm::Format>,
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
        data_init.init(resource, ());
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
                let data = Arc::new(BufferData {
                    pool: pool.clone(),
                    offset: offset.max(0) as usize,
                    width: width.max(0) as usize,
                    height: height.max(0) as usize,
                    stride: stride.max(0) as usize,
                    format,
                });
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
