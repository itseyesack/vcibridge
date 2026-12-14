//! Windows (mingw): embed the app icon (scripts/vcibridge.rc, resource ID 1)
//! and, for 32-bit builds, map the DWARF unwinder symbols to the SjLj ones
//! the i686 mingw toolchain provides (same fix as the driver's build.rs;
//! project ISSUES I-021).

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let scripts = format!("{dir}/../scripts");
    println!("cargo:rerun-if-changed={scripts}/vcibridge.rc");
    println!("cargo:rerun-if-changed={scripts}/vcibridge.ico");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if os != "windows" || env != "gnu" {
        return;
    }
    let out = std::env::var("OUT_DIR").unwrap();
    let res = format!("{out}/tray_res.o");
    let windres = if arch == "x86" { "i686-w64-mingw32-windres" } else { "x86_64-w64-mingw32-windres" };
    let rc = format!("{scripts}/vcibridge.rc");
    if let Ok(st) = std::process::Command::new(windres).args(["-I", &scripts, &rc, "-O", "coff", "-o", &res]).status() {
        if st.success() {
            println!("cargo:rustc-link-arg-bins={res}");
        }
    }
    if arch == "x86" && mingw_uses_sjlj() {
        println!("cargo:rustc-link-arg=-Wl,--defsym,__Unwind_Resume=__Unwind_SjLj_Resume");
        println!("cargo:rustc-link-arg=-Wl,--defsym,__Unwind_RaiseException=__Unwind_SjLj_RaiseException");
    }
}

fn mingw_uses_sjlj() -> bool {
    let Ok(out) = std::process::Command::new("i686-w64-mingw32-gcc")
        .args(["-dM", "-E", "-x", "c", "-"])
        .stdin(std::process::Stdio::null())
        .output()
    else {
        return false;
    };
    String::from_utf8_lossy(&out.stdout).contains("__USING_SJLJ_EXCEPTIONS__")
}
