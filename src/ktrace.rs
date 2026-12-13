//! SP3 input-latency trace (old-tracker#20): with /etc/cosmic-keytrace.enable every stage of the key path appends
//! `<unix us> <stage> <pid> <detail>` to /scheme/shm/keytrace.log (shared clock, so lines from usbhidd, orbital and
//! the comp merge into one timeline). Off: one cached bool.
use std::{io::Write, sync::OnceLock};

pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::path::Path::new("/etc/cosmic-keytrace.enable").exists();
        eprintln!("ktrace: pid {} flag {}", std::process::id(), if on { "on" } else { "off (no /etc/cosmic-keytrace.enable)" });
        on
    })
}

pub fn now_us() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_micros()).unwrap_or(0)
}

pub fn ktrace(stage: &str, detail: &str) {
    if !on() {
        return;
    }
    // Boot-time drivers may not have the shm scheme in their namespace: fall back to /tmp (same file name).
    for path in ["/scheme/shm/keytrace.log", "/tmp/keytrace.log"] {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{} {} {} {}", now_us(), stage, std::process::id(), detail);
            return;
        }
    }
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| eprintln!("ktrace: pid {} cannot open /scheme/shm/keytrace.log nor /tmp/keytrace.log", std::process::id()));
}


use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
static LAST_KEY_US: AtomicU64 = AtomicU64::new(0);
static AFTER_KEY: AtomicU32 = AtomicU32::new(0);

/// A key press reached the comp's input handler.
pub fn key_in(detail: &str) {
    if on() {
        LAST_KEY_US.store(now_us() as u64, Ordering::Relaxed);
        AFTER_KEY.store(0, Ordering::Relaxed);
        ktrace("comp-in", detail);
    }
}

/// A surface commit / a present within 500 ms of the last key (at most 8 lines per key).
pub fn after_key(stage: &str, detail: &str) {
    if !on() {
        return;
    }
    let last = LAST_KEY_US.load(Ordering::Relaxed);
    if last != 0 && (now_us() as u64).saturating_sub(last) < 500_000 && AFTER_KEY.fetch_add(1, Ordering::Relaxed) < 8 {
        ktrace(stage, detail);
    }
}
