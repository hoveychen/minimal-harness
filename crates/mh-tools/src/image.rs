//! read_image as dsh 0.2.1 composes it (dsh-tool-fs `read_image` over dsh-attachment-local and
//! dsh-llm-deepseek): admit a PNG/JPEG/WebP/GIF file, store its normalized copy (≤ 4194304 px,
//! ≤ 8192 px a side, ≤ 4 MB; a clean 8-bit sRGB file without metadata passes through unchanged),
//! and hand the model dsh's envelope, the image handle text and the request version of the image.
//!
//! Differences from dsh: re-encoding uses macOS `sips` (elsewhere an image that would need it is
//! refused); an image with alpha is re-encoded as PNG where dsh writes WebP; byte counts and
//! hashes of re-encoded copies differ from sharp's output.

use crate::Ctx;
use mh_core::json::Json;
use mh_core::msg::{Image, Part};
use std::path::Path;

/// dsh-attachment-local defaults (`maxImageBytes`, `maxImagePixels`, `maxImageDimension`) and the
/// normalization policy (`normalizedImageMax*`).
const MAX_IMAGE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 64_000_000;
const MAX_IMAGE_DIMENSION: u32 = 8192;
const NORM_PIXELS: u64 = 2048 * 2048;
const NORM_DIMENSION: u32 = 8192;
const NORM_BYTES: usize = 4 * 1024 * 1024;

/// Node's `path.extname`, lower-cased: the last `.` of the last segment, unless it leads the name.
pub fn extname(p: &str) -> String {
    let base = p.rsplit(['/', '\\']).next().unwrap_or("");
    match base.rfind('.') {
        Some(i) if i > 0 && !base[..i].chars().all(|c| c == '.') => base[i..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn declared_type(ext: &str) -> Option<&'static str> {
    match ext {
        ".png" => Some("image/png"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".webp" => Some("image/webp"),
        ".gif" => Some("image/gif"),
        _ => None,
    }
}

/// dsh `sniffImageMediaType`.
pub fn sniff(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(&[137, 80, 78, 71, 13, 10, 26, 10]) {
        Some("image/png")
    } else if b.starts_with(&[255, 216, 255]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Header facts standing in for sharp's metadata (same rules as the chat page's `inspect`):
/// `clean` = 8-bit sRGB, single frame, no EXIF/ICC/XMP/IPTC; `alpha` = an alpha channel;
/// `deep` = a 16-bit PNG.
#[derive(Debug, PartialEq)]
pub struct Facts {
    pub clean: bool,
    pub alpha: bool,
    pub deep: bool,
}

pub fn inspect(b: &[u8], media: &str) -> Facts {
    let mut f = Facts { clean: false, alpha: false, deep: false };
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    match media {
        "image/jpeg" => {
            f.clean = true;
            let mut i = 2;
            while i + 4 < b.len() && b[i] == 0xff {
                let mk = b[i + 1];
                let n = ((b[i + 2] as usize) << 8) | b[i + 3] as usize;
                if mk == 0xe1 || mk == 0xe2 || mk == 0xed {
                    f.clean = false;
                }
                if (0xc0..=0xcf).contains(&mk) && mk != 0xc4 && mk != 0xc8 && mk != 0xcc && (at(i + 4) != 8 || at(i + 9) != 3) {
                    f.clean = false;
                }
                if mk == 0xda {
                    break;
                }
                i += 2 + n;
            }
        }
        "image/png" => {
            let (depth, ct) = (at(24), at(25));
            f.alpha = ct == 4 || ct == 6;
            f.deep = depth == 16;
            f.clean = (depth == 8 || ct == 3) && (ct == 2 || ct == 3 || ct == 6);
            let mut i = 8;
            while i + 8 <= b.len() {
                let n = u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]) as usize;
                let t = &b[i + 4..i + 8];
                if t == b"tRNS" {
                    f.alpha = true;
                }
                if t == b"iCCP" || t == b"eXIf" || t == b"acTL" || (t == b"iTXt" && b.get(i + 8..i + 25) == Some(&b"XML:com.adobe.xmp"[..])) {
                    f.clean = false;
                }
                if t == b"IDAT" || t == b"IEND" {
                    break;
                }
                i += 12 + n;
            }
        }
        "image/webp" => match b.get(12..16) {
            Some(b"VP8X") => {
                f.alpha = at(20) & 0x10 != 0;
                f.clean = at(20) & 0x2e == 0;
            }
            Some(b"VP8L") => {
                f.alpha = (at(24) >> 4) & 1 == 1;
                f.clean = true;
            }
            _ => f.clean = true,
        },
        _ => f.alpha = true, // GIF: always re-encoded; decoded with an alpha channel
    }
    f
}

/// dsh-attachment `requestImageDimensions` (total-pixel budget, aspect kept).
pub fn budget_dims(w: u32, h: u32, max_px: u64) -> (u32, u32) {
    let scale = (max_px as f64 / (w as f64 * h as f64)).sqrt().min(1.0);
    if scale == 1.0 {
        return (w, h);
    }
    let fits = |a: u32, b: u32| (a as u64) * (b as u64) > max_px;
    if w >= h {
        let mut pw = ((w as f64 * scale).floor() as u32).max(1);
        let mut ph = ((pw as f64 * h as f64 / w as f64).round() as u32).max(1);
        while fits(pw, ph) && pw > 1 {
            pw -= 1;
            ph = ((pw as f64 * h as f64 / w as f64).round() as u32).max(1);
        }
        (pw, ph)
    } else {
        let mut ph = ((h as f64 * scale).floor() as u32).max(1);
        let mut pw = ((ph as f64 * w as f64 / h as f64).round() as u32).max(1);
        while fits(pw, ph) && ph > 1 {
            ph -= 1;
            pw = ((ph as f64 * w as f64 / h as f64).round() as u32).max(1);
        }
        (pw, ph)
    }
}

/// dsh-attachment-local `initialDimensions`: the pixel budget, then the long-edge cap.
pub fn norm_dims(w: u32, h: u32) -> (u32, u32) {
    let (bw, bh) = budget_dims(w, h, NORM_PIXELS);
    let long = bw.max(bh);
    if long <= NORM_DIMENSION {
        return (bw, bh);
    }
    let s = NORM_DIMENSION as f64 / long as f64;
    (((bw as f64 * s).floor() as u32).max(1), ((bh as f64 * s).floor() as u32).max(1))
}

/// JavaScript `Number.prototype.toFixed(2)` for the positive ratios used here (ties go up).
fn fixed2(x: f64) -> String {
    let n = (x * 100.0 + 0.5).floor() as u64;
    format!("{}.{:02}", n / 100, n % 100)
}

/// dsh `formatImageReadOutput`.
pub fn envelope(path: &str, media: &str, w: u32, h: u32, bytes: usize, orig: Option<(u32, u32)>) -> String {
    let scaled = match orig {
        Some((ow, oh)) => {
            let (x, y) = (fixed2(ow as f64 / w as f64), fixed2(oh as f64 / h as f64));
            let advice = if x == y { format!("multiply coordinates by {}", x) } else { format!("multiply x coordinates by {} and y coordinates by {}", x, y) };
            format!(" (downscaled from {}x{} px; {} to locate features in the original file)", ow, oh, advice)
        }
        None => String::new(),
    };
    format!("<path>{}</path>\n<type>image</type>\n<content>\n{} image, {}x{} px, {} bytes{}\n</content>", path, media, w, h, bytes, scaled)
}

/// A normalized image: bytes, media type, size.
pub struct Normalized {
    pub data: Vec<u8>,
    pub media: String,
    pub w: u32,
    pub h: u32,
}

/// dsh-attachment-local `prepareImageFile` minus storage. Errors are dsh's (AttachmentError messages
/// mapped by the read_image tool); `disp` is the path in them, `ext` the file's extension.
pub fn admit(data: Vec<u8>, media: &str, declared: bool, disp: &str, ext: &str) -> Result<(Normalized, Option<(u32, u32)>), String> {
    let cannot = |m: String| format!("cannot read {}: {}", Json::Str(disp.to_string()).to_string(), m);
    if data.is_empty() {
        return Err(if declared { "Image is empty.".into() } else { cannot("the bytes do not decode as a supported PNG/JPEG/WebP/GIF image; the file may be truncated or corrupt".into()) });
    }
    let actual = sniff(&data);
    let dims = crate::img::dims(&data).filter(|d| d.0 > 0 && d.1 > 0);
    let (Some(actual), Some((w, h))) = (actual, dims) else {
        // sharp could not decode it: INVALID_IMAGE
        return Err(if declared { "Unsupported or malformed image data.".into() } else { cannot("the bytes do not decode as a supported PNG/JPEG/WebP/GIF image; the file may be truncated or corrupt".into()) });
    };
    if (w as u64) * (h as u64) > MAX_IMAGE_PIXELS {
        return Err(cannot(format!("the image exceeds the {}-pixel decoded-size limit; downscale the image and read the smaller copy", MAX_IMAGE_PIXELS)));
    }
    if w.max(h) > MAX_IMAGE_DIMENSION {
        return Err(cannot(format!("at least one image side exceeds the {}px limit; downscale the image and read the smaller copy", MAX_IMAGE_DIMENSION)));
    }
    if actual != media {
        return Err(if declared {
            cannot(format!("the {} extension declares {}, but the bytes use a different image format; rename the file to match its actual format if it is PNG/JPEG/WebP/GIF, or convert it to one of those formats", ext, media))
        } else {
            cannot(format!("the file signature claims {}, but the bytes decode as a different image format; the file may be corrupt", media))
        });
    }
    let f = inspect(&data, media);
    if f.clean && media != "image/gif" && data.len() <= NORM_BYTES && (w as u64) * (h as u64) <= NORM_PIXELS && w.max(h) <= NORM_DIMENSION {
        return Ok((Normalized { data, media: media.into(), w, h }, None));
    }
    let (nw, nh) = norm_dims(w, h);
    match crate::img::encode(&data, nw, nh, f.alpha, NORM_BYTES) {
        Some((out, m)) => {
            let (ow, oh) = crate::img::dims(&out).unwrap_or((nw, nh));
            let orig = if (ow, oh) != (w, h) { Some((w, h)) } else { None };
            Ok((Normalized { data: out, media: m.into(), w: ow, h: oh }, orig))
        }
        None if f.deep => Err(cannot("the 16-bit PNG could not be converted to the normalized 8-bit sRGB form; convert it to an 8-bit PNG/JPEG/WebP and retry".into())),
        // no encoder on this platform: an image already within the normalized limits goes as it is
        None if media != "image/gif" && data.len() <= NORM_BYTES && (w as u64) * (h as u64) <= NORM_PIXELS && w.max(h) <= NORM_DIMENSION => Ok((Normalized { data, media: media.into(), w, h }, None)),
        None => Err(cannot("the image cannot be stored within the deployment's byte limits; downscale the image and read the smaller copy".into())),
    }
}

/// `read_image`: (text for logs and the UI, model-facing parts).
pub fn read_image(ctx: &Ctx, args: &Json) -> Result<(String, Vec<Part>), String> {
    let fp = args.str("file_path").unwrap_or("");
    if fp.trim().is_empty() {
        return Err("file_path must be a non-empty string".into());
    }
    let q = |s: &str| Json::Str(s.to_string()).to_string();
    let ext = extname(fp);
    let declared = declared_type(&ext);
    if declared.is_none() && !ext.is_empty() {
        return Err(format!("cannot read {}: the {} extension does not declare a supported image format; read_image accepts PNG/JPEG/WebP/GIF files, including extension-less files in those formats", q(fp), ext));
    }
    let target = ctx.resolve(fp);
    let disp = target.to_string_lossy().to_string();
    let meta = std::fs::metadata(&target).map_err(|_| format!("cannot read {}: not found", q(&disp)))?;
    if !meta.is_file() {
        return Err(format!("cannot read {}: not a regular file", q(&disp)));
    }
    if meta.len() > MAX_IMAGE_BYTES {
        return Err(format!("cannot read {}: {} bytes exceeds the {}-byte limit", q(&disp), meta.len(), MAX_IMAGE_BYTES));
    }
    let data = std::fs::read(&target).map_err(|e| format!("cannot read {}: {}", q(&disp), e))?;
    let media = match declared.or_else(|| sniff(&data)) {
        Some(m) => m,
        None => return Err(format!("cannot read {}: the file content is not a supported image format; read_image accepts PNG/JPEG/WebP/GIF", q(&disp))),
    };
    let (norm, orig) = admit(data, media, declared.is_some(), &disp, &ext)?;
    crate::fs::record(ctx, &target);
    let real = crate::realpath(&target).to_string_lossy().into_owned();
    let text = envelope(&real, &norm.media, norm.w, norm.h, norm.data.len(), orig);
    // dsh-llm-deepseek: the request version, after the handle text of the stored normalized copy
    let full = Image { media_type: norm.media.clone(), data: crate::img::b64_encode(&norm.data) };
    let preview = crate::img::request_image(&full).unwrap_or(full);
    let (pw, ph) = crate::img::b64_decode(&preview.data).as_deref().and_then(crate::img::dims).unwrap_or((norm.w, norm.h));
    let root = crate::attach::root(None);
    let mut parts = vec![Part::Text(text.clone())];
    if let Ok((sha, path)) = crate::attach::store_object(&root, &norm.data) {
        let name = crate::attach::sanitize(&display_name(&disp));
        parts.push(Part::Text(format!("Image {} (sha256:{}); request preview {}x{}px.{}", q(&name), sha, pw, ph, crate::attach::access_text(&path, norm.w, norm.h, &norm.media))));
    }
    parts.push(Part::Image(preview));
    Ok((text, parts))
}

/// `basename` of the display path.
fn display_name(disp: &str) -> String {
    Path::new(disp).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_rules() {
        assert_eq!(extname("a/b.PNG"), ".png");
        assert_eq!(extname("shot"), "");
        assert_eq!(extname(".hidden"), "");
        assert_eq!(extname("dir.d/noext"), "");
        assert_eq!(extname("x.tar.gz"), ".gz");
        assert_eq!(extname(r"C:\pics\a.JpEg"), ".jpeg");
        assert_eq!(declared_type(".jpeg"), Some("image/jpeg"));
        assert_eq!(declared_type(".bmp"), None);
    }

    #[test]
    fn sniff_types() {
        assert_eq!(sniff(b"\x89PNG\r\n\x1a\nxxxx"), Some("image/png"));
        assert_eq!(sniff(b"\xff\xd8\xff\xe0"), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF87a.."), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"BM......"), None);
        assert_eq!(sniff(b""), None);
    }

    #[test]
    fn normalized_dimensions() {
        // dsh: 5000x5000 -> 2048x2048 (captured), within budget -> unchanged
        assert_eq!(norm_dims(5000, 5000), (2048, 2048));
        assert_eq!(norm_dims(1000, 800), (1000, 800));
        let (w, h) = norm_dims(6000, 4000);
        assert!((w as u64) * (h as u64) <= NORM_PIXELS && w == 2508 && h == 1672, "{}x{}", w, h);
        let (w, h) = norm_dims(100, 8000); // tall: budget keeps the short side
        assert!((w as u64) * (h as u64) <= NORM_PIXELS && h <= 8000, "{}x{}", w, h);
        assert_eq!(fixed2(5000.0 / 2048.0), "2.44");
        assert_eq!(fixed2(2.125), "2.13");
        assert_eq!(fixed2(1.0), "1.00");
    }

    #[test]
    fn envelope_text() {
        assert_eq!(
            envelope("/w/big.jpg", "image/jpeg", 2048, 2048, 258506, Some((5000, 5000))),
            "<path>/w/big.jpg</path>\n<type>image</type>\n<content>\nimage/jpeg image, 2048x2048 px, 258506 bytes (downscaled from 5000x5000 px; multiply coordinates by 2.44 to locate features in the original file)\n</content>"
        );
        assert!(envelope("/p", "image/png", 2000, 1000, 1, Some((4000, 3000))).contains("multiply x coordinates by 2.00 and y coordinates by 3.00"));
        assert_eq!(envelope("/p", "image/png", 1, 1, 70, None), "<path>/p</path>\n<type>image</type>\n<content>\nimage/png image, 1x1 px, 70 bytes\n</content>");
    }

    const PNG1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    fn ws(name: &str) -> (std::path::PathBuf, Ctx) {
        let d = std::env::temp_dir().join(format!("ri-{}-{}", name, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(&d).unwrap();
        (d.clone(), Ctx::new(d, None, "t"))
    }

    fn call(ctx: &Ctx, p: &str) -> Result<(String, Vec<Part>), String> {
        read_image(ctx, &Json::obj().with("file_path", p))
    }

    #[test]
    fn errors_match_dsh() {
        let (d, ctx) = ws("err", );
        std::fs::write(d.join("notes.txt"), "hi").unwrap();
        std::fs::write(d.join("fake.png"), "not an image").unwrap();
        std::fs::write(d.join("empty.png"), "").unwrap();
        std::fs::write(d.join("blob"), "plain text").unwrap();
        std::fs::write(d.join("gif.png"), b"GIF89a\x01\x00\x01\x00\x00\x00\x00;").unwrap();
        std::fs::write(d.join("gifnoext"), b"GIF89a\x01\x00\x01\x00\x00\x00\x00;").unwrap();
        std::fs::create_dir(d.join("dir.png")).unwrap();
        let mut huge = crate::img::b64_decode(PNG1).unwrap();
        huge[16..24].copy_from_slice(&[0, 0, 0x27, 0x10, 0, 0, 0x27, 0x10]); // 10000x10000
        std::fs::write(d.join("huge.png"), &huge).unwrap();
        let mut wide = crate::img::b64_decode(PNG1).unwrap();
        wide[16..24].copy_from_slice(&[0, 0, 0x23, 0x28, 0, 0, 0, 10]); // 9000x10
        std::fs::write(d.join("wide.png"), &wide).unwrap();
        let e = |p: &str| call(&ctx, p).err().unwrap();
        assert_eq!(e("notes.txt"), "cannot read \"notes.txt\": the .txt extension does not declare a supported image format; read_image accepts PNG/JPEG/WebP/GIF files, including extension-less files in those formats");
        assert_eq!(e(" "), "file_path must be a non-empty string");
        assert_eq!(e("nope.png"), format!("cannot read \"{}\": not found", d.join("nope.png").to_string_lossy()));
        assert_eq!(e("dir.png"), format!("cannot read \"{}\": not a regular file", d.join("dir.png").to_string_lossy()));
        assert_eq!(e("fake.png"), "Unsupported or malformed image data.");
        assert_eq!(e("empty.png"), "Image is empty.");
        assert_eq!(e("blob"), format!("cannot read \"{}\": the file content is not a supported image format; read_image accepts PNG/JPEG/WebP/GIF", d.join("blob").to_string_lossy()));
        assert_eq!(e("gif.png"), format!("cannot read \"{}\": the .png extension declares image/png, but the bytes use a different image format; rename the file to match its actual format if it is PNG/JPEG/WebP/GIF, or convert it to one of those formats", d.join("gif.png").to_string_lossy()));
        assert_eq!(e("huge.png"), format!("cannot read \"{}\": the image exceeds the 64000000-pixel decoded-size limit; downscale the image and read the smaller copy", d.join("huge.png").to_string_lossy()));
        assert_eq!(e("wide.png"), format!("cannot read \"{}\": at least one image side exceeds the 8192px limit; downscale the image and read the smaller copy", d.join("wide.png").to_string_lossy()));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn small_clean_png_passes_through() {
        let (d, ctx) = ws("ok");
        let png = crate::img::b64_decode(PNG1).unwrap();
        std::fs::write(d.join("dot"), &png).unwrap(); // extension-less, sniffed
        let (text, parts) = call(&ctx, "dot").unwrap();
        assert_eq!(text, format!("<path>{}</path>\n<type>image</type>\n<content>\nimage/png image, 1x1 px, {} bytes\n</content>", d.join("dot").to_string_lossy(), png.len()));
        assert_eq!(parts.len(), 3);
        let Part::Text(h) = &parts[1] else { panic!() };
        assert!(h.starts_with("Image \"dot\" (sha256:") && h.contains("; request preview 1x1px. Normalized copy (read-only; may be resized or re-encoded): ") && h.ends_with("(1x1px, image/png). Source dimensions, format, and byte size may differ. Copy to a writable path ending in .png before editing."), "{}", h);
        let Part::Image(im) = &parts[2] else { panic!() };
        assert_eq!(im.data, PNG1);
        // read_image counts as observing the file (dsh emits fs/observed)
        assert!(ctx.observed.lock().unwrap().contains_key(&d.join("dot")));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn header_facts() {
        let png = crate::img::b64_decode(PNG1).unwrap(); // 8-bit RGBA, no metadata
        assert_eq!(inspect(&png, "image/png"), Facts { clean: true, alpha: true, deep: false });
        let mut p16 = png.clone();
        p16[24] = 16;
        assert!(!inspect(&p16, "image/png").clean && inspect(&p16, "image/png").deep);
        // JPEG with an Exif APP1 segment is not clean
        let j = [0xff, 0xd8, 0xff, 0xe1, 0x00, 0x04, 0x45, 0x78, 0xff, 0xc0, 0x00, 0x11, 0x08, 0, 1, 0, 1, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xda];
        assert!(!inspect(&j, "image/jpeg").clean);
        let mut j2 = j.to_vec();
        j2[3] = 0xe0; // APP0 (JFIF) only
        assert!(inspect(&j2, "image/jpeg").clean);
        assert!(inspect(b"GIF89a", "image/gif").alpha);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn large_image_downscaled() {
        let (d, ctx) = ws("big");
        // a 3000x2000 JPEG made with sips from the 1x1 PNG
        std::fs::write(d.join("dot.png"), crate::img::b64_decode(PNG1).unwrap()).unwrap();
        let ok = std::process::Command::new("/usr/bin/sips").args(["-s", "format", "jpeg", "-z", "2000", "3000"]).arg(d.join("dot.png")).arg("--out").arg(d.join("big.jpg")).output().unwrap().status.success();
        assert!(ok);
        let (text, parts) = call(&ctx, "big.jpg").unwrap();
        let (nw, nh) = norm_dims(3000, 2000);
        assert!(text.contains(&format!("image/jpeg image, {}x{} px, ", nw, nh)), "{}", text);
        assert!(text.ends_with(&format!("bytes (downscaled from 3000x2000 px; multiply coordinates by {} to locate features in the original file)\n</content>", fixed2(3000.0 / nw as f64))), "{}", text);
        let Part::Image(im) = &parts[2] else { panic!() };
        let (pw, ph) = crate::img::dims(&crate::img::b64_decode(&im.data).unwrap()).unwrap();
        assert_eq!((pw, ph), crate::img::request_dims(nw, nh));
        let Part::Text(h) = &parts[1] else { panic!() };
        assert!(h.contains(&format!("request preview {}x{}px.", pw, ph)) && h.contains(&format!("({}x{}px, image/jpeg)", nw, nh)), "{}", h);
        let _ = std::fs::remove_dir_all(d);
    }
}
