//! J2534-1 engine: device/channel registry, filters, periodic messages,
//! ioctl dispatch. Hardware-agnostic — everything device-specific goes
//! through [`crate::backend::VciBackend`].
//!
//! Threading model: one global mutex around the single device. J2534 clients
//! are allowed to call from multiple threads, and real pass-thru DLLs are
//! effectively serialised by the single USB/BT link anyway, so a coarse lock
//! is both correct and honest. Periodic messages run on their own threads and
//! take the lock per tick, which is why the lock is `ReentrantMutex`-free: the
//! tick never runs while another call holds it.

use crate::backend::{BackendChannel, BackendError, BackendInfo, Msg, VciBackend};
#[cfg(not(target_os = "android"))]
use crate::profiles::ResolutionSource;
use crate::profiles::{self, J1962PinsMode, PersonaProfile, ProfileCatalog};
use j2534_spec::{config, connect_flags, filter, ioctl, protocol, rx_status, status, tx_flags, voltage};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Maximum number of logical J2534 channels multiplexed onto a single physical
/// same-bus CAN/ISO15765 backend channel (T-081 Phase 1; FINDINGS F-069).
/// Bounded comfortably within AP200/AP2500's 16-entry `FLOW_CONTROL_FILTER` table.
pub const SAME_BUS_MAX_LOGICAL_CHANNELS: u32 = 8;

/// Maximum buffered RX messages per logical channel to prevent unbounded memory
/// growth when a sibling logical channel is never drained.
const MAX_LOGICAL_RX_QUEUE: usize = 1024;

/// Maximum periodic messages per logical channel (J2534 minimum 10; overflows
/// past MCU hardware limits like AP2500's 5 onto host-scheduled ticks).
const MAX_ENGINE_PERIODIC_MSGS: usize = 10;

/// Per-device last-error string (returned by the DrewTech `PassThruGetLastError`).
pub static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

pub fn set_last_error(msg: impl Into<String>) {
    if let Ok(mut s) = LAST_ERROR.lock() {
        *s = msg.into();
    }
}

/// Unique key identifying a physical hardware filter on a shared `BackendChannel`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct HwFilterKey {
    kind: u32,
    mask: Vec<u8>,
    code: Vec<u8>,
    extra: Vec<u8>,
    tx_flags: u32,
}

/// One registered message filter on a logical channel.
#[derive(Clone, Debug)]
struct Filter {
    kind: u32,
    /// ExtraDataIndex of the filter (FlowControlFilterID / DataFilterID).
    id: u32,
    /// Hardware filter ID returned by the VCI backend, if installed in hardware.
    hw_id: Option<u32>,
    /// Refcount key inside `PhysicalChannel::hw_filters` when installed in hardware.
    hw_key: Option<HwFilterKey>,
    /// Raw filter bytes as supplied (leading bytes are the CAN id).
    code: Vec<u8>,
    mask: Vec<u8>,
    /// Flow-control filter only: the response (FC) id.
    #[allow(dead_code)] // consumed by the real backend's FC emission path
    resp: Vec<u8>,
    /// Caller `TxFlags` from the filter `PASSTHRU_MSG`s (`CAN_29BIT_ID`, etc.).
    tx_flags: u32,
}

#[allow(dead_code)] // msg/interval kept for StopPeriodicMsg semantics
struct Periodic {
    msg: Msg,
    /// Owning logical channel ID (so disconnecting one multiplexed logical
    /// channel never stops a sibling channel's `TesterPresent` periodic).
    logical_channel: u32,
    channel: BackendChannel,
    hw_id: Option<u32>,
    interval: Duration,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

/// Physical bus identity for same-bus logical channel multiplexing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct BusKey {
    /// Normalized protocol family (`ISO15765`, `CAN`, `ISO9141`, ...).
    base_proto: u32,
    /// Connect flags (exact match required for safe sharing).
    flags: u32,
    /// Channel baud rate (0 = device default).
    baud: u32,
    /// Canonical 16-bit J1962 pin pair (`0x060E`, `0x030B`, `0x070F`, ...).
    pins: u32,
}

/// One open physical channel on the underlying `VciBackend`, potentially shared
/// by multiple logical J2534 `Channel`s on the same bus.
struct PhysicalChannel {
    backend: BackendChannel,
    key: BusKey,
    /// Logical channel IDs currently attached to this physical channel.
    logical_ids: Vec<u32>,
    /// Reference-counted hardware filters currently programmed on `backend`.
    hw_filters: HashMap<HwFilterKey, (Option<u32>, usize)>,
}

struct Channel {
    protocol_id: u32,
    flags: u32,
    baud: u32,
    /// Attached physical backend channel, or `None` for a `_PS` CAN-family
    /// channel waiting for `SET_CONFIG(J1962_PINS)` (or first IO/filter) before
    /// attaching to an existing matching physical bus or failing closed.
    backend: Option<BackendChannel>,
    /// Non-pin `SET_CONFIG` pairs queued while `backend.is_none()`.
    pending_configs: Vec<(u32, u32)>,
    filters: Vec<Filter>,
    /// Per-logical-channel RX queue populated by fan-out from the shared
    /// physical channel so reading channel A never drops frames for channel B.
    rx_queue: VecDeque<Msg>,
    /// Config params stored engine-side (timing params the backend doesn't own).
    params: HashMap<u32, u32>,
}

/// The (single) device.
pub struct Device {
    backend: Box<dyn VciBackend + Send>,
    open: bool,
    channels: HashMap<u32, Channel>,
    physical: HashMap<BackendChannel, PhysicalChannel>,
    next_channel: u32,
    next_filter_id: u32,
    periodics: HashMap<u32, Periodic>,
    next_periodic: u32,
    /// Functional addressing lookup table (ADD_TO_FUNCT_MSG_LOOKUP_TABLE).
    funct_lookup: Vec<u32>,
}

impl Device {
    fn new(backend: Box<dyn VciBackend + Send>) -> Self {
        Device {
            backend,
            open: false,
            channels: HashMap::new(),
            physical: HashMap::new(),
            next_channel: 1,
            next_filter_id: 1,
            periodics: HashMap::new(),
            next_periodic: 1,
            funct_lookup: Vec::new(),
        }
    }
}

/// Global device slot. The backend is installed once at PassThruOpen time
/// (or by tests / the probe tool before any call).
struct Slot {
    device: Mutex<Option<Device>>,
    /// Reference count of PassThruOpen without matching Close.
    opens: AtomicU32,
    /// Set when the hardware backend was detached out from under an open
    /// session (e.g. Android BT drop), so subsequent calls on still-held
    /// handles report `ERR_DEVICE_NOT_CONNECTED (0x08)` instead of
    /// `ERR_INVALID_DEVICE_ID (0x1A)` (ISSUES I-040).
    detached: AtomicBool,
    /// Active presentation persona for the current client/session (default:
    /// strict `standard-j2534-2`).
    persona: Mutex<PersonaProfile>,
    /// True when the caller/session explicitly pinned `persona` via
    /// `set_active_persona` (so `open()` should not overwrite it).
    persona_pinned: AtomicBool,
    /// Monotonic generation incremented on every `install_backend()`, so stale
    /// session handles from before an Android BT reconnect cannot close or
    /// disconnect the freshly attached adapter (audit H-2).
    backend_gen: AtomicU64,
    /// Lock-free-relative-to-RPC cache of the attached adapter's real protocols
    /// so Android `IPassThruService.getInfo()` never blocks on `slot().device`
    /// during long J2534 operations (audit M-8).
    cached_protocols: Mutex<Vec<u32>>,
    /// Lock-free cache of the latest observed battery voltage in mV (0 = none).
    /// Updated on every successful `ioctl_read_vbatt()` so UIs can track live
    /// voltage during active client sessions without issuing extra RPCs.
    cached_vbatt_mv: AtomicU32,
    /// Optional user-configured `J1962_PINS` override enforced inside the single
    /// engine state machine (closing split-brain TopScan desync I-042, T-079).
    pin_override: Mutex<Option<u32>>,
}

static SLOT: OnceLock<Slot> = OnceLock::new();

fn slot() -> &'static Slot {
    SLOT.get_or_init(|| Slot {
        device: Mutex::new(None),
        opens: AtomicU32::new(0),
        detached: AtomicBool::new(false),
        persona: Mutex::new(profiles::standard_j2534_2()),
        persona_pinned: AtomicBool::new(false),
        backend_gen: AtomicU64::new(1),
        cached_protocols: Mutex::new(Vec::new()),
        cached_vbatt_mv: AtomicU32::new(0),
        pin_override: Mutex::new(None),
    })
}

/// Latest battery voltage observed by the engine in mV (`0` if unknown).
pub fn cached_vbatt_mv() -> u32 {
    slot().cached_vbatt_mv.load(Ordering::Relaxed)
}

/// True when a backend has already been explicitly installed in this process
/// (manager server mode, Android, probe, or unit tests).
pub fn has_backend() -> bool {
    lock_device().is_some()
}

/// Current `J1962_PINS` override enforced by the engine, if any.
pub fn pin_override() -> Option<u32> {
    *slot().pin_override.lock().unwrap_or_else(|e| e.into_inner())
}

/// Set or clear the engine-level `J1962_PINS` override. When set while channels
/// are already open, applies the new pin pair through `backend.set_config` so
/// TopScan channel reopen + filter/periodic/config replay stays in sync (T-079, I-042).
pub fn set_pin_override(pins: Option<u32>) {
    let norm = pins.map(|p| p & 0xFFFF).filter(|&p| p != 0);
    *slot().pin_override.lock().unwrap_or_else(|e| e.into_inner()) = norm;
    if let Some(ovr) = norm {
        let mut g = lock_device();
        if let Some(d) = g.as_mut().filter(|d| d.open) {
            let bchs: Vec<BackendChannel> = d.physical.keys().copied().collect();
            for bch in bchs {
                if d.backend.set_config(bch, config::J1962_PINS, ovr).is_ok() {
                    if let Some(phys) = d.physical.get_mut(&bch) {
                        phys.key.pins = ovr;
                        for &cid in &phys.logical_ids {
                            if let Some(ch) = d.channels.get_mut(&cid) {
                                ch.params.insert(config::J1962_PINS, ovr);
                            }
                        }
                    }
                }
            }
            for ch in d.channels.values_mut() {
                if ch.backend.is_none() {
                    ch.params.insert(config::J1962_PINS, ovr);
                }
            }
        }
    }
}

/// Current installed backend generation (monotonically increases on `install_backend`).
pub fn backend_generation() -> u64 {
    slot().backend_gen.load(Ordering::SeqCst)
}

/// Returns the active [`PersonaProfile`] governing J2534 presentation.
pub fn active_persona() -> PersonaProfile {
    slot()
        .persona
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Pin an explicit [`PersonaProfile`] for subsequent J2534 calls (used by
/// Android sessions, tests, and manager-driven overrides).
pub fn set_active_persona(p: PersonaProfile) {
    let s = slot();
    *s.persona.lock().unwrap_or_else(|e| e.into_inner()) = p;
    s.persona_pinned.store(true, Ordering::SeqCst);
}

/// Reset the active persona back to strict `standard-j2534-2` and unpin it.
pub fn reset_active_persona() {
    let s = slot();
    *s.persona.lock().unwrap_or_else(|e| e.into_inner()) = profiles::standard_j2534_2();
    s.persona_pinned.store(false, Ordering::SeqCst);
}

#[cfg(not(target_os = "android"))]
fn manager_http_addr() -> String {
    if let Ok(v) = std::env::var("VCIBRIDGE_HTTP") {
        let t = v.trim();
        if !t.is_empty() {
            return t.to_string();
        }
    }
    if let Ok(v) = std::env::var("VCIBRIDGE_DAEMON") {
        let t = v.trim();
        if !t.is_empty() && !t.eq_ignore_ascii_case("off") && t != "0" {
            let host = t.rsplit_once(':').map(|(h, _)| h).unwrap_or(t);
            if !host.is_empty() {
                return format!("{host}:25341");
            }
        }
    }
    "127.0.0.1:25341".into()
}

#[cfg(not(target_os = "android"))]
fn query_manager_persona(exe: Option<&str>, device_name: Option<&str>) -> Option<(PersonaProfile, String)> {
    use std::io::{Read, Write};
    use std::net::ToSocketAddrs;
    if std::env::var("VCIBRIDGE_NO_MANAGER_PERSONA")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        return None;
    }
    if std::env::var("VCIBRIDGE_DAEMON")
        .map(|v| v.eq_ignore_ascii_case("off") || v == "0")
        .unwrap_or(false)
    {
        return None;
    }
    let addr = manager_http_addr().to_socket_addrs().ok()?.next()?;
    let mut http = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(150)).ok()?;
    let _ = http.set_read_timeout(Some(Duration::from_millis(300)));
    let _ = http.set_write_timeout(Some(Duration::from_millis(200)));
    let encode = |s: &str| -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    };
    let mut query = String::new();
    if let Some(e) = exe {
        query.push_str("exe=");
        query.push_str(&encode(e));
    }
    if let Some(d) = device_name.filter(|s| !s.is_empty()) {
        if !query.is_empty() {
            query.push('&');
        }
        query.push_str("device=");
        query.push_str(&encode(d));
    }
    let req = format!(
        "GET /api/clients/resolve?{query} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n"
    );
    http.write_all(req.as_bytes()).ok()?;
    let _ = http.flush();
    let mut resp = String::new();
    let _ = http.read_to_string(&mut resp);
    let body = resp.split_once("\r\n\r\n")?.1;
    let j = crate::json::parse(body)?;
    let pj = j.get("persona")?;
    let persona = PersonaProfile::from_json(pj).ok()?;
    let source = j
        .get("source")
        .and_then(crate::json::Json::as_str)
        .unwrap_or("manager")
        .to_string();
    Some((persona, source))
}

fn resolve_desktop_persona_if_unpinned(device_name: Option<&str>, backend_name: &str) {
    let s = slot();
    if s.persona_pinned.load(Ordering::SeqCst) || backend_name == "mock" {
        return;
    }
    // Optional env override for development/scripts (`VCIBRIDGE_PERSONA=das-partj`).
    if let Ok(env_id) = std::env::var("VCIBRIDGE_PERSONA") {
        let id = env_id.trim();
        if !id.is_empty() {
            let cat = ProfileCatalog::builtin();
            if let Some(p) = cat.persona(id) {
                crate::trace::log(format_args!(
                    "persona: {}@{} (env VCIBRIDGE_PERSONA)",
                    p.id, p.version
                ));
                *s.persona.lock().unwrap_or_else(|e| e.into_inner()) = p.clone();
                return;
            }
        }
    }
    #[cfg(not(target_os = "android"))]
    {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()));
        if let Some((p, src)) = query_manager_persona(exe.as_deref(), device_name) {
            crate::trace::log(format_args!(
                "persona: {}@{} (manager:{src}, exe={:?}, device={:?})",
                p.id, p.version, exe, device_name
            ));
            *s.persona.lock().unwrap_or_else(|e| e.into_inner()) = p;
            return;
        }
        let auto_match = !matches!(
            std::env::var("VCIBRIDGE_AUTO_MATCH").as_deref(),
            Ok("0") | Ok("false") | Ok("off")
        );
        let cat = ProfileCatalog::builtin();
        let resolved = cat.resolve(exe.as_deref(), None, device_name, auto_match, None);
        if resolved.source != ResolutionSource::Default {
            crate::trace::log(format_args!(
                "persona: {}@{} ({}, client={:?}, exe={:?})",
                resolved.persona.id,
                resolved.persona.version,
                resolved.source.as_str(),
                resolved.matched_client_id,
                exe
            ));
        }
        *s.persona.lock().unwrap_or_else(|e| e.into_inner()) = resolved.persona;
    }
    #[cfg(target_os = "android")]
    {
        let _ = device_name;
    }
}

fn missing_device_status() -> i32 {
    if slot().detached.load(Ordering::SeqCst) {
        status::ERR_DEVICE_NOT_CONNECTED
    } else {
        status::ERR_INVALID_DEVICE_ID
    }
}

/// Install the backend implementation. Called from `PassThruOpen` the first
/// time; tests call it directly.
pub fn install_backend(backend: Box<dyn VciBackend + Send>) {
    let s = slot();
    let protos = backend.info().protocols;
    let mut g = s.device.lock().unwrap();
    s.backend_gen.fetch_add(1, Ordering::SeqCst);
    s.opens.store(0, Ordering::SeqCst);
    s.detached.store(false, Ordering::SeqCst);
    *s.cached_protocols.lock().unwrap_or_else(|e| e.into_inner()) = protos;
    *g = Some(Device::new(backend));
}

/// Remove the installed backend, closing it first. Android detaches the
/// adapter this way when its Bluetooth link goes away. If a client still holds
/// open handles (`opens > 0`), mark the slot detached so subsequent calls on
/// those handles report `ERR_DEVICE_NOT_CONNECTED (0x08)` until closed.
pub fn uninstall_backend() {
    let s = slot();
    let mut g = lock_device();
    if let Some(d) = g.as_mut() {
        d.teardown_all();
    }
    *g = None;
    s.cached_protocols.lock().unwrap_or_else(|e| e.into_inner()).clear();
    s.cached_vbatt_mv.store(0, Ordering::Relaxed);
    if s.opens.load(Ordering::SeqCst) > 0 {
        s.detached.store(true, Ordering::SeqCst);
    } else {
        s.detached.store(false, Ordering::SeqCst);
    }
}

/// Live J2534 protocol IDs supported by the currently attached adapter.
/// Reads the lightweight cache without acquiring `slot().device`, so Android
/// Binder `getInfo()` calls never block behind in-flight J2534 RPCs (audit M-8).
pub fn supported_protocols() -> Vec<u32> {
    slot()
        .cached_protocols
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

/// Active backend identity `(profile_name, firmware_version)` for trace headers.
pub fn active_backend_summary() -> Option<(String, String)> {
    let g = lock_device();
    g.as_ref().map(|d| {
        let info = d.backend.info();
        (info.name, info.firmware_version)
    })
}

fn r2s(r: Result<(), BackendError>) -> i32 {
    match r { Ok(()) => status::STATUS_NOERROR, Err(e) => e.to_status() }
}

fn lock_device() -> MutexGuard<'static, Option<Device>> {
    slot().device.lock().unwrap()
}

/// The single VCI this driver exposes; J2534 conventionally numbers it 1.
pub const DEVICE_ID: u32 = 1;

/// Access the open device, mapping absence onto ERR_INVALID_DEVICE_ID (or
/// ERR_DEVICE_NOT_CONNECTED when detached out from under open handles).
macro_rules! device {
    ($g:expr) => {
        device!($g => missing_device_status())
    };
    ($g:expr => $err:expr) => {
        match $g.as_mut() {
            Some(d) if d.open => d,
            _ => return $err,
        }
    };
}

// ---------------------------------------------------------------------------
// Lifecycle
// ---------------------------------------------------------------------------

pub fn open(device_name: Option<&str>) -> i32 {
    let s = slot();
    let mut g = lock_device();
    if g.is_none() {
        // No backend was installed (production DLL path). Adapter selection
        // lives here: today the only real backend is the AP200; future
        // families (Topdon TopScan, ThinkCar ThinkDiag, ...) get an entry in
        // this branch, keyed off the registered device name / discovery.
        #[cfg(feature = "mock-backend")]
        {
            *g = Some(Device::new(Box::new(
                crate::backend::mock::MockBackend::new(),
            )));
        }
        // Android: the app installs the backend over its Bluetooth socket
        // (`crate::android`). With none attached there is no adapter; the
        // desktop default would probe the manager's localhost port, which on
        // Android could belong to any app.
        #[cfg(all(not(feature = "mock-backend"), target_os = "android"))]
        {
            set_last_error("no adapter attached");
            return status::ERR_DEVICE_NOT_CONNECTED;
        }
        #[cfg(all(not(feature = "mock-backend"), not(target_os = "android")))]
        {
            *g = Some(Device::new(Box::new(
                crate::backend::j2534_rpc::J2534RpcBackend::default(),
            )));
        }
    }
    let d = g.as_mut().unwrap();
    if !d.open {
        match d.backend.open() {
            Ok(()) => d.open = true,
            Err(e) => {
                set_last_error(format!("open failed: {e}"));
                return e.to_status();
            }
        }
    }
    let info = d.backend.info();
    let backend_name = info.name;
    *s.cached_protocols.lock().unwrap_or_else(|e| e.into_inner()) = info.protocols;
    s.detached.store(false, Ordering::SeqCst);
    s.opens.fetch_add(1, Ordering::SeqCst);
    drop(g);
    resolve_desktop_persona_if_unpinned(device_name, &backend_name);
    // J2534 conventionally returns DeviceID 1 for the first device.
    status::STATUS_NOERROR
}

pub fn close(device_id: u32) -> i32 {
    if device_id != DEVICE_ID {
        return status::ERR_INVALID_DEVICE_ID;
    }
    let s = slot();
    if s.opens.load(Ordering::SeqCst) == 0 {
        return status::ERR_INVALID_DEVICE_ID;
    }
    if s.opens.fetch_sub(1, Ordering::SeqCst) == 1 {
        let mut g = lock_device();
        if let Some(d) = g.as_mut() {
            d.teardown_all();
        }
        s.detached.store(false, Ordering::SeqCst);
    }
    status::STATUS_NOERROR
}

/// Close `device_id` only if the installed backend is still at `expected_gen`.
/// Prevents a stale client session from tearing down a freshly reconnected
/// adapter after an Android BT drop/reconnect (audit H-2).
pub fn close_if_generation(device_id: u32, expected_gen: u64) -> i32 {
    if device_id != DEVICE_ID {
        return status::ERR_INVALID_DEVICE_ID;
    }
    if backend_generation() != expected_gen {
        return status::STATUS_NOERROR;
    }
    close(device_id)
}

/// Final cleanup: `PassThruTerm` closes everything regardless of refcount.
pub fn term() -> i32 {
    let s = slot();
    s.opens.store(0, Ordering::SeqCst);
    s.detached.store(false, Ordering::SeqCst);
    *s.persona.lock().unwrap_or_else(|e| e.into_inner()) = profiles::standard_j2534_2();
    s.persona_pinned.store(false, Ordering::SeqCst);
    let mut g = lock_device();
    if let Some(d) = g.as_mut() {
        d.teardown_all();
    }
    status::STATUS_NOERROR
}

impl Device {
    fn teardown_all(&mut self) {
        self.stop_all_periodics();
        let bchs: Vec<BackendChannel> = self.physical.keys().copied().collect();
        self.physical.clear();
        self.channels.clear();
        for bch in bchs {
            let _ = self.backend.stop_channel(bch);
        }
        self.backend.close();
        self.open = false;
        slot().cached_vbatt_mv.store(0, Ordering::Relaxed);
    }

    fn stop_all_periodics(&mut self) {
        for (_, p) in self.periodics.drain() {
            p.stop.store(true, Ordering::SeqCst);
            if let Some(h) = p.handle {
                let _ = h.join();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

pub fn read_version_strings(device_id: u32) -> Result<(String, String), i32> {
    if device_id != DEVICE_ID || slot().opens.load(Ordering::SeqCst) == 0 {
        return Err(status::ERR_INVALID_DEVICE_ID);
    }
    if slot().detached.load(Ordering::SeqCst) {
        return Err(status::ERR_DEVICE_NOT_CONNECTED);
    }
    let persona = active_persona();
    let api_str = persona
        .identity_override
        .as_ref()
        .and_then(|o| o.api_version.clone())
        .unwrap_or_else(|| "04.04".into());
    let fw_str = persona
        .identity_override
        .as_ref()
        .and_then(|o| o.firmware_version.clone())
        .unwrap_or_else(version_source);
    Ok((api_str, fw_str))
}

pub fn read_version(
    device_id: u32,
    api: &mut [u8],
    fw: &mut [u8],
) -> i32 {
    match read_version_strings(device_id) {
        Ok((api_str, fw_str)) => {
            copy_cstr(api, api_str.as_bytes());
            copy_cstr(fw, fw_str.as_bytes());
            status::STATUS_NOERROR
        }
        Err(rc) => rc,
    }
}

fn version_source() -> String {
    let g = lock_device();
    match g.as_ref() {
        Some(d) if d.open => d.backend.info().firmware_version.clone(),
        _ => "N/A".into(),
    }
}

fn copy_cstr(dst: &mut [u8], src: &[u8]) {
    if dst.is_empty() {
        return;
    }
    let n = src
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(src.len())
        .min(dst.len() - 1);
    dst[..n].copy_from_slice(&src[..n]);
    dst[n] = 0;
}

// ---------------------------------------------------------------------------
// Channels
// ---------------------------------------------------------------------------

/// True for CAN-family protocols eligible for same-bus logical channel
/// multiplexing over a single shared physical MCU channel (T-081 Phase 1).
fn is_multiplexable_protocol(base_proto: u32) -> bool {
    matches!(
        base_proto,
        protocol::ISO15765
            | protocol::CAN
            | protocol::SW_ISO15765_PS
            | protocol::SW_CAN_PS
            | protocol::FT_ISO15765_PS
            | protocol::FT_CAN_PS
            | protocol::FD_ISO15765_PS
            | protocol::FD_CAN_PS
    )
}

/// True for J2534-2 pin-switched CAN-family protocols whose physical J1962 pin
/// pair is supplied via `SET_CONFIG(J1962_PINS)` after `PassThruConnect`.
fn is_ps_can_protocol(proto: u32) -> bool {
    matches!(
        proto,
        protocol::ISO15765_PS
            | protocol::CAN_PS
            | protocol::SW_ISO15765_PS
            | protocol::SW_CAN_PS
            | protocol::FT_ISO15765_PS
            | protocol::FT_CAN_PS
            | protocol::FD_ISO15765_PS
            | protocol::FD_CAN_PS
            | protocol::CAN_FD_PS_ALT
            | protocol::ISO15765_FD_PS_ALT
    )
}

/// Independent hardware transceiver slot on the VCI MCU (T-081 Phase 2; F-069).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HwTransceiver {
    /// Dedicated HS-CAN (`CAN0` on TopScan `0x060E`; sole `CAN1` on AP200/AP2500).
    Can0,
    /// Secondary muxed CAN / CAN-FD (`CAN1` / `MCP2517FD` on TopScan non-`0x060E` pins).
    Can1,
    /// Independent Single-Wire CAN transceiver (TopScan conflict group 2).
    SwCan,
    /// Single K-Line UART behind the pin mux (`USART1`/`USART0..2`).
    KLine,
    /// Single J1850 VPW/PWM transceiver.
    J1850,
    Other(u32),
}

fn pin_set(pins: u32) -> [u8; 3] {
    [
        ((pins >> 16) & 0xFF) as u8,
        ((pins >> 8) & 0xFF) as u8,
        (pins & 0xFF) as u8,
    ]
}

fn pins_overlap(a: u32, b: u32) -> bool {
    let pa = pin_set(a);
    let pb = pin_set(b);
    pa.iter().any(|&x| x != 0 && pb.contains(&x))
}

fn is_sw_can_base(base_proto: u32) -> bool {
    matches!(base_proto, protocol::SW_CAN_PS | protocol::SW_ISO15765_PS)
}

fn hw_transceiver_for(key: BusKey, info: &BackendInfo) -> HwTransceiver {
    if is_sw_can_base(key.base_proto) {
        HwTransceiver::SwCan
    } else if matches!(key.base_proto, protocol::ISO9141 | protocol::ISO14230) {
        HwTransceiver::KLine
    } else if matches!(key.base_proto, protocol::J1850VPW | protocol::J1850PWM) {
        HwTransceiver::J1850
    } else if is_multiplexable_protocol(key.base_proto) {
        if info.max_can_controllers >= 2 {
            if info.dedicated_can0_pins == Some(key.pins) {
                HwTransceiver::Can0
            } else {
                HwTransceiver::Can1
            }
        } else {
            HwTransceiver::Can0
        }
    } else {
        HwTransceiver::Other(key.base_proto)
    }
}

/// Check whether a brand-new physical channel with `key` can coexist with all
/// currently open physical channels (excluding `ignore_bch` when checking an
/// in-place `J1962_PINS` remux on an unshared channel).
fn can_open_physical_bus(
    d: &Device,
    key: BusKey,
    info: &BackendInfo,
    ignore_bch: Option<BackendChannel>,
) -> Result<(), i32> {
    let active_others = d
        .physical
        .values()
        .filter(|p| Some(p.backend) != ignore_bch)
        .count();
    if active_others >= info.max_hw_channels as usize {
        return Err(status::ERR_CHANNEL_IN_USE);
    }
    let want_tx = hw_transceiver_for(key, info);
    let mut active_can_controllers = 0usize;
    for phys in d.physical.values() {
        if Some(phys.backend) == ignore_bch {
            continue;
        }
        if pins_overlap(phys.key.pins, key.pins) {
            return Err(status::ERR_CHANNEL_IN_USE);
        }
        let existing_tx = hw_transceiver_for(phys.key, info);
        if existing_tx == want_tx {
            return Err(status::ERR_CHANNEL_IN_USE);
        }
        if matches!(existing_tx, HwTransceiver::Can0 | HwTransceiver::Can1) {
            active_can_controllers += 1;
        }
    }
    if matches!(want_tx, HwTransceiver::Can0 | HwTransceiver::Can1)
        && active_can_controllers >= info.max_can_controllers as usize
    {
        return Err(status::ERR_CHANNEL_IN_USE);
    }
    Ok(())
}

/// True when `d` still has a free hardware slot and transceiver that could host
/// a *new* physical channel for CAN-family `base_proto` on some disjoint pin pair.
fn has_free_can_bus_slot(d: &Device, base_proto: u32, info: &BackendInfo) -> bool {
    if d.physical.len() >= info.max_hw_channels as usize {
        return false;
    }
    if is_sw_can_base(base_proto) {
        return !d
            .physical
            .values()
            .any(|p| hw_transceiver_for(p.key, info) == HwTransceiver::SwCan);
    }
    let active_can = d
        .physical
        .values()
        .filter(|p| {
            matches!(
                hw_transceiver_for(p.key, info),
                HwTransceiver::Can0 | HwTransceiver::Can1
            )
        })
        .count();
    active_can < info.max_can_controllers as usize
}

fn default_pins_for_protocol(p: u32) -> u32 {
    match base_protocol(p) {
        protocol::CAN
        | protocol::ISO15765
        | protocol::FT_CAN_PS
        | protocol::FT_ISO15765_PS
        | protocol::FD_CAN_PS
        | protocol::FD_ISO15765_PS => 0x060E,
        protocol::SW_CAN_PS | protocol::SW_ISO15765_PS => 0x0100,
        protocol::ISO9141 | protocol::ISO14230 => 0x070F,
        protocol::J1850PWM => 0x020A,
        protocol::J1850VPW => 0x0200,
        _ => 0,
    }
}

/// Demote any hardware-installed `BLOCK_FILTER`s on `bch` to software-only
/// filtering when a second logical channel attaches, so one logical channel's
/// block filter never drops frames needed by a sibling logical channel.
fn demote_hw_block_filters(d: &mut Device, bch: BackendChannel) {
    let logical_ids = match d.physical.get(&bch) {
        Some(p) => p.logical_ids.clone(),
        None => return,
    };
    for cid in logical_ids {
        let mut to_release = Vec::new();
        if let Some(ch) = d.channels.get_mut(&cid) {
            for f in ch.filters.iter_mut() {
                if f.kind == filter::BLOCK_FILTER && f.hw_key.is_some() {
                    if let Some(key) = f.hw_key.take() {
                        to_release.push(key);
                    }
                    f.hw_id = None;
                }
            }
        }
        for key in to_release {
            release_hw_filter(d, bch, &key);
        }
    }
}

/// Decrement refcount for `key` on `bch` and stop the hardware filter when its
/// last logical user drops it.
fn release_hw_filter(d: &mut Device, bch: BackendChannel, key: &HwFilterKey) {
    let remove_hid = match d.physical.get_mut(&bch) {
        Some(phys) => {
            if let Some((hid, refs)) = phys.hw_filters.get_mut(key) {
                if *refs > 1 {
                    *refs -= 1;
                    None
                } else {
                    let hid = *hid;
                    phys.hw_filters.remove(key);
                    hid
                }
            } else {
                None
            }
        }
        None => None,
    };
    if let Some(hid) = remove_hid {
        let _ = d.backend.stop_msg_filter(bch, hid);
    }
}

/// Ensure a potentially deferred-bind logical channel is bound to a physical
/// `BackendChannel`, resolving its target `J1962_PINS` and replaying any queued
/// non-pin `SET_CONFIG`s.
fn bind_logical_channel(
    d: &mut Device,
    channel_id: u32,
    explicit_pins: Option<u32>,
) -> Result<BackendChannel, i32> {
    let (proto, flags, baud, existing_bch) = match d.channels.get(&channel_id) {
        Some(c) => (c.protocol_id, c.flags, c.baud, c.backend),
        None => return Err(status::ERR_INVALID_CHANNEL_ID),
    };
    if let Some(bch) = existing_bch {
        return Ok(bch);
    }
    let bp = base_protocol(proto);
    let pins = pin_override()
        .or(explicit_pins)
        .unwrap_or_else(|| default_pins_for_protocol(proto));
    let key = BusKey {
        base_proto: bp,
        flags,
        baud,
        pins,
    };

    let info = d.backend.info();

    // 1. Same-bus logical multiplexing: attach to an existing physical channel
    //    with an exact matching `BusKey` if one is already open.
    let exact_match = d
        .physical
        .values()
        .find(|p| p.key == key)
        .map(|p| (p.backend, p.logical_ids.len()));

    let bch = if let Some((phys_bch, logical_count)) = exact_match {
        if logical_count as u32 >= SAME_BUS_MAX_LOGICAL_CHANNELS {
            return Err(status::ERR_EXCEEDED_LIMIT);
        }
        if logical_count == 1 {
            demote_hw_block_filters(d, phys_bch);
        }
        if let Some(phys) = d.physical.get_mut(&phys_bch) {
            phys.logical_ids.push(channel_id);
        }
        phys_bch
    } else {
        // 2. Otherwise verify silicon transceiver + pin-overlap budget before
        //    opening a brand-new physical channel (e.g. TopScan CAN1 on 0x030B
        //    alongside CAN0 on 0x060E, or SW-CAN on 0x0100 alongside CAN0).
        can_open_physical_bus(d, key, &info, None)?;
        let bch = d
            .backend
            .start_channel(proto, flags, baud)
            .map_err(|e| e.to_status())?;
        if explicit_pins.is_some() || pin_override().is_some() {
            if let Err(e) = d.backend.set_config(bch, config::J1962_PINS, pins) {
                let _ = d.backend.stop_channel(bch);
                return Err(e.to_status());
            }
        }
        d.physical.insert(
            bch,
            PhysicalChannel {
                backend: bch,
                key,
                logical_ids: vec![channel_id],
                hw_filters: HashMap::new(),
            },
        );
        bch
    };

    let pending = if let Some(ch) = d.channels.get_mut(&channel_id) {
        ch.backend = Some(bch);
        ch.params.insert(config::J1962_PINS, pins);
        std::mem::take(&mut ch.pending_configs)
    } else {
        Vec::new()
    };
    for (p, v) in pending {
        let rc = apply_config_to_bound_channel(d, channel_id, bch, p, v);
        if rc != status::STATUS_NOERROR {
            return Err(rc);
        }
    }
    Ok(bch)
}

/// Sync hardware `LOOPBACK` on `bch` to the OR of all attached logical channels'
/// `LOOPBACK` settings.
fn sync_physical_loopback(d: &mut Device, bch: BackendChannel) {
    let any_loopback = d
        .physical
        .get(&bch)
        .map(|p| {
            p.logical_ids.iter().any(|cid| {
                d.channels
                    .get(cid)
                    .and_then(|c| c.params.get(&config::LOOPBACK))
                    .copied()
                    .unwrap_or(0)
                    != 0
            })
        })
        .unwrap_or(false);
    let _ = d
        .backend
        .set_config(bch, config::LOOPBACK, u32::from(any_loopback));
}

pub fn connect(device_id: u32, protocol_id: u32, flags: u32, baud: u32) -> (i32, u32) {
    if device_id != DEVICE_ID {
        return (status::ERR_INVALID_DEVICE_ID, 0);
    }
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), Default::default()));
    // Overlapped is not a connectable protocol for a single-link VCI.
    if protocol_id == protocol::PROTOCOL_OVERLAPPED {
        return (status::ERR_INVALID_PROTOCOL_ID, 0);
    }
    let persona = active_persona();
    let supported = persona.allows_protocol(protocol_id)
        && d.backend.info().protocols.iter().any(|p| *p == protocol_id);
    if !supported {
        return (status::ERR_INVALID_PROTOCOL_ID, 0);
    }
    // Sanity-check the baud against the protocol family.
    if !baud_ok(protocol_id, baud) {
        return (status::ERR_INVALID_BAUDRATE, 0);
    }

    let info = d.backend.info();
    let bp = base_protocol(protocol_id);
    let resolved_pins = pin_override().unwrap_or_else(|| default_pins_for_protocol(protocol_id));

    if !is_multiplexable_protocol(bp) {
        // K-Line / J1850: strictly single physical channel per hardware
        // transceiver with zero pin overlap; never silently time-slice K-Line.
        let key = BusKey {
            base_proto: bp,
            flags,
            baud,
            pins: resolved_pins,
        };
        if let Err(rc) = can_open_physical_bus(d, key, &info, None) {
            return (rc, 0);
        }
        return match d.backend.start_channel(protocol_id, flags, baud) {
            Ok(bch) => {
                let mut params = default_params(protocol_id, baud);
                let mut active_pins = default_pins_for_protocol(protocol_id);
                if let Some(ovr) = pin_override() {
                    if d.backend.set_config(bch, config::J1962_PINS, ovr).is_ok() {
                        params.insert(config::J1962_PINS, ovr);
                        active_pins = ovr;
                    }
                }
                let id = d.next_channel;
                d.next_channel += 1;
                d.physical.insert(
                    bch,
                    PhysicalChannel {
                        backend: bch,
                        key: BusKey {
                            base_proto: bp,
                            flags,
                            baud,
                            pins: active_pins,
                        },
                        logical_ids: vec![id],
                        hw_filters: HashMap::new(),
                    },
                );
                d.channels.insert(
                    id,
                    Channel {
                        protocol_id,
                        flags,
                        baud,
                        backend: Some(bch),
                        pending_configs: Vec::new(),
                        filters: Vec::new(),
                        rx_queue: VecDeque::new(),
                        params,
                    },
                );
                (status::STATUS_NOERROR, id)
            }
            Err(e) => (e.to_status(), 0),
        };
    }

    // CAN-family (multiplexable + multi-bus capable where silicon supports it):
    // For `_PS` channels without a forced `pin_override`, when at least one
    // physical channel is already open, check whether this channel can either
    // join an existing matching `(bp, flags, baud)` bus OR allocate a free
    // hardware CAN/SW-CAN transceiver on disjoint pins after `SET_CONFIG(J1962_PINS)`.
    if is_ps_can_protocol(protocol_id) && pin_override().is_none() && !d.physical.is_empty() {
        let matching_bus = d
            .physical
            .values()
            .find(|p| p.key.base_proto == bp && p.key.flags == flags && p.key.baud == baud)
            .map(|p| p.logical_ids.len());
        let can_open_new = has_free_can_bus_slot(d, bp, &info);
        if matching_bus.is_none() && !can_open_new {
            return (status::ERR_CHANNEL_IN_USE, 0);
        }
        if let Some(logical_count) = matching_bus {
            let deferred_same = d
                .channels
                .values()
                .filter(|c| {
                    c.backend.is_none()
                        && base_protocol(c.protocol_id) == bp
                        && c.flags == flags
                        && c.baud == baud
                })
                .count();
            if !can_open_new && (logical_count + deferred_same) as u32 >= SAME_BUS_MAX_LOGICAL_CHANNELS
            {
                return (status::ERR_EXCEEDED_LIMIT, 0);
            }
        }
        let params = default_params(protocol_id, baud);
        let id = d.next_channel;
        d.next_channel += 1;
        d.channels.insert(
            id,
            Channel {
                protocol_id,
                flags,
                baud,
                backend: None,
                pending_configs: Vec::new(),
                filters: Vec::new(),
                rx_queue: VecDeque::new(),
                params,
            },
        );
        return (status::STATUS_NOERROR, id);
    }

    // Pins are known now (plain protocol, forced `pin_override`, or first
    // physical channel on an idle adapter).
    let key = BusKey {
        base_proto: bp,
        flags,
        baud,
        pins: resolved_pins,
    };
    if let Some((phys_bch, logical_count)) = d
        .physical
        .values()
        .find(|p| p.key == key)
        .map(|p| (p.backend, p.logical_ids.len()))
    {
        let deferred_same = d
            .channels
            .values()
            .filter(|c| {
                c.backend.is_none()
                    && base_protocol(c.protocol_id) == bp
                    && c.flags == flags
                    && c.baud == baud
            })
            .count();
        if (logical_count + deferred_same) as u32 >= SAME_BUS_MAX_LOGICAL_CHANNELS {
            return (status::ERR_EXCEEDED_LIMIT, 0);
        }
        if logical_count == 1 {
            demote_hw_block_filters(d, phys_bch);
        }
        let mut params = default_params(protocol_id, baud);
        params.insert(config::J1962_PINS, resolved_pins);
        let id = d.next_channel;
        d.next_channel += 1;
        if let Some(phys) = d.physical.get_mut(&phys_bch) {
            phys.logical_ids.push(id);
        }
        d.channels.insert(
            id,
            Channel {
                protocol_id,
                flags,
                baud,
                backend: Some(phys_bch),
                pending_configs: Vec::new(),
                filters: Vec::new(),
                rx_queue: VecDeque::new(),
                params,
            },
        );
        return (status::STATUS_NOERROR, id);
    }

    if let Err(rc) = can_open_physical_bus(d, key, &info, None) {
        return (rc, 0);
    }

    // Open physical backend channel eagerly.
    match d.backend.start_channel(protocol_id, flags, baud) {
        Ok(bch) => {
            let mut params = default_params(protocol_id, baud);
            let mut active_pins = default_pins_for_protocol(protocol_id);
            if let Some(ovr) = pin_override() {
                if d.backend.set_config(bch, config::J1962_PINS, ovr).is_ok() {
                    params.insert(config::J1962_PINS, ovr);
                    active_pins = ovr;
                }
            }
            let id = d.next_channel;
            d.next_channel += 1;
            d.physical.insert(
                bch,
                PhysicalChannel {
                    backend: bch,
                    key: BusKey {
                        base_proto: bp,
                        flags,
                        baud,
                        pins: active_pins,
                    },
                    logical_ids: vec![id],
                    hw_filters: HashMap::new(),
                },
            );
            d.channels.insert(
                id,
                Channel {
                    protocol_id,
                    flags,
                    baud,
                    backend: Some(bch),
                    pending_configs: Vec::new(),
                    filters: Vec::new(),
                    rx_queue: VecDeque::new(),
                    params,
                },
            );
            (status::STATUS_NOERROR, id)
        }
        Err(e) => (e.to_status(), 0),
    }
}

fn baud_ok(protocol_id: u32, baud: u32) -> bool {
    match protocol_id {
        protocol::CAN
        | protocol::CAN_PS
        | protocol::ISO15765
        | protocol::ISO15765_PS
        | protocol::SW_CAN_PS
        | protocol::SW_ISO15765_PS
        | protocol::FT_CAN_PS
        | protocol::FT_ISO15765_PS
        | protocol::FD_CAN_PS
        | protocol::FD_ISO15765_PS
        | protocol::CAN_FD_PS_ALT
        | protocol::ISO15765_FD_PS_ALT => {
            // 0 means "device default"; otherwise a plausible CAN arb rate
            // (including rounded rates like 83_300 / 95_200 that some tools pass).
            baud == 0 || (5_000..=1_000_000).contains(&baud)
        }
        protocol::ISO9141
        | protocol::ISO9141_PS
        | protocol::ISO14230
        | protocol::ISO14230_PS => baud == 0 || (1_000..=200_000).contains(&baud),
        protocol::J1850VPW
        | protocol::J1850VPW_PS
        | protocol::J1850PWM
        | protocol::J1850PWM_PS => baud == 0 || baud == 10_400 || baud == 41_600,
        _ => true,
    }
}

/// Normalize a protocol ID to its base protocol family so messages tagged with
/// either the base (`ISO14230`), pin-switched (`ISO14230_PS`), or alternate FD
/// (`CAN_FD_PS_ALT`) ID are accepted on the same channel.
fn base_protocol(p: u32) -> u32 {
    match p {
        protocol::J1850VPW_PS => protocol::J1850VPW,
        protocol::J1850PWM_PS => protocol::J1850PWM,
        protocol::ISO9141_PS => protocol::ISO9141,
        protocol::ISO14230_PS => protocol::ISO14230,
        protocol::CAN_PS => protocol::CAN,
        protocol::ISO15765_PS => protocol::ISO15765,
        protocol::CAN_FD_PS_ALT => protocol::FD_CAN_PS,
        protocol::ISO15765_FD_PS_ALT => protocol::FD_ISO15765_PS,
        other => other,
    }
}

/// GET_CONFIG answers for parameters the adapter doesn't report itself.
///
/// Sources (see `docs/protocols/j2534-notes.md`):
/// * SAE J2534 Feb 2002, Figures 23A-23C, for every value it defines.
/// * P1..P4 are stored in v04.04 units of 0.5 ms (the 2002 edition used ms).
///   Evidence: Autel's own app sets `P1_MAX = 40` and `P4_MIN = 10`, exactly
///   twice the ISO 14230 defaults of 20 ms and 5 ms.
/// * W0, T3_MAX, DATA_BITS and FIVE_BAUD_MOD are v04.04 additions that the 2002
///   edition doesn't cover; their values here are unverified.
fn default_params(p: u32, baud: u32) -> HashMap<u32, u32> {
    let mut m = HashMap::new();
    m.insert(config::DATA_RATE, baud);
    m.insert(config::LOOPBACK, 0);
    m.insert(config::NODE_ADDRESS, 0);
    m.insert(config::NETWORK_LINE, 0); // BUS_NORMAL
    // ISO 9141 / 14230 message timing, 0.5 ms units.
    m.insert(config::P1_MIN, 0); // 0 ms
    m.insert(config::P1_MAX, 40); // 20 ms
    m.insert(config::P2_MIN, 50); // 25 ms
    m.insert(config::P2_MAX, 100); // 50 ms
    m.insert(config::P3_MIN, 110); // 55 ms
    m.insert(config::P3_MAX, 10_000); // 5000 ms
    m.insert(config::P4_MIN, 10); // 5 ms
    m.insert(config::P4_MAX, 40); // 20 ms
    // Init timing, ms.
    m.insert(config::W0, 300); // v04.04 addition, unverified
    m.insert(config::W1, 300);
    m.insert(config::W2, 20);
    m.insert(config::W3, 20);
    m.insert(config::W4, 50);
    m.insert(config::W5, 300);
    m.insert(config::TIDLE, 300); // spec: "the value of W5"
    m.insert(config::TINIL, 25);
    m.insert(config::TWUP, 50);
    m.insert(config::PARITY, 0); // NO_PARITY
    m.insert(config::DATA_BITS, 0); // 8 data bits; v04.04 addition, unverified
    m.insert(config::FIVE_BAUD_MOD, 0); // v04.04 addition, unverified
    // CAN bit timing, percent.
    m.insert(config::BIT_SAMPLE_POINT, 80);
    m.insert(config::SYNC_JUMP_WIDTH, 15);
    // SCI, ms.
    m.insert(config::T1_MAX, 20);
    m.insert(config::T2_MAX, 100);
    m.insert(config::T3_MAX, 50); // v04.04 addition, unverified
    m.insert(config::T4_MAX, 20);
    m.insert(config::T5_MAX, 100);
    // ISO 15765. The 2002 spec defaults BS/STmin to 0 ("may be overridden by
    // the interface"); the *_TX and pad values are v04.04 and unverified.
    m.insert(config::ISO15765_BS, 0);
    m.insert(config::ISO15765_STMIN, 0);
    m.insert(config::BS_TX, 8);
    m.insert(config::STMIN_TX, 0);
    m.insert(config::ISO15765_WFT_MAX, 0);
    m.insert(config::ISO15765_PAD_VALUE, 0xCC);
    // J2534-2 / SW-CAN / CAN-FD defaults.
    m.insert(config::CAN_MIXED_FORMAT, 0);
    m.insert(config::SW_CAN_HS_DATA_RATE, 83_333);
    m.insert(config::SW_CAN_SPEEDCHANGE_ENABLE, 0);
    m.insert(config::SW_CAN_RES_SWITCH, 0);
    m.insert(config::FD_CAN_DATA_PHASE_RATE, 2_000_000);
    m.insert(config::FD_ISO15765_TX_DATA_LENGTH, 8);
    m.insert(config::HS_CAN_TERMINATION, 0);
    m.insert(config::CAN_FD_DATA_PHASE_RATE, 2_000_000);
    m.insert(config::CAN_FD_TC_DATA_LENGTH, 8);
    m.insert(config::CAN_FD_TERMINATION, 0);
    m.insert(config::CAN_FD_TYPE, 0);
    m.insert(config::J1962_PINS, default_pins_for_protocol(p));
    m
}

/// Remove and stop all periodics owned by `logical_channel`, returning any host
/// thread handles so the caller can join them *after* dropping `lock_device()`.
fn remove_logical_periodics(d: &mut Device, logical_channel: u32) -> Vec<JoinHandle<()>> {
    let doomed: Vec<u32> = d
        .periodics
        .iter()
        .filter(|(_, p)| p.logical_channel == logical_channel)
        .map(|(k, _)| *k)
        .collect();
    let mut handles = Vec::new();
    for k in doomed {
        if let Some(p) = d.periodics.remove(&k) {
            if let Some(hid) = p.hw_id {
                let _ = d.backend.stop_periodic_msg(p.channel, hid);
            }
            p.stop.store(true, Ordering::SeqCst);
            if let Some(h) = p.handle {
                handles.push(h);
            }
        }
    }
    handles
}

pub fn disconnect(channel_id: u32) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    if !d.channels.contains_key(&channel_id) {
        return status::ERR_INVALID_CHANNEL_ID;
    }
    // Stop only periodic messages owned by this logical channel.
    let handles = remove_logical_periodics(d, channel_id);
    let ch = d.channels.remove(&channel_id).unwrap();
    let rc = if let Some(bch) = ch.backend {
        let still_shared = if let Some(phys) = d.physical.get_mut(&bch) {
            phys.logical_ids.retain(|&id| id != channel_id);
            !phys.logical_ids.is_empty()
        } else {
            false
        };
        if still_shared {
            // Release only this logical channel's hardware filters and keep
            // the underlying physical channel alive for sibling logical channels.
            for f in &ch.filters {
                if let Some(ref key) = f.hw_key {
                    release_hw_filter(d, bch, key);
                }
            }
            sync_physical_loopback(d, bch);
            status::STATUS_NOERROR
        } else {
            d.physical.remove(&bch);
            r2s(d.backend.stop_channel(bch))
        }
    } else {
        status::STATUS_NOERROR
    };
    drop(g);
    for h in handles {
        let _ = h.join();
    }
    rc
}

// ---------------------------------------------------------------------------
// Filters
// ---------------------------------------------------------------------------

pub fn start_msg_filter(
    channel_id: u32,
    filter_type: u32,
    mask: &[u8],
    code: &[u8],
    extra: &[u8],
) -> (i32, u32) {
    start_msg_filter_with_flags(channel_id, filter_type, mask, code, extra, 0)
}

pub fn start_msg_filter_with_flags(
    channel_id: u32,
    filter_type: u32,
    mask: &[u8],
    code: &[u8],
    extra: &[u8],
    tx_flags: u32,
) -> (i32, u32) {
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), Default::default()));
    let ch_proto = match d.channels.get(&channel_id) {
        Some(c) => c.protocol_id,
        None => return (status::ERR_INVALID_CHANNEL_ID, 0),
    };
    if !matches!(
        filter_type,
        filter::PASS_FILTER | filter::BLOCK_FILTER | filter::FLOW_CONTROL_FILTER
    ) {
        return (status::ERR_INVALID_FLAGS, 0);
    }
    // Flow control filters need the extra (response) id.
    if filter_type == filter::FLOW_CONTROL_FILTER && extra.len() < 4 {
        return (status::ERR_INVALID_MSG, 0);
    }
    if mask.len() != code.len() {
        return (status::ERR_INVALID_MSG, 0);
    }
    // Uniqueness within this logical channel: same type + same code/mask may
    // not be registered twice.
    if d.channels.get(&channel_id).unwrap().filters.iter().any(|f| {
        f.kind == filter_type && f.code == code && f.mask == mask && f.tx_flags == tx_flags
    }) {
        return (status::ERR_NOT_UNIQUE, 0);
    }
    let bch = match bind_logical_channel(d, channel_id, None) {
        Ok(b) => b,
        Err(rc) => return (rc, 0),
    };
    let is_shared = d
        .physical
        .get(&bch)
        .map(|p| p.logical_ids.len() > 1)
        .unwrap_or(false);

    // Across sibling logical channels on the same physical channel, two
    // FLOW_CONTROL_FILTERs cannot claim the same masked RX CAN ID.
    if is_shared && filter_type == filter::FLOW_CONTROL_FILTER {
        let masked_new: Vec<u8> = code.iter().zip(mask.iter()).map(|(c, m)| c & m).collect();
        let siblings = d
            .physical
            .get(&bch)
            .map(|p| p.logical_ids.clone())
            .unwrap_or_default();
        for sib_id in siblings {
            if sib_id == channel_id {
                continue;
            }
            if let Some(sib) = d.channels.get(&sib_id) {
                let conflict = sib.filters.iter().any(|f| {
                    if f.kind != filter::FLOW_CONTROL_FILTER || f.tx_flags != tx_flags {
                        return false;
                    }
                    let masked_existing: Vec<u8> =
                        f.code.iter().zip(f.mask.iter()).map(|(c, m)| c & m).collect();
                    masked_existing == masked_new && f.mask == mask
                });
                if conflict {
                    return (status::ERR_NOT_UNIQUE, 0);
                }
            }
        }
    }

    let is_iso_tp = matches!(
        base_protocol(ch_proto),
        protocol::ISO15765
            | protocol::SW_ISO15765_PS
            | protocol::FT_ISO15765_PS
            | protocol::FD_ISO15765_PS
    );
    let eff_tx_flags = if is_iso_tp
        && filter_type == filter::FLOW_CONTROL_FILTER
        && active_persona().force_iso15765_fc_pad
    {
        tx_flags | tx_flags::ISO15765_FRAME_PAD
    } else {
        tx_flags
    };

    // On a shared physical channel, BLOCK_FILTERs are enforced per-logical-channel
    // in software so one channel cannot block frames belonging to a sibling.
    let (hw_id, hw_key) = if is_shared && filter_type == filter::BLOCK_FILTER {
        (None, None)
    } else {
        let key = HwFilterKey {
            kind: filter_type,
            mask: mask.to_vec(),
            code: code.to_vec(),
            extra: extra.to_vec(),
            tx_flags: eff_tx_flags,
        };
        let existing_hw = d
            .physical
            .get_mut(&bch)
            .and_then(|p| p.hw_filters.get_mut(&key))
            .map(|(hid, refs)| {
                *refs += 1;
                *hid
            });
        if let Some(hid) = existing_hw {
            (hid, Some(key))
        } else {
            let hid = match d
                .backend
                .start_msg_filter(bch, filter_type, mask, code, extra, eff_tx_flags)
            {
                Ok(id) => id,
                Err(e) => return (e.to_status(), 0),
            };
            if let Some(phys) = d.physical.get_mut(&bch) {
                phys.hw_filters.insert(key.clone(), (hid, 1));
            }
            (hid, Some(key))
        }
    };

    let id = d.next_filter_id;
    d.next_filter_id += 1;
    let ch = d.channels.get_mut(&channel_id).unwrap();
    ch.filters.push(Filter {
        kind: filter_type,
        id,
        hw_id,
        hw_key,
        code: code.to_vec(),
        mask: mask.to_vec(),
        resp: extra.to_vec(),
        tx_flags,
    });
    (status::STATUS_NOERROR, id)
}

/// Remove a previously started message filter.
pub fn stop_msg_filter(channel_id: u32, filter_id: u32) -> i32 {
    let mut g = lock_device();
    let d = device!(g => missing_device_status());
    let (bch, hw_key, hw_id) = match d.channels.get_mut(&channel_id) {
        Some(ch) => {
            let Some(pos) = ch.filters.iter().position(|f| f.id == filter_id) else {
                return status::ERR_INVALID_FILTER_ID;
            };
            let removed = ch.filters.remove(pos);
            (ch.backend, removed.hw_key, removed.hw_id)
        }
        None => return status::ERR_INVALID_CHANNEL_ID,
    };
    if let Some(bch) = bch {
        if let Some(key) = hw_key {
            release_hw_filter(d, bch, &key);
        } else if let Some(hid) = hw_id {
            let _ = d.backend.stop_msg_filter(bch, hid);
        }
    }
    status::STATUS_NOERROR
}

/// Does a received message pass the channel's filter set?
///
/// J2534 semantics: with no filters registered everything passes. With
/// filters, a message passes if any PASS/FLOW filter matches and no BLOCK
/// filter matches. Flow-control filters match on the *request* id (the FC
/// `resp` bytes are what the device transmits as the CTS frame, which the
/// engine handles inside the backend contract).
fn passes_filters(ch: &Channel, msg: &Msg) -> bool {
    if ch.filters.is_empty() {
        return true;
    }
    let blocked = ch
        .filters
        .iter()
        .filter(|f| f.kind == filter::BLOCK_FILTER)
        .any(|f| msg_matches(&f.code, &f.mask, msg));
    if blocked {
        return false;
    }
    let has_pass = ch
        .filters
        .iter()
        .any(|f| f.kind == filter::PASS_FILTER || f.kind == filter::FLOW_CONTROL_FILTER);
    if !has_pass {
        return true; // only block filters registered
    }
    ch.filters
        .iter()
        .filter(|f| f.kind == filter::PASS_FILTER || f.kind == filter::FLOW_CONTROL_FILTER)
        .any(|f| msg_matches(&f.code, &f.mask, msg))
}

fn msg_matches(code: &[u8], mask: &[u8], msg: &Msg) -> bool {
    let n = code.len().min(mask.len()).min(msg.data.len());
    // Compare only the masked prefix; bytes beyond the filter length are
    // unconstrained.
    for i in 0..n {
        if (msg.data[i] ^ code[i]) & mask[i] != 0 {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// Message I/O
// ---------------------------------------------------------------------------

pub fn write_msgs(channel_id: u32, msgs: &mut [Msg], timeout: Duration) -> (i32, usize) {
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), Default::default()));
    let ch_proto = match d.channels.get(&channel_id) {
        Some(c) => c.protocol_id,
        None => return (status::ERR_INVALID_CHANNEL_ID, 0),
    };
    for m in msgs.iter() {
        if base_protocol(m.protocol_id) != base_protocol(ch_proto) {
            return (status::ERR_MSG_PROTOCOL_ID, 0);
        }
    }
    let bch = match bind_logical_channel(d, channel_id, None) {
        Ok(b) => b,
        Err(rc) => return (rc, 0),
    };
    match d.backend.transmit(bch, msgs, timeout) {
        Ok(n) => (status::STATUS_NOERROR, n),
        Err(BackendError::Timeout) => (status::ERR_TIMEOUT, 0),
        Err(e) => (e.to_status(), 0),
    }
}

/// Fan out a batch of messages pulled from physical channel `bch` into every
/// attached logical channel's RX queue whose filters (and `LOOPBACK` mode for
/// TX echoes) match. Re-tags `Msg::protocol_id` with each logical channel's
/// opened `protocol_id`.
fn fanout_rx_msgs(d: &mut Device, bch: BackendChannel, got: Vec<Msg>, stamp_here: bool) {
    let logical_ids = match d.physical.get(&bch) {
        Some(p) => p.logical_ids.clone(),
        None => return,
    };
    for mut m in got {
        if stamp_here {
            m.timestamp = crate::backend::rx_timestamp_us();
        }
        let is_tx_echo = (m.rx_status & rx_status::TX_MSG_TYPE) != 0;
        for &cid in &logical_ids {
            let Some(ch) = d.channels.get_mut(&cid) else {
                continue;
            };
            if is_tx_echo
                && ch.params.get(&config::LOOPBACK).copied().unwrap_or(0) == 0
            {
                continue;
            }
            if passes_filters(ch, &m) {
                let mut copy = m.clone();
                copy.protocol_id = ch.protocol_id;
                if ch.rx_queue.len() >= MAX_LOGICAL_RX_QUEUE {
                    ch.rx_queue.pop_front();
                }
                ch.rx_queue.push_back(copy);
            }
        }
    }
}

pub fn read_msgs(channel_id: u32, want: usize, timeout: Duration) -> (i32, Vec<Msg>) {
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), Default::default()));
    if !d.channels.contains_key(&channel_id) {
        return (status::ERR_INVALID_CHANNEL_ID, Vec::new());
    }
    let bch = match bind_logical_channel(d, channel_id, None) {
        Ok(b) => b,
        Err(rc) => return (rc, Vec::new()),
    };
    // Backends that stamp at arrival (the AP200's background reader) give a
    // truer time than stamping here, after the app got around to reading.
    let stamp_here = !d.backend.info().stamps_rx_time;
    let is_shared = d
        .physical
        .get(&bch)
        .map(|p| p.logical_ids.len() > 1)
        .unwrap_or(false);
    let want = want.max(1);
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    // Drain any frames already queued for this logical channel first (e.g.
    // demultiplexed while a sibling logical channel was reading).
    if let Some(ch) = d.channels.get_mut(&channel_id) {
        while out.len() < want {
            if let Some(m) = ch.rx_queue.pop_front() {
                out.push(m);
            } else {
                break;
            }
        }
    }
    if out.len() >= want {
        return (status::STATUS_NOERROR, out);
    }
    // Always give the backend at least one chance, even with a zero timeout:
    // DAS polls ReadMsgs with t=0 and expects queued replies (e.g. the 50 92
    // TesterPresent answer sitting in the adapter buffer) to come back out.
    let mut first = true;
    loop {
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() && !first {
            return (
                if out.is_empty() {
                    status::ERR_TIMEOUT
                } else {
                    status::STATUS_NOERROR
                },
                out,
            );
        }
        first = false;
        let pull = if is_shared {
            (want - out.len()).max(16)
        } else {
            want - out.len()
        };
        match d.backend.receive(bch, pull, budget.max(Duration::from_millis(1))) {
            Ok(got) => {
                fanout_rx_msgs(d, bch, got, stamp_here);
                if let Some(ch) = d.channels.get_mut(&channel_id) {
                    while out.len() < want {
                        if let Some(m) = ch.rx_queue.pop_front() {
                            out.push(m);
                        } else {
                            break;
                        }
                    }
                }
                if out.len() >= want {
                    return (status::STATUS_NOERROR, out);
                }
            }
            Err(BackendError::Timeout) => {
                if Instant::now() >= deadline {
                    return (
                        if out.is_empty() {
                            status::ERR_TIMEOUT
                        } else {
                            status::STATUS_NOERROR
                        },
                        out,
                    );
                }
            }
            Err(e) => return (e.to_status(), out),
        }
        if Instant::now() >= deadline {
            return (
                if out.is_empty() {
                    status::ERR_TIMEOUT
                } else {
                    status::STATUS_NOERROR
                },
                out,
            );
        }
    }
}

pub fn read_status(channel_id: u32) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    if d.channels.contains_key(&channel_id) {
        status::STATUS_NOERROR
    } else {
        status::ERR_INVALID_CHANNEL_ID
    }
}

// ---------------------------------------------------------------------------
// Ioctl
// ---------------------------------------------------------------------------

pub fn ioctl_get_config(channel_id: u32, params: &mut [(u32, u32)]) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    let ch = match d.channels.get_mut(&channel_id) {
        Some(c) => c,
        None => return status::ERR_INVALID_CHANNEL_ID,
    };
    let be = ch.backend;
    let is_shared = be
        .and_then(|b| d.physical.get(&b))
        .map(|p| p.logical_ids.len() > 1)
        .unwrap_or(false);
    for (p, v) in params.iter_mut() {
        // On a shared physical channel, LOOPBACK is tracked per logical channel
        // (hardware LOOPBACK is the OR across siblings), so read engine state.
        if *p == config::LOOPBACK && is_shared {
            match ch.params.get(p) {
                Some(val) => *v = *val,
                None => return status::ERR_INVALID_IOCTL_VALUE,
            }
            continue;
        }
        let hw_val = match be {
            Some(bch) => match d.backend.get_config(bch, *p) {
                Ok(val) => val,
                Err(e) => return e.to_status(),
            },
            None => None,
        };
        match hw_val {
            Some(val) => *v = val,
            None => match ch.params.get(p) {
                Some(val) => *v = *val,
                None => return status::ERR_INVALID_IOCTL_VALUE,
            },
        }
    }
    status::STATUS_NOERROR
}

fn record_channel_config_param(ch: &mut Channel, p: u32, raw_v: u32, eff_v: u32) {
    let stored_v = if p == config::J1962_PINS && (eff_v & 0xFFFF_0000) == 0xFFFF_0000 {
        eff_v & 0xFFFF
    } else {
        eff_v
    };
    ch.params.insert(p, stored_v);
    match p {
        config::FD_CAN_DATA_PHASE_RATE => {
            ch.params.insert(config::CAN_FD_DATA_PHASE_RATE, raw_v);
        }
        config::CAN_FD_DATA_PHASE_RATE => {
            ch.params.insert(config::FD_CAN_DATA_PHASE_RATE, raw_v);
        }
        config::FD_ISO15765_TX_DATA_LENGTH => {
            ch.params.insert(config::CAN_FD_TC_DATA_LENGTH, raw_v);
        }
        config::CAN_FD_TC_DATA_LENGTH => {
            ch.params.insert(config::FD_ISO15765_TX_DATA_LENGTH, raw_v);
        }
        config::HS_CAN_TERMINATION => {
            ch.params.insert(config::CAN_FD_TERMINATION, raw_v);
        }
        config::CAN_FD_TERMINATION => {
            ch.params.insert(config::HS_CAN_TERMINATION, raw_v);
        }
        _ => {}
    }
}

fn apply_config_to_bound_channel(
    d: &mut Device,
    channel_id: u32,
    bch: BackendChannel,
    p: u32,
    eff_v: u32,
) -> i32 {
    let is_shared = d
        .physical
        .get(&bch)
        .map(|phys| phys.logical_ids.len() > 1)
        .unwrap_or(false);

    if p == config::J1962_PINS {
        let canon_pins = eff_v & 0xFFFF;
        if is_shared {
            let cur_pins = d.physical.get(&bch).map(|phys| phys.key.pins).unwrap_or(0);
            if canon_pins != cur_pins {
                return status::ERR_CHANNEL_IN_USE;
            }
            if let Some(ch) = d.channels.get_mut(&channel_id) {
                record_channel_config_param(ch, p, eff_v, canon_pins);
            }
            return status::STATUS_NOERROR;
        }
        // Even on an unshared physical channel, re-muxing onto pins (or a CAN
        // controller) owned by *another* open physical channel must fail closed.
        if let Some(mut new_key) = d.physical.get(&bch).map(|phys| phys.key) {
            new_key.pins = canon_pins;
            let info = d.backend.info();
            if let Err(rc) = can_open_physical_bus(d, new_key, &info, Some(bch)) {
                return rc;
            }
        }
    }

    if p == config::DATA_RATE && is_shared {
        let cur_baud = d.physical.get(&bch).map(|phys| phys.key.baud).unwrap_or(0);
        if eff_v != cur_baud {
            return status::ERR_CHANNEL_IN_USE;
        }
        if let Some(ch) = d.channels.get_mut(&channel_id) {
            record_channel_config_param(ch, p, eff_v, eff_v);
        }
        return status::STATUS_NOERROR;
    }

    if p == config::LOOPBACK && is_shared {
        if let Some(ch) = d.channels.get_mut(&channel_id) {
            record_channel_config_param(ch, p, eff_v, eff_v);
        }
        sync_physical_loopback(d, bch);
        return status::STATUS_NOERROR;
    }

    match d.backend.set_config(bch, p, eff_v) {
        Ok(()) => {}
        Err(BackendError::NotSupported(_)) if p != config::J1962_PINS => {}
        Err(e) => return e.to_status(),
    }
    if p == config::J1962_PINS {
        if let Some(phys) = d.physical.get_mut(&bch) {
            phys.key.pins = eff_v & 0xFFFF;
        }
    } else if p == config::DATA_RATE && eff_v != 0 {
        if let Some(phys) = d.physical.get_mut(&bch) {
            phys.key.baud = eff_v;
        }
        if let Some(ch) = d.channels.get_mut(&channel_id) {
            ch.baud = eff_v;
        }
    }
    if let Some(ch) = d.channels.get_mut(&channel_id) {
        record_channel_config_param(ch, p, eff_v, eff_v);
    }
    status::STATUS_NOERROR
}

pub fn ioctl_set_config(channel_id: u32, params: &[(u32, u32)]) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    if !d.channels.contains_key(&channel_id) {
        return status::ERR_INVALID_CHANNEL_ID;
    }
    // Apply `J1962_PINS` before other parameters in the same `SET_CONFIG` list
    // so `_PS` hardware drivers (e.g. `FD_CAN_PS`, `SW_CAN_PS`) are bound — and
    // any channel reopen completes — before rate/termination settings run.
    let pin_first = params
        .iter()
        .copied()
        .filter(|&(p, _)| p == config::J1962_PINS)
        .chain(
            params
                .iter()
                .copied()
                .filter(|&(p, _)| p != config::J1962_PINS),
        );
    let persona = active_persona();
    for (p, v) in pin_first {
        let mut eff_v = v;
        if p == config::J1962_PINS {
            if let Some(ovr) = pin_override() {
                eff_v = ovr;
            } else {
                let upper = v & 0xFFFF_0000;
                match persona.j1962_pins_mode {
                    J1962PinsMode::Strict16Bit => {
                        if upper != 0 {
                            return status::ERR_INVALID_IOCTL_VALUE;
                        }
                    }
                    J1962PinsMode::AcceptAutelClearMask => {
                        if upper != 0 && upper != 0xFFFF_0000 {
                            return status::ERR_INVALID_IOCTL_VALUE;
                        }
                        if upper == 0xFFFF_0000 {
                            eff_v = v & 0xFFFF;
                        }
                    }
                    J1962PinsMode::AllowTopScanPin3 => {
                        if upper == 0xFFFF_0000 {
                            eff_v = v & 0xFFFF;
                        } else if (v & 0xFF00_0000) != 0 {
                            return status::ERR_INVALID_IOCTL_VALUE;
                        }
                    }
                }
            }
        }
        let cur_bch = d.channels.get(&channel_id).and_then(|c| c.backend);
        match cur_bch {
            Some(bch) => {
                let rc = apply_config_to_bound_channel(d, channel_id, bch, p, eff_v);
                if rc != status::STATUS_NOERROR {
                    return rc;
                }
            }
            None => {
                if p == config::J1962_PINS {
                    let canon_pins = eff_v & 0xFFFF;
                    if let Err(rc) = bind_logical_channel(d, channel_id, Some(canon_pins)) {
                        return rc;
                    }
                } else if let Some(ch) = d.channels.get_mut(&channel_id) {
                    if p == config::DATA_RATE && eff_v != 0 {
                        ch.baud = eff_v;
                    }
                    ch.pending_configs.push((p, eff_v));
                    record_channel_config_param(ch, p, v, eff_v);
                }
            }
        }
    }
    status::STATUS_NOERROR
}

pub fn ioctl_read_vbatt() -> (i32, u32) {
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), Default::default()));
    match d.backend.read_vbatt_mv() {
        Ok(mv) => {
            slot().cached_vbatt_mv.store(mv, Ordering::Relaxed);
            (status::STATUS_NOERROR, mv)
        }
        Err(e) => (e.to_status(), 0),
    }
}

pub fn ioctl_read_prog_voltage() -> (i32, u32) {
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), Default::default()));
    match d.backend.read_prog_voltage_mv() {
        Ok(mv) => (status::STATUS_NOERROR, mv),
        Err(e) => (e.to_status(), 0),
    }
}

pub fn ioctl_five_baud_init(channel_id: u32, address_byte: u8, timeout: Duration) -> (i32, [u8; 2]) {
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), [0u8; 2]));
    let ch = match d.channels.get(&channel_id) {
        Some(c) => c,
        None => return (status::ERR_INVALID_CHANNEL_ID, [0; 2]),
    };
    if !matches!(
        base_protocol(ch.protocol_id),
        protocol::ISO9141 | protocol::ISO14230
    ) {
        return (status::ERR_INVALID_IOCTL_VALUE, [0; 2]);
    }
    let Some(be) = ch.backend else {
        return (status::ERR_INVALID_CHANNEL_ID, [0; 2]);
    };
    match d.backend.five_baud_init(be, address_byte, timeout) {
        Ok(r) => (status::STATUS_NOERROR, r),
        Err(e) => (e.to_status(), [0; 2]),
    }
}

pub fn ioctl_fast_init(channel_id: u32, request: &Msg, timeout: Duration) -> (i32, Msg) {
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), Msg::new(0, Vec::new())));
    let ch = match d.channels.get(&channel_id) {
        Some(c) => c,
        None => return (status::ERR_INVALID_CHANNEL_ID, Msg::new(0, Vec::new())),
    };
    let Some(be) = ch.backend else {
        return (status::ERR_INVALID_CHANNEL_ID, Msg::new(0, Vec::new()));
    };
    match d.backend.fast_init(be, request, timeout) {
        Ok(r) => (status::STATUS_NOERROR, r),
        Err(e) => (e.to_status(), Msg::new(0, Vec::new())),
    }
}

pub fn ioctl_clear(channel_id: u32, which: u32) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    match which {
        ioctl::CLEAR_TX_BUFFER => {
            let Some(ch) = d.channels.get(&channel_id) else {
                return status::ERR_INVALID_CHANNEL_ID;
            };
            let Some(be) = ch.backend else {
                return status::STATUS_NOERROR;
            };
            r2s(d.backend.clear_tx(be))
        }
        ioctl::CLEAR_RX_BUFFER => {
            let Some(ch) = d.channels.get(&channel_id) else {
                return status::ERR_INVALID_CHANNEL_ID;
            };
            let Some(be) = ch.backend else {
                if let Some(ch) = d.channels.get_mut(&channel_id) {
                    ch.rx_queue.clear();
                }
                return status::STATUS_NOERROR;
            };
            let is_shared = d
                .physical
                .get(&be)
                .map(|p| p.logical_ids.len() > 1)
                .unwrap_or(false);
            if is_shared {
                // Drain pending hardware frames into sibling logical queues
                // first so clearing channel A never wipes channel B's replies.
                let stamp_here = !d.backend.info().stamps_rx_time;
                if let Ok(got) = d.backend.receive(be, 64, Duration::from_millis(1)) {
                    fanout_rx_msgs(d, be, got, stamp_here);
                }
                if let Some(ch) = d.channels.get_mut(&channel_id) {
                    ch.rx_queue.clear();
                }
                status::STATUS_NOERROR
            } else {
                if let Some(ch) = d.channels.get_mut(&channel_id) {
                    ch.rx_queue.clear();
                }
                r2s(d.backend.clear_rx(be))
            }
        }
        ioctl::CLEAR_PERIODIC_MSGS => {
            let Some(ch) = d.channels.get(&channel_id) else {
                return status::ERR_INVALID_CHANNEL_ID;
            };
            let be = ch.backend;
            let is_shared = be
                .and_then(|b| d.physical.get(&b))
                .map(|p| p.logical_ids.len() > 1)
                .unwrap_or(false);
            let handles = remove_logical_periodics(d, channel_id);
            if !is_shared {
                if let Some(be) = be {
                    let _ = d.backend.clear_periodic_msgs(be);
                }
            }
            drop(g);
            for h in handles {
                let _ = h.join();
            }
            status::STATUS_NOERROR
        }
        ioctl::CLEAR_MSG_FILTERS => {
            let (be, removed) = match d.channels.get_mut(&channel_id) {
                Some(c) => (c.backend, std::mem::take(&mut c.filters)),
                None => return status::ERR_INVALID_CHANNEL_ID,
            };
            if let Some(bch) = be {
                let is_shared = d
                    .physical
                    .get(&bch)
                    .map(|p| p.logical_ids.len() > 1)
                    .unwrap_or(false);
                if is_shared {
                    for f in &removed {
                        if let Some(ref key) = f.hw_key {
                            release_hw_filter(d, bch, key);
                        }
                    }
                } else {
                    if let Some(phys) = d.physical.get_mut(&bch) {
                        phys.hw_filters.clear();
                    }
                    let _ = d.backend.clear_msg_filters(bch);
                }
            }
            status::STATUS_NOERROR
        }
        ioctl::CLEAR_FUNCT_MSG_LOOKUP_TABLE => {
            d.funct_lookup.clear();
            status::STATUS_NOERROR
        }
        ioctl::ADD_TO_FUNCT_MSG_LOOKUP_TABLE | ioctl::DELETE_FROM_FUNCT_MSG_LOOKUP_TABLE => {
            // The ids arrive as an SBYTE_ARRAY; the FFI layer decodes them
            // into `extra_ids`.
            status::STATUS_NOERROR
        }
        _ => status::ERR_INVALID_IOCTL_ID,
    }
}

pub fn ioctl_sw_can_mode(channel_id: u32, high_speed: bool) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    let ch_proto = match d.channels.get(&channel_id) {
        Some(c) => c.protocol_id,
        None => return status::ERR_INVALID_CHANNEL_ID,
    };
    if !matches!(ch_proto, protocol::SW_CAN_PS | protocol::SW_ISO15765_PS) {
        return status::ERR_INVALID_IOCTL_ID;
    }
    let bch = match bind_logical_channel(d, channel_id, None) {
        Ok(b) => b,
        Err(rc) => return rc,
    };
    r2s(d.backend.sw_can_mode(bch, high_speed))
}

/// J2534-2 `GET_DEVICE_INFO (0x800C)`: report live connected-adapter capabilities.
pub fn ioctl_get_device_info(device_id: u32, params: &mut [(u32, u32, u32)]) -> i32 {
    if device_id != DEVICE_ID {
        return status::ERR_INVALID_DEVICE_ID;
    }
    let mut g = lock_device();
    let d = device!(g);
    let info = d.backend.info();
    let persona = active_persona();
    let has = |p: u32| info.protocols.contains(&p) && persona.allows_protocol(p);
    let mux_cap = |p: u32| {
        if has(p) {
            SAME_BUS_MAX_LOGICAL_CHANNELS
        } else {
            0
        }
    };
    let pin_mask = if info.pin_mux { 0x7FE7_7FE7u32 } else { 0u32 };

    use j2534_spec::device_info as di;
    for (param, value, supported) in params.iter_mut() {
        let (v, s) = match *param {
            // SERIAL_NUMBER (string) & TWISTED_PAIR: not represented as numeric u32.
            di::SERIAL_NUMBER | di::TWISTED_PAIR => (0, 0),
            di::ISO15765_MAX_CHANNELS => (mux_cap(protocol::ISO15765), 1),
            di::CAN_MAX_CHANNELS => (mux_cap(protocol::CAN), 1),
            di::J1850PWM_MAX_CHANNELS => (u32::from(has(protocol::J1850PWM)), 1),
            di::J1850VPW_MAX_CHANNELS => (u32::from(has(protocol::J1850VPW)), 1),
            di::ISO9141_MAX_CHANNELS => (u32::from(has(protocol::ISO9141)), 1),
            di::ISO14230_MAX_CHANNELS => (u32::from(has(protocol::ISO14230)), 1),
            di::SCI_A_ENGINE_MAX_CHANNELS
            | di::SCI_A_TRANS_MAX_CHANNELS
            | di::SCI_B_ENGINE_MAX_CHANNELS
            | di::SCI_B_TRANS_MAX_CHANNELS
            | di::NON_VOLATILE_STORE_1
            | di::SHORT_TO_GROUND_J1962
            | di::PROG_VOLTAGE_J1962 => (0, 1),
            di::CAN_PS_MAX_CHANNELS => (mux_cap(protocol::CAN_PS), 1),
            di::ISO15765_PS_MAX_CHANNELS => (mux_cap(protocol::ISO15765_PS), 1),
            di::SW_CAN_PS_MAX_CHANNELS => (mux_cap(protocol::SW_CAN_PS), 1),
            di::SW_ISO15765_PS_MAX_CHANNELS => (mux_cap(protocol::SW_ISO15765_PS), 1),
            di::FT_CAN_PS_MAX_CHANNELS => (mux_cap(protocol::FT_CAN_PS), 1),
            di::FT_ISO15765_PS_MAX_CHANNELS => (mux_cap(protocol::FT_ISO15765_PS), 1),
            di::FD_CAN_PS_MAX_CHANNELS => (mux_cap(protocol::FD_CAN_PS), 1),
            di::FD_ISO15765_PS_MAX_CHANNELS => (mux_cap(protocol::FD_ISO15765_PS), 1),
            di::ISO9141_PS_MAX_CHANNELS => (u32::from(has(protocol::ISO9141_PS)), 1),
            di::ISO14230_PS_MAX_CHANNELS => (u32::from(has(protocol::ISO14230_PS)), 1),
            di::J1962_PIN_MUX_MASK => (pin_mask, u32::from(info.pin_mux)),
            _ => (0, 0),
        };
        *value = v;
        *supported = s;
    }
    status::STATUS_NOERROR
}

fn fill_protocol_info(proto: u32, info: &BackendInfo, params: &mut [(u32, u32, u32)]) {
    let bp = base_protocol(proto);
    let is_iso_tp = matches!(
        bp,
        protocol::ISO15765
            | protocol::SW_ISO15765_PS
            | protocol::FT_ISO15765_PS
            | protocol::FD_ISO15765_PS
    );
    let is_fd = matches!(bp, protocol::FD_CAN_PS | protocol::FD_ISO15765_PS);
    let min_len = match bp {
        protocol::ISO9141 | protocol::ISO14230 => 1u32,
        _ => 4u32,
    };
    let pin_mask = if info.pin_mux { 0x7FE7_7FE7u32 } else { 0u32 };

    use j2534_spec::protocol_info as pi;
    for (param, value, supported) in params.iter_mut() {
        let (v, s) = match *param {
            pi::MAX_RX_BUFFER_SIZE => (j2534_spec::J2534_MSG_DATA_MAX as u32, 1),
            pi::MAX_PASS_FILTERS => (info.max_pass_filters, 1),
            pi::MAX_BLOCK_FILTERS => (info.max_block_filters, 1),
            pi::MAX_FLOW_CONTROL_FILTERS => {
                (if is_iso_tp { info.max_flow_control_filters } else { 0 }, 1)
            }
            pi::MAX_PERIODIC_MSGS => {
                (info.max_periodic_msgs.max(MAX_ENGINE_PERIODIC_MSGS as u32), 1)
            }
            pi::MAX_MSG_LENGTH => (j2534_spec::J2534_MSG_DATA_MAX as u32, 1),
            pi::MIN_MSG_LENGTH => (min_len, 1),
            pi::CAN_FD_SUPPORTED => (u32::from(is_fd), 1),
            pi::J1962_PINS_SUPPORTED => (pin_mask, u32::from(info.pin_mux)),
            _ => (0, 0),
        };
        *value = v;
        *supported = s;
    }
}

/// J2534-2 `GET_PROTOCOL_INFO (0x800D)` by open `ChannelID`.
pub fn ioctl_get_protocol_info(channel_id: u32, params: &mut [(u32, u32, u32)]) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    let info = d.backend.info();
    let Some(ch) = d.channels.get(&channel_id) else {
        return status::ERR_INVALID_CHANNEL_ID;
    };
    fill_protocol_info(ch.protocol_id, &info, params);
    status::STATUS_NOERROR
}

/// J2534-2 `GET_PROTOCOL_INFO (0x800D)` by `(DeviceID, ProtocolID)` before `Connect` (audit M-6).
pub fn ioctl_get_protocol_info_by_id(
    device_id: u32,
    protocol_id: u32,
    params: &mut [(u32, u32, u32)],
) -> i32 {
    if device_id != DEVICE_ID {
        return status::ERR_INVALID_DEVICE_ID;
    }
    let mut g = lock_device();
    let d = device!(g);
    let info = d.backend.info();
    let persona = active_persona();
    if !info.protocols.contains(&protocol_id) || !persona.allows_protocol(protocol_id) {
        return status::ERR_INVALID_PROTOCOL_ID;
    }
    fill_protocol_info(protocol_id, &info, params);
    status::STATUS_NOERROR
}

/// Decode/apply a functional-lookup-table update (ids big-endian in `bytes`).
pub fn ioctl_funct_lookup(add: bool, bytes: &[u8]) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    for chunk in bytes.chunks_exact(4) {
        let id = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        if add {
            if !d.funct_lookup.contains(&id) {
                d.funct_lookup.push(id);
            }
        } else {
            d.funct_lookup.retain(|x| *x != id);
        }
    }
    status::STATUS_NOERROR
}

pub fn set_programming_voltage(device_id: u32, pin: u32, mv: u32) -> i32 {
    if device_id != DEVICE_ID {
        return status::ERR_INVALID_DEVICE_ID;
    }
    if mv != voltage::VOLTAGE_OFF
        && mv != voltage::SHORT_TO_GROUND
        && (mv < voltage::MIN_MV || mv > voltage::MAX_MV)
    {
        return status::ERR_INVALID_IOCTL_VALUE;
    }
    let mut g = lock_device();
    let d = device!(g);
    r2s(d.backend.set_programming_voltage(pin, mv))
}

// ---------------------------------------------------------------------------
// Periodic messages
// ---------------------------------------------------------------------------

pub fn start_periodic(channel_id: u32, msg: &Msg, interval_ms: u32) -> (i32, u32) {
    let mut g = lock_device();
    let d = device!(g => (missing_device_status(), Default::default()));
    let ch_proto = match d.channels.get(&channel_id) {
        Some(c) => c.protocol_id,
        None => return (status::ERR_INVALID_CHANNEL_ID, 0),
    };
    if base_protocol(msg.protocol_id) != base_protocol(ch_proto) {
        return (status::ERR_MSG_PROTOCOL_ID, 0);
    }
    if interval_ms == 0 {
        return (status::ERR_INVALID_TIME_INTERVAL, 0);
    }
    let existing_for_ch = d
        .periodics
        .values()
        .filter(|p| p.logical_channel == channel_id)
        .count();
    if existing_for_ch >= MAX_ENGINE_PERIODIC_MSGS {
        return (status::ERR_EXCEEDED_LIMIT, 0);
    }
    let bch = match bind_logical_channel(d, channel_id, None) {
        Ok(b) => b,
        Err(rc) => return (rc, 0),
    };
    // Try MCU-offloaded periodic first; if the adapter hits its firmware table
    // cap (e.g. AP200/AP2500's 5-entry cap, FINDINGS F-069), transparently
    // overflow onto host-scheduled ticks so every adapter supports 10 periodics.
    let hw_id = match d.backend.start_periodic_msg(bch, msg, interval_ms) {
        Ok(hid) => hid,
        Err(e) if e.to_status() == status::ERR_EXCEEDED_LIMIT => None,
        Err(e) => return (e.to_status(), 0),
    };
    let id = d.next_periodic;
    d.next_periodic += 1;
    if let Some(hid) = hw_id {
        d.periodics.insert(
            id,
            Periodic {
                msg: msg.clone(),
                logical_channel: channel_id,
                channel: bch,
                hw_id: Some(hid),
                interval: Duration::from_millis(interval_ms as u64),
                stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                handle: None,
            },
        );
    } else {
        spawn_periodic(
            d,
            id,
            channel_id,
            bch,
            msg.clone(),
            Duration::from_millis(interval_ms as u64),
        );
    }
    (status::STATUS_NOERROR, id)
}

fn spawn_periodic(
    d: &mut Device,
    id: u32,
    logical_channel: u32,
    channel: BackendChannel,
    msg: Msg,
    interval: Duration,
) {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let msg_for_thread = msg.clone();
    let handle = thread::spawn(move || {
        // Each tick re-locks the global device. If the device or owning logical
        // channel is gone we stop.
        while !stop2.load(Ordering::SeqCst) {
            thread::sleep(interval);
            if stop2.load(Ordering::SeqCst) {
                break;
            }
            let mut g = lock_device();
            if let Some(dev) = g.as_mut() {
                if dev.open && dev.channels.contains_key(&logical_channel) {
                    let _ = dev.backend.transmit(
                        channel,
                        std::slice::from_ref(&msg_for_thread),
                        Duration::from_millis(50),
                    );
                }
            }
        }
    });
    d.periodics.insert(
        id,
        Periodic {
            msg,
            logical_channel,
            channel,
            hw_id: None,
            interval,
            stop,
            handle: Some(handle),
        },
    );
}

pub fn stop_periodic(periodic_id: u32) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    match d.periodics.remove(&periodic_id) {
        Some(p) => {
            if let Some(hid) = p.hw_id {
                let _ = d.backend.stop_periodic_msg(p.channel, hid);
            }
            p.stop.store(true, Ordering::SeqCst);
            if let Some(h) = p.handle {
                drop(g);
                let _ = h.join();
            }
            status::STATUS_NOERROR
        }
        None => status::ERR_INVALID_MSG_ID,
    }
}

pub fn reset_board() -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    d.stop_all_periodics();
    let bchs: Vec<BackendChannel> = d.physical.keys().copied().collect();
    d.physical.clear();
    d.channels.clear();
    for bch in bchs {
        let _ = d.backend.stop_channel(bch);
    }
    status::STATUS_NOERROR
}

/// Exposed for tests: number of live logical channels.
pub fn debug_channel_count() -> usize {
    lock_device().as_ref().map(|d| d.channels.len()).unwrap_or(0)
}

/// Exposed for tests: number of live physical backend channels.
pub fn debug_physical_channel_count() -> usize {
    lock_device().as_ref().map(|d| d.physical.len()).unwrap_or(0)
}

/// Serializes tests that drive the global device.
#[cfg(test)]
pub(crate) fn test_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Exposed for tests: install a fresh mock-backed device and open it.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn test_device() {
    install_backend(Box::new(crate::backend::mock::MockBackend::new()));
    let s = slot();
    s.opens.store(0, Ordering::SeqCst);
    assert_eq!(open(None), status::STATUS_NOERROR);
}

/// Exposed for tests: force-close everything.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn test_teardown() {
    let _ = term();
}

// Keep unused-import linters quiet for items only used in some cfg combos.
const _: fn() = || {
    let _ = connect_flags::CAN_29BIT_ID;
    let _ = ioctl::READ_PROG_VOLTAGE;
};

#[cfg(test)]
mod multichannel_tests {
    use super::*;
    use crate::backend::{BackendResult, VciBackend};
    use std::sync::Arc;

    /// Recording spy backend wrapping an in-memory CAN bus + configurable MCU caps
    /// (e.g. AP2500's 5-periodic limit and 16-FC / 10-PASS limit, FINDINGS F-069).
    #[derive(Default)]
    struct SpyState {
        start_channels: usize,
        stop_channels: usize,
        start_filters: Vec<(u32, Vec<u8>)>,
        stop_filters: Vec<u32>,
        clear_rx_calls: usize,
        clear_filters_calls: usize,
        hw_periodics_active: Vec<u32>,
        hw_periodic_cap: usize,
        next_hw_fid: u32,
        next_hw_pid: u32,
        tx_msgs: Vec<Msg>,
        rx_queue: VecDeque<Msg>,
        loopback: bool,
        max_fc: u32,
        max_pass: u32,
        max_block: u32,
        max_can_controllers: u32,
        dedicated_can0_pins: Option<u32>,
    }

    struct SpyBackend {
        open: bool,
        next_bch: u32,
        state: Arc<Mutex<SpyState>>,
    }

    impl SpyBackend {
        fn new(hw_periodic_cap: usize, max_fc: u32, max_pass: u32) -> (Self, Arc<Mutex<SpyState>>) {
            Self::with_can_controllers(hw_periodic_cap, max_fc, max_pass, 1, None)
        }

        fn with_can_controllers(
            hw_periodic_cap: usize,
            max_fc: u32,
            max_pass: u32,
            max_can_controllers: u32,
            dedicated_can0_pins: Option<u32>,
        ) -> (Self, Arc<Mutex<SpyState>>) {
            let state = Arc::new(Mutex::new(SpyState {
                hw_periodic_cap,
                next_hw_fid: 100,
                next_hw_pid: 200,
                max_fc,
                max_pass,
                max_block: max_pass,
                max_can_controllers,
                dedicated_can0_pins,
                ..Default::default()
            }));
            (
                SpyBackend {
                    open: false,
                    next_bch: 1,
                    state: state.clone(),
                },
                state,
            )
        }
    }

    impl VciBackend for SpyBackend {
        fn info(&self) -> BackendInfo {
            let st = self.state.lock().unwrap();
            BackendInfo {
                name: "spy".into(),
                description: "Spy test backend".into(),
                firmware_version: "SPY1.0".into(),
                protocols: vec![
                    protocol::ISO15765,
                    protocol::ISO15765_PS,
                    protocol::CAN,
                    protocol::CAN_PS,
                    protocol::SW_ISO15765_PS,
                    protocol::SW_CAN_PS,
                    protocol::ISO9141,
                    protocol::ISO9141_PS,
                    protocol::ISO14230,
                    protocol::ISO14230_PS,
                ],
                pin_mux: true,
                stamps_rx_time: false,
                max_flow_control_filters: st.max_fc,
                max_pass_filters: st.max_pass,
                max_block_filters: st.max_block,
                max_periodic_msgs: st.hw_periodic_cap as u32,
                max_hw_channels: 3,
                max_can_controllers: st.max_can_controllers,
                dedicated_can0_pins: st.dedicated_can0_pins,
            }
        }

        fn open(&mut self) -> BackendResult<()> {
            self.open = true;
            Ok(())
        }
        fn close(&mut self) {
            self.open = false;
        }
        fn is_alive(&self) -> bool {
            self.open
        }

        fn start_channel(
            &mut self,
            _protocol_id: u32,
            _flags: u32,
            _data_rate: u32,
        ) -> BackendResult<BackendChannel> {
            let mut st = self.state.lock().unwrap();
            st.start_channels += 1;
            let id = self.next_bch;
            self.next_bch += 1;
            Ok(BackendChannel(id))
        }

        fn stop_channel(&mut self, _channel: BackendChannel) -> BackendResult<()> {
            self.state.lock().unwrap().stop_channels += 1;
            Ok(())
        }

        fn transmit(
            &mut self,
            _channel: BackendChannel,
            msgs: &[Msg],
            _timeout: Duration,
        ) -> BackendResult<usize> {
            let mut st = self.state.lock().unwrap();
            for m in msgs {
                st.tx_msgs.push(m.clone());
                if st.loopback {
                    let mut echo = m.clone();
                    echo.rx_status |= rx_status::TX_MSG_TYPE;
                    st.rx_queue.push_back(echo);
                }
            }
            Ok(msgs.len())
        }

        fn receive(
            &mut self,
            _channel: BackendChannel,
            want: usize,
            _timeout: Duration,
        ) -> BackendResult<Vec<Msg>> {
            let mut st = self.state.lock().unwrap();
            let mut out = Vec::new();
            while out.len() < want {
                if let Some(m) = st.rx_queue.pop_front() {
                    out.push(m);
                } else {
                    break;
                }
            }
            if out.is_empty() {
                Err(BackendError::Timeout)
            } else {
                Ok(out)
            }
        }

        fn clear_tx(&mut self, _channel: BackendChannel) -> BackendResult<()> {
            Ok(())
        }

        fn clear_rx(&mut self, _channel: BackendChannel) -> BackendResult<()> {
            let mut st = self.state.lock().unwrap();
            st.clear_rx_calls += 1;
            st.rx_queue.clear();
            Ok(())
        }

        fn set_config(
            &mut self,
            _channel: BackendChannel,
            param: u32,
            value: u32,
        ) -> BackendResult<()> {
            if param == config::LOOPBACK {
                self.state.lock().unwrap().loopback = value != 0;
            }
            Ok(())
        }

        fn start_msg_filter(
            &mut self,
            _channel: BackendChannel,
            filter_type: u32,
            _mask: &[u8],
            code: &[u8],
            _extra: &[u8],
            _tx_flags: u32,
        ) -> BackendResult<Option<u32>> {
            let mut st = self.state.lock().unwrap();
            let hid = st.next_hw_fid;
            st.next_hw_fid += 1;
            st.start_filters.push((filter_type, code.to_vec()));
            Ok(Some(hid))
        }

        fn stop_msg_filter(&mut self, _channel: BackendChannel, hw_id: u32) -> BackendResult<()> {
            self.state.lock().unwrap().stop_filters.push(hw_id);
            Ok(())
        }

        fn clear_msg_filters(&mut self, _channel: BackendChannel) -> BackendResult<()> {
            self.state.lock().unwrap().clear_filters_calls += 1;
            Ok(())
        }

        fn start_periodic_msg(
            &mut self,
            _channel: BackendChannel,
            _msg: &Msg,
            _interval_ms: u32,
        ) -> BackendResult<Option<u32>> {
            let mut st = self.state.lock().unwrap();
            if st.hw_periodics_active.len() >= st.hw_periodic_cap {
                return Err(BackendError::Failed(
                    "PassThruStartPeriodicMsg status 0xc".into(),
                ));
            }
            let pid = st.next_hw_pid;
            st.next_hw_pid += 1;
            st.hw_periodics_active.push(pid);
            Ok(Some(pid))
        }

        fn stop_periodic_msg(
            &mut self,
            _channel: BackendChannel,
            hw_id: u32,
        ) -> BackendResult<()> {
            let mut st = self.state.lock().unwrap();
            st.hw_periodics_active.retain(|&p| p != hw_id);
            Ok(())
        }
    }

    #[test]
    fn same_bus_iso15765_multiplexes_on_one_physical_channel_and_demuxes_rx() {
        let _g = test_lock();
        term();
        let (spy, st) = SpyBackend::new(5, 16, 10);
        install_backend(Box::new(spy));
        assert_eq!(open(None), status::STATUS_NOERROR);

        // Two logical ISO15765 channels on 500k HS-CAN (Pins 6+14): e.g. CR3_UP + ZGW.
        let (rc, ch_a) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        let (rc, ch_b) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(debug_channel_count(), 2);
        assert_eq!(debug_physical_channel_count(), 1);
        assert_eq!(st.lock().unwrap().start_channels, 1);

        let mask = [0xFF, 0xFF, 0xFF, 0xFF];
        let (rc, _fa) = start_msg_filter(
            ch_a,
            filter::FLOW_CONTROL_FILTER,
            &mask,
            &[0, 0, 7, 0xE8],
            &[0, 0, 7, 0xE0],
        );
        assert_eq!(rc, status::STATUS_NOERROR);
        let (rc, _fb) = start_msg_filter(
            ch_b,
            filter::FLOW_CONTROL_FILTER,
            &mask,
            &[0, 0, 4, 0xE3],
            &[0, 0, 5, 0x63],
        );
        assert_eq!(rc, status::STATUS_NOERROR);

        // Enqueue reply for A (0x07E8) BEFORE reply for B (0x04E3) on the single
        // physical bus, then read from B first!
        {
            let mut s = st.lock().unwrap();
            s.rx_queue
                .push_back(Msg::new(protocol::ISO15765, vec![0, 0, 7, 0xE8, 0x5A, 0x87]));
            s.rx_queue
                .push_back(Msg::new(protocol::ISO15765, vec![0, 0, 4, 0xE3, 0x50, 0x92]));
        }

        let (rc, rx_b) = read_msgs(ch_b, 4, Duration::from_millis(20));
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(rx_b.len(), 1);
        assert_eq!(&rx_b[0].data[..4], &[0, 0, 4, 0xE3]);

        // Clearing B's RX buffer must NOT wipe A's already-demultiplexed frame
        // or call hardware clear_rx on the shared channel.
        assert_eq!(ioctl_clear(ch_b, ioctl::CLEAR_RX_BUFFER), status::STATUS_NOERROR);
        assert_eq!(st.lock().unwrap().clear_rx_calls, 0);

        // Now read from A: its 0x07E8 reply was preserved in A's logical queue!
        let (rc, rx_a) = read_msgs(ch_a, 4, Duration::from_millis(20));
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(rx_a.len(), 1);
        assert_eq!(&rx_a[0].data[..4], &[0, 0, 7, 0xE8]);

        // Disconnecting B removes only B's hw filter and keeps physical channel open.
        assert_eq!(disconnect(ch_b), status::STATUS_NOERROR);
        assert_eq!(debug_channel_count(), 1);
        assert_eq!(debug_physical_channel_count(), 1);
        assert_eq!(st.lock().unwrap().stop_channels, 0);
        assert_eq!(st.lock().unwrap().stop_filters, vec![101]);

        // Disconnecting last logical channel A tears down the physical channel.
        assert_eq!(disconnect(ch_a), status::STATUS_NOERROR);
        assert_eq!(debug_channel_count(), 0);
        assert_eq!(debug_physical_channel_count(), 0);
        assert_eq!(st.lock().unwrap().stop_channels, 1);

        term();
    }

    #[test]
    fn ps_channel_deferred_bind_joins_same_pins_and_fails_closed_on_conflicts() {
        let _g = test_lock();
        term();
        let (spy, st) = SpyBackend::new(10, 32, 20);
        install_backend(Box::new(spy));
        assert_eq!(open(None), status::STATUS_NOERROR);

        // Open plain ISO15765 @ 500k (implicitly 0x060E).
        let (rc, ch1) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(debug_physical_channel_count(), 1);

        // Open ISO15765_PS @ 500k -> deferred until SET_CONFIG(J1962_PINS).
        let (rc, ch2) = connect(DEVICE_ID, protocol::ISO15765_PS, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(
            ioctl_set_config(ch2, &[(config::J1962_PINS, 0x060E)]),
            status::STATUS_NOERROR
        );
        assert_eq!(debug_physical_channel_count(), 1);
        assert_eq!(st.lock().unwrap().start_channels, 1);

        // Received frames on ch2 are tagged with ch2's opened ProtocolID (ISO15765_PS).
        {
            let mut s = st.lock().unwrap();
            s.rx_queue
                .push_back(Msg::new(protocol::ISO15765, vec![0, 0, 7, 0xE8, 0x7E]));
        }
        let (rc, rx2) = read_msgs(ch2, 1, Duration::from_millis(20));
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(rx2[0].protocol_id, protocol::ISO15765_PS);

        // Another ISO15765_PS requesting different pins (0x030B) must fail closed!
        let (rc, ch3) = connect(DEVICE_ID, protocol::ISO15765_PS, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(
            ioctl_set_config(ch3, &[(config::J1962_PINS, 0x030B)]),
            status::ERR_CHANNEL_IN_USE
        );
        assert_eq!(disconnect(ch3), status::STATUS_NOERROR);

        // Changing pins or baud on an already-shared physical channel must fail closed!
        assert_eq!(
            ioctl_set_config(ch2, &[(config::J1962_PINS, 0x030B)]),
            status::ERR_CHANNEL_IN_USE
        );
        assert_eq!(
            ioctl_set_config(ch2, &[(config::DATA_RATE, 125_000)]),
            status::ERR_CHANNEL_IN_USE
        );

        // Different baud or protocol family (raw CAN vs ISO15765) fails closed at connect!
        assert_eq!(
            connect(DEVICE_ID, protocol::ISO15765, 0, 125_000).0,
            status::ERR_CHANNEL_IN_USE
        );
        assert_eq!(
            connect(DEVICE_ID, protocol::CAN, 0, 500_000).0,
            status::ERR_CHANNEL_IN_USE
        );

        // K-Line is never multiplexed: 1st K-Line succeeds, 2nd K-Line fails closed!
        let (rc, k1) = connect(DEVICE_ID, protocol::ISO9141, 0, 10_400);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(
            connect(DEVICE_ID, protocol::ISO14230, 0, 10_400).0,
            status::ERR_CHANNEL_IN_USE
        );
        assert_eq!(
            connect(DEVICE_ID, protocol::ISO9141_PS, 0, 10_400).0,
            status::ERR_CHANNEL_IN_USE
        );

        assert_eq!(disconnect(k1), status::STATUS_NOERROR);
        assert_eq!(disconnect(ch2), status::STATUS_NOERROR);
        assert_eq!(disconnect(ch1), status::STATUS_NOERROR);
        term();
    }

    #[test]
    fn shared_channel_isolates_periodics_filters_loopback_and_overflows_mcu_periodic_cap() {
        let _g = test_lock();
        term();
        // Simulate AP2500's 5-periodic MCU cap (F-069).
        let (spy, st) = SpyBackend::new(5, 16, 10);
        install_backend(Box::new(spy));
        assert_eq!(open(None), status::STATUS_NOERROR);

        let (rc, ch_a) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        let (rc, ch_b) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);

        // Duplicate FC filter across siblings for same RX CAN ID -> ERR_NOT_UNIQUE.
        let mask = [0xFF; 4];
        assert_eq!(
            start_msg_filter(
                ch_a,
                filter::FLOW_CONTROL_FILTER,
                &mask,
                &[0, 0, 7, 0xE8],
                &[0, 0, 7, 0xE0],
            )
            .0,
            status::STATUS_NOERROR
        );
        assert_eq!(
            start_msg_filter(
                ch_b,
                filter::FLOW_CONTROL_FILTER,
                &mask,
                &[0, 0, 7, 0xE8],
                &[0, 0, 7, 0xE0],
            )
            .0,
            status::ERR_NOT_UNIQUE
        );

        // Shared PASS_FILTER is refcounted on hardware (1 start, 0 stop when only A stops).
        let (rc, pa) = start_msg_filter(ch_a, filter::PASS_FILTER, &mask, &[0, 0, 6, 0x00], &[]);
        assert_eq!(rc, status::STATUS_NOERROR);
        let (rc, pb) = start_msg_filter(ch_b, filter::PASS_FILTER, &mask, &[0, 0, 6, 0x00], &[]);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(st.lock().unwrap().start_filters.len(), 2); // 1 FC + 1 shared PASS
        assert_eq!(stop_msg_filter(ch_a, pa), status::STATUS_NOERROR);
        assert!(st.lock().unwrap().stop_filters.is_empty()); // still held by ch_b
        assert_eq!(stop_msg_filter(ch_b, pb), status::STATUS_NOERROR);
        assert_eq!(st.lock().unwrap().stop_filters.len(), 1); // now released

        // BLOCK_FILTER on ch_a is software-only on shared bus and never blocks ch_b.
        assert_eq!(
            start_msg_filter(ch_a, filter::BLOCK_FILTER, &mask, &[0, 0, 4, 0xE3], &[]).0,
            status::STATUS_NOERROR
        );
        assert_eq!(
            start_msg_filter(
                ch_b,
                filter::FLOW_CONTROL_FILTER,
                &mask,
                &[0, 0, 4, 0xE3],
                &[0, 0, 5, 0x63],
            )
            .0,
            status::STATUS_NOERROR
        );

        // Per-logical LOOPBACK isolation: ch_b enables LOOPBACK=1, ch_a keeps 0.
        assert_eq!(
            ioctl_set_config(ch_b, &[(config::LOOPBACK, 1)]),
            status::STATUS_NOERROR
        );
        let mut lb_a = [(config::LOOPBACK, 99)];
        let mut lb_b = [(config::LOOPBACK, 99)];
        assert_eq!(ioctl_get_config(ch_a, &mut lb_a), status::STATUS_NOERROR);
        assert_eq!(ioctl_get_config(ch_b, &mut lb_b), status::STATUS_NOERROR);
        assert_eq!(lb_a[0].1, 0);
        assert_eq!(lb_b[0].1, 1);

        let mut tx = [Msg::new(protocol::ISO15765, vec![0, 0, 4, 0xE3, 0x3E, 0x00])];
        assert_eq!(write_msgs(ch_b, &mut tx, Duration::from_millis(50)), (status::STATUS_NOERROR, 1));
        let (rc, rx_b) = read_msgs(ch_b, 1, Duration::from_millis(20));
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_ne!(rx_b[0].rx_status & rx_status::TX_MSG_TYPE, 0);
        // ch_a must NOT see the TX echo.
        assert_eq!(read_msgs(ch_a, 1, Duration::from_millis(5)).0, status::ERR_TIMEOUT);

        // Start 1 periodic on ch_a + 1 periodic on ch_b -> disconnecting ch_b keeps ch_a's alive!
        let tp_a = Msg::new(protocol::ISO15765, vec![0, 0, 7, 0xE0, 0x3E, 0x00]);
        let tp_b = Msg::new(protocol::ISO15765, vec![0, 0, 5, 0x63, 0x3E, 0x00]);
        let (rc, _p_a) = start_periodic(ch_a, &tp_a, 500);
        assert_eq!(rc, status::STATUS_NOERROR);
        let (rc, _p_b) = start_periodic(ch_b, &tp_b, 500);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(st.lock().unwrap().hw_periodics_active.len(), 2);

        assert_eq!(disconnect(ch_b), status::STATUS_NOERROR);
        assert_eq!(st.lock().unwrap().hw_periodics_active.len(), 1); // ch_a periodic preserved!

        // Overflow past AP2500's 5-entry MCU periodic cap: #2..#5 go to HW, #6..#10 overflow to host!
        for _ in 1..MAX_ENGINE_PERIODIC_MSGS {
            let (rc, _pid) = start_periodic(ch_a, &tp_a, 1000);
            assert_eq!(rc, status::STATUS_NOERROR);
        }
        assert_eq!(st.lock().unwrap().hw_periodics_active.len(), 5);
        // #11 exceeds engine's 10-periodic limit.
        assert_eq!(start_periodic(ch_a, &tp_a, 1000).0, status::ERR_EXCEEDED_LIMIT);

        assert_eq!(disconnect(ch_a), status::STATUS_NOERROR);
        assert!(st.lock().unwrap().hw_periodics_active.is_empty());
        term();
    }

    #[test]
    fn same_bus_channel_limit_and_profile_protocol_info_caps() {
        let _g = test_lock();
        term();
        // Simulate TopScan's 32 FC / 20 PASS / 20 BLOCK caps (F-069).
        let (spy, _st) = SpyBackend::new(10, 32, 20);
        install_backend(Box::new(spy));
        assert_eq!(open(None), status::STATUS_NOERROR);

        let mut dparams = [
            (j2534_spec::device_info::ISO15765_MAX_CHANNELS, 0, 0),
            (j2534_spec::device_info::CAN_MAX_CHANNELS, 0, 0),
            (j2534_spec::device_info::ISO9141_MAX_CHANNELS, 0, 0),
        ];
        assert_eq!(ioctl_get_device_info(DEVICE_ID, &mut dparams), status::STATUS_NOERROR);
        assert_eq!(dparams[0].1, SAME_BUS_MAX_LOGICAL_CHANNELS);
        assert_eq!(dparams[1].1, SAME_BUS_MAX_LOGICAL_CHANNELS);
        assert_eq!(dparams[2].1, 1);

        let mut pparams = [
            (j2534_spec::protocol_info::MAX_FLOW_CONTROL_FILTERS, 0, 0),
            (j2534_spec::protocol_info::MAX_PASS_FILTERS, 0, 0),
            (j2534_spec::protocol_info::MAX_BLOCK_FILTERS, 0, 0),
            (j2534_spec::protocol_info::MAX_PERIODIC_MSGS, 0, 0),
        ];
        assert_eq!(
            ioctl_get_protocol_info_by_id(DEVICE_ID, protocol::ISO15765, &mut pparams),
            status::STATUS_NOERROR
        );
        assert_eq!(pparams[0].1, 32);
        assert_eq!(pparams[1].1, 20);
        assert_eq!(pparams[2].1, 20);
        assert_eq!(pparams[3].1, 10);

        let mut opened = Vec::new();
        for _ in 0..SAME_BUS_MAX_LOGICAL_CHANNELS {
            let (rc, cid) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
            assert_eq!(rc, status::STATUS_NOERROR);
            opened.push(cid);
        }
        assert_eq!(debug_channel_count(), SAME_BUS_MAX_LOGICAL_CHANNELS as usize);
        assert_eq!(debug_physical_channel_count(), 1);
        assert_eq!(
            connect(DEVICE_ID, protocol::ISO15765, 0, 500_000).0,
            status::ERR_EXCEEDED_LIMIT
        );

        for cid in opened {
            assert_eq!(disconnect(cid), status::STATUS_NOERROR);
        }
        assert_eq!(debug_physical_channel_count(), 0);
        term();
    }

    #[test]
    fn topscan_dual_can_plus_kline_concurrency_and_multiplexing() {
        let _g = test_lock();
        term();
        // TopScan V1.63 silicon profile: 2 CAN controllers (CAN0=0x060E, CAN1=muxed),
        // 3 total MCU channel slots (FINDINGS F-069).
        let (spy, st) = SpyBackend::with_can_controllers(10, 32, 20, 2, Some(0x060E));
        install_backend(Box::new(spy));
        assert_eq!(open(None), status::STATUS_NOERROR);

        // Bus 1: CAN0 (0x060E @ 500k HS-CAN) with 2 multiplexed logical channels.
        let (rc, can0_a) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        let (rc, can0_b) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(debug_physical_channel_count(), 1);

        // Bus 2: CAN1 (0x030B @ 83.3k Body-CAN) simultaneously with CAN0, also
        // multiplexing 2 logical channels on CAN1!
        let (rc, can1_a) = connect(DEVICE_ID, protocol::ISO15765_PS, 0, 83_333);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(
            ioctl_set_config(can1_a, &[(config::J1962_PINS, 0x030B)]),
            status::STATUS_NOERROR
        );
        let (rc, can1_b) = connect(DEVICE_ID, protocol::ISO15765_PS, 0, 83_333);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(
            ioctl_set_config(can1_b, &[(config::J1962_PINS, 0x030B)]),
            status::STATUS_NOERROR
        );
        assert_eq!(debug_channel_count(), 4);
        assert_eq!(debug_physical_channel_count(), 2);

        // Bus 3: K-Line (0x070F @ 10.4k) simultaneously in MCU slot 3/3!
        let (rc, kline) = connect(DEVICE_ID, protocol::ISO9141, 0, 10_400);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(debug_channel_count(), 5);
        assert_eq!(debug_physical_channel_count(), 3);
        assert_eq!(st.lock().unwrap().start_channels, 3);

        // Re-muxing K-Line onto Pin 6 (owned by CAN0 0x060E) fails closed!
        assert_eq!(
            ioctl_set_config(kline, &[(config::J1962_PINS, 0x0600)]),
            status::ERR_CHANNEL_IN_USE
        );

        // 4th distinct physical bus exceeds max_hw_channels=3 -> ERR_CHANNEL_IN_USE.
        assert_eq!(
            connect(DEVICE_ID, protocol::SW_ISO15765_PS, 0, 33_333).0,
            status::ERR_CHANNEL_IN_USE
        );

        // Release K-Line (slot 3 free): a 2nd muxed CAN bus (0x0109) still fails
        // closed because CAN1 is already owned by 0x030B!
        assert_eq!(disconnect(kline), status::STATUS_NOERROR);
        assert_eq!(debug_physical_channel_count(), 2);
        let (rc, bad_can2) = connect(DEVICE_ID, protocol::ISO15765_PS, 0, 125_000);
        assert_eq!(rc, status::ERR_CHANNEL_IN_USE);
        assert_eq!(bad_can2, 0);

        // Independent SW-CAN transceiver on disjoint Pin 1 (0x0100) DOES fit slot 3!
        let (rc, sw) = connect(DEVICE_ID, protocol::SW_ISO15765_PS, 0, 33_333);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(
            ioctl_set_config(sw, &[(config::J1962_PINS, 0x0100)]),
            status::STATUS_NOERROR
        );
        assert_eq!(debug_physical_channel_count(), 3);

        for cid in [sw, can1_b, can1_a, can0_b, can0_a] {
            assert_eq!(disconnect(cid), status::STATUS_NOERROR);
        }
        assert_eq!(debug_channel_count(), 0);
        assert_eq!(debug_physical_channel_count(), 0);
        term();
    }

    #[test]
    fn single_can_controller_blocks_dual_can_but_allows_can_plus_kline_and_swcan() {
        let _g = test_lock();
        term();
        // AP200/AP2500 silicon profile: 1 CAN controller (CAN1), 3 MCU slots (F-069).
        let (spy, _st) = SpyBackend::with_can_controllers(5, 16, 10, 1, None);
        install_backend(Box::new(spy));
        assert_eq!(open(None), status::STATUS_NOERROR);

        let (rc, can0) = connect(DEVICE_ID, protocol::ISO15765, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);

        // 2nd CAN bus at different baud fails closed immediately on 1-CAN silicon.
        assert_eq!(
            connect(DEVICE_ID, protocol::ISO15765_PS, 0, 83_333).0,
            status::ERR_CHANNEL_IN_USE
        );
        // 2nd CAN bus at same baud on different pins fails closed at SET_CONFIG.
        let (rc, can_other_pins) = connect(DEVICE_ID, protocol::ISO15765_PS, 0, 500_000);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(
            ioctl_set_config(can_other_pins, &[(config::J1962_PINS, 0x030B)]),
            status::ERR_CHANNEL_IN_USE
        );
        assert_eq!(disconnect(can_other_pins), status::STATUS_NOERROR);

        // Distinct hardware transceivers with disjoint pins coexist: CAN + K-Line + SW-CAN.
        let (rc, kline) = connect(DEVICE_ID, protocol::ISO9141, 0, 10_400);
        assert_eq!(rc, status::STATUS_NOERROR);
        let (rc, sw) = connect(DEVICE_ID, protocol::SW_ISO15765_PS, 0, 33_333);
        assert_eq!(rc, status::STATUS_NOERROR);
        assert_eq!(
            ioctl_set_config(sw, &[(config::J1962_PINS, 0x0100)]),
            status::STATUS_NOERROR
        );
        assert_eq!(debug_physical_channel_count(), 3);

        for cid in [sw, kline, can0] {
            assert_eq!(disconnect(cid), status::STATUS_NOERROR);
        }
        assert_eq!(debug_physical_channel_count(), 0);
        term();
    }
}
