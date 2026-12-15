//! Offline tests against a local TCP listener (no network needed).
use std::io::{ErrorKind, Write};
use std::net::{TcpListener, TcpStream};
use std::time::{Duration, Instant};

fn pair() -> (TcpStream, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let c = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    (c, l.accept().unwrap().0)
}

#[test]
fn handshake_respects_read_timeout() {
    if !mh_tls::available() {
        return;
    }
    let (c, _server) = pair(); // server accepts but never answers
    c.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
    let t = Instant::now();
    let e = mh_tls::connect(c, "localhost").err().expect("must fail");
    assert_eq!(e.kind(), ErrorKind::TimedOut, "{e}");
    assert!(t.elapsed() < Duration::from_secs(5));
}

#[test]
fn handshake_fails_on_garbage_and_eof() {
    if !mh_tls::available() {
        return;
    }
    let (c, mut s) = pair();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    let h = std::thread::spawn(move || {
        let _ = s.write_all(b"HTTP/1.0 400 Bad Request\r\n\r\n");
    });
    assert!(mh_tls::connect(c, "localhost").is_err());
    h.join().unwrap();
}
