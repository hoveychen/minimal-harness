fn main() {
    let v = "vendor/quickjs";
    let mut b = cc::Build::new();
    b.opt_level_str("s").debug(false).warnings(false).include(v);
    if !b.get_compiler().is_like_msvc() {
        b.flag("-ffunction-sections").flag("-fdata-sections").flag("-fwrapv").flag("-funsigned-char");
    }
    b.define("_GNU_SOURCE", None).define("NDEBUG", None).define("CONFIG_VERSION", "\"2026-06-04\"");
    for f in ["quickjs.c", "dtoa.c", "libregexp.c", "libunicode.c", "cutils.c"] {
        b.file(format!("{v}/{f}"));
        println!("cargo:rerun-if-changed={v}/{f}");
    }
    b.file("src/mhjs.c");
    println!("cargo:rerun-if-changed=src/mhjs.c");
    b.compile("mhquickjs");
    let t = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if t != "windows" && t != "macos" {
        println!("cargo:rustc-link-lib=m");
    }
}
