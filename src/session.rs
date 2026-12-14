//! Pass-thru session server: the implementer side of the Android pass-thru
//! protocol (android/spec/PROTOCOL.md). Each request is decoded and passed to
//! the same `PassThru*` C ABI the desktop DLL exports (src/lib.rs), so a
//! session client gets exactly the driver's validation, error codes and
//! ioctl handling. Wire codec: `passthru::wire` (shared with clients).
//!
//! One session at a time. When the session socket closes (the client quit
//! or crashed), everything it left open is disconnected and closed, the way
//! `PassThruClose` would.

use crate::{
    PassThruConnect, PassThruDisconnect, PassThruGetLastError, PassThruIoctl, PassThruOpen,
    PassThruReadMsgs, PassThruReadVersion, PassThruSetProgrammingVoltage,
    PassThruStartPeriodicMsg, PassThruStopMsgFilter, PassThruStopPeriodicMsg, PassThruWriteMsgs,
};
#[cfg(test)]
use crate::PassThruClose;
use j2534_spec::{status, PASSTHRU_MSG, SBYTE_ARRAY, SCONFIG, SCONFIG_LIST, SPARAM, SPARAM_LIST};
use passthru::wire::{
    self, func, ioctl_shapes, read_frame, write_frame, Param, Reader, Shape, WireError, WireMsg, Writer,
};
use std::collections::HashSet;
use std::ffi::{c_char, c_ulong, c_void, CString};
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;
#[cfg(unix)]
use std::time::{Duration, Instant};

static SERVER_MODE: AtomicBool = AtomicBool::new(false);

/// Mark this process as a pass-thru session server (`vcibridge-manager` /
/// Android) so `PassThru*` calls invoked by `session.rs` always execute
/// against the local `engine` and never loop back to a remote daemon (T-079).
pub fn set_server_mode() {
    SERVER_MODE.store(true, Ordering::SeqCst);
}

pub fn is_server_mode() -> bool {
    SERVER_MODE.load(Ordering::SeqCst)
}

/// Name sent in `HELLO`.
pub const IMPLEMENTER: &str = "VCI Bridge";
/// Most messages one `READ_MSGS` returns (each buffer is 4152 bytes).
const READ_MAX: u32 = 256;

struct ActiveSession {
    id: u64,
    client: String,
    package: String,
    #[cfg(unix)]
    abort_stream: Option<std::os::unix::net::UnixStream>,
}

static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE: Mutex<Option<ActiveSession>> = Mutex::new(None);

/// The client label of the active session, if any.
pub fn active_client() -> Option<String> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|s| s.client.clone())
}

/// The calling package name of the active session, if any.
pub fn active_package() -> Option<String> {
    ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .filter(|s| !s.package.is_empty())
        .map(|s| s.package.clone())
}

/// Force-drop the active session by shutting down its Unix socket (waking any
/// blocked `read_frame` so `serve()` disconnects held channels and clears
/// `ACTIVE`), waiting up to 1.5 s for cleanup to complete.
#[cfg(unix)]
pub fn drop_active() -> bool {
    let had_active = {
        let mut guard = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        let Some(active) = guard.as_mut() else {
            return true;
        };
        crate::trace::log(format_args!(
            "session: force-dropping active session for {} ({})",
            active.client, active.package
        ));
        if let Some(s) = active.abort_stream.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        true
    };
    if !had_active {
        return true;
    }
    let deadline = Instant::now() + Duration::from_millis(1500);
    while Instant::now() < deadline {
        if ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    ACTIVE.lock().unwrap_or_else(|e| e.into_inner()).is_none()
}

/// Serve a session on `stream` in a background thread. `client` labels it
/// (logs, "in use by"). Fails with `ERR_DEVICE_IN_USE` while another session
/// is active.
pub fn start<S: Read + Write + Send + 'static>(stream: S, client: String) -> Result<(), i32> {
    start_inner(
        stream,
        client,
        String::new(),
        crate::profiles::standard_j2534_2(),
        #[cfg(unix)]
        None,
    )
}

/// Serve a Unix-domain socket session, recording `package` and a cloned socket
/// handle so stale same-app sessions or user-confirmed handoffs can call
/// [`drop_active`]. Resolves the persona automatically from the built-in catalog.
#[cfg(unix)]
pub fn start_unix(
    stream: std::os::unix::net::UnixStream,
    client: String,
    package: String,
) -> Result<(), i32> {
    let resolved = crate::profiles::ProfileCatalog::builtin().resolve(
        None,
        Some(&package),
        None,
        true,
        None,
    );
    start_unix_with_persona(stream, client, package, resolved.persona)
}

/// Serve a Unix-domain socket session with an explicit resolved [`PersonaProfile`].
#[cfg(unix)]
pub fn start_unix_with_persona(
    stream: std::os::unix::net::UnixStream,
    client: String,
    package: String,
    persona: crate::profiles::PersonaProfile,
) -> Result<(), i32> {
    let abort_stream = stream.try_clone().ok();
    start_inner(stream, client, package, persona, abort_stream)
}

fn start_inner<S: Read + Write + Send + 'static>(
    stream: S,
    client: String,
    package: String,
    persona: crate::profiles::PersonaProfile,
    #[cfg(unix)] abort_stream: Option<std::os::unix::net::UnixStream>,
) -> Result<(), i32> {
    let sid = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    {
        let mut a = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
        if a.is_some() {
            return Err(status::ERR_DEVICE_IN_USE);
        }
        *a = Some(ActiveSession {
            id: sid,
            client: client.clone(),
            package,
            #[cfg(unix)]
            abort_stream,
        });
    }
    std::thread::Builder::new()
        .name("vcibridge-session".into())
        .spawn(move || {
            serve_with_persona(stream, &client, persona);
            let mut a = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            if a.as_ref().map(|s| s.id) == Some(sid) {
                *a = None;
            }
        })
        .map(drop)
        .map_err(|_| {
            let mut a = ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            if a.as_ref().map(|s| s.id) == Some(sid) {
                *a = None;
            }
            status::ERR_FAILED
        })
}

/// What a session holds open, tagged with the backend generation at open time
/// so stale handles from before an Android BT reconnect never close or
/// disconnect a freshly attached adapter (audit H-2).
#[derive(Default)]
struct Held {
    opens: Vec<(u32, u64)>,
    channels: HashSet<(u32, u64)>,
}

/// Serve requests until the socket closes, then release what's held.
pub fn serve<S: Read + Write>(stream: S, client: &str) {
    serve_with_persona(stream, client, crate::profiles::standard_j2534_2());
}

/// Serve requests with a specific [`PersonaProfile`] pinned for the session.
pub fn serve_with_persona<S: Read + Write>(
    stream: S,
    client: &str,
    persona: crate::profiles::PersonaProfile,
) {
    serve_with_hooks(
        stream,
        client,
        move |_hello_client, _open_dev| Ok(persona.clone()),
    );
}

/// Serve a normalized pass-thru session (`passthru::wire`), invoking
/// `on_open(hello_client, open_device_name)` on each `OPEN` request to resolve
/// the client's [`PersonaProfile`] and (in `vcibridge-manager`) auto-connect
/// the hardware adapter if disconnected (T-079).
pub fn serve_with_hooks<S, F>(mut stream: S, fallback_client: &str, mut on_open: F)
where
    S: Read + Write,
    F: FnMut(&str, &str) -> Result<crate::profiles::PersonaProfile, i32>,
{
    set_server_mode();
    let mut client_name = fallback_client.to_string();
    let mut held = Held::default();
    let mut announced = false;
    while let Ok(f) = read_frame(&mut stream) {
        if f.func == func::HELLO {
            if let Ok(mut r) = (|| -> Result<Reader<'_>, WireError> { Ok(Reader::new(&f.body)) })() {
                if let (Ok(_ver), Ok(c)) = (r.u32(), r.str()) {
                    if !c.trim().is_empty() {
                        client_name = c;
                    }
                }
            }
        } else if f.func == func::OPEN {
            let dev_name = Reader::new(&f.body).str().unwrap_or_default();
            match on_open(&client_name, &dev_name) {
                Ok(persona) => {
                    let pid = persona.id.clone();
                    let pver = persona.version.clone();
                    crate::engine::set_active_persona(persona);
                    if !announced {
                        announced = true;
                        match crate::engine::active_backend_summary() {
                            Some((name, fw)) => crate::trace::log(format_args!(
                                "session: {client_name} connected (adapter={name} fw={fw} persona={pid}@{pver})"
                            )),
                            None => crate::trace::log(format_args!(
                                "session: {client_name} connected (adapter=none persona={pid}@{pver})"
                            )),
                        }
                    }
                }
                Err(rc) => {
                    let body = err(rc).0;
                    if write_frame(&mut stream, f.id, f.func, &body).is_err() {
                        break;
                    }
                    continue;
                }
            }
        }
        let body = handle(&mut held, f.func, &f.body).unwrap_or_else(|WireError| {
            let mut w = Writer::new();
            w.i32(status::ERR_INVALID_MSG);
            w.0
        });
        if write_frame(&mut stream, f.id, f.func, &body).is_err() {
            break;
        }
    }
    for (ch, ch_gen) in held.channels.drain() {
        if crate::engine::backend_generation() == ch_gen {
            unsafe { PassThruDisconnect(ch as c_ulong) };
        }
    }
    for (dev, open_gen) in held.opens.drain(..) {
        crate::engine::close_if_generation(dev, open_gen);
    }
    crate::engine::reset_active_persona();
    crate::trace::log(format_args!("session: {client_name} ended"));
}

fn ok() -> Writer {
    let mut w = Writer::new();
    w.i32(status::STATUS_NOERROR);
    w
}

fn err(rc: i32) -> Writer {
    let mut w = Writer::new();
    w.i32(rc);
    w
}

fn to_ffi(m: &WireMsg) -> PASSTHRU_MSG {
    let mut f = PASSTHRU_MSG::new(m.protocol_id);
    let n = m.data.len().min(wire::MSG_DATA_MAX);
    f.RxStatus = m.rx_status;
    f.TxFlags = m.tx_flags;
    f.Timestamp = m.timestamp;
    f.DataSize = n as u32;
    f.ExtraDataIndex = m.extra_data_index;
    f.Data[..n].copy_from_slice(&m.data[..n]);
    f
}

fn from_ffi(f: &PASSTHRU_MSG) -> WireMsg {
    let n = (f.DataSize as usize).min(wire::MSG_DATA_MAX);
    WireMsg {
        protocol_id: f.ProtocolID,
        rx_status: f.RxStatus,
        tx_flags: f.TxFlags,
        timestamp: f.Timestamp,
        extra_data_index: f.ExtraDataIndex,
        data: f.Data[..n].to_vec(),
    }
}

fn cbuf_str(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).into_owned()
}

/// One request; returns the reply body (status word first).
fn handle(held: &mut Held, f: u16, body: &[u8]) -> Result<Vec<u8>, WireError> {
    let mut r = Reader::new(body);
    let w = unsafe {
        match f {
            func::HELLO => {
                let version = r.u32()?;
                let _client = r.str()?;
                if version != wire::PROTOCOL_VERSION {
                    err(status::ERR_NOT_SUPPORTED)
                } else {
                    let mut w = ok();
                    w.u32(wire::PROTOCOL_VERSION).str(IMPLEMENTER);
                    w
                }
            }
            func::OPEN => {
                let name = CString::new(r.str()?).unwrap_or_default();
                let mut id: c_ulong = 0;
                match PassThruOpen(name.as_ptr(), &mut id) {
                    0 => {
                        let bgen = crate::engine::backend_generation();
                        held.opens.push((id as u32, bgen));
                        let mut w = ok();
                        w.u32(id as u32);
                        w
                    }
                    rc => err(rc),
                }
            }
            func::CLOSE => {
                let dev = r.u32()?;
                // Only closes this session opened: never the app's own open,
                // and never a newly attached backend after BT reconnect (H-2).
                match held.opens.iter().position(|&(d, _)| d == dev) {
                    None => err(status::ERR_INVALID_DEVICE_ID),
                    Some(i) => {
                        let (_, open_gen) = held.opens[i];
                        match crate::engine::close_if_generation(dev, open_gen) {
                            0 => {
                                held.opens.remove(i);
                                ok()
                            }
                            rc => err(rc),
                        }
                    }
                }
            }
            func::CONNECT => {
                let (dev, proto, flags, baud) = (r.u32()?, r.u32()?, r.u32()?, r.u32()?);
                let mut ch: c_ulong = 0;
                match PassThruConnect(dev as c_ulong, proto as c_ulong, flags as c_ulong, baud as c_ulong, &mut ch) {
                    0 => {
                        held.channels
                            .insert((ch as u32, crate::engine::backend_generation()));
                        let mut w = ok();
                        w.u32(ch as u32);
                        w
                    }
                    rc => err(rc),
                }
            }
            func::DISCONNECT => {
                let ch = r.u32()?;
                match PassThruDisconnect(ch as c_ulong) {
                    0 => {
                        held.channels.retain(|&(c, _)| c != ch);
                        ok()
                    }
                    rc => err(rc),
                }
            }
            func::READ_MSGS => {
                let (ch, want, timeout) = (r.u32()?, r.u32()?, r.u32()?);
                let want = want.clamp(1, READ_MAX);
                let mut buf: Vec<PASSTHRU_MSG> = (0..want).map(|_| PASSTHRU_MSG::new(0)).collect();
                let mut n = want as c_ulong;
                let rc = PassThruReadMsgs(ch as c_ulong, buf.as_mut_ptr(), &mut n, timeout as c_ulong);
                let n = (n as usize).min(buf.len());
                let mut w = ok();
                w.i32(rc).u32(n as u32);
                for m in &buf[..n] {
                    w.msg(&from_ffi(m));
                }
                w
            }
            func::WRITE_MSGS => {
                let (ch, timeout, count) = (r.u32()?, r.u32()?, r.u32()?);
                if count > 1024 {
                    return Err(WireError);
                }
                let mut buf = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    buf.push(to_ffi(&r.msg()?));
                }
                let mut n = count as c_ulong;
                let rc = PassThruWriteMsgs(ch as c_ulong, buf.as_mut_ptr(), &mut n, timeout as c_ulong);
                let mut w = ok();
                w.i32(rc).u32(n as u32);
                w
            }
            func::START_PERIODIC_MSG => {
                let ch = r.u32()?;
                let mut m = to_ffi(&r.msg()?);
                let interval = r.u32()?;
                let mut id: c_ulong = 0;
                match PassThruStartPeriodicMsg(ch as c_ulong, &mut m, &mut id, interval as c_ulong) {
                    0 => {
                        let mut w = ok();
                        w.u32(id as u32);
                        w
                    }
                    rc => err(rc),
                }
            }
            func::STOP_PERIODIC_MSG => {
                let (ch, id) = (r.u32()?, r.u32()?);
                err(PassThruStopPeriodicMsg(ch as c_ulong, id as c_ulong))
            }
            func::START_MSG_FILTER => {
                let (ch, kind) = (r.u32()?, r.u32()?);
                let mask = r.msg()?;
                let pattern = r.msg()?;
                let flow = match r.u8()? {
                    0 => None,
                    _ => Some(r.msg()?),
                };
                let tx_flags = mask.tx_flags
                    | pattern.tx_flags
                    | flow.as_ref().map_or(0, |f| f.tx_flags);
                let flow_bytes: &[u8] = flow.as_ref().map_or(&[], |f| f.data.as_slice());
                let (rc, id) = crate::engine::start_msg_filter_with_flags(
                    ch,
                    kind,
                    &mask.data,
                    &pattern.data,
                    flow_bytes,
                    tx_flags,
                );
                match rc {
                    0 => {
                        let mut w = ok();
                        w.u32(id);
                        w
                    }
                    rc => err(rc),
                }
            }
            func::STOP_MSG_FILTER => {
                let (ch, id) = (r.u32()?, r.u32()?);
                err(PassThruStopMsgFilter(ch as c_ulong, id as c_ulong))
            }
            func::SET_PROGRAMMING_VOLTAGE => {
                let (dev, pin, volts) = (r.u32()?, r.u32()?, r.u32()?);
                err(PassThruSetProgrammingVoltage(dev as c_ulong, pin as c_ulong, volts as c_ulong))
            }
            func::READ_VERSION => {
                let dev = r.u32()?;
                let (mut fw, mut dll, mut api) = ([0u8; 80], [0u8; 80], [0u8; 80]);
                match PassThruReadVersion(
                    dev as c_ulong,
                    fw.as_mut_ptr() as *mut c_char,
                    dll.as_mut_ptr() as *mut c_char,
                    api.as_mut_ptr() as *mut c_char,
                ) {
                    0 => {
                        let mut w = ok();
                        w.str(&cbuf_str(&fw)).str(&cbuf_str(&dll)).str(&cbuf_str(&api));
                        w
                    }
                    rc => err(rc),
                }
            }
            func::GET_LAST_ERROR => {
                let mut e = [0u8; 80];
                match PassThruGetLastError(e.as_mut_ptr() as *mut c_char) {
                    0 => {
                        let mut w = ok();
                        w.str(&cbuf_str(&e));
                        w
                    }
                    rc => err(rc),
                }
            }
            func::IOCTL => {
                let (handle, id) = (r.u32()?, r.u32()?);
                ioctl(handle, id, r.param()?)
            }
            _ => err(status::ERR_NOT_SUPPORTED),
        }
    };
    Ok(w.0)
}

unsafe fn ioctl(handle: u32, id: u32, input: Param) -> Writer {
    let h = handle as c_ulong;
    let idl = id as c_ulong;
    let Some((in_shape, out_shape)) = ioctl_shapes(id) else {
        return match input {
            Param::None => err(PassThruIoctl(h, idl, std::ptr::null_mut(), std::ptr::null_mut())),
            _ => err(status::ERR_INVALID_IOCTL_ID),
        };
    };
    // Input.
    let mut configs: Vec<SCONFIG> = Vec::new();
    let mut list = SCONFIG_LIST { NumOfParams: 0, ConfigPtr: std::ptr::null_mut() };
    let mut params: Vec<SPARAM> = Vec::new();
    let mut param_list = SPARAM_LIST { NumOfParams: 0, ParamPtr: std::ptr::null_mut() };
    let mut in_bytes: Vec<u8> = Vec::new();
    let mut in_arr = SBYTE_ARRAY { NumOfBytes: 0, BytePtr: std::ptr::null_mut() };
    let mut in_msg = PASSTHRU_MSG::new(0);
    let p_in: *mut c_void = match (in_shape, input) {
        (Shape::None, _) => std::ptr::null_mut(),
        (Shape::ConfigList, Param::ConfigList(l)) => {
            configs = l.into_iter().map(|(p, v)| SCONFIG { Parameter: p, Value: v }).collect();
            list.NumOfParams = configs.len() as u32;
            list.ConfigPtr = configs.as_mut_ptr();
            &mut list as *mut SCONFIG_LIST as *mut c_void
        }
        (Shape::ParamList, Param::ParamList(l)) => {
            params = l
                .into_iter()
                .map(|(p, v, s)| SPARAM { Parameter: p, Value: v, Supported: s })
                .collect();
            param_list.NumOfParams = params.len() as u32;
            param_list.ParamPtr = params.as_mut_ptr();
            std::ptr::null_mut()
        }
        (Shape::Bytes, Param::Bytes(b)) => {
            in_bytes = b;
            in_arr.NumOfBytes = in_bytes.len() as u32;
            in_arr.BytePtr = in_bytes.as_mut_ptr();
            &mut in_arr as *mut SBYTE_ARRAY as *mut c_void
        }
        (Shape::Msg, Param::Msg(m)) => {
            in_msg = to_ffi(&m);
            &mut in_msg as *mut PASSTHRU_MSG as *mut c_void
        }
        _ => return err(status::ERR_INVALID_MSG),
    };
    // Output buffers.
    let mut out_u32: c_ulong = 0;
    let mut out_bytes = [0u8; 256];
    let mut out_arr = SBYTE_ARRAY { NumOfBytes: out_bytes.len() as u32, BytePtr: out_bytes.as_mut_ptr() };
    let mut out_msg = PASSTHRU_MSG::new(0);
    let p_out: *mut c_void = match out_shape {
        Shape::U32 => &mut out_u32 as *mut c_ulong as *mut c_void,
        Shape::Bytes => &mut out_arr as *mut SBYTE_ARRAY as *mut c_void,
        Shape::Msg => &mut out_msg as *mut PASSTHRU_MSG as *mut c_void,
        Shape::ParamList => &mut param_list as *mut SPARAM_LIST as *mut c_void,
        Shape::None | Shape::ConfigList => std::ptr::null_mut(),
    };
    let rc = PassThruIoctl(h, idl, p_in, p_out);
    if rc != 0 {
        return err(rc);
    }
    let out = match out_shape {
        Shape::None => Param::None,
        Shape::ConfigList => Param::ConfigList(configs.iter().map(|c| (c.Parameter, c.Value)).collect()),
        Shape::ParamList => Param::ParamList(params.iter().map(|p| (p.Parameter, p.Value, p.Supported)).collect()),
        Shape::U32 => Param::U32(out_u32 as u32),
        Shape::Bytes => {
            let n = (out_arr.NumOfBytes as usize).min(out_bytes.len());
            Param::Bytes(out_bytes[..n].to_vec())
        }
        Shape::Msg => Param::Msg(from_ffi(&out_msg)),
    };
    let _ = (&in_bytes, &in_msg); // keep the input buffers alive past the call
    let mut w = ok();
    w.param(&out);
    w
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use passthru::client::Session;
    use std::os::unix::net::UnixStream;

    /// A full session over a socketpair: the client crate on one end, this
    /// server on the other, the mock backend underneath. Covers open,
    /// connect, filter, write/read (the mock ECU answers OBD PID 0C),
    /// ioctls (vbatt, get/set config), versions, and cleanup on hang-up.
    #[test]
    fn session_roundtrip_against_mock_backend() {
        let _g = crate::engine::test_lock();
        crate::engine::term(); // reset the open count left by other tests
        crate::engine::install_backend(Box::new(crate::backend::mock::MockBackend::new()));
        let (client_end, server_end) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || serve(server_end, "test"));
        let s = Session::handshake(client_end, "test").unwrap();
        assert_eq!(s.implementer, IMPLEMENTER);

        let dev = s.open("").unwrap();
        let (fw, _dll, api) = s.read_version(dev).unwrap();
        assert!(fw.starts_with("MOCK"), "{fw}");
        assert_eq!(api, "04.04");
        assert!(matches!(s.ioctl(dev, wire::ioctl::READ_VBATT, &Param::None), Ok(Param::U32(12_400))));

        let ch = s.connect(dev, j2534_spec::protocol::ISO15765, 0, 500_000).unwrap();
        let m = |d: &[u8]| WireMsg { protocol_id: j2534_spec::protocol::ISO15765, data: d.to_vec(), ..Default::default() };
        let fid = s
            .start_filter(ch, j2534_spec::filter::FLOW_CONTROL_FILTER, &m(&[0xFF; 4]), &m(&[0, 0, 7, 0xE8]), Some(&m(&[0, 0, 7, 0xE0])))
            .unwrap();
        let (st, n) = s.write_msgs(ch, &[m(&[0, 0, 7, 0xDF, 0x02, 0x01, 0x0C])], 1000);
        assert_eq!((st, n), (0, 1));
        let (st, rx) = s.read_msgs(ch, 4, 500);
        assert_eq!(st, 0);
        assert_eq!(&rx[0].data[4..6], &[0x41, 0x0C], "{:02X?}", rx[0].data);

        let set = Param::ConfigList(vec![(j2534_spec::config::LOOPBACK, 0)]);
        assert!(s.ioctl(ch, wire::ioctl::SET_CONFIG, &set).is_ok());
        match s.ioctl(ch, wire::ioctl::GET_CONFIG, &Param::ConfigList(vec![(j2534_spec::config::DATA_RATE, 0)])) {
            Ok(Param::ConfigList(v)) => assert_eq!(v, vec![(j2534_spec::config::DATA_RATE, 500_000)]),
            other => panic!("{other:?}"),
        }
        s.stop_filter(ch, fid).unwrap();

        // FIVE_BAUD_INIT over the session wire protocol must return exactly 2 keybytes (I-031).
        let kch = s.connect(dev, j2534_spec::protocol::ISO9141, 0, 10_400).unwrap();
        match s.ioctl(kch, wire::ioctl::FIVE_BAUD_INIT, &Param::Bytes(vec![0x33])) {
            Ok(Param::Bytes(kw)) => assert_eq!(kw.len(), 2, "expected 2 keybytes, got {kw:02X?}"),
            other => panic!("unexpected FIVE_BAUD_INIT reply: {other:?}"),
        }
        // J2534-2 GET_DEVICE_INFO (0x800C) and GET_PROTOCOL_INFO (0x800D) over the session socket.
        match s.ioctl(
            dev,
            wire::ioctl::GET_DEVICE_INFO,
            &Param::ParamList(vec![
                (j2534_spec::device_info::ISO15765_MAX_CHANNELS, 0, 0),
                (j2534_spec::device_info::J1962_PIN_MUX_MASK, 0, 0),
            ]),
        ) {
            Ok(Param::ParamList(v)) => {
                assert_eq!(
                    v[0],
                    (
                        j2534_spec::device_info::ISO15765_MAX_CHANNELS,
                        crate::engine::SAME_BUS_MAX_LOGICAL_CHANNELS,
                        1
                    )
                );
                assert_eq!(v[1], (j2534_spec::device_info::J1962_PIN_MUX_MASK, 0x7FE7_7FE7, 1));
            }
            other => panic!("unexpected GET_DEVICE_INFO reply: {other:?}"),
        }
        match s.ioctl(
            kch,
            wire::ioctl::GET_PROTOCOL_INFO,
            &Param::ParamList(vec![
                (j2534_spec::protocol_info::MIN_MSG_LENGTH, 0, 0),
                (j2534_spec::protocol_info::MAX_FLOW_CONTROL_FILTERS, 0, 0),
            ]),
        ) {
            Ok(Param::ParamList(v)) => {
                assert_eq!(v[0], (j2534_spec::protocol_info::MIN_MSG_LENGTH, 1, 1));
                assert_eq!(v[1], (j2534_spec::protocol_info::MAX_FLOW_CONTROL_FILTERS, 0, 1));
            }
            other => panic!("unexpected GET_PROTOCOL_INFO reply: {other:?}"),
        }
        s.disconnect(kch).unwrap();

        // A close for a device this session never opened is refused.
        assert_eq!(s.close(dev + 1), Err(status::ERR_INVALID_DEVICE_ID));

        // Hang up with the channel and device still open: the server
        // releases both.
        drop(s);
        server.join().unwrap();
        assert_eq!(crate::engine::debug_channel_count(), 0, "channel left open");
        assert_eq!(unsafe { PassThruClose(dev as c_ulong) }, status::ERR_INVALID_DEVICE_ID, "device left open");
    }

    #[test]
    fn second_session_is_refused_while_one_is_active() {
        let (a, _a2) = UnixStream::pair().unwrap();
        start(a, "first".into()).unwrap();
        let (b, _b2) = UnixStream::pair().unwrap();
        assert_eq!(start(b, "second".into()), Err(status::ERR_DEVICE_IN_USE));
        assert_eq!(active_client().as_deref(), Some("first"));
    }

    /// Audit H-2 + M-8: if Android detaches and reconnects a fresh backend while
    /// a client session still holds an old open handle, closing or hanging up
    /// that stale session must NOT close the freshly reconnected adapter, and
    /// `supported_protocols()` reflects the attached adapter without locking `device`.
    #[test]
    fn stale_session_close_after_reconnect_does_not_teardown_new_backend() {
        let _g = crate::engine::test_lock();
        crate::engine::term();
        crate::engine::install_backend(Box::new(crate::backend::mock::MockBackend::new()));
        assert_eq!(crate::engine::open(None), status::STATUS_NOERROR); // Link.kt open (opens=1)
        assert!(!crate::engine::supported_protocols().is_empty());

        let (client_end, server_end) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || serve(server_end, "stale-client"));
        let s = Session::handshake(client_end, "stale-client").unwrap();
        let dev = s.open("").unwrap(); // opens=2
        let _ch = s.connect(dev, j2534_spec::protocol::ISO15765, 0, 500_000).unwrap();

        // Simulate BT drop: Link.kt closes its open (opens=1) and detaches.
        assert_eq!(crate::engine::close(1), status::STATUS_NOERROR);
        crate::engine::uninstall_backend();
        assert!(crate::engine::supported_protocols().is_empty());
        assert_eq!(
            s.ioctl(dev, wire::ioctl::READ_VBATT, &Param::None),
            Err(status::ERR_DEVICE_NOT_CONNECTED)
        );

        // Simulate user reconnecting in VCI Bridge while stale session is still connected.
        crate::engine::install_backend(Box::new(crate::backend::mock::MockBackend::new()));
        assert_eq!(crate::engine::open(None), status::STATUS_NOERROR); // Link.kt fresh open (opens=1, gen+1)
        assert!(!crate::engine::supported_protocols().is_empty());

        // Stale client closes its old handle and hangs up: must NOT tear down the new link!
        assert_eq!(s.close(dev), Ok(()));
        drop(s);
        server.join().unwrap();

        // Fresh adapter link held by Link.kt is still alive and responsive.
        assert_eq!(crate::engine::ioctl_read_vbatt().0, status::STATUS_NOERROR);
        assert_eq!(crate::engine::close(1), status::STATUS_NOERROR);
    }

    #[test]
    fn start_msg_filter_accepts_zero_protocol_id_without_misaligned_cast() {
        let _g = crate::engine::test_lock();
        crate::engine::term();
        crate::engine::install_backend(Box::new(crate::backend::mock::MockBackend::new()));
        let (client_end, server_end) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || serve(server_end, "filter-client"));
        let s = Session::handshake(client_end, "filter-client").unwrap();
        let dev = s.open("").unwrap();
        let ch = s.connect(dev, j2534_spec::protocol::ISO15765, 0, 500_000).unwrap();
        let mask = WireMsg {
            protocol_id: 0,
            rx_status: 0,
            tx_flags: j2534_spec::tx_flags::ISO15765_FRAME_PAD,
            timestamp: 0,
            extra_data_index: 0,
            data: vec![0x00, 0x00, 0x07, 0xFF],
        };
        let pat = WireMsg {
            data: vec![0x00, 0x00, 0x07, 0xE8],
            ..mask.clone()
        };
        let fc = WireMsg {
            data: vec![0x00, 0x00, 0x07, 0xE0],
            ..mask.clone()
        };
        let fid = s
            .start_filter(ch, j2534_spec::filter::FLOW_CONTROL_FILTER, &mask, &pat, Some(&fc))
            .expect("FLOW_CONTROL_FILTER with protocol_id=0 must succeed");
        assert!(fid > 0);
        s.stop_filter(ch, fid).unwrap();
        s.disconnect(ch).unwrap();
        s.close(dev).unwrap();
        drop(s);
        server.join().unwrap();
    }
}
