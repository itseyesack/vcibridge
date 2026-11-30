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

use crate::backend::{BackendChannel, BackendError, Msg, VciBackend};
use j2534_spec::{config, connect_flags, filter, ioctl, protocol, status, voltage};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Per-device last-error string (returned by the DrewTech `PassThruGetLastError`).
pub static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

pub fn set_last_error(msg: impl Into<String>) {
    if let Ok(mut s) = LAST_ERROR.lock() {
        *s = msg.into();
    }
}

/// One registered message filter on a channel.
#[derive(Clone, Debug)]
struct Filter {
    kind: u32,
    /// ExtraDataIndex of the filter (FlowControlFilterID / DataFilterID).
    id: u32,
    /// Hardware filter ID returned by the VCI backend, if any.
    hw_id: Option<u32>,
    /// Raw filter bytes as supplied (leading bytes are the CAN id).
    code: Vec<u8>,
    mask: Vec<u8>,
    /// Flow-control filter only: the response (FC) id.
    #[allow(dead_code)] // consumed by the real backend's FC emission path
    resp: Vec<u8>,
}

#[allow(dead_code)] // msg/interval kept for StopPeriodicMsg semantics
struct Periodic {
    msg: Msg,
    channel: BackendChannel,
    hw_id: Option<u32>,
    interval: Duration,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

struct Channel {
    protocol_id: u32,
    #[allow(dead_code)] // connect flags are owned by the backend; kept for reference
    flags: u32,
    backend: BackendChannel,
    filters: Vec<Filter>,
    /// Config params stored engine-side (timing params the backend doesn't own).
    params: HashMap<u32, u32>,
}

/// The (single) device.
pub struct Device {
    backend: Box<dyn VciBackend + Send>,
    open: bool,
    channels: HashMap<u32, Channel>,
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
}

static SLOT: OnceLock<Slot> = OnceLock::new();

fn slot() -> &'static Slot {
    SLOT.get_or_init(|| Slot {
        device: Mutex::new(None),
        opens: AtomicU32::new(0),
    })
}

/// Install the backend implementation. Called from `PassThruOpen` the first
/// time; tests call it directly.
pub fn install_backend(backend: Box<dyn VciBackend + Send>) {
    let s = slot();
    let mut g = s.device.lock().unwrap();
    *g = Some(Device::new(backend));
}

/// Remove the installed backend, closing it first. Android detaches the
/// adapter this way when its Bluetooth link goes away.
pub fn uninstall_backend() {
    term();
    *lock_device() = None;
}

fn r2s(r: Result<(), BackendError>) -> i32 {
    match r { Ok(()) => status::STATUS_NOERROR, Err(e) => e.to_status() }
}

fn lock_device() -> MutexGuard<'static, Option<Device>> {
    slot().device.lock().unwrap()
}

/// The single VCI this driver exposes; J2534 conventionally numbers it 1.
pub const DEVICE_ID: u32 = 1;

/// Access the open device, mapping absence onto ERR_INVALID_DEVICE_ID.
macro_rules! device {
    ($g:expr) => {
        device!($g => status::ERR_INVALID_DEVICE_ID)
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

pub fn open(_device_name: Option<&str>) -> i32 {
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
                crate::backend::ap200::Ap200Backend::default(),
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
    s.opens.fetch_add(1, Ordering::SeqCst);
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
    }
    status::STATUS_NOERROR
}

/// Final cleanup: `PassThruTerm` closes everything regardless of refcount.
pub fn term() -> i32 {
    let s = slot();
    s.opens.store(0, Ordering::SeqCst);
    let mut g = lock_device();
    if let Some(d) = g.as_mut() {
        d.teardown_all();
    }
    status::STATUS_NOERROR
}

impl Device {
    fn teardown_all(&mut self) {
        self.stop_all_periodics();
        let ids: Vec<u32> = self.channels.keys().copied().collect();
        for id in ids {
            if let Some(ch) = self.channels.remove(&id) {
                let _ = self.backend.stop_channel(ch.backend);
            }
        }
        self.backend.close();
        self.open = false;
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

pub fn read_version(
    device_id: u32,
    api: &mut [u8],
    fw: &mut [u8],
) -> i32 {
    if device_id != DEVICE_ID || slot().opens.load(Ordering::SeqCst) == 0 {
        return status::ERR_INVALID_DEVICE_ID;
    }
    // API version "04.04" per J2534-1:2016 + the P1-P4/04.04 errata.
    copy_cstr(api, b"04.04\0");
    let fwv = version_source();
    let mut out = Vec::with_capacity(fwv.len() + 1);
    out.extend_from_slice(fwv.as_bytes());
    out.push(0);
    copy_cstr(fw, &out);
    status::STATUS_NOERROR
}

fn version_source() -> String {
    let g = lock_device();
    match g.as_ref() {
        Some(d) if d.open => d.backend.info().firmware_version.clone(),
        _ => "N/A".into(),
    }
}

fn copy_cstr(dst: &mut [u8], src: &[u8]) {
    let n = dst.len().min(src.len());
    dst[..n].copy_from_slice(&src[..n]);
    if dst.len() > n {
        dst[n] = 0;
    }
}

// ---------------------------------------------------------------------------
// Channels
// ---------------------------------------------------------------------------

pub fn connect(device_id: u32, protocol_id: u32, flags: u32, baud: u32) -> (i32, u32) {
    if device_id != DEVICE_ID {
        return (status::ERR_INVALID_DEVICE_ID, 0);
    }
    let mut g = lock_device();
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, Default::default()));
    // Overlapped is not a connectable protocol for a single-link VCI.
    if protocol_id == protocol::PROTOCOL_OVERLAPPED {
        return (status::ERR_INVALID_PROTOCOL_ID, 0);
    }
    let supported = d.backend.info().protocols.iter().any(|p| *p == protocol_id);
    if !supported {
        return (status::ERR_INVALID_PROTOCOL_ID, 0);
    }
    // Sanity-check the baud against the protocol family.
    if !baud_ok(protocol_id, baud) {
        return (status::ERR_INVALID_BAUDRATE, 0);
    }
    match d.backend.start_channel(protocol_id, flags, baud) {
        Ok(bch) => {
            let id = d.next_channel;
            d.next_channel += 1;
            d.channels.insert(
                id,
                Channel {
                    protocol_id,
                    flags,
                    backend: bch,
                    filters: Vec::new(),
                    params: default_params(protocol_id, baud),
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
            // 0 means "device default"; otherwise a plausible CAN arb rate.
            baud == 0
                || matches!(
                    baud,
                    10_000 | 10_400 | 20_000 | 33_300 | 33_330 | 33_333 | 47_690 | 50_000
                        | 62_500 | 83_330 | 83_333 | 95_238 | 100_000 | 125_000 | 150_000
                        | 200_000 | 250_000 | 500_000 | 800_000 | 1_000_000
                )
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
    let default_pins = match base_protocol(p) {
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
    };
    m.insert(config::J1962_PINS, default_pins);
    m
}

pub fn disconnect(channel_id: u32) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    // Stop any periodic messages bound to this channel first.
    let doomed: Vec<u32> = d
        .periodics
        .iter()
        .filter(|(_, p)| {
            d.channels
                .get(&channel_id)
                .map(|c| c.backend == p.channel)
                .unwrap_or(false)
        })
        .map(|(k, _)| *k)
        .collect();
    for k in doomed {
        if let Some(p) = d.periodics.remove(&k) {
            p.stop.store(true, Ordering::SeqCst);
            if let Some(h) = p.handle {
                let _ = h.join();
            }
        }
    }
    match d.channels.remove(&channel_id) {
        Some(ch) => r2s(d.backend.stop_channel(ch.backend)),
        None => status::ERR_INVALID_CHANNEL_ID,
    }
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
    let mut g = lock_device();
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, Default::default()));
    let ch = match d.channels.get_mut(&channel_id) {
        Some(c) => c,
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
    // Uniqueness: same type + same code/mask may not be registered twice.
    if ch.filters.iter().any(|f| {
        f.kind == filter_type && f.code == code && f.mask == mask
    }) {
        return (status::ERR_NOT_UNIQUE, 0);
    }
    let bch = ch.backend;
    let hw_id = match d
        .backend
        .start_msg_filter(bch, filter_type, mask, code, extra)
    {
        Ok(id) => id,
        Err(e) => return (e.to_status(), 0),
    };
    let id = d.next_filter_id;
    d.next_filter_id += 1;
    let ch = d.channels.get_mut(&channel_id).unwrap();
    ch.filters.push(Filter {
        kind: filter_type,
        id,
        hw_id,
        code: code.to_vec(),
        mask: mask.to_vec(),
        resp: extra.to_vec(),
    });
    (status::STATUS_NOERROR, id)
}

/// Remove a previously started message filter.
pub fn stop_msg_filter(channel_id: u32, filter_id: u32) -> i32 {
    let mut g = lock_device();
    let d = device!(g => status::ERR_INVALID_DEVICE_ID);
    let (bch, hw_id) = match d.channels.get_mut(&channel_id) {
        Some(ch) => {
            let Some(pos) = ch.filters.iter().position(|f| f.id == filter_id) else {
                return status::ERR_INVALID_FILTER_ID;
            };
            let removed = ch.filters.remove(pos);
            (ch.backend, removed.hw_id)
        }
        None => return status::ERR_INVALID_CHANNEL_ID,
    };
    if let Some(hid) = hw_id {
        let _ = d.backend.stop_msg_filter(bch, hid);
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
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, Default::default()));
    let ch = match d.channels.get(&channel_id) {
        Some(c) => c,
        None => return (status::ERR_INVALID_CHANNEL_ID, 0),
    };
    for m in msgs.iter() {
        if base_protocol(m.protocol_id) != base_protocol(ch.protocol_id) {
            return (status::ERR_MSG_PROTOCOL_ID, 0);
        }
    }
    let bch = ch.backend;
    match d.backend.transmit(bch, msgs, timeout) {
        Ok(n) => (status::STATUS_NOERROR, n),
        Err(BackendError::Timeout) => (status::ERR_TIMEOUT, 0),
        Err(e) => (e.to_status(), 0),
    }
}

pub fn read_msgs(channel_id: u32, want: usize, timeout: Duration) -> (i32, Vec<Msg>) {
    let mut g = lock_device();
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, Default::default()));
    let bch = match d.channels.get(&channel_id) {
        Some(c) => c.backend,
        None => return (status::ERR_INVALID_CHANNEL_ID, Vec::new()),
    };
    // Backends that stamp at arrival (the AP200's background reader) give a
    // truer time than stamping here, after the app got around to reading.
    let stamp_here = !d.backend.info().stamps_rx_time;
    let want = want.max(1);
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    // Always give the backend at least one chance, even with a zero timeout:
    // DAS polls ReadMsgs with t=0 and expects queued replies (e.g. the 50 92
    // TesterPresent answer sitting in the adapter buffer) to come back out.
    let mut first = true;
    loop {
        let budget = deadline.saturating_duration_since(Instant::now());
        if budget.is_zero() && out.is_empty() && !first {
            return (status::ERR_TIMEOUT, out);
        }
        first = false;
        let pull = want - out.len();
        match d.backend.receive(bch, pull, budget.max(Duration::from_millis(1))) {
            Ok(mut got) => {
                let ch = d.channels.get(&channel_id).unwrap();
                for mut m in got.drain(..) {
                    if stamp_here {
                        m.timestamp = crate::backend::rx_timestamp_us();
                    }
                    if passes_filters(ch, &m) {
                        out.push(m);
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
    for (p, v) in params.iter_mut() {
        let be = ch.backend;
        match d.backend.get_config(be, *p) {
            Ok(Some(val)) => *v = val,
            Ok(None) => {
                match ch.params.get(p) {
                    Some(val) => *v = *val,
                    None => return status::ERR_INVALID_IOCTL_VALUE,
                }
            }
            Err(e) => return e.to_status(),
        }
    }
    status::STATUS_NOERROR
}

pub fn ioctl_set_config(channel_id: u32, params: &[(u32, u32)]) -> i32 {
    let mut g = lock_device();
    let d = device!(g);
    let bch = match d.channels.get(&channel_id) {
        Some(c) => c.backend,
        None => return status::ERR_INVALID_CHANNEL_ID,
    };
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
    for (p, v) in pin_first {
        match d.backend.set_config(bch, p, v) {
            Ok(()) | Err(BackendError::NotSupported(_)) => {}
            Err(e) => return e.to_status(),
        }
        if let Some(ch) = d.channels.get_mut(&channel_id) {
            ch.params.insert(p, v);
            match p {
                config::FD_CAN_DATA_PHASE_RATE => {
                    ch.params.insert(config::CAN_FD_DATA_PHASE_RATE, v);
                }
                config::CAN_FD_DATA_PHASE_RATE => {
                    ch.params.insert(config::FD_CAN_DATA_PHASE_RATE, v);
                }
                config::FD_ISO15765_TX_DATA_LENGTH => {
                    ch.params.insert(config::CAN_FD_TC_DATA_LENGTH, v);
                }
                config::CAN_FD_TC_DATA_LENGTH => {
                    ch.params.insert(config::FD_ISO15765_TX_DATA_LENGTH, v);
                }
                config::HS_CAN_TERMINATION => {
                    ch.params.insert(config::CAN_FD_TERMINATION, v);
                }
                config::CAN_FD_TERMINATION => {
                    ch.params.insert(config::HS_CAN_TERMINATION, v);
                }
                _ => {}
            }
        }
    }
    status::STATUS_NOERROR
}

pub fn ioctl_read_vbatt() -> (i32, u32) {
    let mut g = lock_device();
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, Default::default()));
    match d.backend.read_vbatt_mv() {
        Ok(mv) => (status::STATUS_NOERROR, mv),
        Err(e) => (e.to_status(), 0),
    }
}

pub fn ioctl_read_prog_voltage() -> (i32, u32) {
    let mut g = lock_device();
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, Default::default()));
    match d.backend.read_prog_voltage_mv() {
        Ok(mv) => (status::STATUS_NOERROR, mv),
        Err(e) => (e.to_status(), 0),
    }
}

pub fn ioctl_five_baud_init(channel_id: u32, address_byte: u8, timeout: Duration) -> (i32, [u8; 2]) {
    let mut g = lock_device();
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, [0u8; 2]));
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
    let be = ch.backend;
    match d.backend.five_baud_init(be, address_byte, timeout) {
        Ok(r) => (status::STATUS_NOERROR, r),
        Err(e) => (e.to_status(), [0; 2]),
    }
}

pub fn ioctl_fast_init(channel_id: u32, request: &Msg, timeout: Duration) -> (i32, Msg) {
    let mut g = lock_device();
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, Msg::new(0, Vec::new())));
    let ch = match d.channels.get(&channel_id) {
        Some(c) => c,
        None => return (status::ERR_INVALID_CHANNEL_ID, Msg::new(0, Vec::new())),
    };
    let be = ch.backend;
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
            let ch = match d.channels.get(&channel_id) {
                Some(c) => c,
                None => return status::ERR_INVALID_CHANNEL_ID,
            };
            let be = ch.backend;
            r2s(d.backend.clear_tx(be))
        }
        ioctl::CLEAR_RX_BUFFER => {
            let ch = match d.channels.get(&channel_id) {
                Some(c) => c,
                None => return status::ERR_INVALID_CHANNEL_ID,
            };
            let be = ch.backend;
            r2s(d.backend.clear_rx(be))
        }
        ioctl::CLEAR_PERIODIC_MSGS => {
            if let Some(ch) = d.channels.get(&channel_id) {
                let be = ch.backend;
                let _ = d.backend.clear_periodic_msgs(be);
            }
            let doomed: Vec<u32> = d.periodics.keys().copied().collect();
            for k in doomed {
                if let Some(p) = d.periodics.remove(&k) {
                    p.stop.store(true, Ordering::SeqCst);
                    if let Some(h) = p.handle {
                        let _ = h.join();
                    }
                }
            }
            status::STATUS_NOERROR
        }
        ioctl::CLEAR_MSG_FILTERS => {
            let bch = match d.channels.get_mut(&channel_id) {
                Some(c) => {
                    c.filters.clear();
                    c.backend
                }
                None => return status::ERR_INVALID_CHANNEL_ID,
            };
            let _ = d.backend.clear_msg_filters(bch);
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
    let ch = match d.channels.get(&channel_id) {
        Some(c) => c,
        None => return status::ERR_INVALID_CHANNEL_ID,
    };
    if !matches!(
        ch.protocol_id,
        protocol::SW_CAN_PS | protocol::SW_ISO15765_PS
    ) {
        return status::ERR_INVALID_IOCTL_ID;
    }
    let bch = ch.backend;
    r2s(d.backend.sw_can_mode(bch, high_speed))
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

pub fn set_programming_voltage(pin: u32, mv: u32) -> i32 {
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
    let d = device!(g => (status::ERR_INVALID_DEVICE_ID, Default::default()));
    let (bch, ch_proto) = match d.channels.get(&channel_id) {
        Some(c) => (c.backend, c.protocol_id),
        None => return (status::ERR_INVALID_CHANNEL_ID, 0),
    };
    if base_protocol(msg.protocol_id) != base_protocol(ch_proto) {
        return (status::ERR_MSG_PROTOCOL_ID, 0);
    }
    if interval_ms == 0 {
        return (status::ERR_INVALID_TIME_INTERVAL, 0);
    }
    let hw_id = match d.backend.start_periodic_msg(bch, msg, interval_ms) {
        Ok(hid) => hid,
        Err(e) => return (e.to_status(), 0),
    };
    let id = d.next_periodic;
    d.next_periodic += 1;
    if let Some(hid) = hw_id {
        d.periodics.insert(
            id,
            Periodic {
                msg: msg.clone(),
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
    channel: BackendChannel,
    msg: Msg,
    interval: Duration,
) {
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let msg_for_thread = msg.clone();
    let handle = thread::spawn(move || {
        // Each tick re-locks the global device. If the device is gone we stop.
        while !stop2.load(Ordering::SeqCst) {
            thread::sleep(interval);
            if stop2.load(Ordering::SeqCst) {
                break;
            }
            let mut g = lock_device();
            if let Some(dev) = g.as_mut() {
                if dev.open {
                    let _ = dev
                        .backend
                        .transmit(channel, std::slice::from_ref(&msg_for_thread), Duration::from_millis(50));
                }
            }
        }
    });
    d.periodics.insert(
        id,
        Periodic {
            msg,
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
    let ids: Vec<u32> = d.channels.keys().copied().collect();
    for id in ids {
        if let Some(ch) = d.channels.remove(&id) {
            let _ = d.backend.stop_channel(ch.backend);
        }
    }
    status::STATUS_NOERROR
}

/// Exposed for tests: number of live channels.
pub fn debug_channel_count() -> usize {
    lock_device().as_ref().map(|d| d.channels.len()).unwrap_or(0)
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
