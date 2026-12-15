//! OpenSSL backend, loaded at runtime with dlopen (libssl.so.3, then .so.1.1),
//! so nothing links against -lssl at build time.
#![allow(clippy::missing_transmute_annotations)] // fn types come from the Api fields

use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CStr, CString};
use std::io::{self, ErrorKind};
use std::net::{IpAddr, TcpStream};
use std::os::fd::AsRawFd;
use std::sync::OnceLock;

type P = *mut c_void;

#[link(name = "dl")]
extern "C" {
    fn dlopen(file: *const c_char, mode: c_int) -> P;
    fn dlsym(handle: P, name: *const c_char) -> P;
}

struct Api {
    ctx: P, // shared SSL_CTX, lives for the whole process
    ssl_new: unsafe extern "C" fn(P) -> P,
    ssl_free: unsafe extern "C" fn(P),
    set_fd: unsafe extern "C" fn(P, c_int) -> c_int,
    ctrl: unsafe extern "C" fn(P, c_int, c_long, *const c_char) -> c_long,
    set1_host: unsafe extern "C" fn(P, *const c_char) -> c_int,
    get0_param: unsafe extern "C" fn(P) -> P,
    set1_ip_asc: unsafe extern "C" fn(P, *const c_char) -> c_int,
    connect: unsafe extern "C" fn(P) -> c_int,
    read: unsafe extern "C" fn(P, *mut c_void, c_int) -> c_int,
    write: unsafe extern "C" fn(P, *const c_void, c_int) -> c_int,
    shutdown: unsafe extern "C" fn(P) -> c_int,
    get_error: unsafe extern "C" fn(P, c_int) -> c_int,
    verify_result: unsafe extern "C" fn(P) -> c_long,
    verify_str: unsafe extern "C" fn(c_long) -> *const c_char,
    err_get: unsafe extern "C" fn() -> c_ulong,
    err_str: unsafe extern "C" fn(c_ulong, *mut c_char, usize),
    err_clear: unsafe extern "C" fn(),
}

// SSL_CTX is thread-safe once configured; the rest are plain fn pointers.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

const RTLD_NOW: c_int = 2;
const RTLD_GLOBAL: c_int = 0x100;

macro_rules! sym {
    ($h:expr, $name:literal) => {{
        let p = dlsym($h, concat!($name, "\0").as_ptr().cast());
        if p.is_null() {
            return None;
        }
        std::mem::transmute(p)
    }};
}

unsafe fn load(ssl: &str, crypto: &str) -> Option<Api> {
    let hc = dlopen(crypto.as_ptr().cast(), RTLD_NOW | RTLD_GLOBAL);
    let hs = dlopen(ssl.as_ptr().cast(), RTLD_NOW);
    if hc.is_null() || hs.is_null() {
        return None;
    }
    let method: unsafe extern "C" fn() -> P = sym!(hs, "TLS_client_method");
    let ctx_new: unsafe extern "C" fn(P) -> P = sym!(hs, "SSL_CTX_new");
    let ctx_ctrl: unsafe extern "C" fn(P, c_int, c_long, P) -> c_long = sym!(hs, "SSL_CTX_ctrl");
    let verify_paths: unsafe extern "C" fn(P) -> c_int = sym!(hs, "SSL_CTX_set_default_verify_paths");
    let set_verify: unsafe extern "C" fn(P, c_int, P) = sym!(hs, "SSL_CTX_set_verify");
    let ctx = ctx_new(method());
    if ctx.is_null() {
        return None;
    }
    verify_paths(ctx);
    set_verify(ctx, 1 /*SSL_VERIFY_PEER*/, std::ptr::null_mut());
    ctx_ctrl(ctx, 123 /*SSL_CTRL_SET_MIN_PROTO_VERSION*/, 0x0303 /*TLS1.2*/, std::ptr::null_mut());
    // OpenSSL 3 only: treat EOF without close_notify as a clean EOF.
    let opts = dlsym(hs, c"SSL_CTX_set_options".as_ptr());
    if !opts.is_null() {
        let f: unsafe extern "C" fn(P, u64) -> u64 = std::mem::transmute(opts);
        f(ctx, 1 << 7 /*SSL_OP_IGNORE_UNEXPECTED_EOF*/);
    }
    Some(Api {
        ctx,
        ssl_new: sym!(hs, "SSL_new"),
        ssl_free: sym!(hs, "SSL_free"),
        set_fd: sym!(hs, "SSL_set_fd"),
        ctrl: sym!(hs, "SSL_ctrl"),
        set1_host: sym!(hs, "SSL_set1_host"),
        get0_param: sym!(hs, "SSL_get0_param"),
        set1_ip_asc: sym!(hc, "X509_VERIFY_PARAM_set1_ip_asc"),
        connect: sym!(hs, "SSL_connect"),
        read: sym!(hs, "SSL_read"),
        write: sym!(hs, "SSL_write"),
        shutdown: sym!(hs, "SSL_shutdown"),
        get_error: sym!(hs, "SSL_get_error"),
        verify_result: sym!(hs, "SSL_get_verify_result"),
        verify_str: sym!(hc, "X509_verify_cert_error_string"),
        err_get: sym!(hc, "ERR_get_error"),
        err_str: sym!(hc, "ERR_error_string_n"),
        err_clear: sym!(hc, "ERR_clear_error"),
    })
}

fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        load("libssl.so.3\0", "libcrypto.so.3\0").or_else(|| load("libssl.so.1.1\0", "libcrypto.so.1.1\0"))
    })
    .as_ref()
}

pub fn available() -> bool {
    api().is_some()
}

pub struct Stream {
    a: &'static Api,
    ssl: P,
    ok: bool, // false after a fatal error: no SSL_shutdown then
    _tcp: TcpStream,
}

// The SSL object is only touched through `&mut Stream`.
unsafe impl Send for Stream {}

impl Stream {
    /// Run one SSL_* call and map its result; `Ok(0)` means clean EOF.
    fn call(&mut self, what: &str, f: impl FnOnce(&Api, P) -> c_int) -> io::Result<usize> {
        let a = self.a;
        unsafe {
            (a.err_clear)();
            let r = f(a, self.ssl);
            let os = io::Error::last_os_error();
            if r > 0 {
                return Ok(r as usize);
            }
            match (a.get_error)(self.ssl, r) {
                6 => Ok(0), // SSL_ERROR_ZERO_RETURN: close_notify
                2 | 3 => Err(io::Error::new(ErrorKind::TimedOut, format!("TLS {what} timed out"))),
                5 => {
                    // SSL_ERROR_SYSCALL
                    self.ok = false;
                    match os.raw_os_error() {
                        // r == 0: peer closed without close_notify (OpenSSL 1.1)
                        _ if r == 0 && what == "read" => Ok(0),
                        Some(0) | None => Err(io::Error::new(ErrorKind::UnexpectedEof, "TLS: unexpected EOF")),
                        _ if r == 0 => Err(io::Error::new(ErrorKind::UnexpectedEof, "TLS: unexpected EOF")),
                        _ if matches!(os.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                            Err(io::Error::new(ErrorKind::TimedOut, os))
                        }
                        _ => Err(os),
                    }
                }
                _ => {
                    self.ok = false;
                    let v = (a.verify_result)(self.ssl);
                    let msg = if v != 0 {
                        format!("certificate verify failed: {}", CStr::from_ptr((a.verify_str)(v)).to_string_lossy())
                    } else {
                        let mut b = [0u8; 256];
                        (a.err_str)((a.err_get)(), b.as_mut_ptr().cast(), b.len());
                        CStr::from_bytes_until_nul(&b).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
                    };
                    Err(crate::err(format!("TLS {what} failed: {msg}")))
                }
            }
        }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(c_int::MAX as usize) as c_int;
        self.call("read", |a, s| unsafe { (a.read)(s, buf.as_mut_ptr().cast(), n) })
    }

    pub fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let n = buf.len().min(c_int::MAX as usize) as c_int;
        match self.call("write", |a, s| unsafe { (a.write)(s, buf.as_ptr().cast(), n) })? {
            0 => Err(ErrorKind::WriteZero.into()),
            n => Ok(n),
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            if self.ok {
                (self.a.shutdown)(self.ssl); // send close_notify, don't wait for the reply
            }
            (self.a.ssl_free)(self.ssl);
        }
    }
}

pub fn connect(tcp: TcpStream, host: &str) -> io::Result<Stream> {
    let a = api().ok_or_else(|| io::Error::new(ErrorKind::Unsupported, "libssl (OpenSSL 3 / 1.1) not found"))?;
    let h = CString::new(host).map_err(|_| io::Error::from(ErrorKind::InvalidInput))?;
    let ssl = unsafe { (a.ssl_new)(a.ctx) };
    if ssl.is_null() {
        return Err(crate::err("SSL_new failed".into()));
    }
    let mut s = Stream { a, ssl, ok: false, _tcp: tcp };
    let set = unsafe {
        (a.set_fd)(ssl, s._tcp.as_raw_fd()) == 1
            && if host.parse::<IpAddr>().is_ok() {
                (a.set1_ip_asc)((a.get0_param)(ssl), h.as_ptr()) == 1
            } else {
                // SSL_CTRL_SET_TLSEXT_HOSTNAME (SNI) + host-name verification
                (a.ctrl)(ssl, 55, 0, h.as_ptr()) == 1 && (a.set1_host)(ssl, h.as_ptr()) == 1
            }
    };
    if !set {
        return Err(crate::err("TLS setup failed".into()));
    }
    match s.call("handshake", |a, s| unsafe { (a.connect)(s) })? {
        0 => Err(io::Error::new(ErrorKind::UnexpectedEof, "TLS handshake: connection closed")),
        _ => {
            s.ok = true;
            Ok(s)
        }
    }
}
