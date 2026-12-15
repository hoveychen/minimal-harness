//! Chat attachments, as dsh hands them to the model (dsh-llm `fileHandleText` / `requestImageHandleText`,
//! dsh-attachment-local storage layout):
//! - an image becomes a text handle followed by a base64 `image` block; the normalized copy is stored
//!   read-only at `<root>/objects/<sha[0..2]>/<sha>` (sha256 of the normalized bytes);
//! - any other file becomes only a text handle naming a verbatim read-only copy at
//!   `<root>/files/<sha[0..2]>/<sha>/<name>`.
//! The browser normalizes images (dsh's rules, see web/app.js) and sends both the normalized and the
//! request version. `<root>` lives in the run directory (device mode) or a per-process temp directory,
//! so copies vanish with the process: user data does not stay on the host.

use mh_core::json::Json;
use mh_core::msg::Image;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub const DIR_PREFIX: &str = "dongle-agent-files-";

#[derive(Clone, Debug)]
pub struct Att {
    pub kind: Kind,
    pub name: String,
    pub sha: String,
    pub bytes: u64,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub enum Kind {
    File,
    /// Normalized copy facts + the request version sent to the model.
    Image { media: String, w: u32, h: u32, preview: Image, pw: u32, ph: u32 },
}

pub struct Attachments {
    pub root: PathBuf,
    m: Mutex<HashMap<String, Att>>,
}

impl Attachments {
    pub fn new(root: PathBuf) -> Attachments {
        Attachments { root, m: Mutex::new(HashMap::new()) }
    }

    pub fn get(&self, id: &str) -> Option<Att> {
        self.m.lock().unwrap().get(id).cloned()
    }

    fn put(&self, a: Att) -> String {
        let id = format!("{:016x}", mh_core::util::rand64());
        self.m.lock().unwrap().insert(id.clone(), a);
        id
    }

    /// Store a verbatim copy of a non-image file.
    pub fn add_file(&self, name: &str, data: &[u8]) -> Result<(String, Att), String> {
        let sha = hex(&sha256(data));
        let name = sanitize(name);
        let path = self.root.join("files").join(&sha[..2]).join(&sha).join(&name);
        write_ro(&path, data)?;
        let a = Att { kind: Kind::File, name, sha, bytes: data.len() as u64, path };
        Ok((self.put(a.clone()), a))
    }

    /// Store a normalized image; `preview` is the request version (base64) and its size.
    pub fn add_image(&self, name: &str, norm: &[u8], media: &str, w: u32, h: u32, preview: Image, pw: u32, ph: u32) -> Result<(String, Att), String> {
        if !matches!(media, "image/png" | "image/jpeg" | "image/webp" | "image/gif") || !matches!(preview.media_type.as_str(), "image/png" | "image/jpeg" | "image/webp" | "image/gif") {
            return Err(format!("不支持的图片类型 {}", media));
        }
        let sha = hex(&sha256(norm));
        let path = self.root.join("objects").join(&sha[..2]).join(&sha);
        write_ro(&path, norm)?;
        let a = Att { kind: Kind::Image { media: media.into(), w, h, preview, pw, ph }, name: sanitize(name), sha, bytes: norm.len() as u64, path };
        Ok((self.put(a.clone()), a))
    }
}

/// Store image bytes read-only at `<root>/objects/<sha[0..2]>/<sha>` (a tool image being offloaded,
/// as dsh-mcp-client saves MCP images as attachments); returns (sha256 hex, path).
pub fn store_object(root: &Path, data: &[u8]) -> Result<(String, PathBuf), String> {
    let sha = hex(&sha256(data));
    let path = root.join("objects").join(&sha[..2]).join(&sha);
    write_ro(&path, data)?;
    Ok((sha, path))
}

/// dsh-llm `normalizedAccessText`.
pub fn access_text(path: &Path, w: u32, h: u32, media: &str) -> String {
    format!(
        " Normalized copy (read-only; may be resized or re-encoded): {} ({}x{}px, {}). Source dimensions, format, and byte size may differ. Copy to a writable path ending in {} before editing.",
        quoted(&path.to_string_lossy()),
        w,
        h,
        media,
        ext(media)
    )
}

fn write_ro(path: &Path, data: &[u8]) -> Result<(), String> {
    if path.exists() {
        return Ok(()); // content-addressed: same bytes already stored
    }
    let dir = path.parent().ok_or("bad path")?;
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {}", dir.display(), e))?;
    let tmp = dir.join(format!(".{:016x}.tmp", mh_core::util::rand64()));
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o444));
    }
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// A display name usable as a file name: no directories, no control characters.
pub fn sanitize(name: &str) -> String {
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or("");
    let s: String = leaf.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim().to_string();
    if s.is_empty() || s == "." || s == ".." {
        "file".into()
    } else {
        s
    }
}

fn quoted(s: &str) -> String {
    Json::Str(s.to_string()).to_string() // same escaping as JSON.stringify
}

fn ext(media: &str) -> &'static str {
    match media {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/webp" => ".webp",
        _ => ".gif",
    }
}

/// dsh-llm `fileHandleText` with a readable path.
pub fn file_text(a: &Att) -> String {
    format!(
        "[File {} ({} bytes, sha256:{}): verbatim read-only copy saved at {}. Read that path with your file tools when its contents are needed; copy it to a writable location before modifying it. When delegating file work, include this saved path in the delegation prompt; only subagents sharing this execution environment can read it.]",
        quoted(&a.name),
        a.bytes,
        &a.sha[..8],
        quoted(&a.path.to_string_lossy())
    )
}

/// dsh-llm `requestImageHandleText` with the normalized copy's path (`normalizedAccessText`).
pub fn image_text(a: &Att) -> String {
    let Kind::Image { media, w, h, pw, ph, .. } = &a.kind else { return file_text(a) };
    format!(
        "Image {} (sha256:{}); request preview {}x{}px. Normalized copy (read-only; may be resized or re-encoded): {} ({}x{}px, {}). Source dimensions, format, and byte size may differ. Copy to a writable path ending in {} before editing.",
        quoted(&a.name),
        a.sha,
        pw,
        ph,
        quoted(&a.path.to_string_lossy()),
        w,
        h,
        media,
        ext(media)
    )
}

/// Where this process keeps attachment copies: inside the device-mode run directory (deleted on exit),
/// else `$TMPDIR/dongle-agent-files-<pid>`; copies of dead processes are swept here.
pub fn root(run_dir: Option<&Path>) -> PathBuf {
    if let Some(d) = run_dir {
        return d.join("attachments");
    }
    let tmp = std::env::temp_dir();
    #[cfg(unix)]
    if let Ok(rd) = std::fs::read_dir(&tmp) {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        for e in rd.flatten() {
            let n = e.file_name().to_string_lossy().into_owned();
            if let Some(pid) = n.strip_prefix(DIR_PREFIX).and_then(|p| p.parse::<i32>().ok()) {
                if pid > 0 && pid as u32 != std::process::id() && unsafe { kill(pid, 0) } != 0 {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }
    }
    tmp.join(format!("{}{}", DIR_PREFIX, std::process::id()))
}

/// Remove this process's attachment directory (terminal runs; device mode deletes the whole run dir).
pub fn cleanup() {
    let d = std::env::temp_dir().join(format!("{}{}", DIR_PREFIX, std::process::id()));
    let _ = std::fs::remove_dir_all(d);
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&((data.len() as u64) * 8).to_be_bytes());
    for chunk in msg.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let mut v = h;
        for i in 0..64 {
            let s1 = v[4].rotate_right(6) ^ v[4].rotate_right(11) ^ v[4].rotate_right(25);
            let ch = (v[4] & v[5]) ^ (!v[4] & v[6]);
            let t1 = v[7].wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = v[0].rotate_right(2) ^ v[0].rotate_right(13) ^ v[0].rotate_right(22);
            let maj = (v[0] & v[1]) ^ (v[0] & v[2]) ^ (v[1] & v[2]);
            let t2 = s0.wrapping_add(maj);
            v = [t1.wrapping_add(t2), v[0], v[1], v[2], v[3].wrapping_add(t1), v[4], v[5], v[6]];
        }
        for i in 0..8 {
            h[i] = h[i].wrapping_add(v[i]);
        }
    }
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[4 * i..4 * i + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

pub fn b64decode(s: &str) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut n) = (0u32, 0);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' => continue,
            _ => return Err("bad base64".into()),
        } as u32;
        acc = (acc << 6) | v;
        n += 1;
        if n == 4 {
            out.extend_from_slice(&[(acc >> 16) as u8, (acc >> 8) as u8, acc as u8]);
            acc = 0;
            n = 0;
        }
    }
    match n {
        2 => out.push((acc >> 4) as u8),
        3 => out.extend_from_slice(&[(acc >> 10) as u8, (acc >> 2) as u8]),
        0 => {}
        _ => return Err("bad base64 length".into()),
    }
    Ok(out)
}

pub fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_and_b64() {
        assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let long = vec![b'a'; 1000];
        assert_eq!(hex(&sha256(&long)), "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3");
        assert_eq!(b64decode("QUJD").unwrap(), b"ABC");
        assert_eq!(b64decode("QUI=").unwrap(), b"AB");
        assert_eq!(b64decode("QQ==").unwrap(), b"A");
        assert_eq!(pct_decode("a%20b%E4%BD%A0.txt"), "a b你.txt");
        assert_eq!(sanitize("../x/y.txt"), "y.txt");
    }

    #[test]
    fn dsh_handle_texts() {
        let root = std::env::temp_dir().join(format!("att-test-{}", std::process::id()));
        let s = Attachments::new(root.clone());
        let (_, f) = s.add_file("notes.txt", b"hello").unwrap();
        let p = f.path.to_string_lossy().to_string();
        assert!(p.ends_with("/files/2c/2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824/notes.txt"));
        assert_eq!(
            file_text(&f),
            format!("[File \"notes.txt\" (5 bytes, sha256:2cf24dba): verbatim read-only copy saved at \"{}\". Read that path with your file tools when its contents are needed; copy it to a writable location before modifying it. When delegating file work, include this saved path in the delegation prompt; only subagents sharing this execution environment can read it.]", p)
        );
        assert!(std::fs::metadata(&f.path).unwrap().permissions().readonly());
        let prev = Image { media_type: "image/jpeg".into(), data: "QUJD".into() };
        let (_, i) = s.add_image("cat.png", b"PNGDATA", "image/png", 2000, 1000, prev, 1302, 651).unwrap();
        let ip = i.path.to_string_lossy().to_string();
        assert_eq!(
            image_text(&i),
            format!("Image \"cat.png\" (sha256:{}); request preview 1302x651px. Normalized copy (read-only; may be resized or re-encoded): \"{}\" (2000x1000px, image/png). Source dimensions, format, and byte size may differ. Copy to a writable path ending in .png before editing.", i.sha, ip)
        );
        let _ = std::fs::remove_dir_all(root);
    }
}
