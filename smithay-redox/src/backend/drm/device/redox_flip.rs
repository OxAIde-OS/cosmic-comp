//! Redox: the display file has no MODE_PAGE_FLIP and delivers no flip/vblank events. A flip is a SETCRTC with
//! the same mode (i915d turns that into a plane update), and its completion event is synthesized here on the
//! refresh grid by a helper thread, then handed to the [`DrmDeviceNotifier`](super::DrmDeviceNotifier) through
//! a calloop ping. Timestamps are CLOCK_MONOTONIC, like the comp's own clock.

use std::collections::{HashMap, VecDeque};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use calloop::ping::{make_ping, Ping, PingSource};
use drm::control::crtc;

fn monotonic_now() -> Duration {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

#[derive(Debug, Default)]
struct Shared {
    events: VecDeque<(crtc::Handle, u32, Duration)>,
    // per crtc: last vblank time and frame counter
    last: HashMap<crtc::Handle, (Duration, u32)>,
}

#[derive(Debug)]
pub struct RedoxFlips {
    shared: Arc<Mutex<Shared>>,
    tx: mpsc::Sender<(crtc::Handle, u32, Duration)>,
}

impl RedoxFlips {
    pub fn new() -> (Self, PingSource) {
        let (ping, source) = make_ping().expect("failed to create the flip ping");
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (tx, rx) = mpsc::channel::<(crtc::Handle, u32, Duration)>();
        let thread_shared = shared.clone();
        let _ = std::thread::Builder::new()
            .name("drm-flip-events".into())
            .spawn(move || flip_thread(rx, thread_shared, ping));
        (Self { shared, tx }, source)
    }

    /// Queues the completion event of a flip that was just submitted on `crtc` (refresh in Hz).
    pub fn queue(&self, crtc: crtc::Handle, refresh_hz: u32) {
        let interval = Duration::from_nanos(1_000_000_000 / u64::from(refresh_hz.clamp(24, 240)));
        let now = monotonic_now();
        let mut shared = self.shared.lock().unwrap();
        let entry = shared.last.entry(crtc).or_insert((Duration::ZERO, 0));
        // next point of the refresh grid after `now`
        let deadline = if entry.0.is_zero() || entry.0 + interval < now {
            now + interval
        } else {
            entry.0 + interval
        };
        entry.0 = deadline;
        entry.1 = entry.1.wrapping_add(1);
        let frame = entry.1;
        drop(shared);
        let _ = self.tx.send((crtc, frame, deadline));
    }

    pub fn take_events(&self) -> Vec<(crtc::Handle, u32, Duration)> {
        self.shared.lock().unwrap().events.drain(..).collect()
    }
}

fn flip_thread(rx: mpsc::Receiver<(crtc::Handle, u32, Duration)>, shared: Arc<Mutex<Shared>>, ping: Ping) {
    while let Ok((crtc, frame, deadline)) = rx.recv() {
        let now = monotonic_now();
        if deadline > now {
            std::thread::sleep(deadline - now);
        }
        shared.lock().unwrap().events.push_back((crtc, frame, deadline));
        ping.ping();
    }
}
