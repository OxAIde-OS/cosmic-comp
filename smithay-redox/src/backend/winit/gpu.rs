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

#[derive(Debug, Default)]
struct Stats {
    since: Option<std::time::Instant>,
    frames: u32,
    full: u32,
    pixels: u64,
    read: std::time::Duration,
    copy: std::time::Duration,
    sync: std::time::Duration,
    max_frame: std::time::Duration,
    /// presents skipped because nothing changed / damage was an empty list
    skipped: u32,
    /// presents whose damage was the whole screen reported by the tracker
    tracker_full: u32,
}

/// Offscreen render target plus the Orbital window it is presented into.
#[derive(Debug)]
pub struct GpuPresent {
    stats: Stats,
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
        GpuPresent { stats: Stats::default(), texture, size, frames: 0, fd: window_fd, orb: std::ptr::null_mut(), orb_size: (0, 0) }
    }

    pub fn reset(&mut self, texture: GlesTexture, size: Size<i32, Physical>) {
        self.texture = texture;
        self.size = size;
        self.frames = 0;
    }

    /// One line every 5 s: presents per second, share of full-screen readbacks, megapixels read,
    /// and the time spent reading back, copying and syncing (ms per present).
    fn log_stats(&mut self, frame: std::time::Duration, full: bool) {
        let st = &mut self.stats;
        st.frames += 1;
        st.full += u32::from(full);
        st.max_frame = st.max_frame.max(frame);
        self.tick_stats();
    }

    fn tick_stats(&mut self) {
        let st = &mut self.stats;
        let now = std::time::Instant::now();
        let since = *st.since.get_or_insert(now);
        if now.duration_since(since).as_secs_f64() < 5.0 {
            return;
        }
        let secs = now.duration_since(since).as_secs_f64();
        let n = st.frames.max(1) as f64;
        tracing::debug!(
            "SP3 gpu present: {:.1} fps, {} full ({} tracker-full), {} skipped (no damage); {:.2} Mpx/s read; per present: read {:.1} ms, copy {:.1} ms, sync {:.1} ms; worst {:.1} ms",
            st.frames as f64 / secs,
            st.full,
            st.tracker_full,
            st.skipped,
            st.pixels as f64 / secs / 1e6,
            st.read.as_secs_f64() * 1e3 / n,
            st.copy.as_secs_f64() * 1e3 / n,
            st.sync.as_secs_f64() * 1e3 / n,
            st.max_frame.as_secs_f64() * 1e3
        );
        *st = Stats::default();
        st.since = Some(now);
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
        // Nothing changed since the last frame (the frame timer renders at the refresh
        // rate regardless): no readback, no copy, no Orbital redraw.
        if self.frames > 0 && damage.map_or(true, |d| d.is_empty()) {
            self.stats.skipped += 1;
            self.tick_stats();
            return Ok(());
        }
        if let Some(d) = damage {
            if d.len() == 1 && d[0].size.w >= self.size.w && d[0].size.h >= self.size.h {
                self.stats.tracker_full += 1;
            }
        }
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

        let t_frame = std::time::Instant::now();
        let is_full = rects.len() == 1 && rects[0] == bounds;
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
            let t0 = std::time::Instant::now();
            let mapping = renderer.copy_framebuffer(&target, region, Fourcc::Argb8888)?;
            let bytes = renderer.map_texture(&mapping)?;
            self.stats.read += t0.elapsed();
            self.stats.pixels += (r.size.w as u64) * (r.size.h as u64);
            let t1 = std::time::Instant::now();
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
            self.stats.copy += t1.elapsed();
        }
        drop(target);
        let t2 = std::time::Instant::now();
        unsafe { orb_window_sync(self.orb) };
        self.stats.sync += t2.elapsed();
        self.frames += 1;
        self.log_stats(t_frame.elapsed(), is_full);
        Ok(())
    }
}
