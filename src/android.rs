//! JNI glue for the VCI Bridge Android app (`android/app`, Kotlin object
//! `org.vcibridge.android.VciCore`). Design: docs/ANDROID_PASSTHRU.md.
//!
//! The app owns the Bluetooth RFCOMM socket (Android apps can't open one
//! from native code) and relays its bytes into one end of a socketpair. The
//! other end comes here through [`attach`], which installs the shared
//! backend over it (`J2534RpcBackend::with_stream_transport`). From then on
//! the engine runs exactly as in the desktop driver.
//!
//! Every entry point catches panics: a panic must never unwind into the JVM.

use crate::backend::j2534_rpc::{self, J2534RpcBackend};
use crate::engine;
use jni::objects::{JClass, JObject, JString, JValue};
use jni::sys::{jboolean, jint, jintArray, jstring, JNI_TRUE};
use jni::JNIEnv;
use std::os::fd::FromRawFd;
use std::os::unix::net::UnixStream;
use std::panic::{catch_unwind, AssertUnwindSafe};

/// J2534 `ERR_FAILED`, returned when a call panicked.
const ERR_FAILED: jint = 0x07;

fn guard<T>(fallback: T, f: impl FnOnce() -> T) -> T {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or(fallback)
}

fn get_string(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s).map(Into::into).unwrap_or_default()
}

fn new_string(env: &mut JNIEnv, s: &str) -> jstring {
    env.new_string(s).map(|j| j.into_raw()).unwrap_or(std::ptr::null_mut())
}

/// Send the driver's call trace to `path` (`VCIBRIDGE_LOG`), with every RPC
/// frame when `rpcTrace` is set. Call once at startup, before any other call:
/// the trace reads its settings on first use.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_setLogFile(
    mut env: JNIEnv,
    _: JClass,
    path: JString,
    rpc_trace: jboolean,
) {
    let path = get_string(&mut env, &path);
    guard((), || {
        std::env::set_var("VCIBRIDGE_LOG", path);
        if rpc_trace == JNI_TRUE {
            std::env::set_var("VCIBRIDGE_RPC_TRACE", "1");
        }
    })
}

/// The device profile (`ap200`, `ap2500`, `topscan`) whose Bluetooth name
/// hints match `btName`, or null. The same table the desktop builds use.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_profileForName(
    mut env: JNIEnv,
    _: JClass,
    bt_name: JString,
) -> jstring {
    let name = get_string(&mut env, &bt_name);
    match guard(None, || j2534_rpc::profile_for_bt_name(&name).map(|p| p.name)) {
        Some(p) => new_string(&mut env, p),
        None => std::ptr::null_mut(),
    }
}

/// Human-readable description of a profile, e.g. for the device list.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_profileDescription(
    mut env: JNIEnv,
    _: JClass,
    profile: JString,
) -> jstring {
    let name = get_string(&mut env, &profile);
    let d = guard("", || j2534_rpc::profile_by_name(&name).map(|p| p.description).unwrap_or(""));
    new_string(&mut env, d)
}

/// Install the backend for `profile` over `fd`, one end of a stream
/// socketpair whose other end the app pumps to and from its Bluetooth
/// socket. Takes ownership of `fd` (pass `ParcelFileDescriptor.detachFd()`).
/// Replaces any previous adapter. Returns 0, or a J2534 status.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_attach(
    mut env: JNIEnv,
    _: JClass,
    fd: jint,
    profile: JString,
) -> jint {
    let name = get_string(&mut env, &profile);
    if fd < 0 {
        return j2534_spec::status::ERR_INVALID_DEVICE_ID;
    }
    // SAFETY: the caller hands over an fd it no longer owns (detachFd).
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    guard(ERR_FAILED, move || {
        let Some(p) = j2534_rpc::profile_by_name(&name) else {
            engine::set_last_error(format!("unknown profile {name:?}"));
            return j2534_spec::status::ERR_INVALID_DEVICE_ID;
        };
        engine::uninstall_backend();
        engine::install_backend(Box::new(
            J2534RpcBackend::with_profile(p.clone()).with_stream_transport(stream),
        ));
        j2534_spec::status::STATUS_NOERROR
    })
}

/// Close and remove the adapter (its Bluetooth link is gone or the user
/// disconnected). Releases the Rust end of the socketpair.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_detach(_: JNIEnv, _: JClass) {
    guard((), engine::uninstall_backend)
}

/// `PassThruOpen`: the open handshake and ReadVersion. Opens are counted,
/// as in J2534; the app holds one open while connected, which keeps the
/// shared keepalive running. Returns 0, or a J2534 status.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_open(_: JNIEnv, _: JClass) -> jint {
    guard(ERR_FAILED, || engine::open(None))
}

/// `PassThruClose` for one open.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_close(_: JNIEnv, _: JClass) -> jint {
    guard(ERR_FAILED, || engine::close(engine::DEVICE_ID))
}

/// The adapter's firmware version (after a successful open), else "N/A".
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_firmware(
    mut env: JNIEnv,
    _: JClass,
) -> jstring {
    let fw = guard(String::from("N/A"), || {
        let (mut api, mut fw) = ([0u8; 8], [0u8; 80]);
        if engine::read_version(engine::DEVICE_ID, &mut api, &mut fw) != 0 {
            return "N/A".into();
        }
        let end = fw.iter().position(|&b| b == 0).unwrap_or(fw.len());
        String::from_utf8_lossy(&fw[..end]).into_owned()
    });
    new_string(&mut env, &fw)
}

/// Battery voltage at the OBD connector in mV, or a negative J2534 status.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_readVbattMv(
    _: JNIEnv,
    _: JClass,
) -> jint {
    guard(-ERR_FAILED, || match engine::ioctl_read_vbatt() {
        (0, mv) => mv as jint,
        (rc, _) => -rc,
    })
}

/// Latest cached battery voltage in mV (lock-free, 0 if none observed yet).
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_cachedVbattMv(
    _: JNIEnv,
    _: JClass,
) -> jint {
    engine::cached_vbatt_mv() as jint
}

/// The driver's last error text (`PassThruGetLastError`).
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_lastError(
    mut env: JNIEnv,
    _: JClass,
) -> jstring {
    let e = guard(String::new(), || {
        engine::LAST_ERROR.lock().map(|s| s.clone()).unwrap_or_default()
    });
    new_string(&mut env, &e)
}

/// Run the shared vehicle suite ([`crate::suite::run`]) and pass each
/// output line to `sink.line(String)`. Blocks for the whole run (about
/// 30 s); call it off the main thread. Returns the suite's exit code.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_runSuite(
    mut env: JNIEnv,
    _: JClass,
    sink: JObject,
) -> jint {
    guard(ERR_FAILED, || {
        crate::suite::run(&mut |line| {
            if let Ok(s) = env.new_string(line) {
                let _ = env.call_method(&sink, "line", "(Ljava/lang/String;)V", &[JValue::Object(&s)]);
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                let _ = env.delete_local_ref(s);
            }
        })
    })
}

/// The suite's pass criteria for `output` ([`crate::suite::checks`]), one
/// `name\t1|0` line per check.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_suiteChecks(
    mut env: JNIEnv,
    _: JClass,
    output: JString,
) -> jstring {
    let out = get_string(&mut env, &output);
    let s = guard(String::new(), || {
        crate::suite::checks(&out)
            .into_iter()
            .map(|(name, ok)| format!("{name}\t{}\n", ok as u8))
            .collect()
    });
    new_string(&mut env, &s)
}

/// Serve a pass-thru session (android/spec/PROTOCOL.md) on `fd`, one end of
/// a stream socketpair whose other end went to the client app. Takes
/// ownership of `fd`. `client` labels the session. Returns 0, or
/// `ERR_DEVICE_IN_USE` while another session is active.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_serveSession(
    mut env: JNIEnv,
    _: JClass,
    fd: jint,
    client: JString,
    package_name: JString,
) -> jint {
    let client = get_string(&mut env, &client);
    let package_name = get_string(&mut env, &package_name);
    if fd < 0 {
        return j2534_spec::status::ERR_NULL_PARAMETER;
    }
    // SAFETY: the caller hands over an fd it no longer owns (detachFd).
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    guard(
        ERR_FAILED,
        move || match crate::session::start_unix(stream, client, package_name) {
            Ok(()) => 0,
            Err(rc) => rc,
        },
    )
}

/// Serve a pass-thru session (android/spec/PROTOCOL.md) on `fd` with explicit
/// `auto_match` and optional `manual_persona` override resolved against the
/// compiled-in profile catalog.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_serveSessionWithPersona(
    mut env: JNIEnv,
    _: JClass,
    fd: jint,
    client: JString,
    package_name: JString,
    auto_match: jboolean,
    manual_persona: JString,
) -> jint {
    let client = get_string(&mut env, &client);
    let package_name = get_string(&mut env, &package_name);
    let manual = if manual_persona.is_null() {
        String::new()
    } else {
        get_string(&mut env, &manual_persona)
    };
    if fd < 0 {
        return j2534_spec::status::ERR_NULL_PARAMETER;
    }
    // SAFETY: the caller hands over an fd it no longer owns (detachFd).
    let stream = unsafe { UnixStream::from_raw_fd(fd) };
    guard(ERR_FAILED, move || {
        let manual_opt = (!manual.trim().is_empty()).then_some(manual.as_str());
        let resolved = crate::profiles::ProfileCatalog::builtin().resolve(
            None,
            Some(&package_name),
            None,
            auto_match == JNI_TRUE,
            manual_opt,
        );
        match crate::session::start_unix_with_persona(
            stream,
            client,
            package_name,
            resolved.persona,
        ) {
            Ok(()) => 0,
            Err(rc) => rc,
        }
    })
}

/// Built-in persona presets, one `id\tlabel\n` line per entry, so the Android
/// UI always matches the Rust catalog.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_availablePersonas(
    mut env: JNIEnv,
    _: JClass,
) -> jstring {
    let s = guard(String::new(), || {
        crate::profiles::ProfileCatalog::builtin()
            .personas
            .into_iter()
            .map(|p| format!("{}\t{}\n", p.id, p.label))
            .collect()
    });
    new_string(&mut env, &s)
}

/// Currently active persona ID (e.g. `"standard-j2534-2"`).
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_activePersona(
    mut env: JNIEnv,
    _: JClass,
) -> jstring {
    let id = guard(crate::profiles::STANDARD_PERSONA_ID.into(), || {
        engine::active_persona().id
    });
    new_string(&mut env, &id)
}

/// Live J2534 protocol IDs supported by the currently attached adapter
/// (intersected with the active persona's optional protocol mask).
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_supportedProtocols(
    env: JNIEnv,
    _: JClass,
) -> jintArray {
    let protos: Vec<jint> = guard(Vec::new(), || {
        engine::supported_protocols()
            .into_iter()
            .map(|p| p as jint)
            .collect()
    });
    match env.new_int_array(protos.len() as i32) {
        Ok(arr) => {
            if !protos.is_empty() {
                let _ = env.set_int_array_region(&arr, 0, &protos);
            }
            arr.into_raw()
        }
        Err(_) => std::ptr::null_mut(),
    }
}

/// The app using the active session, or null.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_sessionClient(
    mut env: JNIEnv,
    _: JClass,
) -> jstring {
    match guard(None, crate::session::active_client) {
        Some(c) => new_string(&mut env, &c),
        None => std::ptr::null_mut(),
    }
}

/// The package name of the app using the active session, or null.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_sessionPackage(
    mut env: JNIEnv,
    _: JClass,
) -> jstring {
    match guard(None, crate::session::active_package) {
        Some(p) => new_string(&mut env, &p),
        None => std::ptr::null_mut(),
    }
}

/// Force-close the active pass-thru session and wait briefly for cleanup.
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_android_VciCore_dropActiveSession(
    _: JNIEnv,
    _: JClass,
) -> jboolean {
    if guard(false, crate::session::drop_active) {
        JNI_TRUE
    } else {
        0
    }
}
