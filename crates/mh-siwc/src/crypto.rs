//! Small, dependency-free primitives needed by the sign-in flow:
//! SHA-256 (PKCE + RS256), base64url, OS randomness, and RSASSA-PKCS1-v1_5/SHA-256
//! *verification* (public-key only — no secrets are processed here, so constant-time
//! arithmetic is not required).

// ---------------------------------------------------------------- SHA-256

const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());
    let mut w = [0u32; 64];
    for chunk in msg.chunks_exact(64) {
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

// ---------------------------------------------------------------- base64url

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// base64url without padding (RFC 4648 §5), as required for PKCE and JWT.
pub fn b64url(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 4 / 3 + 3);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            s.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    s
}

/// Decode base64url (also accepts standard-alphabet `+/` and trailing `=`).
pub fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut nb) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        } as u32;
        acc = acc << 6 | v;
        nb += 6;
        if nb >= 8 {
            nb -= 8;
            out.push((acc >> nb) as u8);
            acc &= (1 << nb) - 1;
        }
    }
    if nb >= 6 {
        return None; // a lone trailing character cannot encode a byte
    }
    Some(out)
}

// ---------------------------------------------------------------- randomness

/// Fill `buf` from the operating system CSPRNG.
pub fn os_random(buf: &mut [u8]) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::io::Read;
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(buf))
            .map_err(|e| format!("reading /dev/urandom: {}", e))
    }
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        extern "system" {
            #[link_name = "SystemFunction036"]
            fn RtlGenRandom(buf: *mut u8, len: u32) -> u8;
        }
        for c in buf.chunks_mut(u32::MAX as usize) {
            if unsafe { RtlGenRandom(c.as_mut_ptr(), c.len() as u32) } == 0 {
                return Err("RtlGenRandom failed".into());
            }
        }
        Ok(())
    }
}

/// 32 random bytes, base64url — used for `state`, `nonce` and the PKCE verifier (43 chars).
pub fn random_token() -> Result<String, String> {
    let mut b = [0u8; 32];
    os_random(&mut b)?;
    Ok(b64url(&b))
}

/// `urn:uuid:` + random (v4) UUID, the documented shape of `ext_agent_host_id`.
pub fn random_urn_uuid() -> Result<String, String> {
    let mut b = [0u8; 16];
    os_random(&mut b)?;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let h: String = b.iter().map(|x| format!("{:02x}", x)).collect();
    Ok(format!("urn:uuid:{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
}

// ---------------------------------------------------------------- RSA (verify only)

/// Big-endian bytes → little-endian u32 limbs, `len` limbs.
fn limbs(be: &[u8], len: usize) -> Vec<u32> {
    let mut v = vec![0u32; len];
    for (i, b) in be.iter().rev().enumerate() {
        v[i / 4] |= (*b as u32) << (8 * (i % 4));
    }
    v
}

fn geq(a: &[u32], b: &[u32]) -> bool {
    for i in (0..a.len()).rev() {
        if a[i] != b[i] {
            return a[i] > b[i];
        }
    }
    true
}

fn sub_in_place(a: &mut [u32], b: &[u32]) {
    let mut borrow = 0i64;
    for i in 0..a.len() {
        let d = a[i] as i64 - b[i] as i64 - borrow;
        a[i] = d as u32;
        borrow = (d < 0) as i64;
    }
}

/// Montgomery product a·b·R⁻¹ mod n (CIOS), R = 2^(32·s).
fn mont_mul(a: &[u32], b: &[u32], n: &[u32], n0inv: u32) -> Vec<u32> {
    let s = n.len();
    let mut t = vec![0u32; s + 2];
    for i in 0..s {
        let mut c = 0u64;
        for j in 0..s {
            let x = t[j] as u64 + a[j] as u64 * b[i] as u64 + c;
            t[j] = x as u32;
            c = x >> 32;
        }
        let x = t[s] as u64 + c;
        t[s] = x as u32;
        t[s + 1] = (x >> 32) as u32;
        let m = t[0].wrapping_mul(n0inv);
        let mut c = (t[0] as u64 + m as u64 * n[0] as u64) >> 32;
        for j in 1..s {
            let x = t[j] as u64 + m as u64 * n[j] as u64 + c;
            t[j - 1] = x as u32;
            c = x >> 32;
        }
        let x = t[s] as u64 + c;
        t[s - 1] = x as u32;
        t[s] = t[s + 1] + (x >> 32) as u32;
    }
    let mut r = t[..s].to_vec();
    if t[s] != 0 || geq(&r, n) {
        sub_in_place(&mut r, n);
    }
    r
}

/// sig^e mod n, all big-endian byte strings; result is `n.len()` bytes.
pub fn rsa_public(sig: &[u8], n_be: &[u8], e_be: &[u8]) -> Result<Vec<u8>, String> {
    let n_be = {
        let z = n_be.iter().take_while(|b| **b == 0).count();
        &n_be[z..]
    };
    let k = n_be.len();
    if k < 256 || k > 1024 || n_be[k - 1] & 1 == 0 {
        return Err("unsupported RSA modulus".into());
    }
    if sig.len() != k || e_be.is_empty() || e_be.len() > 8 {
        return Err("bad RSA signature length or exponent".into());
    }
    modexp(sig, n_be, e_be)
}

/// x^e mod n for an odd modulus `n_be` without leading zeros (Montgomery
/// square-and-multiply). Exponent length is unrestricted (tests sign with it).
pub(crate) fn modexp(sig: &[u8], n_be: &[u8], e_be: &[u8]) -> Result<Vec<u8>, String> {
    let k = n_be.len();
    let s = (k + 3) / 4;
    let n = limbs(n_be, s);
    let x = limbs(sig, s);
    if geq(&x, &n) {
        return Err("RSA signature out of range".into());
    }
    // -n⁻¹ mod 2^32 via Newton iteration.
    let mut inv = 1u32;
    for _ in 0..5 {
        inv = inv.wrapping_mul(2u32.wrapping_sub(n[0].wrapping_mul(inv)));
    }
    let n0inv = inv.wrapping_neg();
    // R² mod n by repeated doubling of 1.
    let mut r2 = vec![0u32; s];
    r2[0] = 1;
    for _ in 0..(64 * s) {
        let mut carry = 0u32;
        for l in r2.iter_mut() {
            let nc = *l >> 31;
            *l = *l << 1 | carry;
            carry = nc;
        }
        if carry != 0 || geq(&r2, &n) {
            sub_in_place(&mut r2, &n);
        }
    }
    let mut one = vec![0u32; s];
    one[0] = 1;
    let xm = mont_mul(&x, &r2, &n, n0inv);
    let mut acc = mont_mul(&one, &r2, &n, n0inv);
    let mut started = false;
    for byte in e_be {
        for bit in (0..8).rev() {
            if started {
                acc = mont_mul(&acc, &acc, &n, n0inv);
            }
            if byte >> bit & 1 == 1 {
                acc = mont_mul(&acc, &xm, &n, n0inv);
                started = true;
            }
        }
    }
    let r = mont_mul(&acc, &one, &n, n0inv);
    let mut out = vec![0u8; k];
    for i in 0..k {
        out[k - 1 - i] = (r[i / 4] >> (8 * (i % 4))) as u8;
    }
    Ok(out)
}

/// RSASSA-PKCS1-v1_5 verification with SHA-256 (JWS `RS256`), RFC 8017 §8.2.2: the
/// expected encoded message is rebuilt and compared in full (no ASN.1 parsing).
pub fn rs256_verify(n_be: &[u8], e_be: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    const PREFIX: [u8; 19] = [
        0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01, 0x05, 0x00, 0x04, 0x20,
    ];
    let em = match rsa_public(sig, n_be, e_be) {
        Ok(v) => v,
        Err(_) => return false,
    };
    let k = em.len();
    let t_len = PREFIX.len() + 32;
    if k < t_len + 11 {
        return false;
    }
    let mut want = vec![0xffu8; k];
    want[0] = 0;
    want[1] = 1;
    want[k - t_len - 1] = 0;
    want[k - t_len..k - 32].copy_from_slice(&PREFIX);
    want[k - 32..].copy_from_slice(&sha256(msg));
    em == want
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{:02x}", x)).collect()
    }

    #[test]
    fn sha256_vectors() {
        assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let m = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(hex(&sha256(m)), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        let big = vec![b'a'; 1_000_000];
        assert_eq!(hex(&sha256(&big)), "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0");
    }

    #[test]
    fn base64url_roundtrip() {
        for n in 0..40 {
            let v: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(b64url_decode(&b64url(&v)).unwrap(), v);
        }
        assert_eq!(b64url(b"\xfb\xff"), "-_8");
        assert_eq!(b64url_decode("AQAB").unwrap(), vec![1, 0, 1]);
        assert!(b64url_decode("A").is_none());
        assert!(b64url_decode("a.b").is_none());
    }

    #[test]
    fn randomness_shapes() {
        let a = random_token().unwrap();
        assert_eq!(a.len(), 43);
        assert_ne!(a, random_token().unwrap());
        let u = random_urn_uuid().unwrap();
        assert!(u.starts_with("urn:uuid:") && u.len() == 45 && &u[23..24] == "4", "{}", u);
    }
}
