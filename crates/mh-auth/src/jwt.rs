//! Unverified JWT payload decoding (tokens are received directly from the OAuth token
//! endpoint over TLS). Extracts standard identity claims (`email`, `name`, `exp`, `sub`)
//! plus OpenAI's `https://api.openai.com/auth` namespace (`chatgpt_account_id`,
//! `chatgpt_plan_type`, `chatgpt_user_id`).

use crate::crypto::b64url_decode;
use crate::error::{Error, Result};
use mh_core::json::Json;

pub const OPENAI_AUTH_NAMESPACE: &str = "https://api.openai.com/auth";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OpenAiAuthClaims {
    pub chatgpt_account_id: Option<String>,
    pub chatgpt_plan_type: Option<String>,
    pub chatgpt_user_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JwtClaims {
    pub email: Option<String>,
    pub name: Option<String>,
    /// Expiration time in Unix seconds.
    pub exp: Option<u64>,
    pub sub: Option<String>,
    pub openai_auth: Option<OpenAiAuthClaims>,
    pub raw: Json,
}

/// Base64url-decode the middle segment of a JWT and parse it as JSON without signature verification.
pub fn decode_payload(token: &str) -> Result<Json> {
    let mut parts = token.split('.');
    let _header = parts.next();
    let payload = parts.next().ok_or_else(|| Error::new("invalid_jwt", "token is not a JWT"))?;
    if payload.is_empty() {
        return Err(Error::new("invalid_jwt", "empty JWT payload"));
    }
    let bytes = b64url_decode(payload).ok_or_else(|| Error::new("invalid_jwt", "invalid base64url in JWT payload"))?;
    let text = String::from_utf8(bytes).map_err(|_| Error::new("invalid_jwt", "JWT payload is not valid UTF-8"))?;
    let j = Json::parse(&text).map_err(|e| Error::new("invalid_jwt", format!("JWT payload JSON: {}", e)))?;
    if !j.is_obj() {
        return Err(Error::new("invalid_jwt", "JWT payload is not a JSON object"));
    }
    Ok(j)
}

fn non_empty_str(j: &Json, k: &str) -> Option<String> {
    j.str(k).map(str::trim).filter(|s| !s.is_empty()).map(String::from)
}

/// Extract standard claims and OpenAI auth namespace claims from a JWT.
pub fn parse_claims(token: &str) -> Result<JwtClaims> {
    let raw = decode_payload(token)?;
    let exp = raw.num("exp").filter(|n| *n > 0.0).map(|n| n as u64);
    let openai_auth = raw.get(OPENAI_AUTH_NAMESPACE).filter(|v| v.is_obj()).map(|auth| OpenAiAuthClaims {
        chatgpt_account_id: non_empty_str(auth, "chatgpt_account_id"),
        chatgpt_plan_type: non_empty_str(auth, "chatgpt_plan_type"),
        chatgpt_user_id: non_empty_str(auth, "chatgpt_user_id"),
    });
    Ok(JwtClaims {
        email: non_empty_str(&raw, "email"),
        name: non_empty_str(&raw, "name"),
        exp,
        sub: non_empty_str(&raw, "sub"),
        openai_auth,
        raw,
    })
}

/// Return the first positive `exp` (Unix seconds) found across the provided JWTs.
pub fn expiry_from_tokens(tokens: &[&str]) -> Option<u64> {
    for t in tokens {
        if t.is_empty() {
            continue;
        }
        if let Ok(c) = parse_claims(t) {
            if let Some(exp) = c.exp {
                return Some(exp);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::b64url;

    fn make_jwt(payload: &Json) -> String {
        let h = b64url(b"{\"alg\":\"RS256\",\"typ\":\"JWT\"}");
        let p = b64url(payload.to_string().as_bytes());
        format!("{}.{}.sig", h, p)
    }

    #[test]
    fn extracts_standard_and_openai_claims() {
        let auth = Json::obj()
            .with("chatgpt_account_id", "acct-ws-123")
            .with("chatgpt_plan_type", "plus")
            .with("chatgpt_user_id", "user-person-456");
        let payload = Json::obj()
            .with("email", "alice@example.com")
            .with("name", "Alice")
            .with("sub", "auth0|alice")
            .with("exp", 1800000000u64)
            .with(OPENAI_AUTH_NAMESPACE, auth);
        let tok = make_jwt(&payload);
        let c = parse_claims(&tok).unwrap();
        assert_eq!(c.email.as_deref(), Some("alice@example.com"));
        assert_eq!(c.name.as_deref(), Some("Alice"));
        assert_eq!(c.sub.as_deref(), Some("auth0|alice"));
        assert_eq!(c.exp, Some(1800000000));
        let oa = c.openai_auth.unwrap();
        assert_eq!(oa.chatgpt_account_id.as_deref(), Some("acct-ws-123"));
        assert_eq!(oa.chatgpt_plan_type.as_deref(), Some("plus"));
        assert_eq!(oa.chatgpt_user_id.as_deref(), Some("user-person-456"));
        assert_eq!(expiry_from_tokens(&["not-a-jwt", &tok]), Some(1800000000));
    }

    #[test]
    fn rejects_malformed_jwt() {
        assert!(parse_claims("only-one-part").is_err());
        assert!(parse_claims("hdr.!!!.sig").is_err());
        assert!(parse_claims(&format!("hdr.{}.sig", b64url(b"[]"))).is_err());
    }
}
