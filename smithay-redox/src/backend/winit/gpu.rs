//! GPU rendering for the winit backend on Redox.
//!
//! The compositor renders on the GPU (Mesa surfaceless EGL on the DRM render
//! node, e.g. crocus on Haswell) into a texture. After each frame the damaged
//! regions are read back and copied into the Orbital window's pixel buffer.
//! Selected with COSMIC_GPU=1; otherwise the software EGL window surface is used.

use std::ffi::c_void;

use crate::{
    backend::{
        allocator::Fourcc,
        renderer::{gles::GlesTexture, Bind, ExportMem},
        SwapBuffersError,
    },
    utils::{Buffer, Physical, Rectangle, Size},
};

#[link(name = "orbital")]
unsafe extern "C" {
    fn orb_window_from_fd(fd: i32) -> *mut c_void;
    fn orb_window_data(window: *mut c_void) -> *mut u32;
    fn orb_window_width(window: *mut c_void) -> u32;
    fn orb_window_height(window: *mut c_void) -> u32;
    fn orb_window_sync(window: *mut c_void);
}

pub fn requested() -> bool {
    std::env::var_os("COSMIC_GPU").is_some_and(|v| v != "0")
}

/// Offscreen render target plus the Orbital window it is presented into.
#[derive(Debug)]
pub struct GpuPresent {
    pub texture: GlesTexture,
    pub size: Size<i32, Physical>,
    /// frames submitted since the texture was (re)created; age 0 = redraw all
    pub frames: usize,
    fd: i32,
    orb: *mut c_void,
    orb_size: (u32, u32),
}

// The raw pointer is only used from the compositor thread that owns the backend.
unsafe impl Send for GpuPresent {}

impl GpuPresent {
    pub fn new(texture: GlesTexture, size: Size<i32, Physical>, window_fd: i32) -> Self {
        GpuPresent { texture, size, frames: 0, fd: window_fd, orb: std::ptr::null_mut(), orb_size: (0, 0) }
    }

    pub fn reset(&mut self, texture: GlesTexture, size: Size<i32, Physical>) {
        self.texture = texture;
        self.size = size;
        self.frames = 0;
    }

    pub fn age(&self) -> usize {
        // the texture keeps its content between frames
        if self.frames == 0 { 0 } else { 1 }
    }

    /// Copy the damaged parts (everything if `None`) of the bound texture into
    /// the Orbital window.
    pub fn present<R>(
        &mut self,
        renderer: &mut R,
        damage: Option<&[Rectangle<i32, Physical>]>,
    ) -> Result<(), SwapBuffersError>
    where
        R: Bind<GlesTexture> + ExportMem,
        SwapBuffersError: From<R::Error>,
    {
        // Debug: render on the GPU but never read back (screen stays as is).
        if std::env::var_os("COSMIC_GPU_NOREAD").is_some_and(|v| v != "0") {
            self.frames += 1;
            return Ok(());
        }
        // (Re)open the window wrapper whenever its size changed. The old
        // wrapper is leaked on purpose: it shares the fd with winit's window.
        if self.orb.is_null() {
            self.orb = unsafe { orb_window_from_fd(self.fd) };
            self.orb_size = (0, 0);
        }
        let (mut ow, mut oh) = unsafe { (orb_window_width(self.orb), orb_window_height(self.orb)) };
        if (ow, oh) != self.orb_size && self.orb_size != (0, 0) {
            self.orb = unsafe { orb_window_from_fd(self.fd) };
            ow = unsafe { orb_window_width(self.orb) };
            oh = unsafe { orb_window_height(self.orb) };
        }
        self.orb_size = (ow, oh);
        let dst = unsafe { orb_window_data(self.orb) };
        if dst.is_null() || ow == 0 || oh == 0 {
            return Ok(());
        }

        let (tw, th) = (self.size.w, self.size.h);
        let bounds = Rectangle::<i32, Physical>::from_size((tw, th).into());
        let full = [bounds];
        let rects: &[Rectangle<i32, Physical>] = match damage {
            Some(d) if !d.is_empty() && d.len() <= 8 && self.frames > 0 => d,
            _ => &full,
        };

        let target = renderer.bind(&mut self.texture)?;
        for rect in rects {
            let Some(r) = rect.intersection(bounds) else { continue };
            if r.size.w <= 0 || r.size.h <= 0 {
                continue;
            }
            // Damage is top-left based; GL reads are bottom-left based, so the
            // region is mirrored and the rows are written back reversed.
            let gl_y = th - r.loc.y - r.size.h;
            let region = Rectangle::<i32, Buffer>::new((r.loc.x, gl_y).into(), (r.size.w, r.size.h).into());
            let mapping = renderer.copy_framebuffer(&target, region, Fourcc::Argb8888)?;
            let bytes = renderer.map_texture(&mapping)?;
            let row_bytes = r.size.w as usize * 4;
            for row in 0..r.size.h as usize {
                let y = r.loc.y as usize + (r.size.h as usize - 1 - row);
                if y >= oh as usize || r.loc.x as usize >= ow as usize {
                    break;
                }
                let copy = row_bytes.min((ow as usize - r.loc.x as usize) * 4);
                let src = &bytes[row * row_bytes..row * row_bytes + copy];
                unsafe {
                    let line = (dst as *mut u8).add((y * ow as usize + r.loc.x as usize) * 4);
                    std::ptr::copy_nonoverlapping(src.as_ptr(), line, copy);
                }
            }
        }
        drop(target);
        unsafe { orb_window_sync(self.orb) };
        self.frames += 1;
        Ok(())
    }
}
