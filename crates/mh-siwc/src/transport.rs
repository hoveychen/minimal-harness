//! Injected HTTP transport. The crate never opens outbound connections itself; the host
//! (mh-core's HTTP/TLS client, or a mock in tests) implements [`Transport`].

use crate::error::{Error, Result};
use crate::json::Json;
use std::io::Read;

pub struct Request {
    pub method: &'static str,
    pub url: String,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    /// Streamed body (SSE is consumed incrementally).
    pub body: Box<dyn Read + Send>,
}

impl Response {
    pub fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|h| h.0.eq_ignore_ascii_case(k)).map(|h| h.1.as_str())
    }
    pub fn read_text(mut self, limit: usize) -> Result<(u16, String)> {
        let mut v = Vec::new();
        (&mut self.body).take(limit as u64).read_to_end(&mut v).map_err(|e| Error::net(e.to_string()))?;
        Ok((self.status, String::from_utf8_lossy(&v).into_owned()))
    }
}

pub trait Transport: Send + Sync {
    /// Perform one request. Must not follow redirects (the devkit uses `redirect: "error"`).
    fn send(&self, req: Request) -> std::result::Result<Response, String>;
}

pub(crate) fn send(t: &dyn Transport, req: Request) -> Result<Response> {
    t.send(req).map_err(Error::net)
}

/// Send and parse a JSON body (any status); bodies are capped at 4 MiB.
pub(crate) fn send_json(t: &dyn Transport, req: Request) -> Result<(u16, Json, String)> {
    let (status, text) = send(t, req)?.read_text(4 << 20)?;
    let j = Json::parse(&text).unwrap_or(Json::Null);
    Ok((status, j, text))
}

// ---------------------------------------------------------------- encoding helpers

/// RFC 3986 percent-encoding of everything except unreserved characters.
pub fn pct(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{:02X}", b));
        }
    }
    o
}

/// `application/x-www-form-urlencoded` / query string from ordered pairs.
pub fn form(pairs: &[(&str, &str)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", pct(k), pct(v))).collect::<Vec<_>>().join("&")
}

fn unhex(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

pub fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut o = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => o.push(b' '),
            b'%' if i + 2 < b.len() => {
                match (unhex(b[i + 1]), unhex(b[i + 2])) {
                    (Some(h), Some(l)) => {
                        o.push(h << 4 | l);
                        i += 2;
                    }
                    _ => o.push(b'%'),
                }
            }
            c => o.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&o).into_owned()
}

/// Parse a query string into ordered (key, value) pairs, keeping duplicates.
pub fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (pct_decode(k), pct_decode(v)),
            None => (pct_decode(p), String::new()),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn query_roundtrip() {
        let q = form(&[("a b", "x+y/z"), ("e", "u@ex.com"), ("k", "")]);
        assert_eq!(q, "a%20b=x%2By%2Fz&e=u%40ex.com&k=");
        let p = parse_query(&q);
        assert_eq!(p[0], ("a b".into(), "x+y/z".into()));
        assert_eq!(p[1].1, "u@ex.com");
        assert_eq!(parse_query("scope=a+b&x=%zz&y=%4")[0].1, "a b");
        assert_eq!(parse_query("x=%zz")[0].1, "%zz");
        assert_eq!(parse_query("y=%4")[0].1, "%4");
        assert_eq!(parse_query("y=%41")[0].1, "A");
    }
}
