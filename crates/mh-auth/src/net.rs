//! Default [`Transport`] implementation over `mh_core::http`.

use crate::transport::{Request, Response, Transport};
use mh_core::http;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct CoreTransport {
    /// Optional forward proxy URL (e.g. `MH_LLM_PROXY`).
    pub proxy: Option<String>,
    /// Per-read socket timeout.
    pub timeout: Duration,
    /// Default `User-Agent` header when the request does not set one.
    pub user_agent: String,
}

impl Default for CoreTransport {
    fn default() -> CoreTransport {
        CoreTransport {
            proxy: None,
            timeout: Duration::from_secs(60),
            user_agent: format!("minimal-harness/{}", env!("CARGO_PKG_VERSION")),
        }
    }
}

impl CoreTransport {
    /// Build a transport with optional proxy and User-Agent overrides
    /// (falling back to `MH_LLM_PROXY` and `MH_USER_AGENT` env vars).
    pub fn from_env(proxy: Option<String>, user_agent: Option<String>) -> CoreTransport {
        let proxy = proxy.or_else(|| std::env::var("MH_LLM_PROXY").ok().filter(|v| !v.is_empty()));
        let mut t = CoreTransport { proxy, ..Default::default() };
        let ua = user_agent.or_else(|| std::env::var("MH_USER_AGENT").ok().filter(|v| !v.is_empty()));
        if let Some(ua) = ua {
            t.user_agent = ua;
        }
        t
    }
}

impl Transport for CoreTransport {
    fn send(&self, req: Request) -> Result<Response, String> {
        let has_ua = req.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
        let mut headers: Vec<(&str, String)> = Vec::with_capacity(req.headers.len() + 1);
        if !has_ua {
            headers.push(("user-agent", self.user_agent.clone()));
        }
        headers.extend(req.headers.iter().map(|(k, v)| (k.as_str(), v.clone())));
        let r = http::send(&http::Request {
            method: req.method,
            url: &req.url,
            headers,
            body: &req.body,
            proxy: self.proxy.as_deref(),
            timeout: self.timeout,
        })?;
        Ok(Response { status: r.status, headers: r.headers, body: Box::new(r.body) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    #[test]
    fn plain_http_roundtrip_and_user_agent() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (s, _) = l.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut head = String::new();
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line.trim().is_empty() {
                    break;
                }
                head.push_str(&line);
            }
            let mut body = vec![0u8; 2];
            r.read_exact(&mut body).unwrap();
            let mut w = s;
            w.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 9\r\n\r\n{\"ok\":1}\n")
                .unwrap();
            (head, String::from_utf8(body).unwrap())
        });
        let mut t = CoreTransport::default();
        t.user_agent = "custom-ua/1.0".into();
        let resp = t
            .send(Request {
                method: "POST",
                url: format!("http://127.0.0.1:{}/token", port),
                headers: vec![("content-type".into(), "application/json".into())],
                body: b"{}".to_vec(),
            })
            .unwrap();
        assert_eq!(resp.status, 200);
        let (_, text) = resp.read_text(1024).unwrap();
        assert_eq!(text.trim(), "{\"ok\":1}");
        let (head, body) = srv.join().unwrap();
        assert!(head.to_ascii_lowercase().contains("user-agent: custom-ua/1.0\r\n"));
        assert_eq!(body, "{}");
    }
}
