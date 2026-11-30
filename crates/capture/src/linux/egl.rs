//! DMA-BUF import: EGL (GBM platform on the first render node, surfaceless desktop GL context)
//! imports a PipeWire
//! DMA-BUF as an EGLImage and `glReadPixels` copies it into CPU memory as BGRA.
//!
//! PipeWire cycles the same few buffers, so each buffer's import (EGLImage + texture + FBO) is
//! kept until the buffer is removed. Frames can be scaled down on the GPU (`glBlitFramebuffer`,
//! linear, halving steps for ratios above 2) before the readback.
//!
//! This moves the GPU→CPU readback out of the compositor's main thread (where it happens for
//! SHM buffers) into our capture thread. libEGL is loaded at runtime, only when a capture starts.
//!
//! Memory: libglvnd loads every installed EGL vendor, and Debian's libEGL_mesa pulls in
//! libgallium + libLLVM (~48 MB RSS) even on an NVIDIA GPU. So when the render node is driven by
//! `nvidia`, glvnd is limited to NVIDIA's vendor file while libEGL initialises (the variable is
//! removed again right after, so child processes don't inherit it).

use std::ffi::{CStr, c_char, c_void};
use std::os::fd::RawFd;

use anyhow::{Context, Result, anyhow, bail, ensure};

/// DRM fourcc of PipeWire BGRx / BGRA (little-endian XRGB8888 / ARGB8888).
pub(crate) const DRM_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
pub(crate) const DRM_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
pub(crate) const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

type EGLDisplay = *mut c_void;
type EGLContext = *mut c_void;
type EGLImage = *mut c_void;
type EGLBoolean = u32;

const EGL_NONE: i32 = 0x3038;
const EGL_EXTENSIONS: i32 = 0x3055;
const EGL_PLATFORM_GBM_KHR: u32 = 0x31D7;
const EGL_OPENGL_API: u32 = 0x30A2;
const EGL_WIDTH: i32 = 0x3057;
const EGL_HEIGHT: i32 = 0x3056;
const EGL_LINUX_DMA_BUF_EXT: u32 = 0x3270;
const EGL_LINUX_DRM_FOURCC_EXT: i32 = 0x3271;
/// Per plane: fd, offset, pitch, modifier lo, modifier hi.
const PLANE_ATTRS: [[i32; 5]; 4] = [
    [0x3272, 0x3273, 0x3274, 0x3443, 0x3444],
    [0x3275, 0x3276, 0x3277, 0x3445, 0x3446],
    [0x3278, 0x3279, 0x327A, 0x3447, 0x3448],
    [0x3440, 0x3441, 0x3442, 0x3449, 0x344A],
];

const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_MIN_FILTER: u32 = 0x2801;
const GL_TEXTURE_MAG_FILTER: u32 = 0x2800;
const GL_NEAREST: i32 = 0x2600;
const GL_FRAMEBUFFER: u32 = 0x8D40;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const GL_FRAMEBUFFER_COMPLETE: u32 = 0x8CD5;
const GL_BGRA: u32 = 0x80E1;
const GL_UNSIGNED_BYTE: u32 = 0x1401;
const GL_PACK_ROW_LENGTH: u32 = 0x0D02;
const GL_PACK_ALIGNMENT: u32 = 0x0D05;
const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const GL_RENDERBUFFER: u32 = 0x8D41;
const GL_RGBA8: u32 = 0x8058;
const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_LINEAR: u32 = 0x2601;

macro_rules! fns {
    ($($name:ident: fn($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        #[allow(non_snake_case)]
        struct Fns { $($name: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)* }
        impl Fns {
            /// # Safety
            /// `get` must return valid pointers of the declared signatures (or null).
            unsafe fn load(get: impl Fn(&CStr) -> *mut c_void) -> Result<Self> {
                Ok(Self { $($name: {
                    let p = get(&std::ffi::CString::new(stringify!($name)).unwrap());
                    ensure!(!p.is_null(), concat!("missing ", stringify!($name)));
                    // SAFETY: caller contract.
                    unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn($($arg),*) $(-> $ret)?>(p) }
                },)* })
            }
        }
    };
}

fns! {
    eglQueryString: fn(EGLDisplay, i32) -> *const c_char;
    eglGetPlatformDisplayEXT: fn(u32, *mut c_void, *const i32) -> EGLDisplay;
    eglInitialize: fn(EGLDisplay, *mut i32, *mut i32) -> EGLBoolean;
    eglTerminate: fn(EGLDisplay) -> EGLBoolean;
    eglBindAPI: fn(u32) -> EGLBoolean;
    eglCreateContext: fn(EGLDisplay, *mut c_void, EGLContext, *const i32) -> EGLContext;
    eglDestroyContext: fn(EGLDisplay, EGLContext) -> EGLBoolean;
    eglMakeCurrent: fn(EGLDisplay, *mut c_void, *mut c_void, EGLContext) -> EGLBoolean;
    eglGetError: fn() -> i32;
    eglCreateImageKHR: fn(EGLDisplay, EGLContext, u32, *mut c_void, *const i32) -> EGLImage;
    eglDestroyImageKHR: fn(EGLDisplay, EGLImage) -> EGLBoolean;
    eglQueryDmaBufModifiersEXT: fn(EGLDisplay, i32, i32, *mut u64, *mut u32, *mut i32) -> EGLBoolean;
    glGenTextures: fn(i32, *mut u32);
    glDeleteTextures: fn(i32, *const u32);
    glBindTexture: fn(u32, u32);
    glTexParameteri: fn(u32, u32, i32);
    glEGLImageTargetTexture2DOES: fn(u32, EGLImage);
    glGenFramebuffers: fn(i32, *mut u32);
    glDeleteFramebuffers: fn(i32, *const u32);
    glBindFramebuffer: fn(u32, u32);
    glFramebufferTexture2D: fn(u32, u32, u32, u32, i32);
    glCheckFramebufferStatus: fn(u32) -> u32;
    glPixelStorei: fn(u32, i32);
    glReadPixels: fn(i32, i32, i32, i32, u32, u32, *mut c_void);
    glGetError: fn() -> u32;
    glGenRenderbuffers: fn(i32, *mut u32);
    glDeleteRenderbuffers: fn(i32, *const u32);
    glBindRenderbuffer: fn(u32, u32);
    glRenderbufferStorage: fn(u32, u32, i32, i32);
    glFramebufferRenderbuffer: fn(u32, u32, u32, u32);
    glBlitFramebuffer: fn(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32);
}

/// One DMA-BUF plane as PipeWire describes it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Plane {
    pub fd: RawFd,
    pub offset: u32,
    pub stride: u32,
}

pub(crate) struct Egl {
    f: Fns,
    dpy: EGLDisplay,
    ctx: EGLContext,
    /// Imported buffers by caller id (the `pw_buffer` address).
    imports: Vec<(usize, Import)>,
    /// Downscale targets, largest first; the last one has the output size.
    stages: Vec<Target>,
    _gbm: Gbm,
    _lib: libloading::Library,
}

/// What an import was made from; a buffer with other values is imported again.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    planes: [Plane; 4],
    n: usize,
    w: u32,
    h: u32,
    fourcc: u32,
    modifier: u64,
}

/// One imported DMA-BUF: EGLImage bound to a texture, attached to a framebuffer.
struct Import {
    key: Key,
    img: EGLImage,
    tex: u32,
    fbo: u32,
}

/// A renderbuffer (with its framebuffer) that frames are scaled into.
struct Target {
    w: u32,
    h: u32,
    rb: u32,
    fbo: u32,
}

/// A GBM device on a DRM render node (the native display for EGL).
struct Gbm {
    dev: *mut c_void,
    /// Kernel driver of the render node (e.g. "nvidia", "amdgpu").
    driver: String,
    destroy: unsafe extern "C" fn(*mut c_void),
    _node: std::fs::File,
    _lib: libloading::Library,
}

impl Gbm {
    fn open() -> Result<Self> {
        let mut nodes: Vec<_> = std::fs::read_dir("/dev/dri")
            .context("/dev/dri")?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("renderD"))
            })
            .collect();
        nodes.sort();
        let path = nodes.first().ok_or_else(|| anyhow!("no DRM render node"))?;
        let driver = path
            .file_name()
            .and_then(|n| {
                std::fs::read_link(format!(
                    "/sys/class/drm/{}/device/driver",
                    n.to_string_lossy()
                ))
                .ok()
            })
            .and_then(|l| l.file_name().map(|n| n.to_string_lossy().into_owned()))
            .unwrap_or_default();
        let node = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .with_context(|| format!("{path:?}"))?;
        // SAFETY: libgbm's documented C API; the device is destroyed before the fd closes (Drop order).
        unsafe {
            let lib = libloading::Library::new("libgbm.so.1").context("loading libgbm.so.1")?;
            let create =
                *lib.get::<unsafe extern "C" fn(i32) -> *mut c_void>(b"gbm_create_device\0")?;
            let destroy = *lib.get::<unsafe extern "C" fn(*mut c_void)>(b"gbm_device_destroy\0")?;
            use std::os::fd::AsRawFd;
            let dev = create(node.as_raw_fd());
            ensure!(!dev.is_null(), "gbm_create_device failed on {path:?}");
            Ok(Self {
                dev,
                driver,
                destroy,
                _node: node,
                _lib: lib,
            })
        }
    }
}

const VENDOR_ENV: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";

/// Sets `__EGL_VENDOR_LIBRARY_FILENAMES` to NVIDIA's glvnd vendor file until dropped
/// (only if the user hasn't set it).
struct VendorGuard;

impl VendorGuard {
    fn nvidia_only() -> Option<Self> {
        if std::env::var_os(VENDOR_ENV).is_some() {
            return None;
        }
        let file = ["/etc/glvnd/egl_vendor.d", "/usr/share/glvnd/egl_vendor.d"]
            .iter()
            .filter_map(|d| std::fs::read_dir(d).ok())
            .flatten()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .find(|p| {
                p.extension().is_some_and(|e| e == "json") && p.to_string_lossy().contains("nvidia")
            })?;
        // SAFETY: glibc (>= 2.41) never frees old environment arrays, so a concurrent getenv in
        // another thread sees either the old or the new environment. Only glvnd reads this variable.
        unsafe { std::env::set_var(VENDOR_ENV, file) };
        Some(Self)
    }
}

impl Drop for VendorGuard {
    fn drop(&mut self) {
        // SAFETY: as in `nvidia_only`.
        unsafe { std::env::remove_var(VENDOR_ENV) };
    }
}

impl Drop for Gbm {
    fn drop(&mut self) {
        // SAFETY: created in `open`.
        unsafe { (self.destroy)(self.dev) };
    }
}

fn has_ext(list: *const c_char, ext: &str) -> bool {
    // SAFETY: EGL returns a static NUL-terminated string (or null).
    !list.is_null()
        && unsafe { CStr::from_ptr(list) }
            .to_bytes()
            .split(|&b| b == b' ')
            .any(|e| e == ext.as_bytes())
}

impl Egl {
    /// Load libEGL, open an EGL display on the first render node and make a surfaceless GL context
    /// current on this thread.
    pub(crate) fn new() -> Result<Self> {
        let gbm = Gbm::open()?;
        let _vendor = (gbm.driver == "nvidia")
            .then(VendorGuard::nvidia_only)
            .flatten();
        // SAFETY: loading the system EGL library runs its initialisers, which is what it is for.
        let lib =
            unsafe { libloading::Library::new("libEGL.so.1") }.context("loading libEGL.so.1")?;
        // SAFETY: eglGetProcAddress has this signature; with EGL 1.5 / client_get_all_proc_addresses
        // it returns core EGL and GL functions too.
        let f = unsafe {
            let gpa = *lib
                .get::<unsafe extern "C" fn(*const c_char) -> *mut c_void>(b"eglGetProcAddress\0")
                .context("eglGetProcAddress")?;
            Fns::load(|name| gpa(name.as_ptr()))?
        };
        // SAFETY (whole block): plain EGL/GL calls on handles we created; pointers point to
        // live locals of the right size.
        unsafe {
            let client = (f.eglQueryString)(std::ptr::null_mut(), EGL_EXTENSIONS);
            ensure!(
                has_ext(client, "EGL_KHR_platform_gbm") || has_ext(client, "EGL_MESA_platform_gbm"),
                "EGL GBM platform unsupported"
            );
            let dpy =
                (f.eglGetPlatformDisplayEXT)(EGL_PLATFORM_GBM_KHR, gbm.dev, [EGL_NONE].as_ptr());
            ensure!(!dpy.is_null(), "eglGetPlatformDisplayEXT failed");
            let (mut major, mut minor) = (0, 0);
            ensure!(
                (f.eglInitialize)(dpy, &mut major, &mut minor) != 0,
                "eglInitialize failed"
            );
            let mut egl = Self {
                f,
                dpy,
                ctx: std::ptr::null_mut(),
                imports: Vec::new(),
                stages: Vec::new(),
                _gbm: gbm,
                _lib: lib,
            };
            let f = &egl.f;
            let ext = (f.eglQueryString)(dpy, EGL_EXTENSIONS);
            for e in [
                "EGL_EXT_image_dma_buf_import",
                "EGL_EXT_image_dma_buf_import_modifiers",
                "EGL_KHR_surfaceless_context",
                "EGL_KHR_no_config_context",
            ] {
                ensure!(has_ext(ext, e), "{e} unsupported");
            }
            ensure!((f.eglBindAPI)(EGL_OPENGL_API) != 0, "eglBindAPI failed");
            egl.ctx = (f.eglCreateContext)(
                dpy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                [EGL_NONE].as_ptr(),
            );
            ensure!(
                !egl.ctx.is_null(),
                "eglCreateContext failed: {:#x}",
                (f.eglGetError)()
            );
            ensure!(
                (f.eglMakeCurrent)(dpy, std::ptr::null_mut(), std::ptr::null_mut(), egl.ctx) != 0,
                "eglMakeCurrent failed"
            );
            tracing::debug!("EGL {major}.{minor} ready for DMA-BUF import");
            Ok(egl)
        }
    }

    /// Modifiers this GPU can import for `fourcc` into a regular 2D texture.
    pub(crate) fn modifiers(&self, fourcc: u32) -> Vec<u64> {
        let f = &self.f;
        let mut n = 0;
        // SAFETY: size query, then fill buffers of exactly `n` entries.
        unsafe {
            if (f.eglQueryDmaBufModifiersEXT)(
                self.dpy,
                fourcc as i32,
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut n,
            ) == 0
                || n <= 0
            {
                return Vec::new();
            }
            let mut mods = vec![0u64; n as usize];
            let mut external = vec![0u32; n as usize];
            if (f.eglQueryDmaBufModifiersEXT)(
                self.dpy,
                fourcc as i32,
                n,
                mods.as_mut_ptr(),
                external.as_mut_ptr(),
                &mut n,
            ) == 0
            {
                return Vec::new();
            }
            mods.truncate(n.max(0) as usize);
            mods.into_iter()
                .zip(external)
                .filter(|&(_, ext)| ext == 0)
                .map(|(m, _)| m)
                .collect()
        }
    }

    /// Read buffer `id` (planes as given) back as BGRA into `dst` (rows `dst_stride` bytes
    /// apart), scaled to `dw`x`dh` on the GPU if that differs from `w`x`h`. The import is reused
    /// while `id` comes with the same planes; call `forget` when the buffer goes away.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn read(
        &mut self,
        id: usize,
        planes: &[Plane],
        (w, h): (u32, u32),
        (cx, cy, cw, ch): (u32, u32, u32, u32),
        fourcc: u32,
        modifier: u64,
        (dw, dh): (u32, u32),
        dst: &mut [u8],
        dst_stride: u32,
    ) -> Result<()> {
        ensure!(
            !planes.is_empty() && planes.len() <= 4,
            "bad plane count {}",
            planes.len()
        );
        ensure!(cw > 0 && ch > 0 && cx + cw <= w && cy + ch <= h, "bad crop");
        ensure!(dw > 0 && dh > 0 && dw <= cw && dh <= ch, "bad output size");
        ensure!(
            dst_stride.is_multiple_of(4) && dst_stride >= dw * 4,
            "bad stride"
        );
        ensure!(
            dst.len() >= dst_stride as usize * (dh as usize - 1) + dw as usize * 4,
            "short buffer"
        );
        let mut key = Key {
            planes: [Plane { fd: -1, offset: 0, stride: 0 }; 4],
            n: planes.len(),
            w,
            h,
            fourcc,
            modifier,
        };
        key.planes[..planes.len()].copy_from_slice(planes);
        let i = match self.imports.iter().position(|(i, _)| *i == id) {
            Some(i) if self.imports[i].1.key == key => i,
            found => {
                if let Some(i) = found {
                    let (_, old) = self.imports.swap_remove(i);
                    self.destroy(old);
                }
                let imp = self.import(key)?;
                self.imports.push((id, imp));
                self.imports.len() - 1
            }
        };
        let src = self.imports[i].1.fbo;
        // SAFETY: GL calls on objects we own, with this context current; `dst` was checked to
        // hold the whole `dw`x`dh` image at `dst_stride`.
        unsafe {
            // Rows are in memory order (GL row 0 = first buffer row), so the crop maps directly.
            let (read_fbo, rx, ry) = if (dw, dh) == (cw, ch) {
                (src, cx, cy)
            } else {
                self.ensure_stages((cw, ch), (dw, dh));
                let f = &self.f;
                let (mut from, mut fx, mut fy, mut fw, mut fh) = (src, cx, cy, cw, ch);
                for t in &self.stages {
                    (f.glBindFramebuffer)(GL_READ_FRAMEBUFFER, from);
                    (f.glBindFramebuffer)(GL_DRAW_FRAMEBUFFER, t.fbo);
                    (f.glBlitFramebuffer)(
                        fx as i32,
                        fy as i32,
                        (fx + fw) as i32,
                        (fy + fh) as i32,
                        0,
                        0,
                        t.w as i32,
                        t.h as i32,
                        GL_COLOR_BUFFER_BIT,
                        GL_LINEAR,
                    );
                    (from, fx, fy, fw, fh) = (t.fbo, 0, 0, t.w, t.h);
                }
                (from, 0, 0)
            };
            let f = &self.f;
            (f.glBindFramebuffer)(GL_READ_FRAMEBUFFER, read_fbo);
            (f.glPixelStorei)(GL_PACK_ALIGNMENT, 4);
            (f.glPixelStorei)(GL_PACK_ROW_LENGTH, (dst_stride / 4) as i32);
            (f.glReadPixels)(
                rx as i32,
                ry as i32,
                dw as i32,
                dh as i32,
                GL_BGRA,
                GL_UNSIGNED_BYTE,
                dst.as_mut_ptr().cast(),
            );
            let err = (f.glGetError)();
            ensure!(err == 0, "GL error {err:#x}");
        }
        Ok(())
    }

    /// Drop the import of buffer `id` (the buffer was removed).
    pub(crate) fn forget(&mut self, id: usize) {
        if let Some(i) = self.imports.iter().position(|(i, _)| *i == id) {
            let (_, imp) = self.imports.swap_remove(i);
            self.destroy(imp);
        }
    }

    /// Drop every import (renegotiation: all buffers are replaced).
    pub(crate) fn forget_all(&mut self) {
        for (_, imp) in std::mem::take(&mut self.imports) {
            self.destroy(imp);
        }
    }

    /// Import one DMA-BUF as EGLImage → texture → framebuffer.
    fn import(&self, k: Key) -> Result<Import> {
        // 6 + 10 per plane + EGL_NONE.
        let mut attrs = [EGL_NONE; 47];
        attrs[..6].copy_from_slice(&[
            EGL_WIDTH,
            k.w as i32,
            EGL_HEIGHT,
            k.h as i32,
            EGL_LINUX_DRM_FOURCC_EXT,
            k.fourcc as i32,
        ]);
        let mut n = 6;
        for (p, a) in k.planes[..k.n].iter().zip(PLANE_ATTRS) {
            attrs[n..n + 6].copy_from_slice(&[a[0], p.fd, a[1], p.offset as i32, a[2], p.stride as i32]);
            n += 6;
            if k.modifier != MOD_INVALID {
                attrs[n..n + 4].copy_from_slice(&[
                    a[3],
                    k.modifier as u32 as i32,
                    a[4],
                    (k.modifier >> 32) as u32 as i32,
                ]);
                n += 4;
            }
        }
        let f = &self.f;
        // SAFETY: the attribute list is EGL_NONE-terminated (unused entries are EGL_NONE); the fds
        // stay open while the buffer exists (caller calls `forget` when it is removed).
        unsafe {
            let img = (f.eglCreateImageKHR)(
                self.dpy,
                std::ptr::null_mut(),
                EGL_LINUX_DMA_BUF_EXT,
                std::ptr::null_mut(),
                attrs.as_ptr(),
            );
            if img.is_null() {
                bail!("eglCreateImage failed: {:#x}", (f.eglGetError)());
            }
            let mut imp = Import { key: k, img, tex: 0, fbo: 0 };
            (f.glGenTextures)(1, &mut imp.tex);
            (f.glBindTexture)(GL_TEXTURE_2D, imp.tex);
            (f.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
            (f.glTexParameteri)(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
            (f.glEGLImageTargetTexture2DOES)(GL_TEXTURE_2D, img);
            (f.glGenFramebuffers)(1, &mut imp.fbo);
            (f.glBindFramebuffer)(GL_FRAMEBUFFER, imp.fbo);
            (f.glFramebufferTexture2D)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, imp.tex, 0);
            let status = (f.glCheckFramebufferStatus)(GL_FRAMEBUFFER);
            let err = (f.glGetError)();
            if status != GL_FRAMEBUFFER_COMPLETE || err != 0 {
                self.destroy(imp);
                bail!("framebuffer incomplete: {status:#x}, GL error {err:#x}");
            }
            Ok(imp)
        }
    }

    fn destroy(&self, imp: Import) {
        let f = &self.f;
        // SAFETY: objects created in `import` with this context.
        unsafe {
            (f.glDeleteFramebuffers)(1, &imp.fbo);
            (f.glDeleteTextures)(1, &imp.tex);
            (f.eglDestroyImageKHR)(self.dpy, imp.img);
        }
    }

    /// Make `stages` scale `src` to `dst`: halve while the ratio is above 2 (a linear blit
    /// beyond 2:1 skips source pixels), then one step to `dst`.
    fn ensure_stages(&mut self, src: (u32, u32), dst: (u32, u32)) {
        let mut sizes = Vec::new();
        let (mut w, mut h) = src;
        while w > dst.0 * 2 || h > dst.1 * 2 {
            (w, h) = ((w / 2).max(dst.0), (h / 2).max(dst.1));
            sizes.push((w, h));
        }
        if sizes.last() != Some(&dst) {
            sizes.push(dst);
        }
        if self.stages.iter().map(|t| (t.w, t.h)).eq(sizes.iter().copied()) {
            return;
        }
        let f = &self.f;
        // SAFETY: GL calls on objects we own, with this context current.
        unsafe {
            for t in self.stages.drain(..) {
                (f.glDeleteFramebuffers)(1, &t.fbo);
                (f.glDeleteRenderbuffers)(1, &t.rb);
            }
            for (w, h) in sizes {
                let mut t = Target { w, h, rb: 0, fbo: 0 };
                (f.glGenRenderbuffers)(1, &mut t.rb);
                (f.glBindRenderbuffer)(GL_RENDERBUFFER, t.rb);
                (f.glRenderbufferStorage)(GL_RENDERBUFFER, GL_RGBA8, w as i32, h as i32);
                (f.glGenFramebuffers)(1, &mut t.fbo);
                (f.glBindFramebuffer)(GL_FRAMEBUFFER, t.fbo);
                (f.glFramebufferRenderbuffer)(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_RENDERBUFFER, t.rb);
                self.stages.push(t);
            }
        }
    }
}

impl Drop for Egl {
    fn drop(&mut self) {
        self.forget_all();
        let f = &self.f;
        // SAFETY: handles created on this thread with this context.
        unsafe {
            for t in &self.stages {
                (f.glDeleteFramebuffers)(1, &t.fbo);
                (f.glDeleteRenderbuffers)(1, &t.rb);
            }
            (f.eglMakeCurrent)(
                self.dpy,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            (f.eglDestroyContext)(self.dpy, self.ctx);
            (f.eglTerminate)(self.dpy);
        }
    }
}
