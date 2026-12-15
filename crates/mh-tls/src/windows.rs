//! SChannel backend (SSPI, secur32.dll), declared by hand: no windows-sys.
//!
//! The server certificate is validated by hand after the handshake (as native-tls does): crypt32
//! builds the chain against the system trust store and checks it with the SSL policy for the
//! host name. (SChannel's automatic validation would do the same on Windows, but Wine ignores it,
//! so the manual path is the one that can be tested off Windows.) `pszTargetName` sets the SNI. `SCH_CREDENTIALS` is tried first (Windows 10 1809+, allows TLS 1.3), then the older
//! `SCHANNEL_CRED` (TLS <= 1.2). TLS 1.3 post-handshake messages (session tickets, key updates)
//! surface from `DecryptMessage` as `SEC_I_RENEGOTIATE` and are fed back through
//! `InitializeSecurityContextW`.

use std::ffi::c_void;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::ptr::{null, null_mut};

#[repr(C)]
#[derive(Clone, Copy)]
struct Handle {
    lower: usize,
    upper: usize,
}

const NO_HANDLE: Handle = Handle { lower: 0, upper: 0 };

#[repr(C)]
struct SecBuffer {
    len: u32,
    kind: u32,
    ptr: *mut c_void,
}

#[repr(C)]
struct SecBufferDesc {
    version: u32,
    count: u32,
    bufs: *mut SecBuffer,
}

/// SCH_CREDENTIALS (schannel.h, Windows 10 1809+).
#[repr(C)]
struct SchCredentials {
    version: u32,
    cred_format: u32,
    creds: u32,
    pa_cred: *const c_void,
    root_store: *const c_void,
    mappers: u32,
    aph_mappers: *const c_void,
    session_lifespan: u32,
    flags: u32,
    tls_parameters: u32,
    p_tls_parameters: *const c_void,
}

/// SCHANNEL_CRED (legacy).
#[repr(C)]
struct SchannelCred {
    version: u32,
    creds: u32,
    pa_cred: *const c_void,
    root_store: *const c_void,
    mappers: u32,
    aph_mappers: *const c_void,
    supported_algs: u32,
    palg_supported_algs: *const c_void,
    enabled_protocols: u32,
    min_cipher_strength: u32,
    max_cipher_strength: u32,
    session_lifespan: u32,
    flags: u32,
    cred_format: u32,
}

#[repr(C)]
#[derive(Default)]
struct StreamSizes {
    header: u32,
    trailer: u32,
    max_message: u32,
    buffers: u32,
    block_size: u32,
}

#[repr(C)]
struct CertContext {
    encoding: u32,
    encoded: *const u8,
    encoded_len: u32,
    info: *const c_void,
    store: *const c_void,
}

#[repr(C)]
struct ChainPara {
    size: u32,
    usage_type: u32,
    usage_count: u32,
    usage_ids: *const *const u8,
}

#[repr(C)]
struct SslPolicyPara {
    size: u32,
    auth_type: u32,
    checks: u32,
    server_name: *const u16,
}

#[repr(C)]
struct PolicyPara {
    size: u32,
    flags: u32,
    extra: *const c_void,
}

#[repr(C)]
struct PolicyStatus {
    size: u32,
    error: u32,
    chain_index: i32,
    element_index: i32,
    extra: *const c_void,
}

#[link(name = "crypt32")]
extern "system" {
    fn CertGetCertificateChain(
        engine: *const c_void,
        cert: *const CertContext,
        time: *const c_void,
        store: *const c_void,
        para: *const ChainPara,
        flags: u32,
        reserved: *const c_void,
        chain: *mut *const c_void,
    ) -> i32;
    fn CertVerifyCertificateChainPolicy(oid: usize, chain: *const c_void, para: *const PolicyPara, status: *mut PolicyStatus) -> i32;
    fn CertFreeCertificateChain(chain: *const c_void);
    fn CertFreeCertificateContext(cert: *const CertContext) -> i32;
}

#[link(name = "secur32")]
extern "system" {
    fn AcquireCredentialsHandleW(
        principal: *const u16,
        package: *const u16,
        cred_use: u32,
        logon_id: *const c_void,
        auth_data: *const c_void,
        get_key_fn: *const c_void,
        get_key_arg: *const c_void,
        cred: *mut Handle,
        expiry: *mut i64,
    ) -> i32;
    fn InitializeSecurityContextW(
        cred: *const Handle,
        ctx: *const Handle,
        target: *const u16,
        req: u32,
        reserved1: u32,
        data_rep: u32,
        input: *mut SecBufferDesc,
        reserved2: u32,
        new_ctx: *mut Handle,
        output: *mut SecBufferDesc,
        attrs: *mut u32,
        expiry: *mut i64,
    ) -> i32;
    fn QueryContextAttributesW(ctx: *const Handle, attr: u32, buf: *mut c_void) -> i32;
    fn EncryptMessage(ctx: *const Handle, qop: u32, msg: *mut SecBufferDesc, seq: u32) -> i32;
    fn DecryptMessage(ctx: *const Handle, msg: *mut SecBufferDesc, seq: u32, qop: *mut u32) -> i32;
    fn ApplyControlToken(ctx: *const Handle, input: *mut SecBufferDesc) -> i32;
    fn FreeContextBuffer(p: *mut c_void) -> i32;
    fn DeleteSecurityContext(ctx: *const Handle) -> i32;
    fn FreeCredentialsHandle(cred: *const Handle) -> i32;
}

const SEC_E_OK: i32 = 0;
const SEC_I_CONTINUE_NEEDED: i32 = 0x0009_0312;
const SEC_I_CONTEXT_EXPIRED: i32 = 0x0009_0317;
const SEC_I_INCOMPLETE_CREDENTIALS: i32 = 0x0009_0320;
const SEC_I_RENEGOTIATE: i32 = 0x0009_0321;
const SEC_E_INCOMPLETE_MESSAGE: i32 = 0x8009_0318_u32 as i32;

const SECBUFFER_EMPTY: u32 = 0;
const SECBUFFER_DATA: u32 = 1;
const SECBUFFER_TOKEN: u32 = 2;
const SECBUFFER_EXTRA: u32 = 5;
const SECBUFFER_STREAM_TRAILER: u32 = 6;
const SECBUFFER_STREAM_HEADER: u32 = 7;

const SECPKG_CRED_OUTBOUND: u32 = 2;
const SECPKG_ATTR_STREAM_SIZES: u32 = 4;
const SCH_CREDENTIALS_VERSION: u32 = 5;
const SCHANNEL_CRED_VERSION: u32 = 4;
const SCH_CRED_NO_DEFAULT_CREDS: u32 = 0x10;
const SCH_CRED_MANUAL_CRED_VALIDATION: u32 = 0x8;
const SECPKG_ATTR_REMOTE_CERT_CONTEXT: u32 = 0x53;
const CERT_CHAIN_POLICY_SSL: usize = 4;
const AUTHTYPE_SERVER: u32 = 2;
const SERVER_AUTH_OID: &[u8] = b"1.3.6.1.5.5.7.3.1\0";
const SCH_USE_STRONG_CRYPTO: u32 = 0x0040_0000;
const SCHANNEL_SHUTDOWN: u32 = 1;

// ISC_REQ_REPLAY_DETECT | SEQUENCE_DETECT | CONFIDENTIALITY | ALLOCATE_MEMORY | EXTENDED_ERROR | STREAM
const REQ: u32 = 0x4 | 0x8 | 0x10 | 0x100 | 0x4000 | 0x8000;

/// "Microsoft Unified Security Protocol Provider" (UNISP_NAME_W) as UTF-16.
fn unisp() -> Vec<u16> {
    "Microsoft Unified Security Protocol Provider\0".encode_utf16().collect()
}

pub struct Stream {
    tcp: TcpStream,
    cred: Handle,
    ctx: Handle,
    has_ctx: bool,
    host: Vec<u16>,
    sizes: StreamSizes,
    /// Ciphertext received but not yet decrypted.
    enc: Vec<u8>,
    /// Plaintext decrypted but not yet returned, from `pos`.
    plain: Vec<u8>,
    pos: usize,
    eof: bool,
}

fn status_err(what: &str, st: i32) -> io::Error {
    let why = match st as u32 {
        0x8009_0325 | 0x800B_0109 => ": untrusted root certificate",
        0x8009_0328 | 0x800B_0101 => ": certificate expired",
        0x8009_0322 | 0x800B_010F => ": host name mismatch",
        0x8009_0327 => ": certificate unknown",
        0x800B_010A => ": certificate chain incomplete",
        0x8009_6004 => ": bad certificate signature",
        0x8009_0331 => ": no common protocol or cipher suite",
        0x8009_0326 => ": illegal message",
        0x8009_0304 => ": internal error",
        _ => "",
    };
    crate::err(format!("TLS {what} failed (SECURITY_STATUS 0x{:08X}{why})", st as u32))
}

fn io_fail(e: io::Error) -> io::Error {
    if e.kind() == ErrorKind::WouldBlock {
        io::Error::new(ErrorKind::TimedOut, e)
    } else {
        e
    }
}

impl Stream {
    /// Append whatever the socket has to `enc`; false at end of stream.
    fn fill(&mut self) -> io::Result<bool> {
        let n = self.enc.len();
        let want = (self.sizes.header + self.sizes.max_message + self.sizes.trailer).max(16 * 1024 + 512) as usize;
        self.enc.resize(n + want, 0);
        let r = loop {
            match self.tcp.read(&mut self.enc[n..]) {
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                r => break r,
            }
        };
        let k = *r.as_ref().unwrap_or(&0);
        self.enc.truncate(n + k);
        Ok(r.map_err(io_fail)? > 0)
    }

    fn send(&mut self, b: &[u8]) -> io::Result<()> {
        self.tcp.write_all(b).map_err(io_fail)
    }

    /// Keep only the trailing `extra` bytes of `enc` (unprocessed input after a record).
    fn keep_tail(&mut self, extra: usize) {
        let drop = self.enc.len() - extra.min(self.enc.len());
        self.enc.drain(..drop);
    }

    /// Drive InitializeSecurityContextW until it reports SEC_E_OK, starting with whatever is in
    /// `enc` (the initial handshake starts with nothing and produces the ClientHello).
    fn handshake(&mut self) -> io::Result<()> {
        let mut need_read = self.has_ctx && self.enc.is_empty();
        loop {
            if need_read {
                if !self.fill()? {
                    return Err(io::Error::new(ErrorKind::UnexpectedEof, "connection closed during TLS handshake"));
                }
            }
            let mut inb = [
                SecBuffer { len: self.enc.len() as u32, kind: SECBUFFER_TOKEN, ptr: self.enc.as_mut_ptr().cast() },
                SecBuffer { len: 0, kind: SECBUFFER_EMPTY, ptr: null_mut() },
            ];
            let mut ind = SecBufferDesc { version: 0, count: 2, bufs: inb.as_mut_ptr() };
            let mut outb = [SecBuffer { len: 0, kind: SECBUFFER_TOKEN, ptr: null_mut() }];
            let mut outd = SecBufferDesc { version: 0, count: 1, bufs: outb.as_mut_ptr() };
            let mut attrs = 0u32;
            let mut ctx = self.ctx;
            if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: isc in={} has_ctx={}", self.enc.len(), self.has_ctx); }
            let st = unsafe {
                InitializeSecurityContextW(
                    &self.cred,
                    if self.has_ctx { &self.ctx } else { null() },
                    self.host.as_ptr(),
                    REQ,
                    0,
                    0,
                    if self.has_ctx { &mut ind } else { null_mut() },
                    0,
                    &mut ctx,
                    &mut outd,
                    &mut attrs,
                    null_mut(),
                )
            };
            if !self.has_ctx && matches!(st, SEC_E_OK | SEC_I_CONTINUE_NEEDED | SEC_I_INCOMPLETE_CREDENTIALS) {
                self.ctx = ctx;
                self.has_ctx = true;
            }
            if !outb[0].ptr.is_null() {
                let token = unsafe { std::slice::from_raw_parts(outb[0].ptr as *const u8, outb[0].len as usize) }.to_vec();
                unsafe { FreeContextBuffer(outb[0].ptr) };
                // A failing status may still carry an alert for the peer; send it, then report.
                let sent = self.send(&token);
                if st == SEC_E_OK || st == SEC_I_CONTINUE_NEEDED {
                    sent?;
                }
            }
            if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: isc st=0x{:08X} out={} extra kind={} len={}", st as u32, outb[0].len, inb[1].kind, inb[1].len); }
            match st {
                SEC_E_INCOMPLETE_MESSAGE => {
                    need_read = true;
                    continue;
                }
                SEC_E_OK | SEC_I_CONTINUE_NEEDED | SEC_I_INCOMPLETE_CREDENTIALS => {
                    if inb[1].kind == SECBUFFER_EXTRA {
                        self.keep_tail(inb[1].len as usize);
                    } else if self.has_ctx && st != SEC_I_INCOMPLETE_CREDENTIALS {
                        self.enc.clear();
                    }
                    if st == SEC_E_OK {
                        return Ok(());
                    }
                    // No client certificate: SEC_I_INCOMPLETE_CREDENTIALS just asks to go on.
                    need_read = st == SEC_I_CONTINUE_NEEDED && self.enc.is_empty();
                }
                _ => return Err(status_err("handshake", st)),
            }
        }
    }

    /// Decrypt the next record(s) into `plain`; false at end of stream.
    fn decrypt(&mut self) -> io::Result<bool> {
        loop {
            if self.enc.is_empty() && !self.fill()? {
                return Ok(false);
            }
            let mut b = [
                SecBuffer { len: self.enc.len() as u32, kind: SECBUFFER_DATA, ptr: self.enc.as_mut_ptr().cast() },
                SecBuffer { len: 0, kind: SECBUFFER_EMPTY, ptr: null_mut() },
                SecBuffer { len: 0, kind: SECBUFFER_EMPTY, ptr: null_mut() },
                SecBuffer { len: 0, kind: SECBUFFER_EMPTY, ptr: null_mut() },
            ];
            let mut d = SecBufferDesc { version: 0, count: 4, bufs: b.as_mut_ptr() };
            let st = unsafe { DecryptMessage(&self.ctx, &mut d, 0, null_mut()) };
            match st {
                SEC_E_INCOMPLETE_MESSAGE => {
                    if !self.fill()? {
                        return Ok(false); // truncated record: treat as end of stream
                    }
                    continue;
                }
                SEC_E_OK | SEC_I_RENEGOTIATE | SEC_I_CONTEXT_EXPIRED => {}
                _ => return Err(status_err("read", st)),
            }
            // DATA and EXTRA point into `enc` (decrypted in place).
            self.plain.clear();
            self.pos = 0;
            let mut extra = 0;
            for x in &b {
                if x.kind == SECBUFFER_DATA && !x.ptr.is_null() {
                    self.plain.extend_from_slice(unsafe { std::slice::from_raw_parts(x.ptr as *const u8, x.len as usize) });
                } else if x.kind == SECBUFFER_EXTRA {
                    extra = x.len as usize;
                }
            }
            self.keep_tail(extra);
            match st {
                SEC_I_CONTEXT_EXPIRED => {
                    // close_notify from the peer
                    self.eof = true;
                    return Ok(!self.plain.is_empty());
                }
                SEC_I_RENEGOTIATE => self.handshake()?, // TLS 1.3 post-handshake message
                _ => {}
            }
            if !self.plain.is_empty() {
                return Ok(true);
            }
        }
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos == self.plain.len() && (self.eof || !self.decrypt()?) {
            return Ok(0);
        }
        let n = buf.len().min(self.plain.len() - self.pos);
        buf[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }

    pub fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (h, t) = (self.sizes.header as usize, self.sizes.trailer as usize);
        let n = buf.len().min(self.sizes.max_message as usize);
        let mut msg = vec![0u8; h + n + t];
        msg[h..h + n].copy_from_slice(&buf[..n]);
        let p = msg.as_mut_ptr();
        let mut b = [
            SecBuffer { len: h as u32, kind: SECBUFFER_STREAM_HEADER, ptr: p.cast() },
            SecBuffer { len: n as u32, kind: SECBUFFER_DATA, ptr: unsafe { p.add(h) }.cast() },
            SecBuffer { len: t as u32, kind: SECBUFFER_STREAM_TRAILER, ptr: unsafe { p.add(h + n) }.cast() },
            SecBuffer { len: 0, kind: SECBUFFER_EMPTY, ptr: null_mut() },
        ];
        let mut d = SecBufferDesc { version: 0, count: 4, bufs: b.as_mut_ptr() };
        let st = unsafe { EncryptMessage(&self.ctx, 0, &mut d, 0) };
        if st != SEC_E_OK {
            return Err(status_err("write", st));
        }
        let len = (b[0].len + b[1].len + b[2].len) as usize;
        self.send(&msg[..len])?;
        Ok(n)
    }

    /// Best-effort close_notify.
    fn shutdown(&mut self) {
        let mut kind = SCHANNEL_SHUTDOWN;
        let mut b = [SecBuffer { len: 4, kind: SECBUFFER_TOKEN, ptr: (&mut kind as *mut u32).cast() }];
        let mut d = SecBufferDesc { version: 0, count: 1, bufs: b.as_mut_ptr() };
        if unsafe { ApplyControlToken(&self.ctx, &mut d) } != SEC_E_OK {
            return;
        }
        let mut outb = [SecBuffer { len: 0, kind: SECBUFFER_TOKEN, ptr: null_mut() }];
        let mut outd = SecBufferDesc { version: 0, count: 1, bufs: outb.as_mut_ptr() };
        let (mut attrs, mut ctx) = (0u32, self.ctx);
        unsafe {
            InitializeSecurityContextW(&self.cred, &self.ctx, self.host.as_ptr(), REQ, 0, 0, null_mut(), 0, &mut ctx, &mut outd, &mut attrs, null_mut());
        }
        if !outb[0].ptr.is_null() {
            let token = unsafe { std::slice::from_raw_parts(outb[0].ptr as *const u8, outb[0].len as usize) }.to_vec();
            unsafe { FreeContextBuffer(outb[0].ptr) };
            let _ = self.tcp.write_all(&token);
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        unsafe {
            if self.has_ctx {
                self.shutdown();
                DeleteSecurityContext(&self.ctx);
            }
            FreeCredentialsHandle(&self.cred);
        }
    }
}

pub fn available() -> bool {
    true
}

/// Verify the server's chain against the system trust store and `host` (SSL chain policy).
fn verify(s: &Stream) -> io::Result<()> {
    let mut cert: *const CertContext = null();
    let st = unsafe { QueryContextAttributesW(&s.ctx, SECPKG_ATTR_REMOTE_CERT_CONTEXT, (&mut cert as *mut *const CertContext).cast()) };
    if st != SEC_E_OK || cert.is_null() {
        return Err(status_err("certificate query", st));
    }
    if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: cert {:p} enc={} len={}", cert, unsafe{(*cert).encoding}, unsafe{(*cert).encoded_len}); }
    let oid = SERVER_AUTH_OID.as_ptr();
    let para = ChainPara { size: size_of::<ChainPara>() as u32, usage_type: 0 /*AND*/, usage_count: 1, usage_ids: &oid };
    let mut chain = null();
    let ok = unsafe { CertGetCertificateChain(null(), cert, null(), (*cert).store, &para, 0, null(), &mut chain) };
    if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: chain ok={ok} {:p}", chain); }
    let err = if ok == 0 {
        Some(crate::err(format!("TLS certificate chain could not be built ({})", io::Error::last_os_error())))
    } else {
        let ssl = SslPolicyPara { size: size_of::<SslPolicyPara>() as u32, auth_type: AUTHTYPE_SERVER, checks: 0, server_name: s.host.as_ptr() };
        let pp = PolicyPara { size: size_of::<PolicyPara>() as u32, flags: 0, extra: (&ssl as *const SslPolicyPara).cast() };
        let mut ps = PolicyStatus { size: size_of::<PolicyStatus>() as u32, error: 0, chain_index: 0, element_index: 0, extra: null() };
        let ok = unsafe { CertVerifyCertificateChainPolicy(CERT_CHAIN_POLICY_SSL, chain, &pp, &mut ps) };
    if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: policy ok={ok} err=0x{:08X}", ps.error); }
        unsafe { CertFreeCertificateChain(chain) };
    if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: chain freed"); }
        if ok == 0 {
            Some(crate::err(format!("TLS certificate policy check failed ({})", io::Error::last_os_error())))
        } else if ps.error != 0 {
            Some(status_err("certificate verification", ps.error as i32))
        } else {
            None
        }
    };
    unsafe { CertFreeCertificateContext(cert) };
    err.map_or(Ok(()), Err)
}

fn acquire() -> io::Result<Handle> {
    let pkg = unisp();
    let flags = SCH_CRED_MANUAL_CRED_VALIDATION | SCH_CRED_NO_DEFAULT_CREDS | SCH_USE_STRONG_CRYPTO;
    let mut cred = NO_HANDLE;
    let acquire = |data: *const c_void, cred: &mut Handle| unsafe {
        AcquireCredentialsHandleW(null(), pkg.as_ptr(), SECPKG_CRED_OUTBOUND, null(), data, null(), null(), cred, null_mut())
    };
    let new = SchCredentials {
        version: SCH_CREDENTIALS_VERSION,
        cred_format: 0,
        creds: 0,
        pa_cred: null(),
        root_store: null(),
        mappers: 0,
        aph_mappers: null(),
        session_lifespan: 0,
        flags,
        tls_parameters: 0,
        p_tls_parameters: null(),
    };
    if acquire((&new as *const SchCredentials).cast(), &mut cred) == SEC_E_OK {
        return Ok(cred);
    }
    // Before Windows 10 1809 SCH_CREDENTIALS is unknown.
    let old = SchannelCred {
        version: SCHANNEL_CRED_VERSION,
        creds: 0,
        pa_cred: null(),
        root_store: null(),
        mappers: 0,
        aph_mappers: null(),
        supported_algs: 0,
        palg_supported_algs: null(),
        enabled_protocols: 0, // system default
        min_cipher_strength: 0,
        max_cipher_strength: 0,
        session_lifespan: 0,
        flags,
        cred_format: 0,
    };
    match acquire((&old as *const SchannelCred).cast(), &mut cred) {
        SEC_E_OK => Ok(cred),
        st => Err(status_err("AcquireCredentialsHandle", st)),
    }
}

pub fn connect(tcp: TcpStream, host: &str) -> io::Result<Stream> {
    let cred = acquire()?;
    if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: acquired"); }
    let mut s = Stream {
        tcp,
        cred,
        ctx: NO_HANDLE,
        has_ctx: false,
        host: host.encode_utf16().chain(Some(0)).collect(),
        sizes: StreamSizes::default(),
        enc: Vec::new(),
        plain: Vec::new(),
        pos: 0,
        eof: false,
    };
    s.handshake()?;
    if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: handshake ok"); }
    verify(&s)?;
    if std::env::var_os("MH_TLS_TRACE").is_some() { eprintln!("trace: verify ok"); }
    let st = unsafe { QueryContextAttributesW(&s.ctx, SECPKG_ATTR_STREAM_SIZES, (&mut s.sizes as *mut StreamSizes).cast()) };
    if st != SEC_E_OK {
        return Err(status_err("QueryContextAttributes", st));
    }
    Ok(s)
}
