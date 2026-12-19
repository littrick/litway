//! EGL dmabuf 导入与 CPU 读回（仅非 musl 动态构建）。
//!
//! musl static-pie 没有动态加载器，无法 `dlopen(libEGL)`，因此该模块在
//! musl 构建下不编译；静态 server 保持 LINEAR dmabuf 的 mmap 读回路径。
//!
//! 平台显示与 dmabuf 查询都是 EGL 扩展函数，必须通过
//! `eglGetProcAddress` 获取；直接 `dlsym` 在 Mesa 的 libEGL 上拿不到。
//! tiled/多 plane buffer 通过 EGLImage + GL FBO + `glReadPixels` 读回，
//! 由 EGL 负责 modifier 解码与隐式 fence 等待。

use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr;

use libloading::{Library, Symbol};
use litway_protocol::PixelFormat;

/// Mesa 的 surfaceless 平台；EGL 1.5 之前通过 EXT 平台扩展获取。
const EGL_PLATFORM_SURFACELESS_MESA: u32 = 0x31dd;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_EXT_IMAGE_DMA_BUF_IMPORT: &str = "EGL_EXT_image_dma_buf_import";
const EGL_EXT_IMAGE_DMA_BUF_IMPORT_MODIFIERS: &str = "EGL_EXT_image_dma_buf_import_modifiers";

// EGL 常量
const EGL_NONE: i32 = 0x3038;
const EGL_OPENGL_ES_API: u32 = 0x30a0;
const EGL_SURFACE_TYPE: i32 = 0x3033;
const EGL_PBUFFER_BIT: i32 = 0x0001;
const EGL_RENDERABLE_TYPE: i32 = 0x3040;
const EGL_OPENGL_ES2_BIT: i32 = 0x0004;
const EGL_CONTEXT_CLIENT_VERSION: i32 = 0x3098;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
const PLANE_FD: [i32; 4] = [0x3272, 0x3275, 0x3278, 0x327b];
const PLANE_OFFSET: [i32; 4] = [0x3273, 0x3276, 0x3279, 0x327c];
const PLANE_PITCH: [i32; 4] = [0x3274, 0x3277, 0x327a, 0x327d];
const PLANE_MODIFIER_LO: [i32; 4] = [0x3443, 0x3445, 0x3447, 0x3449];
const PLANE_MODIFIER_HI: [i32; 4] = [0x3444, 0x3446, 0x3448, 0x344a];

// GL 常量
const GL_TEXTURE_2D: u32 = 0x0de1;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_LINEAR: i32 = 0x2601;
const GL_FRAMEBUFFER: u32 = 0x8d40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8ce0;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8cd5;
const GL_RGBA: u32 = 0x1908;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_PACK_ALIGNMENT: u32 = 0x0d05;

type EglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *const c_void;
type EglGetPlatformDisplayExt = unsafe extern "C" fn(u32, *mut c_void, *const i32) -> *mut c_void;
type EglInitialize = unsafe extern "C" fn(*mut c_void, *mut i32, *mut i32) -> u32;
type EglQueryString = unsafe extern "C" fn(*mut c_void, i32) -> *const c_char;
type EglQueryDmaBufFormats = unsafe extern "C" fn(*mut c_void, i32, *mut u32, *mut i32) -> u32;
type EglQueryDmaBufModifiers =
    unsafe extern "C" fn(*mut c_void, i32, i32, *mut u64, *mut u32, *mut i32) -> u32;
type EglBindApi = unsafe extern "C" fn(u32) -> u32;
type EglChooseConfig =
    unsafe extern "C" fn(*mut c_void, *const i32, *mut *mut c_void, i32, *mut i32) -> u32;
type EglCreateContext =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *const i32) -> *mut c_void;
type EglMakeCurrent =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> u32;
type EglCreateImage =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *mut c_void, *const i32) -> *mut c_void;
type EglDestroyImage = unsafe extern "C" fn(*mut c_void, *mut c_void) -> u32;
type EglGetError = unsafe extern "C" fn() -> i32;

type GlGenTextures = unsafe extern "C" fn(i32, *mut u32);
type GlDeleteTextures = unsafe extern "C" fn(i32, *const u32);
type GlBindTexture = unsafe extern "C" fn(u32, u32);
type GlTexParameteri = unsafe extern "C" fn(u32, u32, i32);
type GlEglImageTargetTexture2D = unsafe extern "C" fn(u32, *mut c_void);
type GlGenFramebuffers = unsafe extern "C" fn(i32, *mut u32);
type GlDeleteFramebuffers = unsafe extern "C" fn(i32, *const u32);
type GlBindFramebuffer = unsafe extern "C" fn(u32, u32);
type GlFramebufferTexture2D = unsafe extern "C" fn(u32, u32, u32, u32, i32);
type GlCheckFramebufferStatus = unsafe extern "C" fn(u32) -> u32;
type GlReadPixels = unsafe extern "C" fn(i32, i32, i32, i32, u32, u32, *mut c_void);
type GlPixelStorei = unsafe extern "C" fn(u32, i32);
type GlFinish = unsafe extern "C" fn();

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
    let lib = match unsafe { Library::new("libEGL.so.1") } {
        Ok(lib) => lib,
        Err(error) => {
            tracing::debug!(%error, "libEGL not loadable");
            return None;
        }
    };
    // 必须在 lib 存活期间调用所有符号。
    unsafe { probe_with(&lib) }
}

unsafe fn probe_with(lib: &Library) -> Option<EglCapabilities> {
    let get_proc: Symbol<EglGetProcAddress> = unsafe { lib_symbol(lib, "eglGetProcAddress")? };
    let initialize: Symbol<EglInitialize> = unsafe { lib_symbol(lib, "eglInitialize")? };
    let query_string: Symbol<EglQueryString> = unsafe { lib_symbol(lib, "eglQueryString")? };

    let get_platform_display: EglGetPlatformDisplayExt =
        unsafe { proc_address(&get_proc, "eglGetPlatformDisplayEXT")? };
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
    unsafe { query_capabilities(display, &query_string, &get_proc) }
}

unsafe fn query_capabilities(
    display: *mut c_void,
    query_string: &Symbol<EglQueryString>,
    get_proc: &Symbol<EglGetProcAddress>,
) -> Option<EglCapabilities> {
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
    if !capabilities.supports_import() || !capabilities.supports_modifiers() {
        return Some(capabilities);
    }

    let Some(query_formats) =
        (unsafe { proc_address::<EglQueryDmaBufFormats>(get_proc, "eglQueryDmaBufFormatsEXT") })
    else {
        return Some(capabilities);
    };
    let mut count = 0i32;
    unsafe { query_formats(display, 0, ptr::null_mut(), &mut count) };
    if count > 0 {
        let mut formats = vec![0u32; count as usize];
        unsafe { query_formats(display, count, formats.as_mut_ptr(), &mut count) };
        formats.truncate(count.max(0) as usize);
        capabilities.formats = formats;
    }

    let Some(query_modifiers) = (unsafe {
        proc_address::<EglQueryDmaBufModifiers>(get_proc, "eglQueryDmaBufModifiersEXT")
    }) else {
        return Some(capabilities);
    };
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
    Some(capabilities)
}

/// 一个 dmabuf plane 的参数。
pub struct DmabufPlane {
    pub fd: i32,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

/// 在当前线程创建 EGL surfaceless + GLES2 上下文并保持为 current。
///
/// 只能在创建它的线程使用；compositor 在自己的 Wayland 线程里创建。
pub struct Importer {
    _lib: Library,
    display: *mut c_void,
    capabilities: EglCapabilities,
    create_image: EglCreateImage,
    destroy_image: EglDestroyImage,
    get_error: EglGetError,
    gl_gen_textures: GlGenTextures,
    gl_delete_textures: GlDeleteTextures,
    gl_bind_texture: GlBindTexture,
    gl_tex_parameteri: GlTexParameteri,
    gl_egl_image_target_texture: GlEglImageTargetTexture2D,
    gl_gen_framebuffers: GlGenFramebuffers,
    gl_delete_framebuffers: GlDeleteFramebuffers,
    gl_bind_framebuffer: GlBindFramebuffer,
    gl_framebuffer_texture_2d: GlFramebufferTexture2D,
    gl_check_framebuffer_status: GlCheckFramebufferStatus,
    gl_read_pixels: GlReadPixels,
    gl_pixel_storei: GlPixelStorei,
    gl_finish: GlFinish,
}

impl Importer {
    pub fn new() -> Option<Self> {
        let lib = match unsafe { Library::new("libEGL.so.1") } {
            Ok(lib) => lib,
            Err(error) => {
                tracing::debug!(%error, "libEGL not loadable");
                return None;
            }
        };
        unsafe { Self::new_with(lib) }
    }

    pub fn capabilities(&self) -> &EglCapabilities {
        &self.capabilities
    }

    unsafe fn new_with(lib: Library) -> Option<Self> {
        let get_proc: Symbol<EglGetProcAddress> = unsafe { lib_symbol(&lib, "eglGetProcAddress")? };
        let initialize: Symbol<EglInitialize> = unsafe { lib_symbol(&lib, "eglInitialize")? };
        let query_string: Symbol<EglQueryString> = unsafe { lib_symbol(&lib, "eglQueryString")? };
        let bind_api: Symbol<EglBindApi> = unsafe { lib_symbol(&lib, "eglBindAPI")? };
        let choose_config: Symbol<EglChooseConfig> =
            unsafe { lib_symbol(&lib, "eglChooseConfig")? };
        let create_context: Symbol<EglCreateContext> =
            unsafe { lib_symbol(&lib, "eglCreateContext")? };
        let make_current: Symbol<EglMakeCurrent> = unsafe { lib_symbol(&lib, "eglMakeCurrent")? };

        let get_platform_display: EglGetPlatformDisplayExt =
            unsafe { proc_address(&get_proc, "eglGetPlatformDisplayEXT")? };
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
        let capabilities = unsafe { query_capabilities(display, &query_string, &get_proc)? };
        if !capabilities.supports_import() {
            return None;
        }
        if unsafe { bind_api(EGL_OPENGL_ES_API) } == 0 {
            return None;
        }

        let mut config: *mut c_void = ptr::null_mut();
        let mut count = 0i32;
        let base_attribs = [
            EGL_SURFACE_TYPE,
            EGL_PBUFFER_BIT,
            EGL_RENDERABLE_TYPE,
            EGL_OPENGL_ES2_BIT,
            EGL_NONE,
        ];
        let mut chosen =
            unsafe { choose_config(display, base_attribs.as_ptr(), &mut config, 1, &mut count) };
        if chosen == 0 || count == 0 {
            let fallback = [EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT, EGL_NONE];
            chosen =
                unsafe { choose_config(display, fallback.as_ptr(), &mut config, 1, &mut count) };
        }
        if chosen == 0 || count == 0 {
            tracing::debug!("eglChooseConfig failed");
            return None;
        }
        let context_attribs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        let context =
            unsafe { create_context(display, config, ptr::null_mut(), context_attribs.as_ptr()) };
        if context.is_null() {
            tracing::debug!("eglCreateContext failed");
            return None;
        }
        if unsafe { make_current(display, ptr::null_mut(), ptr::null_mut(), context) } == 0 {
            tracing::debug!("eglMakeCurrent failed");
            return None;
        }

        let create_image = unsafe { proc_address(&get_proc, "eglCreateImageKHR")? };
        let destroy_image = unsafe { proc_address(&get_proc, "eglDestroyImageKHR")? };
        let get_error: EglGetError = *unsafe { lib_symbol::<EglGetError>(&lib, "eglGetError")? };
        let gl_gen_textures = unsafe { proc_address(&get_proc, "glGenTextures")? };
        let gl_delete_textures = unsafe { proc_address(&get_proc, "glDeleteTextures")? };
        let gl_bind_texture = unsafe { proc_address(&get_proc, "glBindTexture")? };
        let gl_tex_parameteri = unsafe { proc_address(&get_proc, "glTexParameteri")? };
        let gl_egl_image_target_texture =
            unsafe { proc_address(&get_proc, "glEGLImageTargetTexture2DOES")? };
        let gl_gen_framebuffers = unsafe { proc_address(&get_proc, "glGenFramebuffers")? };
        let gl_delete_framebuffers = unsafe { proc_address(&get_proc, "glDeleteFramebuffers")? };
        let gl_bind_framebuffer = unsafe { proc_address(&get_proc, "glBindFramebuffer")? };
        let gl_framebuffer_texture_2d =
            unsafe { proc_address(&get_proc, "glFramebufferTexture2D")? };
        let gl_check_framebuffer_status =
            unsafe { proc_address(&get_proc, "glCheckFramebufferStatus")? };
        let gl_read_pixels = unsafe { proc_address(&get_proc, "glReadPixels")? };
        let gl_pixel_storei = unsafe { proc_address(&get_proc, "glPixelStorei")? };
        let gl_finish = unsafe { proc_address(&get_proc, "glFinish")? };

        Some(Self {
            _lib: lib,
            display,
            capabilities,
            create_image,
            destroy_image,
            get_error,
            gl_gen_textures,
            gl_delete_textures,
            gl_bind_texture,
            gl_tex_parameteri,
            gl_egl_image_target_texture,
            gl_gen_framebuffers,
            gl_delete_framebuffers,
            gl_bind_framebuffer,
            gl_framebuffer_texture_2d,
            gl_check_framebuffer_status,
            gl_read_pixels,
            gl_pixel_storei,
            gl_finish,
        })
    }

    /// 通过 EGLImage 导入 dmabuf，读回为 top-down 的 32 位像素。
    pub fn read_pixels(
        &self,
        width: u32,
        height: u32,
        fourcc: u32,
        planes: &[DmabufPlane],
        format: PixelFormat,
    ) -> Option<Vec<u8>> {
        if planes.is_empty() || planes.len() > PLANE_FD.len() || width == 0 || height == 0 {
            return None;
        }
        let mut attribs = vec![
            EGL_WIDTH,
            width as i32,
            EGL_HEIGHT,
            height as i32,
            EGL_LINUX_DRM_FOURCC_EXT,
            fourcc as i32,
        ];
        for (index, plane) in planes.iter().enumerate() {
            attribs.extend([
                PLANE_FD[index],
                plane.fd,
                PLANE_OFFSET[index],
                plane.offset as i32,
                PLANE_PITCH[index],
                plane.stride as i32,
            ]);
            if self.capabilities.supports_modifiers() {
                attribs.extend([
                    PLANE_MODIFIER_LO[index],
                    (plane.modifier & 0xffff_ffff) as i32,
                    PLANE_MODIFIER_HI[index],
                    (plane.modifier >> 32) as i32,
                ]);
            }
        }
        attribs.push(EGL_NONE);

        unsafe {
            let image = (self.create_image)(
                self.display,
                ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                ptr::null_mut(),
                attribs.as_ptr(),
            );
            if image.is_null() {
                let egl_error = (self.get_error)();
                tracing::warn!(
                    egl_error,
                    fourcc,
                    width,
                    height,
                    planes = planes.len(),
                    modifier = planes.first().map(|plane| plane.modifier),
                    "eglCreateImageKHR failed"
                );
                return None;
            }
            let mut texture = 0u32;
            (self.gl_gen_textures)(1, &mut texture);
            (self.gl_bind_texture)(GL_TEXTURE_2D, texture);
            (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (self.gl_egl_image_target_texture)(GL_TEXTURE_2D, image);

            let mut framebuffer = 0u32;
            (self.gl_gen_framebuffers)(1, &mut framebuffer);
            (self.gl_bind_framebuffer)(GL_FRAMEBUFFER, framebuffer);
            (self.gl_framebuffer_texture_2d)(
                GL_FRAMEBUFFER,
                GL_COLOR_ATTACHMENT0,
                GL_TEXTURE_2D,
                texture,
                0,
            );
            let result =
                if (self.gl_check_framebuffer_status)(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE {
                    (self.gl_pixel_storei)(GL_PACK_ALIGNMENT, 1);
                    let mut rgba = vec![0u8; width as usize * height as usize * 4];
                    (self.gl_read_pixels)(
                        0,
                        0,
                        width as i32,
                        height as i32,
                        GL_RGBA,
                        GL_UNSIGNED_BYTE,
                        rgba.as_mut_ptr().cast(),
                    );
                    (self.gl_finish)();
                    Some(convert_readback(
                        &rgba,
                        width as usize,
                        height as usize,
                        format,
                    ))
                } else {
                    tracing::debug!("EGL framebuffer incomplete for dmabuf");
                    None
                };

            (self.gl_bind_framebuffer)(GL_FRAMEBUFFER, 0);
            (self.gl_delete_framebuffers)(1, &framebuffer);
            (self.gl_delete_textures)(1, &texture);
            (self.destroy_image)(self.display, image);
            result
        }
    }
}

/// EGLImage 直接作为 FBO 附件读回时行序与 dmabuf 一致（top-down），
/// 这里只按 PixelFormat 调整通道顺序。
fn convert_readback(rgba: &[u8], width: usize, height: usize, format: PixelFormat) -> Vec<u8> {
    let mut out = vec![0u8; width * height * 4];
    // Little-endian ARGB/XRGB 在内存里是 BGRA/BGRX，需要交换 R/B。
    let swap_red_blue = matches!(format, PixelFormat::Argb8888 | PixelFormat::Xrgb8888);
    for y in 0..height {
        let src_row = y * width * 4;
        let dst_row = y * width * 4;
        for x in 0..width {
            let src = src_row + x * 4;
            let dst = dst_row + x * 4;
            if swap_red_blue {
                out[dst] = rgba[src + 2];
                out[dst + 1] = rgba[src + 1];
                out[dst + 2] = rgba[src];
                out[dst + 3] = rgba[src + 3];
            } else {
                out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
            }
        }
    }
    out
}

/// 通过 libloading 获取核心 EGL 符号。
unsafe fn lib_symbol<'a, T>(lib: &'a Library, name: &str) -> Option<Symbol<'a, T>> {
    let name = CString::new(name).ok()?;
    unsafe { lib.get(name.as_bytes_with_nul()) }.ok()
}

/// 通过 `eglGetProcAddress` 获取扩展函数指针。
unsafe fn proc_address<T: Copy>(get_proc: &Symbol<EglGetProcAddress>, name: &str) -> Option<T> {
    let name = CString::new(name).ok()?;
    let ptr = unsafe { get_proc(name.as_ptr()) };
    if ptr.is_null() {
        return None;
    }
    // SAFETY：EGL 返回的扩展函数指针与 T 的签名由协议约定一致。
    Some(unsafe { std::mem::transmute_copy::<*const c_void, T>(&ptr) })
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

    #[test]
    fn readback_keeps_rows_and_swizzles_argb() {
        // FBO 附件读回保持 dmabuf 行序：第一行就是画面顶部。
        let rgba = [1, 2, 3, 4, 5, 6, 7, 8];
        let out = convert_readback(&rgba, 1, 2, PixelFormat::Argb8888);
        // ARGB8888 内存序是 BGRA。
        assert_eq!(&out[0..4], &[3, 2, 1, 4]);
        assert_eq!(&out[4..8], &[7, 6, 5, 8]);
    }

    #[test]
    fn readback_keeps_rgba_order_for_xbgr() {
        let rgba = [1, 2, 3, 255];
        let out = convert_readback(&rgba, 1, 1, PixelFormat::Xbgr8888);
        assert_eq!(&out[..], &[1, 2, 3, 255]);
    }
}
