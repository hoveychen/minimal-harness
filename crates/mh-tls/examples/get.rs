//! cargo run -p mh-tls --example get -- <host> [path]
//! HTTPS GET over mh-tls; prints the status line and the response size.
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

fn main() {
    let mut args = std::env::args().skip(1);
    let host = args.next().expect("usage: get <host> [path]");
    let path = args.next().unwrap_or_else(|| "/".into());
    if !mh_tls::available() {
        eprintln!("no TLS backend available");
        std::process::exit(2);
    }
    let tcp = TcpStream::connect((host.as_str(), 443)).expect("tcp connect");
    tcp.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    tcp.set_write_timeout(Some(Duration::from_secs(15))).unwrap();
    let mut tls = match mh_tls::connect(tcp, &host) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("handshake error: {e} (kind {:?})", e.kind());
            std::process::exit(1);
        }
    };
    write!(tls, "GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").unwrap();
    let mut resp = Vec::new();
    if let Err(e) = tls.read_to_end(&mut resp) {
        eprintln!("read error: {e} (kind {:?})", e.kind());
    }
    let text = String::from_utf8_lossy(&resp);
    println!("{}", text.lines().next().unwrap_or("<empty>"));
    println!("({} bytes)", resp.len());
}
