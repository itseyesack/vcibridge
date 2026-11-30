// SPDX-License-Identifier: Apache-2.0
fn main() {
    // A stable DT_SONAME, so hosts that link or dlopen "libpassthru.so"
    // find this library by name.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-soname,libpassthru.so");
    }
}
