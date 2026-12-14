#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]
//! vcibridge-manager: Persistent Bluetooth SPP Connection Manager, Pin-Mux Controller,
//! and Web GUI for the Autel MaxiSys AP200 J2534 Pass-Through Driver.
//!
//! Architecture:
//! * Holds the AP200 Bluetooth SPP link (`/dev/rfcomm0`, `COMx`, `RFCOMM://` on Windows)
//!   open continuously with a background `READ_VBATT` keepalive so the AP200 never drops
//!   its non-persistent SSP (`UNAUTH_COMB`) link key between ECU modules in DAS/Xentry.
//! * Exposes a fast localhost J2534 RPC bridge on `127.0.0.1:25340` (`DEFAULT_DAEMON_ADDR`)
//!   that `J2534RpcBackend` automatically connects to in `<1 ms`.
//! * Supports live **Electronic Pin Multiplexer Override (`J1962_PINS = 0x8001`)** so legacy
//!   J2534-1 tools can talk to Mercedes Sprinter / W211 K-line modules on Pins 1, 3, 7, 8,
//!   9, 11, 12, 13 or CAN on Pins 6 & 14.
//! * Serves a zero-dependency interactive Web GUI + JSON API on `http://127.0.0.1:25341`.

use vcibridge::backend::j2534_rpc::{
    self, cmd, decode_wire_msg, encode_rpc, encode_wire_msg, kind, Decoder, DeviceProfile, Frame,
    WireSpec, DEFAULT_DAEMON_ADDR, DEVICE_CHANNEL, AP200_PROFILE,
};
#[cfg(target_os = "macos")]
use vcibridge::backend::j2534_rpc::rfcomm;
use vcibridge::backend::Msg;
#[path = "../manager_settings.rs"]
mod settings;

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const DEFAULT_HTTP_ADDR: &str = "127.0.0.1:25341";
/// Optional hint for which Bluetooth device to attach. Empty (the default)
/// means "discover by name" — the manager looks for a paired or advertised
/// device named `AP-*` / `*autel*`. Set `VCIBRIDGE_MAC` to pin a specific unit.
const DEFAULT_BT_MAC: &str = "";
#[cfg(target_os = "windows")]
const DEFAULT_SERIAL_PORT: &str = "COM5";
#[cfg(not(target_os = "windows"))]
const DEFAULT_SERIAL_PORT: &str = "";

#[derive(Clone, Debug)]
struct LogEntry {
    id: u64,
    ts_ms: u64,
    dir: &'static str,
    op_name: String,
    channel: String,
    detail: String,
    raw_hex: String,
}

enum LinkMode {
    Disconnected,
    MockBench,
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    Serial {
        port: serial2::SerialPort,
        dec: Decoder,
    },
    /// Native IOBluetooth RFCOMM link (macOS). The link's reader thread
    /// decodes frames into `rx`, so no manager-side decoder is needed.
    #[cfg(target_os = "macos")]
    Rfcomm {
        link: rfcomm::RfcommLink,
    },
    #[cfg(target_os = "windows")]
    WinRfcomm {
        sock: win32_bt::BthSocket,
        dec: Decoder,
    },
}

/// One entry in the manager's adapter inventory. Keyed by Bluetooth MAC (or
/// by serial path for cable-only adapters); persisted across restarts so
/// "last seen" survives.
#[derive(Clone, Debug)]
struct AdapterInfo {
    /// Profile id: "ap200" or "topscan".
    kind: &'static str,
    name: String,
    mac: String,
    port: String,
    fw: String,
    serial: String,
    /// Comma-joined protocol capability names from the device profile.
    caps: String,
    /// Wall-clock ms since epoch of the last time we saw this adapter.
    last_seen_ms: u64,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn adapters_state_path() -> std::path::PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    std::path::Path::new(&home).join(".vcibridge").join("adapters.json")
}

/// Legacy (before settings.json) adapter inventory; read once for migration.
fn load_adapters() -> Vec<AdapterInfo> {
    let Ok(text) = std::fs::read_to_string(adapters_state_path()) else {
        return Vec::new();
    };
    // Minimal JSON parse: the file is manager-written, one object per line-ish.
    let mut out = Vec::new();
    for chunk in text.split("\"kind\":") .skip(1) {
        let rec = |field: &str| -> String {
            let pat = format!("\"{field}\":\"");
            match chunk.find(&pat) {
                Some(i) => {
                    let rest = &chunk[i + pat.len()..];
                    rest.split('"').next().unwrap_or("").to_string()
                }
                None => String::new(),
            }
        };
        let kind = rec("kind");
        let kind: &'static str = j2534_rpc::profile_by_name(&kind).unwrap_or(&AP200_PROFILE).name;
        out.push(AdapterInfo {
            kind,
            name: rec("name"),
            mac: rec("mac"),
            port: rec("port"),
            fw: rec("fw"),
            serial: rec("serial"),
            caps: rec("caps"),
            last_seen_ms: rec("last_seen").parse().unwrap_or(0),
        });
    }
    out
}


/// Kind id -> profile. The only place a kind maps to anything; everything
/// else asks the profile (docs/MANAGER_OPTIONS.md).
fn profile_for(kind: &'static str) -> &'static DeviceProfile {
    j2534_rpc::profile_by_name(kind).unwrap_or(&AP200_PROFILE)
}


fn caps_of(profile: &DeviceProfile) -> String {
    let mut out: Vec<&'static str> = Vec::new();
    for p in profile.protocols {
        let name = proto_name(*p);
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out.join(", ")
}

struct ManagerState {
    spec: WireSpec,
    mode: LinkMode,
    bt_mac: String,
    port_path: String,
    firmware_version: String,
    serial_number: String,
    status_banner: String,
    vbatt_mv: u32,
    active_channel: Option<u32>,
    active_protocol: u32,
    active_flags: u32,
    active_baud: u32,
    active_pins: u32,
    active_channel_pinned: Option<u32>,
    /// If `Some(pins)`, overrides `J1962_PINS (0x8001)` on every channel/config call.
    pin_override: Option<u32>,
    client_connections: u64,
    total_frames: u64,
    next_log_id: u64,
    logs: VecDeque<LogEntry>,
    seq: u32,
    last_activity: Instant,
    consecutive_hw_timeouts: u8,
    /// Profile of the currently attached adapter (drives handshake bytes).
    profile: &'static DeviceProfile,
    /// Kind of the currently attached adapter ("ap200"/"topscan"), empty when none.
    active_kind: &'static str,
    /// Persistent inventory of every VCI adapter this manager has seen.
    adapters: Vec<AdapterInfo>,
    /// Per-user settings (settings.json): global options, last adapter, and
    /// per-adapter options. The adapter inventory above is persisted there.
    settings: settings::Settings,
    /// Active profile catalog (built-in baseline + optional local/remote overlays).
    catalog: vcibridge::profiles::ProfileCatalog,
    /// Non-fatal warnings from loading local profile overlay JSON files.
    catalog_warnings: Vec<String>,
    /// Monotonic link generation incremented on connect/disconnect/drop so
    /// `sync_engine_backend` knows when to reinstall the single engine backend.
    link_gen: u64,
    /// Options currently forced by a command-line flag or env var:
    /// (option key, source). Reported by /api/options.
    overrides: Vec<(&'static str, String)>,
}

impl ManagerState {
    fn new(port_path: String, bt_mac: String, settings: settings::Settings) -> Self {
        let (catalog, catalog_warnings) = match settings::settings_dir() {
            Some(dir) => vcibridge::profiles::ProfileCatalog::load_with_overlays(&dir),
            None => (vcibridge::profiles::ProfileCatalog::builtin(), Vec::new()),
        };
        ManagerState {
            spec: WireSpec::default(),
            mode: LinkMode::Disconnected,
            bt_mac,
            port_path,
            firmware_version: "V2.06".into(),
            serial_number: j2534_rpc::device_serial(),
            status_banner: String::new(),
            vbatt_mv: 0,
            active_channel: None,
            active_protocol: 0,
            active_flags: 0,
            active_baud: 0,
            active_pins: 0x060E,
            active_channel_pinned: None,
            pin_override: None,
            client_connections: 0,
            total_frames: 0,
            next_log_id: 1,
            logs: VecDeque::with_capacity(256),
            seq: 0x0050_0000,
            last_activity: Instant::now(),
            consecutive_hw_timeouts: 0,
            profile: &AP200_PROFILE,
            active_kind: "",
            adapters: settings.adapters.iter().map(info_from_record).collect(),
            settings,
            catalog,
            catalog_warnings,
            link_gen: 0,
            overrides: Vec::new(),
        }
    }

    /// Persist the inventory into settings.json, keeping per-adapter options.
    fn save_settings(&mut self) {
        let old = std::mem::take(&mut self.settings.adapters);
        self.settings.adapters = self
            .adapters
            .iter()
            .map(|a| {
                let prev = old.iter().find(|r| {
                    (!a.mac.is_empty() && settings::mac_norm(&r.mac) == settings::mac_norm(&a.mac))
                        || (a.mac.is_empty() && r.name == a.name)
                });
                record_from_info(a, prev)
            })
            .collect();
        self.settings.save();
    }

    fn mode_name(&self) -> &'static str {
        match self.mode {
            LinkMode::Disconnected => "disconnected",
            LinkMode::MockBench => "mock",
            LinkMode::Serial { .. } => "hardware",
            #[cfg(target_os = "macos")]
            LinkMode::Rfcomm { .. } => "hardware",
            #[cfg(target_os = "windows")]
            LinkMode::WinRfcomm { .. } => "hardware",
        }
    }

    fn push_log(&mut self, dir: &'static str, op_name: String, channel: String, detail: String, raw: &[u8]) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let id = self.next_log_id;
        self.next_log_id += 1;
        let mut raw_hex = String::with_capacity(raw.len().min(48) * 2);
        for b in raw.iter().take(48) {
            raw_hex.push_str(&format!("{b:02X}"));
        }
        if raw.len() > 48 {
            raw_hex.push_str("…");
        }
        if self.logs.len() >= 1000 {
            self.logs.pop_front();
        }
        self.logs.push_back(LogEntry {
            id,
            ts_ms,
            dir,
            op_name,
            channel,
            detail,
            raw_hex,
        });
    }

    fn connect_mock(&mut self) {
        self.mode = LinkMode::MockBench;
        self.link_gen = self.link_gen.wrapping_add(1);
        self.firmware_version = "V2.06".into();
        self.vbatt_mv = 13882;
        self.consecutive_hw_timeouts = 0;
        self.status_banner.clear();
        self.last_activity = Instant::now();
        self.push_log(
            "SYS",
            "MOCK_OPEN".into(),
            "DEVICE".into(),
            "Connected to Bench Simulator (simulated OBD-II / UDS ECU)".into(),
            &[],
        );
    }

    /// Discover any nearby `AP-*` Bluetooth VCI, perform initial SSP pairing,
    /// and resolve its OS serial port (`/dev/cu.AP-...`, `COMx`, or `/dev/rfcomm0`).
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    fn discover_and_pair_bluetooth(&mut self) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            let blueutil = if std::path::Path::new("/opt/homebrew/bin/blueutil").exists() {
                "/opt/homebrew/bin/blueutil"
            } else {
                "blueutil"
            };
            self.push_log(
                "SYS",
                "BT_SCAN".into(),
                "BT".into(),
                "Scanning Bluetooth Classic for supported VCIs (4s)...".into(),
                &[],
            );
            let inq = Command::new(blueutil)
                .args(["--inquiry", "4"])
                .output()
                .map_err(|e| format!("blueutil inquiry failed: {e}"))?;
            let inq_text = String::from_utf8_lossy(&inq.stdout);
            for line in inq_text.lines() {
                // Format: address: aa-bb-cc-dd-ee-ff, ..., name: "AP-XXXXXXXX"
                if let (Some(a_idx), Some(n_idx)) = (line.find("address: "), line.find("name: \"")) {
                    let mac_part = &line[a_idx + 9..];
                    let mac = mac_part.split(',').next().unwrap_or("").trim();
                    let name_part = &line[n_idx + 7..];
                    let dev_name = name_part.split('"').next().unwrap_or("").trim();
                    // Any supported adapter (the profiles' Bluetooth name hints).
                    if let Some(kind) = classify_bt_name(dev_name) {
                        self.active_kind = kind;
                        self.profile = profile_for(kind);
                        self.bt_mac = mac.to_string();
                        self.port_path = format!("/dev/cu.{dev_name}");
                        if let Some(sn) = dev_name.strip_prefix("AP-") {
                            self.serial_number = sn.to_string();
                        }
                        self.push_log(
                            "SYS",
                            "BT_FOUND".into(),
                            "BT".into(),
                            format!("Discovered {dev_name} ({mac}) -> {}", self.port_path),
                            &[],
                        );
                        break;
                    }
                }
            }
            let mac = self.bt_mac.clone();
            // No `--unpair` first: on current macOS it's deferred, completes
            // after the new `--pair`, and wipes it (ISSUES I-014). Pair only if
            // the device isn't paired already.
            if bt_is_paired(blueutil, &mac) {
                self.status_banner = format!("Already paired {} ({mac})", self.serial_number);
                return Ok(());
            }
            let pair_out = Command::new(blueutil)
                .args(["--pair", &mac])
                .output()
                .map_err(|e| format!("blueutil pair failed: {e}"))?;
            if !pair_out.status.success() || !bt_is_paired(blueutil, &mac) {
                let err_msg = format!(
                    "{} ({mac}) not responding to Bluetooth pair — is it powered (OBD pin 16)?", self.profile.label
                );
                self.status_banner = err_msg.clone();
                self.push_log("SYS", "BT_PAIR_ERR".into(), "BT".into(), err_msg.clone(), &[]);
                return Err(err_msg);
            }
            self.status_banner = format!("Paired {} ({mac})", self.serial_number);
            Ok(())
        }

        #[cfg(target_os = "windows")]
        {
            match win32_bt::discover_pair_and_find_com_port(&self.bt_mac) {
                Ok((dev_name, mac_hex, com_port)) => {
                    self.bt_mac = mac_hex.clone();
                    if let Some(sn) = dev_name.strip_prefix("AP-") {
                        self.serial_number = sn.to_string();
                    }
                    if let Some(com) = com_port {
                        self.port_path = com.clone();
                    }
                    let msg = format!(
                        "Paired {dev_name} ({mac_hex}) on {}",
                        self.port_path
                    );
                    self.status_banner = msg.clone();
                    self.push_log("SYS", "BT_PAIR".into(), "BT".into(), msg, &[]);
                    Ok(())
                }
                Err(e) => {
                    self.status_banner = e.clone();
                    self.push_log("SYS", "BT_PAIR_ERR".into(), "BT".into(), e.clone(), &[]);
                    Err(e)
                }
            }
        }

        #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
        {
            let mac = self.bt_mac.replace('-', ":");
            let _ = Command::new("bluetoothctl")
                .args(["--timeout", "4", "scan", "on"])
                .output();
            let _ = Command::new("bluetoothctl").args(["pair", &mac]).output();
            let _ = Command::new("bluetoothctl").args(["trust", &mac]).output();
            let _ = Command::new("rfcomm").args(["bind", "0", &mac, "1"]).output();
            self.port_path = "/dev/rfcomm0".into();
            Ok(())
        }
    }

    /// Upsert an adapter into the inventory (keyed by MAC, else name) and
    /// persist it. Called whenever an adapter is discovered or connected.
    /// Remember the last verified firmware state of an adapter (settings.json).
    fn set_fw_state(&mut self, mac: &str, state: &str) {
        if mac.is_empty() {
            return;
        }
        if let Some(r) = self.settings.adapter_mut(mac) {
            if r.fw_state != state {
                r.fw_state = state.to_string();
                self.settings.save();
            }
        }
    }

    fn record_adapter(&mut self, mut a: AdapterInfo) {
        // Derived from the profile, never trusted from storage.
        a.caps = caps_of(profile_for(a.kind));
        a.last_seen_ms = now_ms();
        if let Some(existing) = self
            .adapters
            .iter_mut()
            .find(|x| (!a.mac.is_empty() && x.mac == a.mac) || x.name == a.name)
        {
            existing.kind = a.kind;
            existing.mac = a.mac;
            existing.port = a.port;
            existing.fw = a.fw;
            existing.serial = a.serial;
            existing.caps = a.caps;
            existing.last_seen_ms = a.last_seen_ms;
        } else {
            self.adapters.push(a);
        }
        self.save_settings();
    }

    /// Refresh the inventory from the OS (fast, paired/cached devices only).
    fn scan_adapters(&mut self) {
        #[cfg(target_os = "macos")]
        let bt = rfcomm::paired_devices();
        #[cfg(target_os = "windows")]
        let bt = win32_bt::paired_devices();
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        let bt: Vec<(String, String)> = Vec::new();
        self.scan_adapters_with_bt(bt);
    }

    /// Merge discovered Bluetooth `(mac, name)` pairs and local serial ports
    /// into the persistent adapter inventory.
    fn scan_adapters_with_bt(&mut self, bt_devices: Vec<(String, String)>) {
        let mut found: Vec<AdapterInfo> = Vec::new();
        for (mac, name) in bt_devices {
            let Some(kind) = classify_bt_name(&name) else {
                continue;
            };
            let known = self.adapters.iter().find(|x| mac_norm(&x.mac) == mac_norm(&mac));
            found.push(AdapterInfo {
                kind,
                name: name.clone(),
                mac: mac.clone(),
                port: known.map(|x| x.port.clone()).unwrap_or_default(),
                fw: known.map(|x| x.fw.clone()).unwrap_or_default(),
                serial: known.map(|x| x.serial.clone()).unwrap_or_default(),
                caps: caps_of(profile_for(kind)),
                last_seen_ms: 0,
            });
        }
        // Serial (cable / SPP tty) presence, both hint sets.
        if let Ok(ports) = serial2::SerialPort::available_ports() {
            for p in ports {
                let pname = p.to_string_lossy().to_string();
                let l = pname.to_lowercase();
                if !l.starts_with("/dev/cu.") && !l.starts_with("com") {
                    continue;
                }
                if l.contains("debug-console") {
                    continue;
                }
                // SPP ttys are named after the device (/dev/cu.<bt name>).
                let Some(kind) = classify_bt_name(port_device_name(&pname)) else {
                    continue;
                };
                if let Some(f) = found.iter_mut().find(|f| f.kind == kind) {
                    if f.port.is_empty() {
                        f.port = pname.clone();
                    }
                    continue;
                }
                if self.adapters.iter().any(|x| {
                    x.kind == kind && !x.mac.is_empty() && pname.contains(&x.name)
                }) {
                    continue;
                }
                found.push(AdapterInfo {
                    kind,
                    name: pname.clone(),
                    mac: String::new(),
                    port: pname.clone(),
                    fw: String::new(),
                    serial: String::new(),
                    caps: caps_of(profile_for(kind)),
                    last_seen_ms: 0,
                });
            }
        }
        if found.is_empty() {
            self.push_log("SYS", "SCAN".into(), "BT".into(), "No VCI adapters found".into(), &[]);
        }
        for a in found {
            self.record_adapter(a);
        }
    }

    /// Connect to a specific adapter from the inventory (by MAC or name).
    /// Routes to the right transport for the adapter kind: TopScan on macOS
    /// uses the native IOBluetooth RFCOMM link; everything else keeps the
    /// existing serial/tty path.
    fn connect_adapter(&mut self, key: &str) -> Result<(), String> {
        let Some(a) = self
            .adapters
            .iter()
            // `90-e2-…` and `90:E2:…` are the same adapter.
            .find(|x| (!x.mac.is_empty() && mac_norm(&x.mac) == mac_norm(key)) || x.name == key)
            .cloned()
        else {
            return Err(format!("unknown adapter '{key}' — scan first"));
        };
        let profile = profile_for(a.kind);
        let prev_profile = std::mem::replace(&mut self.profile, profile);
        let prev_kind = std::mem::replace(&mut self.active_kind, a.kind);
        self.firmware_version = profile.fw_version_hint.to_string();
        let res = (|| {
            // macOS: native RFCOMM for every adapter (shared path; the
            // /dev/cu ttys are phantom or unreliable, FINDINGS F-035/F-042).
            #[cfg(target_os = "macos")]
            if !a.mac.is_empty() {
                self.ensure_paired(&a.mac)?;
                return self.connect_rfcomm(&a);
            }
            #[cfg(target_os = "windows")]
            if !a.mac.is_empty() {
                return self.connect_win_rfcomm(&a);
            }
            // AP200 (and any future serial-first adapter).
            if !a.mac.is_empty() {
                self.bt_mac = a.mac.clone();
            }
            self.port_path = a.port.clone();
            self.connect_serial(!a.mac.is_empty())
        })();
        if res.is_err() {
            self.profile = prev_profile;
            self.active_kind = prev_kind;
        }
        res
    }

    /// macOS native RFCOMM connect, the same for every adapter (AP200 and
    /// TopScan). No tty is opened first (FINDINGS F-042).
    #[cfg(target_os = "macos")]
    fn connect_rfcomm(&mut self, a: &AdapterInfo) -> Result<(), String> {
        self.mode = LinkMode::Disconnected;
        let profile = self.profile;
        // IOBluetooth's deviceWithAddress: wants colon-separated addresses.
        let discovered_mac = if a.mac.is_empty() {
            j2534_rpc::discover_macos_macs_for_profile(profile)
                .into_iter()
                .next()
        } else {
            None
        };
        let mac = if a.mac.is_empty() {
            discovered_mac.as_ref().map(|m| m.replace('-', ":"))
        } else {
            Some(a.mac.replace('-', ":"))
        };
        let link = rfcomm::open(mac, None, profile.bt_hints, self.spec.clone())
            .map_err(|e| {
                let msg = format!("RFCOMM connect failed: {e}");
                self.status_banner = msg.clone();
                self.push_log("SYS", "RFCOMM_ERR".into(), "BT".into(), msg.clone(), &[]);
                msg
            })?;
        self.bt_mac = if a.mac.is_empty() {
            discovered_mac.unwrap_or_default()
        } else {
            a.mac.clone()
        };
        self.port_path = format!("rfcomm://{}", self.bt_mac);
        self.mode = LinkMode::Rfcomm { link };
        self.status_banner.clear();
        self.after_link_open(a, "native RFCOMM")
    }

    /// Shared post-connect step for every adapter and platform: Open (retried
    /// once: the AP200 ignores the first frame after connecting, FINDINGS
    /// F-034), ReadVersion (adapter detection from the version string, the
    /// same rule as the backend, and the TopScan bootloader check), VBATT,
    /// then record and log.
    fn after_link_open(&mut self, a: &AdapterInfo, how: &str) -> Result<(), String> {
        self.link_gen = self.link_gen.wrapping_add(1);
        let handshake = self.profile.open_handshake;
        if self
            .send_internal_rpc(DEVICE_CHANNEL, kind::J2534, cmd::OPEN, &handshake)
            .is_err()
        {
            let _ = self.send_internal_rpc(DEVICE_CHANNEL, kind::J2534, cmd::OPEN, &handshake);
        }
        let mut kind_now = a.kind;
        // Up to 4 attempts, like the backend's open(): the AP200 can ignore
        // frames for a moment right after a (re)connect (FINDINGS F-034).
        let mut ver = self.send_internal_rpc(DEVICE_CHANNEL, kind::J2534, cmd::READ_VERSION, &[]);
        for _ in 0..3 {
            if ver.is_ok() {
                break;
            }
            ver = self.send_internal_rpc(DEVICE_CHANNEL, kind::J2534, cmd::READ_VERSION, &[]);
        }
        match ver {
            Ok(ver_frame) => {
                let nul = ver_frame
                    .payload
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(ver_frame.payload.len());
                let ver_str = String::from_utf8_lossy(&ver_frame.payload[..nul]).into_owned();
                if let Some(p) = j2534_rpc::detect_profile(&ver_str) {
                    if p.name != self.profile.name {
                        kind_now = p.name;
                        self.profile = profile_for(kind_now);
                        self.active_kind = kind_now;
                    }
                }
                if self.profile.firmware_status && ver_frame.kind_or_status == 1 {
                    let mac = self.bt_mac.clone();
                    self.disconnect();
                    self.set_fw_state(&mac, "bootloader");
                    let msg = "adapter is stuck in its bootloader — see docs/TOPSCAN_FIRMWARE_RESTORE.md";
                    self.status_banner = msg.into();
                    self.push_log("SYS", "BOOTLOADER".into(), "DEVICE".into(), msg.into(), &[]);
                    return Err(msg.into());
                }
                if let Some(ver) = ver_str.split_whitespace().last() {
                    self.firmware_version = ver.to_string();
                }
            }
            Err(e) => {
                self.disconnect();
                let msg = format!("adapter connected over {how} but did not answer ReadVersion: {e}");
                self.status_banner = msg.clone();
                self.push_log("SYS", "LINK_ERR".into(), "DEVICE".into(), msg.clone(), &[]);
                return Err(msg);
            }
        }
        if let Ok(vb_frame) =
            self.send_internal_rpc(DEVICE_CHANNEL, kind::IOCTL, cmd::IOCTL_READ_VBATT, &[])
        {
            if vb_frame.payload.len() >= 4 {
                self.vbatt_mv = u32::from_le_bytes(vb_frame.payload[0..4].try_into().unwrap());
            }
        }
        if !a.serial.is_empty() {
            self.serial_number = a.serial.clone();
        }
        self.record_adapter(AdapterInfo {
            kind: kind_now,
            name: a.name.clone(),
            mac: self.bt_mac.clone(),
            port: self.port_path.clone(),
            fw: self.firmware_version.clone(),
            serial: self.serial_number.clone(),
            caps: caps_of(self.profile),
            ..a.clone()
        });
        if self.profile.firmware_status {
            // Got past the bootloader check above: application firmware.
            let mac = self.bt_mac.clone();
            self.set_fw_state(&mac, "application");
        }
        if !self.bt_mac.is_empty() {
            self.settings.last_adapter = Some(self.bt_mac.clone());
            self.settings.save();
        }
        // Pin override: session-only unless remembered for this adapter, and
        // only for adapters with a pin mux (never carried over to another).
        self.pin_override = None;
        if self.profile.pin_mux {
            if let Some(p) = self.settings.adapter(&self.bt_mac).and_then(|r| r.pin_override) {
                self.pin_override = Some(p);
                self.active_pins = p;
                self.push_log(
                    "SYS",
                    "PIN_OVERRIDE".into(),
                    "MUX".into(),
                    format!(
                        "Remembered pin override applied: J1962_PINS 0x{p:04X} ({}). This overrides the application's pin choice.",
                        describe_pins(p)
                    ),
                    &[],
                );
            }
        }
        self.push_log(
            "SYS",
            "LINK_OPEN".into(),
            "DEVICE".into(),
            format!(
                "Connected to {} ({}) over {how} (FW {}, VBATT {:.2}V)",
                a.name,
                self.bt_mac,
                self.firmware_version,
                self.vbatt_mv as f64 / 1000.0
            ),
            &[],
        );
        Ok(())
    }

    /// Windows Winsock RFCOMM connect for any adapter. The AP200 keeps its
    /// clear-stale-pairing retry; the TopScan never gets it (ISSUES I-001).
    #[cfg(target_os = "windows")]
    fn connect_win_rfcomm(&mut self, a: &AdapterInfo) -> Result<(), String> {
        self.mode = LinkMode::Disconnected;
        let p = profile_for(a.kind);
        let res = win32_bt::connect_rfcomm_named(&a.mac, p.bt_hints, p.label, false, false);
        let (sock, dev_name, mac_hex) = res.map_err(|e| {
            self.status_banner = e.clone();
            self.push_log("SYS", "RFCOMM_ERR".into(), "BT".into(), e.clone(), &[]);
            e
        })?;
        self.bt_mac = mac_hex.clone();
        self.port_path = format!("RFCOMM://{mac_hex}:1");
        self.mode = LinkMode::WinRfcomm {
            sock,
            dec: Decoder::new(self.spec.clone()),
        };
        self.status_banner.clear();
        let a = AdapterInfo { name: dev_name, ..a.clone() };
        self.after_link_open(&a, "Winsock RFCOMM")
    }

    fn connect_serial(&mut self, do_bt_pair: bool) -> Result<(), String> {
        if !do_bt_pair && self.mode_name() == "hardware" {
            return Ok(());
        }
        #[cfg(target_os = "windows")]
        {
            // Try each known adapter (or the one VCIBRIDGE_ADAPTER names).
            let mut last_err = None;
            for a in self.adapter_candidates() {
                self.profile = profile_for(a.kind);
                self.active_kind = a.kind;
                match self.connect_win_rfcomm(&a) {
                    Ok(()) => return Ok(()),
                    Err(e) => last_err = Some(e),
                }
            }
            if let Some(e) = last_err {
                if !do_bt_pair {
                    return Err(e);
                }
            }
            self.profile = &AP200_PROFILE;
            self.active_kind = AP200_PROFILE.name;
            self.mode = LinkMode::Disconnected;
            match win32_bt::connect_rfcomm_ap200(&self.bt_mac, do_bt_pair) {
                Ok((sock, dev_name, mac_hex)) => {
                    let kind = classify_bt_name(&dev_name).unwrap_or(AP200_PROFILE.name);
                    let prof = profile_for(kind);
                    self.profile = prof;
                    self.active_kind = prof.name;
                    self.bt_mac = mac_hex.clone();
                    if let Some(sn) = dev_name.strip_prefix("AP-") {
                        self.serial_number = sn.to_string();
                    }
                    self.port_path = format!("RFCOMM://{mac_hex}:1");
                    self.mode = LinkMode::WinRfcomm {
                        sock,
                        dec: Decoder::new(self.spec.clone()),
                    };
                    self.status_banner.clear();
                    // Shared post-connect step (Open retry, ReadVersion with
                    // adapter detection, VBATT, record, log).
                    let a = AdapterInfo {
                        kind: prof.name,
                        name: dev_name,
                        mac: mac_hex,
                        port: self.port_path.clone(),
                        fw: String::new(),
                        serial: self.serial_number.clone(),
                        caps: caps_of(prof),
                        last_seen_ms: 0,
                    };
                    return self.after_link_open(&a, "Winsock RFCOMM");
                }
                Err(e) => {
                    self.status_banner = e.clone();
                    self.push_log("SYS", "RFCOMM_ERR".into(), "BT".into(), e.clone(), &[]);
                    return Err(e);
                }
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
        if do_bt_pair {
            self.discover_and_pair_bluetooth()?;
        }
        // macOS: connect over native RFCOMM rather than the /dev/cu tty
        // (shared with the TopScan; FINDINGS F-035, ISSUES I-016).
        #[cfg(target_os = "macos")]
        {
            if self.bt_mac.is_empty() && !do_bt_pair {
                // Try each known adapter (or the one VCIBRIDGE_ADAPTER names).
                let mut last_err = None;
                for a in self.adapter_candidates() {
                    self.profile = profile_for(a.kind);
                    self.active_kind = a.kind;
                    let r = self.ensure_paired(&a.mac).and_then(|_| self.connect_rfcomm(&a));
                    match r {
                        Ok(()) => return Ok(()),
                        Err(e) => last_err = Some(e),
                    }
                }
                if let Some(e) = last_err {
                    return Err(e);
                }
            }
            if self.bt_mac.is_empty() {
                if let Some(a) = self.preferred_adapter() {
                    self.bt_mac = a.mac.clone();
                }
            }
            if !self.bt_mac.is_empty() {
                let want = mac_norm(&self.bt_mac);
                let a = self
                    .adapters
                    .iter()
                    .find(|x| mac_norm(&x.mac) == want)
                    .cloned()
                    .unwrap_or(AdapterInfo {
                        // Kind from pairing discovery if it ran, else the AP200 serial path.
                        kind: if self.active_kind.is_empty() { AP200_PROFILE.name } else { self.active_kind },
                        name: format!("AP-{}", self.serial_number),
                        mac: self.bt_mac.clone(),
                        port: String::new(),
                        fw: String::new(),
                        serial: self.serial_number.clone(),
                        caps: caps_of(&AP200_PROFILE),
                        last_seen_ms: 0,
                    });
                self.profile = profile_for(a.kind);
                self.active_kind = a.kind;
                return self.connect_rfcomm(&a);
            }
        }
        // No explicit VCIBRIDGE_PORT: auto-discover the SPP tty by name.
        if self.port_path.is_empty() {
            match j2534_rpc::port_path() {
                Some(p) => self.port_path = p.to_string_lossy().into_owned(),
                None => {
                    let msg = "no AP200 serial port found: pair the device, then set \
                               VCIBRIDGE_PORT (e.g. /dev/rfcomm0 or /dev/tty.<name>)"
                        .to_string();
                    self.status_banner = msg.clone();
                    self.push_log("SYS", "OPEN_ERR".into(), "DEVICE".into(), msg.clone(), &[]);
                    return Err(msg);
                }
            }
        }
        let mut port = match serial2::SerialPort::open(&self.port_path, 115200) {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("Cannot open {}: {e}", self.port_path);
                self.status_banner = msg.clone();
                self.push_log("SYS", "OPEN_ERR".into(), "DEVICE".into(), msg.clone(), &[]);
                return Err(msg);
            }
        };
        let _ = port.set_read_timeout(Duration::from_millis(40));
        let _ = port.set_write_timeout(Duration::from_millis(500));
        let pname = self.port_path.clone();
        self.mode = LinkMode::Serial {
            port,
            dec: Decoder::new(self.spec.clone()),
        };
        self.status_banner.clear();
        // Perform initial PassThruOpen + ReadVersion + ReadVbatt handshake
        let handshake = self.profile.open_handshake;
        let _ = self.send_internal_rpc(DEVICE_CHANNEL, kind::J2534, cmd::OPEN, &handshake);
        if let Ok(ver_frame) =
            self.send_internal_rpc(DEVICE_CHANNEL, kind::J2534, cmd::READ_VERSION, &[])
        {
            if ver_frame.payload.len() >= 28 {
                let nul = ver_frame
                    .payload
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(ver_frame.payload.len());
                if let Ok(s) = std::str::from_utf8(&ver_frame.payload[..nul]) {
                    if let Some(ver) = s.split_whitespace().last() {
                        self.firmware_version = ver.to_string();
                    }
                }
            }
        }
        if let Ok(vb_frame) =
            self.send_internal_rpc(DEVICE_CHANNEL, kind::IOCTL, cmd::IOCTL_READ_VBATT, &[])
        {
            if vb_frame.payload.len() >= 4 {
                self.vbatt_mv = u32::from_le_bytes(vb_frame.payload[0..4].try_into().unwrap());
            }
        }
        if self.active_kind.is_empty() {
            self.active_kind = AP200_PROFILE.name;
        }
        self.record_adapter(AdapterInfo {
            kind: self.active_kind,
            name: pname.clone(),
            mac: self.bt_mac.clone(),
            port: pname.clone(),
            fw: self.firmware_version.clone(),
            serial: self.serial_number.clone(),
            caps: caps_of(self.profile),
            last_seen_ms: 0,
        });
        self.push_log(
            "SYS",
            "SERIAL_OPEN".into(),
            "DEVICE".into(),
            format!(
                "Opened {pname} (FW {}, VBATT {:.2}V)",
                self.firmware_version,
                self.vbatt_mv as f64 / 1000.0
            ),
            &[],
        );
        Ok(())
        }
    }

    fn disconnect(&mut self) {
        self.mode = LinkMode::Disconnected;
        self.link_gen = self.link_gen.wrapping_add(1);
        self.active_channel = None;
        self.active_kind = "";
        self.profile = &AP200_PROFILE;
        self.vbatt_mv = 0;
        self.consecutive_hw_timeouts = 0;
        self.push_log(
            "SYS",
            "DISCONNECT".into(),
            "DEVICE".into(),
            "Link closed".into(),
            &[],
        );
    }

    fn drop_lost_link(&mut self, reason: &str) {
        self.mode = LinkMode::Disconnected;
        self.link_gen = self.link_gen.wrapping_add(1);
        self.active_channel = None;
        self.active_kind = "";
        self.profile = &AP200_PROFILE;
        self.vbatt_mv = 0;
        self.consecutive_hw_timeouts = 0;
        let detail = format!("Adapter link lost: {reason}");
        vcibridge::trace::log(format_args!("manager: {detail}"));
        self.push_log("SYS", "LINK_LOST".into(), "DEVICE".into(), detail, &[]);
    }

    fn record_hw_timeout(&mut self, is_keepalive: bool, reason: &str) {
        self.consecutive_hw_timeouts = self.consecutive_hw_timeouts.saturating_add(1);
        let limit = if is_keepalive { 2 } else { 4 };
        if self.consecutive_hw_timeouts >= limit {
            self.drop_lost_link(reason);
        }
    }

    fn send_internal_rpc(
        &mut self,
        channel_id: u32,
        call_kind: u32,
        opcode: u32,
        payload: &[u8],
    ) -> Result<Frame, String> {
        self.send_internal_rpc_logged(channel_id, call_kind, opcode, payload, true)
    }

    /// Like [`send_internal_rpc`] but skips the frame log (used by the VBATT
    /// keepalive so it doesn't flood out real DAS/J2534 traffic).
    fn send_internal_rpc_quiet(
        &mut self,
        channel_id: u32,
        call_kind: u32,
        opcode: u32,
        payload: &[u8],
    ) -> Result<Frame, String> {
        self.send_internal_rpc_logged(channel_id, call_kind, opcode, payload, false)
    }

    fn send_internal_rpc_logged(
        &mut self,
        channel_id: u32,
        call_kind: u32,
        opcode: u32,
        payload: &[u8],
        log_frames: bool,
    ) -> Result<Frame, String> {
        self.seq = self.seq.wrapping_add(1);
        let req_id = self.seq;
        let req = Frame {
            req_id,
            channel_id,
            kind_or_status: call_kind,
            opcode,
            payload: payload.to_vec(),
        };
        self.handle_rpc_frame_inner(&req, log_frames, false)
    }

    /// Set the pin override for this session; with `remember`, also store it
    /// for the connected adapter (applied again on every connect).
    fn apply_pin_override_now(&mut self, pins: Option<u32>, remember: bool) {
        self.pin_override = pins;
        if remember && self.profile.pin_mux {
            let mac = self.bt_mac.clone();
            if let Some(r) = self.settings.adapter_mut(&mac) {
                r.pin_override = pins;
                self.settings.save();
            }
        }
        if let Some(p) = pins {
            self.active_pins = p;
            // In legacy raw-RPC mode (when no unified engine backend is active),
            // forward the pin override straight onto the active channel. When
            // the unified engine backend is active, callers invoke
            // `vcibridge::engine::set_pin_override` after releasing ManagerState
            // so `J2534RpcBackend::set_config` keeps channel state in sync (T-079, I-042).
            if !vcibridge::engine::has_backend() {
                if let Some(ch) = self.active_channel.filter(|_| self.profile.pin_mux) {
                    let target = p & 0xFFFF;
                    if self.profile.remux_reopens_channel {
                        if self.active_channel_pinned != Some(target) {
                            if self.active_channel_pinned.is_some() {
                                let ps_proto = j2534_rpc::wire_protocol_id_ps(self.active_protocol);
                                let mut conn = [0u8; 12];
                                conn[0..4].copy_from_slice(&ps_proto.to_le_bytes());
                                conn[4..8].copy_from_slice(&self.active_flags.to_le_bytes());
                                conn[8..12].copy_from_slice(&self.active_baud.to_le_bytes());
                                let _ = self.send_internal_rpc(ch, kind::J2534, cmd::DISCONNECT, &[]);
                                let _ = self.send_internal_rpc(ch, kind::J2534, cmd::CONNECT, &conn);
                                self.active_protocol = ps_proto;
                                self.active_channel_pinned = None;
                            }
                            let mut cfg = [0u8; 12];
                            cfg[0..4].copy_from_slice(&1u32.to_le_bytes());
                            cfg[4..8].copy_from_slice(&j2534_spec::config::J1962_PINS.to_le_bytes());
                            cfg[8..12].copy_from_slice(&target.to_le_bytes());
                            let _ = self.send_internal_rpc(ch, kind::IOCTL, cmd::IOCTL_SET_CONFIG, &cfg);
                        }
                    } else {
                        let mut cfg = [0u8; 12];
                        cfg[0..4].copy_from_slice(&1u32.to_le_bytes());
                        cfg[4..8].copy_from_slice(&j2534_spec::config::J1962_PINS.to_le_bytes());
                        cfg[8..12].copy_from_slice(&(0xFFFF_0000 | target).to_le_bytes());
                        let _ = self.send_internal_rpc(ch, kind::IOCTL, cmd::IOCTL_SET_CONFIG, &cfg);
                    }
                }
            }
            self.push_log(
                "SYS",
                "PIN_OVERRIDE".into(),
                "MUX".into(),
                format!("Locked J1962_PINS (0x8001) to 0x{p:04X} ({})", describe_pins(p)),
                &[],
            );
        } else {
            self.push_log(
                "SYS",
                "PIN_OVERRIDE".into(),
                "MUX".into(),
                "Pin override set to AUTO (follow J2534 application)".into(),
                &[],
            );
        }
    }

    /// Process one incoming RPC frame from a J2534 client
    /// and return the response frame.
    fn handle_rpc_frame(&mut self, req: &Frame) -> Result<Frame, String> {
        self.handle_rpc_frame_inner(req, true, true)
    }

    fn handle_rpc_frame_inner(
        &mut self,
        req: &Frame,
        log_frames: bool,
        from_client: bool,
    ) -> Result<Frame, String> {
        enum HwErr {
            Lost(String),
            Timeout(&'static str),
        }

        // Firmware update commands never reach an adapter, whoever sends
        // them (FINDINGS F-009, F-048). The client gets no reply.
        if j2534_rpc::is_firmware_command(req.kind_or_status, req.opcode) {
            let msg = format!(
                "refused a firmware command from a client (kind {}, opcode 0x{:X}); this driver never sends them",
                req.kind_or_status, req.opcode
            );
            self.push_log("SYS", "REFUSED".into(), format!("0x{:08X}", req.channel_id), msg.clone(), &[]);
            return Err(msg);
        }

        // If a J2534 client sends PassThruOpen while the manager is Disconnected,
        // automatically establish the Bluetooth RFCOMM link. Non-Open frames (such
        // as background READ_MSGS polls from channels orphaned by a disconnect)
        // fail immediately without triggering reconnect storms or fake TX logs.
        if from_client
            && matches!(self.mode, LinkMode::Disconnected)
            && req.kind_or_status == kind::J2534
            && req.opcode == cmd::OPEN
        {
            let _ = self.connect_serial(false);
        }
        if matches!(self.mode, LinkMode::Disconnected) {
            return Err("VCI is disconnected in Connection Manager".into());
        }

        self.total_frames += 1;
        self.last_activity = Instant::now();

        let mut effective_req = req.clone();
        let mut post_connect_override_pins: Option<u32> = None;

        // Track channel & pin state, and apply pin_override if configured.
        if req.kind_or_status == kind::J2534 && req.opcode == cmd::CONNECT && req.payload.len() >= 12 {
            let mut proto = u32::from_le_bytes(req.payload[0..4].try_into().unwrap());
            let flags = u32::from_le_bytes(req.payload[4..8].try_into().unwrap());
            let baud = u32::from_le_bytes(req.payload[8..12].try_into().unwrap());
            if from_client && self.profile.pin_mux && self.profile.remux_reopens_channel {
                if let Some(ovr) = self.pin_override {
                    proto = j2534_rpc::wire_protocol_id_ps(proto);
                    effective_req.payload[0..4].copy_from_slice(&proto.to_le_bytes());
                    post_connect_override_pins = Some(ovr & 0xFFFF);
                }
            }
            self.active_channel = Some(req.channel_id);
            self.active_protocol = proto;
            self.active_flags = flags;
            self.active_baud = baud;
            self.active_channel_pinned = match proto {
                j2534_spec::protocol::J1850VPW => Some(0x0200),
                j2534_spec::protocol::J1850PWM => Some(0x020A),
                j2534_spec::protocol::ISO9141 | j2534_spec::protocol::ISO14230 => Some(
                    if (flags & j2534_spec::connect_flags::ISO9141_K_LINE_ONLY) != 0 {
                        0x0700
                    } else {
                        0x070F
                    },
                ),
                j2534_spec::protocol::CAN | j2534_spec::protocol::ISO15765 => Some(0x060E),
                _ => None,
            };
            if let Some(ovr) = self.pin_override {
                self.active_pins = ovr;
            } else if let Some(p) = self.active_channel_pinned {
                self.active_pins = p;
            } else if let Some(def_pins) = j2534_rpc::default_j1962_pins(proto) {
                self.active_pins = def_pins;
            }
        } else if req.kind_or_status == kind::J2534 && req.opcode == cmd::DISCONNECT {
            if self.active_channel == Some(req.channel_id) {
                self.active_channel = None;
                self.active_channel_pinned = None;
            }
        } else if req.kind_or_status == kind::IOCTL
            && req.opcode == cmd::IOCTL_SET_CONFIG
            && req.payload.len() >= 12
        {
            let count = u32::from_le_bytes(req.payload[0..4].try_into().unwrap()) as usize;
            let mut modified = req.payload.clone();
            let mut skip_duplicate_remux = count == 1;
            for i in 0..count {
                let off = 4 + i * 8;
                if off + 8 <= modified.len() {
                    let param = u32::from_le_bytes(modified[off..off + 4].try_into().unwrap());
                    let val = u32::from_le_bytes(modified[off + 4..off + 8].try_into().unwrap());
                    if param == j2534_spec::config::J1962_PINS {
                        let actual_pins = self.pin_override.unwrap_or(val & 0xFFFF);
                        self.active_pins = actual_pins;
                        let wire_pins = if self.profile.pin_mux && !self.profile.remux_reopens_channel {
                            // Autel (`0x08024FF4`, FINDINGS F-060): upper word `0xFFFF_0000`
                            // clears previously bound pins in-place.
                            0xFFFF_0000 | (actual_pins & 0xFFFF)
                        } else if self.pin_override.is_some() {
                            actual_pins & 0xFFFF
                        } else if (val & 0xFFFF_0000) == 0xFFFF_0000 {
                            actual_pins & 0xFFFF
                        } else {
                            (val & 0x00FF_0000) | (actual_pins & 0xFFFF)
                        };
                        if self.profile.remux_reopens_channel
                            && self.active_channel == Some(req.channel_id)
                            && self.active_channel_pinned == Some(wire_pins & 0xFFFF)
                            && (wire_pins & 0x00FF_0000) == 0
                        {
                            // Already bound to these exact pins on TopScan (e.g. via
                            // `pin_override` at Connect); avoid duplicate `[dev + 4]`
                            // collision (`0x20`).
                        } else {
                            skip_duplicate_remux = false;
                        }
                        if self.active_channel == Some(req.channel_id) && (wire_pins & 0xFFFF) != 0 {
                            self.active_channel_pinned = Some(wire_pins & 0xFFFF);
                        }
                        modified[off + 4..off + 8].copy_from_slice(&wire_pins.to_le_bytes());
                    } else {
                        skip_duplicate_remux = false;
                    }
                }
            }
            if skip_duplicate_remux && self.profile.remux_reopens_channel {
                return Ok(Frame {
                    req_id: req.req_id,
                    channel_id: req.channel_id,
                    kind_or_status: 0,
                    opcode: 0,
                    payload: Vec::new(),
                });
            }
            effective_req.payload = modified;
        }

        let (op_name, detail) = describe_request(&effective_req);
        let ch_str = if effective_req.channel_id == DEVICE_CHANNEL {
            "DEVICE".to_string()
        } else {
            format!("0x{:08X}", effective_req.channel_id)
        };
        let raw_tx = encode_rpc(
            &self.spec,
            effective_req.req_id,
            effective_req.channel_id,
            effective_req.kind_or_status,
            effective_req.opcode,
            &effective_req.payload,
        );
        if log_frames {
            self.push_log("TX", op_name.clone(), ch_str.clone(), detail, &raw_tx);
        }

        // Dispatch to either Hardware VCI or Mock Bench VCI
        let outcome: Result<Frame, HwErr> = match &mut self.mode {
            LinkMode::Disconnected => unreachable!(),
            LinkMode::MockBench => Ok(simulate_ap200_reply(
                &effective_req,
                &self.firmware_version,
                self.vbatt_mv,
                self.active_protocol,
            )),
            LinkMode::Serial { port, dec, .. } => (|| {
                port.write_all(&raw_tx)
                    .map_err(|e| HwErr::Lost(format!("serial write error: {e}")))?;
                let _ = port.flush();
                let deadline = Instant::now() + hw_reply_timeout(&effective_req);
                let mut chunk = [0u8; 1024];
                loop {
                    match port.read(&mut chunk) {
                        Ok(n) if n > 0 => {
                            let frames = dec.push(&chunk[..n]);
                            if let Some(hit) =
                                frames.into_iter().find(|f| f.req_id == effective_req.req_id)
                            {
                                return Ok(hit);
                            }
                        }
                        Ok(_) => {}
                        Err(ref e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(e) => return Err(HwErr::Lost(format!("serial read error: {e}"))),
                    }
                    if Instant::now() >= deadline {
                        return Err(HwErr::Timeout("serial VCI timeout"));
                    }
                }
            })(),
            #[cfg(target_os = "macos")]
            LinkMode::Rfcomm { link } => (|| {
                if link.is_closed() {
                    return Err(HwErr::Lost("RFCOMM channel closed".into()));
                }
                // One request at a time (state lock): anything still queued
                // is an orphaned late reply. Drop it (ISSUES I-002).
                link.rx.lock().unwrap().clear();
                link.tx
                    .send(raw_tx)
                    .map_err(|_| HwErr::Lost("RFCOMM channel closed".into()))?;
                let deadline = Instant::now() + hw_reply_timeout(&effective_req);
                loop {
                    let hit = {
                        let mut q = link.rx.lock().unwrap();
                        match q.iter().position(|f| f.req_id == effective_req.req_id) {
                            Some(i) => Some(q.remove(i).unwrap()),
                            None => None,
                        }
                    };
                    if let Some(f) = hit {
                        return Ok(f);
                    }
                    if link.is_closed() {
                        return Err(HwErr::Lost("RFCOMM channel closed".into()));
                    }
                    if Instant::now() >= deadline {
                        return Err(HwErr::Timeout("RFCOMM VCI timeout"));
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            })(),
            #[cfg(target_os = "windows")]
            LinkMode::WinRfcomm { sock, dec } => (|| {
                sock.send_all(&raw_tx).map_err(HwErr::Lost)?;
                let deadline = Instant::now() + hw_reply_timeout(&effective_req);
                let mut chunk = [0u8; 1024];
                loop {
                    match sock.recv_chunk(&mut chunk) {
                        Ok(n) if n > 0 => {
                            let frames = dec.push(&chunk[..n]);
                            if let Some(hit) =
                                frames.into_iter().find(|f| f.req_id == effective_req.req_id)
                            {
                                return Ok(hit);
                            }
                        }
                        Ok(_) => {}
                        Err(e) => return Err(HwErr::Lost(e)),
                    }
                    if Instant::now() >= deadline {
                        return Err(HwErr::Timeout("RFCOMM VCI timeout"));
                    }
                }
            })(),
        };

        let reply = match outcome {
            Ok(f) => {
                self.consecutive_hw_timeouts = 0;
                f
            }
            Err(HwErr::Lost(reason)) => {
                self.drop_lost_link(&reason);
                return Err(reason);
            }
            Err(HwErr::Timeout(msg)) => {
                let is_keepalive = !from_client
                    && effective_req.kind_or_status == kind::IOCTL
                    && effective_req.opcode == cmd::IOCTL_READ_VBATT;
                self.record_hw_timeout(is_keepalive, msg);
                return Err(msg.into());
            }
        };

        // Count the whole exchange as activity (like LiveLink), so the idle
        // keepalive measures from the end of a long request, not its start.
        self.last_activity = Instant::now();

        if effective_req.kind_or_status == kind::IOCTL
            && effective_req.opcode == cmd::IOCTL_READ_VBATT
            && reply.payload.len() >= 4
        {
            self.vbatt_mv = u32::from_le_bytes(reply.payload[0..4].try_into().unwrap());
        }

        let raw_rx = encode_rpc(
            &self.spec,
            reply.req_id,
            reply.channel_id,
            reply.kind_or_status,
            reply.opcode,
            &reply.payload,
        );
        let rx_detail = describe_reply(&effective_req, &reply);
        if log_frames {
            self.push_log("RX", op_name, ch_str, rx_detail, &raw_rx);
        }

        if let Some(ovr_pins) = post_connect_override_pins.filter(|_| reply.kind_or_status == 0) {
            let mut cfg = [0u8; 12];
            cfg[0..4].copy_from_slice(&1u32.to_le_bytes());
            cfg[4..8].copy_from_slice(&j2534_spec::config::J1962_PINS.to_le_bytes());
            cfg[8..12].copy_from_slice(&ovr_pins.to_le_bytes());
            let _ = self.send_internal_rpc(req.channel_id, kind::IOCTL, cmd::IOCTL_SET_CONFIG, &cfg);
        }

        Ok(reply)
    }
}

/// Emulate the AP200 firmware on the wire so the full driver + GUI + J2534 apps
/// can be exercised on the bench without the car.
fn simulate_ap200_reply(req: &Frame, fw_ver: &str, vbatt_mv: u32, active_proto: u32) -> Frame {
    let ok_reply = |payload: Vec<u8>| Frame {
        req_id: req.req_id,
        channel_id: req.channel_id,
        kind_or_status: 0,
        opcode: 0,
        payload,
    };

    if req.kind_or_status == kind::J2534 {
        match req.opcode {
            cmd::OPEN => {
                let mut p = b"AUTEL:SAE J2534\0".to_vec();
                p.extend_from_slice(&[0x88, 0x88, 0x77, 0x77]);
                ok_reply(p)
            }
            cmd::READ_VERSION => {
                let mut p = vec![0u8; 80];
                let s = format!("Jun 14 2025 11:13:50  {fw_ver}");
                let bytes = s.as_bytes();
                p[..bytes.len().min(36)].copy_from_slice(&bytes[..bytes.len().min(36)]);
                ok_reply(p)
            }
            cmd::CONNECT | cmd::DISCONNECT | cmd::STOP_MSG_FILTER | cmd::STOP_PERIODIC_MSG => {
                ok_reply(Vec::new())
            }
            cmd::START_PERIODIC_MSG => ok_reply(0x2000_0001u32.to_le_bytes().to_vec()),
            cmd::START_MSG_FILTER => ok_reply(0x1000_0000u32.to_le_bytes().to_vec()),
            cmd::WRITE_MSGS => ok_reply(1u32.to_le_bytes().to_vec()),
            cmd::READ_MSGS => {
                // Return a simulated W211 OM648 / ISO9141 response
                let msg = if active_proto == j2534_spec::protocol::ISO9141_PS {
                    Msg::new(
                        active_proto,
                        vec![0x48, 0x6B, 0x12, 0x41, 0x0C, 0x0A, 0x9C, 0xB8], // 679 RPM
                    )
                } else {
                    Msg::new(
                        active_proto.max(j2534_spec::protocol::ISO15765_PS),
                        vec![
                            0x00, 0x00, 0x07, 0xE8, 0x5A, 0x87, 0x01, 0x03, 0x42, 0x14, 0xFF, 0x04,
                            0x01, 0x05, 0x34, 0x00, 0x30, 0x30, 0x32, 0x34, 0x34, 0x36, 0x31, 0x34,
                            0x34, 0x30,
                        ],
                    )
                };
                let mut p = 1u32.to_le_bytes().to_vec();
                p.extend_from_slice(&encode_wire_msg(&msg));
                ok_reply(p)
            }
            _ => ok_reply(Vec::new()),
        }
    } else {
        match req.opcode {
            cmd::IOCTL_READ_VBATT => ok_reply(vbatt_mv.to_le_bytes().to_vec()),
            cmd::IOCTL_FIVE_BAUD_INIT_AUTEL => {
                ok_reply(vec![0x06, 0x00, 0x00, 0x00, 0x08, 0x08, 0xAC, 0x28, 0, 0, 0, 0])
            }
            cmd::IOCTL_FAST_INIT => {
                let resp = Msg::new(
                    j2534_spec::protocol::ISO14230_PS,
                    vec![0x83, 0xF3, 0x12, 0xC1, 0xEF, 0x8F, 0xC7],
                );
                ok_reply(encode_wire_msg(&resp))
            }
            _ => ok_reply(Vec::new()),
        }
    }
}

fn describe_pins(pins: u32) -> String {
    let hi = (pins >> 8) & 0xFF;
    let lo = pins & 0xFF;
    match pins {
        0x060E => "Pin 6 (CAN-H) + Pin 14 (CAN-L)".into(),
        0x030B => "Pin 3 (MS-CAN-H) + Pin 11 (MS-CAN-L)".into(),
        0x0100 => "Pin 1 (Single-Wire CAN)".into(),
        0x070F => "Pin 7 (K-Line) + Pin 15 (L-Line)".into(),
        0x0700 => "Pin 7 (Engine K-Line)".into(),
        0x0B00 => "Pin 11 (ESP/ABS K-Line)".into(),
        0x0C00 => "Pin 12 (Airbag/SRS K-Line)".into(),
        0x0D00 => "Pin 13 (Shifter/EWM K-Line)".into(),
        _ if lo == 0 => format!("Pin {hi} (Single-Wire)"),
        _ => format!("Pin {hi} + Pin {lo}"),
    }
}

fn proto_name(p: u32) -> &'static str {
    match p {
        // Plain J2534-1 ids and the pin-switched J2534-2 (`_PS`) ids are
        // named separately: the AP200's wire uses `_PS`, the TopScan's plain
        // for default pins and `_PS` for muxed pins.
        0x0001 => "J1850VPW",
        0x8000 => "J1850VPW_PS",
        0x0002 => "J1850PWM",
        0x8001 => "J1850PWM_PS",
        0x0003 => "ISO9141",
        0x8002 => "ISO9141_PS",
        0x0004 => "ISO14230 (KWP2000)",
        0x8003 => "ISO14230_PS (KWP2000)",
        0x0005 => "CAN",
        0x8004 => "CAN_PS",
        0x0006 => "ISO15765 (ISO-TP)",
        0x8005 => "ISO15765_PS (ISO-TP)",
        0x8007 => "SW_ISO15765_PS (Single-Wire ISO-TP)",
        0x8008 => "SW_CAN_PS (Single-Wire CAN)",
        0x800F => "FT_CAN_PS (Fault-Tolerant CAN)",
        0x8010 => "FT_ISO15765_PS (Fault-Tolerant ISO-TP)",
        0x8011 | 0x1000D => "FD_CAN_PS (CAN-FD)",
        0x8012 | 0x1000C => "FD_ISO15765_PS (CAN-FD ISO-TP)",
        _ => "NONE",
    }
}

fn describe_request(f: &Frame) -> (String, String) {
    if f.kind_or_status == kind::J2534 {
        match f.opcode {
            cmd::OPEN => ("PassThruOpen".into(), "Handshake: J2534-1:MAXI FLASH".into()),
            cmd::CLOSE => ("PassThruClose".into(), String::new()),
            cmd::CONNECT if f.payload.len() >= 12 => {
                let p = u32::from_le_bytes(f.payload[0..4].try_into().unwrap());
                let fl = u32::from_le_bytes(f.payload[4..8].try_into().unwrap());
                let baud = u32::from_le_bytes(f.payload[8..12].try_into().unwrap());
                (
                    "PassThruConnect".into(),
                    format!("proto={} (0x{p:04X}) flags=0x{fl:04X} baud={baud}", proto_name(p)),
                )
            }
            cmd::DISCONNECT => ("PassThruDisconnect".into(), String::new()),
            cmd::READ_MSGS if f.payload.len() >= 8 => {
                let n = u32::from_le_bytes(f.payload[0..4].try_into().unwrap());
                let to = u32::from_le_bytes(f.payload[4..8].try_into().unwrap());
                ("PassThruReadMsgs".into(), format!("want={n} timeout={to}ms"))
            }
            cmd::WRITE_MSGS if f.payload.len() >= 8 => {
                if let Some((m, _)) = decode_wire_msg(&f.payload[8..]) {
                    (
                        "PassThruWriteMsgs".into(),
                        format!("len={} data={:02X?}", m.data.len(), m.data),
                    )
                } else {
                    ("PassThruWriteMsgs".into(), format!("{}B", f.payload.len()))
                }
            }
            cmd::START_PERIODIC_MSG if f.payload.len() >= 4 => {
                let iv = u32::from_le_bytes(f.payload[0..4].try_into().unwrap());
                if let Some((m, _)) = decode_wire_msg(&f.payload[4..]) {
                    (
                        "PassThruStartPeriodicMsg".into(),
                        format!("every {iv}ms data={:02X?}", m.data),
                    )
                } else {
                    ("PassThruStartPeriodicMsg".into(), format!("every {iv}ms"))
                }
            }
            cmd::STOP_PERIODIC_MSG => ("PassThruStopPeriodicMsg".into(), String::new()),
            cmd::START_MSG_FILTER if f.payload.len() >= 4 => {
                let ft = u32::from_le_bytes(f.payload[0..4].try_into().unwrap());
                let ft_name = match ft {
                    1 => "PASS_FILTER",
                    2 => "BLOCK_FILTER",
                    3 => "FLOW_CONTROL_FILTER",
                    _ => "FILTER",
                };
                ("PassThruStartMsgFilter".into(), ft_name.into())
            }
            cmd::STOP_MSG_FILTER => ("PassThruStopMsgFilter".into(), String::new()),
            cmd::READ_VERSION => ("PassThruReadVersion".into(), String::new()),
            other => (format!("J2534_OP_0x{other:02X}"), format!("{}B", f.payload.len())),
        }
    } else {
        match f.opcode {
            cmd::IOCTL_SET_CONFIG if f.payload.len() >= 12 => {
                let cnt = u32::from_le_bytes(f.payload[0..4].try_into().unwrap()) as usize;
                let mut parts = Vec::new();
                for i in 0..cnt {
                    let off = 4 + i * 8;
                    if off + 8 <= f.payload.len() {
                        let k = u32::from_le_bytes(f.payload[off..off + 4].try_into().unwrap());
                        let v = u32::from_le_bytes(f.payload[off + 4..off + 8].try_into().unwrap());
                        if k == j2534_spec::config::J1962_PINS {
                            parts.push(format!("J1962_PINS=0x{v:04X} ({})", describe_pins(v)));
                        } else {
                            parts.push(format!("0x{k:X}=0x{v:X}"));
                        }
                    }
                }
                ("Ioctl(SET_CONFIG)".into(), parts.join(", "))
            }
            cmd::IOCTL_READ_VBATT => ("Ioctl(READ_VBATT)".into(), String::new()),
            cmd::IOCTL_FAST_INIT => ("Ioctl(FAST_INIT)".into(), String::new()),
            cmd::IOCTL_FIVE_BAUD_INIT_AUTEL => {
                let addr = if f.payload.len() >= 8 { f.payload[4] } else { 0x33 };
                ("Ioctl(FIVE_BAUD_INIT)".into(), format!("addr=0x{addr:02X}"))
            }
            cmd::IOCTL_CLEAR_RX_BUFFER => ("Ioctl(CLEAR_RX)".into(), String::new()),
            cmd::IOCTL_CLEAR_TX_BUFFER => ("Ioctl(CLEAR_TX)".into(), String::new()),
            cmd::IOCTL_CLEAR_PERIODIC_MSGS => ("Ioctl(CLEAR_PERIODIC)".into(), String::new()),
            cmd::IOCTL_CLEAR_MSG_FILTERS => ("Ioctl(CLEAR_FILTERS)".into(), String::new()),
            cmd::IOCTL_SW_CAN_HS => ("Ioctl(SW_CAN_HS)".into(), String::new()),
            cmd::IOCTL_SW_CAN_NS => ("Ioctl(SW_CAN_NS)".into(), String::new()),
            other => (format!("Ioctl(0x{other:X})"), format!("{}B", f.payload.len())),
        }
    }
}

fn describe_reply(req: &Frame, rep: &Frame) -> String {
    if rep.kind_or_status != 0 {
        return format!("status=0x{:02X}", rep.kind_or_status);
    }
    if req.kind_or_status == kind::IOCTL && req.opcode == cmd::IOCTL_READ_VBATT && rep.payload.len() >= 4 {
        let mv = u32::from_le_bytes(rep.payload[0..4].try_into().unwrap());
        return format!("status=OK {:.2} V ({mv} mV)", mv as f64 / 1000.0);
    }
    if req.kind_or_status == kind::J2534 && req.opcode == cmd::READ_MSGS && rep.payload.len() >= 4 {
        if let Some((m, _)) = decode_wire_msg(&rep.payload[4..]) {
            return format!("status=OK rx_status=0x{:X} data={:02X?}", m.rx_status, m.data);
        }
    }
    format!("status=OK ({}B)", rep.payload.len())
}

/// In-process byte-stream pipe feeding `vcibridge::engine`'s single
/// `J2534RpcBackend` directly through `ManagerState`'s physical link
/// (macOS RFCOMM, Windows Winsock RFCOMM, or serial) while preserving the
/// manager's Monitor frame log, VBATT tracking, and dead-link detection (T-079).
struct ManagerRpcPipe {
    state: Arc<Mutex<ManagerState>>,
    spec: WireSpec,
    dec: Decoder,
    rx_buf: VecDeque<u8>,
    dead: bool,
}

impl ManagerRpcPipe {
    fn new(state: Arc<Mutex<ManagerState>>) -> Self {
        let spec = WireSpec::default();
        ManagerRpcPipe {
            state,
            dec: Decoder::new(spec.clone()),
            spec,
            rx_buf: VecDeque::with_capacity(4096),
            dead: false,
        }
    }
}

impl Read for ManagerRpcPipe {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if !self.rx_buf.is_empty() {
            let n = out.len().min(self.rx_buf.len());
            for slot in &mut out[..n] {
                *slot = self.rx_buf.pop_front().unwrap();
            }
            return Ok(n);
        }
        if self.dead {
            return Ok(0);
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "no reply queued yet",
        ))
    }
}

impl Write for ManagerRpcPipe {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.dead {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "manager link closed",
            ));
        }
        let frames = self.dec.push(buf);
        for req in frames {
            let (rep_opt, disconnected) = {
                let mut st = self.state.lock().unwrap();
                // `from_client = false`: pure raw hardware forwarding without
                // split-brain pin/protocol rewriting (engine owns pin_override).
                let rep = st.handle_rpc_frame_inner(&req, true, false).ok();
                (rep, matches!(st.mode, LinkMode::Disconnected))
            };
            if let Some(rep) = rep_opt {
                let raw = encode_rpc(
                    &self.spec,
                    rep.req_id,
                    rep.channel_id,
                    rep.kind_or_status,
                    rep.opcode,
                    &rep.payload,
                );
                self.rx_buf.extend(raw);
            } else if disconnected {
                self.dead = true;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

static ENGINE_SYNCED_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(u64::MAX);

/// Synchronize `vcibridge::engine`'s single installed backend with
/// `ManagerState`'s current link mode. Must be called **without** holding the
/// `ManagerState` mutex so lock ordering stays strictly `engine -> ManagerState`.
fn sync_engine_backend(state: &Arc<Mutex<ManagerState>>) {
    let (link_gen, mode_tag, profile, pin_ovr) = {
        let st = state.lock().unwrap();
        let tag = match st.mode {
            LinkMode::Disconnected => 0u8,
            LinkMode::MockBench => 1u8,
            _ => 2u8,
        };
        (st.link_gen, tag, st.profile.clone(), st.pin_override)
    };
    let prev = ENGINE_SYNCED_GEN.load(std::sync::atomic::Ordering::SeqCst);
    if prev == link_gen && (mode_tag == 0 || vcibridge::engine::has_backend()) {
        vcibridge::engine::set_pin_override(pin_ovr);
        return;
    }
    vcibridge::session::set_server_mode();
    match mode_tag {
        0 => {
            vcibridge::engine::uninstall_backend();
            vcibridge::engine::set_pin_override(None);
        }
        1 => {
            vcibridge::engine::install_backend(Box::new(
                vcibridge::backend::mock::MockBackend::new(),
            ));
            vcibridge::engine::set_pin_override(pin_ovr);
        }
        _ => {
            let st_clone = state.clone();
            vcibridge::engine::install_backend(Box::new(
                j2534_rpc::J2534RpcBackend::with_profile(profile)
                    .with_io_transport(false, move || Ok(ManagerRpcPipe::new(st_clone.clone()))),
            ));
            vcibridge::engine::set_pin_override(pin_ovr);
        }
    }
    ENGINE_SYNCED_GEN.store(link_gen, std::sync::atomic::Ordering::SeqCst);
}

/// Dispatch an incoming `:25340` TCP client:
/// - `[0x55, 0x55, 0xAA, 0xAA]` magic -> legacy raw AP200 RPC proxy (`handle_rpc_client`),
/// - anything else -> normalized `passthru::wire` single-state-machine session (`handle_session_client`, T-079).
fn handle_client(stream: TcpStream, state: Arc<Mutex<ManagerState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut magic = [0u8; 4];
    loop {
        match stream.peek(&mut magic) {
            Ok(n) if n >= 4 => break,
            Ok(0) => {
                if let Ok(mut st) = state.lock() {
                    st.client_connections = st.client_connections.saturating_sub(1);
                }
                return;
            }
            Ok(_) => thread::sleep(Duration::from_millis(2)),
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => {
                if let Ok(mut st) = state.lock() {
                    st.client_connections = st.client_connections.saturating_sub(1);
                }
                return;
            }
        }
    }
    if magic == j2534_rpc::FRAME_MAGIC {
        handle_rpc_client(stream, state);
    } else {
        handle_session_client(stream, state);
    }
}

/// Serve a normalized `passthru::wire` session directly against the manager's
/// single `vcibridge::engine` state machine (matching Android's architecture, T-079).
fn handle_session_client(stream: TcpStream, state: Arc<Mutex<ManagerState>>) {
    struct ClientGuard(Arc<Mutex<ManagerState>>);
    impl Drop for ClientGuard {
        fn drop(&mut self) {
            if let Ok(mut st) = self.0.lock() {
                st.client_connections = st.client_connections.saturating_sub(1);
            }
        }
    }
    let _guard = ClientGuard(state.clone());
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(None);
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let st_open = state.clone();
    vcibridge::session::serve_with_hooks(stream, "j2534-client", move |hello_client, open_dev| {
        let exe_opt = (!hello_client.trim().is_empty()).then_some(hello_client);
        let dev_opt = (!open_dev.trim().is_empty()).then_some(open_dev);
        let (persona, connected) = {
            let mut st = st_open.lock().unwrap();
            let resolved_json = st.resolve_client_api(exe_opt, dev_opt, true);
            let persona = settings::parse(&resolved_json)
                .and_then(|j| j.get("persona").cloned())
                .and_then(|p| vcibridge::profiles::PersonaProfile::from_json(&p).ok())
                .unwrap_or_else(vcibridge::profiles::standard_j2534_2);
            if matches!(st.mode, LinkMode::Disconnected) {
                let _ = st.connect_serial(false);
            }
            (persona, !matches!(st.mode, LinkMode::Disconnected))
        };
        if !connected {
            return Err(j2534_spec::status::ERR_DEVICE_NOT_CONNECTED);
        }
        sync_engine_backend(&st_open);
        Ok(persona)
    });
}

fn handle_rpc_client(mut stream: TcpStream, state: Arc<Mutex<ManagerState>>) {
    struct ClientGuard(Arc<Mutex<ManagerState>>);
    impl Drop for ClientGuard {
        fn drop(&mut self) {
            if let Ok(mut st) = self.0.lock() {
                st.client_connections = st.client_connections.saturating_sub(1);
            }
        }
    }
    let _guard = ClientGuard(state.clone());
    let _ = stream.set_nodelay(true);
    let spec = WireSpec::default();
    let mut dec = Decoder::new(spec.clone());
    let mut buf = [0u8; 2048];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let frames = dec.push(&buf[..n]);
                for req in frames {
                    let (reply_opt, disconnected) = {
                        let mut st = state.lock().unwrap();
                        let rep = st.handle_rpc_frame(&req).ok();
                        (rep, matches!(st.mode, LinkMode::Disconnected))
                    };
                    if let Some(rep) = reply_opt {
                        let out = encode_rpc(
                            &spec,
                            rep.req_id,
                            rep.channel_id,
                            rep.kind_or_status,
                            rep.opcode,
                            &rep.payload,
                        );
                        if stream.write_all(&out).is_err() {
                            return;
                        }
                        let _ = stream.flush();
                    } else if disconnected {
                        // Hardware link is gone (or PassThruOpen auto-connect
                        // failed): close the TCP client so the DLL's LiveLink
                        // and channel RxPump threads observe EOF and stop with
                        // NotConnected rather than timing out every 500 ms.
                        return;
                    }
                }
            }
            Err(ref e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                thread::sleep(Duration::from_millis(2));
            }
            Err(_) => break,
        }
    }
}

// ------------------------------------------------------------------------
// Option schema (docs/MANAGER_OPTIONS.md, T-046). Every user-facing option
// is declared here once; /api/options and the GUI's Settings tab are
// generated from it. Adapter options name the capability they need; they're
// neither shown nor accepted for adapters without it.
// ------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
enum OptScope {
    Global,
    Adapter,
}

#[derive(Clone, Copy, PartialEq)]
enum OptType {
    Bool,
    /// "last_used" or a known adapter MAC.
    Bind,
    /// J1962_PINS value ("0x060E") or null for "follow the application".
    Pins,
}

struct OptionDef {
    key: &'static str,
    scope: OptScope,
    ty: OptType,
    label: &'static str,
    help: &'static str,
    /// Capability the adapter needs (DeviceProfile), if any.
    requires: Option<&'static str>,
    /// Changes what the J2534 application asked for: warned and logged.
    overrides_app: bool,
    /// Takes effect at the next manager start.
    restart: bool,
}

const OPTIONS: &[OptionDef] = &[
    OptionDef { key: "auto_connect", scope: OptScope::Global, ty: OptType::Bool,
        label: "Connect at startup", help: "Connect the bound adapter when the manager starts.",
        requires: None, overrides_app: false, restart: true },
    OptionDef { key: "bind", scope: OptScope::Global, ty: OptType::Bind,
        label: "Adapter binding", help: "Which adapter auto-connect uses: the last one connected, or always the same one.",
        requires: None, overrides_app: false, restart: false },
    OptionDef { key: "rpc_trace", scope: OptScope::Global, ty: OptType::Bool,
        label: "RPC frame tracing", help: "Log every RPC frame (diagnostics).",
        requires: None, overrides_app: false, restart: true },
    OptionDef { key: "listen_all", scope: OptScope::Global, ty: OptType::Bool,
        label: "Listen on all interfaces", help: "Accept J2534 clients from other machines (e.g. a Windows VM).",
        requires: None, overrides_app: false, restart: true },
    OptionDef { key: "auto_match_clients", scope: OptScope::Global, ty: OptType::Bool,
        label: "Auto-match known software profiles", help: "Automatically apply compatibility personas (e.g. DAS PartJ) to recognized apps. When off, every client receives strict Standard J2534-2 unless manually overridden.",
        requires: None, overrides_app: false, restart: false },
    OptionDef { key: "auto_connect", scope: OptScope::Adapter, ty: OptType::Bool,
        label: "Auto-connect candidate", help: "May be tried when nothing is bound yet (first run).",
        requires: None, overrides_app: false, restart: false },
    OptionDef { key: "pin_override", scope: OptScope::Adapter, ty: OptType::Pins,
        label: "Pin mux override", help: "Force the OBD pins instead of following the application. Session-only unless remembered.",
        requires: Some("pin_mux"), overrides_app: true, restart: false },
];

fn has_capability(p: &DeviceProfile, cap: &str) -> bool {
    match cap {
        "pin_mux" => p.pin_mux,
        "firmware_status" => p.firmware_status,
        _ => false,
    }
}

fn pins_json(v: Option<u32>) -> settings::Json {
    v.map(|p| settings::Json::Str(format!("0x{p:04X}"))).unwrap_or(settings::Json::Null)
}

fn parse_pins_value(v: &settings::Json) -> Result<Option<u32>, String> {
    match v {
        settings::Json::Null => Ok(None),
        settings::Json::Str(s) if s.eq_ignore_ascii_case("auto") => Ok(None),
        settings::Json::Str(s) => u32::from_str_radix(s.trim_start_matches("0x"), 16)
            .map(Some)
            .map_err(|_| format!("invalid pins value {s:?} (expected e.g. \"0x060E\" or null)")),
        settings::Json::Num(n) => Ok(Some(*n as u32)),
        _ => Err("pins must be a hex string or null".into()),
    }
}

impl ManagerState {
    fn schema_json() -> settings::Json {
        use settings::Json as J;
        J::Arr(
            OPTIONS
                .iter()
                .map(|o| {
                    J::Obj(vec![
                        ("key".into(), J::Str(o.key.into())),
                        ("scope".into(), J::Str(match o.scope { OptScope::Global => "global", OptScope::Adapter => "adapter" }.into())),
                        ("type".into(), J::Str(match o.ty { OptType::Bool => "bool", OptType::Bind => "bind", OptType::Pins => "pins" }.into())),
                        ("label".into(), J::Str(o.label.into())),
                        ("help".into(), J::Str(o.help.into())),
                        ("requires".into(), o.requires.map(|r| J::Str(r.into())).unwrap_or(J::Null)),
                        ("overrides_app".into(), J::Bool(o.overrides_app)),
                        ("restart".into(), J::Bool(o.restart)),
                    ])
                })
                .collect(),
        )
    }

    fn global_value(&self, key: &str) -> settings::Json {
        use settings::Json as J;
        match key {
            "auto_connect" => J::Bool(self.settings.auto_connect),
            "bind" => J::Str(self.settings.bind.clone()),
            "rpc_trace" => J::Bool(self.settings.rpc_trace),
            "listen_all" => J::Bool(self.settings.listen_all),
            "auto_match_clients" => J::Bool(self.settings.auto_match_clients),
            _ => J::Null,
        }
    }

    fn is_connected_to(&self, a: &AdapterInfo) -> bool {
        self.mode_name() == "hardware"
            && !a.mac.is_empty()
            && mac_norm(&a.mac) == mac_norm(&self.bt_mac)
    }

    fn adapter_options_json(&self, a: &AdapterInfo) -> settings::Json {
        use settings::Json as J;
        let profile = profile_for(a.kind);
        let rec = self.settings.adapter(&a.mac);
        let connected = self.is_connected_to(a);
        let mut opts = Vec::new();
        for o in OPTIONS.iter().filter(|o| o.scope == OptScope::Adapter) {
            if let Some(cap) = o.requires {
                if !has_capability(profile, cap) {
                    continue; // not available on this adapter: not offered at all
                }
            }
            let mut entry = vec![];
            match o.key {
                "auto_connect" => entry.push(("value".into(), J::Bool(rec.map(|r| r.auto_connect).unwrap_or(true)))),
                "pin_override" => {
                    entry.push(("value".into(), pins_json(rec.and_then(|r| r.pin_override))));
                    entry.push((
                        "session".into(),
                        if connected { pins_json(self.pin_override) } else { J::Null },
                    ));
                }
                _ => {}
            }
            opts.push((o.key.to_string(), J::Obj(entry)));
        }
        let mut obj = vec![
            ("mac".into(), J::Str(a.mac.clone())),
            ("kind".into(), J::Str(a.kind.into())),
            ("label".into(), J::Str(profile.label.into())),
            ("name".into(), J::Str(a.name.clone())),
            ("connected".into(), J::Bool(connected)),
            ("options".into(), J::Obj(opts)),
        ];
        if profile.firmware_status {
            // Read-only: open() refuses the bootloader, so a live connection
            // means application firmware. Disconnected: the state verified at
            // the last connect (`live: false`), or "unknown" if never checked.
            let remembered = rec.map(|r| r.fw_state.as_str()).filter(|s| !s.is_empty());
            let state = if connected { "application" } else { remembered.unwrap_or("unknown") };
            obj.push((
                "firmware".into(),
                J::Obj(vec![
                    ("version".into(), J::Str(a.fw.clone())),
                    ("state".into(), J::Str(state.into())),
                    ("live".into(), J::Bool(connected)),
                ]),
            ));
        }
        J::Obj(obj)
    }

    fn options_json(&self) -> String {
        use settings::Json as J;
        let global = OPTIONS
            .iter()
            .filter(|o| o.scope == OptScope::Global)
            .map(|o| {
                let by = self.overrides.iter().find(|(k, _)| *k == o.key).map(|(_, v)| J::Str(v.clone()));
                (
                    o.key.to_string(),
                    J::Obj(vec![
                        ("value".into(), self.global_value(o.key)),
                        ("overridden_by".into(), by.unwrap_or(J::Null)),
                    ]),
                )
            })
            .collect();
        let adapters = self
            .adapters
            .iter()
            .filter(|a| !a.mac.is_empty())
            .map(|a| self.adapter_options_json(a))
            .collect();
        J::Obj(vec![
            ("schema".into(), Self::schema_json()),
            ("global".into(), J::Obj(global)),
            ("last_adapter".into(), self.settings.last_adapter.clone().map(J::Str).unwrap_or(J::Null)),
            ("adapters".into(), J::Arr(adapters)),
        ])
        .to_pretty()
    }

    /// PUT /api/options: validate against the schema, apply, save.
    fn set_global_options(&mut self, body: &settings::Json) -> Result<(), String> {
        let settings::Json::Obj(kv) = body else {
            return Err("body must be a JSON object".into());
        };
        for (k, v) in kv {
            let def = OPTIONS
                .iter()
                .find(|o| o.scope == OptScope::Global && o.key == k)
                .ok_or_else(|| format!("unknown global option {k:?}"))?;
            match def.ty {
                OptType::Bool => {
                    let b = v.as_bool().ok_or_else(|| format!("{k} must be true or false"))?;
                    match def.key {
                        "auto_connect" => self.settings.auto_connect = b,
                        "rpc_trace" => self.settings.rpc_trace = b,
                        "listen_all" => self.settings.listen_all = b,
                        "auto_match_clients" => self.settings.auto_match_clients = b,
                        _ => {}
                    }
                }
                OptType::Bind => {
                    let s = v.as_str().ok_or_else(|| format!("{k} must be a string"))?;
                    let ok = s == "last_used"
                        || self.adapters.iter().any(|a| !a.mac.is_empty() && mac_norm(&a.mac) == mac_norm(s));
                    if !ok {
                        return Err(format!("bind must be \"last_used\" or a known adapter MAC, got {s:?}"));
                    }
                    self.settings.bind = s.to_string();
                }
                OptType::Pins => return Err(format!("{k} is not a global option")),
            }
        }
        self.settings.save();
        Ok(())
    }

    /// PUT /api/adapters/{mac}/options: per-adapter options, with capability
    /// checks. `remember` stores app-overriding values for future connects.
    fn set_adapter_options(&mut self, mac: &str, body: &settings::Json) -> Result<(), String> {
        let settings::Json::Obj(kv) = body else {
            return Err("body must be a JSON object".into());
        };
        let a = self
            .adapters
            .iter()
            .find(|a| !a.mac.is_empty() && mac_norm(&a.mac) == mac_norm(mac))
            .cloned()
            .ok_or_else(|| format!("unknown adapter {mac:?}"))?;
        let profile = profile_for(a.kind);
        let remember = body.get("remember").and_then(|v| v.as_bool()).unwrap_or(false);
        let connected = self.is_connected_to(&a);
        for (k, v) in kv.iter().filter(|(k, _)| k != "remember") {
            let def = OPTIONS
                .iter()
                .find(|o| o.scope == OptScope::Adapter && o.key == k)
                .ok_or_else(|| format!("unknown adapter option {k:?}"))?;
            if let Some(cap) = def.requires {
                if !has_capability(profile, cap) {
                    return Err(format!("{k} needs the {cap} capability, which the {} doesn't have", profile.label));
                }
            }
            match def.ty {
                OptType::Bool => {
                    let b = v.as_bool().ok_or_else(|| format!("{k} must be true or false"))?;
                    if let Some(r) = self.settings.adapter_mut(&a.mac) {
                        r.auto_connect = b;
                    }
                }
                OptType::Pins => {
                    let pins = parse_pins_value(v)?;
                    if connected {
                        self.apply_pin_override_now(pins, remember);
                    } else if remember {
                        if let Some(r) = self.settings.adapter_mut(&a.mac) {
                            r.pin_override = pins;
                        }
                    } else {
                        return Err(format!(
                            "{} isn't connected: a session-only {k} needs a connection; set \"remember\": true to store it",
                            profile.label
                        ));
                    }
                }
                OptType::Bind => return Err(format!("{k} is not an adapter option")),
            }
        }
        self.settings.save();
        Ok(())
    }
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn build_status_json(st: &ManagerState) -> String {
    let pin_ovr = match st.pin_override {
        Some(p) => format!("\"0x{p:04X}\""),
        None => "null".into(),
    };
    let active_ch = match st.active_channel {
        Some(c) => format!("\"0x{c:08X}\""),
        None => "null".into(),
    };
    let mut logs_json = String::from("[");
    for (i, l) in st.logs.iter().rev().take(300).enumerate() {
        if i > 0 {
            logs_json.push(',');
        }
        logs_json.push_str(&format!(
            "{{\"id\":{},\"ts\":{},\"dir\":\"{}\",\"op\":\"{}\",\"ch\":\"{}\",\"detail\":\"{}\",\"hex\":\"{}\"}}",
            l.id,
            l.ts_ms,
            l.dir,
            json_escape(&l.op_name),
            json_escape(&l.channel),
            json_escape(&l.detail),
            json_escape(&l.raw_hex)
        ));
    }
    logs_json.push(']');

    let raw_ports: Vec<String> = serial2::SerialPort::available_ports()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        // On macOS, filter out duplicate /dev/tty.* entries and debug-console noise
        .filter(|p| !p.starts_with("/dev/tty.") && !p.contains("debug-console"))
        .collect();
    let ap200_present = raw_ports
        .iter()
        .any(|p| classify_bt_name(port_device_name(p)) == Some(AP200_PROFILE.name));
    let mut ports_list = raw_ports;
    if !ports_list.contains(&st.port_path) {
        ports_list.insert(0, st.port_path.clone());
    }
    let ports_json = format!(
        "[{}]",
        ports_list
            .iter()
            .take(16)
            .map(|p| format!("\"{}\"", json_escape(p)))
            .collect::<Vec<_>>()
            .join(",")
    );

    let mut adapters_json = String::from("[");
    for (i, a) in st.adapters.iter().enumerate() {
        if i > 0 {
            adapters_json.push(',');
        }
        let connected = (!st.active_kind.is_empty()
            && a.kind == st.active_kind
            && ((a.mac == st.bt_mac && !a.mac.is_empty())
                || (a.port == st.port_path && !a.port.is_empty())))
            && st.mode_name() == "hardware";
        adapters_json.push_str(&format!(
            "{{\"kind\":\"{}\",\"label\":\"{}\",\"name\":\"{}\",\"mac\":\"{}\",\"port\":\"{}\",\"fw\":\"{}\",\"serial\":\"{}\",\"caps\":\"{}\",\"pin_mux\":{},\"last_seen\":{},\"connected\":{}}}",
            a.kind,
            profile_for(a.kind).label,
            json_escape(&a.name),
            json_escape(&a.mac),
            json_escape(&a.port),
            json_escape(&a.fw),
            json_escape(&a.serial),
            json_escape(&a.caps),
            profile_for(a.kind).pin_mux,
            a.last_seen_ms,
            connected
        ));
    }
    adapters_json.push(']');

    format!(
        "{{\"mode\":\"{}\",\"port\":\"{}\",\"ports\":{},\"ap200_present\":{},\"bt_mac\":\"{}\",\"fw\":\"{}\",\"serial\":\"{}\",\
         \"status_banner\":\"{}\",\"vbatt_mv\":{},\"active_channel\":{},\"active_proto\":\"{}\",\"active_baud\":{},\
         \"active_pins\":\"0x{:04X}\",\"active_pins_desc\":\"{}\",\"pin_override\":{},\
         \"clients\":{},\"total_frames\":{},\"active_kind\":\"{}\",\"active_label\":\"{}\",\"pin_mux\":{},\"last_adapter\":\"{}\",\"adapters\":{},\"logs\":{}}}",
        st.mode_name(),
        json_escape(&st.port_path),
        ports_json,
        ap200_present,
        json_escape(&st.bt_mac),
        json_escape(&st.firmware_version),
        json_escape(&st.serial_number),
        json_escape(&st.status_banner),
        st.vbatt_mv,
        active_ch,
        proto_name(st.active_protocol),
        st.active_baud,
        st.active_pins,
        json_escape(&describe_pins(st.active_pins)),
        pin_ovr,
        st.client_connections,
        st.total_frames,
        st.active_kind,
        if st.active_kind.is_empty() { "VCI" } else { st.profile.label },
        // Pins UI only while an adapter with a pin mux is actually connected
        // (or the bench simulator, which uses the AP200 profile).
        matches!(st.mode_name(), "hardware" | "mock") && st.profile.pin_mux,
        json_escape(st.settings.last_adapter.as_deref().unwrap_or("")),
        adapters_json,
        logs_json
    )
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(hex) = std::str::from_utf8(&b[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_param(path: &str, name: &str) -> Option<String> {
    let (_, q) = path.split_once('?')?;
    for kv in q.split('&') {
        if let Some((k, v)) = kv.split_once('=') {
            if k == name {
                return Some(percent_decode(v));
            }
        }
    }
    None
}

impl ManagerState {
    fn clients_json(&self) -> String {
        use settings::Json as J;
        let personas: Vec<J> = self
            .catalog
            .personas
            .iter()
            .map(vcibridge::profiles::PersonaProfile::to_json)
            .collect();

        let mut seen_keys: Vec<String> = Vec::new();
        let mut clients: Vec<J> = Vec::new();

        // 1. Built-in / catalog client rules first.
        for rule in &self.catalog.clients {
            seen_keys.push(rule.id.to_ascii_lowercase());
            let rec = self.settings.client(&rule.id);
            let manual = rec.and_then(|r| r.persona.as_deref());
            let resolved = self.catalog.resolve(
                rule.exe_names.first().map(String::as_str),
                rule.android_packages.first().map(String::as_str),
                rule.device_names.first().map(String::as_str),
                self.settings.auto_match_clients,
                manual,
            );
            clients.push(J::Obj(vec![
                ("key".into(), J::Str(rule.id.clone())),
                ("label".into(), J::Str(rule.label.clone())),
                ("known".into(), J::Bool(true)),
                ("recommended_persona".into(), J::Str(rule.recommended_persona.clone())),
                (
                    "manual_persona".into(),
                    manual.map(|s| J::Str(s.into())).unwrap_or(J::Null),
                ),
                ("effective_persona".into(), J::Str(resolved.persona.id.clone())),
                ("source".into(), J::Str(resolved.source.as_str().into())),
                ("is_standard".into(), J::Bool(resolved.persona.is_standard())),
                ("last_seen".into(), J::Num(rec.map(|r| r.last_seen_ms).unwrap_or(0) as f64)),
                ("setup_kind".into(), rule.setup_kind.to_json()),
                (
                    "setup_steps".into(),
                    J::Arr(rule.setup_steps.iter().map(|s| J::Str(s.clone())).collect()),
                ),
            ]));
        }

        // 2. Discovered / custom clients not covered by a catalog rule.
        for rec in &self.settings.clients {
            if seen_keys.contains(&rec.key.to_ascii_lowercase()) {
                continue;
            }
            let resolved = self.catalog.resolve(
                Some(&rec.key),
                Some(&rec.key),
                None,
                self.settings.auto_match_clients,
                rec.persona.as_deref(),
            );
            clients.push(J::Obj(vec![
                ("key".into(), J::Str(rec.key.clone())),
                ("label".into(), J::Str(rec.label.clone())),
                ("known".into(), J::Bool(false)),
                ("recommended_persona".into(), J::Str(vcibridge::profiles::STANDARD_PERSONA_ID.into())),
                (
                    "manual_persona".into(),
                    rec.persona.as_deref().map(|s| J::Str(s.into())).unwrap_or(J::Null),
                ),
                ("effective_persona".into(), J::Str(resolved.persona.id.clone())),
                ("source".into(), J::Str(resolved.source.as_str().into())),
                ("is_standard".into(), J::Bool(resolved.persona.is_standard())),
                ("last_seen".into(), J::Num(rec.last_seen_ms as f64)),
                ("setup_kind".into(), vcibridge::profiles::SetupConfigKind::ManualSteps.to_json()),
                ("setup_steps".into(), J::Arr(Vec::new())),
            ]));
        }

        J::Obj(vec![
            ("catalog_version".into(), J::Str(self.catalog.catalog_version.clone())),
            ("auto_match_clients".into(), J::Bool(self.settings.auto_match_clients)),
            ("personas".into(), J::Arr(personas)),
            ("clients".into(), J::Arr(clients)),
        ])
        .to_pretty()
    }

    fn resolve_client_api(&mut self, exe: Option<&str>, device: Option<&str>, persist: bool) -> String {
        use settings::Json as J;
        let matched = self
            .catalog
            .clients
            .iter()
            .find(|c| c.matches(exe, None, device));
        let raw_key = matched
            .map(|c| c.id.clone())
            .or_else(|| exe.filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string()))
            .or_else(|| device.filter(|s| !s.trim().is_empty()).map(|s| s.trim().to_string()))
            .unwrap_or_else(|| "unknown".into());
        // Sanitize untrusted query values before persisting (audit M-3).
        let client_key: String = raw_key
            .chars()
            .filter(|c| !c.is_control())
            .take(128)
            .collect();
        let client_key = if client_key.is_empty() {
            "unknown".into()
        } else {
            client_key
        };
        let client_label = matched
            .map(|c| c.label.clone())
            .unwrap_or_else(|| client_key.clone());

        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let prev = self.settings.client(&client_key);
        let manual = prev.and_then(|r| r.persona.clone());
        let should_save = prev.is_none()
            || prev
                .map(|r| now_ms.saturating_sub(r.last_seen_ms) >= 60_000)
                .unwrap_or(true);
        let resolved = self.catalog.resolve(
            exe,
            None,
            device,
            self.settings.auto_match_clients,
            manual.as_deref(),
        );
        if client_key != "unknown" {
            self.settings.upsert_client(&client_key, &client_label, now_ms);
            if persist && should_save {
                self.settings.save();
            }
        }
        J::Obj(vec![
            ("client_key".into(), J::Str(client_key)),
            ("client_label".into(), J::Str(client_label)),
            ("source".into(), J::Str(resolved.source.as_str().into())),
            (
                "matched_client_id".into(),
                resolved.matched_client_id.map(J::Str).unwrap_or(J::Null),
            ),
            ("persona".into(), resolved.persona.to_json()),
        ])
        .to_pretty()
    }

    fn set_client_persona(&mut self, key: &str, body: &settings::Json) -> Result<(), String> {
        let Some(p_val) = body.get("persona") else {
            return Err("body must contain 'persona' (persona id string or null)".into());
        };
        let persona = match p_val {
            settings::Json::Null => None,
            settings::Json::Str(s) if s.trim().is_empty() || s.eq_ignore_ascii_case("auto") => None,
            settings::Json::Str(s) => {
                if self.catalog.persona(s).is_none() {
                    return Err(format!("unknown persona {s:?}"));
                }
                Some(s.clone())
            }
            _ => return Err("persona must be a string or null".into()),
        };
        let label = self
            .catalog
            .client(key)
            .map(|c| c.label.clone())
            .unwrap_or_else(|| key.to_string());
        let rec = self.settings.upsert_client(key, &label, 0);
        rec.persona = persona;
        self.settings.save();
        Ok(())
    }

    fn generate_client_config(&self, client_id: &str, apply: bool) -> Result<String, String> {
        use settings::Json as J;
        use vcibridge::profiles::{generate_das_slave_ini, SetupConfigKind};
        let rule = self
            .catalog
            .client(client_id)
            .ok_or_else(|| format!("unknown client {client_id:?}"))?;
        match &rule.setup_kind {
            SetupConfigKind::DasSlaveIni { device_name, paths } => {
                let mut results = Vec::new();
                for p in paths {
                    let path = std::path::Path::new(p);
                    let existing = std::fs::read_to_string(path).ok();
                    let generated = generate_das_slave_ini(existing.as_deref(), device_name);
                    let exists = existing.is_some();
                    let mut wrote = false;
                    let mut note = String::new();
                    if apply {
                        if exists {
                            let bak = path.with_extension("ini.vcibridge.bak");
                            if !bak.exists() {
                                let _ = std::fs::copy(path, &bak);
                            }
                            match std::fs::write(path, &generated) {
                                Ok(()) => {
                                    wrote = true;
                                    note = "Updated (backup saved as .vcibridge.bak)".into();
                                }
                                Err(e) => {
                                    note = format!("Write failed (may need Administrator): {e}");
                                }
                            }
                        } else {
                            note = "File not present on this machine; copy generated text manually.".into();
                        }
                    }
                    results.push(J::Obj(vec![
                        ("path".into(), J::Str(p.clone())),
                        ("exists".into(), J::Bool(exists)),
                        ("wrote".into(), J::Bool(wrote)),
                        ("note".into(), J::Str(note)),
                        ("content".into(), J::Str(generated)),
                    ]));
                }
                Ok(J::Obj(vec![
                    ("client_id".into(), J::Str(rule.id.clone())),
                    ("applied".into(), J::Bool(apply)),
                    ("files".into(), J::Arr(results)),
                ])
                .to_pretty())
            }
            SetupConfigKind::ManualSteps => Err(format!(
                "{} uses guided setup instructions rather than a generated config file",
                rule.label
            )),
        }
    }

    fn profiles_catalog_json(&self) -> String {
        use settings::Json as J;
        let pretty = self.catalog.to_json().to_pretty();
        let digest = vcibridge::profiles::sha256_hex(pretty.as_bytes());
        let profiles_dir = settings::settings_dir()
            .map(|d| d.join("profiles").display().to_string())
            .unwrap_or_default();
        J::Obj(vec![
            ("sha256".into(), J::Str(digest)),
            ("profiles_dir".into(), J::Str(profiles_dir)),
            (
                "warnings".into(),
                J::Arr(self.catalog_warnings.iter().map(|w| J::Str(w.clone())).collect()),
            ),
            ("catalog".into(), self.catalog.to_json()),
        ])
        .to_pretty()
    }

    fn reload_profiles(&mut self) {
        if let Some(dir) = settings::settings_dir() {
            let (cat, warns) = vcibridge::profiles::ProfileCatalog::load_with_overlays(&dir);
            self.catalog = cat;
            self.catalog_warnings = warns;
        }
    }

    fn import_profiles_catalog(&mut self, body: &str, persist: bool) -> Result<(), String> {
        let j = settings::parse(body).ok_or_else(|| "body is not valid JSON".to_string())?;
        let expected_sha = j
            .get("sha256")
            .and_then(settings::Json::as_str)
            .map(str::to_string);
        let raw_catalog = match j.get("catalog") {
            Some(settings::Json::Str(s)) => s.clone(),
            Some(obj @ settings::Json::Obj(_)) => obj.to_pretty(),
            None => body.to_string(),
            _ => return Err("'catalog' must be a JSON object or JSON string".into()),
        };
        let imported = vcibridge::profiles::ProfileCatalog::import_verified_catalog(
            &raw_catalog,
            expected_sha.as_deref(),
        )?;
        if persist {
            if let Some(dir) = settings::settings_dir() {
                let _ = std::fs::create_dir_all(&dir);
                let path = dir.join("profiles-catalog.json");
                let tmp = dir.join("profiles-catalog.json.tmp");
                std::fs::write(&tmp, &raw_catalog)
                    .map_err(|e| format!("write failed: {e}"))?;
                std::fs::rename(&tmp, &path)
                    .map_err(|e| format!("rename failed: {e}"))?;
            }
            self.reload_profiles();
        } else {
            self.catalog.merge_overlay(imported);
        }
        Ok(())
    }
}

const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 512 * 1024;

/// Read a complete HTTP/1.x request (headers + full `Content-Length` body across
/// TCP segments, up to `MAX_HTTP_BODY_BYTES`, audit H-4).
fn read_http_request<R: Read>(stream: &mut R) -> Option<String> {
    let mut data: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut header_end: Option<usize> = None;
    let mut content_len: usize = 0;

    loop {
        if let Some(he) = header_end {
            if data.len() >= he + content_len {
                break;
            }
        } else if data.len() > MAX_HTTP_HEADER_BYTES {
            return None;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                data.extend_from_slice(&chunk[..n]);
                if header_end.is_none() {
                    if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                        let he = pos + 4;
                        header_end = Some(he);
                        let hdr_str = String::from_utf8_lossy(&data[..pos]);
                        for line in hdr_str.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':') {
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = v.trim().parse::<usize>().ok()?;
                                    if content_len > MAX_HTTP_BODY_BYTES {
                                        return None;
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(he) = header_end {
                    if data.len() > he + MAX_HTTP_BODY_BYTES {
                        return None;
                    }
                }
            }
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                break;
            }
            Err(_) => return None,
        }
    }
    if data.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&data).into_owned())
}

fn handle_http_client(mut stream: TcpStream, state: Arc<Mutex<ManagerState>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(1500)));
    let Some(req_str) = read_http_request(&mut stream) else {
        return;
    };
    let first_line = req_str.lines().next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("GET");
    let path = parts.next().unwrap_or("/");

    let (status_line, content_type, body) = match (method, path) {
        ("GET", p) if p == "/" || p.starts_with("/?") => {
            ("200 OK", "text/html; charset=utf-8", INDEX_HTML.to_string())
        }
        ("GET", "/api/status") => {
            let st = state.lock().unwrap();
            ("200 OK", "application/json", build_status_json(&st))
        }
        ("GET", "/api/options") => {
            let st = state.lock().unwrap();
            ("200 OK", "application/json", st.options_json())
        }
        ("PUT", "/api/options") => {
            let body = req_str.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
            let mut st = state.lock().unwrap();
            match settings::parse(body).ok_or_else(|| "body is not valid JSON".to_string()).and_then(|j| st.set_global_options(&j)) {
                Ok(()) => ("200 OK", "application/json", st.options_json()),
                Err(e) => ("400 Bad Request", "application/json", format!("{{\"error\":\"{}\"}}", json_escape(&e))),
            }
        }
        (m, p) if (m == "GET" || m == "PUT") && p.starts_with("/api/adapters/") && p.ends_with("/options") => {
            let mac = p["/api/adapters/".len()..p.len() - "/options".len()].replace("%3A", ":").replace("%3a", ":");
            let (resp, sync_pin) = {
                let mut st = state.lock().unwrap();
                let res = if m == "PUT" {
                    let body = req_str.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
                    settings::parse(body)
                        .ok_or_else(|| "body is not valid JSON".to_string())
                        .and_then(|j| st.set_adapter_options(&mac, &j))
                } else {
                    Ok(())
                };
                let pin_after = if m == "PUT" && res.is_ok() {
                    Some(st.pin_override)
                } else {
                    None
                };
                let resp = match res.and_then(|_| {
                    st.adapters
                        .iter()
                        .find(|a| !a.mac.is_empty() && mac_norm(&a.mac) == mac_norm(&mac))
                        .map(|a| st.adapter_options_json(a).to_pretty())
                        .ok_or_else(|| format!("unknown adapter {mac:?}"))
                }) {
                    Ok(b) => ("200 OK", "application/json", b),
                    Err(e) => ("400 Bad Request", "application/json", format!("{{\"error\":\"{}\"}}", json_escape(&e))),
                };
                (resp, pin_after)
            };
            if let Some(ovr) = sync_pin {
                if vcibridge::engine::has_backend() {
                    vcibridge::engine::set_pin_override(ovr);
                }
            }
            resp
        }
        ("GET", "/api/profiles/catalog") => {
            let st = state.lock().unwrap();
            ("200 OK", "application/json", st.profiles_catalog_json())
        }
        ("POST", "/api/profiles/reload") => {
            let mut st = state.lock().unwrap();
            st.reload_profiles();
            ("200 OK", "application/json", st.profiles_catalog_json())
        }
        ("POST", "/api/profiles/import") => {
            let body = req_str.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
            let mut st = state.lock().unwrap();
            match st.import_profiles_catalog(body, true) {
                Ok(()) => ("200 OK", "application/json", st.profiles_catalog_json()),
                Err(e) => ("400 Bad Request", "application/json", format!("{{\"error\":\"{}\"}}", json_escape(&e))),
            }
        }
        ("GET", "/api/clients") => {
            let st = state.lock().unwrap();
            ("200 OK", "application/json", st.clients_json())
        }
        ("GET", p) if p.starts_with("/api/clients/resolve") => {
            let exe = query_param(p, "exe");
            let device = query_param(p, "device");
            let mut st = state.lock().unwrap();
            (
                "200 OK",
                "application/json",
                st.resolve_client_api(exe.as_deref(), device.as_deref(), true),
            )
        }
        ("POST", p) if p.starts_with("/api/clients/") && p.ends_with("/generate-config") => {
            let id = percent_decode(
                &p["/api/clients/".len()..p.len() - "/generate-config".len()],
            );
            let body = req_str.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
            let apply = settings::parse(body)
                .and_then(|j| j.get("apply").and_then(settings::Json::as_bool))
                .unwrap_or(false);
            let st = state.lock().unwrap();
            match st.generate_client_config(&id, apply) {
                Ok(b) => ("200 OK", "application/json", b),
                Err(e) => ("400 Bad Request", "application/json", format!("{{\"error\":\"{}\"}}", json_escape(&e))),
            }
        }
        ("PUT", p) if p.starts_with("/api/clients/") => {
            let key = percent_decode(&p["/api/clients/".len()..]);
            let body = req_str.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
            let mut st = state.lock().unwrap();
            match settings::parse(body)
                .ok_or_else(|| "body is not valid JSON".to_string())
                .and_then(|j| st.set_client_persona(&key, &j))
            {
                Ok(()) => ("200 OK", "application/json", st.clients_json()),
                Err(e) => ("400 Bad Request", "application/json", format!("{{\"error\":\"{}\"}}", json_escape(&e))),
            }
        }
        ("POST", "/api/connect-mock") => {
            let json = {
                let mut st = state.lock().unwrap();
                st.connect_mock();
                build_status_json(&st)
            };
            sync_engine_backend(&state);
            ("200 OK", "application/json", json)
        }
        ("POST", p) if p.starts_with("/api/connect-serial") => {
            let pair = p.contains("pair=1");
            let mut st = state.lock().unwrap();
            let _ = st.connect_serial(pair);
            ("200 OK", "application/json", build_status_json(&st))
        }
        ("POST", "/api/scan") => {
            // Run active Bluetooth inquiry outside the state mutex on Windows
            // so nearby unpaired VCIs (e.g. AP2500 hidden by Windows 11's
            // "Default" BT discovery filter) are discovered without blocking
            // concurrent /api/status polls.
            #[cfg(target_os = "windows")]
            let bt = win32_bt::discover_devices();
            #[cfg(target_os = "macos")]
            let bt = rfcomm::paired_devices();
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let bt: Vec<(String, String)> = Vec::new();
            let mut st = state.lock().unwrap();
            st.scan_adapters_with_bt(bt);
            ("200 OK", "application/json", build_status_json(&st))
        }
        ("POST", p) if p.starts_with("/api/connect-adapter") => {
            let key = p
                .split_once("key=")
                .map(|(_, v)| v.split('&').next().unwrap_or(""))
                .unwrap_or("");
            let key = key.replace("%3A", ":");
            let mut st = state.lock().unwrap();
            let res = st.connect_adapter(&key);
            let mut body = build_status_json(&st);
            if let Err(e) = res {
                body = body.trim_end_matches('}').to_string();
                body.push_str(&format!(",\"error\":\"{}\"}}", json_escape(&e)));
            }
            ("200 OK", "application/json", body)
        }
        ("POST", "/api/disconnect") => {
            let json = {
                let mut st = state.lock().unwrap();
                st.disconnect();
                build_status_json(&st)
            };
            sync_engine_backend(&state);
            ("200 OK", "application/json", json)
        }
        ("POST", "/api/vbatt") => {
            let mut st = state.lock().unwrap();
            let _ = st.send_internal_rpc(DEVICE_CHANNEL, kind::IOCTL, cmd::IOCTL_READ_VBATT, &[]);
            ("200 OK", "application/json", build_status_json(&st))
        }
        ("POST", "/api/clear-log") => {
            let mut st = state.lock().unwrap();
            st.logs.clear();
            ("200 OK", "application/json", build_status_json(&st))
        }
        ("POST", "/api/shutdown") => {
            vcibridge::trace::log(format_args!("manager exit: /api/shutdown"));
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok");
            let _ = stream.flush();
            thread::spawn(|| {
                thread::sleep(Duration::from_millis(80));
                std::process::exit(0);
            });
            return;
        }
        ("POST", p) if p.starts_with("/api/set-port") => {
            if let Some(idx) = p.find("port=") {
                let raw = &p[idx + 5..];
                let decoded = raw.replace("%2F", "/").replace("%3A", ":");
                if !decoded.is_empty() {
                    let mut st = state.lock().unwrap();
                    st.port_path = decoded.clone();
                    st.push_log(
                        "SYS",
                        "SET_PORT".into(),
                        "CFG".into(),
                        format!("Selected serial port: {decoded}"),
                        &[],
                    );
                }
            }
            let st = state.lock().unwrap();
            ("200 OK", "application/json", build_status_json(&st))
        }
        ("POST", p) if p.starts_with("/api/pin-override") => {
            let ovr = if let Some(idx) = p.find("pins=") {
                let val_str = p[idx + 5..].split('&').next().unwrap_or("");
                if val_str.eq_ignore_ascii_case("auto") {
                    None
                } else {
                    u32::from_str_radix(val_str.trim_start_matches("0x"), 16).ok()
                }
            } else {
                None
            };
            let remember = p.contains("remember=1") || p.contains("remember=true");
            let json = {
                let mut st = state.lock().unwrap();
                st.apply_pin_override_now(ovr, remember);
                build_status_json(&st)
            };
            if vcibridge::engine::has_backend() {
                vcibridge::engine::set_pin_override(ovr);
            }
            ("200 OK", "application/json", json)
        }
        ("POST", p) if p.starts_with("/api/quick-test") => {
            let mut st = state.lock().unwrap();
            // These probes build raw RPC frames, so every wire detail comes
            // from the active profile: AP200 frames hang a TopScan (FINDINGS F-040).
            let prof = st.profile;
            let pin_probe = !p.contains("w211_can");
            if pin_probe && !prof.pin_mux {
                let err = format!("{{\"error\":\"this probe needs a pin mux, which the {} doesn't have\"}}", prof.label);
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err.len(),
                    err
                );
                drop(st);
                let _ = stream.write_all(resp.as_bytes());
                return;
            }
            if p.contains("w211_can") {
                let ch = 0x83EE_9001u32;
                let wire = (prof.wire_proto)(j2534_spec::protocol::ISO15765);
                let mut conn = Vec::new();
                conn.extend_from_slice(&wire.to_le_bytes());
                conn.extend_from_slice(&0x0000_0800u32.to_le_bytes());
                conn.extend_from_slice(&500_000u32.to_le_bytes());
                let _ = st.send_internal_rpc(ch, kind::J2534, cmd::CONNECT, &conn);
                for (param, value) in (prof.post_connect)(wire) {
                    let mut cfg = Vec::with_capacity(12);
                    cfg.extend_from_slice(&1u32.to_le_bytes());
                    cfg.extend_from_slice(&param.to_le_bytes());
                    cfg.extend_from_slice(&value.to_le_bytes());
                    let _ = st.send_internal_rpc(ch, kind::IOCTL, cmd::IOCTL_SET_CONFIG, &cfg);
                }
                let mut w = Vec::new();
                let count_word: u32 = if prof.simple_write_header { 1 } else { 0x8000_0001 };
                w.extend_from_slice(&count_word.to_le_bytes());
                w.extend_from_slice(&500u32.to_le_bytes());
                let mut m = Msg::new(wire, vec![0x00, 0x00, 0x07, 0xE0, 0x1A, 0x87]);
                m.tx_flags = 0x40;
                w.extend_from_slice(&encode_wire_msg(&m));
                let _ = st.send_internal_rpc(ch, kind::J2534, cmd::WRITE_MSGS, &w);
                let mut r = Vec::new();
                r.extend_from_slice(&1u32.to_le_bytes());
                r.extend_from_slice(&500u32.to_le_bytes());
                let _ = st.send_internal_rpc(ch, kind::J2534, cmd::READ_MSGS, &r);
                let _ = st.send_internal_rpc(ch, kind::J2534, cmd::DISCONNECT, &[]);
            } else {
                let (ch, pin_val, req_bytes) = if p.contains("sprinter_esp") {
                    (0x83EE_9003u32, 0x0B00u32, vec![0x81, 0x20, 0xF3, 0x81, 0x15])
                } else {
                    (0x83EE_9002u32, 0x0700u32, vec![0x81, 0x12, 0xF3, 0x81, 0x0A])
                };
                let mut conn = Vec::new();
                conn.extend_from_slice(&0x0000_8003u32.to_le_bytes());
                conn.extend_from_slice(&0x0000_1200u32.to_le_bytes());
                conn.extend_from_slice(&10_416u32.to_le_bytes());
                let _ = st.send_internal_rpc(ch, kind::J2534, cmd::CONNECT, &conn);
                let mut pins = Vec::new();
                pins.extend_from_slice(&1u32.to_le_bytes());
                pins.extend_from_slice(&0x8001u32.to_le_bytes());
                pins.extend_from_slice(&pin_val.to_le_bytes());
                let _ = st.send_internal_rpc(ch, kind::IOCTL, cmd::IOCTL_SET_CONFIG, &pins);
                let mut fi = Vec::new();
                fi.extend_from_slice(&0u32.to_le_bytes());
                fi.extend_from_slice(&0u32.to_le_bytes());
                fi.extend_from_slice(&encode_wire_msg(&Msg::new(0x8003, req_bytes)));
                let _ = st.send_internal_rpc(ch, kind::IOCTL, cmd::IOCTL_FAST_INIT, &fi);
                let _ = st.send_internal_rpc(ch, kind::J2534, cmd::DISCONNECT, &[]);
            }
            ("200 OK", "application/json", build_status_json(&st))
        }
        _ => ("404 Not Found", "text/plain", "not found".into()),
    };

    let resp = format!(
        "HTTP/1.1 {status_line}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

/// Browser UI at `/`: for remote use (`listen_all`, e.g. from a Windows VM)
/// and platforms without the tray app. The desktop UI is the native tray app
/// (`tray/`); both use the same HTTP API.
const INDEX_HTML: &str = r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>VCI Bridge</title>
<style>
  :root {
    --bg: #0c0f14;
    --surface: #141922;
    --surface-2: #1b222e;
    --surface-hover: #232c3b;
    --border: rgba(255, 255, 255, 0.08);
    --border-strong: rgba(255, 255, 255, 0.15);
    --text: #f0f4f8;
    --muted: #8b98a9;
    --accent: #3b82f6;
    --accent-glow: rgba(59, 130, 246, 0.22);
    --green: #10b981;
    --green-glow: rgba(16, 185, 129, 0.2);
    --amber: #f59e0b;
    --red: #ef4444;
  }
  * { box-sizing: border-box; user-select: none; -webkit-font-smoothing: antialiased; }
  body {
    margin: 0;
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Segoe UI", system-ui, sans-serif;
    background: var(--bg);
    color: var(--text);
    height: 100vh;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    overflow: hidden;
  }
  .popout {
    width: 368px;
    height: 500px;
    background: linear-gradient(180deg, #171d27 0%, #11151d 100%);
    border: 1px solid var(--border-strong);
    border-radius: 14px;
    box-shadow: 0 22px 48px rgba(0, 0, 0, 0.65), 0 1px 0 rgba(255, 255, 255, 0.06) inset;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }
  body.embedded .popout {
    width: 100vw;
    height: 100vh;
    border: none;
    border-radius: 0;
    box-shadow: none;
  }
  body.embedded .hdr { padding-top: 12px; }

  /* Header (with space for macOS traffic lights when fullSizeContentView is active) */
  .hdr {
    padding: 28px 16px 12px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    border-bottom: 1px solid var(--border);
    background: rgba(12, 15, 20, 0.45);
  }
  .brand { display: flex; align-items: center; gap: 10px; }
  .status-orb {
    width: 10px; height: 10px; border-radius: 50%;
    background: var(--red);
    box-shadow: 0 0 0 3px rgba(239, 68, 68, 0.18);
    transition: 0.25s ease;
  }
  .status-orb.hardware {
    background: var(--green);
    box-shadow: 0 0 10px var(--green), 0 0 0 3px var(--green-glow);
  }
  .status-orb.mock {
    background: var(--accent);
    box-shadow: 0 0 10px var(--accent), 0 0 0 3px var(--accent-glow);
  }
  .brand-title { font-size: 13px; font-weight: 700; letter-spacing: -0.01em; }
  .brand-sub { font-size: 10.5px; color: var(--muted); margin-top: 1px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }

  .pill-badge {
    padding: 3px 9px;
    border-radius: 999px;
    font-size: 10px;
    font-weight: 700;
    letter-spacing: 0.03em;
    text-transform: uppercase;
  }
  .pill-badge.hardware { background: var(--green-glow); color: #34d399; border: 1px solid rgba(16, 185, 129, 0.4); }
  .pill-badge.mock { background: var(--accent-glow); color: #60a5fa; border: 1px solid rgba(59, 130, 246, 0.4); }
  .pill-badge.disconnected { background: rgba(239, 68, 68, 0.12); color: #f87171; border: 1px solid rgba(239, 68, 68, 0.3); }

  /* Segmented Control Tabs */
  .nav-wrap { padding: 8px 14px; background: rgba(12, 15, 20, 0.3); border-bottom: 1px solid var(--border); }
  .segmented {
    display: grid;
    /* as many equal columns as visible tabs (Pins hides without a pin mux) */
    grid-auto-flow: column;
    grid-auto-columns: 1fr;
    background: #0c0f14;
    padding: 3px;
    border-radius: 9px;
    border: 1px solid var(--border);
  }
  .seg-btn {
    background: transparent;
    border: none;
    color: var(--muted);
    padding: 5px 0;
    font-size: 11.5px;
    font-weight: 600;
    border-radius: 6px;
    cursor: pointer;
    transition: 0.15s ease;
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 5px;
  }
  .seg-btn:hover { color: var(--text); }
  .seg-btn.active {
    background: var(--surface-2);
    color: var(--text);
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.4), 0 0 0 1px var(--border);
  }
  .count-pill {
    font-size: 9.5px;
    padding: 0 5px;
    border-radius: 99px;
    background: var(--accent-glow);
    color: #60a5fa;
    display: none;
  }
  .count-pill.visible { display: inline-block; }

  /* Panels */
  .panel { display: none; flex: 1; padding: 14px; overflow-y: auto; flex-direction: column; gap: 10px; }
  .panel.active { display: flex; }
  .hidden { display: none !important; }

  /* Cards & Controls */
  .card {
    background: rgba(20, 25, 34, 0.85);
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 12px;
  }
  .card-label {
    font-size: 10px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.05em;
    color: var(--muted);
    margin-bottom: 6px;
    display: flex;
    justify-content: space-between;
    align-items: center;
  }

  /* Voltage Hero */
  .hero-row { display: flex; align-items: baseline; justify-content: space-between; }
  .vbatt-big { font-size: 24px; font-weight: 700; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; letter-spacing: -0.02em; }
  .vbar-track { height: 5px; background: #0c0f14; border-radius: 99px; overflow: hidden; margin-top: 8px; border: 1px solid var(--border); }
  .vbar-fill { height: 100%; width: 0%; background: linear-gradient(90deg, var(--green), #34d399); transition: width 0.3s ease; }

  .stat-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 8px 11px;
    background: rgba(20, 25, 34, 0.7);
    border: 1px solid var(--border);
    border-radius: 9px;
    font-size: 11.5px;
  }
  .stat-row.clickable { cursor: pointer; transition: 0.15s; }
  .stat-row.clickable:hover { background: var(--surface-2); border-color: var(--border-strong); }
  .stat-key { color: var(--muted); }
  .stat-val { font-weight: 600; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 11px; display: flex; align-items: center; gap: 6px; }

  /* Select input */
  .select-clean {
    width: 100%;
    background: #0c0f14;
    color: var(--text);
    border: 1px solid var(--border-strong);
    border-radius: 8px;
    padding: 8px 10px;
    font-size: 11.5px;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    outline: none;
  }
  .select-clean:focus { border-color: var(--accent); }

  /* Buttons */
  .btn {
    border: 1px solid var(--border-strong);
    background: var(--surface-2);
    color: var(--text);
    border-radius: 8px;
    padding: 9px 12px;
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
    transition: 0.15s ease;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    width: 100%;
  }
  .btn:hover { background: var(--surface-hover); }
  .btn:active { transform: translateY(1px); }
  .btn.primary {
    background: linear-gradient(180deg, #10b981 0%, #059669 100%);
    border-color: rgba(52, 211, 153, 0.5);
    color: #fff;
    box-shadow: 0 4px 14px rgba(16, 185, 129, 0.25);
  }
  .btn.primary:hover { filter: brightness(1.07); }
  .btn.accent {
    background: var(--accent-glow);
    border-color: rgba(59, 130, 246, 0.55);
    color: #93c5fd;
  }
  .btn.ghost {
    background: transparent;
    border-color: var(--border);
    color: var(--muted);
    font-size: 11px;
    padding: 7px 10px;
  }
  .btn.ghost:hover { color: var(--text); background: rgba(255, 255, 255, 0.04); }
  .btn.danger {
    background: rgba(239, 68, 68, 0.1);
    border-color: rgba(239, 68, 68, 0.35);
    color: #fca5a5;
  }
  .btn.danger:hover { background: rgba(239, 68, 68, 0.18); }
  .btn-row-2 { display: grid; grid-template-columns: 1fr 1fr; gap: 7px; }

  /* Interactive J1962 OBD-II Connector */
  .obd-shell {
    background: #0c0f14;
    border: 1.5px solid var(--border-strong);
    border-radius: 10px 10px 16px 16px;
    padding: 9px;
    display: grid;
    grid-template-columns: repeat(8, 1fr);
    gap: 4px;
  }
  .pin {
    text-align: center;
    padding: 6px 1px;
    border-radius: 5px;
    background: var(--surface);
    border: 1px solid var(--border);
    font-size: 8.5px;
    color: var(--muted);
    cursor: pointer;
    transition: 0.12s ease;
  }
  .pin:hover { border-color: var(--border-strong); color: var(--text); }
  .pin .pnum { font-weight: 700; display: block; font-size: 10px; color: var(--text); margin-bottom: 1px; }
  .pin.active {
    background: var(--green-glow);
    border-color: var(--green);
    color: #34d399;
    box-shadow: 0 0 8px rgba(16, 185, 129, 0.25);
  }
  .pin.active .pnum { color: #34d399; }
  .pin.locked {
    background: var(--accent-glow);
    border-color: var(--accent);
    color: #93c5fd;
  }
  .pin.locked .pnum { color: #93c5fd; }

  .preset-grid { display: grid; grid-template-columns: 1fr 1fr; gap: 6px; }
  .chip {
    background: var(--surface);
    border: 1px solid var(--border);
    color: var(--text);
    border-radius: 7px;
    padding: 7px 9px;
    font-size: 11px;
    font-weight: 600;
    cursor: pointer;
    text-align: left;
    display: flex;
    justify-content: space-between;
    align-items: center;
    transition: 0.12s;
  }
  .chip span.sub { font-size: 9.5px; color: var(--muted); font-family: ui-monospace, SFMono-Regular, Menlo, monospace; }
  .chip:hover { background: var(--surface-2); border-color: var(--border-strong); }
  .chip.active {
    background: var(--accent-glow);
    border-color: var(--accent);
    color: #fff;
  }
  .chip.active span.sub { color: #93c5fd; }

  /* Monitor Log */
  .empty-state {
    flex: 1;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    color: var(--muted);
    font-size: 11.5px;
    text-align: center;
    padding: 24px;
    gap: 6px;
  }
  .log-list { display: flex; flex-direction: column; gap: 5px; flex: 1; overflow-y: auto; }
  .log-item {
    background: rgba(12, 15, 20, 0.75);
    border: 1px solid var(--border);
    border-radius: 7px;
    padding: 7px 9px;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 10px;
    cursor: pointer;
  }
  .log-item:hover { border-color: var(--border-strong); }
  .log-top { display: flex; justify-content: space-between; align-items: center; margin-bottom: 3px; }
  .tag { padding: 1px 5px; border-radius: 4px; font-size: 9px; font-weight: 700; margin-right: 5px; }
  .tag.TX { background: rgba(59, 130, 246, 0.18); color: #60a5fa; }
  .tag.RX { background: rgba(16, 185, 129, 0.18); color: #34d399; }
  .tag.SYS { background: rgba(245, 158, 11, 0.18); color: #fbbf24; }
  .log-det { color: var(--muted); word-break: break-all; line-height: 1.35; }
  .log-hex { display: none; margin-top: 4px; padding-top: 4px; border-top: 1px dashed var(--border); color: #60a5fa; word-break: break-all; font-size: 9.5px; }
  .log-item.expanded .log-hex { display: block; }

  footer {
    padding: 8px 14px;
    border-top: 1px solid var(--border);
    background: rgba(12, 15, 20, 0.6);
    font-size: 10px;
    color: var(--muted);
    display: flex;
    justify-content: space-between;
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  }
</style>
</head>
<body>
<script>if (location.search.includes('embed=1')) document.body.classList.add('embedded');</script>

<div class="popout">
  <div class="hdr">
    <div class="brand">
      <span id="hdr-orb" class="status-orb"></span>
      <div>
        <div class="brand-title" id="hdr-title">VCI Pass-Through</div>
        <div class="brand-sub" id="val-fw">SN — · FW —</div>
      </div>
    </div>
    <span id="mode-badge" class="pill-badge disconnected">Offline</span>
  </div>

  <div class="nav-wrap">
    <div class="segmented" role="tablist">
      <button class="seg-btn active" id="tabbtn-status" onclick="switchTab('status')">Status</button>
      <button class="seg-btn" id="tabbtn-pins" onclick="switchTab('pins')">Pins</button>
      <button class="seg-btn" id="tabbtn-settings" onclick="switchTab('settings')">Settings</button>
      <button class="seg-btn" id="tabbtn-monitor" onclick="switchTab('monitor')">
        Log <span class="count-pill" id="val-fcount">0</span>
      </button>
    </div>
  </div>

  <!-- TAB 1: CONNECTION & LIVE TELEMETRY -->
  <div class="panel active" id="panel-status">

    <!-- STATE A: DISCONNECTED VIEW -->
    <div id="view-disconnected" style="display:flex;flex-direction:column;gap:10px;flex:1">
      <button class="btn primary" id="btn-connect" onclick="api('/api/connect-serial')">Connect</button>
      <div style="display:flex;align-items:center;justify-content:space-between;padding:2px 2px 0">
        <span style="font-size:10.5px;font-weight:600;color:var(--muted);text-transform:uppercase;letter-spacing:0.04em">Adapters</span>
        <button class="btn ghost" style="width:auto;padding:2px 8px;font-size:10.5px" onclick="api('/api/scan')">Rescan</button>
      </div>
      <div id="adapter-list" style="display:flex;flex-direction:column;gap:6px"></div>
      <div id="adapter-empty" class="hidden" style="text-align:center;font-size:11px;color:var(--muted);padding:8px 0">
        No adapters known yet. Pair one below, or Rescan.
      </div>
      <button class="btn ghost" id="btn-pair-connect" onclick="pairAndConnect()">Pair New Adapter…</button>
      <details class="card" style="padding:8px 10px">
        <summary style="font-size:11px;color:var(--muted);cursor:pointer">Serial / cable port (advanced)</summary>
        <div class="card-label" style="margin-top:6px">
          <span>Port</span>
          <span id="port-detect-badge" style="color:var(--green)"></span>
        </div>
        <select id="hdr-port-sel" class="select-clean" onchange="setPort(this.value)"></select>
        <button class="btn hidden" id="btn-direct-serial" style="margin-top:6px" onclick="api('/api/connect-serial')">
          Connect Selected Port
        </button>
      </details>
      <div id="status-banner" class="hidden" style="font-size:11px;padding:8px 10px;border-radius:8px;background:rgba(245,158,11,0.12);border:1px solid rgba(245,158,11,0.35);color:#fcd34d;line-height:1.35"></div>

      <div style="margin-top:auto;display:flex;flex-direction:column;gap:6px">
        <div style="text-align:center;font-size:10.5px;color:var(--muted)">No vehicle plugged in?</div>
        <button class="btn ghost" onclick="api('/api/connect-mock')">
          Start Bench Simulator
        </button>
      </div>
    </div>

    <!-- STATE B: CONNECTED VIEW (Hardware or Bench Sim) -->
    <div id="view-connected" class="hidden" style="display:flex;flex-direction:column;gap:9px;flex:1">
      <div class="card">
        <div class="card-label">
          <span>OBD-II Pin 16 Supply</span>
          <span id="vbatt-state" style="color:var(--green)">Nominal</span>
        </div>
        <div class="hero-row">
          <div class="vbatt-big" id="val-vbatt">--.- V</div>
          <button class="btn ghost" style="width:auto;padding:4px 9px" onclick="api('/api/vbatt')">Refresh</button>
        </div>
        <div class="vbar-track"><div class="vbar-fill" id="vbar-fill"></div></div>
      </div>

      <div class="stat-row">
        <span class="stat-key">Active Channel</span>
        <span class="stat-val" id="val-channel-summary">Idle · Ready for J2534</span>
      </div>

      <div class="stat-row clickable" id="row-pins" onclick="switchTab('pins')" title="Click to configure OBD-II Pin Multiplexer">
        <span class="stat-key">OBD-II Pin Routing</span>
        <span class="stat-val">
          <span id="val-pins-desc">Pins 6+14 (CAN)</span>
          <span id="val-pin-mode" class="pill-badge hardware" style="padding:1px 6px;font-size:9px">AUTO</span>
        </span>
      </div>

      <div class="card" style="padding:10px">
        <div class="card-label" style="margin-bottom:7px">Quick ECU Probes</div>
        <div class="btn-row-2">
          <button class="btn ghost" style="border-color:var(--border-strong);color:var(--text)" onclick="api('/api/quick-test?target=w211_can')">CAN OBD (07E0)</button>
          <button class="btn ghost" id="btn-probe-sprinter" style="border-color:var(--border-strong);color:var(--text)" onclick="api('/api/quick-test?target=sprinter_esp')">K-Line (P11)</button>
        </div>
      </div>

      <details id="other-adapters" class="card" style="padding:8px 10px">
        <summary style="font-size:11px;color:var(--muted);cursor:pointer">Other adapters (<span id="other-count">0</span>)</summary>
        <div id="adapter-list-other" style="display:flex;flex-direction:column;gap:6px;margin-top:8px"></div>
      </details>

      <button class="btn danger" style="margin-top:auto" onclick="api('/api/disconnect')">
        Disconnect Session
      </button>
    </div>
  </div>

  <!-- TAB 3: ELECTRONIC PIN MULTIPLEXER -->
  <div class="panel" id="panel-pins">
    <div class="card" style="padding:10px 12px">
      <div class="card-label" style="margin-bottom:6px">
        <span>J1962 Connector (Click Pin to Lock)</span>
        <strong id="mux-cur-desc" style="color:#34d399;text-transform:none">Pins 6 + 14</strong>
      </div>
      <div class="obd-shell" id="obd-pins"></div>
    </div>

    <div style="display:flex;justify-content:space-between;align-items:center;padding:0 2px">
      <span style="font-size:10.5px;font-weight:600;color:var(--muted);text-transform:uppercase;letter-spacing:0.04em">
        Mercedes / OBD Presets
      </span>
      <button id="btn-unlock-pins" class="btn ghost hidden" style="width:auto;padding:3px 8px;font-size:10px;color:#60a5fa;border-color:rgba(59,130,246,0.4)" onclick="setPin('auto')">
        Unlock (Follow App)
      </button>
    </div>

    <label style="display:flex;gap:6px;align-items:center;font-size:11px;color:var(--muted);padding:2px 2px 6px">
      <input type="checkbox" id="pin-remember"> Remember for this adapter (re-applied on every connect; overrides the application)
    </label>
    <div class="preset-grid" id="pin-buttons">
      <button class="chip" data-pin="0x060E" onclick="setPin('0x060E')">
        <span>CAN High/Low</span><span class="sub">6+14</span>
      </button>
      <button class="chip" data-pin="0x070F" onclick="setPin('0x070F')">
        <span>OBD-II K+L</span><span class="sub">7+15</span>
      </button>
      <button class="chip" data-pin="0x0700" onclick="setPin('0x0700')">
        <span>Engine CDI</span><span class="sub">Pin 7</span>
      </button>
      <button class="chip" data-pin="0x0B00" onclick="setPin('0x0B00')">
        <span>ESP / ABS</span><span class="sub">Pin 11</span>
      </button>
      <button class="chip" data-pin="0x0C00" onclick="setPin('0x0C00')">
        <span>Airbag / SRS</span><span class="sub">Pin 12</span>
      </button>
      <button class="chip" data-pin="0x0D00" onclick="setPin('0x0D00')">
        <span>Shifter EWM</span><span class="sub">Pin 13</span>
      </button>
      <button class="chip" data-pin="0x0100" onclick="setPin('0x0100')">
        <span>Aux K-Line</span><span class="sub">Pin 1</span>
      </button>
      <button class="chip" data-pin="0x0900" onclick="setPin('0x0900')">
        <span>Aux K-Line</span><span class="sub">Pin 9</span>
      </button>
    </div>
  </div>

  <!-- SETTINGS: rendered from /api/options and /api/clients (docs/MANAGER_OPTIONS.md) -->
  <div class="panel" id="panel-settings">
    <div style="font-size:10.5px;font-weight:600;color:var(--muted);text-transform:uppercase;letter-spacing:0.04em;padding:0 2px 6px">Manager</div>
    <div class="card" id="opt-global" style="padding:10px 12px"></div>
    <div style="font-size:10.5px;font-weight:600;color:var(--muted);text-transform:uppercase;letter-spacing:0.04em;padding:12px 2px 6px">Clients &amp; Software Personas</div>
    <div id="opt-clients" style="display:flex;flex-direction:column;gap:9px"></div>
    <div style="font-size:10.5px;font-weight:600;color:var(--muted);text-transform:uppercase;letter-spacing:0.04em;padding:12px 2px 6px">Adapters</div>
    <div id="opt-adapters" style="display:flex;flex-direction:column;gap:9px"></div>
    <div id="opt-error" class="hidden" style="color:#f87171;font-size:11px;padding:6px 2px"></div>
  </div>

  <!-- TAB 3: MONITOR -->
  <div class="panel" id="panel-monitor">
    <div id="monitor-toolbar" class="hidden" style="display:flex;justify-content:space-between;align-items:center">
      <span style="font-size:10.5px;color:var(--muted)">Click any frame to inspect raw hex</span>
      <button class="btn ghost" style="width:auto;padding:3px 8px;font-size:10px" onclick="api('/api/clear-log')">Clear</button>
    </div>
    <div id="monitor-empty" class="empty-state">
      <div style="font-size:20px;opacity:0.4">⇄</div>
      <div>No J2534 RPC traffic recorded yet.</div>
      <div style="font-size:10.5px;opacity:0.75">Frames will stream here automatically when DAS, Xentry, or a probe connects.</div>
    </div>
    <div class="log-list hidden" id="log-body"></div>
  </div>

  <footer>
    <span>Bridge 127.0.0.1:25340</span>
    <span id="ftr-clients">Idle</span>
  </footer>
</div>

<script>
const PIN_SHORT = {
  1:"K", 2:"VPW", 3:"K", 4:"GND", 5:"GND", 6:"CANH", 7:"K", 8:"K",
  9:"K", 10:"PWM", 11:"ESP", 12:"SRS", 13:"EWM", 14:"CANL", 15:"L", 16:"+12V"
};
const PIN_CLICK_MAP = {
  1:"0x0100", 3:"0x0300", 6:"0x060E", 7:"0x0700", 8:"0x0800",
  9:"0x0900", 11:"0x0B00", 12:"0x0C00", 13:"0x0D00", 14:"0x060E", 15:"0x070F"
};
function switchTab(name) {
  ['status','pins','settings','monitor'].forEach(t => {
    document.getElementById('tabbtn-' + t).classList.toggle('active', t === name);
    document.getElementById('panel-' + t).classList.toggle('active', t === name);
  });
  if (name === 'settings') loadOptions();
}

// ---- Settings tab: everything below is generated from /api/options ----
const PIN_PRESETS = [
  ['', 'Follow the application'], ['0x060E', 'CAN 6+14'], ['0x070F', 'OBD K+L 7+15'],
  ['0x0700', 'K-Line pin 7'], ['0x0B00', 'ESP/ABS pin 11'], ['0x0C00', 'Airbag pin 12'],
  ['0x0D00', 'Shifter EWM pin 13'], ['0x0100', 'Aux K pin 1'], ['0x0900', 'Aux K pin 9'],
];
let OPTS = null;
let CLIENTS = null;
function esc(t) { return String(t).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c])); }
async function loadOptions() {
  try { OPTS = await (await fetch('/api/options')).json(); renderOptions(); } catch (e) {}
  try { CLIENTS = await (await fetch('/api/clients')).json(); renderClients(); } catch (e) {}
}
async function setClientPersona(key, persona) {
  const r = await fetch('/api/clients/' + encodeURIComponent(key), {
    method: 'PUT',
    body: JSON.stringify({ persona: persona || null })
  });
  const j = await r.json();
  const err = document.getElementById('opt-error');
  err.classList.toggle('hidden', !j.error);
  err.textContent = j.error || '';
  if (!j.error) { CLIENTS = j; renderClients(); }
}
async function genClientConfig(id, apply, btnEl) {
  const r = await fetch('/api/clients/' + encodeURIComponent(id) + '/generate-config', {
    method: 'POST',
    body: JSON.stringify({ apply: !!apply })
  });
  const j = await r.json();
  const box = btnEl && btnEl.closest('details') ? btnEl.closest('details').querySelector('.cfg-out') : null;
  if (!box) return;
  if (j.error) { box.textContent = 'Error: ' + j.error; box.classList.remove('hidden'); return; }
  box.textContent = (j.files || []).map(f =>
    f.path + (f.wrote ? ' [UPDATED]' : f.exists ? ' [found]' : ' [not on this host]') +
    (f.note ? ' — ' + f.note : '') + '\n' + f.content
  ).join('\n---\n');
  box.classList.remove('hidden');
}
function renderClients() {
  const el = document.getElementById('opt-clients');
  if (!el || !CLIENTS) return;
  const personas = CLIENTS.personas || [];
  el.innerHTML = (CLIENTS.clients || []).map(c => {
    const key = esc(c.key);
    const badge = c.is_standard
      ? '<span style="font-size:10px;color:#34d399">standard</span>'
      : '<span style="font-size:10px;color:#fbbf24">' + esc(c.effective_persona) + ' (' + esc(c.source) + ')</span>';
    const opts = '<option value="" ' + (!c.manual_persona ? 'selected' : '') + '>' +
      (CLIENTS.auto_match_clients ? 'Auto (' + esc(c.recommended_persona) + ')' : 'Default (standard-j2534-2)') +
      '</option>' + personas.map(p =>
        '<option value="' + esc(p.id) + '" ' + (c.manual_persona === p.id ? 'selected' : '') + '>' + esc(p.label) + '</option>'
      ).join('');
    const steps = (c.setup_steps || []).map(s => '<li>' + esc(s) + '</li>').join('');
    const genBtns = c.setup_kind && c.setup_kind.kind === 'das_slave_ini'
      ? '<div style="display:flex;gap:6px;margin-top:6px">' +
          '<button class="btn ghost" style="width:auto;padding:2px 8px;font-size:10.5px" data-key="' + key + '" onclick="genClientConfig(this.dataset.key, false, this)">Preview slave.ini</button>' +
          '<button class="btn primary" style="width:auto;padding:2px 8px;font-size:10.5px" data-key="' + key + '" onclick="genClientConfig(this.dataset.key, true, this)">Apply slave.ini</button>' +
        '</div><pre class="cfg-out hidden" style="margin-top:6px;padding:6px;background:rgba(15,23,42,0.7);border-radius:4px;font-size:10px;overflow-x:auto;white-space:pre-wrap"></pre>'
      : '';
    const setup = (steps || genBtns)
      ? '<details style="margin-top:6px"><summary style="font-size:10.5px;color:var(--muted);cursor:pointer">Setup instructions &amp; config</summary>' +
          (steps ? '<ol style="margin:4px 0 0 16px;padding:0;font-size:10.5px;color:var(--muted)">' + steps + '</ol>' : '') +
          genBtns + '</details>'
      : '';
    return '<div class="card" style="padding:10px 12px">' +
      '<div style="display:flex;justify-content:space-between;align-items:center;gap:8px">' +
        '<div><strong>' + esc(c.label) + '</strong> ' + badge + '</div>' +
        '<select style="max-width:170px" data-key="' + key + '" onchange="setClientPersona(this.dataset.key, this.value)">' + opts + '</select>' +
      '</div>' + setup + '</div>';
  }).join('');
}
async function putOpt(url, obj) {
  const r = await fetch(url, { method: 'PUT', body: JSON.stringify(obj) });
  const j = await r.json();
  const err = document.getElementById('opt-error');
  err.classList.toggle('hidden', !j.error);
  err.textContent = j.error || '';
  await loadOptions();
}
function optRow(def, control, notes) {
  return `<div style="display:flex;gap:10px;align-items:flex-start;padding:6px 0;border-bottom:1px solid rgba(148,163,184,0.12)">
    <div style="flex:1"><div style="font-size:12px">${esc(def.label)}</div>
      <div style="font-size:10.5px;color:var(--muted)">${esc(def.help)}${notes}</div></div>
    <div>${control}</div></div>`;
}
function renderOptions() {
  if (!OPTS) return;
  const schema = OPTS.schema || [];
  const ads = OPTS.adapters || [];
  // Manager (global) options
  document.getElementById('opt-global').innerHTML = schema.filter(d => d.scope === 'global').map(d => {
    const cur = (OPTS.global[d.key] || {});
    const by = cur.overridden_by;
    let control = '';
    if (d.type === 'bool') {
      control = `<input type="checkbox" ${cur.value ? 'checked' : ''} ${by ? 'disabled' : ''}
        onchange="putOpt('/api/options', {'${d.key}': this.checked})">`;
    } else if (d.type === 'bind') {
      const opts = [['last_used', 'Last used adapter']].concat(ads.map(a => [a.mac, a.label + ' ' + a.mac]));
      control = `<select ${by ? 'disabled' : ''} onchange="putOpt('/api/options', {'bind': this.value})">` +
        opts.map(([v, t]) => `<option value="${esc(v)}" ${v === cur.value ? 'selected' : ''}>${esc(t)}</option>`).join('') + `</select>`;
    }
    let notes = '';
    if (by) notes += ` <b style="color:#fbbf24">Set by ${esc(by)}.</b>`;
    if (d.restart) notes += ' Applies after a restart.';
    return optRow(d, control, notes);
  }).join('');
  // Per-adapter options (only those the adapter's capabilities allow)
  document.getElementById('opt-adapters').innerHTML = ads.map(a => {
    const key = encodeURIComponent(a.mac);
    const rows = schema.filter(d => d.scope === 'adapter' && a.options[d.key]).map(d => {
      const cur = a.options[d.key];
      let control = '', notes = '';
      if (d.type === 'bool') {
        control = `<input type="checkbox" ${cur.value ? 'checked' : ''}
          onchange="putOpt('/api/adapters/${key}/options', {'${d.key}': this.checked})">`;
      } else if (d.type === 'pins') {
        const sel = cur.session || cur.value || '';
        control = `<select id="pins-${key}">` + PIN_PRESETS.map(([v, t]) =>
            `<option value="${v}" ${v === sel ? 'selected' : ''}>${esc(t)}</option>`).join('') + `</select>
          <label style="font-size:10.5px;display:block;margin-top:4px"><input type="checkbox" id="rem-${key}" ${cur.value ? 'checked' : ''}> remember</label>
          <button class="btn ghost" style="width:auto;padding:2px 8px;margin-top:4px" onclick="
            const v = document.getElementById('pins-${key}').value;
            putOpt('/api/adapters/${key}/options', {'pin_override': v || null, 'remember': document.getElementById('rem-${key}').checked})">Apply</button>`;
        notes = (cur.value ? ` Remembered: ${esc(cur.value)}.` : '') + (cur.session ? ` Active now: ${esc(cur.session)}.` : '');
      }
      if (d.overrides_app) notes += ' <b style="color:#fbbf24">Overrides the application.</b>';
      return optRow(d, control, notes);
    }).join('');
    const fw = a.firmware ? `<div style="font-size:10.5px;color:var(--muted)">Firmware ${esc(a.firmware.version || '?')} · ${esc(a.firmware.state)}</div>` : '';
    return `<div class="card" style="padding:10px 12px">
      <div style="display:flex;gap:8px;align-items:baseline"><strong>${esc(a.label)}</strong>
        <span style="font-size:10.5px;color:var(--muted)">${esc(a.name)} · ${esc(a.mac)}</span>
        ${a.connected ? '<span style="font-size:10px;color:#34d399">connected</span>' : ''}
        ${OPTS.last_adapter && OPTS.last_adapter.toUpperCase().replace(/-/g, ':') === a.mac.toUpperCase().replace(/-/g, ':') ? '<span style="font-size:10px;color:#60a5fa">last used</span>' : ''}</div>
      ${fw}${rows || '<div style="font-size:10.5px;color:var(--muted);padding-top:6px">No adapter-specific options.</div>'}</div>`;
  }).join('') || '<div style="font-size:11px;color:var(--muted)">No adapters known yet.</div>';
}
function lastSeenText(ms) {
  if (!ms) return 'never';
  const d = Date.now() - ms;
  if (d < 60000) return 'just now';
  if (d < 3600000) return Math.floor(d / 60000) + 'm ago';
  if (d < 86400000) return Math.floor(d / 3600000) + 'h ago';
  return Math.floor(d / 86400000) + 'd ago';
}
function adapterRow(a, action) {
  // Compact row for the 380 px flyout: name, kind, short details, one button.
  const key = encodeURIComponent(a.mac || a.name);
  const n = m => (m || '').toUpperCase().replace(/-/g, ':');
  const last = n(a.mac) && n(a.mac) === n(window.__lastAdapter);
  const details = [a.fw ? 'FW ' + a.fw : '', last ? 'last used' : 'seen ' + lastSeenText(a.last_seen)]
    .filter(Boolean).join(' · ');
  const btn = '<button class="btn primary" style="width:auto;padding:3px 10px;font-size:11px" onclick="connectAdapter(\'' + key + '\')">' + action + '</button>';
  return '<div class="card" style="padding:8px 10px" title="' + (a.mac || a.port || '') + (a.caps ? ' · ' + a.caps : '') + '">' +
    '<div style="display:flex;align-items:center;gap:8px">' +
      '<div style="flex:1;min-width:0">' +
        '<div style="font-size:12px;font-weight:600;white-space:nowrap;overflow:hidden;text-overflow:ellipsis">' + (a.label || a.kind) +
          ' <span style="font-weight:400;color:var(--muted);font-size:10.5px">' + (a.name || '') + '</span></div>' +
        '<div style="font-size:10.5px;color:var(--muted);margin-top:2px">' + details + '</div>' +
      '</div>' + btn +
    '</div></div>';
}
function renderAdapters(st) {
  window.__lastAdapter = st.last_adapter;
  const ad = (Array.isArray(st.adapters) ? st.adapters : []).filter(a => a.mac || a.port);
  // Disconnected: the full list, connect on click.
  const list = document.getElementById('adapter-list');
  document.getElementById('adapter-empty').classList.toggle('hidden', ad.length > 0);
  const all = ad.map(a => adapterRow(a, 'Connect')).join('');
  if (list.innerHTML !== all) list.innerHTML = all;
  // Connected: everything except the active adapter, folded into a drawer.
  const others = ad.filter(a => !a.connected);
  document.getElementById('other-adapters').classList.toggle('hidden', others.length === 0);
  document.getElementById('other-count').textContent = others.length;
  const o = others.map(a => adapterRow(a, 'Switch')).join('');
  const ol = document.getElementById('adapter-list-other');
  if (ol.innerHTML !== o) ol.innerHTML = o;
}
async function connectAdapter(key) {
  await api('/api/connect-adapter?key=' + key);
}
function renderPins(hexStr, isLocked) {
  const v = parseInt(hexStr, 16) || 0;
  const p1 = (v >> 8) & 0xff, p2 = v & 0xff;
  const el = document.getElementById('obd-pins');
  el.innerHTML = '';
  for (let i = 1; i <= 16; i++) {
    const d = document.createElement('div');
    let cls = 'pin';
    if (i === p1 || i === p2) cls += isLocked ? ' locked' : ' active';
    d.className = cls;
    d.innerHTML = `<span class="pnum">${i}</span>${PIN_SHORT[i] || ''}`;
    if (PIN_CLICK_MAP[i]) {
      d.onclick = () => setPin(PIN_CLICK_MAP[i]);
      d.title = 'Lock pin ' + i;
    }
    el.appendChild(d);
  }
}
async function api(path) {
  const r = await fetch(path, { method: 'POST' });
  updateUi(await r.json());
}
async function pairAndConnect() {
  const btn = document.getElementById('btn-pair-connect');
  const sb = document.getElementById('status-banner');
  btn.textContent = 'Scanning & Pairing Bluetooth…';
  btn.disabled = true;
  sb.textContent = 'Scanning Bluetooth Classic for supported VCIs and pairing…';
  sb.classList.remove('hidden');
  try {
    await api('/api/connect-serial?pair=1');
  } finally {
    btn.textContent = 'Pair New Adapter…';
    btn.disabled = false;
  }
}
function setPin(p) {
  const rem = document.getElementById('pin-remember');
  api('/api/pin-override?pins=' + p + (rem && rem.checked ? '&remember=1' : ''));
}
function setPort(p) { api('/api/set-port?port=' + encodeURIComponent(p)); }
function updateUi(st) {
  const isConn = st.mode === 'hardware' || st.mode === 'mock';
  document.getElementById('view-disconnected').classList.toggle('hidden', isConn);
  document.getElementById('view-connected').classList.toggle('hidden', !isConn);

  const kindLabel = st.active_label || 'VCI';
  document.getElementById('hdr-title').textContent = isConn && st.mode !== 'mock' ? kindLabel : 'VCI Bridge';
  const b = document.getElementById('mode-badge');
  b.className = 'pill-badge ' + st.mode;
  b.textContent = st.mode === 'hardware' ? kindLabel + ' Live' : (st.mode === 'mock' ? 'Bench Sim' : 'Offline');
  document.getElementById('hdr-orb').className = 'status-orb ' + st.mode;
  document.getElementById('val-fw').textContent = !isConn ? 'Not connected'
    : st.mode === 'mock' ? 'Bench simulator'
    : 'FW ' + st.fw + (st.serial && st.serial !== 'UNKNOWN' ? ' · SN ' + st.serial : '');

  renderAdapters(st);

  // Port selector & detection state
  const sel = document.getElementById('hdr-port-sel');
  if (sel && Array.isArray(st.ports)) {
    const curHtml = st.ports.map(p => `<option value="${p}" ${p === st.port ? 'selected' : ''}>${p}</option>`).join('');
    if (sel.innerHTML !== curHtml) sel.innerHTML = curHtml;
  }
  document.getElementById('port-detect-badge').textContent = st.ap200_present ? '● Port ready' : '';
  {
    // Adapter-agnostic connect: names the adapter the binding will use.
    const ads = (st.adapters || []).filter(a => a.mac);
    const n = m => (m || '').toUpperCase().replace(/-/g, ':');
    const last = ads.find(a => n(a.mac) === n(st.last_adapter));
    document.getElementById('btn-connect').textContent = last ? 'Connect ' + last.label : 'Connect';
    // Pin routing and pin-specific probes only for adapters with a pin mux.
    const mux = st.pin_mux !== false;
    document.getElementById('row-pins').classList.toggle('hidden', !mux);
    document.getElementById('btn-probe-sprinter').classList.toggle('hidden', !mux);
  }
  document.getElementById('btn-direct-serial').classList.toggle('hidden', !st.ap200_present);
  const sb = document.getElementById('status-banner');
  if (sb) {
    sb.textContent = st.status_banner || '';
    sb.classList.toggle('hidden', !st.status_banner);
  }

  // Connected telemetry
  const volts = st.vbatt_mv ? (st.vbatt_mv / 1000) : 0;
  document.getElementById('val-vbatt').textContent = volts ? volts.toFixed(2) + ' V' : '--.- V';
  const pct = Math.max(0, Math.min(100, ((volts - 11.0) / 3.8) * 100));
  document.getElementById('vbar-fill').style.width = (volts ? pct : 0) + '%';
  document.getElementById('vbatt-state').textContent = volts >= 13.2 ? 'Charging / Nominal' : (volts >= 12.0 ? 'Ignition On' : 'Low / Idle');

  const chSummary = (st.active_proto && st.active_proto !== 'NONE')
    ? `${st.active_proto} · ${(st.active_baud / 1000).toFixed(1).replace('.0','')}k`
    : 'Idle · Ready for J2534';
  document.getElementById('val-channel-summary').textContent = chSummary;

  const isLocked = !!st.pin_override;
  document.getElementById('val-pins-desc').textContent = st.active_pins_desc;
  const pm = document.getElementById('val-pin-mode');
  pm.textContent = isLocked ? 'LOCKED' : 'AUTO';
  pm.className = 'pill-badge ' + (isLocked ? 'mock' : 'hardware');

  document.getElementById('mux-cur-desc').textContent = st.active_pins_desc + (isLocked ? ' (Locked)' : ' (Auto)');
  document.getElementById('btn-unlock-pins').classList.toggle('hidden', !isLocked);
  renderPins(st.active_pins, isLocked);
  // Pin mux is a capability (DeviceProfile.pin_mux), not an adapter name.
  const hasMux = st.pin_mux !== false;
  document.getElementById('tabbtn-pins').classList.toggle('hidden', !hasMux);
  if (!hasMux && !document.getElementById('panel-pins').classList.contains('hidden')
      && document.getElementById('panel-pins').classList.contains('active')) { switchTab('status'); }

  document.querySelectorAll('#pin-buttons .chip').forEach(btn => {
    const dp = btn.getAttribute('data-pin');
    btn.classList.toggle('active', isLocked && dp === st.pin_override);
  });

  // Monitor badge & list
  const fc = document.getElementById('val-fcount');
  fc.textContent = st.total_frames;
  fc.classList.toggle('visible', st.total_frames > 0);

  const hasLogs = Array.isArray(st.logs) && st.logs.length > 0;
  document.getElementById('monitor-empty').classList.toggle('hidden', hasLogs);
  document.getElementById('monitor-toolbar').classList.toggle('hidden', !hasLogs);
  const tb = document.getElementById('log-body');
  tb.classList.toggle('hidden', !hasLogs);
  if (hasLogs) {
    tb.innerHTML = st.logs.map(l => `<div class="log-item" onclick="this.classList.toggle('expanded')">
      <div class="log-top">
        <span><span class="tag ${l.dir}">${l.dir}</span><strong>${l.op}</strong></span>
        <span style="color:var(--muted)">#${l.id} · ${l.ch}</span>
      </div>
      <div class="log-det">${l.detail || 'OK'}</div>
      ${l.hex ? `<div class="log-hex">${l.hex}</div>` : ''}
    </div>`).join('');
  }

  document.getElementById('ftr-clients').textContent = st.clients > 0
    ? `${st.clients} J2534 client(s) · ${st.total_frames} frames`
    : 'Waiting for J2534 client';
}
async function poll() {
  try {
    const r = await fetch('/api/status');
    updateUi(await r.json());
  } catch (e) {}
}
poll();
setInterval(poll, 600);
</script>
</body>
</html>
"#;

/// Start the tray app (vcibridge-tray) next to this binary, or the dev
/// build. It's single-instance: a second launch only forwards `--show`.
fn launch_native_tray(http_addr: &str, show: bool) -> bool {
    let exe = if cfg!(windows) { "vcibridge-tray.exe" } else { "vcibridge-tray" };
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(exe)));
    let candidates = [beside, Some(std::path::PathBuf::from("target/debug").join(exe))];
    let Some(bin) = candidates.into_iter().flatten().find(|p| p.exists()) else {
        return false;
    };
    let mut cmd = Command::new(&bin);
    cmd.env("VCIBRIDGE_GUI_URL", format!("http://{}", http_addr.replacen("0.0.0.0:", "127.0.0.1:", 1)));
    if show {
        cmd.arg("--show");
    }
    match cmd.spawn() {
        Ok(_) => {
            vcibridge::trace::log(format_args!("started tray {}", bin.display()));
            true
        }
        Err(e) => {
            vcibridge::trace::log(format_args!("could not start tray {}: {e}", bin.display()));
            false
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("config") {
        std::process::exit(config_cli::run(&args[1..]));
    }
    if args.iter().any(|a| a == "--stop-running") {
        if let Ok(mut s) = TcpStream::connect_timeout(
            &"127.0.0.1:25341".parse().unwrap(),
            Duration::from_millis(200),
        ) {
            let _ = s.write_all(b"POST /api/shutdown HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
            let _ = s.flush();
            thread::sleep(Duration::from_millis(250));
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            let my_pid = std::process::id();
            let _ = Command::new("taskkill")
                .args(["/F", "/IM", "vcibridge-tray.exe"])
                .creation_flags(0x0800_0000)
                .output();
            let _ = Command::new("taskkill")
                .args(["/F", "/FI", &format!("PID ne {my_pid}"), "/IM", "vcibridge-manager.exe"])
                .creation_flags(0x0800_0000)
                .output();
        }
        return;
    }
    #[cfg(target_os = "windows")]
    if args.iter().any(|a| a == "--post-install") {
        let quiet = args.iter().any(|a| a == "--quiet");
        win32_install::run_post_install_check(quiet);
        return;
    }
    // Windows: the manager's own log by default, separate from the DLL's
    // (C:\ProgramData\vcibridge.log), so a plain shortcut needs no wrapper.
    #[cfg(target_os = "windows")]
    if std::env::var_os("VCIBRIDGE_LOG").is_none() {
        if let Some(pd) = std::env::var_os("ProgramData") {
            let dir = std::path::PathBuf::from(pd).join("VCI Bridge");
            let _ = std::fs::create_dir_all(&dir);
            // Single-threaded here: no other thread reads the environment yet.
            std::env::set_var("VCIBRIDGE_LOG", dir.join("manager.log"));
        }
    }
    // macOS: the standard per-user log folder (Console.app shows it).
    #[cfg(target_os = "macos")]
    if std::env::var_os("VCIBRIDGE_LOG").is_none() {
        if let Some(home) = std::env::var_os("HOME") {
            let dir = std::path::PathBuf::from(home).join("Library/Logs/VCI Bridge");
            let _ = std::fs::create_dir_all(&dir);
            // Single-threaded here: no other thread reads the environment yet.
            std::env::set_var("VCIBRIDGE_LOG", dir.join("manager.log"));
        }
    }
    // Startup / exit lines in the manager log, so "it just went away" is
    // diagnosable (the Windows Start-menu launch that exited silently).
    vcibridge::trace::log(format_args!("manager start v{} args {:?}", env!("CARGO_PKG_VERSION"), args));
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        vcibridge::trace::log(format_args!("manager PANIC: {info}"));
        default_hook(info);
    }));
    // settings.json (migrated from the legacy adapters.json / last_adapter on
    // first run). Precedence: flags / env vars > settings > defaults.
    let (user_settings, migrated) = settings::Settings::load_or_migrate(|| {
        let adapters = load_adapters().iter().map(|a| record_from_info(a, None)).collect();
        (adapters, legacy_last_adapter())
    });
    if migrated {
        // Keep the old files for reference but out of the way.
        let _ = std::fs::rename(adapters_state_path(), adapters_state_path().with_extension("json.migrated"));
        if let Some(d) = settings::settings_dir() {
            let _ = std::fs::rename(d.join("last_adapter"), d.join("last_adapter.migrated"));
        }
    }
    let start_mock = args.iter().any(|a| a == "--mock");
    let start_connect = args.iter().any(|a| a == "--connect") || user_settings.auto_connect;
    let do_pair = args.iter().any(|a| a == "--pair");
    let start_tray = args.iter().any(|a| a == "--tray");
    let listen_all = args.iter().any(|a| a == "--listen-all") || user_settings.listen_all;
    if user_settings.rpc_trace && std::env::var_os("VCIBRIDGE_RPC_TRACE").is_none() {
        // Single-threaded here: no other thread reads the environment yet.
        std::env::set_var("VCIBRIDGE_RPC_TRACE", "1");
    }

    let rpc_addr = std::env::var("VCIBRIDGE_DAEMON").unwrap_or_else(|_| {
        if listen_all {
            "0.0.0.0:25340".into()
        } else {
            DEFAULT_DAEMON_ADDR.into()
        }
    });
    let http_addr = std::env::var("VCIBRIDGE_HTTP").unwrap_or_else(|_| {
        if listen_all {
            "0.0.0.0:25341".into()
        } else {
            DEFAULT_HTTP_ADDR.into()
        }
    });
    let port_path = std::env::var("VCIBRIDGE_PORT").unwrap_or_else(|_| DEFAULT_SERIAL_PORT.into());
    let bt_mac = std::env::var("VCIBRIDGE_MAC").unwrap_or_else(|_| DEFAULT_BT_MAC.into());

    let mut overrides: Vec<(&'static str, String)> = Vec::new();
    if args.iter().any(|a| a == "--connect") {
        overrides.push(("auto_connect", "--connect".into()));
    }
    if args.iter().any(|a| a == "--listen-all") {
        overrides.push(("listen_all", "--listen-all".into()));
    }
    if std::env::var_os("VCIBRIDGE_RPC_TRACE").is_some() && !user_settings.rpc_trace {
        overrides.push(("rpc_trace", "VCIBRIDGE_RPC_TRACE".into()));
    }
    if std::env::var("VCIBRIDGE_ADAPTER").map(|v| !v.trim().is_empty()).unwrap_or(false) {
        overrides.push(("bind", "VCIBRIDGE_ADAPTER".into()));
    }
    let state = Arc::new(Mutex::new(ManagerState::new(port_path, bt_mac, user_settings)));
    state.lock().unwrap().overrides = overrides;
    if migrated {
        state.lock().unwrap().push_log(
            "SYS",
            "SETTINGS".into(),
            "CFG".into(),
            "Created settings.json from the legacy adapters.json / last_adapter files".into(),
            &[],
        );
    }
    state.lock().unwrap().scan_adapters();
    if start_mock {
        state.lock().unwrap().connect_mock();
    } else if start_connect {
        // On a worker thread: on macOS the native RFCOMM link delivers RX on
        // the main run loop, which only starts pumping at the end of main().
        // Connecting here on the main thread would never see a reply.
        let st = state.clone();
        thread::spawn(move || {
            let _ = st.lock().unwrap().connect_serial(do_pair);
        });
    }

    // Background keepalive thread: polls READ_VBATT every 3s when hardware link is idle.
    let ka_state = state.clone();
    thread::spawn(move || loop {
        thread::sleep(Duration::from_secs(3));
        let mut st = ka_state.lock().unwrap();
        let is_hw = match st.mode {
            LinkMode::Serial { .. } => true,
            #[cfg(target_os = "macos")]
            LinkMode::Rfcomm { .. } => true,
            #[cfg(target_os = "windows")]
            LinkMode::WinRfcomm { .. } => true,
            _ => false,
        };
        if is_hw && st.last_activity.elapsed() >= Duration::from_secs(3) {
            let _ = st.send_internal_rpc_quiet(DEVICE_CHANNEL, kind::IOCTL, cmd::IOCTL_READ_VBATT, &[]);
        }
    });

    // If a manager is already running on the RPC port, show its tray flyout
    // (Windows) and exit cleanly instead of failing.
    let rpc_listener = match TcpListener::bind(&rpc_addr) {
        Ok(l) => l,
        Err(e) => {
            vcibridge::trace::log(format_args!("manager exit: RPC port {rpc_addr} busy ({e}); another manager is running"));
            // The tray app is single-instance: this only opens its flyout.
            #[cfg(target_os = "windows")]
            if !args.iter().any(|a| a == "--no-gui") {
                launch_native_tray(&http_addr, true);
            }
            return;
        }
    };
    let http_listener = match TcpListener::bind(&http_addr) {
        Ok(l) => l,
        Err(e) => {
            vcibridge::trace::log(format_args!("manager exit: HTTP port {http_addr} busy ({e})"));
            return;
        }
    };
    vcibridge::trace::log(format_args!("manager listening: RPC {rpc_addr}, HTTP {http_addr}"));

    // Spawn HTTP GUI server
    let http_state = state.clone();
    thread::spawn(move || {
        for stream in http_listener.incoming().flatten() {
            let st = http_state.clone();
            thread::spawn(move || handle_http_client(stream, st));
        }
    });

    println!("vcibridge-manager running:");
    println!("  Web GUI / Control Panel : http://{http_addr}");
    println!("  J2534 Local RPC Bridge  : {rpc_addr}");

    // The tray app (tray/, vcibridge-tray). `--no-tray`: the tray app
    // started us and is the tray already. macOS starts it only with
    // `--tray` (dev runs and scripts stay headless); Windows always, so DAS
    // users get the tray when the DLL starts the manager.
    let no_tray = args.iter().any(|a| a == "--no-tray");
    let show_on_start = !args.iter().any(|a| a == "--no-gui");
    let want_tray = !no_tray && (start_tray || cfg!(target_os = "windows"));
    if want_tray && (cfg!(target_os = "macos") || cfg!(target_os = "windows")) && !launch_native_tray(&http_addr, show_on_start) {
        vcibridge::trace::log(format_args!("vcibridge-tray not found next to the manager or in target/debug; running without a tray"));
    }

    // The RPC accept loop moves to a worker thread on macOS so the main
    // thread can pump its run loop: IOBluetooth's native RFCOMM transport
    // (TopScan) delivers RX on the main dispatch queue, and nothing arrives
    // unless the main thread services it (bgmain pattern, see
    // project/FINDINGS.md F-011).
    let accept_state = state.clone();
    std::thread::spawn(move || {
        for stream in rpc_listener.incoming().flatten() {
            {
                let mut st = accept_state.lock().unwrap();
                st.client_connections += 1;
            }
            let st = accept_state.clone();
            thread::spawn(move || handle_client(stream, st));
        }
    });

    #[cfg(target_os = "macos")]
    {
        let never = std::sync::atomic::AtomicBool::new(false);
        vcibridge::backend::j2534_rpc::rfcomm::pump_main_runloop(&never);
    }
    #[cfg(not(target_os = "macos"))]
    loop {
        thread::sleep(Duration::from_secs(3600));
    }
}

/// `vcibridge-manager config …` (T-048): read and change the manager's
/// options from a shell (headless machines, WinRM, scripts). Uses the same
/// schema and validation as `/api/options`. If a manager is running, it goes
/// through its HTTP API, so the change applies at once and the running
/// manager doesn't overwrite it later; only otherwise it edits
/// settings.json directly.
mod config_cli {
    use super::*;
    use settings::Json;

    const USAGE: &str = "usage:
  vcibridge-manager config list [--json]
  vcibridge-manager config get <key> [--adapter <mac>]
  vcibridge-manager config set <key> <value> [--adapter <mac>] [--remember]

values: true|false (on|off) for switches; last_used or an adapter MAC for
bind; a J1962 pin value (0x070F) or auto for pin_override. --remember keeps
an option that overrides the application (pin_override) for future connects.";

    enum Target {
        Live(String),
        Offline(Box<ManagerState>),
    }

    fn http(addr: &str, method: &str, path: &str, body: &str) -> Result<String, String> {
        let sa: std::net::SocketAddr = addr.parse().map_err(|e| format!("{addr}: {e}"))?;
        let mut s = TcpStream::connect_timeout(&sa, Duration::from_millis(500)).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(10))).ok();
        // One write: the manager reads a request with a single read().
        let req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&buf).into_owned();
        text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).ok_or_else(|| "malformed reply".into())
    }

    fn target() -> Target {
        let addr = std::env::var("VCIBRIDGE_HTTP")
            .unwrap_or_else(|_| DEFAULT_HTTP_ADDR.into())
            .replacen("0.0.0.0:", "127.0.0.1:", 1);
        if http(&addr, "GET", "/api/options", "").is_ok() {
            return Target::Live(addr);
        }
        let (s, _) = settings::Settings::load_or_migrate(|| {
            (load_adapters().iter().map(|a| record_from_info(a, None)).collect(), legacy_last_adapter())
        });
        Target::Offline(Box::new(ManagerState::new(String::new(), String::new(), s)))
    }

    fn options(t: &Target) -> Result<Json, String> {
        let text = match t {
            Target::Live(addr) => http(addr, "GET", "/api/options", "")?,
            Target::Offline(st) => st.options_json(),
        };
        settings::parse(&text).ok_or_else(|| "options are not valid JSON".into())
    }

    fn show(v: Option<&Json>, ty: &str) -> String {
        match v {
            Some(Json::Bool(b)) => b.to_string(),
            Some(Json::Str(s)) => s.clone(),
            Some(Json::Num(n)) => n.to_string(),
            Some(Json::Null) | None if ty == "pins" => "auto".into(),
            _ => "-".into(),
        }
    }

    fn find_adapter<'a>(o: &'a Json, mac: &str) -> Option<&'a Json> {
        match o.get("adapters") {
            Some(Json::Arr(list)) => list.iter().find(|a| a.get("mac").and_then(Json::as_str).map(mac_norm) == Some(mac_norm(mac))),
            _ => None,
        }
    }

    fn parse_value(def: &OptionDef, raw: &str) -> Result<Json, String> {
        match def.ty {
            OptType::Bool => match raw.to_ascii_lowercase().as_str() {
                "true" | "on" | "yes" | "1" => Ok(Json::Bool(true)),
                "false" | "off" | "no" | "0" => Ok(Json::Bool(false)),
                _ => Err(format!("{} takes true or false, not {raw:?}", def.key)),
            },
            OptType::Bind => Ok(Json::Str(raw.to_string())),
            OptType::Pins => Ok(match raw.to_ascii_lowercase().as_str() {
                "auto" | "none" | "off" | "null" => Json::Null,
                _ => Json::Str(raw.to_string()),
            }),
        }
    }

    pub fn run(args: &[String]) -> i32 {
        let mut pos = Vec::new();
        let (mut adapter, mut remember, mut as_json) = (None, false, false);
        let mut it = args.iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--adapter" => adapter = it.next().cloned(),
                "--remember" => remember = true,
                "--json" => as_json = true,
                "-h" | "--help" => {
                    println!("{USAGE}");
                    return 0;
                }
                _ => pos.push(a.as_str()),
            }
        }
        match run_inner(&pos, adapter.as_deref(), remember, as_json) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("error: {e}");
                if e.starts_with("usage") || e.contains("unknown") {
                    eprintln!("{USAGE}");
                }
                2
            }
        }
    }

    fn run_inner(pos: &[&str], adapter: Option<&str>, remember: bool, as_json: bool) -> Result<(), String> {
        let mut t = target();
        let mode = match &t {
            Target::Live(a) => format!("running manager at {a}"),
            Target::Offline(_) => format!(
                "settings.json (no manager running){}",
                settings::settings_dir().map(|d| format!(": {}", d.join("settings.json").display())).unwrap_or_default()
            ),
        };
        let scope = if adapter.is_some() { OptScope::Adapter } else { OptScope::Global };
        let def_for = |key: &str| {
            OPTIONS
                .iter()
                .find(|o| o.key == key && o.scope == scope)
                .ok_or_else(|| format!("unknown {} option {key:?}", if adapter.is_some() { "adapter" } else { "global" }))
        };
        let ty_name = |d: &OptionDef| match d.ty {
            OptType::Bool => "bool",
            OptType::Bind => "bind",
            OptType::Pins => "pins",
        };
        match pos {
            ["list"] => {
                let o = options(&t)?;
                if as_json {
                    println!("{}", o.to_pretty());
                    return Ok(());
                }
                eprintln!("# {mode}");
                println!("global:");
                for d in OPTIONS.iter().filter(|d| d.scope == OptScope::Global) {
                    let cur = o.get("global").and_then(|g| g.get(d.key));
                    let by = cur.and_then(|c| c.get("overridden_by")).and_then(Json::as_str);
                    let note = match (by, d.restart) {
                        (Some(by), _) => format!("  (set by {by} for this run)"),
                        (None, true) => "  (applies after a restart)".into(),
                        _ => String::new(),
                    };
                    println!("  {:<14} {:<20} {}{note}", d.key, show(cur.and_then(|c| c.get("value")), ty_name(d)), d.label);
                }
                if let Some(Json::Arr(list)) = o.get("adapters") {
                    for a in list {
                        let s = |k: &str| a.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                        println!("adapter {} ({} {}):", mac_norm(&s("mac")), s("label"), s("name"));
                        for d in OPTIONS.iter().filter(|d| d.scope == OptScope::Adapter) {
                            let Some(cur) = a.get("options").and_then(|x| x.get(d.key)) else { continue };
                            let mut v = show(cur.get("value"), ty_name(d));
                            if let Some(sess) = cur.get("session").and_then(Json::as_str) {
                                v.push_str(&format!(" (now {sess})"));
                            }
                            println!("  {:<14} {:<20} {}", d.key, v, d.label);
                        }
                        if let Some(fw) = a.get("firmware") {
                            let f = |k: &str| fw.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                            println!("  {:<14} {:<20} read-only", "firmware", format!("{} {}", f("version"), f("state")));
                        }
                    }
                }
                Ok(())
            }
            ["get", key] => {
                let d = def_for(key)?;
                let o = options(&t)?;
                let cur = match adapter {
                    None => o.get("global").and_then(|g| g.get(d.key)).cloned(),
                    Some(mac) => find_adapter(&o, mac)
                        .ok_or_else(|| format!("unknown adapter {mac:?} (see `config list`)"))?
                        .get("options")
                        .and_then(|x| x.get(d.key))
                        .cloned(),
                };
                let cur = cur.ok_or_else(|| {
                    format!("{key} isn't available for this adapter (it needs the {} capability)", d.requires.unwrap_or("?"))
                })?;
                println!("{}", show(cur.get("value"), ty_name(d)));
                if let Some(by) = cur.get("overridden_by").and_then(Json::as_str) {
                    eprintln!("note: set by {by} for this run");
                }
                Ok(())
            }
            ["set", key, value] => {
                let d = def_for(key)?;
                let mut body = vec![(d.key.to_string(), parse_value(d, value)?)];
                if adapter.is_some() && remember {
                    body.push(("remember".into(), Json::Bool(true)));
                }
                let body = Json::Obj(body);
                match (&mut t, adapter) {
                    (Target::Live(addr), _) => {
                        let path = match adapter {
                            None => "/api/options".to_string(),
                            Some(mac) => format!("/api/adapters/{}/options", mac.replace(':', "%3A")),
                        };
                        let reply = http(addr, "PUT", &path, &body.to_pretty())?;
                        if let Some(e) = settings::parse(&reply).as_ref().and_then(|j| j.get("error")).and_then(Json::as_str) {
                            return Err(e.to_string());
                        }
                    }
                    (Target::Offline(st), None) => st.set_global_options(&body)?,
                    (Target::Offline(st), Some(mac)) => st.set_adapter_options(mac, &body)?,
                }
                eprintln!("# {mode}");
                run_inner(&["get", key], adapter, false, false)?;
                if d.restart {
                    eprintln!("note: applies after the manager restarts");
                }
                Ok(())
            }
            _ => Err("usage: config list | get <key> | set <key> <value>".into()),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn values_follow_the_schema_types() {
            let def = |k: &str, sc: OptScope| OPTIONS.iter().find(|o| o.key == k && o.scope == sc).unwrap();
            let g = |k| def(k, OptScope::Global);
            assert_eq!(parse_value(g("rpc_trace"), "on").unwrap(), Json::Bool(true));
            assert_eq!(parse_value(g("rpc_trace"), "FALSE").unwrap(), Json::Bool(false));
            assert!(parse_value(g("rpc_trace"), "maybe").is_err());
            assert_eq!(parse_value(g("bind"), "last_used").unwrap(), Json::Str("last_used".into()));
            let pins = def("pin_override", OptScope::Adapter);
            assert_eq!(parse_value(pins, "auto").unwrap(), Json::Null);
            assert_eq!(parse_value(pins, "0x070F").unwrap(), Json::Str("0x070F".into()));
            // And the manager's own validation accepts what we send.
            assert_eq!(parse_pins_value(&parse_value(pins, "0x070F").unwrap()).unwrap(), Some(0x070F));
        }
    }
}

/// `--post-install` (run by the MSI, scripts/vcibridge-*.wxs): stop older
/// managers, check the DLL + registry entry, point DAS/Xentry at the driver,
/// start the manager (which starts the tray app) and report in a message box.
#[cfg(target_os = "windows")]
mod win32_install {
    use std::ffi::c_void;
    use std::os::windows::process::CommandExt;
    use std::process::Command;
    use std::ptr;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    /// The J2534 registry key name the installers register (and DAS selects).
    const DEVICE_NAME: &str = "VCI Bridge";
    /// This driver's earlier key name, removed if a script install left it.
    const LEGACY_DEVICE_NAME: &str = "VCI Bridge AP200";

    extern "system" {
        fn MessageBoxW(h_wnd: *mut c_void, lp_text: *const u16, lp_caption: *const u16, u_type: u32) -> i32;
    }

    fn wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn run_post_install_check(quiet: bool) {
        // 1. Stop any older running tray / manager instance first (HTTP shutdown, then taskkill).
        if let Ok(mut s) = std::net::TcpStream::connect_timeout(
            &"127.0.0.1:25341".parse().unwrap(),
            std::time::Duration::from_millis(200),
        ) {
            use std::io::Write;
            let _ = s.write_all(b"POST /api/shutdown HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
            let _ = s.flush();
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
        let my_pid = std::process::id();
        let _ = Command::new("taskkill")
            .args(["/F", "/IM", "vcibridge-tray.exe"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let _ = Command::new("taskkill")
            .args(["/F", "/FI", &format!("PID ne {my_pid}"), "/IM", "vcibridge-manager.exe"])
            .creation_flags(CREATE_NO_WINDOW)
            .output();

        // 2. Ensure ProgramData log directory and driver log file are writable by non-admin users.
        if let Some(pd) = std::env::var_os("ProgramData") {
            let pd = std::path::PathBuf::from(pd);
            let data_dir = pd.join("VCI Bridge");
            let dll_log = pd.join("vcibridge.log");
            let _ = std::fs::create_dir_all(&data_dir);
            if !dll_log.exists() {
                let _ = std::fs::File::create(&dll_log);
            }
            let _ = Command::new("icacls")
                .args([dll_log.to_string_lossy().as_ref(), "/grant", "*S-1-5-32-545:(M)"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
            let _ = Command::new("icacls")
                .args([data_dir.to_string_lossy().as_ref(), "/grant", "*S-1-5-32-545:(OI)(CI)(M)"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }

        // 3. Verify DLL exists next to vcibridge-manager.exe and registry key is registered.
        let exe_path = std::env::current_exe().unwrap_or_default();
        let dir = exe_path.parent().unwrap_or(std::path::Path::new("."));
        let dll_path = dir.join("vcibridge.dll");
        let tray_path = dir.join("vcibridge-tray.exe");
        let dll_ok = dll_path.exists();

        let reg_out = Command::new("reg")
            .args([
                "query",
                r"HKLM\SOFTWARE\PassThruSupport.04.04\VCI Bridge",
                "/v",
                "FunctionLibrary",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output();
        let reg_ok = reg_out.map(|o| o.status.success()).unwrap_or(false);
        // A script install from before the rename left "VCI Bridge AP200":
        // remove it so applications don't list this driver twice.
        for view in [r"HKLM\SOFTWARE\PassThruSupport.04.04", r"HKLM\SOFTWARE\WOW6432Node\PassThruSupport.04.04"] {
            let _ = Command::new("reg")
                .args(["delete", &format!(r"{view}\{LEGACY_DEVICE_NAME}"), "/f"])
                .creation_flags(CREATE_NO_WINDOW)
                .output();
        }

        // 4. Configure Mercedes DAS / Xentry PassThru (slave.ini & GlobalUserSettings.properties) if installed.
        // Preserve raw single-byte Latin-1 encoding (umlauts in German comments) and only rewrite if changed.
        for ini_path in [
            r"C:\ProgramData\Mercedes-Benz\config\DAS\caesar\driver\slave.ini",
            r"C:\ProgramData\Mercedes-Benz\config\Xentry\caesar\driver\slave.ini",
        ] {
            if let Ok(bytes) = std::fs::read(ini_path) {
                let mut out: Vec<u8> = Vec::with_capacity(bytes.len() + 32);
                let mut in_partj = false;
                let mut changed = false;
                for raw_line in bytes.split_inclusive(|&b| b == b'\n') {
                    let line_no_eol = raw_line
                        .strip_suffix(b"\r\n")
                        .or_else(|| raw_line.strip_suffix(b"\n"))
                        .unwrap_or(raw_line);
                    let trimmed = line_no_eol
                        .iter()
                        .copied()
                        .skip_while(|b| b.is_ascii_whitespace())
                        .collect::<Vec<u8>>();
                    if trimmed.starts_with(b"[") {
                        in_partj = trimmed
                            .split(|&b| b == b']')
                            .next()
                            .map(|s| s.eq_ignore_ascii_case(b"[PartJ"))
                            .unwrap_or(false);
                    }
                    if in_partj && trimmed.starts_with(b"DeviceName=") {
                        let desired = format!("DeviceName=\"{DEVICE_NAME}\"");
                        if line_no_eol != desired.as_bytes() {
                            changed = true;
                        }
                        out.extend_from_slice(desired.as_bytes());
                        out.extend_from_slice(b"\r\n");
                    } else {
                        out.extend_from_slice(raw_line);
                    }
                }
                if changed {
                    let _ = std::fs::write(ini_path, &out);
                }
            }
        }
        let xentry_props = r"C:\ProgramData\Mercedes-Benz\config\Xentry\GlobalUserSettings.properties";
        if let Ok(text) = std::fs::read_to_string(xentry_props) {
            let mut updated = String::with_capacity(text.len());
            for line in text.lines() {
                if line.starts_with("system.asam.gal.longname.nosim=") {
                    updated.push_str(&format!("system.asam.gal.longname.nosim={DEVICE_NAME}\n"));
                } else if line.starts_with("system.asam.gal.pt.name=") {
                    updated.push_str(&format!("system.asam.gal.pt.name={DEVICE_NAME}\n"));
                } else if line.starts_with("system.asam.gal.pt.vendor=") {
                    updated.push_str("system.asam.gal.pt.vendor=VCI Bridge (unofficial)\n");
                } else {
                    updated.push_str(line);
                    updated.push('\n');
                }
            }
            let _ = std::fs::write(xentry_props, updated);
        }

        // Migrate FORScan's earlier "VCI Bridge AP200" selection to "VCI Bridge".
        if let Ok(entries) = std::fs::read_dir(r"C:\Users") {
            for ent in entries.flatten() {
                let ini = ent.path().join(r"AppData\Roaming\FORScan\settings.ini");
                if let Ok(text) = std::fs::read_to_string(&ini) {
                    let legacy = format!("J2534_SEL={LEGACY_DEVICE_NAME}");
                    if text.contains(&legacy) {
                        let replaced = text.replace(&legacy, &format!("J2534_SEL={DEVICE_NAME}"));
                        let _ = std::fs::write(&ini, replaced);
                    }
                }
            }
        }

        // Quiet / headless installs (e.g. `msiexec /qn` over WinRM) must never
        // spawn a Session-0 tray GUI or block on MessageBoxW.
        if quiet {
            return;
        }

        unsafe {
            let title = wide_nul("VCI Bridge Pass-Thru Installer");
            if dll_ok && reg_ok {
                // Start the native tray app (which starts vcibridge-manager --no-tray).
                if tray_path.exists() {
                    let _ = Command::new(&tray_path)
                        .current_dir(dir)
                        .creation_flags(CREATE_NO_WINDOW)
                        .spawn();
                } else {
                    let _ = Command::new(&exe_path)
                        .current_dir(dir)
                        .creation_flags(CREATE_NO_WINDOW)
                        .spawn();
                }
                let msg = wide_nul(
                    "VCI Bridge J2534 driver & tray installed successfully!\n\n\
                     • SAE J2534-1 / J2534-2 Pass-Thru DLL registered as \"VCI Bridge\"\n\
                     • VCI Bridge tray icon is now running in the notification area\n\
                     • Click the tray icon to select and connect your Bluetooth VCI (AP200, AP2500, or TopScan)",
                );
                // MB_OK | MB_ICONINFORMATION (0x40) | MB_SETFOREGROUND (0x10000)
                let _ = MessageBoxW(ptr::null_mut(), msg.as_ptr(), title.as_ptr(), 0x0001_0040);
            } else {
                let msg = wide_nul(&format!(
                    "VCI Bridge installation verification failed:\n\n\
                     • DLL present ({}) : {}\n\
                     • PassThruSupport.04.04 registry key : {}\n\n\
                     Please re-run the installer as Administrator.",
                    dll_path.display(),
                    dll_ok,
                    reg_ok
                ));
                // MB_OK | MB_ICONERROR (0x10) | MB_SETFOREGROUND (0x10000)
                let _ = MessageBoxW(ptr::null_mut(), msg.as_ptr(), title.as_ptr(), 0x0001_0010);
            }
        }
    }
}

#[cfg(target_os = "windows")]
#[allow(dead_code)]
mod win32_bt {
    use std::ffi::c_void;
    use std::process::Command;
    use std::ptr;

    #[repr(C)]
    #[derive(Copy, Clone, Default)]
    struct SYSTEMTIME {
        w_year: u16,
        w_month: u16,
        w_day_of_week: u16,
        w_day: u16,
        w_hour: u16,
        w_minute: u16,
        w_second: u16,
        w_milliseconds: u16,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct GUID {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    // SerialPortServiceClass_UUID = {00001101-0000-1000-8000-00805F9B34FB}
    const SERIAL_PORT_GUID: GUID = GUID {
        data1: 0x0000_1101,
        data2: 0x0000,
        data3: 0x1000,
        data4: [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB],
    };

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct BLUETOOTH_DEVICE_SEARCH_PARAMS {
        dw_size: u32,
        f_return_authenticated: i32,
        f_return_remembered: i32,
        f_return_unknown: i32,
        f_return_connected: i32,
        f_issue_inquiry: i32,
        c_timeout_multiplier: u8,
        h_radio: *mut c_void,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct BLUETOOTH_DEVICE_INFO {
        dw_size: u32,
        address: u64,
        ul_class_of_device: u32,
        f_connected: i32,
        f_remembered: i32,
        f_authenticated: i32,
        st_last_seen: SYSTEMTIME,
        st_last_used: SYSTEMTIME,
        sz_name: [u16; 248],
    }

    #[repr(C, packed)]
    #[derive(Copy, Clone)]
    struct SOCKADDR_BTH {
        address_family: u16,
        bt_addr: u64,
        service_class_id: GUID,
        port: u32,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct BLUETOOTH_AUTHENTICATION_CALLBACK_PARAMS {
        device_info: BLUETOOTH_DEVICE_INFO,
        auth_method: i32,
        io_capability: i32,
        auth_requirements: i32,
        numeric_or_passkey: u32,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct BLUETOOTH_AUTHENTICATE_RESPONSE {
        bth_address_remote: u64,
        auth_method: i32,
        payload: [u8; 32],
        negative_response: u8,
        _pad: [u8; 3],
    }

    extern "system" {
        fn BluetoothFindFirstDevice(
            pbtsp: *const BLUETOOTH_DEVICE_SEARCH_PARAMS,
            pbtdi: *mut BLUETOOTH_DEVICE_INFO,
        ) -> *mut c_void;
        fn BluetoothFindNextDevice(
            h_find: *mut c_void,
            pbtdi: *mut BLUETOOTH_DEVICE_INFO,
        ) -> i32;
        fn BluetoothFindDeviceClose(h_find: *mut c_void) -> i32;
        fn BluetoothRemoveDevice(p_address: *const u64) -> u32;
        fn BluetoothAuthenticateDeviceEx(
            hwnd_parent_in: *mut c_void,
            h_radio_in: *mut c_void,
            pbtdi_inout: *mut BLUETOOTH_DEVICE_INFO,
            pbt_oob_data: *const c_void,
            authentication_requirement: i32,
        ) -> u32;
        fn BluetoothRegisterForAuthenticationEx(
            pbtdi_in: *const BLUETOOTH_DEVICE_INFO,
            ph_reg_handle_out: *mut *mut c_void,
            pfn_callback_in: unsafe extern "system" fn(
                *mut c_void,
                *mut BLUETOOTH_AUTHENTICATION_CALLBACK_PARAMS,
            ) -> i32,
            pv_param: *mut c_void,
        ) -> u32;
        fn BluetoothUnregisterAuthentication(h_reg_handle: *mut c_void) -> i32;
        fn BluetoothSendAuthenticationResponseEx(
            h_radio_in: *mut c_void,
            pauth_response: *const BLUETOOTH_AUTHENTICATE_RESPONSE,
        ) -> u32;
        fn BluetoothSetServiceState(
            h_radio: *mut c_void,
            pbtdi: *const BLUETOOTH_DEVICE_INFO,
            p_guid_service: *const GUID,
            dw_service_flags: u32,
        ) -> u32;

        fn WSAStartup(w_version_requested: u16, lp_wsa_data: *mut u8) -> i32;
        fn socket(af: i32, sock_type: i32, protocol: i32) -> usize;
        fn connect(s: usize, name: *const SOCKADDR_BTH, namelen: i32) -> i32;
        fn send(s: usize, buf: *const u8, len: i32, flags: i32) -> i32;
        fn recv(s: usize, buf: *mut u8, len: i32, flags: i32) -> i32;
        fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
        fn closesocket(s: usize) -> i32;
        fn WSAGetLastError() -> i32;
    }

    /// Silent SSP Just-Works / Numeric Comparison auto-accept callback so Windows
    /// never pops up the "Add a device" Settings toast when pairing with the AP200.
    unsafe extern "system" fn silent_auth_callback(
        _pv_param: *mut c_void,
        params: *mut BLUETOOTH_AUTHENTICATION_CALLBACK_PARAMS,
    ) -> i32 {
        if params.is_null() {
            return 0;
        }
        let p = &*params;
        let mut resp = BLUETOOTH_AUTHENTICATE_RESPONSE {
            bth_address_remote: p.device_info.address,
            auth_method: p.auth_method,
            payload: [0u8; 32],
            negative_response: 0, // ACCEPT
            _pad: [0u8; 3],
        };
        if p.auth_method == 1 {
            // Legacy PIN fallback ("1234")
            resp.payload[0..4].copy_from_slice(b"1234");
            resp.payload[16] = 4;
        } else {
            // Numeric comparison / passkey value echoed back
            resp.payload[0..4].copy_from_slice(&p.numeric_or_passkey.to_le_bytes());
        }
        let _ = BluetoothSendAuthenticationResponseEx(ptr::null_mut(), &resp);
        1
    }

    pub struct BthSocket(usize);

    impl Drop for BthSocket {
        fn drop(&mut self) {
            unsafe {
                let _ = closesocket(self.0);
            }
        }
    }

    impl BthSocket {
        pub fn send_all(&self, mut data: &[u8]) -> Result<(), String> {
            unsafe {
                while !data.is_empty() {
                    let n = send(self.0, data.as_ptr(), data.len() as i32, 0);
                    if n <= 0 {
                        return Err(format!("RFCOMM send error (WSA {})", WSAGetLastError()));
                    }
                    data = &data[n as usize..];
                }
                Ok(())
            }
        }

        pub fn recv_chunk(&self, buf: &mut [u8]) -> Result<usize, String> {
            unsafe {
                let n = recv(self.0, buf.as_mut_ptr(), buf.len() as i32, 0);
                if n > 0 {
                    Ok(n as usize)
                } else if n == 0 {
                    Err("RFCOMM socket closed".into())
                } else {
                    let err = WSAGetLastError();
                    // 10060 = WSAETIMEDOUT (80 ms SO_RCVTIMEO), 10035 = WSAEWOULDBLOCK, 10004 = WSAEINTR
                    if matches!(err, 10060 | 10035 | 10004) {
                        Ok(0)
                    } else {
                        Err(format!("RFCOMM recv error (WSA {err})"))
                    }
                }
            }
        }
    }

    /// The AP200 connect: names `AP-*` or containing "autel". No pairing
    /// removal: the AP200 keeps its pairing across sessions and power cycles
    /// (FINDINGS F-014 disproved), and removing it would unpair an AP200
    /// that's merely switched off while another adapter is in use.
    pub fn connect_rfcomm_ap200(
        hint_mac: &str,
        allow_inquiry: bool,
    ) -> Result<(BthSocket, String, String), String> {
        let p = &vcibridge::backend::j2534_rpc::AP200_PROFILE;
        connect_rfcomm_named(hint_mac, p.bt_hints, p.label, allow_inquiry, false)
    }

    /// Winsock RFCOMM channel 1 to a paired/discovered device, shared by all
    /// adapters. `name_hints` are lowercase substrings (`^x` = prefix). The
    /// adapter's MAC (`hint_mac`) wins when given. `remove_stale_pairing`
    /// removes the pairing before the retry; it must stay false for the
    /// TopScan, whose pairing is persistent (ISSUES I-001).
    pub fn connect_rfcomm_named(
        hint_mac: &str,
        name_hints: &[&str],
        label: &str,
        allow_inquiry: bool,
        remove_stale_pairing: bool,
    ) -> Result<(BthSocket, String, String), String> {
        let matches = |name: &str| vcibridge::backend::j2534_rpc::bt_name_matches(name, name_hints);
        unsafe {
            let mut wsa = [0u8; 512];
            let _ = WSAStartup(0x0202, wsa.as_mut_ptr());

            // Register silent SSP authentication handler
            let mut h_auth: *mut c_void = ptr::null_mut();
            let _ = BluetoothRegisterForAuthenticationEx(
                ptr::null(),
                &mut h_auth,
                silent_auth_callback,
                ptr::null_mut(),
            );

            // 1. Resolve Bluetooth address & device name (use cached/paired first, inquiry only if needed).
            // No hardcoded fallback address: if nothing matches we report the failure
            // rather than connecting to an arbitrary device.
            let mut target_addr = parse_mac_u64(hint_mac);
            let mut dev_name = String::new();

            for do_inq in [0i32, if allow_inquiry { 1 } else { 0 }] {
                let search = BLUETOOTH_DEVICE_SEARCH_PARAMS {
                    dw_size: std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
                    f_return_authenticated: 1,
                    f_return_remembered: 1,
                    f_return_unknown: 1,
                    f_return_connected: 1,
                    f_issue_inquiry: do_inq,
                    c_timeout_multiplier: 3,
                    h_radio: ptr::null_mut(),
                };
                let mut dev = BLUETOOTH_DEVICE_INFO {
                    dw_size: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
                    address: 0,
                    ul_class_of_device: 0,
                    f_connected: 0,
                    f_remembered: 0,
                    f_authenticated: 0,
                    st_last_seen: SYSTEMTIME::default(),
                    st_last_used: SYSTEMTIME::default(),
                    sz_name: [0u16; 248],
                };
                let h_find = BluetoothFindFirstDevice(&search, &mut dev);
                if !h_find.is_null() {
                    let mut found = false;
                    loop {
                        let nul = dev.sz_name.iter().position(|&c| c == 0).unwrap_or(dev.sz_name.len());
                        let name = String::from_utf16_lossy(&dev.sz_name[..nul]);
                        let addr = dev.address & 0xFFFF_FFFF_FFFF;
                        // An explicit MAC wins; otherwise the first name match.
                        let hit = match target_addr {
                            Some(t) => t == addr,
                            None => matches(&name),
                        };
                        if hit {
                            target_addr = Some(addr);
                            if !name.is_empty() {
                                dev_name = name;
                            }
                            found = true;
                            break;
                        }
                        if BluetoothFindNextDevice(h_find, &mut dev) == 0 {
                            break;
                        }
                    }
                    let _ = BluetoothFindDeviceClose(h_find);
                    if found {
                        break;
                    }
                }
            }

            // 2. Connect Winsock2 AF_BTH (32), SOCK_STREAM (1), BTHPROTO_RFCOMM (3) to channel 1.
            // If first attempt fails with auth/key mismatch, clear stale link key and retry once.
            let Some(target_addr) = target_addr else {
                if !h_auth.is_null() {
                    let _ = BluetoothUnregisterAuthentication(h_auth);
                }
                return Err(format!(
                    "no {label} found: no paired or discovered device matching {name_hints:?} \
                     (set VCIBRIDGE_MAC to its address)"
                ));
            };
            if dev_name.is_empty() {
                dev_name = format!("{label} ({target_addr:012X})");
            }
            for attempt in 0..2 {
                let s = socket(32, 1, 3);
                if s == usize::MAX {
                    if !h_auth.is_null() {
                        let _ = BluetoothUnregisterAuthentication(h_auth);
                    }
                    return Err(format!("AF_BTH socket() failed: WSA {}", WSAGetLastError()));
                }
                let rcv_timeout_ms: u32 = 80;
                let snd_timeout_ms: u32 = 1000;
                let _ = setsockopt(s, 0xFFFF, 0x1006, &rcv_timeout_ms as *const u32 as *const u8, 4);
                let _ = setsockopt(s, 0xFFFF, 0x1005, &snd_timeout_ms as *const u32 as *const u8, 4);

                let sa = SOCKADDR_BTH {
                    address_family: 32,
                    bt_addr: target_addr,
                    service_class_id: GUID {
                        data1: 0,
                        data2: 0,
                        data3: 0,
                        data4: [0; 8],
                    },
                    port: 1,
                };
                if connect(s, &sa, std::mem::size_of::<SOCKADDR_BTH>() as i32) == 0 {
                    if !h_auth.is_null() {
                        let _ = BluetoothUnregisterAuthentication(h_auth);
                    }
                    let mac_hex = format!("{target_addr:012X}");
                    return Ok((BthSocket(s), dev_name, mac_hex));
                }
                let err = WSAGetLastError();
                let _ = closesocket(s);
                if attempt == 0 {
                    // Retry once; for the AP200 only, clear its stored pairing first.
                    if remove_stale_pairing {
                        let _ = BluetoothRemoveDevice(&target_addr);
                    }
                } else {
                    if !h_auth.is_null() {
                        let _ = BluetoothUnregisterAuthentication(h_auth);
                    }
                    return Err(format!(
                        "Bluetooth RFCOMM connect to {dev_name} ({target_addr:012X}) failed (WSA {err})"
                    ));
                }
            }
            if !h_auth.is_null() {
                let _ = BluetoothUnregisterAuthentication(h_auth);
            }
            Err("Bluetooth RFCOMM connect failed".into())
        }
    }

    /// Paired/remembered Bluetooth devices as `(mac, name)`, MAC formatted like
    /// macOS (`02-00-00-00-00-02`), for the shared adapter inventory. No inquiry.
    pub fn paired_devices() -> Vec<(String, String)> {
        enumerate_devices(false)
    }

    /// Paired/remembered *plus* live Classic inquiry (`~3.8 s`) so nearby
    /// unpaired VCIs (e.g. AP2500 with `cod=0x800610` hidden by Windows 11's
    /// default Settings picker) appear directly in VCI Bridge on Rescan.
    pub fn discover_devices() -> Vec<(String, String)> {
        enumerate_devices(true)
    }

    fn enumerate_devices(inquiry: bool) -> Vec<(String, String)> {
        let mut out = Vec::new();
        unsafe {
            let search = BLUETOOTH_DEVICE_SEARCH_PARAMS {
                dw_size: std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
                f_return_authenticated: 1,
                f_return_remembered: 1,
                f_return_unknown: if inquiry { 1 } else { 0 },
                f_return_connected: 1,
                f_issue_inquiry: if inquiry { 1 } else { 0 },
                c_timeout_multiplier: if inquiry { 3 } else { 1 },
                h_radio: ptr::null_mut(),
            };
            let mut dev = BLUETOOTH_DEVICE_INFO {
                dw_size: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
                address: 0,
                ul_class_of_device: 0,
                f_connected: 0,
                f_remembered: 0,
                f_authenticated: 0,
                st_last_seen: SYSTEMTIME::default(),
                st_last_used: SYSTEMTIME::default(),
                sz_name: [0u16; 248],
            };
            let h_find = BluetoothFindFirstDevice(&search, &mut dev);
            if h_find.is_null() {
                return out;
            }
            loop {
                let nul = dev.sz_name.iter().position(|&c| c == 0).unwrap_or(dev.sz_name.len());
                let name = String::from_utf16_lossy(&dev.sz_name[..nul]);
                let a = dev.address & 0xFFFF_FFFF_FFFF;
                let mac = (0..6)
                    .rev()
                    .map(|i| format!("{:02x}", (a >> (8 * i)) & 0xFF))
                    .collect::<Vec<_>>()
                    .join("-");
                out.push((mac, name));
                if BluetoothFindNextDevice(h_find, &mut dev) == 0 {
                    break;
                }
            }
            let _ = BluetoothFindDeviceClose(h_find);
        }
        out
    }

    fn parse_mac_u64(mac_str: &str) -> Option<u64> {
        let hex: String = mac_str.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        if hex.len() == 12 {
            u64::from_str_radix(&hex, 16).ok()
        } else {
            None
        }
    }

    fn find_outgoing_bt_com_port(mac_12hex: &str) -> Option<String> {
        use std::os::windows::process::CommandExt;
        let out = Command::new("reg")
            .args([
                "query",
                r"HKLM\SYSTEM\CurrentControlSet\Enum\BTHENUM",
                "/s",
            ])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .output()
            .ok()?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mac_upper = mac_12hex.to_uppercase();
        let mut in_matching_outgoing_key = false;
        let mut fallback_com: Option<String> = None;

        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("HKEY_LOCAL_MACHINE\\") {
                let upper = trimmed.to_uppercase();
                in_matching_outgoing_key = upper.contains(&mac_upper) && !upper.contains("_C00000000");
            } else if trimmed.starts_with("PortName") {
                if let Some(com) = trimmed.split_whitespace().last() {
                    if com.starts_with("COM") {
                        if in_matching_outgoing_key {
                            return Some(com.to_string());
                        }
                        if fallback_com.is_none() {
                            fallback_com = Some(com.to_string());
                        }
                    }
                }
            }
        }
        fallback_com
    }

    pub fn discover_pair_and_find_com_port(
        hint_mac: &str,
    ) -> Result<(String, String, Option<String>), String> {
        unsafe {
            let target_addr = parse_mac_u64(hint_mac);
            let search = BLUETOOTH_DEVICE_SEARCH_PARAMS {
                dw_size: std::mem::size_of::<BLUETOOTH_DEVICE_SEARCH_PARAMS>() as u32,
                f_return_authenticated: 1,
                f_return_remembered: 1,
                f_return_unknown: 1,
                f_return_connected: 1,
                f_issue_inquiry: 1,
                c_timeout_multiplier: 4,
                h_radio: ptr::null_mut(),
            };
            let mut dev = BLUETOOTH_DEVICE_INFO {
                dw_size: std::mem::size_of::<BLUETOOTH_DEVICE_INFO>() as u32,
                address: 0,
                ul_class_of_device: 0,
                f_connected: 0,
                f_remembered: 0,
                f_authenticated: 0,
                st_last_seen: SYSTEMTIME::default(),
                st_last_used: SYSTEMTIME::default(),
                sz_name: [0u16; 248],
            };

            let h_find = BluetoothFindFirstDevice(&search, &mut dev);
            if h_find.is_null() {
                return Err("No Bluetooth devices found — check Windows Bluetooth & AP200 12V power".into());
            }

            let mut matched: Option<(BLUETOOTH_DEVICE_INFO, String)> = None;
            loop {
                let nul = dev.sz_name.iter().position(|&c| c == 0).unwrap_or(dev.sz_name.len());
                let name = String::from_utf16_lossy(&dev.sz_name[..nul]);
                let addr_match = target_addr.map(|a| a == (dev.address & 0xFFFF_FFFF_FFFF)).unwrap_or(false);
                if name.starts_with("AP-") || name.to_lowercase().contains("autel") || addr_match {
                    let display_name = if name.is_empty() {
                        match target_addr {
                            Some(a) => format!("AP200 ({a:012X})"),
                            None => "Autel AP200".to_string(),
                        }
                    } else {
                        name
                    };
                    matched = Some((dev, display_name));
                    break;
                }
                if BluetoothFindNextDevice(h_find, &mut dev) == 0 {
                    break;
                }
            }
            let _ = BluetoothFindDeviceClose(h_find);

            let (mut target_dev, dev_name) = matched.ok_or_else(|| {
                "VCI adapter not found in Bluetooth range — verify 12V OBD power".to_string()
            })?;

            if target_dev.f_remembered != 0 {
                let _ = BluetoothRemoveDevice(&target_dev.address);
            }
            let _ = BluetoothAuthenticateDeviceEx(
                ptr::null_mut(),
                ptr::null_mut(),
                &mut target_dev,
                ptr::null(),
                0,
            );
            let _ = BluetoothSetServiceState(
                ptr::null_mut(),
                &target_dev,
                &SERIAL_PORT_GUID,
                0x01,
            );

            let mac_hex = format!("{:012X}", target_dev.address & 0xFFFF_FFFF_FFFF);
            std::thread::sleep(std::time::Duration::from_millis(800));
            let com_port = find_outgoing_bt_com_port(&mac_hex);
            Ok((dev_name, mac_hex, com_port))
        }
    }
}

/// How long the manager waits for the adapter's reply to one forwarded
/// request. One table for every adapter: 2.5 s, except Open (600 ms, retried),
/// five-baud init (`10 s`, TopScan answers after ~6.3 s), fast init (`5 s`,
/// matching `lib.rs`), and `WriteMsgs` (honors the caller's `timeout_ms` word
/// with `+1 s` transport headroom, bounded to `2.5 s..30 s`).
fn hw_reply_timeout(req: &Frame) -> Duration {
    if req.kind_or_status == kind::IOCTL && req.opcode == cmd::IOCTL_FIVE_BAUD_INIT_AUTEL {
        j2534_rpc::FIVE_BAUD_REPLY_TIMEOUT
    } else if req.kind_or_status == kind::IOCTL && req.opcode == cmd::IOCTL_FAST_INIT {
        Duration::from_secs(5)
    } else if req.kind_or_status == kind::J2534 && req.opcode == cmd::OPEN {
        // Same as the backend's first Open attempt: both adapters answer in
        // ~40 ms, and the AP200 ignores the first frame after connecting
        // (FINDINGS F-034), which the caller retries.
        Duration::from_millis(600)
    } else if req.kind_or_status == kind::J2534 && req.opcode == cmd::WRITE_MSGS && req.payload.len() >= 8 {
        let caller_ms = u32::from_le_bytes(req.payload[4..8].try_into().unwrap()) as u64;
        Duration::from_millis(caller_ms.saturating_add(1000).clamp(2500, 30_000))
    } else {
        Duration::from_millis(2500)
    }
}

/// Normalised MAC for comparisons: `90-e2-fc-…` and `90:E2:FC:…` compare equal.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_norm(mac: &str) -> String {
    mac.replace('-', ":").to_ascii_uppercase()
}

/// True when macOS reports the device as paired (`blueutil --info`).
#[cfg(target_os = "macos")]
fn bt_is_paired(blueutil: &str, mac: &str) -> bool {
    Command::new(blueutil)
        .args(["--info", mac])
        .output()
        .map(|o| {
            let t = String::from_utf8_lossy(&o.stdout);
            t.contains(", paired") && !t.contains("not paired")
        })
        .unwrap_or(false)
}

impl ManagerState {
    /// Adapters to try for `--connect` / auto-connect. Binds to one adapter:
    /// the one `VCIBRIDGE_ADAPTER` names, else the most recently connected
    /// one (remembered across runs). Never silently switches to a different
    /// adapter; switching is explicit (GUI connect-adapter or the env var),
    /// and that connection becomes the remembered one. Only on a first run
    /// (nothing remembered) are the known adapters tried in turn.
    fn adapter_candidates(&mut self) -> Vec<AdapterInfo> {
        if std::env::var("VCIBRIDGE_ADAPTER").map(|v| !v.trim().is_empty()).unwrap_or(false) {
            return self.preferred_adapter().into_iter().collect();
        }
        self.scan_adapters();
        // settings.json: `bind` = a fixed MAC, or "last_used" (default).
        let bound = match self.settings.bind.as_str() {
            "last_used" | "" => self.settings.last_adapter.clone(),
            mac => Some(mac.to_string()),
        };
        if let Some(mac) = bound {
            if let Some(known) = self.adapters.iter().find(|a| mac_norm(&a.mac) == mac_norm(&mac)) {
                return vec![known.clone()];
            }
            let kind = self
                .settings
                .adapter(&mac)
                .and_then(|r| j2534_rpc::profile_by_name(&r.kind))
                .map(|p| p.name)
                .unwrap_or(AP200_PROFILE.name);
            return vec![AdapterInfo {
                kind,
                name: format!("{kind} {mac}"),
                mac,
                port: String::new(),
                fw: String::new(),
                serial: String::new(),
                caps: caps_of(profile_for(kind)),
                last_seen_ms: 0,
            }];
        }
        // First run: the known adapters in inventory order, minus any the
        // user excluded from auto-connect.
        self.adapters
            .iter()
            .filter(|a| !a.mac.is_empty())
            .filter(|a| self.settings.adapter(&a.mac).map(|r| r.auto_connect).unwrap_or(true))
            .cloned()
            .collect()
    }

    /// Which adapter `--connect` / auto-connect should use. `VCIBRIDGE_ADAPTER`
    /// picks one by kind (`ap200`, `topscan`), MAC, or `kind:MAC` (also for an
    /// adapter that isn't paired yet); otherwise a paired AP200 first, then a
    /// TopScan. Only adapters with a known MAC qualify.
    fn preferred_adapter(&mut self) -> Option<AdapterInfo> {
        self.scan_adapters();
        let want = std::env::var("VCIBRIDGE_ADAPTER").ok().map(|v| v.trim().to_string());
        let with_mac = self.adapters.iter().filter(|a| !a.mac.is_empty());
        // `kind:MAC` names an adapter that isn't paired yet (not in the
        // inventory): connect to that address directly (e.g. a first TopScan
        // connect on Windows, where the RFCOMM connect completes pairing).
        if let Some((k, mac)) = want.as_deref().and_then(|w| w.split_once(':')) {
            let kind = j2534_rpc::profile_by_name(k).map(|p| p.name);
            if let Some(kind) = kind {
                let known = self.adapters.iter().find(|a| mac_norm(&a.mac) == mac_norm(mac)).cloned();
                return Some(known.unwrap_or(AdapterInfo {
                    kind,
                    name: format!("{kind} {mac}"),
                    mac: mac.to_string(),
                    port: String::new(),
                    fw: String::new(),
                    serial: String::new(),
                    caps: caps_of(profile_for(kind)),
                    last_seen_ms: 0,
                }));
            }
        }
        match want.as_deref() {
            Some(w) if !w.is_empty() => {
                let wn = mac_norm(w);
                with_mac
                    .clone()
                    .find(|a| a.kind.eq_ignore_ascii_case(w) || mac_norm(&a.mac) == wn)
                    .cloned()
            }
            _ => with_mac.clone().next().cloned(),
        }
    }

    /// Pair `mac` if macOS doesn't already have it paired (no unpair first,
    /// ISSUES I-014). Used before every macOS RFCOMM connect.
    #[cfg(target_os = "macos")]
    fn ensure_paired(&mut self, mac: &str) -> Result<(), String> {
        let blueutil = if std::path::Path::new("/opt/homebrew/bin/blueutil").exists() {
            "/opt/homebrew/bin/blueutil"
        } else {
            "blueutil"
        };
        let dashed = mac.replace(':', "-");
        if bt_is_paired(blueutil, &dashed) {
            return Ok(());
        }
        let ok = Command::new(blueutil)
            .args(["--pair", &dashed])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok && bt_is_paired(blueutil, &dashed) {
            self.push_log("SYS", "BT_PAIR".into(), "BT".into(), format!("Paired {dashed}"), &[]);
            Ok(())
        } else {
            let msg = format!("Bluetooth pairing with {dashed} failed — is the adapter powered?");
            self.status_banner = msg.clone();
            self.push_log("SYS", "BT_PAIR_ERR".into(), "BT".into(), msg.clone(), &[]);
            Err(msg)
        }
    }
}

/// Adapter kind from a Bluetooth device name (the profiles' `bt_hints`),
/// shared by the macOS and Windows inventories.
fn classify_bt_name(name: &str) -> Option<&'static str> {
    j2534_rpc::profile_for_bt_name(name).map(|p| p.name)
}

/// The device part of an SPP tty path: `/dev/cu.AP-000000000001` -> `AP-000000000001`.
fn port_device_name(port: &str) -> &str {
    let base = port.rsplit('/').next().unwrap_or(port);
    base.strip_prefix("cu.").or_else(|| base.strip_prefix("tty.")).unwrap_or(base)
}

/// Legacy (before settings.json): the `last_adapter` file in the settings
/// directory, `<kind> <mac>`. Read once for migration.
fn legacy_last_adapter() -> Option<String> {
    let p = settings::settings_dir()?.join("last_adapter");
    let text = std::fs::read_to_string(p).ok()?;
    text.split_whitespace().nth(1).map(str::to_string)
}

fn info_from_record(r: &settings::AdapterRecord) -> AdapterInfo {
    let profile = j2534_rpc::profile_by_name(&r.kind).unwrap_or(&AP200_PROFILE);
    AdapterInfo {
        kind: profile.name,
        name: r.name.clone(),
        mac: r.mac.clone(),
        port: r.port.clone(),
        fw: r.fw.clone(),
        serial: r.serial.clone(),
        caps: caps_of(profile), // derived, not stored truth
        last_seen_ms: r.last_seen_ms,
    }
}

fn record_from_info(a: &AdapterInfo, prev: Option<&settings::AdapterRecord>) -> settings::AdapterRecord {
    settings::AdapterRecord {
        kind: a.kind.to_string(),
        name: a.name.clone(),
        mac: a.mac.clone(),
        port: a.port.clone(),
        fw: a.fw.clone(),
        serial: a.serial.clone(),
        caps: a.caps.clone(),
        last_seen_ms: a.last_seen_ms,
        auto_connect: prev.map(|p| p.auto_connect).unwrap_or(true),
        pin_override: prev.and_then(|p| p.pin_override),
        fw_state: prev.map(|p| p.fw_state.clone()).unwrap_or_default(),
    }
}

#[cfg(test)]
mod option_schema_tests {
    use super::*;

    /// Every option is declared once per scope, and every required
    /// capability is one `has_capability` knows (else it would silently hide).
    #[test]
    fn schema_is_consistent() {
        for (i, a) in OPTIONS.iter().enumerate() {
            for b in &OPTIONS[i + 1..] {
                assert!(!(a.key == b.key && a.scope == b.scope), "duplicate option {}", a.key);
            }
            if let Some(cap) = a.requires {
                assert!(
                    j2534_rpc::PROFILES.iter().any(|p| has_capability(p, cap)),
                    "{} requires unknown/unused capability {cap}",
                    a.key
                );
            }
        }
    }

    #[test]
    fn pins_values_parse_and_reject() {
        use settings::Json as J;
        assert_eq!(parse_pins_value(&J::Str("0x070F".into())), Ok(Some(0x070F)));
        assert_eq!(parse_pins_value(&J::Str("auto".into())), Ok(None));
        assert_eq!(parse_pins_value(&J::Null), Ok(None));
        assert!(parse_pins_value(&J::Str("pins 7".into())).is_err());
        assert!(parse_pins_value(&J::Bool(true)).is_err());
    }

    #[test]
    fn lost_link_closes_rpc_client_and_stops_rx_pump() {
        use vcibridge::backend::{BackendError, VciBackend};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let mut st = ManagerState::new(String::new(), String::new(), settings::Settings::default());
        st.connect_mock();
        let state = Arc::new(Mutex::new(st));
        let accept_state = state.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                accept_state.lock().unwrap().client_connections += 1;
                let st = accept_state.clone();
                thread::spawn(move || handle_rpc_client(stream, st));
            }
        });

        let mut backend = j2534_rpc::J2534RpcBackend::default().with_tcp_transport(addr);
        backend.open().unwrap();
        let ch = backend
            .start_channel(j2534_spec::protocol::ISO9141, 0, 10_400)
            .unwrap();
        assert_eq!(state.lock().unwrap().client_connections, 1);

        // Simulate an unexpected RFCOMM drop while the client's RxPump is active.
        let frames_at_drop = {
            let mut g = state.lock().unwrap();
            g.drop_lost_link("RFCOMM recv error (WSA 10054)");
            assert_eq!(g.mode_name(), "disconnected");
            assert_eq!(g.vbatt_mv, 0);
            g.total_frames
        };

        // RxPump's next poll hits the closed manager socket and marks the channel
        // NotConnected instead of timing out every 500 ms forever.
        let deadline = Instant::now() + Duration::from_secs(2);
        let err = loop {
            match backend.receive(ch, 1, Duration::from_millis(50)) {
                Err(BackendError::NotConnected) => break BackendError::NotConnected,
                Err(BackendError::Timeout) if Instant::now() < deadline => continue,
                other => panic!("expected NotConnected after link drop, got {other:?}"),
            }
        };
        assert_eq!(err, BackendError::NotConnected);

        let deadline = Instant::now() + Duration::from_millis(500);
        while state.lock().unwrap().client_connections != 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let g = state.lock().unwrap();
        assert_eq!(g.client_connections, 0);
        // Orphaned READ_MSGS frames after the drop must not increment total_frames.
        assert_eq!(g.total_frames, frames_at_drop);
    }

    #[test]
    fn consecutive_timeout_threshold_drops_dead_link() {
        let mut st = ManagerState::new(String::new(), String::new(), settings::Settings::default());
        st.connect_mock();
        // Single F-034-style timeout must not tear down the link.
        st.record_hw_timeout(false, "RFCOMM VCI timeout");
        assert_eq!(st.mode_name(), "mock");
        assert_eq!(st.consecutive_hw_timeouts, 1);

        // Any valid reply clears the streak.
        let _ = st.send_internal_rpc_quiet(DEVICE_CHANNEL, kind::IOCTL, cmd::IOCTL_READ_VBATT, &[]);
        assert_eq!(st.consecutive_hw_timeouts, 0);

        // Two consecutive keepalive timeouts drop the link.
        st.record_hw_timeout(true, "RFCOMM VCI timeout");
        assert_eq!(st.mode_name(), "mock");
        st.record_hw_timeout(true, "RFCOMM VCI timeout");
        assert_eq!(st.mode_name(), "disconnected");
    }

    #[test]
    fn topscan_manager_forwards_j1962_pins_without_ffff0000_and_supports_override() {
        let mut st = ManagerState::new(String::new(), String::new(), settings::Settings::default());
        st.connect_mock();
        st.profile = &j2534_rpc::TOPSCAN_PROFILE;
        st.active_kind = j2534_rpc::TOPSCAN_PROFILE.name;

        // 1. Normal J2534-2 MS-CAN connect + J1962_PINS=0x030B must NOT add 0xFFFF_0000 on TopScan.
        let ch = 0x83EE_7DE0u32;
        let mut conn = Vec::new();
        conn.extend_from_slice(&j2534_spec::protocol::ISO15765_PS.to_le_bytes());
        conn.extend_from_slice(&0u32.to_le_bytes());
        conn.extend_from_slice(&125_000u32.to_le_bytes());
        st.handle_rpc_frame(&Frame {
            req_id: 1,
            channel_id: ch,
            kind_or_status: kind::J2534,
            opcode: cmd::CONNECT,
            payload: conn,
        })
        .unwrap();

        let mut cfg = Vec::new();
        cfg.extend_from_slice(&1u32.to_le_bytes());
        cfg.extend_from_slice(&j2534_spec::config::J1962_PINS.to_le_bytes());
        cfg.extend_from_slice(&0x030Bu32.to_le_bytes());
        st.handle_rpc_frame(&Frame {
            req_id: 2,
            channel_id: ch,
            kind_or_status: kind::IOCTL,
            opcode: cmd::IOCTL_SET_CONFIG,
            payload: cfg,
        })
        .unwrap();
        assert_eq!(st.active_pins, 0x030B);
        let last_tx = st.logs.iter().rev().find(|l| l.dir == "TX").unwrap();
        assert!(
            last_tx.detail.contains("0x030B") && !last_tx.detail.contains("0xFFFF030B"),
            "unexpected SET_CONFIG detail on TopScan: {}",
            last_tx.detail
        );

        // 2. With pin_override locked to 0x0B00, a plain ISO14230 (4) Connect upgrades to 0x8003 + 0x0B00.
        st.apply_pin_override_now(Some(0x0B00), false);
        let ch2 = 0x83EE_7DE1u32;
        let mut conn2 = Vec::new();
        conn2.extend_from_slice(&j2534_spec::protocol::ISO14230.to_le_bytes());
        conn2.extend_from_slice(&0x1000u32.to_le_bytes());
        conn2.extend_from_slice(&10_400u32.to_le_bytes());
        st.handle_rpc_frame(&Frame {
            req_id: 3,
            channel_id: ch2,
            kind_or_status: kind::J2534,
            opcode: cmd::CONNECT,
            payload: conn2,
        })
        .unwrap();
        assert_eq!(st.active_protocol, j2534_spec::protocol::ISO14230_PS);
        assert_eq!(st.active_channel_pinned, Some(0x0B00));
    }

    #[test]
    fn hw_reply_timeout_honors_fast_init_and_write_msgs_timeout() {
        let fast_init = Frame {
            req_id: 1,
            channel_id: 1,
            kind_or_status: kind::IOCTL,
            opcode: cmd::IOCTL_FAST_INIT,
            payload: Vec::new(),
        };
        assert_eq!(hw_reply_timeout(&fast_init), Duration::from_secs(5));

        let mut wm_payload = Vec::new();
        wm_payload.extend_from_slice(&1u32.to_le_bytes());
        wm_payload.extend_from_slice(&6000u32.to_le_bytes());
        let wm_6s = Frame {
            req_id: 2,
            channel_id: 1,
            kind_or_status: kind::J2534,
            opcode: cmd::WRITE_MSGS,
            payload: wm_payload,
        };
        assert_eq!(hw_reply_timeout(&wm_6s), Duration::from_secs(7));

        let mut wm_huge_payload = Vec::new();
        wm_huge_payload.extend_from_slice(&1u32.to_le_bytes());
        wm_huge_payload.extend_from_slice(&60_000u32.to_le_bytes());
        let wm_huge = Frame {
            req_id: 3,
            channel_id: 1,
            kind_or_status: kind::J2534,
            opcode: cmd::WRITE_MSGS,
            payload: wm_huge_payload,
        };
        assert_eq!(hw_reply_timeout(&wm_huge), Duration::from_secs(30));
    }

    #[test]
    fn client_persona_resolution_and_das_config_preview() {
        let mut st = ManagerState::new(String::new(), String::new(), settings::Settings::default());
        assert!(st.settings.auto_match_clients);

        // 1. Auto-match enabled: DAS32R2.exe -> das-partj.
        let r1 = settings::parse(&st.resolve_client_api(Some("DAS32R2.exe"), None, false)).unwrap();
        assert_eq!(r1.get("client_key").unwrap().as_str(), Some("mercedes-das"));
        assert_eq!(r1.get("source").unwrap().as_str(), Some("auto"));
        assert_eq!(
            r1.get("persona").unwrap().get("id").unwrap().as_str(),
            Some("das-partj")
        );

        // 2. Disable auto_match_clients -> DAS32R2.exe gets strict standard-j2534-2.
        st.settings.auto_match_clients = false;
        let r2 = settings::parse(&st.resolve_client_api(Some("DAS32R2.exe"), None, false)).unwrap();
        assert_eq!(r2.get("source").unwrap().as_str(), Some("default"));
        assert_eq!(
            r2.get("persona").unwrap().get("id").unwrap().as_str(),
            Some("standard-j2534-2")
        );

        // 3. Manual override beats disabled auto_match.
        st.settings.upsert_client("mercedes-das", "Mercedes DAS / Xentry", 0).persona =
            Some("openport-2.0".into());
        let r3 = settings::parse(&st.resolve_client_api(Some("DAS32R2.exe"), None, false)).unwrap();
        assert_eq!(r3.get("source").unwrap().as_str(), Some("manual"));
        assert_eq!(
            r3.get("persona").unwrap().get("id").unwrap().as_str(),
            Some("openport-2.0")
        );

        // 4. Preview DAS slave.ini config generation.
        let cfg = settings::parse(&st.generate_client_config("mercedes-das", false).unwrap()).unwrap();
        let files = cfg.get("files").unwrap().as_arr().unwrap();
        assert!(!files.is_empty());
        assert!(files[0]
            .get("content")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("DeviceName=\"VCI Bridge\""));

        // 5. Verified catalog import merges new persona cleanly and rejects bad SHA-256.
        let custom_cat = r#"{"schema_version":1,"catalog_version":"1.1.0","personas":[{"id":"custom-test","version":"1.0.0","label":"Custom Test"}],"clients":[]}"#;
        let digest = vcibridge::profiles::sha256_hex(custom_cat.as_bytes());
        let bad_req = format!("{{\"sha256\":\"deadbeef\",\"catalog\":{}}}", settings::Json::Str(custom_cat.into()).to_compact());
        assert!(st.import_profiles_catalog(&bad_req, false).is_err());
        let ok_req = format!("{{\"sha256\":\"{digest}\",\"catalog\":{}}}", settings::Json::Str(custom_cat.into()).to_compact());
        st.import_profiles_catalog(&ok_req, false).unwrap();
        assert!(st.catalog.persona("custom-test").is_some());

        // 6. HTTP reader handles >4KB full catalog payloads split across TCP reads (audit H-4).
        let big_body = st.catalog.to_json().to_pretty();
        assert!(big_body.len() > 4096, "expected >4KB catalog body");
        let hdr = format!(
            "POST /api/profiles/import HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: {}\r\n\r\n",
            big_body.len()
        );
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let h_body = big_body.clone();
        let sender = std::thread::spawn(move || {
            let mut tx = std::net::TcpStream::connect(addr).unwrap();
            tx.write_all(hdr.as_bytes()).unwrap();
            tx.flush().unwrap();
            std::thread::sleep(Duration::from_millis(10));
            tx.write_all(h_body.as_bytes()).unwrap();
            tx.flush().unwrap();
        });
        let (mut rx, _) = listener.accept().unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let full = read_http_request(&mut rx).unwrap();
        sender.join().unwrap();
        let (_, parsed_body) = full.split_once("\r\n\r\n").unwrap();
        assert_eq!(parsed_body, big_body);
    }

    /// T-079 end-to-end: desktop TCP `:25340` auto-detects normalized
    /// `passthru::wire` sessions, resolves client personas (`DAS32R2.exe` ->
    /// `das-partj`, `FORScan.exe` -> `standard-j2534-2`), enforces engine
    /// `pin_override`, and roundtrips OBD-II PID 0x0C cleanly.
    #[test]
    fn manager_serves_normalized_j2534_session_with_persona_and_pin_override() {
        use passthru::client::Session;
        use passthru::wire::{self, Param, WireMsg};

        let mut st = ManagerState::new(String::new(), String::new(), settings::Settings::default());
        st.connect_mock();
        let state = Arc::new(Mutex::new(st));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        // 1. DAS32R2.exe auto-matches `das-partj`: empty ReadMsgs(Timeout=30) -> ERR_BUFFER_EMPTY (0x10),
        //    and legacy 0xFFFF_0B00 J1962_PINS is accepted and normalized to 0x0000_0B00.
        let st1 = state.clone();
        let server1 = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            handle_client(sock, st1);
            listener
        });
        let tcp1 = TcpStream::connect(addr).unwrap();
        let s1 = Session::handshake(tcp1, "DAS32R2.exe").unwrap();
        assert_eq!(s1.implementer, vcibridge::session::IMPLEMENTER);
        let dev1 = s1.open("").unwrap();
        let ch1 = s1.connect(dev1, j2534_spec::protocol::ISO15765, 0, 500_000).unwrap();
        let (st_empty, msgs) = s1.read_msgs(ch1, 1, 30);
        assert_eq!(st_empty, j2534_spec::status::ERR_BUFFER_EMPTY);
        assert!(msgs.is_empty());
        assert!(s1
            .ioctl(
                ch1,
                wire::ioctl::SET_CONFIG,
                &Param::ConfigList(vec![(j2534_spec::config::J1962_PINS, 0xFFFF_0B00)])
            )
            .is_ok());
        // OBD-II PID 0C roundtrip over TCP session.
        let req = WireMsg {
            protocol_id: j2534_spec::protocol::ISO15765,
            data: vec![0, 0, 7, 0xDF, 0x02, 0x01, 0x0C],
            ..Default::default()
        };
        assert_eq!(s1.write_msgs(ch1, &[req], 500), (0, 1));
        let (rrc, rx) = s1.read_msgs(ch1, 1, 500);
        assert_eq!(rrc, 0);
        assert_eq!(&rx[0].data[4..6], &[0x41, 0x0C]);
        drop(s1);
        let listener = server1.join().unwrap();

        // 2. FORScan.exe gets strict `standard-j2534-2`: empty ReadMsgs(Timeout=30) -> ERR_TIMEOUT (0x09),
        //    and non-zero upper bits on J1962_PINS -> ERR_INVALID_IOCTL_VALUE (0x05).
        let st2 = state.clone();
        let server2 = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            handle_client(sock, st2);
        });
        let tcp2 = TcpStream::connect(addr).unwrap();
        let s2 = Session::handshake(tcp2, "FORScan.exe").unwrap();
        let dev2 = s2.open("").unwrap();
        let ch2 = s2.connect(dev2, j2534_spec::protocol::ISO15765, 0, 500_000).unwrap();
        let (st_empty2, _) = s2.read_msgs(ch2, 1, 30);
        assert_eq!(st_empty2, j2534_spec::status::ERR_TIMEOUT);
        assert_eq!(
            s2.ioctl(
                ch2,
                wire::ioctl::SET_CONFIG,
                &Param::ConfigList(vec![(j2534_spec::config::J1962_PINS, 0xFFFF_0B00)])
            ),
            Err(j2534_spec::status::ERR_INVALID_IOCTL_VALUE)
        );
        // Live engine pin_override updates the channel cleanly.
        vcibridge::engine::set_pin_override(Some(0x030B));
        match s2.ioctl(
            ch2,
            wire::ioctl::GET_CONFIG,
            &Param::ConfigList(vec![(j2534_spec::config::J1962_PINS, 0)]),
        ) {
            Ok(Param::ConfigList(v)) => assert_eq!(v, vec![(j2534_spec::config::J1962_PINS, 0x030B)]),
            other => panic!("unexpected GET_CONFIG reply: {other:?}"),
        }
        vcibridge::engine::set_pin_override(None);
        drop(s2);
        server2.join().unwrap();
        vcibridge::engine::uninstall_backend();
    }
}
