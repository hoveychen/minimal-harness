//! HTTP/1.1 client. Plain HTTP always; `https://` either through a configured forward proxy (the
//! request goes in absolute form, `GET https://host/path HTTP/1.1`, and the proxy does TLS upstream)
//! or, with the `tls` feature, directly over the operating system's TLS stack (`mh-tls`).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

pub struct Url {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

pub fn parse_url(u: &str) -> Result<Url, String> {
    let (scheme, rest) = u.split_once("://").ok_or_else(|| format!("invalid URL: {}", u))?;
    let scheme = scheme.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported URL scheme: {}", scheme));
    }
    let (auth, path) = match rest.find(|c| c == '/' || c == '?' || c == '#') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let auth = auth.rsplit('@').next().unwrap_or(auth);
    let mut path = path.split('#').next().unwrap_or("/").to_string();
    if path.starts_with('?') {
        path.insert(0, '/');
    }
    if path.is_empty() {
        path = "/".into();
    }
    let def = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if auth.starts_with('[') {
        let end = auth.find(']').ok_or("invalid IPv6 host")?;
        let h = &auth[1..end];
        let p = auth[end + 1..].strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(def);
        (h.to_string(), p)
    } else {
        match auth.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().map_err(|_| "invalid port")?),
            None => (auth.to_string(), def),
        }
    };
    if host.is_empty() {
        return Err(format!("invalid URL: {}", u));
    }
    Ok(Url { scheme, host, port, path })
}

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Body,
}

impl Response {
    pub fn header(&self, k: &str) -> Option<&str> {
        self.headers.iter().find(|h| h.0.eq_ignore_ascii_case(k)).map(|h| h.1.as_str())
    }
    pub fn read_all(mut self, limit: usize) -> io::Result<Vec<u8>> {
        let mut v = Vec::new();
        (&mut self.body).take(limit as u64).read_to_end(&mut v)?;
        Ok(v)
    }
}

enum Mode {
    Length(u64),
    Chunked { left: u64, done: bool },
    Close,
}

/// A connection: plain TCP, or TLS over it.
pub enum Conn {
    Tcp(TcpStream),
    #[cfg(feature = "tls")]
    Tls(mh_tls::TlsStream),
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Tcp(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Conn::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Tcp(s) => s.write(buf),
            #[cfg(feature = "tls")]
            Conn::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Tcp(s) => s.flush(),
            #[cfg(feature = "tls")]
            Conn::Tls(s) => s.flush(),
        }
    }
}

/// Is `https://` reachable without a proxy in this build?
pub fn tls_available() -> bool {
    #[cfg(feature = "tls")]
    {
        mh_tls::available()
    }
    #[cfg(not(feature = "tls"))]
    {
        false
    }
}

pub struct Body {
    r: BufReader<Conn>,
    mode: Mode,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.mode {
            Mode::Length(n) => {
                if *n == 0 {
                    return Ok(0);
                }
                let m = (buf.len() as u64).min(*n) as usize;
                let k = self.r.read(&mut buf[..m])?;
                *n -= k as u64;
                Ok(k)
            }
            Mode::Close => self.r.read(buf),
            Mode::Chunked { left, done } => {
                if *done {
                    return Ok(0);
                }
                if *left == 0 {
                    let mut line = String::new();
                    self.r.read_line(&mut line)?;
                    if line.trim().is_empty() {
                        line.clear();
                        self.r.read_line(&mut line)?;
                    }
                    let sz = line.trim().split(';').next().unwrap_or("");
                    let n = u64::from_str_radix(sz, 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
                    if n == 0 {
                        // trailers
                        loop {
                            line.clear();
                            if self.r.read_line(&mut line)? == 0 || line.trim().is_empty() {
                                break;
                            }
                        }
                        *done = true;
                        return Ok(0);
                    }
                    *left = n;
                }
                let m = (buf.len() as u64).min(*left) as usize;
                let k = self.r.read(&mut buf[..m])?;
                if k == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunk"));
                }
                *left -= k as u64;
                if *left == 0 {
                    let mut crlf = [0u8; 2];
                    self.r.read_exact(&mut crlf)?;
                }
                Ok(k)
            }
        }
    }
}

pub struct Request<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: Vec<(&'a str, String)>,
    pub body: &'a [u8],
    pub proxy: Option<&'a str>,
    pub timeout: Duration,
}

fn connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::NotFound, format!("cannot resolve {}", host));
    for a in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&a, Duration::from_secs(15)) {
            Ok(s) => {
                s.set_read_timeout(Some(timeout))?;
                s.set_write_timeout(Some(Duration::from_secs(60)))?;
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = e,
        }
    }
    Err(last)
}

pub fn send(req: &Request) -> Result<Response, String> {
    let u = parse_url(req.url)?;
    let proxy = req.proxy.filter(|p| !p.is_empty());
    let (mut stream, target) = match proxy {
        Some(p) => {
            let pu = parse_url(p)?;
            let s = connect(&pu.host, pu.port, req.timeout).map_err(|e| format!("proxy {} connect failed: {}", p, e))?;
            (Conn::Tcp(s), req.url.split('#').next().unwrap_or(req.url).to_string())
        }
        None => {
            if u.scheme == "https" && !tls_available() {
                return Err(format!(
                    "{}: https is not supported without a forward proxy (this build has no TLS; configure a proxy)",
                    req.url
                ));
            }
            let s = connect(&u.host, u.port, req.timeout).map_err(|e| format!("connect {}:{} failed: {}", u.host, u.port, e))?;
            let c = if u.scheme == "https" { tls(s, &u.host)? } else { Conn::Tcp(s) };
            (c, u.path.clone())
        }
    };
    let host_hdr = if (u.scheme == "http" && u.port == 80) || (u.scheme == "https" && u.port == 443) {
        u.host.clone()
    } else {
        format!("{}:{}", u.host, u.port)
    };
    let mut head = format!("{} {} HTTP/1.1\r\nhost: {}\r\nconnection: close\r\n", req.method, target, host_hdr);
    for (k, v) in &req.headers {
        head.push_str(k);
        head.push_str(": ");
        head.push_str(v);
        head.push_str("\r\n");
    }
    if !req.body.is_empty() || req.method == "POST" {
        head.push_str(&format!("content-length: {}\r\n", req.body.len()));
    }
    head.push_str("\r\n");
    // one write for small requests: TLS records and TCP segments stay few
    let mut all = head.into_bytes();
    all.extend_from_slice(req.body);
    stream.write_all(&all).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut r = BufReader::with_capacity(16 * 1024, stream);
    loop {
        let (status, headers) = read_head(&mut r).map_err(|e| format!("reading response from {}: {}", u.host, e))?;
        if status == 100 {
            continue;
        }
        let get = |k: &str| headers.iter().find(|h| h.0.eq_ignore_ascii_case(k)).map(|h| h.1.clone());
        let mode = if get("transfer-encoding").map(|v| v.to_ascii_lowercase().contains("chunked")).unwrap_or(false) {
            Mode::Chunked { left: 0, done: false }
        } else if let Some(n) = get("content-length").and_then(|v| v.trim().parse().ok()) {
            Mode::Length(n)
        } else if status == 204 || status == 304 || req.method == "HEAD" {
            Mode::Length(0)
        } else {
            Mode::Close
        };
        return Ok(Response { status, headers, body: Body { r, mode } });
    }
}

#[cfg(feature = "tls")]
fn tls(s: TcpStream, host: &str) -> Result<Conn, String> {
    mh_tls::connect(s, host).map(Conn::Tls).map_err(|e| format!("TLS handshake with {} failed: {}", host, e))
}

#[cfg(not(feature = "tls"))]
fn tls(_: TcpStream, host: &str) -> Result<Conn, String> {
    Err(format!("{}: this build has no TLS", host))
}

pub fn read_head<R: BufRead>(r: &mut R) -> io::Result<(u16, Vec<(String, String)>)> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed"));
    }
    let status = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("bad status line: {:?}", line.trim())))?;
    let headers = read_headers(r)?;
    Ok((status, headers))
}

pub fn read_headers<R: BufRead>(r: &mut R) -> io::Result<Vec<(String, String)>> {
    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            break;
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        if headers.len() > 200 {
            break;
        }
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn urls() {
        let u = parse_url("http://172.28.199.1:8080/anthropic").unwrap();
        assert_eq!((u.host.as_str(), u.port, u.path.as_str()), ("172.28.199.1", 8080, "/anthropic"));
        let u = parse_url("https://example.com?q=1#x").unwrap();
        assert_eq!((u.port, u.path.as_str()), (443, "/?q=1"));
    }
}
