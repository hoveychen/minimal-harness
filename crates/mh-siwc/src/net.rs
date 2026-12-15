//! [`Transport`] over mh-core's HTTP/1.1 client: `https://` on the operating system's TLS stack
//! (mh-core `tls` feature) or through a forward proxy. Redirects are never followed (mh-core does
//! not follow them), as the flow requires.

use crate::transport::{Request, Response, Transport};
use mh_core::http;
use std::time::Duration;

pub struct CoreTransport {
    /// Forward proxy (plain HTTP, absolute-form requests), e.g. `MH_LLM_PROXY`.
    pub proxy: Option<String>,
    /// Read timeout per socket read (a stalled stream fails after this long).
    pub timeout: Duration,
    pub user_agent: String,
}

impl Default for CoreTransport {
    fn default() -> CoreTransport {
        CoreTransport { proxy: None, timeout: Duration::from_secs(300), user_agent: format!("minimal-harness/{}", env!("CARGO_PKG_VERSION")) }
    }
}

impl Transport for CoreTransport {
    fn send(&self, req: Request) -> Result<Response, String> {
        let mut headers: Vec<(&str, String)> = vec![("user-agent", self.user_agent.clone())];
        headers.extend(req.headers.iter().map(|(k, v)| (*k, v.clone())));
        let r = http::send(&http::Request { method: req.method, url: &req.url, headers, body: &req.body, proxy: self.proxy.as_deref(), timeout: self.timeout })?;
        Ok(Response { status: r.status, headers: r.headers, body: Box::new(r.body) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    #[test]
    fn plain_http_roundtrip_streams_the_body() {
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
            let mut body = vec![0u8; 5];
            r.read_exact(&mut body).unwrap();
            let mut w = s;
            w.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n6\r\ndata: \r\n3\r\nok\n\r\n0\r\n\r\n").unwrap();
            (head, String::from_utf8(body).unwrap())
        });
        let t = CoreTransport::default();
        let resp = t
            .send(Request { method: "POST", url: format!("http://127.0.0.1:{}/v1/responses", port), headers: vec![("authorization", "Bearer X".into())], body: b"hello".to_vec() })
            .unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("Content-Type"), Some("text/event-stream"));
        let (_, text) = resp.read_text(1000).unwrap();
        assert_eq!(text, "data: ok\n");
        let (head, body) = srv.join().unwrap();
        assert!(head.starts_with("POST /v1/responses HTTP/1.1\r\n"));
        assert!(head.contains("authorization: Bearer X\r\n") && head.contains("user-agent: minimal-harness/"));
        assert_eq!(body, "hello");
    }
}
