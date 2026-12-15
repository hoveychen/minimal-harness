//! ID-token verification: RS256 signature against the issuer's published JWKS, then the
//! claim checks from "Registration and sign-in" §4 (iss, aud = issued client id, exp, nonce, sub).

use crate::crypto::{b64url_decode, rs256_verify};
use crate::error::{Error, Result};
use crate::json::Json;

pub const ISSUER: &str = "https://auth.openai.com";
/// Allowed clock skew in seconds for `exp`/`iat`/`nbf`.
pub const LEEWAY: u64 = 30;

#[derive(Clone, Debug, PartialEq)]
pub struct Jwk {
    pub kid: Option<String>,
    pub n: Vec<u8>,
    pub e: Vec<u8>,
}

/// RSA signing keys from a JWKS document (`{"keys":[…]}`); non-RSA / encryption keys are skipped.
pub fn parse_jwks(doc: &Json) -> Result<Vec<Jwk>> {
    let keys = doc.get("keys").and_then(|k| k.as_arr()).ok_or_else(|| bad_jwks("missing keys array"))?;
    let mut out = Vec::new();
    for k in keys {
        if k.str("kty") != Some("RSA") || k.str("use").map_or(false, |u| u != "sig") || k.str("alg").map_or(false, |a| a != "RS256") {
            continue;
        }
        let (Some(n), Some(e)) = (k.str("n").and_then(b64url_decode), k.str("e").and_then(b64url_decode)) else {
            continue;
        };
        out.push(Jwk { kid: k.str("kid").map(String::from), n, e });
    }
    if out.is_empty() {
        return Err(bad_jwks("no usable RS256 keys"));
    }
    Ok(out)
}

fn bad_jwks(m: &str) -> Error {
    Error::new("identity_verification_unavailable", format!("JWKS: {}", m))
}

fn invalid(m: impl Into<String>) -> Error {
    Error::new("invalid_id_token", m)
}

/// Decode a JWT segment to JSON without verifying anything.
pub fn decode_part(seg: &str) -> Result<Json> {
    let raw = b64url_decode(seg).ok_or_else(|| invalid("bad base64url segment"))?;
    let s = String::from_utf8(raw).map_err(|_| invalid("segment is not UTF-8"))?;
    Json::parse(&s).map_err(|e| invalid(format!("segment is not JSON: {}", e)))
}

pub struct Expect<'a> {
    pub client_id: &'a str,
    /// Nonce saved for this authorization attempt; `None` on refresh (no nonce is sent).
    pub nonce: Option<&'a str>,
    pub now: u64,
}

/// Verify signature + claims and return the payload.
pub fn verify_id_token(token: &str, keys: &[Jwk], ex: &Expect) -> Result<Json> {
    let mut parts = token.split('.');
    let (Some(h), Some(p), Some(s), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(invalid("not a compact JWS"));
    };
    let header = decode_part(h)?;
    if header.str("alg") != Some("RS256") {
        return Err(invalid(format!("unexpected alg {:?}", header.str("alg"))));
    }
    let sig = b64url_decode(s).ok_or_else(|| invalid("bad signature encoding"))?;
    let signed = &token[..h.len() + 1 + p.len()];
    let kid = header.str("kid");
    let ok = keys
        .iter()
        .filter(|k| kid.is_none() || k.kid.is_none() || k.kid.as_deref() == kid)
        .any(|k| rs256_verify(&k.n, &k.e, signed.as_bytes(), &sig));
    if !ok {
        return Err(invalid("signature verification failed"));
    }
    let c = decode_part(p)?;
    check_claims(&c, ex)?;
    Ok(c)
}

fn check_claims(c: &Json, ex: &Expect) -> Result<()> {
    if c.str("iss") != Some(ISSUER) {
        return Err(invalid(format!("issuer {:?}", c.str("iss"))));
    }
    let aud_ok = match c.get("aud") {
        Some(Json::Str(a)) => a == ex.client_id,
        Some(Json::Arr(a)) => {
            a.iter().any(|x| x.as_str() == Some(ex.client_id)) && (a.len() == 1 || c.str("azp") == Some(ex.client_id))
        }
        _ => false,
    };
    if !aud_ok {
        return Err(invalid("audience does not match the issued client id"));
    }
    if let Some(azp) = c.get("azp") {
        if azp.as_str() != Some(ex.client_id) {
            return Err(invalid("azp does not match the issued client id"));
        }
    }
    let exp = c.num("exp").ok_or_else(|| invalid("missing exp"))?;
    if exp + (LEEWAY as f64) <= ex.now as f64 {
        return Err(invalid("ID token expired"));
    }
    let iat = c.num("iat").ok_or_else(|| invalid("missing iat"))?;
    if iat > (ex.now + LEEWAY) as f64 {
        return Err(invalid("ID token issued in the future"));
    }
    if let Some(nbf) = c.num("nbf") {
        if nbf > (ex.now + LEEWAY) as f64 {
            return Err(invalid("ID token not yet valid"));
        }
    }
    if c.str("sub").map_or(true, |s| s.is_empty()) {
        return Err(invalid("missing sub"));
    }
    if let Some(n) = ex.nonce {
        if c.str("nonce") != Some(n) {
            return Err(invalid("nonce mismatch"));
        }
    }
    Ok(())
}
