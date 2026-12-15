//! Request images for DeepSeek, as dsh-llm-deepseek prepares them (`resolveRequestImageTarget`,
//! `deepSeekRequestImageDimensions`): an image whose 14 px-patch grid (3:1 downsampled into token
//! cells) fits 1024 vision tokens is sent as it is; a larger one is scaled to the solved grid's long
//! edge (aspect kept, never enlarged, at most 4096 px a side) and re-encoded within 2 MB. Re-encoding
//! uses macOS `sips` (JPEG quality ladder 85/75/60 as dsh-attachment-local); elsewhere the image is
//! sent unchanged. Plus base64 and header-only dimension parsing (PNG, JPEG, GIF, WebP).

use mh_core::msg::Image;

const PATCH: u64 = 14;
const DOWNSAMPLE: u64 = 3;
const MAX_TOKENS: u64 = 1024;
const CELL: u64 = PATCH * DOWNSAMPLE;
const MAX_DIM: u32 = 4096;
/// dsh-llm-deepseek DEFAULT_REQUEST_IMAGE_MAX_BYTES (encoded bytes of one request image).
const MAX_BYTES: usize = 2 * 1024 * 1024;
#[allow(dead_code)] // used by the macOS encoder only
const QUALITY: [u32; 3] = [85, 75, 60];

fn ceil_div(a: u64, b: u64) -> u64 {
    (a + b - 1) / b
}
fn grid_cells(padded: u64) -> u64 {
    ceil_div(padded / PATCH, DOWNSAMPLE)
}
fn grid_tokens(gh: u64, gw: u64) -> u64 {
    gh * (gw + 1) + 2
}

/// dsh `solveResizeRatio` → (best_width, best_height).
fn solve(h: u64, w: u64, budget: u64) -> (u64, u64) {
    let aspect = h as f64 / w as f64;
    let igw = (((budget - 2) as f64) / aspect + 0.25).sqrt() - 0.5;
    let igh = igw * aspect;
    if igw < 1.0 {
        (CELL, ((budget - 2) / 2) * CELL)
    } else if igh < 1.0 {
        (((budget - 2) - 1) * CELL, CELL)
    } else {
        let (sgw, sgh) = (igw.trunc(), igh.trunc());
        let scale = (sgw * CELL as f64 / w as f64).min(sgh * CELL as f64 / h as f64);
        let bw = ((w as f64 * scale / PATCH as f64).trunc() as u64) * PATCH;
        let bh = ((h as f64 * scale / PATCH as f64).trunc() as u64) * PATCH;
        (bw, bh)
    }
}

/// dsh-attachment `longEdgeDimensions`.
fn long_edge(w: u32, h: u32, edge: u32) -> (u32, u32) {
    if edge >= w.max(h) {
        return (w, h);
    }
    if w >= h {
        (edge, ((edge as f64 * h as f64 / w as f64).round() as u32).max(1))
    } else {
        (((edge as f64 * w as f64 / h as f64).round() as u32).max(1), edge)
    }
}

/// dsh-llm-deepseek `resolveRequestImageTarget` for the default pixel budget.
pub fn request_dims(w: u32, h: u32) -> (u32, u32) {
    let (wu, hu) = (w as u64, h as u64);
    let pw = ceil_div(wu, PATCH) * PATCH;
    let ph = ceil_div(hu, PATCH) * PATCH;
    let (tw, th) = if grid_tokens(grid_cells(ph), grid_cells(pw)) <= MAX_TOKENS {
        (w, h)
    } else {
        let (bw, bh) = solve(hu, wu, MAX_TOKENS);
        long_edge(w, h, if w >= h { bw as u32 } else { bh as u32 })
    };
    if tw.max(th) > MAX_DIM {
        long_edge(w, h, MAX_DIM)
    } else {
        (tw, th)
    }
}

/// Pixel size from the image header.
pub fn dims(b: &[u8]) -> Option<(u32, u32)> {
    let be32 = |i: usize| b.get(i..i + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]));
    let le16 = |i: usize| b.get(i..i + 2).map(|x| u16::from_le_bytes([x[0], x[1]]) as u32);
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if b.starts_with(b"GIF8") {
        return Some((le16(6)?, le16(8)?));
    }
    if b.len() > 30 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        let le24 = |i: usize| b.get(i..i + 3).map(|x| x[0] as u32 | (x[1] as u32) << 8 | (x[2] as u32) << 16);
        return match &b[12..16] {
            b"VP8X" => Some((le24(24)? + 1, le24(27)? + 1)),
            b"VP8L" => {
                let v = u32::from_le_bytes([b[21], b[22], b[23], b[24]]);
                Some(((v & 0x3fff) + 1, ((v >> 14) & 0x3fff) + 1))
            }
            b"VP8 " => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            _ => None,
        };
    }
    if b.starts_with(&[0xff, 0xd8]) {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xff {
                i += 1;
                continue;
            }
            let m = b[i + 1];
            if m == 0xd8 || m == 0x01 || (0xd0..=0xd7).contains(&m) || m == 0xff {
                i += if m == 0xff { 1 } else { 2 };
                continue;
            }
            let len = ((b[i + 2] as usize) << 8) | b[i + 3] as usize;
            if (0xc0..=0xcf).contains(&m) && m != 0xc4 && m != 0xc8 && m != 0xcc {
                let h = ((b[i + 5] as u32) << 8) | b[i + 6] as u32;
                let w = ((b[i + 7] as u32) << 8) | b[i + 8] as u32;
                return Some((w, h));
            }
            i += 2 + len;
        }
    }
    None
}

/// The request version of a tool image (see module docs). Err when the image cannot be read.
pub fn request_image(im: &Image) -> Result<Image, String> {
    let raw = b64_decode(&im.data).ok_or("invalid base64")?;
    let (w, h) = dims(&raw).ok_or("unreadable image header")?;
    if w == 0 || h == 0 {
        return Err("empty image".into());
    }
    let (tw, th) = request_dims(w, h);
    if (tw, th) == (w, h) && raw.len() <= MAX_BYTES {
        return Ok(im.clone());
    }
    match resize(&raw, tw, th) {
        Some(jpeg) => Ok(Image { media_type: "image/jpeg".into(), data: b64_encode(&jpeg) }),
        None => Ok(im.clone()),
    }
}

fn resize(raw: &[u8], w: u32, h: u32) -> Option<Vec<u8>> {
    encode(raw, w, h, false, MAX_BYTES).map(|e| e.0)
}

/// Re-encode `raw` at `w`x`h`: JPEG down the quality ladder 85/75/60 until it fits `max_bytes` (the
/// smallest when none does); with `alpha`, PNG (dsh-attachment-local writes WebP there, which sips
/// cannot). Returns (bytes, media type); None when no encoder is available or it failed.
#[cfg(target_os = "macos")]
pub fn encode(raw: &[u8], w: u32, h: u32, alpha: bool, max_bytes: usize) -> Option<(Vec<u8>, &'static str)> {
    let dir = std::env::temp_dir().join(format!("dongle-agent-img-{}-{:x}", std::process::id(), mh_core::util::rand64()));
    std::fs::create_dir_all(&dir).ok()?;
    let src = dir.join("src");
    std::fs::write(&src, raw).ok()?;
    let run = |args: &[String], out: &std::path::Path| -> Option<Vec<u8>> {
        let ok = std::process::Command::new("/usr/bin/sips").args(args).args(["-z", &h.to_string(), &w.to_string()]).arg(&src).arg("--out").arg(out).output().map(|o| o.status.success()).unwrap_or(false);
        ok.then(|| std::fs::read(out).ok()).flatten()
    };
    let mut best: Option<(Vec<u8>, &'static str)> = None;
    if alpha {
        best = run(&["-s".into(), "format".into(), "png".into()], &dir.join("a.png")).map(|b| (b, "image/png"));
    } else {
        for q in QUALITY {
            let Some(b) = run(&["-s".into(), "format".into(), "jpeg".into(), "-s".into(), "formatOptions".into(), q.to_string()], &dir.join(format!("q{}.jpg", q))) else { break };
            // the first fitting quality, else the smallest (a fitting one is smaller than any before it)
            let fits = b.len() <= max_bytes;
            if best.as_ref().map(|x| b.len() < x.0.len()).unwrap_or(true) {
                best = Some((b, "image/jpeg"));
            }
            if fits {
                break;
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
    best
}

#[cfg(not(target_os = "macos"))]
pub fn encode(_raw: &[u8], _w: u32, _h: u32, _alpha: bool, _max_bytes: usize) -> Option<(Vec<u8>, &'static str)> {
    None
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity((b.len() + 2) / 3 * 4);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        s.push(B64[(n >> 18) as usize & 63] as char);
        s.push(B64[(n >> 12) as usize & 63] as char);
        s.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        s.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    s
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.as_bytes();
    if s.len() % 4 != 0 {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    for (i, q) in s.chunks(4).enumerate() {
        let last = i == s.len() / 4 - 1;
        let pad = q.iter().rev().take_while(|&&c| c == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0u32;
        for &c in &q[..4 - pad] {
            n = n << 6 | val(c)?;
        }
        n <<= 6 * pad as u32;
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_roundtrip() {
        for s in [&b""[..], b"a", b"ab", b"abc", b"abcd", b"\xff\x00\x10"] {
            assert_eq!(b64_decode(&b64_encode(s)).unwrap(), s);
        }
        assert_eq!(b64_encode(b"ABC"), "QUJD");
        assert!(b64_decode("QUJ").is_none());
        assert!(b64_decode("QU=D").is_none());
    }

    #[test]
    fn dsh_request_dimensions() {
        // window screenshots measured with cua-driver fit 1024 tokens and go unchanged
        assert_eq!(request_dims(1172, 976), (1172, 976));
        assert_eq!(request_dims(1512, 982), (1512, 982));
        // a Retina full-display capture is scaled to the solved grid's long edge
        let (w, h) = request_dims(3024, 1964);
        assert!(w < 3024 && h < 1964, "{}x{}", w, h);
        let (pw, ph) = (ceil_div(w as u64, PATCH) * PATCH, ceil_div(h as u64, PATCH) * PATCH);
        assert!(grid_tokens(grid_cells(ph), grid_cells(pw)) <= MAX_TOKENS + 40, "{}x{}", w, h);
        assert_eq!(request_dims(10, 10), (10, 10)); // never enlarged
    }

    #[test]
    fn header_dims() {
        let png = b64_decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==").unwrap();
        assert_eq!(dims(&png), Some((1, 1)));
        assert_eq!(dims(b"GIF89a\x03\x00\x02\x00"), Some((3, 2)));
    }
}
