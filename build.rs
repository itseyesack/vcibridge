//! Link `scripts/vcibridge.def` when building the Windows DLL so 32-bit
//! (`i686`) `extern "system"` (`__stdcall`) exports have undecorated symbol
//! names (`PassThruOpen` instead of `_PassThruOpen@8`) as required by
//! `GetProcAddress` in DAS / Xentry / Vediamo.

fn main() {
    println!("cargo:rerun-if-changed=scripts/vcibridge.def");
    println!("cargo:rerun-if-changed=scripts/vcibridge.rc");
    println!("cargo:rerun-if-changed=scripts/vcibridge.ico");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if target_os == "macos" {
        // Native Bluetooth RFCOMM transport (src/backend/j2534_rpc/rfcomm.rs)
        // talks to IOBluetooth through raw ObjC runtime FFI.
        println!("cargo:rustc-link-lib=framework=IOBluetooth");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
    }
    if target_os == "windows" {
        println!("cargo:rustc-link-lib=bthprops");
        println!("cargo:rustc-link-lib=shell32");
        println!("cargo:rustc-link-lib=user32");
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let def_path = format!("{manifest_dir}/scripts/vcibridge.def");
        if target_env == "msvc" {
            println!("cargo:rustc-cdylib-link-arg=/DEF:{def_path}");
        } else {
            // Compile and embed scripts/vcibridge.rc (icon resource ID 1) into Windows binaries
            let out_dir = std::env::var("OUT_DIR").unwrap();
            let res_obj = format!("{out_dir}/vcibridge_res.o");
            let windres = if target_arch == "x86" {
                "i686-w64-mingw32-windres"
            } else {
                "x86_64-w64-mingw32-windres"
            };
            let scripts_dir = format!("{manifest_dir}/scripts");
            let rc_path = format!("{scripts_dir}/vcibridge.rc");
            if let Ok(st) = std::process::Command::new(windres)
                .args(["-I", &scripts_dir, &rc_path, "-O", "coff", "-o", &res_obj])
                .status()
            {
                if st.success() {
                    println!("cargo:rustc-link-arg-bins={res_obj}");
                }
            }
            if target_arch == "x86" {
                println!("cargo:rustc-cdylib-link-arg=-Wl,--kill-at");
                if mingw_uses_sjlj() {
                    println!("cargo:rustc-link-arg=-Wl,--defsym,__Unwind_Resume=__Unwind_SjLj_Resume");
                    println!("cargo:rustc-link-arg=-Wl,--defsym,__Unwind_RaiseException=__Unwind_SjLj_RaiseException");
                }
            }
        }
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
