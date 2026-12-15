//! TLS client streams on top of the operating system's TLS stack, with no
//! Rust dependencies.
//!
//! * macOS: Security.framework SecureTransport (linked).
//! * Linux: system OpenSSL 3 / 1.1, loaded at runtime with `dlopen`.
//! * Windows: SChannel (SSPI in secur32.dll), linked.
//! * Elsewhere: unsupported (`connect` returns `ErrorKind::Unsupported`).
//!
//! Read/write timeouts are taken from the `TcpStream` (set them before calling
//! [`connect`]); an expired timeout surfaces as `ErrorKind::TimedOut`.

use std::io;
use std::net::TcpStream;

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod imp;

#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod imp;

#[cfg(windows)]
#[path = "windows.rs"]
mod imp;

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
mod imp {
    use std::io;
    pub enum Stream {}
    pub fn available() -> bool {
        false
    }
    pub fn connect(_: std::net::TcpStream, _: &str) -> io::Result<Stream> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "TLS is not supported on this platform"))
    }
    impl Stream {
        pub fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            match *self {}
        }
        pub fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            match *self {}
        }
    }
}

/// A TLS client connection over a `TcpStream`.
pub struct TlsStream(imp::Stream);

/// Perform a TLS handshake on an already connected TCP stream. SNI is set to
/// `host`, and the certificate chain and host name are verified against the
/// system trust store.
pub fn connect(tcp: TcpStream, host: &str) -> io::Result<TlsStream> {
    imp::connect(tcp, host).map(TlsStream)
}

/// Whether a TLS backend is usable on this machine (on Linux: whether
/// libssl could be loaded).
pub fn available() -> bool {
    imp::available()
}

impl io::Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl io::Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[allow(dead_code)]
fn err(msg: String) -> io::Error {
    io::Error::other(msg)
}
