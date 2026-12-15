//! Small shared helpers: random ids, time, sha256/hex, base64.

pub fn rand64() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    h.finish()
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Sleep in short slices so an abort still works during a wait; false when aborted.
pub fn sleep_unless_aborted(ms: u64, abort: &std::sync::atomic::AtomicBool) -> bool {
    use std::time::{Duration, Instant};
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        if abort.load(std::sync::atomic::Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50).min(end.saturating_duration_since(Instant::now())));
    }
    !abort.load(std::sync::atomic::Ordering::Relaxed)
}
