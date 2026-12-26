// SPDX-License-Identifier: GPL-3.0-only

//! Redox: the KMS backend without libseat, udev and libinput (cosmic-comp#6, GitLab #67 step A).
//!
//! * Session: the display file comes from the input scheme (`/scheme/input/consumer` -> `display`), like
//!   Orbital's `open_display()`. Redox "VTs" are per-consumer states kept by the display driver: a handle
//!   whose VT is not active only parks its modesets and gets them applied when the VT is activated, so the
//!   session is always "active" from the comp's point of view and needs no pause/resume.
//! * Devices: exactly one GPU (the i915 driver), under the fixed path [`CARD_PATH`] with a synthetic DRM
//!   device number (226:0 = card, its render node is 226:128 = `/dev/dri/renderD128`).
//! * Input: [`smithay::backend::redox_input`] reads the same consumer file.

use std::{
    cell::RefCell,
    ffi::CString,
    fmt,
    fs::File,
    io,
    os::fd::{FromRawFd, OwnedFd},
    path::{Path, PathBuf},
    rc::Rc,
};

use anyhow::{Context, Result};
use libc::dev_t;
use smithay::{
    backend::{
        redox_input::RedoxInputBackend,
        session::{AsErrno, Session},
    },
    reexports::rustix::fs::OFlags,
};
use tracing::warn;

/// The only DRM device: the file is the display file handed out by the input scheme.
pub const CARD_PATH: &str = "/dev/dri/card0";
/// Synthetic device number of [`CARD_PATH`] (DRM major 226, minor 0).
pub const CARD_DEV: dev_t = (226 as dev_t) << 8;

#[derive(Debug)]
pub struct RedoxSessionError(io::Error);

impl fmt::Display for RedoxSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "redox session: {}", self.0)
    }
}

impl std::error::Error for RedoxSessionError {}

impl AsErrno for RedoxSessionError {
    fn as_errno(&self) -> Option<i32> {
        self.0.raw_os_error()
    }
}

#[derive(Debug)]
struct Inner {
    /// The display file, until the DRM device takes it.
    display: Option<File>,
    vt: Option<usize>,
    /// False while another VT owns the display (inputd focus events, OxAIde-OS/base#35).
    active: bool,
}

#[derive(Debug, Clone)]
pub struct RedoxSession {
    inner: Rc<RefCell<Inner>>,
}

unsafe extern "C" {
    fn openat(dirfd: libc::c_int, path: *const libc::c_char, flags: libc::c_int, ...) -> libc::c_int;
    // relibc: path of an open file (the consumer's path ends with its VT number)
    fn redox_fpath(fd: libc::c_int, buf: *mut libc::c_void, count: libc::size_t) -> libc::ssize_t;
}

impl RedoxSession {
    /// Opens the input consumer and its display. Returns the session and the consumer file (for input).
    pub fn new() -> Result<(Self, File)> {
        use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};

        let consumer = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open("/scheme/input/consumer/focus")
            .context("Failed to open /scheme/input/consumer/focus")?;

        let name = CString::new("display").unwrap();
        let fd = unsafe {
            openat(
                consumer.as_raw_fd(),
                name.as_ptr(),
                libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_RDWR,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("Failed to open the display of the input consumer");
        }
        let display = unsafe { File::from_raw_fd(fd) };

        let mut buf = [0u8; 256];
        let n = unsafe { redox_fpath(consumer.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len() - 1) };
        let vt: Option<usize> = (n > 0)
            .then(|| std::str::from_utf8(&buf[..n as usize]).ok())
            .flatten()
            .and_then(|path| path.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse().ok());
        // warn level on purpose: the comp's logger caps cosmic_comp at warn in release builds
        warn!("Redox KMS session: input consumer on VT {:?} (activate with `inputd -A <vt>`)", vt);
        // COSMIC_ACTIVATE_VT=1 (set by the greeter/session launch scripts): show this compositor's VT now.
        if let (Some(vt), Some(_)) = (vt, std::env::var_os("COSMIC_ACTIVATE_VT")) {
            match std::process::Command::new("inputd").arg("-A").arg(vt.to_string()).status() {
                Ok(status) if status.success() => warn!("Redox KMS session: activated VT {}", vt),
                other => warn!("Redox KMS session: `inputd -A {}` failed: {:?}", vt, other),
            }
        }

        Ok((
            Self {
                inner: Rc::new(RefCell::new(Inner { display: Some(display), vt, active: true })),
            },
            consumer,
        ))
    }

    /// False while another VT shows (rendering is paused, modesets stay valid).
    pub fn is_foreground(&self) -> bool {
        self.inner.borrow().active
    }

    pub fn set_active(&self, active: bool) {
        self.inner.borrow_mut().active = active;
    }

    pub fn vt(&self) -> Option<usize> {
        self.inner.borrow().vt
    }
}

impl Session for RedoxSession {
    type Error = RedoxSessionError;

    fn open(&mut self, path: &Path, flags: OFlags) -> Result<OwnedFd, Self::Error> {
        if path == Path::new(CARD_PATH) {
            return self
                .inner
                .borrow_mut()
                .display
                .take()
                .map(OwnedFd::from)
                .ok_or_else(|| RedoxSessionError(io::Error::from_raw_os_error(libc::EBUSY)));
        }
        let c = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| RedoxSessionError(io::Error::from_raw_os_error(libc::EINVAL)))?;
        let fd = unsafe { libc::open(c.as_ptr(), flags.bits() as libc::c_int) };
        if fd < 0 {
            return Err(RedoxSessionError(io::Error::last_os_error()));
        }
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    fn close(&mut self, fd: OwnedFd) -> Result<(), Self::Error> {
        drop(fd);
        Ok(())
    }

    fn change_vt(&mut self, vt: i32) -> Result<(), Self::Error> {
        let status = std::process::Command::new("inputd")
            .arg("-A")
            .arg(vt.to_string())
            .status()
            .map_err(RedoxSessionError)?;
        if status.success() {
            Ok(())
        } else {
            Err(RedoxSessionError(io::Error::from_raw_os_error(libc::EINVAL)))
        }
    }

    fn is_active(&self) -> bool {
        true
    }

    fn seat(&self) -> String {
        String::from("seat0")
    }
}

/// The devices present at start-up (there is no hotplug of GPUs).
pub fn device_list() -> Vec<(dev_t, PathBuf)> {
    vec![(CARD_DEV, PathBuf::from(CARD_PATH))]
}

/// The input event source for the consumer file.
pub fn input_backend(consumer: File) -> RedoxInputBackend {
    let backend = RedoxInputBackend::new(consumer);
    if std::env::var_os("COSMIC_REDOX_INPUT_DEBUG").is_some() {
        warn!("COSMIC_REDOX_INPUT_DEBUG set (no extra output implemented yet)");
    }
    backend
}
