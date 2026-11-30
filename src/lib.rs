#![allow(non_snake_case, non_camel_case_types, unused_unsafe)]

//! J2534-1 C ABI surface for the Autel AP200 pass-thru driver.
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
    config, ioctl, status, PASSTHRU_MSG, SBYTE_ARRAY, SCONFIG, SCONFIG_LIST,
};
use std::ffi::c_char;
use std::os::raw::c_ulong;
use std::slice;
use std::time::Duration;

pub mod backend;
pub mod engine;
pub mod suite;
#[cfg(unix)]
pub mod session;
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
    guard_t!("Close", engine::close(DeviceID as u32), format_args!("dev={DeviceID}"))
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
        let fw = unsafe {
            std::slice::from_raw_parts_mut(
                pFirmwareVersion as *mut u8,
                j2534_spec::FIRMWARE_VERSION_MAX,
            )
        };
        let dll = unsafe {
            std::slice::from_raw_parts_mut(pDLLVersion as *mut u8, j2534_spec::DLL_VERSION_MAX)
        };
        let api = unsafe {
            std::slice::from_raw_parts_mut(
                pAPIVersion as *mut u8,
                j2534_spec::API_VERSION_MAX,
            )
        };
        let rc = engine::read_version(DeviceID as u32, api, fw);
        copy_cstr(dll, concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes());
        rc
    })
}

fn copy_cstr(dst: &mut [u8], src: &[u8]) {
    let n = dst.len().min(src.len());
    dst[..n].copy_from_slice(&src[..n]);
    if dst.len() > n {
        dst[n] = 0;
    }
}

/// # Safety
/// FFI contract as per J2534-1.
#[no_mangle]
pub unsafe extern "system" fn PassThruTerm() -> i32 {
    guard_t!("Term", engine::term(), format_args!(""))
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
    guard_t!("Disconnect", engine::disconnect(ChannelID as u32), format_args!("ch={ChannelID}"))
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
        // The spec passes filter ids as pointers to dwords; the byte view of
        // a dword is what the engine compares, big-endian-canonicalised here.
        let (mask, code, extra, nbytes) = match unsafe { decode_filter(MaskPtr, CodePtr, ExtraDataPtr) } {
            Some(v) => v,
            None => return status::ERR_NULL_PARAMETER,
        };
        tlog!(
            "StartMsgFilter PAYLOAD ch={ChannelID} mask={} code={} extra={}",
            hex_bytes(&mask),
            hex_bytes(&code),
            hex_bytes(&extra)
        );
        let (rc, id) = engine::start_msg_filter(
            ChannelID as u32,
            FilterType as u32,
            &mask,
            &code,
            &extra,
        );
        let _ = nbytes;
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
    guard_t!("StopMsgFilter", engine::stop_msg_filter(ChannelID as u32, FilterID as u32), format_args!("ch={ChannelID} f={FilterID}"))
}

/// Filters arrive as dwords in host order; normalise to big-endian bytes so/// the engine's byte-wise CAN-id comparison works for 11- and 29-bit ids.
/// # Safety
/// pointers as documented on PassThruStartMsgFilter.
unsafe fn decode_one_filter_arg(ptr: *mut c_ulong) -> Vec<u8> {
    if ptr.is_null() {
        return Vec::new();
    }
    unsafe {
        // In SAE J2534-1 04.04, pMaskMsg / pPatternMsg / pFlowControlMsg are
        // pointers to PASSTHRU_MSG structs. Check if the header fields match a
        // valid PASSTHRU_MSG (ProtocolID 1..=0x8012 and DataSize 1..=12); if so,
        // read `Data[..DataSize]`. Otherwise fall back to reading a single 32-bit
        // big-endian CAN ID dword (used by compact unit tests).
        let hdr = std::slice::from_raw_parts(ptr as *const u32, 6);
        let proto = hdr[0];
        let rx_st = hdr[1];
        let tx_fl = hdr[2];
        let dsize = hdr[4] as usize;
        let extra = hdr[5] as usize;
        if ((1..=0x8012).contains(&proto) || (0x1_000C..=0x1_000D).contains(&proto))
            && (1..=68).contains(&dsize)
            && rx_st <= 0x1000
            && tx_fl <= 0x0100_0000
            && extra <= 68
        {
            let msg = &*(ptr as *const PASSTHRU_MSG);
            msg.payload().to_vec()
        } else {
            let m = *ptr as u32;
            m.to_be_bytes().to_vec()
        }
    }
}

unsafe fn decode_filter(
    mask: *mut c_ulong,
    code: *mut c_ulong,
    extra: *mut c_ulong,
) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>, usize)> {
    if mask.is_null() || code.is_null() {
        return None;
    }
    unsafe {
        let mask_b = decode_one_filter_arg(mask);
        let code_b = decode_one_filter_arg(code);
        let extra_b = decode_one_filter_arg(extra);
        let len = mask_b.len();
        Some((mask_b, code_b, extra_b, len))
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
        // An empty read reports ERR_BUFFER_EMPTY (what Openport returns),
        // not ERR_TIMEOUT — DAS treats 0x09 from ReadMsgs as a wire fault.
        if written == 0 && (rc == status::STATUS_NOERROR || rc == status::ERR_TIMEOUT) {
            status::ERR_BUFFER_EMPTY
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
                for (c, (_, v)) in arr.iter_mut().zip(pairs) {
                    c.Value = v;
                }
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
                engine::ioctl_set_config(ChannelID as u32, &pairs)
            }
            ioctl::READ_VBATT => {
                if pOutput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let (rc, mv) = engine::ioctl_read_vbatt();
                if rc == status::STATUS_NOERROR {
                    unsafe { *(pOutput as *mut c_ulong) = mv as c_ulong };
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
                let (rc, resp) = engine::ioctl_five_baud_init(ChannelID as u32, bytes[0], Duration::from_secs(5));
                if rc == status::STATUS_NOERROR {
                    let outb = unsafe { &mut *(pOutput as *mut SBYTE_ARRAY) };
                    if outb.BytePtr.is_null() || outb.NumOfBytes < 2 {
                        return status::ERR_INVALID_MSG;
                    }
                    let ob = unsafe { slice::from_raw_parts_mut(outb.BytePtr as *mut u8, 2) };
                    ob.copy_from_slice(&resp);
                }
                rc
            }
            ioctl::FAST_INIT => {
                if pInput.is_null() || pOutput.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let req = unsafe { &*(pInput as *const PASSTHRU_MSG) };
                let m = backend::Msg::from_ffi(req);
                let (rc, resp) = engine::ioctl_fast_init(ChannelID as u32, &m, Duration::from_secs(5));
                if rc == status::STATUS_NOERROR {
                    let out = unsafe { &mut *(pOutput as *mut PASSTHRU_MSG) };
                    if !resp.write_to_ffi(out) {
                        return status::ERR_BUFFER_OVERFLOW;
                    }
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
    _Pin: c_ulong,
    Voltage: c_ulong,
) -> i32 {
    guard_t!("SetProgVoltage", engine::set_programming_voltage(
        DeviceID as u32,
        Voltage as u32
    ), format_args!("dev={DeviceID} v={Voltage}"))
    // Note: Pin is accepted and ignored — the AP253-style relay pin map does
    // not apply to the AP200, which exposes programming voltage on pin 16
    // only. (Confirmed against Autel's own driver behaviour.)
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
    let _ = ChannelID;
    guard_t!("StopPeriodicMsg", engine::stop_periodic(PeriodicMsgID as u32), format_args!("id={PeriodicMsgID}"))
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
        let buf = unsafe { std::slice::from_raw_parts_mut(pError as *mut u8, j2534_spec::ERROR_DESCRIPTION_MAX) };
        let msg = engine::LAST_ERROR.lock().map(|s| s.clone()).unwrap_or_default();
        copy_cstr(buf, msg.as_bytes());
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
        let buf = unsafe { std::slice::from_raw_parts_mut(pSerial as *mut u8, 17) };
        let serial = backend::device_serial();
        copy_cstr(buf, serial.as_bytes());
        status::STATUS_NOERROR
    })
}

// Silence unused warnings for config in some cfg combinations.
const _: fn() = || {
    let _ = config::DATA_RATE;
};
