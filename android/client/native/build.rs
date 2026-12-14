// SPDX-License-Identifier: Apache-2.0
fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let target_arch = std::env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();

    // A stable DT_SONAME, so hosts that link or dlopen "libpassthru.so"
    // find this library by name.
    if target_os == "android" {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libpassthru.so");
    }

    // Match SjLj vs DWARF exception handling under mingw-w64 i686 when built
    // as a workspace dependency on 32-bit Windows.
    if target_os == "windows" && target_env == "gnu" && target_arch == "x86" {
        if let Ok(out) = std::process::Command::new("i686-w64-mingw32-gcc")
            .args(["-dM", "-E", "-x", "c", "-"])
            .stdin(std::process::Stdio::null())
            .output()
        {
            if String::from_utf8_lossy(&out.stdout).contains("__USING_SJLJ_EXCEPTIONS__") {
                println!("cargo:rustc-cdylib-link-arg=-Wl,--defsym,__Unwind_Resume=__Unwind_SjLj_Resume");
                println!("cargo:rustc-cdylib-link-arg=-Wl,--defsym,__Unwind_RaiseException=__Unwind_SjLj_RaiseException");
            }
        }
    }
}
