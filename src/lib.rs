#![allow(non_snake_case, non_camel_case_types, unused_unsafe)]

//! J2534-1 / J2534-2 C ABI surface for the VCI Bridge pass-thru driver.
//!
//! Every export is `extern "system"` (stdcall on 32-bit Windows, the C
//! calling convention elsewhere), never panics across the boundary, and
//! delegates the actual work to [`vcibridge::engine`].
//!
//! The 22 standard entry points of J2534-1:2016 are exported; the older
//! `PassThruOpen`-family names that vendors historically added
//! (`PassThruGetLastError`, `PassThruLoadData`, `PassThruResetBoard`,
//! `PassThruGetSerial`, `PassThruReadVersion`) are exported too because
//! Autel's own Windows driver and several diagnostic applications call them.

use j2534_spec::{
    config, ioctl, status, PASSTHRU_MSG, SBYTE_ARRAY, SCONFIG, SCONFIG_LIST, SPARAM, SPARAM_LIST,
};
use std::ffi::c_char;
use std::os::raw::c_ulong;
use std::slice;
use std::time::Duration;

pub mod backend;
pub mod engine;
pub mod json;
pub mod profiles;
mod remote_session;
pub mod session;
pub mod suite;
#[cfg(target_os = "android")]
mod android;

/// Lightweight DLL-side call trace. Enabled by setting `VCIBRIDGE_LOG` to a
/// log path (on Windows it also defaults to `C:\ProgramData\vcibridge.log`).
/// Every J2534 entry point logs enter/exit with pid+thread so a stuck call
/// (enter without exit while other threads keep cycling) is visible.
pub mod trace {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::{Mutex, OnceLock};
    use std::time::{SystemTime, UNIX_EPOCH};

    static FILE: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();

    fn file() -> Option<&'static Mutex<std::fs::File>> {
        FILE.get_or_init(|| {
            let path = std::env::var("VCIBRIDGE_LOG").ok().or_else(|| {
                // Only fall back to the Windows default on Windows; elsewhere
                // a literal `C:\...` path would create a stray file in cwd.
                #[cfg(target_os = "windows")]
                {
                    Some(r"C:\ProgramData\vcibridge.log".into())
                }
                #[cfg(not(target_os = "windows"))]
                {
                    None
                }
            })?;
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                .ok()
                .map(Mutex::new)
        })
        .as_ref()
    }

    pub fn log(args: std::fmt::Arguments<'_>) {
        if let Some(f) = file() {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            if let Ok(mut fh) = f.lock() {
                let _ = writeln!(fh, "{ts} pid{} {:?} {args}", std::process::id(), std::thread::current().id());
                let _ = fh.flush();
            }
        }
    }
}

macro_rules! tlog {
    ($($a:tt)*) => { $crate::trace::log(format_args!($($a)*)) };
}

fn hex_bytes(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" ")
}

fn format_config_pairs(pairs: &[(u32, u32)]) -> String {
    pairs
        .iter()
        .map(|(p, v)| format!("{p:#x}={v:#x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Like `guard!` but logs entry/exit with the call name so a call that enters
/// and never exits shows up as a hang in the trace file.
macro_rules! guard_t {
    ($name:expr, $body:expr, $entry:expr) => {{
        tlog!("{} IN {}", $name, $entry);
        let r = guard!($body);
        tlog!("{} OUT rc={:#06X}", $name, r);
        r
    }};
}

/// Run an engine call, converting a panic into ERR_FAILED instead of
/// unwinding into the caller's process.
macro_rules! guard {
    ($body:expr) => {{
        let r = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| $body));
        match r {
            Ok(v) => v,
            Err(_) => {
                engine::set_last_error("internal panic caught at FFI boundary");
                status::ERR_FAILED
            }
        }
    }};
}

/// # Safety
/// `p` must be null or a valid read-only buffer of `len` bytes.
unsafe fn cstr<'a>(p: *const c_char) -> Option<&'a str> {
    if p.is_null() {
        return None;
    }
    let mut n = 0usize;
    while unsafe { *p.add(n) } != 0 {
        n += 1;
        if n > 4096 {
            return None;
        }
    }
    let bytes = unsafe { std::slice::from_raw_parts(p as *const u8, n) };
    std::str::from_utf8(bytes).ok()
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

/// # Safety
/// `pDeviceName` must be null or a NUL-terminated C string; `pDeviceID` a writable u32.
#[no_mangle]
pub unsafe extern "system" fn PassThruOpen(
    pDeviceName: *const c_char,
    pDeviceID: *mut c_ulong,
) -> i32 {
    guard_t!("Open", {
        if pDeviceID.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        let name = unsafe { cstr(pDeviceName) };
        if let Some(res) = remote_session::try_open(name) {
            return match res {
                Ok(id) => {
                    unsafe { *pDeviceID = id as c_ulong };
                    status::STATUS_NOERROR
                }
                Err(rc) => rc,
            };
        }
        let rc = engine::open(name);
        if rc == status::STATUS_NOERROR {
            unsafe { *pDeviceID = 1 };
        }
        rc
    }, format_args!("name={:?}", unsafe { cstr(pDeviceName) }))
}

/// # Safety
/// FFI contract as per J2534-1.
#[no_mangle]
pub unsafe extern "system" fn PassThruClose(DeviceID: c_ulong) -> i32 {
    guard_t!(
        "Close",
        if let Some(rc) = remote_session::close(DeviceID as u32) {
            rc
        } else {
            engine::close(DeviceID as u32)
        },
        format_args!("dev={DeviceID}")
    )
}

/// # Safety
/// The three buffers must be writable with the spec's minimum sizes.
/// SAE J2534-1 signature: `(DeviceID, pFirmwareVersion, pDllVersion, pApiVersion)`.
#[no_mangle]
pub unsafe extern "system" fn PassThruReadVersion(
    DeviceID: c_ulong,
    pFirmwareVersion: *mut c_char,
    pDLLVersion: *mut c_char,
    pAPIVersion: *mut c_char,
) -> i32 {
    guard!({
        if pFirmwareVersion.is_null() || pDLLVersion.is_null() || pAPIVersion.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        if let Some(sess) = remote_session::active() {
            return match sess.read_version(DeviceID as u32) {
                Ok((fw, dll, api)) => {
                    unsafe {
                        write_cstr(pFirmwareVersion, j2534_spec::FIRMWARE_VERSION_MAX, &fw);
                        write_cstr(pDLLVersion, j2534_spec::DLL_VERSION_MAX, &dll);
                        write_cstr(pAPIVersion, j2534_spec::API_VERSION_MAX, &api);
                    }
                    status::STATUS_NOERROR
                }
                Err(rc) => rc,
            };
        }
        match engine::read_version_strings(DeviceID as u32) {
            Ok((api_str, fw_str)) => {
                let dll_str = engine::active_persona()
                    .identity_override
                    .and_then(|o| o.dll_version)
                    .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
                unsafe {
                    write_cstr(pFirmwareVersion, j2534_spec::FIRMWARE_VERSION_MAX, &fw_str);
                    write_cstr(pDLLVersion, j2534_spec::DLL_VERSION_MAX, &dll_str);
                    write_cstr(pAPIVersion, j2534_spec::API_VERSION_MAX, &api_str);
                }
                status::STATUS_NOERROR
            }
            Err(rc) => rc,
        }
    })
}

/// Write a NUL-terminated string into a C output buffer without constructing
/// an oversized `&mut [u8]` slice (avoids UB for legacy callers with smaller
/// buffers and guarantees trailing NUL even when `src.len() >= cap`, audit H-3).
unsafe fn write_cstr(dst: *mut c_char, cap: usize, src: &str) {
    if dst.is_null() || cap == 0 {
        return;
    }
    let bytes = src.as_bytes();
    let n = bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(bytes.len())
        .min(cap - 1);
    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst as *mut u8, n);
    *(dst as *mut u8).add(n) = 0;
}

/// # Safety
/// FFI contract as per J2534-1.
#[no_mangle]
pub unsafe extern "system" fn PassThruTerm() -> i32 {
    guard_t!(
        "Term",
        {
            remote_session::clear();
            engine::term()
        },
        format_args!("")
    )
}

// ---------------------------------------------------------------------------
// Channels
// ---------------------------------------------------------------------------

/// # Safety
/// `pChannelID` must be a writable u32.
#[no_mangle]
pub unsafe extern "system" fn PassThruConnect(
    DeviceID: c_ulong,
    ProtocolID: c_ulong,
    Flags: c_ulong,
    BaudRate: c_ulong,
    pChannelID: *mut c_ulong,
) -> i32 {
    guard_t!("Connect", {
        if pChannelID.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        if let Some(sess) = remote_session::active() {
            return match sess.connect(
                DeviceID as u32,
                ProtocolID as u32,
                Flags as u32,
                BaudRate as u32,
            ) {
                Ok(ch) => {
                    unsafe { *pChannelID = ch as c_ulong };
                    status::STATUS_NOERROR
                }
                Err(rc) => rc,
            };
        }
        let (rc, ch) = engine::connect(
            DeviceID as u32,
            ProtocolID as u32,
            Flags as u32,
            BaudRate as u32,
        );
        if rc == status::STATUS_NOERROR {
            unsafe { *pChannelID = ch as c_ulong };
        }
        rc
    }, format_args!("dev={DeviceID} proto={ProtocolID} flags={Flags:#x} baud={BaudRate}"))
}

/// # Safety
/// FFI contract as per J2534-1.
#[no_mangle]
pub unsafe extern "system" fn PassThruDisconnect(ChannelID: c_ulong) -> i32 {
    guard_t!(
        "Disconnect",
        if let Some(sess) = remote_session::active() {
            sess.disconnect(ChannelID as u32).err().unwrap_or(status::STATUS_NOERROR)
        } else {
            engine::disconnect(ChannelID as u32)
        },
        format_args!("ch={ChannelID}")
    )
}

// ---------------------------------------------------------------------------
// Filters
// ---------------------------------------------------------------------------

/// # Safety
/// `MaskPtr`/`CodePtr` must be readable for `pMsgFilter->ExtraDataIndex`
/// bytes each; `ExtraDataPtr` readable for the same when a flow-control
/// filter is requested.
#[no_mangle]
pub unsafe extern "system" fn PassThruStartMsgFilter(
    ChannelID: c_ulong,
    FilterType: c_ulong,
    MaskPtr: *mut c_ulong,
    CodePtr: *mut c_ulong,
    ExtraDataPtr: *mut c_ulong,
    pMsgFilterID: *mut c_ulong,
) -> i32 {
    guard_t!("StartMsgFilter", {
        if pMsgFilterID.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        let (proto, mask, code, extra, tx_flags) = match unsafe { decode_filter(MaskPtr, CodePtr, ExtraDataPtr) } {
            Some(v) => v,
            None => return status::ERR_NULL_PARAMETER,
        };
        tlog!(
            "StartMsgFilter PAYLOAD ch={ChannelID} tx_flags={tx_flags:#x} mask={} code={} extra={}",
            hex_bytes(&mask),
            hex_bytes(&code),
            hex_bytes(&extra)
        );
        if let Some(sess) = remote_session::active() {
            let m = remote_session::make_filter_wire_msg(proto, &mask, tx_flags);
            let p = remote_session::make_filter_wire_msg(proto, &code, tx_flags);
            let fc = (!extra.is_empty()).then(|| remote_session::make_filter_wire_msg(proto, &extra, tx_flags));
            return match sess.start_filter(ChannelID as u32, FilterType as u32, &m, &p, fc.as_ref()) {
                Ok(id) => {
                    unsafe { *pMsgFilterID = id as c_ulong };
                    status::STATUS_NOERROR
                }
                Err(rc) => rc,
            };
        }
        let (rc, id) = engine::start_msg_filter_with_flags(
            ChannelID as u32,
            FilterType as u32,
            &mask,
            &code,
            &extra,
            tx_flags,
        );
        if rc == status::STATUS_NOERROR {
            unsafe { *pMsgFilterID = id as c_ulong };
        }
        rc
    }, format_args!("ch={ChannelID} type={FilterType}"))
}

/// # Safety
/// `FilterID` must be a value returned by PassThruStartMsgFilter on this channel.
#[no_mangle]
pub unsafe extern "system" fn PassThruStopMsgFilter(
    ChannelID: c_ulong,
    FilterID: c_ulong,
) -> i32 {
    guard_t!(
        "StopMsgFilter",
        if let Some(sess) = remote_session::active() {
            sess.stop_filter(ChannelID as u32, FilterID as u32)
                .err()
                .unwrap_or(status::STATUS_NOERROR)
        } else {
            engine::stop_msg_filter(ChannelID as u32, FilterID as u32)
        },
        format_args!("ch={ChannelID} f={FilterID}")
    )
}

/// Filters arrive as PASSTHRU_MSG pointers (or compact big-endian CAN ID
/// dwords in unit tests); extract both payload bytes and `TxFlags`.
/// # Safety
/// pointers as documented on PassThruStartMsgFilter.
unsafe fn decode_one_filter_arg(ptr: *mut c_ulong) -> (u32, Vec<u8>, u32) {
    if ptr.is_null() {
        return (0, Vec::new(), 0);
    }
    unsafe {
        // In SAE J2534-1 04.04, pMaskMsg / pPatternMsg / pFlowControlMsg are
        // pointers to PASSTHRU_MSG structs (align 4, NOT necessarily 8 on LP64).
        // Read the first 6 u32 header fields unaligned so 4-byte-aligned
        // PASSTHRU_MSG pointers never trigger misaligned c_ulong dereferences.
        let base = ptr as *const u32;
        let proto = std::ptr::read_unaligned(base);
        let rx_st = std::ptr::read_unaligned(base.add(1));
        let tx_fl = std::ptr::read_unaligned(base.add(2));
        let dsize = std::ptr::read_unaligned(base.add(4)) as usize;
        let extra = std::ptr::read_unaligned(base.add(5)) as usize;
        if ((1..=0x8012).contains(&proto) || (0x1_000C..=0x1_000D).contains(&proto))
            && (1..=68).contains(&dsize)
            && rx_st <= 0x1000
            && tx_fl <= 0x0100_0000
            && extra <= 68
        {
            let data_ptr = (ptr as *const u8).add(24);
            let data = std::slice::from_raw_parts(data_ptr, dsize).to_vec();
            (proto, data, tx_fl)
        } else {
            (0, proto.to_be_bytes().to_vec(), 0)
        }
    }
}

unsafe fn decode_filter(
    mask: *mut c_ulong,
    code: *mut c_ulong,
    extra: *mut c_ulong,
) -> Option<(u32, Vec<u8>, Vec<u8>, Vec<u8>, u32)> {
    if mask.is_null() || code.is_null() {
        return None;
    }
    unsafe {
        let (mask_p, mask_b, mask_fl) = decode_one_filter_arg(mask);
        let (code_p, code_b, code_fl) = decode_one_filter_arg(code);
        let (extra_p, extra_b, extra_fl) = decode_one_filter_arg(extra);
        let proto = if mask_p != 0 {
            mask_p
        } else if code_p != 0 {
            code_p
        } else {
            extra_p
        };
        Some((proto, mask_b, code_b, extra_b, mask_fl | code_fl | extra_fl))
    }
}

// ---------------------------------------------------------------------------
// Message I/O
// ---------------------------------------------------------------------------

/// # Safety
/// `pMsgArray` must be a valid array of `*pNumMsgs` PASSTHRU_MSG structs.
#[no_mangle]
pub unsafe extern "system" fn PassThruWriteMsgs(
    ChannelID: c_ulong,
    pMsgArray: *mut PASSTHRU_MSG,
    pNumMsgs: *mut c_ulong,
    Timeout: c_ulong,
) -> i32 {
    guard_t!("WriteMsgs", {
        if pMsgArray.is_null() || pNumMsgs.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        let n = unsafe { *pNumMsgs } as usize;
        if n == 0 {
            return status::ERR_INVALID_MSG;
        }
        let arr = unsafe { slice::from_raw_parts_mut(pMsgArray, n) };
        if let Some(sess) = remote_session::active() {
            let wire_msgs: Vec<_> = arr.iter().map(remote_session::ffi_to_wire).collect();
            let (rc, done) = sess.write_msgs(ChannelID as u32, &wire_msgs, Timeout as u32);
            unsafe { *pNumMsgs = done as c_ulong };
            return rc;
        }
        let mut msgs: Vec<_> = arr.iter().map(backend::Msg::from_ffi).collect();
        let (rc, done) = engine::write_msgs(ChannelID as u32, &mut msgs, ms(Timeout));
        unsafe { *pNumMsgs = done as c_ulong };
        rc
    }, write_msgs_trace(pMsgArray, pNumMsgs, Timeout))
}

fn write_msgs_trace(arr: *mut PASSTHRU_MSG, n: *mut c_ulong, timeout: c_ulong) -> String {
    unsafe {
        if arr.is_null() || n.is_null() {
            return "null".into();
        }
        let cnt = (*n) as usize;
        let m = &*arr;
        format!(
            "ch? n={} t={}ms data={}",
            cnt,
            timeout,
            m.payload()
                .iter()
                .map(|b| format!("{b:02X}"))
                .collect::<Vec<_>>()
                .join(" ")
        )
    }
}

/// # Safety
/// `pMsgArray` must be a valid array of `*pNumMsgs` PASSTHRU_MSG structs.
#[no_mangle]
pub unsafe extern "system" fn PassThruReadMsgs(
    ChannelID: c_ulong,
    pMsgArray: *mut PASSTHRU_MSG,
    pNumMsgs: *mut c_ulong,
    Timeout: c_ulong,
) -> i32 {
    guard_t!("ReadMsgs", {
        if pMsgArray.is_null() || pNumMsgs.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        let want = unsafe { *pNumMsgs } as usize;
        if want == 0 {
            return status::ERR_INVALID_MSG;
        }
        let arr = unsafe { slice::from_raw_parts_mut(pMsgArray, want) };
        if let Some(sess) = remote_session::active() {
            let (rc, got) = sess.read_msgs(ChannelID as u32, want as u32, Timeout as u32);
            let mut written = 0usize;
            for (m, slot) in got.iter().zip(arr.iter_mut()) {
                if remote_session::wire_to_ffi(m, slot) {
                    written += 1;
                }
            }
            unsafe { *pNumMsgs = written as c_ulong };
            return rc;
        }
        let (rc, got) = engine::read_msgs(ChannelID as u32, want, ms(Timeout));
        let mut written = 0usize;
        for (m, slot) in got.iter().zip(arr.iter_mut()) {
            if m.write_to_ffi(slot) {
                written += 1;
                // Log the exact bytes handed back to the app — DAS silently
                // rejects replies it doesn't like, and without this we can't
                // see what it was given.
                let hex: Vec<String> = m.data.iter().map(|b| format!("{b:02X}")).collect();
                tlog!(
                    "ReadMsgs MSG ch={ChannelID} proto={:#06X} rx={:#06X} ts={} edi={} data={}",
                    m.protocol_id,
                    m.rx_status,
                    m.timestamp,
                    m.extra_data_index,
                    hex.join(" ")
                );
            }
        }
        unsafe { *pNumMsgs = written as c_ulong };
        if written == 0 && (rc == status::STATUS_NOERROR || rc == status::ERR_TIMEOUT) {
            match engine::active_persona().empty_read_status {
                profiles::EmptyReadStatus::AlwaysBufferEmpty => status::ERR_BUFFER_EMPTY,
                profiles::EmptyReadStatus::Standard => {
                    if Timeout == 0 {
                        status::ERR_BUFFER_EMPTY
                    } else {
                        status::ERR_TIMEOUT
                    }
                }
            }
        } else {
            rc
        }
    }, format_args!("ch={ChannelID} want={} t={Timeout}", unsafe { *pNumMsgs }))
}

/// # Safety
/// FFI contract as per J2534-1.
#[no_mangle]
pub unsafe extern "system" fn PassThruGetStatus(ChannelID: c_ulong) -> i32 {
    guard_t!("GetStatus", engine::read_status(ChannelID as u32), format_args!("ch={ChannelID}"))
}

fn ms(t: c_ulong) -> Duration {
    // Timeout=0 means "return immediately with whatever is available"
    // (ERR_BUFFER_EMPTY if nothing). DAS polls ReadMsgs with t=0 and force-
    // kills its response thread if the call parks; treating 0 as
    // block-forever wedged the whole DAS init sequence.
    Duration::from_millis(t as u64)
}

// ---------------------------------------------------------------------------
// Ioctl
// ---------------------------------------------------------------------------

/// # Safety
/// `pParams` must be a valid SCONFIG_LIST whose `pSCONFIG` array is valid.
#[no_mangle]
pub unsafe extern "system" fn PassThruIoctl(
    ChannelID: c_ulong,
    IoctlID: c_ulong,
    pInput: *mut c_void,
    pOutput: *mut c_void,
) -> i32 {
    guard_t!("Ioctl", {
        if let Some(sess) = remote_session::active() {
            return remote_session::ioctl(&sess, ChannelID as u32, IoctlID as u32, pInput, pOutput);
        }
        match IoctlID as u32 {
            ioctl::GET_CONFIG => {
                if pInput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let list = unsafe { &*(pInput as *const SCONFIG_LIST) };
                if list.ConfigPtr.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let arr =
                    unsafe { slice::from_raw_parts_mut(list.ConfigPtr as *mut SCONFIG, list.NumOfParams as usize) };
                let mut pairs: Vec<(u32, u32)> =
                    arr.iter().map(|c| (c.Parameter as u32, c.Value as u32)).collect();
                let rc = engine::ioctl_get_config(ChannelID as u32, &mut pairs);
                for (c, (_, v)) in arr.iter_mut().zip(&pairs) {
                    c.Value = *v;
                }
                tlog!(
                    "Ioctl GET_CONFIG ch={ChannelID} rc={rc:#06X} [{}]",
                    format_config_pairs(&pairs)
                );
                rc
            }
            ioctl::SET_CONFIG => {
                if pInput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let list = unsafe { &*(pInput as *const SCONFIG_LIST) };
                if list.ConfigPtr.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let arr =
                    unsafe { slice::from_raw_parts(list.ConfigPtr as *const SCONFIG, list.NumOfParams as usize) };
                let pairs: Vec<(u32, u32)> =
                    arr.iter().map(|c| (c.Parameter as u32, c.Value as u32)).collect();
                tlog!(
                    "Ioctl SET_CONFIG ch={ChannelID} [{}]",
                    format_config_pairs(&pairs)
                );
                engine::ioctl_set_config(ChannelID as u32, &pairs)
            }
            ioctl::READ_VBATT => {
                if pOutput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let (rc, mv) = engine::ioctl_read_vbatt();
                if rc == status::STATUS_NOERROR {
                    unsafe { *(pOutput as *mut c_ulong) = mv as c_ulong };
                    tlog!("Ioctl READ_VBATT mv={mv}");
                }
                rc
            }
            ioctl::READ_PROG_VOLTAGE => {
                if pOutput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let (rc, mv) = engine::ioctl_read_prog_voltage();
                if rc == status::STATUS_NOERROR {
                    unsafe { *(pOutput as *mut c_ulong) = mv as c_ulong };
                }
                rc
            }
            ioctl::FIVE_BAUD_INIT => {
                if pInput.is_null() || pOutput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let inb = unsafe { &*(pInput as *const SBYTE_ARRAY) };
                if inb.BytePtr.is_null() || inb.NumOfBytes < 1 {
                    return status::ERR_INVALID_MSG;
                }
                let bytes = unsafe { slice::from_raw_parts(inb.BytePtr as *const u8, inb.NumOfBytes as usize) };
                let addr = bytes[0];
                tlog!("Ioctl FIVE_BAUD_INIT ch={ChannelID} addr={addr:#04X}");
                let (rc, resp) = engine::ioctl_five_baud_init(ChannelID as u32, addr, Duration::from_secs(5));
                if rc == status::STATUS_NOERROR {
                    let outb = unsafe { &mut *(pOutput as *mut SBYTE_ARRAY) };
                    if outb.BytePtr.is_null() || outb.NumOfBytes < 2 {
                        return status::ERR_INVALID_MSG;
                    }
                    let ob = unsafe { slice::from_raw_parts_mut(outb.BytePtr as *mut u8, 2) };
                    ob.copy_from_slice(&resp);
                    outb.NumOfBytes = 2;
                    tlog!(
                        "Ioctl FIVE_BAUD_INIT ch={ChannelID} kw={:02X} {:02X}",
                        resp[0],
                        resp[1]
                    );
                }
                rc
            }
            ioctl::FAST_INIT => {
                if pInput.is_null() || pOutput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let req = unsafe { &*(pInput as *const PASSTHRU_MSG) };
                let m = backend::Msg::from_ffi(req);
                tlog!(
                    "Ioctl FAST_INIT ch={ChannelID} tx={}",
                    hex_bytes(&m.data)
                );
                let (rc, resp) = engine::ioctl_fast_init(ChannelID as u32, &m, Duration::from_secs(5));
                if rc == status::STATUS_NOERROR {
                    let out = unsafe { &mut *(pOutput as *mut PASSTHRU_MSG) };
                    if !resp.write_to_ffi(out) {
                        return status::ERR_BUFFER_OVERFLOW;
                    }
                    tlog!(
                        "Ioctl FAST_INIT ch={ChannelID} rx={}",
                        hex_bytes(&resp.data)
                    );
                }
                rc
            }
            ioctl::CLEAR_TX_BUFFER
            | ioctl::CLEAR_RX_BUFFER
            | ioctl::CLEAR_PERIODIC_MSGS
            | ioctl::CLEAR_MSG_FILTERS
            | ioctl::CLEAR_FUNCT_MSG_LOOKUP_TABLE => {
                engine::ioctl_clear(ChannelID as u32, IoctlID as u32)
            }
            ioctl::ADD_TO_FUNCT_MSG_LOOKUP_TABLE | ioctl::DELETE_FROM_FUNCT_MSG_LOOKUP_TABLE => {
                if pInput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let inb = unsafe { &*(pInput as *const SBYTE_ARRAY) };
                if inb.BytePtr.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let bytes = unsafe { slice::from_raw_parts(inb.BytePtr as *const u8, inb.NumOfBytes as usize) };
                engine::ioctl_funct_lookup(
                    IoctlID as u32 == ioctl::ADD_TO_FUNCT_MSG_LOOKUP_TABLE,
                    bytes,
                )
            }
            ioctl::SW_CAN_HS | ioctl::SW_CAN_NS => {
                engine::ioctl_sw_can_mode(
                    ChannelID as u32,
                    IoctlID as u32 == ioctl::SW_CAN_HS,
                )
            }
            ioctl::GET_DEVICE_INFO | ioctl::GET_PROTOCOL_INFO => {
                // SAE J2534-2:
                // - GET_DEVICE_INFO: (DeviceID, 0x800C, NULL, SPARAM_LIST*) [or pInput if pOutput is NULL]
                // - GET_PROTOCOL_INFO: either (DeviceID, 0x800D, &ProtocolID, SPARAM_LIST*)
                //   before Connect, or (ChannelID, 0x800D, NULL, SPARAM_LIST*) on an open channel.
                let proto_query = IoctlID as u32 == ioctl::GET_PROTOCOL_INFO
                    && !pInput.is_null()
                    && !pOutput.is_null();
                let ptr = if !pOutput.is_null() { pOutput } else { pInput };
                if ptr.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let list = unsafe { &*(ptr as *const SPARAM_LIST) };
                if list.ParamPtr.is_null() && list.NumOfParams > 0 {
                    return status::ERR_NULL_PARAMETER;
                }
                let arr = if list.NumOfParams == 0 {
                    &mut []
                } else {
                    unsafe { slice::from_raw_parts_mut(list.ParamPtr as *mut SPARAM, list.NumOfParams as usize) }
                };
                let mut triples: Vec<(u32, u32, u32)> = arr
                    .iter()
                    .map(|p| (p.Parameter, p.Value, p.Supported))
                    .collect();
                let rc = if IoctlID as u32 == ioctl::GET_DEVICE_INFO {
                    engine::ioctl_get_device_info(ChannelID as u32, &mut triples)
                } else if proto_query {
                    let proto_id = unsafe { *(pInput as *const c_ulong) as u32 };
                    engine::ioctl_get_protocol_info_by_id(ChannelID as u32, proto_id, &mut triples)
                } else {
                    engine::ioctl_get_protocol_info(ChannelID as u32, &mut triples)
                };
                if rc == status::STATUS_NOERROR {
                    for (dst, (_, v, s)) in arr.iter_mut().zip(&triples) {
                        dst.Value = *v;
                        dst.Supported = *s;
                    }
                }
                rc
            }
            _ => status::ERR_INVALID_IOCTL_ID,
        }
    }, format_args!("ch={ChannelID} id={IoctlID:#x} in={:p} out={:p}", pInput, pOutput))
}

// Allow `c_void` in the signature above.
use std::ffi::c_void;

/// # Safety
/// FFI contract as per J2534-1.
#[no_mangle]
pub unsafe extern "system" fn PassThruSetProgrammingVoltage(
    DeviceID: c_ulong,
    Pin: c_ulong,
    Voltage: c_ulong,
) -> i32 {
    guard_t!(
        "SetProgVoltage",
        if let Some(sess) = remote_session::active() {
            sess.set_programming_voltage(DeviceID as u32, Pin as u32, Voltage as u32)
                .err()
                .unwrap_or(status::STATUS_NOERROR)
        } else {
            engine::set_programming_voltage(DeviceID as u32, Pin as u32, Voltage as u32)
        },
        format_args!("dev={DeviceID} pin={Pin} v={Voltage}")
    )
}

// ---------------------------------------------------------------------------
// Periodic messages
// ---------------------------------------------------------------------------

/// # Safety
/// `pMsg` must point to a valid PASSTHRU_MSG; `pPeriodicMsgID` writable.
#[no_mangle]
pub unsafe extern "system" fn PassThruStartPeriodicMsg(
    ChannelID: c_ulong,
    pMsg: *mut PASSTHRU_MSG,
    pPeriodicMsgID: *mut c_ulong,
    Interval: c_ulong,
) -> i32 {
    guard_t!("StartPeriodicMsg", {
        if pMsg.is_null() || pPeriodicMsgID.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        if let Some(sess) = remote_session::active() {
            let wm = remote_session::ffi_to_wire(unsafe { &*pMsg });
            return match sess.start_periodic(ChannelID as u32, &wm, Interval as u32) {
                Ok(id) => {
                    unsafe { *pPeriodicMsgID = id as c_ulong };
                    status::STATUS_NOERROR
                }
                Err(rc) => rc,
            };
        }
        let m = backend::Msg::from_ffi(unsafe { &*pMsg });
        let (rc, id) = engine::start_periodic(ChannelID as u32, &m, Interval as u32);
        if rc == status::STATUS_NOERROR {
            unsafe { *pPeriodicMsgID = id as c_ulong };
        }
        rc
    }, format_args!("ch={ChannelID} interval={Interval}"))
}

/// # Safety
/// FFI contract as per J2534-1.
#[no_mangle]
pub unsafe extern "system" fn PassThruStopPeriodicMsg(
    ChannelID: c_ulong,
    PeriodicMsgID: c_ulong,
) -> i32 {
    guard_t!(
        "StopPeriodicMsg",
        if let Some(sess) = remote_session::active() {
            sess.stop_periodic(ChannelID as u32, PeriodicMsgID as u32)
                .err()
                .unwrap_or(status::STATUS_NOERROR)
        } else {
            let _ = ChannelID;
            engine::stop_periodic(PeriodicMsgID as u32)
        },
        format_args!("id={PeriodicMsgID}")
    )
}

// ---------------------------------------------------------------------------
// Vendor/legacy exports (match Autel's own DLL surface)
// ---------------------------------------------------------------------------

/// # Safety
/// FFI contract as per J2534-1.
#[no_mangle]
pub unsafe extern "system" fn PassThruResetBoard(DeviceID: c_ulong) -> i32 {
    let _ = DeviceID;
    guard_t!("ResetBoard", engine::reset_board(), format_args!(""))
}

/// # Safety
/// `pError` must be writable for at least 80 bytes (MAX_ERROR_STRING).
#[no_mangle]
pub unsafe extern "system" fn PassThruGetLastError(pError: *mut c_char) -> i32 {
    guard!({
        if pError.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        if let Some(sess) = remote_session::active() {
            if let Ok(msg) = sess.last_error() {
                unsafe { write_cstr(pError, j2534_spec::ERROR_DESCRIPTION_MAX, &msg) };
                return status::STATUS_NOERROR;
            }
        }
        let msg = engine::LAST_ERROR.lock().map(|s| s.clone()).unwrap_or_default();
        unsafe { write_cstr(pError, j2534_spec::ERROR_DESCRIPTION_MAX, &msg) };
        status::STATUS_NOERROR
    })
}

/// Autel's driver exports this; on modern VCIs loading data is a no-op
/// success (the device firmware is updated out-of-band).
/// # Safety
/// FFI contract as per the vendor header.
#[no_mangle]
pub unsafe extern "system" fn PassThruLoadData(
    _DeviceID: c_ulong,
    _pBuffer: *mut c_ulong,
    _Size: c_ulong,
) -> i32 {
    status::STATUS_NOERROR
}

/// # Safety
/// `pSerial` must be writable for at least 17 bytes.
#[no_mangle]
pub unsafe extern "system" fn PassThruGetSerial(pSerial: *mut c_char) -> i32 {
    guard!({
        if pSerial.is_null() {
            return status::ERR_NULL_PARAMETER;
        }
        let serial = engine::active_persona()
            .identity_override
            .and_then(|o| o.serial)
            .unwrap_or_else(backend::device_serial);
        unsafe { write_cstr(pSerial, 17, &serial) };
        status::STATUS_NOERROR
    })
}

// Silence unused warnings for config in some cfg combinations.
const _: fn() = || {
    let _ = config::DATA_RATE;
};
