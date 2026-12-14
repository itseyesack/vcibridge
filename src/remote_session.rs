//! Thin desktop J2534 session client (`vcibridge.dll` → `vcibridge-manager`, T-079).
//!
//! When `vcibridge-manager` is running on `DEFAULT_DAEMON_ADDR` (`127.0.0.1:25340`,
//! or `VCIBRIDGE_DAEMON`), the desktop J2534 DLL forwards every `PassThru*` call
//! over the exact same normalized `passthru::wire` session protocol that Android
//! uses — so `vcibridge-manager` owns the single `engine` + `PersonaProfile` +
//! `pin_override` + `VciBackend` state machine.
//!
//! Never activates on Android, in server mode (`session::is_server_mode()`),
//! when a local backend was explicitly installed (`engine::has_backend()`, e.g.
//! `vcibridge-probe` / unit tests), or when `VCIBRIDGE_DAEMON=off`.

use j2534_spec::{status, PASSTHRU_MSG};
use passthru::client::Session;
use passthru::wire::{self, Param, WireMsg};
#[cfg(not(any(target_os = "android", feature = "mock-backend")))]
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
#[cfg(not(any(target_os = "android", feature = "mock-backend")))]
use std::time::Duration;

struct RemoteState {
    session: Option<Arc<Session>>,
    opens: u32,
}

static REMOTE: OnceLock<Mutex<RemoteState>> = OnceLock::new();

fn state() -> &'static Mutex<RemoteState> {
    REMOTE.get_or_init(|| {
        Mutex::new(RemoteState {
            session: None,
            opens: 0,
        })
    })
}

/// Active remote session, if this process opened via `vcibridge-manager`.
pub fn active() -> Option<Arc<Session>> {
    state()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .session
        .clone()
}

/// Drop any active remote session (closing the TCP socket so the manager
/// cleans up held channels/opens).
pub fn clear() {
    let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
    g.session = None;
    g.opens = 0;
}

/// Close one remote open; drops the TCP session when the refcount reaches 0.
pub fn close(dev_id: u32) -> Option<i32> {
    let sess = {
        let g = state().lock().unwrap_or_else(|e| e.into_inner());
        g.session.clone()?
    };
    let rc = match sess.close(dev_id) {
        Ok(()) => status::STATUS_NOERROR,
        Err(st) => st,
    };
    if rc == status::STATUS_NOERROR {
        let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
        g.opens = g.opens.saturating_sub(1);
        if g.opens == 0 {
            g.session = None;
        }
    }
    Some(rc)
}

#[cfg(not(any(target_os = "android", feature = "mock-backend")))]
fn connect_tcp(addr: &str) -> Option<TcpStream> {
    let sock = addr.to_socket_addrs().ok()?.next()?;
    let s = TcpStream::connect_timeout(&sock, Duration::from_millis(120)).ok()?;
    let _ = s.set_nodelay(true);
    let _ = s.set_read_timeout(Some(Duration::from_secs(35)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    Some(s)
}

#[cfg(not(any(target_os = "android", feature = "mock-backend")))]
fn host_client_label() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "j2534-client".into())
}

/// Attempt to open via `vcibridge-manager`'s normalized session server.
///
/// Returns:
/// - `None` if remote session mode does not apply or no manager is listening
///   (caller should fall back to local direct-link `engine::open`),
/// - `Some(Ok(dev_id))` on remote open success,
/// - `Some(Err(j2534_status))` when a manager *was* reached and returned a
///   J2534 status error (caller must return that status rather than stealing
///   the hardware link out from under the running manager).
pub fn try_open(device_name: Option<&str>) -> Option<Result<u32, i32>> {
    #[cfg(any(target_os = "android", feature = "mock-backend"))]
    {
        let _ = device_name;
        return None;
    }
    #[cfg(not(any(target_os = "android", feature = "mock-backend")))]
    {
        if crate::session::is_server_mode() || crate::engine::has_backend() {
            return None;
        }
        // Reuse an existing live remote session on nested PassThruOpen calls.
        if let Some(existing) = active().filter(|s| !s.is_dead()) {
            let name = device_name.unwrap_or("");
            return match existing.open(name) {
                Ok(id) => {
                    state().lock().unwrap_or_else(|e| e.into_inner()).opens += 1;
                    Some(Ok(id))
                }
                Err(st) => Some(Err(st)),
            };
        }

        let addr = crate::backend::j2534_rpc::daemon_addr()?;
        let stream = match connect_tcp(&addr) {
            Some(s) => s,
            None => {
                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::process::CommandExt;
                    for candidate in [
                        r"C:\Program Files\VCI Bridge J2534\x64\vcibridge-manager.exe",
                        r"C:\Program Files\VCI Bridge J2534\vcibridge-manager.exe",
                        r"C:\Program Files (x86)\VCI Bridge J2534\vcibridge-manager.exe",
                    ] {
                        if std::path::Path::new(candidate).exists() {
                            let _ = std::process::Command::new(candidate)
                                .args(["--connect", "--no-gui"])
                                .creation_flags(0x0800_0000)
                                .spawn();
                            break;
                        }
                    }
                    let mut found = None;
                    for _ in 0..10 {
                        std::thread::sleep(Duration::from_millis(300));
                        if let Some(s) = connect_tcp(&addr) {
                            found = Some(s);
                            break;
                        }
                    }
                    found?
                }
                #[cfg(not(target_os = "windows"))]
                {
                    return None;
                }
            }
        };

        let label = host_client_label();
        let sess = match Session::handshake(stream, &label) {
            Ok(s) => Arc::new(s),
            Err(_) => {
                // Server did not speak normalized `passthru::wire` (e.g. an
                // older raw-RPC manager); fall back to local J2534RpcBackend.
                return None;
            }
        };
        let name = device_name.unwrap_or("");
        match sess.open(name) {
            Ok(id) => {
                let mut g = state().lock().unwrap_or_else(|e| e.into_inner());
                g.session = Some(sess);
                g.opens = 1;
                Some(Ok(id))
            }
            Err(st) => Some(Err(st)),
        }
    }
}

pub fn ffi_to_wire(m: &PASSTHRU_MSG) -> WireMsg {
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

pub fn wire_to_ffi(m: &WireMsg, out: &mut PASSTHRU_MSG) -> bool {
    if m.data.len() > j2534_spec::J2534_MSG_DATA_MAX {
        return false;
    }
    out.ProtocolID = m.protocol_id;
    out.RxStatus = m.rx_status;
    out.TxFlags = m.tx_flags;
    out.Timestamp = m.timestamp;
    out.DataSize = m.data.len() as u32;
    out.ExtraDataIndex = m.extra_data_index;
    out.Data[..m.data.len()].copy_from_slice(&m.data);
    true
}

pub fn make_filter_wire_msg(protocol_id: u32, data: &[u8], tx_flags: u32) -> WireMsg {
    WireMsg {
        protocol_id,
        rx_status: 0,
        tx_flags,
        timestamp: 0,
        extra_data_index: 0,
        data: data.to_vec(),
    }
}

pub fn ioctl(
    sess: &Session,
    handle: u32,
    id: u32,
    p_in: *mut std::ffi::c_void,
    p_out: *mut std::ffi::c_void,
) -> i32 {
    use j2534_spec::{SBYTE_ARRAY, SCONFIG_LIST, SPARAM_LIST};
    let Some((in_shape, out_shape)) = wire::ioctl_shapes(id) else {
        return status::ERR_INVALID_IOCTL_ID;
    };
    let input = unsafe {
        match in_shape {
            wire::Shape::None => Param::None,
            wire::Shape::ParamList => {
                let ptr = if !p_out.is_null() { p_out } else { p_in };
                if ptr.is_null() {
                    return status::ERR_NULL_PARAMETER;
                }
                let l = &*(ptr as *const SPARAM_LIST);
                if l.ParamPtr.is_null() && l.NumOfParams > 0 {
                    return status::ERR_NULL_PARAMETER;
                }
                let items = (0..l.NumOfParams as usize)
                    .map(|i| {
                        let p = &*l.ParamPtr.add(i);
                        (p.Parameter, p.Value, p.Supported)
                    })
                    .collect();
                Param::ParamList(items)
            }
            _ if p_in.is_null() => return status::ERR_NULL_PARAMETER,
            wire::Shape::ConfigList => {
                let l = &*(p_in as *const SCONFIG_LIST);
                if l.ConfigPtr.is_null() && l.NumOfParams > 0 {
                    return status::ERR_NULL_PARAMETER;
                }
                let items = (0..l.NumOfParams as usize)
                    .map(|i| {
                        let c = &*l.ConfigPtr.add(i);
                        (c.Parameter, c.Value)
                    })
                    .collect();
                Param::ConfigList(items)
            }
            wire::Shape::Bytes => {
                let a = &*(p_in as *const SBYTE_ARRAY);
                if a.BytePtr.is_null() && a.NumOfBytes > 0 {
                    return status::ERR_NULL_PARAMETER;
                }
                Param::Bytes(std::slice::from_raw_parts(a.BytePtr, a.NumOfBytes as usize).to_vec())
            }
            wire::Shape::Msg => Param::Msg(ffi_to_wire(&*(p_in as *const PASSTHRU_MSG))),
            wire::Shape::U32 => Param::U32(*(p_in as *const std::os::raw::c_ulong) as u32),
        }
    };
    if !matches!(
        out_shape,
        wire::Shape::None | wire::Shape::ConfigList | wire::Shape::ParamList
    ) && p_out.is_null()
    {
        return status::ERR_NULL_PARAMETER;
    }
    let out = match sess.ioctl(handle, id, &input) {
        Ok(v) => v,
        Err(st) => return st,
    };
    unsafe {
        match (out_shape, out) {
            (wire::Shape::ConfigList, Param::ConfigList(values)) => {
                let l = &*(p_in as *const SCONFIG_LIST);
                for (i, (_, v)) in values.iter().enumerate().take(l.NumOfParams as usize) {
                    (*l.ConfigPtr.add(i)).Value = *v;
                }
            }
            (wire::Shape::ParamList, Param::ParamList(values)) => {
                let ptr = if !p_out.is_null() { p_out } else { p_in };
                let l = &*(ptr as *const SPARAM_LIST);
                for (i, (_, v, s)) in values.iter().enumerate().take(l.NumOfParams as usize) {
                    let dst = &mut *l.ParamPtr.add(i);
                    dst.Value = *v;
                    dst.Supported = *s;
                }
            }
            (wire::Shape::U32, Param::U32(v)) => {
                *(p_out as *mut std::os::raw::c_ulong) = v as std::os::raw::c_ulong;
            }
            (wire::Shape::Bytes, Param::Bytes(b)) => {
                let a = &mut *(p_out as *mut SBYTE_ARRAY);
                if a.BytePtr.is_null() || (a.NumOfBytes as usize) < b.len() {
                    return status::ERR_INVALID_MSG;
                }
                std::ptr::copy_nonoverlapping(b.as_ptr(), a.BytePtr, b.len());
                a.NumOfBytes = b.len() as u32;
            }
            (wire::Shape::Msg, Param::Msg(m)) => {
                if !wire_to_ffi(&m, &mut *(p_out as *mut PASSTHRU_MSG)) {
                    return status::ERR_BUFFER_OVERFLOW;
                }
            }
            _ => {}
        }
    }
    status::STATUS_NOERROR
}
