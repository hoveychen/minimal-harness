//! Size baseline for `get`: same program shape, plain TCP, no TLS.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let host = args.next().expect("usage: tcp_only <host> [path]");
    let path = args.next().unwrap_or_else(|| "/".into());
    let mut tcp = TcpStream::connect((host.as_str(), 80)).expect("tcp connect");
    tcp.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(15))).unwrap();
    write!(tcp, "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").unwrap();
    let mut resp = Vec::new();
    if let Err(e) = tcp.read_to_end(&mut resp) {
        eprintln!("read error: {e} (kind {:?})", e.kind());
    }
    let text = String::from_utf8_lossy(&resp);
    println!("{}", text.lines().next().unwrap_or("<empty>"));
    println!("({} bytes)", resp.len());
}
