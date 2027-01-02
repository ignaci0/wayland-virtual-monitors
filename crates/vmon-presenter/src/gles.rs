//! Minimal dynamic EGL + OpenGL ES 2.0 compositor for zero-copy DMA-BUF presentation,
//! with multi-plane DMA-BUF import and a read-only linear system-RAM copy fallback for
//! mixed-vendor multi-GPU laptops (e.g. Intel/AMD iGPU + NVIDIA dGPU).
//! Loads `libEGL.so.1` and `libGLESv2.so.2` at runtime (no C GLES headers needed).

use std::collections::HashSet;
use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use libloading::Library;
use tracing::{debug, warn};

use crate::hermes::{CapturedCursor, CapturedFrame};

type EGLDisplay = *mut c_void;
type EGLConfig = *mut c_void;
type EGLContext = *mut c_void;
type EGLSurface = *mut c_void;
type EGLImageKHR = *mut c_void;
type EGLClientBuffer = *mut c_void;
type EGLint = i32;
type EGLenum = u32;
type EGLBoolean = u32;
type GLuint = u32;
type GLint = i32;
type GLenum = u32;
type GLsizei = i32;
type GLfloat = f32;

const EGL_NO_DISPLAY: EGLDisplay = std::ptr::null_mut();
const EGL_NO_CONTEXT: EGLContext = std::ptr::null_mut();
const EGL_NO_SURFACE: EGLSurface = std::ptr::null_mut();
const EGL_NO_IMAGE_KHR: EGLImageKHR = std::ptr::null_mut();
const EGL_TRUE: EGLBoolean = 1;
const EGL_NONE: EGLint = 0x3038;
const EGL_SURFACE_TYPE: EGLint = 0x3033;
const EGL_WINDOW_BIT: EGLint = 0x0004;
const EGL_RENDERABLE_TYPE: EGLint = 0x3040;
const EGL_OPENGL_ES2_BIT: EGLint = 0x0004;
const EGL_RED_SIZE: EGLint = 0x3024;
const EGL_GREEN_SIZE: EGLint = 0x3023;
const EGL_BLUE_SIZE: EGLint = 0x3022;
const EGL_ALPHA_SIZE: EGLint = 0x3021;
const EGL_NATIVE_VISUAL_ID: EGLint = 0x302E;
const EGL_CONTEXT_CLIENT_VERSION: EGLint = 0x3098;
const EGL_OPENGL_ES_API: EGLenum = 0x30A0;
const EGL_PLATFORM_GBM_KHR: EGLenum = 0x31D7;

const DRM_FORMAT_XRGB8888: u32 = 0x34325258;
const DRM_FORMAT_ARGB8888: u32 = 0x34325241;
const DRM_FORMAT_XBGR8888: u32 = 0x34324258;
const DRM_FORMAT_ABGR8888: u32 = 0x34324241;
const DRM_FORMAT_XRGB2101010: u32 = 0x30335258;
const DRM_FORMAT_ARGB2101010: u32 = 0x30335241;
const DRM_FORMAT_XBGR2101010: u32 = 0x30334258;
const DRM_FORMAT_ABGR2101010: u32 = 0x30334241;

const EGL_LINUX_DMA_BUF_EXT: EGLenum = 0x3270;
const EGL_WIDTH: EGLint = 0x3057;
const EGL_HEIGHT: EGLint = 0x3056;
const EGL_LINUX_DRM_FOURCC_EXT: EGLint = 0x3271;

const EGL_DMA_BUF_PLANE0_FD_EXT: EGLint = 0x3272;
const EGL_DMA_BUF_PLANE0_OFFSET_EXT: EGLint = 0x3273;
const EGL_DMA_BUF_PLANE0_PITCH_EXT: EGLint = 0x3274;
const EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT: EGLint = 0x3443;
const EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT: EGLint = 0x3444;

const EGL_DMA_BUF_PLANE1_FD_EXT: EGLint = 0x3275;
const EGL_DMA_BUF_PLANE1_OFFSET_EXT: EGLint = 0x3276;
const EGL_DMA_BUF_PLANE1_PITCH_EXT: EGLint = 0x3277;
const EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT: EGLint = 0x3445;
const EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT: EGLint = 0x3446;

const EGL_DMA_BUF_PLANE2_FD_EXT: EGLint = 0x3278;
const EGL_DMA_BUF_PLANE2_OFFSET_EXT: EGLint = 0x3279;
const EGL_DMA_BUF_PLANE2_PITCH_EXT: EGLint = 0x327A;
const EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT: EGLint = 0x3447;
const EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT: EGLint = 0x3448;

const EGL_DMA_BUF_PLANE3_FD_EXT: EGLint = 0x3440;
const EGL_DMA_BUF_PLANE3_OFFSET_EXT: EGLint = 0x3441;
const EGL_DMA_BUF_PLANE3_PITCH_EXT: EGLint = 0x3442;
const EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT: EGLint = 0x3449;
const EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT: EGLint = 0x344A;

const PLANE_ATTRS: [(EGLint, EGLint, EGLint, EGLint, EGLint); 4] = [
    (
        EGL_DMA_BUF_PLANE0_FD_EXT,
        EGL_DMA_BUF_PLANE0_OFFSET_EXT,
        EGL_DMA_BUF_PLANE0_PITCH_EXT,
        EGL_DMA_BUF_PLANE0_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE0_MODIFIER_HI_EXT,
    ),
    (
        EGL_DMA_BUF_PLANE1_FD_EXT,
        EGL_DMA_BUF_PLANE1_OFFSET_EXT,
        EGL_DMA_BUF_PLANE1_PITCH_EXT,
        EGL_DMA_BUF_PLANE1_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE1_MODIFIER_HI_EXT,
    ),
    (
        EGL_DMA_BUF_PLANE2_FD_EXT,
        EGL_DMA_BUF_PLANE2_OFFSET_EXT,
        EGL_DMA_BUF_PLANE2_PITCH_EXT,
        EGL_DMA_BUF_PLANE2_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE2_MODIFIER_HI_EXT,
    ),
    (
        EGL_DMA_BUF_PLANE3_FD_EXT,
        EGL_DMA_BUF_PLANE3_OFFSET_EXT,
        EGL_DMA_BUF_PLANE3_PITCH_EXT,
        EGL_DMA_BUF_PLANE3_MODIFIER_LO_EXT,
        EGL_DMA_BUF_PLANE3_MODIFIER_HI_EXT,
    ),
];

const DRM_FORMAT_MOD_LINEAR: u64 = 0;
const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

// Linux `DMA_BUF_IOCTL_SYNC` (`<linux/dma-buf.h>`)
#[repr(C)]
struct DmaBufSync {
    flags: u64,
}
const DMA_BUF_SYNC_READ: u64 = 1 << 0;
const DMA_BUF_SYNC_START: u64 = 0 << 2;
const DMA_BUF_SYNC_END: u64 = 1 << 2;
// _IOW('b', 0, struct dma_buf_sync)
const DMA_BUF_IOCTL_SYNC: libc::c_ulong =
    (1u64 << 30) | ((b'b' as u64) << 8) | ((std::mem::size_of::<DmaBufSync>() as u64) << 16);

const GL_VERTEX_SHADER: GLenum = 0x8B31;
const GL_FRAGMENT_SHADER: GLenum = 0x8B30;
const GL_COMPILE_STATUS: GLenum = 0x8B81;
const GL_LINK_STATUS: GLenum = 0x8B82;
const GL_COLOR_BUFFER_BIT: GLenum = 0x00004000;
const GL_TEXTURE_2D: GLenum = 0x0DE1;
const GL_TEXTURE0: GLenum = 0x84C0;
const GL_TEXTURE_MIN_FILTER: GLenum = 0x2801;
const GL_TEXTURE_MAG_FILTER: GLenum = 0x2800;
const GL_TEXTURE_WRAP_S: GLenum = 0x2802;
const GL_TEXTURE_WRAP_T: GLenum = 0x2803;
const GL_LINEAR: GLint = 0x2601;
const GL_CLAMP_TO_EDGE: GLint = 0x812F;
const GL_FLOAT: GLenum = 0x1406;
const GL_UNSIGNED_BYTE: GLenum = 0x1401;
const GL_RGBA: GLenum = 0x1908;
const GL_UNPACK_ALIGNMENT: GLenum = 0x0CF5;
const GL_TRIANGLE_STRIP: GLenum = 0x0005;
const GL_BLEND: GLenum = 0x0BE2;
const GL_ONE: GLenum = 0x0001;
const GL_ONE_MINUS_SRC_ALPHA: GLenum = 0x0303;

type FnEglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *const c_void;
type FnEglGetError = unsafe extern "C" fn() -> EGLint;
type FnEglGetCurrentContext = unsafe extern "C" fn() -> EGLContext;
type FnEglGetPlatformDisplayExt =
    unsafe extern "C" fn(EGLenum, *mut c_void, *const EGLint) -> EGLDisplay;
type FnEglInitialize = unsafe extern "C" fn(EGLDisplay, *mut EGLint, *mut EGLint) -> EGLBoolean;
type FnEglBindApi = unsafe extern "C" fn(EGLenum) -> EGLBoolean;
type FnEglChooseConfig =
    unsafe extern "C" fn(EGLDisplay, *const EGLint, *mut EGLConfig, EGLint, *mut EGLint) -> EGLBoolean;
type FnEglGetConfigAttrib =
    unsafe extern "C" fn(EGLDisplay, EGLConfig, EGLint, *mut EGLint) -> EGLBoolean;
type FnEglCreateContext =
    unsafe extern "C" fn(EGLDisplay, EGLConfig, EGLContext, *const EGLint) -> EGLContext;
type FnEglCreateWindowSurface =
    unsafe extern "C" fn(EGLDisplay, EGLConfig, *mut c_void, *const EGLint) -> EGLSurface;
type FnEglCreatePlatformWindowSurfaceExt =
    unsafe extern "C" fn(EGLDisplay, EGLConfig, *mut c_void, *const EGLint) -> EGLSurface;
type FnEglMakeCurrent =
    unsafe extern "C" fn(EGLDisplay, EGLSurface, EGLSurface, EGLContext) -> EGLBoolean;
type FnEglSwapBuffers = unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean;
type FnEglCreateImageKhr = unsafe extern "C" fn(
    EGLDisplay,
    EGLContext,
    EGLenum,
    EGLClientBuffer,
    *const EGLint,
) -> EGLImageKHR;
type FnEglDestroyImageKhr = unsafe extern "C" fn(EGLDisplay, EGLImageKHR) -> EGLBoolean;
type FnEglDestroySurface = unsafe extern "C" fn(EGLDisplay, EGLSurface) -> EGLBoolean;
type FnEglDestroyContext = unsafe extern "C" fn(EGLDisplay, EGLContext) -> EGLBoolean;
type FnEglTerminate = unsafe extern "C" fn(EGLDisplay) -> EGLBoolean;

type FnGlCreateShader = unsafe extern "C" fn(GLenum) -> GLuint;
type FnGlShaderSource =
    unsafe extern "C" fn(GLuint, GLsizei, *const *const c_char, *const GLint);
type FnGlCompileShader = unsafe extern "C" fn(GLuint);
type FnGlGetShaderiv = unsafe extern "C" fn(GLuint, GLenum, *mut GLint);
type FnGlCreateProgram = unsafe extern "C" fn() -> GLuint;
type FnGlAttachShader = unsafe extern "C" fn(GLuint, GLuint);
type FnGlLinkProgram = unsafe extern "C" fn(GLuint);
type FnGlGetProgramiv = unsafe extern "C" fn(GLuint, GLenum, *mut GLint);
type FnGlDeleteShader = unsafe extern "C" fn(GLuint);
type FnGlDeleteProgram = unsafe extern "C" fn(GLuint);
type FnGlUseProgram = unsafe extern "C" fn(GLuint);
type FnGlGetAttribLocation = unsafe extern "C" fn(GLuint, *const c_char) -> GLint;
type FnGlGetUniformLocation = unsafe extern "C" fn(GLuint, *const c_char) -> GLint;
type FnGlUniform1i = unsafe extern "C" fn(GLint, GLint);
type FnGlViewport = unsafe extern "C" fn(GLint, GLint, GLsizei, GLsizei);
type FnGlClearColor = unsafe extern "C" fn(GLfloat, GLfloat, GLfloat, GLfloat);
type FnGlClear = unsafe extern "C" fn(GLenum);
type FnGlGenTextures = unsafe extern "C" fn(GLsizei, *mut GLuint);
type FnGlDeleteTextures = unsafe extern "C" fn(GLsizei, *const GLuint);
type FnGlActiveTexture = unsafe extern "C" fn(GLenum);
type FnGlBindTexture = unsafe extern "C" fn(GLenum, GLuint);
type FnGlTexParameteri = unsafe extern "C" fn(GLenum, GLenum, GLint);
type FnGlPixelStorei = unsafe extern "C" fn(GLenum, GLint);
type FnGlTexImage2D = unsafe extern "C" fn(
    GLenum,
    GLint,
    GLint,
    GLsizei,
    GLsizei,
    GLint,
    GLenum,
    GLenum,
    *const c_void,
);
type FnGlEnableVertexAttribArray = unsafe extern "C" fn(c_uint);
type FnGlVertexAttribPointer =
    unsafe extern "C" fn(c_uint, GLint, GLenum, u8, GLsizei, *const c_void);
type FnGlDrawArrays = unsafe extern "C" fn(GLenum, GLint, GLsizei);
type FnGlEnable = unsafe extern "C" fn(GLenum);
type FnGlDisable = unsafe extern "C" fn(GLenum);
type FnGlBlendFunc = unsafe extern "C" fn(GLenum, GLenum);
type FnGlFinish = unsafe extern "C" fn();
type FnGlEglImageTargetTexture2dOes = unsafe extern "C" fn(GLenum, EGLImageKHR);

pub struct GlesCompositor {
    _egl_lib: Library,
    _gles_lib: Library,
    display: EGLDisplay,
    context: EGLContext,
    surface: EGLSurface,
    program: GLuint,
    pos_attr: GLuint,
    uv_attr: GLuint,
    mode_uni: GLint,
    phys_w: u32,
    phys_h: u32,

    egl_get_current_context: FnEglGetCurrentContext,
    egl_make_current: FnEglMakeCurrent,
    egl_swap_buffers: FnEglSwapBuffers,
    egl_create_image_khr: FnEglCreateImageKhr,
    egl_destroy_image_khr: FnEglDestroyImageKhr,
    egl_destroy_surface: FnEglDestroySurface,
    egl_destroy_context: FnEglDestroyContext,
    egl_terminate: FnEglTerminate,

    gl_delete_program: FnGlDeleteProgram,
    gl_use_program: FnGlUseProgram,
    gl_uniform1i: FnGlUniform1i,
    gl_viewport: FnGlViewport,
    gl_clear_color: FnGlClearColor,
    gl_clear: FnGlClear,
    gl_gen_textures: FnGlGenTextures,
    gl_delete_textures: FnGlDeleteTextures,
    gl_active_texture: FnGlActiveTexture,
    gl_bind_texture: FnGlBindTexture,
    gl_tex_parameteri: FnGlTexParameteri,
    gl_pixel_storei: FnGlPixelStorei,
    gl_tex_image_2d: FnGlTexImage2D,
    gl_enable_vertex_attrib_array: FnGlEnableVertexAttribArray,
    gl_vertex_attrib_pointer: FnGlVertexAttribPointer,
    gl_draw_arrays: FnGlDrawArrays,
    gl_enable: FnGlEnable,
    gl_disable: FnGlDisable,
    gl_blend_func: FnGlBlendFunc,
    gl_finish: FnGlFinish,
    gl_egl_image_target_tex: FnGlEglImageTargetTexture2dOes,

    pending_textures: Vec<GLuint>,
    pending_images: Vec<EGLImageKHR>,
    logged_import_failures: HashSet<(u32, u64)>,
    cpu_fallback_scratch: Vec<u8>,
    cpu_fallback_active: Arc<AtomicBool>,
}

impl GlesCompositor {
    /// # Safety
    /// `gbm_device_ptr` and `gbm_surface_ptr` must be valid raw pointers from `gbm` that outlive this compositor.
    pub unsafe fn new(
        gbm_device_ptr: *mut c_void,
        gbm_surface_ptr: *mut c_void,
        phys_w: u32,
        phys_h: u32,
        ten_bit: bool,
        cpu_fallback_active: Arc<AtomicBool>,
    ) -> Result<Self> {
        let egl_lib = Library::new("libEGL.so.1").context("load libEGL.so.1")?;
        let gles_lib = Library::new("libGLESv2.so.2").context("load libGLESv2.so.2")?;

        let egl_get_proc: FnEglGetProcAddress = *egl_lib.get(b"eglGetProcAddress\0")?;
        let egl_get_error: FnEglGetError = *egl_lib.get(b"eglGetError\0")?;
        let egl_get_current_context: FnEglGetCurrentContext =
            *egl_lib.get(b"eglGetCurrentContext\0")?;
        let egl_initialize: FnEglInitialize = *egl_lib.get(b"eglInitialize\0")?;
        let egl_bind_api: FnEglBindApi = *egl_lib.get(b"eglBindAPI\0")?;
        let egl_choose_config: FnEglChooseConfig = *egl_lib.get(b"eglChooseConfig\0")?;
        let egl_get_config_attrib: FnEglGetConfigAttrib =
            *egl_lib.get(b"eglGetConfigAttrib\0")?;
        let egl_create_context: FnEglCreateContext = *egl_lib.get(b"eglCreateContext\0")?;
        let egl_create_window_surface: FnEglCreateWindowSurface =
            *egl_lib.get(b"eglCreateWindowSurface\0")?;
        let egl_create_platform_window_surface: Option<FnEglCreatePlatformWindowSurfaceExt> =
            load_egl_ext(egl_get_proc, "eglCreatePlatformWindowSurfaceEXT").ok();
        let egl_make_current: FnEglMakeCurrent = *egl_lib.get(b"eglMakeCurrent\0")?;
        let egl_swap_buffers: FnEglSwapBuffers = *egl_lib.get(b"eglSwapBuffers\0")?;
        let egl_destroy_surface: FnEglDestroySurface = *egl_lib.get(b"eglDestroySurface\0")?;
        let egl_destroy_context: FnEglDestroyContext = *egl_lib.get(b"eglDestroyContext\0")?;
        let egl_terminate: FnEglTerminate = *egl_lib.get(b"eglTerminate\0")?;

        let egl_get_platform_display: FnEglGetPlatformDisplayExt =
            load_egl_ext(egl_get_proc, "eglGetPlatformDisplayEXT")?;
        let egl_create_image_khr: FnEglCreateImageKhr =
            load_egl_ext(egl_get_proc, "eglCreateImageKHR")?;
        let egl_destroy_image_khr: FnEglDestroyImageKhr =
            load_egl_ext(egl_get_proc, "eglDestroyImageKHR")?;
        let gl_egl_image_target_tex: FnGlEglImageTargetTexture2dOes =
            load_egl_ext(egl_get_proc, "glEGLImageTargetTexture2DOES")?;

        let display = egl_get_platform_display(
            EGL_PLATFORM_GBM_KHR,
            gbm_device_ptr,
            std::ptr::null(),
        );
        if display == EGL_NO_DISPLAY {
            bail!("eglGetPlatformDisplayEXT(EGL_PLATFORM_GBM_KHR) returned EGL_NO_DISPLAY");
        }

        struct EglInitGuard {
            display: EGLDisplay,
            context: EGLContext,
            surface: EGLSurface,
            initialized: bool,
            make_current: FnEglMakeCurrent,
            destroy_surface: FnEglDestroySurface,
            destroy_context: FnEglDestroyContext,
            terminate: FnEglTerminate,
            active: bool,
        }

        impl Drop for EglInitGuard {
            fn drop(&mut self) {
                if !self.active {
                    return;
                }
                unsafe {
                    if self.initialized {
                        (self.make_current)(
                            self.display,
                            EGL_NO_SURFACE,
                            EGL_NO_SURFACE,
                            EGL_NO_CONTEXT,
                        );
                    }
                    if self.surface != EGL_NO_SURFACE {
                        (self.destroy_surface)(self.display, self.surface);
                    }
                    if self.context != EGL_NO_CONTEXT {
                        (self.destroy_context)(self.display, self.context);
                    }
                    if self.initialized {
                        (self.terminate)(self.display);
                    }
                }
            }
        }

        let mut init_guard = EglInitGuard {
            display,
            context: EGL_NO_CONTEXT,
            surface: EGL_NO_SURFACE,
            initialized: false,
            make_current: egl_make_current,
            destroy_surface: egl_destroy_surface,
            destroy_context: egl_destroy_context,
            terminate: egl_terminate,
            active: true,
        };

        let (mut major, mut minor) = (0, 0);
        if egl_initialize(display, &mut major, &mut minor) != EGL_TRUE {
            bail!("eglInitialize failed");
        }
        init_guard.initialized = true;
        debug!(major, minor, "EGL initialized on GBM device");

        if egl_bind_api(EGL_OPENGL_ES_API) != EGL_TRUE {
            bail!("eglBindAPI(EGL_OPENGL_ES_API) failed");
        }

        let channel_bits = if ten_bit { 10 } else { 8 };
        let target_visual = if ten_bit {
            DRM_FORMAT_XRGB2101010 as EGLint
        } else {
            DRM_FORMAT_XRGB8888 as EGLint
        };

        let cfg_attribs = [
            EGL_SURFACE_TYPE,
            EGL_WINDOW_BIT,
            EGL_RENDERABLE_TYPE,
            EGL_OPENGL_ES2_BIT,
            EGL_RED_SIZE,
            channel_bits,
            EGL_GREEN_SIZE,
            channel_bits,
            EGL_BLUE_SIZE,
            channel_bits,
            EGL_ALPHA_SIZE,
            0,
            EGL_NONE,
        ];
        let mut configs: [EGLConfig; 64] = [std::ptr::null_mut(); 64];
        let mut num_configs: EGLint = 0;
        if egl_choose_config(
            display,
            cfg_attribs.as_ptr(),
            configs.as_mut_ptr(),
            configs.len() as EGLint,
            &mut num_configs,
        ) != EGL_TRUE
            || num_configs < 1
        {
            bail!(
                "eglChooseConfig failed to find a {channel_bits}-bit RGB GLES2 config (eglGetError=0x{:x})",
                egl_get_error()
            );
        }

        let mut matched_config: Option<EGLConfig> = None;
        for &cand in &configs[..(num_configs as usize)] {
            let mut visual_id: EGLint = 0;
            if egl_get_config_attrib(display, cand, EGL_NATIVE_VISUAL_ID, &mut visual_id)
                == EGL_TRUE
                && visual_id == target_visual
            {
                matched_config = Some(cand);
                break;
            }
        }
        let Some(config) = matched_config else {
            bail!(
                "no EGL config matched required EGL_NATIVE_VISUAL_ID 0x{:08x} ({num_configs} candidates checked)",
                target_visual
            );
        };
        let matched_visual = target_visual;
        debug!(
            num_configs,
            ten_bit,
            matched_visual = format!("0x{:08x}", matched_visual),
            "selected EGL config for GBM surface"
        );

        let ctx_attribs = [EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE];
        let context = egl_create_context(display, config, EGL_NO_CONTEXT, ctx_attribs.as_ptr());
        if context == EGL_NO_CONTEXT {
            bail!(
                "eglCreateContext failed (eglGetError=0x{:x})",
                egl_get_error()
            );
        }
        init_guard.context = context;

        let surface = if let Some(create_plat) = egl_create_platform_window_surface {
            create_plat(display, config, gbm_surface_ptr, std::ptr::null())
        } else {
            egl_create_window_surface(display, config, gbm_surface_ptr, std::ptr::null())
        };
        if surface == EGL_NO_SURFACE {
            bail!(
                "eglCreateWindowSurface failed (eglGetError=0x{:x}, matched_visual=0x{:08x})",
                egl_get_error(),
                matched_visual
            );
        }
        init_guard.surface = surface;

        if egl_make_current(display, surface, surface, context) != EGL_TRUE {
            bail!(
                "eglMakeCurrent failed (eglGetError=0x{:x})",
                egl_get_error()
            );
        }

        let gl_create_shader: FnGlCreateShader = *gles_lib.get(b"glCreateShader\0")?;
        let gl_shader_source: FnGlShaderSource = *gles_lib.get(b"glShaderSource\0")?;
        let gl_compile_shader: FnGlCompileShader = *gles_lib.get(b"glCompileShader\0")?;
        let gl_get_shaderiv: FnGlGetShaderiv = *gles_lib.get(b"glGetShaderiv\0")?;
        let gl_create_program: FnGlCreateProgram = *gles_lib.get(b"glCreateProgram\0")?;
        let gl_attach_shader: FnGlAttachShader = *gles_lib.get(b"glAttachShader\0")?;
        let gl_link_program: FnGlLinkProgram = *gles_lib.get(b"glLinkProgram\0")?;
        let gl_get_programiv: FnGlGetProgramiv = *gles_lib.get(b"glGetProgramiv\0")?;
        let gl_delete_shader: FnGlDeleteShader = *gles_lib.get(b"glDeleteShader\0")?;
        let gl_delete_program: FnGlDeleteProgram = *gles_lib.get(b"glDeleteProgram\0")?;
        let gl_use_program: FnGlUseProgram = *gles_lib.get(b"glUseProgram\0")?;
        let gl_get_attrib: FnGlGetAttribLocation = *gles_lib.get(b"glGetAttribLocation\0")?;
        let gl_get_uniform: FnGlGetUniformLocation = *gles_lib.get(b"glGetUniformLocation\0")?;
        let gl_uniform1i: FnGlUniform1i = *gles_lib.get(b"glUniform1i\0")?;
        let gl_viewport: FnGlViewport = *gles_lib.get(b"glViewport\0")?;
        let gl_clear_color: FnGlClearColor = *gles_lib.get(b"glClearColor\0")?;
        let gl_clear: FnGlClear = *gles_lib.get(b"glClear\0")?;
        let gl_gen_textures: FnGlGenTextures = *gles_lib.get(b"glGenTextures\0")?;
        let gl_delete_textures: FnGlDeleteTextures = *gles_lib.get(b"glDeleteTextures\0")?;
        let gl_active_texture: FnGlActiveTexture = *gles_lib.get(b"glActiveTexture\0")?;
        let gl_bind_texture: FnGlBindTexture = *gles_lib.get(b"glBindTexture\0")?;
        let gl_tex_parameteri: FnGlTexParameteri = *gles_lib.get(b"glTexParameteri\0")?;
        let gl_pixel_storei: FnGlPixelStorei = *gles_lib.get(b"glPixelStorei\0")?;
        let gl_tex_image_2d: FnGlTexImage2D = *gles_lib.get(b"glTexImage2D\0")?;
        let gl_enable_vertex_attrib_array: FnGlEnableVertexAttribArray =
            *gles_lib.get(b"glEnableVertexAttribArray\0")?;
        let gl_vertex_attrib_pointer: FnGlVertexAttribPointer =
            *gles_lib.get(b"glVertexAttribPointer\0")?;
        let gl_draw_arrays: FnGlDrawArrays = *gles_lib.get(b"glDrawArrays\0")?;
        let gl_enable: FnGlEnable = *gles_lib.get(b"glEnable\0")?;
        let gl_disable: FnGlDisable = *gles_lib.get(b"glDisable\0")?;
        let gl_blend_func: FnGlBlendFunc = *gles_lib.get(b"glBlendFunc\0")?;
        let gl_finish: FnGlFinish = *gles_lib.get(b"glFinish\0")?;

        let vs_src = CString::new(
            "attribute vec2 a_pos;
             attribute vec2 a_uv;
             varying vec2 v_uv;
             void main() {
                 v_uv = a_uv;
                 gl_Position = vec4(a_pos, 0.0, 1.0);
             }",
        )?;
        let fs_src = CString::new(
            "precision highp float;
             uniform sampler2D u_tex;
             uniform int u_mode;
             varying vec2 v_uv;

             vec3 srgb_to_linear(vec3 c) {
                 vec3 lo = c / 12.92;
                 vec3 hi = pow((c + 0.055) / 1.055, vec3(2.4));
                 return mix(lo, hi, step(vec3(0.04045), c));
             }

             vec3 linear_to_pq(vec3 l) {
                 vec3 y = clamp(l, 0.0, 1.0);
                 float m1 = 0.1593017578125;
                 float m2 = 78.84375;
                 float c1 = 0.8359375;
                 float c2 = 18.8515625;
                 float c3 = 18.6875;
                 vec3 ym1 = pow(y, vec3(m1));
                 return pow((c1 + c2 * ym1) / (1.0 + c3 * ym1), vec3(m2));
             }

             void main() {
                 vec4 col = texture2D(u_tex, v_uv);
                 if (u_mode == 1) {
                     // Convert SDR sRGB into BT.2020 PQ at 203 nits reference white
                     vec3 lin709 = srgb_to_linear(col.rgb);
                     mat3 to2020 = mat3(
                         0.6274040, 0.0690970, 0.0163916,
                         0.3292820, 0.9195400, 0.0880132,
                         0.0433136, 0.0113612, 0.8955950
                     );
                     vec3 lin2020 = max(to2020 * lin709, vec3(0.0)) * (203.0 / 10000.0);
                     col.rgb = linear_to_pq(lin2020);
                 } else if (u_mode == 2) {
                     // Premultiplied SDR ARGB8888 cursor -> unpremultiply, convert to BT.2020 PQ, re-premultiply
                     float a = col.a;
                     if (a > 0.0001) {
                         vec3 straight = clamp(col.rgb / a, 0.0, 1.0);
                         vec3 lin709 = srgb_to_linear(straight);
                         mat3 to2020 = mat3(
                             0.6274040, 0.0690970, 0.0163916,
                             0.3292820, 0.9195400, 0.0880132,
                             0.0433136, 0.0113612, 0.8955950
                         );
                         vec3 lin2020 = max(to2020 * lin709, vec3(0.0)) * (203.0 / 10000.0);
                         col.rgb = linear_to_pq(lin2020) * a;
                     }
                 }
                 gl_FragColor = col;
             }",
        )?;

        let vs = compile_shader(
            gl_create_shader,
            gl_shader_source,
            gl_compile_shader,
            gl_get_shaderiv,
            gl_delete_shader,
            GL_VERTEX_SHADER,
            &vs_src,
        )?;
        let fs = match compile_shader(
            gl_create_shader,
            gl_shader_source,
            gl_compile_shader,
            gl_get_shaderiv,
            gl_delete_shader,
            GL_FRAGMENT_SHADER,
            &fs_src,
        ) {
            Ok(shader) => shader,
            Err(err) => {
                gl_delete_shader(vs);
                return Err(err);
            }
        };

        let program = gl_create_program();
        gl_attach_shader(program, vs);
        gl_attach_shader(program, fs);
        gl_link_program(program);
        let mut linked = 0;
        gl_get_programiv(program, GL_LINK_STATUS, &mut linked);
        gl_delete_shader(vs);
        gl_delete_shader(fs);
        if linked == 0 {
            gl_delete_program(program);
            bail!("failed to link GLES2 blit shader program");
        }

        gl_use_program(program);
        let pos_attr = gl_get_attrib(program, b"a_pos\0".as_ptr() as *const c_char) as GLuint;
        let uv_attr = gl_get_attrib(program, b"a_uv\0".as_ptr() as *const c_char) as GLuint;
        let tex_uni = gl_get_uniform(program, b"u_tex\0".as_ptr() as *const c_char);
        let mode_uni = gl_get_uniform(program, b"u_mode\0".as_ptr() as *const c_char);
        gl_uniform1i(tex_uni, 0);
        gl_uniform1i(mode_uni, 0);

        init_guard.active = false;

        Ok(Self {
            _egl_lib: egl_lib,
            _gles_lib: gles_lib,
            display,
            context,
            surface,
            program,
            pos_attr,
            uv_attr,
            mode_uni,
            phys_w,
            phys_h,
            egl_get_current_context,
            egl_make_current,
            egl_swap_buffers,
            egl_create_image_khr,
            egl_destroy_image_khr,
            egl_destroy_surface,
            egl_destroy_context,
            egl_terminate,
            gl_delete_program,
            gl_use_program,
            gl_uniform1i,
            gl_viewport,
            gl_clear_color,
            gl_clear,
            gl_gen_textures,
            gl_delete_textures,
            gl_active_texture,
            gl_bind_texture,
            gl_tex_parameteri,
            gl_pixel_storei,
            gl_tex_image_2d,
            gl_enable_vertex_attrib_array,
            gl_vertex_attrib_pointer,
            gl_draw_arrays,
            gl_enable,
            gl_disable,
            gl_blend_func,
            gl_finish,
            gl_egl_image_target_tex,
            pending_textures: Vec::new(),
            pending_images: Vec::new(),
            logged_import_failures: HashSet::new(),
            cpu_fallback_scratch: Vec::new(),
            cpu_fallback_active,
        })
    }

    /// Ensure this compositor's EGL context is current on the calling thread.
    pub fn ensure_current(&mut self) -> Result<()> {
        unsafe {
            if (self.egl_get_current_context)() != self.context
                && (self.egl_make_current)(self.display, self.surface, self.surface, self.context)
                    != EGL_TRUE
            {
                bail!("eglMakeCurrent failed in ensure_current()");
            }
        }
        Ok(())
    }

    pub fn begin_frame(&mut self) -> Result<()> {
        self.ensure_current()?;
        unsafe {
            (self.gl_viewport)(0, 0, self.phys_w as GLsizei, self.phys_h as GLsizei);
            (self.gl_clear_color)(0.0, 0.0, 0.0, 1.0);
            (self.gl_clear)(GL_COLOR_BUFFER_BIT);
            (self.gl_use_program)(self.program);
        }
        Ok(())
    }

    pub fn blit_frame(
        &mut self,
        frame: &CapturedFrame,
        dst_x: u32,
        dst_y: u32,
        dst_w: u32,
        dst_h: u32,
        convert_sdr_to_pq: bool,
    ) {
        if let Some(ref sync_fd) = frame.sync_file_fd {
            wait_sync_file(sync_fd.as_raw_fd(), 50);
        }
        if frame.dma_buf_fds.is_empty() {
            return;
        }
        let plane_fds: Vec<c_int> = frame.dma_buf_fds.iter().map(|f| f.as_raw_fd()).collect();
        unsafe {
            (self.gl_disable)(GL_BLEND);
            (self.gl_uniform1i)(self.mode_uni, if convert_sdr_to_pq { 1 } else { 0 });
            self.blit_dmabuf(
                &plane_fds,
                frame.width,
                frame.height,
                frame.format,
                frame.modifier,
                &frame.offset,
                &frame.pitch,
                dst_x as i32,
                dst_y as i32,
                dst_w,
                dst_h,
                0.0,
                0.0,
                1.0,
                1.0,
            );
        }
    }

    pub fn blit_cursor(
        &mut self,
        cursor: &CapturedCursor,
        monitor_x: u32,
        monitor_y: u32,
        convert_sdr_to_pq: bool,
    ) {
        if !cursor.visible {
            return;
        }
        if let Some(ref sync_fd) = cursor.sync_file_fd {
            wait_sync_file(sync_fd.as_raw_fd(), 20);
        }
        let Some(ref dmabuf) = cursor.dma_buf_fd else {
            return;
        };
        if cursor.width == 0 || cursor.height == 0 || cursor.crtc_w == 0 || cursor.crtc_h == 0 {
            return;
        }
        let w_f = cursor.width as f32;
        let h_f = cursor.height as f32;
        let u0 = ((cursor.src_x as f32) / 65536.0 / w_f).clamp(0.0, 1.0);
        let v0 = ((cursor.src_y as f32) / 65536.0 / h_f).clamp(0.0, 1.0);
        let u1 = (((cursor.src_x + cursor.src_w) as f32) / 65536.0 / w_f).clamp(0.0, 1.0);
        let v1 = (((cursor.src_y + cursor.src_h) as f32) / 65536.0 / h_f).clamp(0.0, 1.0);
        let plane_fds = [dmabuf.as_raw_fd()];
        unsafe {
            (self.gl_enable)(GL_BLEND);
            // DRM cursor planes use premultiplied ARGB8888 alpha.
            (self.gl_blend_func)(GL_ONE, GL_ONE_MINUS_SRC_ALPHA);
            (self.gl_uniform1i)(self.mode_uni, if convert_sdr_to_pq { 2 } else { 0 });
            self.blit_dmabuf(
                &plane_fds,
                cursor.width,
                cursor.height,
                cursor.format,
                cursor.modifier,
                &cursor.offset,
                &cursor.pitch,
                monitor_x as i32 + cursor.crtc_x,
                monitor_y as i32 + cursor.crtc_y,
                cursor.crtc_w,
                cursor.crtc_h,
                u0,
                v0,
                u1,
                v1,
            );
            (self.gl_disable)(GL_BLEND);
        }
    }

    pub fn end_frame_and_swap(&mut self) -> Result<()> {
        self.ensure_current()?;
        unsafe {
            (self.gl_finish)();
            if !self.pending_textures.is_empty() {
                (self.gl_delete_textures)(
                    self.pending_textures.len() as GLsizei,
                    self.pending_textures.as_ptr(),
                );
                self.pending_textures.clear();
            }
            for image in self.pending_images.drain(..) {
                (self.egl_destroy_image_khr)(self.display, image);
            }
            if (self.egl_swap_buffers)(self.display, self.surface) != EGL_TRUE {
                bail!("eglSwapBuffers failed");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn blit_dmabuf(
        &mut self,
        plane_fds: &[c_int],
        width: u32,
        height: u32,
        fourcc: u32,
        modifier: u64,
        offsets: &[u32; 4],
        pitches: &[u32; 4],
        dst_x: i32,
        dst_y: i32,
        dst_w: u32,
        dst_h: u32,
        u0: f32,
        v0: f32,
        u1: f32,
        v1: f32,
    ) {
        let num_planes = plane_fds.len().min(4);
        if num_planes == 0 {
            return;
        }

        let mut attribs = Vec::with_capacity(8 + num_planes * 10);
        attribs.extend_from_slice(&[
            EGL_WIDTH,
            width as EGLint,
            EGL_HEIGHT,
            height as EGLint,
            EGL_LINUX_DRM_FOURCC_EXT,
            fourcc as EGLint,
        ]);
        for (i, &fd) in plane_fds.iter().take(num_planes).enumerate() {
            let (fd_k, off_k, pitch_k, mod_lo_k, mod_hi_k) = PLANE_ATTRS[i];
            attribs.extend_from_slice(&[
                fd_k,
                fd,
                off_k,
                offsets[i] as EGLint,
                pitch_k,
                pitches[i] as EGLint,
            ]);
            if modifier != DRM_FORMAT_MOD_INVALID {
                attribs.extend_from_slice(&[
                    mod_lo_k,
                    (modifier & 0xffff_ffff) as EGLint,
                    mod_hi_k,
                    (modifier >> 32) as EGLint,
                ]);
            }
        }
        attribs.push(EGL_NONE);

        let image = (self.egl_create_image_khr)(
            self.display,
            EGL_NO_CONTEXT,
            EGL_LINUX_DMA_BUF_EXT,
            std::ptr::null_mut(),
            attribs.as_ptr(),
        );

        let mut tex: GLuint = 0;
        let mut imported_image: Option<EGLImageKHR> = None;

        if image != EGL_NO_IMAGE_KHR {
            (self.gl_gen_textures)(1, &mut tex);
            (self.gl_active_texture)(GL_TEXTURE0);
            (self.gl_bind_texture)(GL_TEXTURE_2D, tex);
            (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
            (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
            (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
            (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
            (self.gl_egl_image_target_tex)(GL_TEXTURE_2D, image);
            imported_image = Some(image);
            self.cpu_fallback_active.store(false, Ordering::Relaxed);
        } else {
            // Cross-GPU mixed-vendor fallback (e.g. Intel/AMD iGPU <-> NVIDIA dGPU):
            // copy linear DMA-BUF through system RAM via DMA_BUF_IOCTL_SYNC + mmap -> glTexImage2D.
            if self.logged_import_failures.insert((fourcc, modifier)) {
                warn!(
                    width,
                    height,
                    fourcc = format!("0x{fourcc:08x}"),
                    modifier = format!("0x{modifier:016x}"),
                    planes = num_planes,
                    "eglCreateImageKHR failed for DMA-BUF; attempting linear system-RAM copy fallback"
                );
            }
            if !self.upload_linear_dmabuf_cpu_fallback(
                plane_fds[0],
                width,
                height,
                fourcc,
                modifier,
                offsets[0],
                pitches[0],
                &mut tex,
            ) {
                return;
            }
            self.cpu_fallback_active.store(true, Ordering::Relaxed);
        }

        // OpenGL viewport origin is bottom-left; flip Y from top-left screen coordinates.
        let gl_y = self.phys_h as i32 - dst_y - dst_h as i32;
        (self.gl_viewport)(dst_x, gl_y, dst_w as GLsizei, dst_h as GLsizei);

        let verts: [f32; 8] = [-1.0, -1.0, 1.0, -1.0, -1.0, 1.0, 1.0, 1.0];
        let uvs: [f32; 8] = [u0, v1, u1, v1, u0, v0, u1, v0];

        (self.gl_enable_vertex_attrib_array)(self.pos_attr);
        (self.gl_vertex_attrib_pointer)(
            self.pos_attr,
            2,
            GL_FLOAT,
            0,
            0,
            verts.as_ptr() as *const c_void,
        );
        (self.gl_enable_vertex_attrib_array)(self.uv_attr);
        (self.gl_vertex_attrib_pointer)(
            self.uv_attr,
            2,
            GL_FLOAT,
            0,
            0,
            uvs.as_ptr() as *const c_void,
        );
        (self.gl_draw_arrays)(GL_TRIANGLE_STRIP, 0, 4);

        self.pending_textures.push(tex);
        if let Some(img) = imported_image {
            self.pending_images.push(img);
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn upload_linear_dmabuf_cpu_fallback(
        &mut self,
        dmabuf_fd: c_int,
        width: u32,
        height: u32,
        fourcc: u32,
        modifier: u64,
        offset: u32,
        pitch: u32,
        out_tex: &mut GLuint,
    ) -> bool {
        if modifier != DRM_FORMAT_MOD_LINEAR && modifier != DRM_FORMAT_MOD_INVALID {
            return false;
        }
        let Some(row_bytes) = (width as usize).checked_mul(4) else {
            return false;
        };
        if (pitch as usize) < row_bytes || width == 0 || height == 0 {
            return false;
        }
        let Some(map_body) = (pitch as usize).checked_mul(height as usize) else {
            return false;
        };
        let Some(map_len) = (offset as usize).checked_add(map_body) else {
            return false;
        };
        let Some(rgba_len) = row_bytes.checked_mul(height as usize) else {
            return false;
        };

        let mut sync_start = DmaBufSync {
            flags: DMA_BUF_SYNC_START | DMA_BUF_SYNC_READ,
        };
        let _ = libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &mut sync_start);

        let ptr = libc::mmap(
            std::ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            dmabuf_fd,
            0,
        );
        if ptr == libc::MAP_FAILED {
            let mut sync_end = DmaBufSync {
                flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
            };
            let _ = libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &mut sync_end);
            return false;
        }

        let src_base = (ptr as *const u8).add(offset as usize);
        let src_slice = std::slice::from_raw_parts(src_base, map_body);
        self.cpu_fallback_scratch.resize(rgba_len, 0);

        let ok = convert_linear_to_rgba8(
            src_slice,
            &mut self.cpu_fallback_scratch,
            width as usize,
            height as usize,
            pitch as usize,
            fourcc,
        );

        libc::munmap(ptr, map_len);
        let mut sync_end = DmaBufSync {
            flags: DMA_BUF_SYNC_END | DMA_BUF_SYNC_READ,
        };
        let _ = libc::ioctl(dmabuf_fd, DMA_BUF_IOCTL_SYNC, &mut sync_end);

        if !ok {
            return false;
        }

        let mut tex: GLuint = 0;
        (self.gl_gen_textures)(1, &mut tex);
        (self.gl_active_texture)(GL_TEXTURE0);
        (self.gl_bind_texture)(GL_TEXTURE_2D, tex);
        (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
        (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
        (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
        (self.gl_tex_parameteri)(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);
        (self.gl_pixel_storei)(GL_UNPACK_ALIGNMENT, 1);
        (self.gl_tex_image_2d)(
            GL_TEXTURE_2D,
            0,
            GL_RGBA as GLint,
            width as GLsizei,
            height as GLsizei,
            0,
            GL_RGBA,
            GL_UNSIGNED_BYTE,
            self.cpu_fallback_scratch.as_ptr() as *const c_void,
        );
        *out_tex = tex;
        true
    }
}

/// Convert a linear 32bpp DRM scanout buffer into tightly packed `RGBA8` for universal GLES2 upload.
fn convert_linear_to_rgba8(
    src: &[u8],
    dst: &mut [u8],
    width: usize,
    height: usize,
    pitch: usize,
    fourcc: u32,
) -> bool {
    match fourcc {
        DRM_FORMAT_XRGB8888 | DRM_FORMAT_ARGB8888 => {
            let opaque = fourcc == DRM_FORMAT_XRGB8888;
            for y in 0..height {
                let srow = &src[y * pitch..y * pitch + width * 4];
                let drow = &mut dst[y * width * 4..(y + 1) * width * 4];
                for x in 0..width {
                    let b = srow[x * 4];
                    let g = srow[x * 4 + 1];
                    let r = srow[x * 4 + 2];
                    let a = if opaque { 255 } else { srow[x * 4 + 3] };
                    drow[x * 4] = r;
                    drow[x * 4 + 1] = g;
                    drow[x * 4 + 2] = b;
                    drow[x * 4 + 3] = a;
                }
            }
            true
        }
        DRM_FORMAT_XBGR8888 | DRM_FORMAT_ABGR8888 => {
            let opaque = fourcc == DRM_FORMAT_XBGR8888;
            for y in 0..height {
                let srow = &src[y * pitch..y * pitch + width * 4];
                let drow = &mut dst[y * width * 4..(y + 1) * width * 4];
                drow.copy_from_slice(srow);
                if opaque {
                    for x in 0..width {
                        drow[x * 4 + 3] = 255;
                    }
                }
            }
            true
        }
        DRM_FORMAT_XRGB2101010 | DRM_FORMAT_ARGB2101010 => {
            let opaque = fourcc == DRM_FORMAT_XRGB2101010;
            for y in 0..height {
                let srow = &src[y * pitch..y * pitch + width * 4];
                let drow = &mut dst[y * width * 4..(y + 1) * width * 4];
                for x in 0..width {
                    let px = u32::from_le_bytes([
                        srow[x * 4],
                        srow[x * 4 + 1],
                        srow[x * 4 + 2],
                        srow[x * 4 + 3],
                    ]);
                    let b = ((px & 0x3ff) >> 2) as u8;
                    let g = (((px >> 10) & 0x3ff) >> 2) as u8;
                    let r = (((px >> 20) & 0x3ff) >> 2) as u8;
                    let a = if opaque {
                        255
                    } else {
                        ((px >> 30) * 85) as u8
                    };
                    drow[x * 4] = r;
                    drow[x * 4 + 1] = g;
                    drow[x * 4 + 2] = b;
                    drow[x * 4 + 3] = a;
                }
            }
            true
        }
        DRM_FORMAT_XBGR2101010 | DRM_FORMAT_ABGR2101010 => {
            let opaque = fourcc == DRM_FORMAT_XBGR2101010;
            for y in 0..height {
                let srow = &src[y * pitch..y * pitch + width * 4];
                let drow = &mut dst[y * width * 4..(y + 1) * width * 4];
                for x in 0..width {
                    let px = u32::from_le_bytes([
                        srow[x * 4],
                        srow[x * 4 + 1],
                        srow[x * 4 + 2],
                        srow[x * 4 + 3],
                    ]);
                    let r = ((px & 0x3ff) >> 2) as u8;
                    let g = (((px >> 10) & 0x3ff) >> 2) as u8;
                    let b = (((px >> 20) & 0x3ff) >> 2) as u8;
                    let a = if opaque {
                        255
                    } else {
                        ((px >> 30) * 85) as u8
                    };
                    drow[x * 4] = r;
                    drow[x * 4 + 1] = g;
                    drow[x * 4 + 2] = b;
                    drow[x * 4 + 3] = a;
                }
            }
            true
        }
        _ => false,
    }
}

impl Drop for GlesCompositor {
    fn drop(&mut self) {
        unsafe {
            let _ = self.ensure_current();
            if !self.pending_textures.is_empty() {
                (self.gl_delete_textures)(
                    self.pending_textures.len() as GLsizei,
                    self.pending_textures.as_ptr(),
                );
                self.pending_textures.clear();
            }
            for image in self.pending_images.drain(..) {
                (self.egl_destroy_image_khr)(self.display, image);
            }
            if self.program != 0 {
                (self.gl_delete_program)(self.program);
                self.program = 0;
            }
            (self.egl_make_current)(
                self.display,
                EGL_NO_SURFACE,
                EGL_NO_SURFACE,
                EGL_NO_CONTEXT,
            );
            (self.egl_destroy_surface)(self.display, self.surface);
            (self.egl_destroy_context)(self.display, self.context);
            (self.egl_terminate)(self.display);
        }
    }
}

fn wait_sync_file(fd: c_int, timeout_ms: c_int) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(0) as u64);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            warn!(fd, timeout_ms, "sync_file fence wait timed out");
            return;
        }
        let wait_ms = remaining.as_millis().min(c_int::MAX as u128) as c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, wait_ms.max(1)) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            warn!(fd, "poll on sync_file fence failed: {err}");
            return;
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLIN | libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                warn!(fd, revents = pfd.revents, "sync_file fence poll reported error");
            }
            return;
        }
    }
}

unsafe fn load_egl_ext<T: Copy>(get_proc: FnEglGetProcAddress, name: &str) -> Result<T> {
    const {
        assert!(
            std::mem::size_of::<T>() == std::mem::size_of::<*const c_void>(),
            "EGL extension target type must match function pointer size"
        );
    }
    let cname = CString::new(name)?;
    let ptr = get_proc(cname.as_ptr());
    if ptr.is_null() {
        bail!("missing required EGL/GLES extension function: {name}");
    }
    Ok(std::mem::transmute_copy(&ptr))
}

unsafe fn compile_shader(
    create: FnGlCreateShader,
    source: FnGlShaderSource,
    compile: FnGlCompileShader,
    get_iv: FnGlGetShaderiv,
    delete_shader: FnGlDeleteShader,
    kind: GLenum,
    src: &CStr,
) -> Result<GLuint> {
    let shader = create(kind);
    let ptr = src.as_ptr();
    source(shader, 1, &ptr, std::ptr::null());
    compile(shader);
    let mut ok = 0;
    get_iv(shader, GL_COMPILE_STATUS, &mut ok);
    if ok == 0 {
        delete_shader(shader);
        bail!("failed to compile GLES2 shader (kind={kind})");
    }
    Ok(shader)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_linear_xrgb8888_and_2101010_to_rgba8() {
        let src_xrgb = [0x11u8, 0x22, 0x33, 0x00, 0x44, 0x55, 0x66, 0x00];
        let mut dst = [0u8; 8];
        assert!(convert_linear_to_rgba8(
            &src_xrgb,
            &mut dst,
            2,
            1,
            8,
            DRM_FORMAT_XRGB8888
        ));
        assert_eq!(dst, [0x33, 0x22, 0x11, 255, 0x66, 0x55, 0x44, 255]);

        let px: u32 = (1023 << 20) | (512 << 10) | 128;
        let src_10 = px.to_le_bytes();
        let mut dst_10 = [0u8; 4];
        assert!(convert_linear_to_rgba8(
            &src_10,
            &mut dst_10,
            1,
            1,
            4,
            DRM_FORMAT_XRGB2101010
        ));
        assert_eq!(dst_10, [255, 128, 32, 255]);
    }
}
