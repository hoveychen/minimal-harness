//! SecureTransport backend (deprecated by Apple but still shipped; TLS <= 1.2).

use std::ffi::c_void;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;

type OSStatus = i32;
type Ctx = *mut c_void;
type ReadFn = extern "C" fn(*const c_void, *mut c_void, *mut usize) -> OSStatus;
type WriteFn = extern "C" fn(*const c_void, *const c_void, *mut usize) -> OSStatus;

const WOULD_BLOCK: OSStatus = -9803; // errSSLWouldBlock
const CLOSED_GRACEFUL: OSStatus = -9805; // errSSLClosedGraceful
const CLOSED_NO_NOTIFY: OSStatus = -9816; // errSSLClosedNoNotify
const IO_ERR: OSStatus = -36; // ioErr

#[link(name = "Security", kind = "framework")]
extern "C" {
    fn SSLCreateContext(alloc: *const c_void, side: i32, kind: i32) -> Ctx;
    fn SSLSetIOFuncs(ctx: Ctx, read: ReadFn, write: WriteFn) -> OSStatus;
    fn SSLSetConnection(ctx: Ctx, conn: *const c_void) -> OSStatus;
    fn SSLSetPeerDomainName(ctx: Ctx, name: *const u8, len: usize) -> OSStatus;
    fn SSLHandshake(ctx: Ctx) -> OSStatus;
    fn SSLRead(ctx: Ctx, data: *mut c_void, len: usize, done: *mut usize) -> OSStatus;
    fn SSLWrite(ctx: Ctx, data: *const c_void, len: usize, done: *mut usize) -> OSStatus;
    fn SSLClose(ctx: Ctx) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: *const c_void);
}

/// State handed to the IO callbacks; boxed so its address is stable.
struct Conn {
    tcp: TcpStream,
    err: Option<io::Error>,
}

pub struct Stream {
    ctx: Ctx,
    conn: Box<Conn>,
}

// The SSLContext is only touched through `&mut Stream`.
unsafe impl Send for Stream {}

fn timeout(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Fill the whole buffer (SecureTransport asks for exact record sizes).
extern "C" fn read_cb(conn: *const c_void, data: *mut c_void, len: *mut usize) -> OSStatus {
    let c = unsafe { &mut *(conn as *mut Conn) };
    let buf = unsafe { std::slice::from_raw_parts_mut(data as *mut u8, *len) };
    let mut n = 0;
    let st = loop {
        if n == buf.len() {
            break 0;
        }
        match c.tcp.read(&mut buf[n..]) {
            Ok(0) => break CLOSED_NO_NOTIFY,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                let s = if timeout(&e) { WOULD_BLOCK } else { IO_ERR };
                c.err = Some(e);
                break s;
            }
        }
    };
    unsafe { *len = n };
    st
}

extern "C" fn write_cb(conn: *const c_void, data: *const c_void, len: *mut usize) -> OSStatus {
    let c = unsafe { &mut *(conn as *mut Conn) };
    let buf = unsafe { std::slice::from_raw_parts(data as *const u8, *len) };
    let mut n = 0;
    let st = loop {
        if n == buf.len() {
            break 0;
        }
        match c.tcp.write(&buf[n..]) {
            Ok(0) => break IO_ERR,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                let s = if timeout(&e) { WOULD_BLOCK } else { IO_ERR };
                c.err = Some(e);
                break s;
            }
        }
    };
    unsafe { *len = n };
    st
}

impl Stream {
    /// Turn a failing status into an io::Error, preferring the socket error
    /// captured by a callback.
    fn fail(&mut self, what: &str, st: OSStatus) -> io::Error {
        match self.conn.err.take() {
            Some(e) if timeout(&e) => io::Error::new(ErrorKind::TimedOut, e),
            Some(e) => e,
            None => {
                let why = match st {
                    -9807 => ": certificate chain invalid",
                    -9808 => ": bad certificate",
                    -9812 | -9813 => ": untrusted root certificate",
                    -9814 => ": certificate expired",
                    -9843 => ": host name mismatch",
                    _ => "",
                };
                crate::err(format!("TLS {what} failed (OSStatus {st}{why})"))
            }
        }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut n = 0;
        let st = unsafe { SSLRead(self.ctx, buf.as_mut_ptr().cast(), buf.len(), &mut n) };
        match st {
            _ if n > 0 => {
                self.conn.err = None;
                Ok(n)
            }
            CLOSED_GRACEFUL | CLOSED_NO_NOTIFY => Ok(0),
            _ => Err(self.fail("read", st)),
        }
    }

    pub fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let mut n = 0;
        let st = unsafe { SSLWrite(self.ctx, buf.as_ptr().cast(), buf.len(), &mut n) };
        if n > 0 {
            self.conn.err = None;
            return Ok(n);
        }
        Err(self.fail("write", st))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            SSLClose(self.ctx); // sends close_notify
            CFRelease(self.ctx);
        }
    }
}

pub fn available() -> bool {
    true
}

pub fn connect(tcp: TcpStream, host: &str) -> io::Result<Stream> {
    let ctx = unsafe { SSLCreateContext(std::ptr::null(), 1 /*client*/, 0 /*stream*/) };
    if ctx.is_null() {
        return Err(crate::err("SSLCreateContext failed".into()));
    }
    let mut s = Stream { ctx, conn: Box::new(Conn { tcp, err: None }) };
    let conn = &mut *s.conn as *mut Conn as *const c_void;
    let st = unsafe {
        let mut st = SSLSetIOFuncs(ctx, read_cb, write_cb);
        if st == 0 {
            st = SSLSetConnection(ctx, conn);
        }
        if st == 0 {
            // Enables SNI and host-name verification (chain is verified against
            // the system trust store by default).
            st = SSLSetPeerDomainName(ctx, host.as_ptr(), host.len());
        }
        if st == 0 {
            st = SSLHandshake(ctx);
        }
        st
    };
    if st != 0 {
        return Err(s.fail("handshake", st));
    }
    Ok(s)
}
