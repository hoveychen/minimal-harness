//! QuickJS (Fabrice Bellard, release 2026-06-04, MIT; `vendor/quickjs`) behind a narrow C shim
//! (`src/mhjs.c`): one runtime + context per [`Js`], intrinsics limited to the base objects, eval,
//! JSON, Promise, Date, RegExp and Map/Set (no Proxy, typed arrays, BigInt, WeakRef). Scripts reach
//! the embedder through a single global native, `__host(op, a, b)`, answered by [`Host::call`];
//! the embedder calls back into JavaScript with [`Js::call`] (a global function taking a number and
//! an optional string). Imports are refused with `Unsupported import in exec: <name>` (thrown as a
//! string). A [`Js`] is `Send`, not `Sync`: use it from one thread at a time.

use std::ffi::{c_char, c_int, c_void, CString};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;

/// What a host call returns to JavaScript.
pub enum Ret {
    Undefined,
    Str(String),
    Num(f64),
    /// `throw "<message>"` in the caller.
    Throw(String),
}

pub trait Host {
    fn call(&mut self, op: i32, a: &str, b: &str) -> Ret;
}

#[repr(C)]
struct Raw {
    _p: [u8; 0],
}

extern "C" {
    fn mhjs_new(opaque: *mut c_void, interrupt: *const AtomicI32, prelude: *const c_char, len: usize) -> *mut Raw;
    fn mhjs_free(m: *mut Raw);
    fn mhjs_eval_module(m: *mut Raw, name: *const c_char, src: *const c_char, len: usize);
    fn mhjs_call(m: *mut Raw, f: *const c_char, n: f64, s: *const c_char, len: usize, has_s: c_int) -> c_int;
    fn mhjs_run_jobs(m: *mut Raw) -> c_int;
    fn mhjs_main_state(m: *mut Raw) -> c_int;
}

struct Slot {
    host: Box<dyn Host>,
    buf: String,
}

#[no_mangle]
unsafe extern "C" fn mhjs_host(opaque: *mut c_void, op: c_int, a: *const c_char, al: usize, b: *const c_char, bl: usize, out: *mut *const c_char, out_len: *mut usize, num: *mut f64) -> c_int {
    let slot = &mut *(opaque as *mut Slot);
    let s = |p: *const c_char, l: usize| String::from_utf8_lossy(std::slice::from_raw_parts(p as *const u8, l)).into_owned();
    let (a, b) = (s(a, al), s(b, bl));
    let (k, text) = match slot.host.call(op, &a, &b) {
        Ret::Undefined => return 0,
        Ret::Num(n) => {
            *num = n;
            return 2;
        }
        Ret::Str(t) => (1, t),
        Ret::Throw(t) => (3, t),
    };
    slot.buf = text;
    *out = slot.buf.as_ptr() as *const c_char;
    *out_len = slot.buf.len();
    k
}

/// State of the evaluated module.
#[derive(Debug, PartialEq)]
pub enum State {
    Pending,
    Fulfilled,
    Rejected,
}

pub struct Js {
    raw: *mut Raw,
    slot: *mut Slot,
    _interrupt: Arc<AtomicI32>,
}

unsafe impl Send for Js {}

fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

impl Js {
    /// A fresh context; `prelude` runs as a classic script first. `interrupt` != 0 aborts running
    /// JavaScript with an uncatchable `InternalError: interrupted`.
    pub fn new(host: Box<dyn Host>, interrupt: Arc<AtomicI32>, prelude: &str) -> Option<Js> {
        let slot = Box::into_raw(Box::new(Slot { host, buf: String::new() }));
        let raw = unsafe { mhjs_new(slot as *mut c_void, Arc::as_ptr(&interrupt), prelude.as_ptr() as *const c_char, prelude.len()) };
        if raw.is_null() {
            unsafe { drop(Box::from_raw(slot)) };
            return None;
        }
        Some(Js { raw, slot, _interrupt: interrupt })
    }

    /// Compile and start the module (async, top-level await allowed). A compile or link error is
    /// handed to the global `__fail(error)`.
    pub fn eval_module(&mut self, name: &str, src: &str) {
        let name = cstr(name);
        let mut s = src.as_bytes().to_vec();
        let len = s.len();
        s.push(0);
        unsafe { mhjs_eval_module(self.raw, name.as_ptr(), s.as_ptr() as *const c_char, len) }
    }

    /// Call the global function `f(n, s)`; false when it threw.
    pub fn call(&mut self, f: &str, n: f64, s: Option<&str>) -> bool {
        let f = cstr(f);
        let (p, l) = s.map(|s| (s.as_ptr(), s.len())).unwrap_or((std::ptr::null(), 0));
        unsafe { mhjs_call(self.raw, f.as_ptr(), n, p as *const c_char, l, s.is_some() as c_int) == 0 }
    }

    /// Run every queued job; false when one was interrupted.
    pub fn run_jobs(&mut self) -> bool {
        unsafe { mhjs_run_jobs(self.raw) >= 0 }
    }

    /// The module promise; on `Rejected` the reason has just been passed to `__fail` (poll once).
    pub fn state(&mut self) -> State {
        match unsafe { mhjs_main_state(self.raw) } {
            1 => State::Fulfilled,
            2 => State::Rejected,
            _ => State::Pending,
        }
    }
}

impl Drop for Js {
    fn drop(&mut self) {
        unsafe {
            mhjs_free(self.raw);
            drop(Box::from_raw(self.slot));
        }
    }
}

/// Set `flag` to interrupt the script.
pub fn interrupt(flag: &AtomicI32) {
    flag.store(1, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct H(Arc<Mutex<Vec<String>>>);
    impl Host for H {
        fn call(&mut self, op: i32, a: &str, b: &str) -> Ret {
            match op {
                0 => {
                    self.0.lock().unwrap().push(a.to_string());
                    Ret::Undefined
                }
                1 => Ret::Str(format!("{a}{b}")),
                2 => Ret::Num(42.0),
                _ => Ret::Throw("nope".into()),
            }
        }
    }

    const PRELUDE: &str = "globalThis.__fail = (e) => __host(0, 'fail:' + (e && e.stack !== undefined ? e.name + ': ' + e.message + '\\n' + e.stack : String(e)));
        globalThis.__ping = (n, s) => __host(0, 'ping ' + n + ' ' + s);";

    fn js() -> (Js, Arc<Mutex<Vec<String>>>) {
        let log = Arc::new(Mutex::new(Vec::new()));
        (Js::new(Box::new(H(log.clone())), Arc::new(AtomicI32::new(0)), PRELUDE).unwrap(), log)
    }

    #[test]
    fn module_await_and_host() {
        let (mut j, log) = js();
        j.eval_module("exec_main.mjs", "const x = await Promise.resolve(__host(1, 'a', 'b'));\n__host(0, x + __host(2) + typeof Date + typeof RegExp + typeof Map + /a(b)/.exec('ab')[1]);\ntry { __host(3) } catch (e) { __host(0, typeof e + e) }");
        assert!(j.run_jobs());
        assert_eq!(j.state(), State::Fulfilled);
        j.call("__ping", 7.0, Some("s"));
        assert_eq!(*log.lock().unwrap(), ["ab42functionfunctionfunctionb", "stringnope", "ping 7 s"]);
    }

    #[test]
    fn errors_and_imports() {
        let (mut j, log) = js();
        j.eval_module("exec_main.mjs", "function f(){ throw new TypeError('bad'); }\nf();");
        j.run_jobs();
        assert_eq!(j.state(), State::Rejected);
        let (mut k, log2) = js();
        k.eval_module("exec_main.mjs", "import fs from 'fs';");
        k.run_jobs();
        k.state();
        let (mut s, log3) = js();
        s.eval_module("exec_main.mjs", "let x = ;");
        assert_eq!(log2.lock().unwrap()[0], "fail:Unsupported import in exec: fs");
        let l = log.lock().unwrap()[0].clone();
        assert!(l.starts_with("fail:TypeError: bad\n    at f (exec_main.mjs:1:"), "{}", l);
        assert!(log3.lock().unwrap()[0].starts_with("fail:SyntaxError: "), "{:?}", log3.lock().unwrap());
    }

    #[test]
    fn interrupt_loop() {
        let flag = Arc::new(AtomicI32::new(0));
        let log = Arc::new(Mutex::new(Vec::new()));
        let mut j = Js::new(Box::new(H(log)), flag.clone(), PRELUDE).unwrap();
        let f2 = flag.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            interrupt(&f2);
        });
        j.eval_module("exec_main.mjs", "while (true) {}");
        t.join().unwrap();
        j.run_jobs();
    }
}
