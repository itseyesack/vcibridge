//! Native macOS Bluetooth RFCOMM (SPP) transport via raw Objective-C runtime
//! FFI to the IOBluetooth framework.
//!
//! macOS binds a paired SPP device to a `/dev/cu.*` TTY, but for the Topdon
//! TopScan that TTY is a phantom: it opens cleanly yet no data ever flows.
//! The working path (verified against the vendor's own behaviour) is a direct
//! IOBluetooth RFCOMM channel 1. This module speaks the ObjC runtime directly
//! (`objc_msgSend`, `objc_allocateClassPair`, ...) so no external crates or
//! helper processes are needed.
//!
//! IOBluetooth delivers delegate callbacks on the run loop of the thread that
//! opened the channel, so the whole lifecycle lives on the reader thread,
//! spinning `CFRunLoopRunInMode` in small increments.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::os::raw::c_char;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use super::{BackendError, BackendResult, Decoder, Frame, WireSpec};

static INITIAL_BLUETOOTHD_PID: OnceLock<Option<u32>> = OnceLock::new();

/// Query the current `bluetoothd` PID on macOS.
fn current_bluetoothd_pid() -> Option<u32> {
    let out = std::process::Command::new("/usr/bin/pgrep")
        .args(["-x", "bluetoothd"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
}

/// Record the `bluetoothd` PID at process startup so later RFCOMM failures can
/// detect when `bluetoothd` restarted underneath a long-running daemon.
pub fn init_bluetoothd_baseline() {
    let _ = INITIAL_BLUETOOTHD_PID.get_or_init(current_bluetoothd_pid);
}

/// True if `bluetoothd` has restarted since `init_bluetoothd_baseline()` (or the
/// first RFCOMM open) ran. When true, macOS `IOBluetooth` holds stale XPC state
/// in this process and only a fresh process can reconnect.
pub fn bluetoothd_restarted() -> bool {
    let initial = *INITIAL_BLUETOOTHD_PID.get_or_init(current_bluetoothd_pid);
    match (initial, current_bluetoothd_pid()) {
        (Some(old), Some(now)) => old != now,
        _ => false,
    }
}

const SPP_CHANNEL: u16 = 1;
// No keepalive here: the transport only moves bytes. The device closes an
// idle RFCOMM channel after ~20 s, so the owner of the link keeps it warm
// with READ_VBATT through its request path (`LiveLink::keepalive_if_idle` in
// the backend, the idle keepalive thread in the manager), serialized with
// every other request. A transport-level keepalive bypassed that and once
// landed in the middle of the ~6.3 s five-baud init, losing its reply.
/// RFCOMM writes are chunked; the vendor bridge used 512-byte pieces.
const WRITE_CHUNK: usize = 512;

// ---------------------------------------------------------------------------
// ObjC runtime bindings
// ---------------------------------------------------------------------------

#[allow(non_snake_case)]
extern "C" {
    fn objc_getClass(name: *const c_char) -> *mut c_void;
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    fn objc_msgSend();
    fn objc_allocateClassPair(
        superclass: *mut c_void,
        name: *const c_char,
        extraBytes: usize,
    ) -> *mut c_void;
    fn objc_registerClassPair(cls: *mut c_void);
    fn class_addMethod(
        cls: *mut c_void,
        sel: *mut c_void,
        imp: *mut c_void,
        types: *const c_char,
    ) -> bool;
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, returnAfterSourceHandled: i8) -> i32;
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopTimerCreate(
        allocator: *const c_void,
        fireDate: f64,
        interval: f64,
        flags: u32,
        order: i32,
        callback: extern "C" fn(*mut c_void, *mut c_void),
    ) -> *mut c_void;
    fn CFRunLoopAddTimer(rl: *mut c_void, timer: *mut c_void, mode: *const c_void);
    fn CFAbsoluteTimeGetCurrent() -> f64;
}

type Msg0<R> = unsafe extern "C" fn(*mut c_void, *mut c_void) -> R;
type Msg1<A, R> = unsafe extern "C" fn(*mut c_void, *mut c_void, A) -> R;
type Msg2<A, B, R> = unsafe extern "C" fn(*mut c_void, *mut c_void, A, B) -> R;
type Msg3<A, B, C, R> = unsafe extern "C" fn(*mut c_void, *mut c_void, A, B, C) -> R;

unsafe fn msg0<R>(recv: *mut c_void, sel: &Sel) -> R {
    let f: Msg0<R> = std::mem::transmute(objc_msgSend as *const ());
    f(recv, sel.sel)
}

unsafe fn msg1<A, R>(recv: *mut c_void, sel: &Sel, a: A) -> R {
    let f: Msg1<A, R> = std::mem::transmute(objc_msgSend as *const ());
    f(recv, sel.sel, a)
}

unsafe fn msg2<A, B, R>(recv: *mut c_void, sel: &Sel, a: A, b: B) -> R {
    let f: Msg2<A, B, R> = std::mem::transmute(objc_msgSend as *const ());
    f(recv, sel.sel, a, b)
}

unsafe fn msg3<A, B, C, R>(recv: *mut c_void, sel: &Sel, a: A, b: B, c: C) -> R {
    let f: Msg3<A, B, C, R> = std::mem::transmute(objc_msgSend as *const ());
    f(recv, sel.sel, a, b, c)
}

/// A cached selector. SEL pointers are immutable runtime singletons.
struct Sel {
    sel: *mut c_void,
}
unsafe impl Send for Sel {}
unsafe impl Sync for Sel {}

macro_rules! cached_sel {
    ($name:ident, $s:expr) => {
        fn $name() -> &'static Sel {
            static CELL: OnceLock<Sel> = OnceLock::new();
            CELL.get_or_init(|| Sel {
                sel: unsafe { sel_registerName(concat!($s, "\0").as_ptr() as *const c_char) },
            })
        }
    };
}

cached_sel!(sel_alloc, "alloc");
cached_sel!(sel_init, "init");
cached_sel!(sel_retain, "retain");
cached_sel!(sel_string_with_utf8, "stringWithUTF8String:");
cached_sel!(sel_utf8_string, "UTF8String");
cached_sel!(sel_device_with_address, "deviceWithAddressString:");
cached_sel!(sel_paired_devices, "pairedDevices");
cached_sel!(sel_count, "count");
cached_sel!(sel_object_at, "objectAtIndex:");
cached_sel!(sel_name, "name");
cached_sel!(sel_address_string, "addressString");
cached_sel!(sel_is_connected, "isConnected");
cached_sel!(sel_class_of_device, "classOfDevice");
cached_sel!(sel_perform_sdp, "performSDPQuery:");
cached_sel!(
    sel_open_rfcomm,
    "openRFCOMMChannelSync:withChannelID:delegate:"
);
cached_sel!(sel_write_sync, "writeSync:length:");
cached_sel!(sel_close_channel, "closeChannel");
cached_sel!(sel_close_connection, "closeConnection");
cached_sel!(sel_rfcomm_data, "rfcommChannelData:data:length:");
cached_sel!(sel_rfcomm_closed, "rfcommChannelClosed:");

// ---------------------------------------------------------------------------
// Delegate callbacks -> static RX sink
// ---------------------------------------------------------------------------

/// Bytes delivered by `rfcommChannelData:data:length:` land here; the reader
/// thread drains them into the frame decoder. One adapter per process, so a
/// single static sink is enough.
static RX_SINK: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// Set by `rfcommChannelClosed:` so the reader loop can exit.
static CHANNEL_CLOSED: AtomicBool = AtomicBool::new(false);

unsafe extern "C" fn imp_rfcomm_data(
    _self: *mut c_void,
    _cmd: *mut c_void,
    _channel: *mut c_void,
    data: *const u8,
    length: u16,
) {
    if data.is_null() || length == 0 {
        return;
    }
    let slice = std::slice::from_raw_parts(data, length as usize);
    if std::env::var("VCIBRIDGE_RFCOMM_TRACE").is_ok() {
        eprintln!("[rfcomm] delegate rx {length} bytes");
        crate::trace::log(format_args!("rfcomm rx {length}: {:02X?}", slice));
    }
    if let Ok(mut q) = RX_SINK.lock() {
        q.extend_from_slice(slice);
    }
}

unsafe extern "C" fn imp_rfcomm_closed(
    _self: *mut c_void,
    _cmd: *mut c_void,
    _channel: *mut c_void,
) {
    CHANNEL_CLOSED.store(true, Ordering::SeqCst);
}

/// Register the delegate class once. Instances carry no state; callbacks route
/// through the static sink above.
struct ClassPtr(*mut c_void);
unsafe impl Send for ClassPtr {}
unsafe impl Sync for ClassPtr {}

fn delegate_class() -> *mut c_void {
    static CLASS: OnceLock<ClassPtr> = OnceLock::new();
    CLASS.get_or_init(|| unsafe {
        let nsobject = objc_getClass(b"NSObject\0".as_ptr() as *const c_char);
        let cls = objc_allocateClassPair(
            nsobject,
            b"VciRfcommDelegate\0".as_ptr() as *const c_char,
            0,
        );
        if cls.is_null() {
            return ClassPtr(std::ptr::null_mut());
        }
        // v@:*^vS: void (id self, SEL _cmd, id channel, void* data, ushort len)
        let ok1 = class_addMethod(
            cls,
            sel_rfcomm_data().sel,
            imp_rfcomm_data as *mut c_void,
            b"v@:*^vS\0".as_ptr() as *const c_char,
        );
        // v@:: void (id self, SEL _cmd, id channel)
        let ok2 = class_addMethod(
            cls,
            sel_rfcomm_closed().sel,
            imp_rfcomm_closed as *mut c_void,
            b"v@:\0".as_ptr() as *const c_char,
        );
        if !ok1 || !ok2 {
            return ClassPtr(std::ptr::null_mut());
        }
        objc_registerClassPair(cls);
        ClassPtr(cls)
    }).0
}

// ---------------------------------------------------------------------------
// Helpers over the FFI
// ---------------------------------------------------------------------------

unsafe fn nsstring_from(s: &str) -> *mut c_void {
    let nsstring_cls = objc_getClass(b"NSString\0".as_ptr() as *const c_char);
    let c = std::ffi::CString::new(s).unwrap_or_default();
    msg1(nsstring_cls, sel_string_with_utf8(), c.as_ptr())
}

unsafe fn rust_string_from_ns(ns: *mut c_void) -> Option<String> {
    if ns.is_null() {
        return None;
    }
    let p: *const c_char = msg0(ns, sel_utf8_string());
    if p.is_null() {
        return None;
    }
    Some(unsafe { std::ffi::CStr::from_ptr(p) }.to_string_lossy().into_owned())
}

extern "C" fn keepalive_timer_cb(_timer: *mut c_void, _info: *mut c_void) {}

/// Attach a repeating no-op timer to the current thread's run loop. A run
/// loop with no sources/timers makes `CFRunLoopRunInMode` return
/// `kCFRunLoopRunFinished` instantly; with this attached it actually blocks
/// and IOBluetooth's dispatched events get serviced on this thread.
unsafe fn attach_runloop_heartbeat() {
    let rl = CFRunLoopGetCurrent();
    let t = CFRunLoopTimerCreate(
        std::ptr::null(),
        CFAbsoluteTimeGetCurrent() + 0.2,
        0.2,
        0,
        0,
        keepalive_timer_cb,
    );
    if !t.is_null() {
        CFRunLoopAddTimer(rl, t, kCFRunLoopDefaultMode);
        // Leaked intentionally: lives for the lifetime of the thread.
    }
}

/// Run the current thread's run loop for `seconds` of *wall-clock* time.
/// On a thread with no run-loop sources attached, `CFRunLoopRunInMode`
/// returns `kCFRunLoopRunFinished` immediately instead of waiting, so we
/// loop against a real deadline and sleep out any shortfall. Without this
/// the connect waits used to complete in microseconds (see
/// project/FINDINGS.md F-011).
fn spin(seconds: f64) {
    let deadline = Instant::now() + Duration::from_secs_f64(seconds);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let before = Instant::now();
        let res = unsafe {
            CFRunLoopRunInMode(
                kCFRunLoopDefaultMode,
                remaining.as_secs_f64(),
                1, /* returnAfterSourceHandled */
            )
        };
        if res == 1 /* kCFRunLoopRunFinished */ {
            // No sources on this run loop: the call returned at once. Sleep
            // out the rest of the slice so callers still get real delays.
            let spent = before.elapsed().min(remaining);
            std::thread::sleep(remaining - spent);
        }
    }
}

/// Pump the **main** thread's run loop until `stop` is cleared. IOBluetooth
/// delivers RFCOMM delegate callbacks on the main dispatch queue, so a
/// process using the native transport must keep its main thread pumping
/// (verified pattern: project/FINDINGS.md F-011 and the standalone
/// ObjC probes — RX only arrives while the main queue is serviced). Call
/// this from the process's main thread for the lifetime of the link; the
/// transport itself runs on a reader thread.
pub fn pump_main_runloop(stop: &AtomicBool) {
    unsafe { attach_runloop_heartbeat() };
    while !stop.load(Ordering::SeqCst) {
        unsafe {
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.05, 1);
        }
    }
}

/// Find the adapter among macOS's paired Bluetooth devices by name hint, or
/// by explicit MAC address. Returns a retained `IOBluetoothDevice`.
unsafe fn find_device(mac: Option<&str>, hints: &[&str]) -> Option<*mut c_void> {
    let device_cls = objc_getClass(b"IOBluetoothDevice\0".as_ptr() as *const c_char);
    if device_cls.is_null() {
        return None;
    }
    if let Some(mac) = mac {
        let normalized = mac.replace('-', ":");
        let ns = nsstring_from(&normalized);
        let dev: *mut c_void = msg1(device_cls, sel_device_with_address(), ns);
        if !dev.is_null() {
            let dev: *mut c_void = msg0(dev, sel_retain());
            return Some(dev);
        }
        return None;
    }
    let devices: *mut c_void = msg0(device_cls, sel_paired_devices());
    if devices.is_null() {
        return None;
    }
    let n: usize = msg0(devices, sel_count());
    for i in 0..n {
        let dev: *mut c_void = msg1(devices, sel_object_at(), i);
        let name_ns: *mut c_void = msg0(dev, sel_name());
        if let Some(name) = rust_string_from_ns(name_ns) {
            let lower = name.to_lowercase();
            if super::bt_name_matches(&lower, hints) {
                let dev: *mut c_void = msg0(dev, sel_retain());
                return Some(dev);
            }
        }
    }
    None
}

/// Enumerate macOS's paired Bluetooth devices as `(mac, name)` pairs, e.g.
/// `("02:00:00:00:00:02", "JV11000000000001")`. Used by the connection
/// manager to build its adapter inventory without shelling out.
pub fn paired_devices() -> Vec<(String, String)> {
    let pool = unsafe { objc_autoreleasePoolPush() };
    let out = unsafe {
        let mut out = Vec::new();
        let device_cls = objc_getClass(b"IOBluetoothDevice\0".as_ptr() as *const c_char);
        if device_cls.is_null() {
            return out;
        }
        let devices: *mut c_void = msg0(device_cls, sel_paired_devices());
        if devices.is_null() {
            return out;
        }
        let n: usize = msg0(devices, sel_count());
        for i in 0..n {
            let dev: *mut c_void = msg1(devices, sel_object_at(), i);
            let name = rust_string_from_ns(msg0(dev, sel_name())).unwrap_or_default();
            let addr = match rust_string_from_ns(msg0(dev, sel_address_string())) {
                Some(a) => a,
                None => continue,
            };
            out.push((addr, name));
        }
        out
    };
    unsafe { objc_autoreleasePoolPop(pool) };
    out
}

/// Discover the adapter's MAC address from paired devices (no channel
/// opened). Returns e.g. `"02:00:00:00:00:02"`.
pub fn discover(hints: &[&str]) -> Option<String> {
    let pool = unsafe { objc_autoreleasePoolPush() };
    let result = unsafe {
        let dev = find_device(None, hints)?;
        let addr_ns: *mut c_void = msg0(dev, sel_address_string());
        rust_string_from_ns(addr_ns)
    };
    unsafe { objc_autoreleasePoolPop(pool) };
    result
}

// ---------------------------------------------------------------------------
// Public link type
// ---------------------------------------------------------------------------

/// An open RFCOMM link, shaped like the TCP/serial transports: writes go
/// through `tx`; decoded frames arrive in `rx`. The reader thread owns the
/// ObjC objects; dropping this stops the thread, which closes the channel
/// and the baseband connection.
pub struct RfcommLink {
    pub tx: std::sync::mpsc::SyncSender<Vec<u8>>,
    stop: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<()>>,
    pub rx: Arc<Mutex<VecDeque<Frame>>>,
}

impl Drop for RfcommLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

impl RfcommLink {
    /// True once the RFCOMM reader thread has exited (channel closed or write failed).
    pub fn is_closed(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
            || self.reader.as_ref().is_some_and(|h| h.is_finished())
    }

    /// Consumes the link, handing its parts to a `LiveLink` (which takes
    /// over stopping and joining the reader thread).
    pub(crate) fn into_parts(
        self,
    ) -> (
        std::sync::mpsc::SyncSender<Vec<u8>>,
        Arc<AtomicBool>,
        thread::JoinHandle<()>,
        Arc<Mutex<VecDeque<Frame>>>,
    ) {
        let mut this = std::mem::ManuallyDrop::new(self);
        unsafe {
            (
                std::ptr::read(&this.tx),
                Arc::clone(&this.stop),
                this.reader.take().unwrap(),
                Arc::clone(&this.rx),
            )
        }
    }
}

/// Open the RFCOMM link. `mac` selects the device explicitly; otherwise
/// paired devices are scanned for `hints`. `tty` (if present) is the phantom
/// `/dev/cu.*` port that macOS created for the SPP binding — opening it is
/// what brings the baseband link up, mirroring the vendor app's behaviour.
pub fn open(
    mac: Option<String>,
    tty: Option<std::path::PathBuf>,
    hints: &[&str],
    spec: WireSpec,
) -> BackendResult<RfcommLink> {
    init_bluetoothd_baseline();
    let rx: Arc<Mutex<VecDeque<Frame>>> = Arc::new(Mutex::new(VecDeque::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, write_rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(32);
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let hints: Vec<String> = hints.iter().map(|s| s.to_string()).collect();
    let frames = rx.clone();
    let stop2 = stop.clone();
    let reader = thread::spawn(move || {
        let pool = unsafe { objc_autoreleasePoolPush() };
        reader_main(mac, tty, &hints, spec, frames, write_rx, &stop2, ready_tx);
        unsafe { objc_autoreleasePoolPop(pool) };
    });
    match ready_rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Ok(())) => Ok(RfcommLink {
            tx,
            stop,
            reader: Some(reader),
            rx,
        }),
        Ok(Err(msg)) => {
            let _ = reader.join();
            Err(BackendError::Failed(msg))
        }
        Err(RecvTimeoutError::Timeout) => Err(BackendError::Failed(
            "RFCOMM open timed out after 15 s waiting for macOS Bluetooth".into(),
        )),
        Err(RecvTimeoutError::Disconnected) => {
            let _ = reader.join();
            Err(BackendError::Failed(
                "RFCOMM reader thread exited before opening".into(),
            ))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn reader_main(
    mac: Option<String>,
    tty: Option<std::path::PathBuf>,
    hints: &[String],
    spec: WireSpec,
    frames: Arc<Mutex<VecDeque<Frame>>>,
    write_rx: std::sync::mpsc::Receiver<Vec<u8>>,
    stop: &AtomicBool,
    ready_tx: std::sync::mpsc::Sender<Result<(), String>>,
) {
    unsafe {
        // Give this thread's run loop a source so CFRunLoopRunInMode blocks
        // and IOBluetooth events are delivered here (see spin()).
        attach_runloop_heartbeat();
        let hint_refs: Vec<&str> = hints.iter().map(|s| s.as_str()).collect();
        let device = match find_device(mac.as_deref(), &hint_refs) {
            Some(d) => d,
            None => {
                let target = mac.as_deref().unwrap_or("paired adapter");
                let _ = ready_tx.send(Err(format!(
                    "no matching paired Bluetooth device for {target} (pair the adapter first)"
                )));
                return;
            }
        };

        let trace = std::env::var("VCIBRIDGE_RFCOMM_TRACE").is_ok();
        let say = |m: String| {
            if trace {
                eprintln!("[rfcomm] {m}");
            }
        };

        // The phantom TTY open raises the baseband link; keep it held for the
        // whole session (the vendor app does the same).
        let _tty_port = match tty.as_ref() {
            Some(p) => match serial2::SerialPort::open(p, 115200) {
                Ok(port) => {
                    say(format!("tty {} open", p.display()));
                    Some(port)
                }
                Err(e) => {
                    say(format!("tty {} open failed: {e}", p.display()));
                    None
                }
            },
            None => {
                say("no tty path".into());
                None
            }
        };
        // Raise the baseband link. We deliberately avoid -[IOBluetoothDevice
        // openConnection] here: it blocks this thread until its completion
        // callback fires, and that callback is delivered on the *main*
        // thread's run loop, which is blocked waiting for us -> deadlock.
        // performSDPQuery: is fully async and triggers a page + SDP lookup,
        // which brings the ACL up ~350ms later; poll isConnected with the
        // wall-clock spin() below (project/FINDINGS.md F-011).
        spin(0.2);
        say(format!(
            "isConnected before SDP: {}",
            msg0::<i8>(device, sel_is_connected()) != 0
        ));
        let sdp_status: i32 = msg1(device, sel_perform_sdp(), std::ptr::null_mut::<c_void>());
        if sdp_status != 0 {
            say(format!("performSDPQuery returned IOReturn {sdp_status:#010x}"));
        }
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            if msg0::<i8>(device, sel_is_connected()) != 0 {
                break;
            }
            spin(0.1);
        }
        if msg0::<i8>(device, sel_is_connected()) == 0 {
            let class_of: i32 = msg0(device, sel_class_of_device());
            say(format!("classOfDevice=0x{class_of:x}, sdp_status={sdp_status:#010x}"));
            let msg = if bluetoothd_restarted() {
                "macOS Bluetooth daemon (bluetoothd) restarted — restart the manager to reconnect"
                    .to_string()
            } else {
                format!(
                    "SDP/baseband connect failed (adapter may be off, out of range, or busy; sdp={sdp_status:#x}, cod=0x{class_of:x})"
                )
            };
            let _ = ready_tx.send(Err(msg));
            return;
        }
        say("baseband link up".into());
        // Let the SDP lookup complete so the SPP channel record is cached.
        spin(0.5);

        let cls = delegate_class();
        if cls.is_null() {
            let _ = ready_tx.send(Err("delegate class registration failed".into()));
            return;
        }
        let delegate: *mut c_void = msg0(cls, sel_alloc());
        let delegate: *mut c_void = msg0(delegate, sel_init());

        CHANNEL_CLOSED.store(false, Ordering::SeqCst);
        if let Ok(mut q) = RX_SINK.lock() {
            q.clear();
        }
        let mut channel: *mut c_void = std::ptr::null_mut();
        let status: i32 = msg3(
            device,
            sel_open_rfcomm(),
            &mut channel as *mut *mut c_void,
            SPP_CHANNEL,
            delegate,
        );
        if status != 0 || channel.is_null() {
            say(format!("openRFCOMMChannelSync -> 0x{status:x}, channel null={}", channel.is_null()));
            let _ = ready_tx.send(Err(format!(
                "RFCOMM channel open failed: IOReturn {status:#010x}"
            )));
            return;
        }
        say("rfcomm channel 1 open".into());
        // The channel comes back autoreleased into this thread's pool, but
        // IOBluetooth delivers its callbacks on the main queue, possibly
        // after this thread has closed the link and exited. Keep it alive
        // (deliberately never released, a few bytes per connection) so a
        // long-running process like the manager can close links safely.
        let _: *mut c_void = msg0(channel, sel_retain());

        let _ = ready_tx.send(Ok(()));

        let mut dec = Decoder::new(spec);
        let mut scratch: Vec<u8> = Vec::new();

        while !stop.load(Ordering::SeqCst) && !CHANNEL_CLOSED.load(Ordering::SeqCst) {
            spin(0.002);

            // TX: application frames, chunked like the vendor bridge.
            while let Ok(frame) = write_rx.try_recv() {
                let mut off = 0usize;
                while off < frame.len() {
                    let n = (frame.len() - off).min(WRITE_CHUNK);
                    // writeSync:length: takes NSUInteger for length.
                    let r: i32 = msg2(channel, sel_write_sync(), frame.as_ptr().add(off), n);
                    if r != 0 {
                        say(format!("writeSync:length: failed: IOReturn {r:#010x}"));
                        crate::trace::log(format_args!(
                            "[rfcomm] writeSync:length: failed: IOReturn {r:#010x}"
                        ));
                        stop.store(true, Ordering::SeqCst);
                        break;
                    }
                    off += n;
                }
            }

            // RX: drain delegate deliveries into the frame decoder.
            let mut got = false;
            if let Ok(mut q) = RX_SINK.lock() {
                if !q.is_empty() {
                    std::mem::swap(&mut scratch, &mut *q);
                    got = true;
                }
            }
            if got {
                let decoded = dec.push(&scratch);
                scratch.clear();
                if !decoded.is_empty() {
                    if let Ok(mut q) = frames.lock() {
                        q.extend(decoded);
                    }
                }
            }
        }

        let _: () = msg0(channel, sel_close_channel());
        let _: () = msg0(device, sel_close_connection());
    }
}
