//! Identifiers codex puts on the wire: UUID v7 for threads and history items
//! (`ThreadContextIds::next_item`, `ResponseItemId::with_suffix`).

use std::sync::atomic::{AtomicU64, Ordering};

pub fn fmt(u: &[u8; 16]) -> String {
    let mut s = String::with_capacity(36);
    for (i, b) in u.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            s.push('-');
        }
        s.push_str(&format!("{:02x}", b));
    }
    s
}

pub fn parse(s: &str) -> Option<[u8; 16]> {
    let hex: Vec<u8> = s.bytes().filter(|b| *b != b'-').collect();
    if hex.len() != 32 {
        return None;
    }
    let mut u = [0u8; 16];
    for i in 0..16 {
        u[i] = u8::from_str_radix(std::str::from_utf8(&hex[2 * i..2 * i + 2]).ok()?, 16).ok()?;
    }
    Some(u)
}

/// UUID v7: 48-bit Unix milliseconds, then random bits; a per-process counter in `rand_a` keeps
/// ids of the same millisecond increasing.
pub fn v7() -> String {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let ms = mh_core::util::now_ms();
    // (ms << 12 | counter), monotonic
    let mut prev = LAST.load(Ordering::Relaxed);
    let stamp = loop {
        let want = (ms << 12).max(prev + 1);
        match LAST.compare_exchange(prev, want, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => break want,
            Err(p) => prev = p,
        }
    };
    let (ms, seq) = (stamp >> 12, stamp & 0xfff);
    let r = mh_core::util::rand64();
    let mut u = [0u8; 16];
    u[..6].copy_from_slice(&ms.to_be_bytes()[2..]);
    u[6] = 0x70 | (seq >> 8) as u8;
    u[7] = seq as u8;
    u[8..].copy_from_slice(&r.to_be_bytes());
    u[8] = (u[8] & 0x3f) | 0x80;
    fmt(&u)
}

pub fn item(kind: &str) -> String {
    format!("{}_{}", kind, v7())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_v7() {
        let a = v7();
        let b = v7();
        assert!(b > a && a.as_bytes()[14] == b'7', "{} {}", a, b);
        assert_eq!(parse(&a).map(|u| fmt(&u)), Some(a));
    }
}
