//! EGL dmabuf 导入能力探测（仅非 musl 动态构建）。
//!
//! musl static-pie 没有动态加载器，无法 `dlopen(libEGL)`，因此该模块在
//! musl 构建下不编译；静态 server 保持 LINEAR dmabuf 的 mmap 读回路径。
//!
//! 探测使用 `EGL_PLATFORM_SURFACELESS_MESA`，不依赖 X11/Wayland；失败时
//! 只返回 `None`，调用方继续走软件/线性路径。

use std::ffi::{CStr, c_char, c_void};
use std::ptr;

use libloading::{Library, Symbol};

/// Mesa 的 surfaceless 平台；EGL 1.5 之前通过 EXT 平台扩展获取。
const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31dd;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_EXT_IMAGE_DMA_BUF_IMPORT: &str = "EGL_EXT_image_dma_buf_import";
const EGL_EXT_IMAGE_DMA_BUF_IMPORT_MODIFIERS: &str = "EGL_EXT_image_dma_buf_import_modifiers";

type EglGetPlatformDisplayExt = unsafe extern "C" fn(u32, *mut c_void, *const i32) -> *mut c_void;
type EglInitialize = unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32) -> u32;
type EglQueryString = unsafe extern "C" fn(*mut c_void, i32) -> *const c_char;
type EglQueryDmaBufFormats = unsafe extern "C" fn(*mut c_void, i32, *mut u32, *mut i32) -> u32;
type EglQueryDmaBufModifiers =
    unsafe extern "C" fn(*mut c_void, i32, i32, *mut u64, *mut u32, *mut i32) -> u32;

/// EGL 对 dmabuf import 的支持情况。
#[derive(Debug, Clone, Default)]
pub struct EglCapabilities {
    pub extensions: String,
    /// 可导入的 DRM fourcc。
    pub formats: Vec<u32>,
    /// `(fourcc, modifier)` 对；只有 `import_modifiers` 扩展存在时才填充。
    pub modifiers: Vec<(u32, u64)>,
}

impl EglCapabilities {
    pub fn supports_import(&self) -> bool {
        self.extensions
            .split_whitespace()
            .any(|extension| extension == EGL_EXT_IMAGE_DMA_BUF_IMPORT)
    }

    pub fn supports_modifiers(&self) -> bool {
        self.extensions
            .split_whitespace()
            .any(|extension| extension == EGL_EXT_IMAGE_DMA_BUF_IMPORT_MODIFIERS)
    }
}

/// 探测 EGL dmabuf import；任何失败都返回 `None`，不 panic。
pub fn probe() -> Option<EglCapabilities> {
    unsafe {
        let lib = Library::new("libEGL.so.1").ok()?;
        // 必须在 lib 存活期间调用所有符号。
        probe_with(&lib)
    }
}

unsafe fn probe_with(lib: &Library) -> Option<EglCapabilities> {
    let get_platform_display: Symbol<EglGetPlatformDisplayExt> =
        unsafe { lib.get(b"eglGetPlatformDisplayEXT\0") }.ok()?;
    let initialize: Symbol<EglInitialize> = unsafe { lib.get(b"eglInitialize\0") }.ok()?;
    let query_string: Symbol<EglQueryString> = unsafe { lib.get(b"eglQueryString\0") }.ok()?;

    let display = unsafe {
        get_platform_display(EGL_PLATFORM_SURFACELESS_MESA, ptr::null_mut(), ptr::null())
    };
    if display.is_null() {
        return None;
    }
    let mut major = 0;
    let mut minor = 0;
    if unsafe { initialize(display, &mut major, &mut minor) } == 0 {
        return None;
    }

    let raw = unsafe { query_string(display, EGL_EXTENSIONS) };
    if raw.is_null() {
        return None;
    }
    let extensions = unsafe { CStr::from_ptr(raw) }
        .to_string_lossy()
        .into_owned();
    let mut capabilities = EglCapabilities {
        extensions,
        formats: Vec::new(),
        modifiers: Vec::new(),
    };
    if !capabilities.supports_import() {
        return Some(capabilities);
    }

    if capabilities.supports_modifiers()
        && let Ok(query_formats) =
            (unsafe { lib.get::<EglQueryDmaBufFormats>(b"eglQueryDmaBufFormatsEXT\0") })
    {
        let mut count = 0i32;
        unsafe { query_formats(display, 0, ptr::null_mut(), &mut count) };
        if count > 0 {
            let mut formats = vec![0u32; count as usize];
            unsafe { query_formats(display, count, formats.as_mut_ptr(), &mut count) };
            formats.truncate(count.max(0) as usize);
            capabilities.formats = formats;
        }
    }

    if capabilities.supports_modifiers()
        && let Ok(query_modifiers) =
            (unsafe { lib.get::<EglQueryDmaBufModifiers>(b"eglQueryDmaBufModifiersEXT\0") })
    {
        for &format in &capabilities.formats {
            let mut count = 0i32;
            unsafe {
                query_modifiers(
                    display,
                    format as i32,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut count,
                )
            };
            if count <= 0 {
                continue;
            }
            let mut modifiers = vec![0u64; count as usize];
            let mut external_only = vec![0u32; count as usize];
            unsafe {
                query_modifiers(
                    display,
                    format as i32,
                    count,
                    modifiers.as_mut_ptr(),
                    external_only.as_mut_ptr(),
                    &mut count,
                )
            };
            modifiers.truncate(count.max(0) as usize);
            capabilities
                .modifiers
                .extend(modifiers.into_iter().map(|modifier| (format, modifier)));
        }
    }

    Some(capabilities)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_flags_are_parsed() {
        let capabilities = EglCapabilities {
            extensions: format!(
                "EGL_KHR_image {EGL_EXT_IMAGE_DMA_BUF_IMPORT} EGL_KHR_no_config_context"
            ),
            ..Default::default()
        };
        assert!(capabilities.supports_import());
        assert!(!capabilities.supports_modifiers());
    }

    #[test]
    fn probe_never_panics() {
        // 容器/无 GPU 环境返回 None 也属于正常结果。
        let _ = probe();
    }
}
