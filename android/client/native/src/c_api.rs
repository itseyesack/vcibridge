// SPDX-License-Identifier: Apache-2.0
//! The J2534-1 v04.04 C API (feature `c-api`): `PassThruOpen` and friends,
//! forwarded over the session the app attached with
//! `PassThruClient.attach` (Kotlin) or [`passthru_attach_fd`] (C).
//!
//! ABI as on 64-bit Linux/Android J2534 hosts: `unsigned long` parameters,
//! `PASSTHRU_MSG`/`SCONFIG` with 32-bit fields (24-byte message header).

use crate::client::{Session, Status};
use crate::wire::{self, ioctl_shapes, status, Param, Shape, WireMsg};
use std::ffi::{c_char, c_ulong, c_void};
use std::sync::{Arc, Mutex};

#[repr(C)]
pub struct PASSTHRU_MSG {
    pub ProtocolID: u32,
    pub RxStatus: u32,
    pub TxFlags: u32,
    pub Timestamp: u32,
    pub DataSize: u32,
    pub ExtraDataIndex: u32,
    pub Data: [u8; wire::MSG_DATA_MAX],
}

#[repr(C)]
pub struct SCONFIG {
    pub Parameter: u32,
    pub Value: u32,
}

#[repr(C)]
pub struct SCONFIG_LIST {
    pub NumOfParams: u32,
    pub ConfigPtr: *mut SCONFIG,
}

#[repr(C)]
pub struct SPARAM {
    pub Parameter: u32,
    pub Value: u32,
    pub Supported: u32,
}

#[repr(C)]
pub struct SPARAM_LIST {
    pub NumOfParams: u32,
    pub ParamPtr: *mut SPARAM,
}

#[repr(C)]
pub struct SBYTE_ARRAY {
    pub NumOfBytes: u32,
    pub BytePtr: *mut u8,
}

static SESSION: Mutex<Option<Arc<Session>>> = Mutex::new(None);
/// Error text for failures that never reached the implementer.
static LOCAL_ERROR: Mutex<Option<String>> = Mutex::new(None);

fn session() -> Result<Arc<Session>, Status> {
    match SESSION.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        Some(s) if !s.is_dead() => Ok(s.clone()),
        _ => {
            set_local_error("no VCI session: connect through the pass-thru service first");
            Err(status::ERR_DEVICE_NOT_CONNECTED)
        }
    }
}

fn set_local_error(msg: &str) {
    *LOCAL_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = Some(msg.to_string());
}

fn clear_local_error() {
    *LOCAL_ERROR.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Run a call; a panic becomes `ERR_FAILED` instead of unwinding into C.
fn guard(f: impl FnOnce() -> Result<(), Status>) -> i32 {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(Ok(())) => {
            clear_local_error();
            status::NOERROR
        }
        Ok(Err(st)) => st,
        Err(_) => {
            set_local_error("internal error in the pass-thru client");
            status::ERR_FAILED
        }
    }
}

/// Attach the session socket (one end of a stream socketpair from the
/// implementer). Takes ownership of `fd`; replaces any earlier session.
/// Returns 0 or a J2534 status.
#[no_mangle]
pub extern "C" fn passthru_attach_fd(fd: i32) -> i32 {
    if fd < 0 {
        return status::ERR_NULL_PARAMETER;
    }
    #[cfg(unix)]
    {
        use std::os::fd::FromRawFd;
        // SAFETY: the caller hands over ownership of `fd`.
        let stream = unsafe { std::os::unix::net::UnixStream::from_raw_fd(fd) };
        match Session::handshake(stream, "") {
            Ok(s) => {
                *SESSION.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(s));
                status::NOERROR
            }
            Err(st) => {
                set_local_error("session handshake failed");
                st
            }
        }
    }
    #[cfg(not(unix))]
    status::ERR_NOT_SUPPORTED
}

/// Drop the session (closing it ends the implementer's side too).
#[no_mangle]
pub extern "C" fn passthru_detach() {
    *SESSION.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

// JNI entry points for org.vcibridge.passthru.client.PassThruClient
// (plain ints, so no JNI helpers are needed).
#[no_mangle]
pub extern "system" fn Java_org_vcibridge_passthru_client_PassThruClient_nativeAttach(
    _env: *mut c_void,
    _class: *mut c_void,
    fd: i32,
) -> i32 {
    passthru_attach_fd(fd)
}

#[no_mangle]
pub extern "system" fn Java_org_vcibridge_passthru_client_PassThruClient_nativeDetach(
    _env: *mut c_void,
    _class: *mut c_void,
) {
    passthru_detach()
}

#[no_mangle]
pub extern "system" fn Java_org_vcibridge_passthru_client_PassThruClient_nativeIsAttached(
    _env: *mut c_void,
    _class: *mut c_void,
) -> u8 {
    SESSION.lock().map(|g| g.as_ref().is_some_and(|s| !s.is_dead())).unwrap_or(false) as u8
}

unsafe fn cstr_in(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned()
}

/// Copy `s` into a J2534 80-byte string buffer.
unsafe fn cstr_out(p: *mut c_char, s: &str) {
    if p.is_null() {
        return;
    }
    let b = s.as_bytes();
    let n = b.len().min(79);
    std::ptr::copy_nonoverlapping(b.as_ptr() as *const c_char, p, n);
    *p.add(n) = 0;
}

unsafe fn msg_in(m: *const PASSTHRU_MSG) -> WireMsg {
    let m = &*m;
    let n = (m.DataSize as usize).min(wire::MSG_DATA_MAX);
    WireMsg {
        protocol_id: m.ProtocolID,
        rx_status: m.RxStatus,
        tx_flags: m.TxFlags,
        timestamp: m.Timestamp,
        extra_data_index: m.ExtraDataIndex,
        data: m.Data[..n].to_vec(),
    }
}

unsafe fn msg_out(dst: *mut PASSTHRU_MSG, m: &WireMsg) {
    let d = &mut *dst;
    let n = m.data.len().min(wire::MSG_DATA_MAX);
    d.ProtocolID = m.protocol_id;
    d.RxStatus = m.rx_status;
    d.TxFlags = m.tx_flags;
    d.Timestamp = m.timestamp;
    d.DataSize = n as u32;
    d.ExtraDataIndex = m.extra_data_index;
    d.Data[..n].copy_from_slice(&m.data[..n]);
}

#[no_mangle]
pub unsafe extern "C" fn PassThruOpen(pName: *const c_void, pDeviceID: *mut c_ulong) -> i32 {
    guard(|| {
        if pDeviceID.is_null() {
            return Err(status::ERR_NULL_PARAMETER);
        }
        let id = session()?.open(&cstr_in(pName as *const c_char))?;
        *pDeviceID = id as c_ulong;
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn PassThruClose(DeviceID: c_ulong) -> i32 {
    guard(|| session()?.close(DeviceID as u32))
}

#[no_mangle]
pub unsafe extern "C" fn PassThruConnect(
    DeviceID: c_ulong,
    ProtocolID: c_ulong,
    Flags: c_ulong,
    BaudRate: c_ulong,
    pChannelID: *mut c_ulong,
) -> i32 {
    guard(|| {
        if pChannelID.is_null() {
            return Err(status::ERR_NULL_PARAMETER);
        }
        let ch = session()?.connect(DeviceID as u32, ProtocolID as u32, Flags as u32, BaudRate as u32)?;
        *pChannelID = ch as c_ulong;
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn PassThruDisconnect(ChannelID: c_ulong) -> i32 {
    guard(|| session()?.disconnect(ChannelID as u32))
}

#[no_mangle]
pub unsafe extern "C" fn PassThruReadMsgs(
    ChannelID: c_ulong,
    pMsg: *mut PASSTHRU_MSG,
    pNumMsgs: *mut c_ulong,
    Timeout: c_ulong,
) -> i32 {
    guard(|| {
        if pMsg.is_null() || pNumMsgs.is_null() {
            return Err(status::ERR_NULL_PARAMETER);
        }
        let want = *pNumMsgs as u32;
        let s = match session() {
            Ok(s) => s,
            Err(st) => {
                *pNumMsgs = 0;
                return Err(st);
            }
        };
        let (st, msgs) = s.read_msgs(ChannelID as u32, want, Timeout as u32);
        let n = msgs.len().min(want as usize);
        for (i, m) in msgs.iter().take(n).enumerate() {
            msg_out(pMsg.add(i), m);
        }
        *pNumMsgs = n as c_ulong;
        if st == 0 { Ok(()) } else { Err(st) }
    })
}

#[no_mangle]
pub unsafe extern "C" fn PassThruWriteMsgs(
    ChannelID: c_ulong,
    pMsg: *mut PASSTHRU_MSG,
    pNumMsgs: *mut c_ulong,
    Timeout: c_ulong,
) -> i32 {
    guard(|| {
        if pMsg.is_null() || pNumMsgs.is_null() {
            return Err(status::ERR_NULL_PARAMETER);
        }
        let msgs: Vec<WireMsg> = (0..*pNumMsgs as usize).map(|i| msg_in(pMsg.add(i))).collect();
        let s = match session() {
            Ok(s) => s,
            Err(st) => {
                *pNumMsgs = 0;
                return Err(st);
            }
        };
        let (st, n) = s.write_msgs(ChannelID as u32, &msgs, Timeout as u32);
        *pNumMsgs = n as c_ulong;
        if st == 0 { Ok(()) } else { Err(st) }
    })
}

#[no_mangle]
pub unsafe extern "C" fn PassThruStartPeriodicMsg(
    ChannelID: c_ulong,
    pMsg: *mut PASSTHRU_MSG,
    pMsgID: *mut c_ulong,
    TimeInterval: c_ulong,
) -> i32 {
    guard(|| {
        if pMsg.is_null() || pMsgID.is_null() {
            return Err(status::ERR_NULL_PARAMETER);
        }
        let id = session()?.start_periodic(ChannelID as u32, &msg_in(pMsg), TimeInterval as u32)?;
        *pMsgID = id as c_ulong;
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn PassThruStopPeriodicMsg(ChannelID: c_ulong, MsgID: c_ulong) -> i32 {
    guard(|| session()?.stop_periodic(ChannelID as u32, MsgID as u32))
}

#[no_mangle]
pub unsafe extern "C" fn PassThruStartMsgFilter(
    ChannelID: c_ulong,
    FilterType: c_ulong,
    pMaskMsg: *mut PASSTHRU_MSG,
    pPatternMsg: *mut PASSTHRU_MSG,
    pFlowControlMsg: *mut PASSTHRU_MSG,
    pFilterID: *mut c_ulong,
) -> i32 {
    guard(|| {
        if pMaskMsg.is_null() || pPatternMsg.is_null() || pFilterID.is_null() {
            return Err(status::ERR_NULL_PARAMETER);
        }
        let flow = (!pFlowControlMsg.is_null()).then(|| msg_in(pFlowControlMsg));
        let id = session()?.start_filter(
            ChannelID as u32,
            FilterType as u32,
            &msg_in(pMaskMsg),
            &msg_in(pPatternMsg),
            flow.as_ref(),
        )?;
        *pFilterID = id as c_ulong;
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn PassThruStopMsgFilter(ChannelID: c_ulong, FilterID: c_ulong) -> i32 {
    guard(|| session()?.stop_filter(ChannelID as u32, FilterID as u32))
}

#[no_mangle]
pub unsafe extern "C" fn PassThruSetProgrammingVoltage(DeviceID: c_ulong, PinNumber: c_ulong, Voltage: c_ulong) -> i32 {
    guard(|| session()?.set_programming_voltage(DeviceID as u32, PinNumber as u32, Voltage as u32))
}

#[no_mangle]
pub unsafe extern "C" fn PassThruReadVersion(
    DeviceID: c_ulong,
    pFirmwareVersion: *mut c_char,
    pDllVersion: *mut c_char,
    pApiVersion: *mut c_char,
) -> i32 {
    guard(|| {
        if pFirmwareVersion.is_null() || pDllVersion.is_null() || pApiVersion.is_null() {
            return Err(status::ERR_NULL_PARAMETER);
        }
        let (fw, dll, api) = session()?.read_version(DeviceID as u32)?;
        cstr_out(pFirmwareVersion, &fw);
        cstr_out(pDllVersion, &dll);
        cstr_out(pApiVersion, &api);
        Ok(())
    })
}

#[no_mangle]
pub unsafe extern "C" fn PassThruGetLastError(pErrorDescription: *mut c_char) -> i32 {
    if pErrorDescription.is_null() {
        return status::ERR_NULL_PARAMETER;
    }
    if let Some(e) = LOCAL_ERROR.lock().unwrap_or_else(|e| e.into_inner()).clone() {
        cstr_out(pErrorDescription, &e);
        return status::NOERROR;
    }
    match session().and_then(|s| s.last_error()) {
        Ok(e) => {
            cstr_out(pErrorDescription, &e);
            status::NOERROR
        }
        Err(st) => st,
    }
}

#[no_mangle]
pub unsafe extern "C" fn PassThruIoctl(
    ChannelID: c_ulong,
    IoctlID: c_ulong,
    pInput: *mut c_void,
    pOutput: *mut c_void,
) -> i32 {
    guard(|| {
        let id = IoctlID as u32;
        let Some((in_shape, out_shape)) = ioctl_shapes(id) else {
            set_local_error("ioctl not supported by the pass-thru session protocol");
            return Err(status::ERR_INVALID_IOCTL_ID);
        };
        let input = match in_shape {
            Shape::None => Param::None,
            Shape::ParamList => {
                let ptr = if !pOutput.is_null() { pOutput } else { pInput };
                if ptr.is_null() {
                    return Err(status::ERR_NULL_PARAMETER);
                }
                let l = &*(ptr as *const SPARAM_LIST);
                if l.ParamPtr.is_null() && l.NumOfParams > 0 {
                    return Err(status::ERR_NULL_PARAMETER);
                }
                let items = (0..l.NumOfParams as usize)
                    .map(|i| {
                        let p = &*l.ParamPtr.add(i);
                        (p.Parameter, p.Value, p.Supported)
                    })
                    .collect();
                Param::ParamList(items)
            }
            _ if pInput.is_null() => return Err(status::ERR_NULL_PARAMETER),
            Shape::ConfigList => {
                let l = &*(pInput as *const SCONFIG_LIST);
                if l.ConfigPtr.is_null() && l.NumOfParams > 0 {
                    return Err(status::ERR_NULL_PARAMETER);
                }
                let items = (0..l.NumOfParams as usize)
                    .map(|i| {
                        let c = &*l.ConfigPtr.add(i);
                        (c.Parameter, c.Value)
                    })
                    .collect();
                Param::ConfigList(items)
            }
            Shape::Bytes => {
                let a = &*(pInput as *const SBYTE_ARRAY);
                if a.BytePtr.is_null() && a.NumOfBytes > 0 {
                    return Err(status::ERR_NULL_PARAMETER);
                }
                Param::Bytes(std::slice::from_raw_parts(a.BytePtr, a.NumOfBytes as usize).to_vec())
            }
            Shape::Msg => Param::Msg(msg_in(pInput as *const PASSTHRU_MSG)),
            Shape::U32 => Param::U32(*(pInput as *const c_ulong) as u32),
        };
        if !matches!(out_shape, Shape::None | Shape::ConfigList | Shape::ParamList) && pOutput.is_null() {
            return Err(status::ERR_NULL_PARAMETER);
        }
        let out = session()?.ioctl(ChannelID as u32, id, &input)?;
        match (out_shape, out) {
            (Shape::ConfigList, Param::ConfigList(values)) => {
                // GET_CONFIG: the values go back into the caller's input list.
                let l = &*(pInput as *const SCONFIG_LIST);
                for (i, (_, v)) in values.iter().enumerate().take(l.NumOfParams as usize) {
                    (*l.ConfigPtr.add(i)).Value = *v;
                }
            }
            (Shape::ParamList, Param::ParamList(values)) => {
                let ptr = if !pOutput.is_null() { pOutput } else { pInput };
                let l = &*(ptr as *const SPARAM_LIST);
                for (i, (_, v, s)) in values.iter().enumerate().take(l.NumOfParams as usize) {
                    let dst = &mut *l.ParamPtr.add(i);
                    dst.Value = *v;
                    dst.Supported = *s;
                }
            }
            (Shape::U32, Param::U32(v)) => *(pOutput as *mut c_ulong) = v as c_ulong,
            (Shape::Bytes, Param::Bytes(b)) => {
                let a = &mut *(pOutput as *mut SBYTE_ARRAY);
                if !a.BytePtr.is_null() {
                    std::ptr::copy_nonoverlapping(b.as_ptr(), a.BytePtr, b.len());
                }
                a.NumOfBytes = b.len() as u32;
            }
            (Shape::Msg, Param::Msg(m)) => msg_out(pOutput as *mut PASSTHRU_MSG, &m),
            (_, _) => {}
        }
        Ok(())
    })
}
