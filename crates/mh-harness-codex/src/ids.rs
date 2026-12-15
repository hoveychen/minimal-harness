//! Identifiers codex puts on the wire: UUID v7 for threads and history items
//! (`ThreadContextIds::next_item`, `ResponseItemId::with_suffix`), and the content-addressed UUID v5
//! of the base-instructions item (`RequestIds::id_by_content`: namespace = v5(NAMESPACE_OID, thread
//! id), name = the instructions' bytes). SHA-1 is only here for v5.

use std::sync::atomic::{AtomicU64, Ordering};

/// RFC 4122 NAMESPACE_OID.
pub const NAMESPACE_OID: [u8; 16] = [0x6b, 0xa7, 0xb8, 0x12, 0x9d, 0xad, 0x11, 0xd1, 0x80, 0xb4, 0x00, 0xc0, 0x4f, 0xd4, 0x30, 0xc8];

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([block[4 * i], block[4 * i + 1], block[4 * i + 2], block[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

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

pub fn v5(ns: &[u8; 16], name: &[u8]) -> [u8; 16] {
    let mut d = ns.to_vec();
    d.extend_from_slice(name);
    let h = sha1(&d);
    let mut u = [0u8; 16];
    u.copy_from_slice(&h[..16]);
    u[6] = (u[6] & 0x0f) | 0x50;
    u[8] = (u[8] & 0x3f) | 0x80;
    u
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

/// `msg_<uuid v5>` of the base instructions for `thread`.
pub fn by_content(kind: &str, thread: &str, content: &[u8]) -> String {
    let ns = v5(&NAMESPACE_OID, thread.as_bytes());
    format!("{}_{}", kind, fmt(&v5(&ns, content)))
}

pub fn item(kind: &str) -> String {
    format!("{}_{}", kind, v7())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_vectors() {
        let hex = |b: [u8; 20]| b.iter().map(|x| format!("{:02x}", x)).collect::<String>();
        assert_eq!(hex(sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hex(sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(sha1(&[b'a'; 1000])), "291e9a6c66994949b57ba5e650361e98fc36b1ba");
    }

    #[test]
    fn uuid_v5_known() {
        // python: uuid.uuid5(uuid.NAMESPACE_OID, "hello")
        assert_eq!(fmt(&v5(&NAMESPACE_OID, b"hello")), "4d71d03f-f19b-5d9e-8523-9628ba18063c");
        let a = v7();
        let b = v7();
        assert!(b > a && a.as_bytes()[14] == b'7', "{} {}", a, b);
        assert_eq!(parse(&a).map(|u| fmt(&u)), Some(a));
    }

    #[test]
    fn base_instructions_id_matches_capture() {
        // codex 0.177.4 capture (gpt-5.5, update_plan off): thread 01a27927-…, input[0].id
        let base = crate::prompt::Model::lookup("gpt-5.5").base_instructions(false);
        assert_eq!(by_content("msg", "01a27927-79d5-7780-b67f-246909ccbb6f", base.as_bytes()), "msg_49bc6a6f-1c13-5696-8281-edf1e237cb97");
    }
}
