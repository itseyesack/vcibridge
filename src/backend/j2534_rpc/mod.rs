//! Shared J2534-RPC backend (Autel AP200 / AP2500, Topdon TopScan):
//! Bluetooth RFCOMM / serial / stream transport + verified J2534 RPC wire codec.
//!
//! # Wire Protocol (verified from live btsnoop capture on Mercedes Sprinter, 2026-11-07)
//!
//! Every frame over RFCOMM (DLCI 2 / SCN 1, SPP UUID `00001101-...`) consists of:
//!
//! 1. **16-byte Outer Transport Header (`0..16`)**:
//!    * `0..4`:   `magic` = `0xAAAA_5555` LE (`[0x55, 0x55, 0xAA, 0xAA]`)
//!    * `4..8`:   `total_len: u32` LE (entire frame size in bytes, minimum 40)
//!    * `8..12`:  `req_id: u32` LE (request token chosen by host, echoed in VCI reply)
//!    * `12..16`: `hdr_sum: u32` LE = `0xAAAA_5555u32.wrapping_add(total_len).wrapping_add(req_id)`
//!
//! 2. **20-byte Inner J2534 RPC Header (`16..36`)**:
//!    * `16..20`: `body_len: u32` LE = `total_len - 20`
//!    * `20..24`: `req_id: u32` LE (repeated request token)
//!    * `24..28`: `channel_id: u32` LE (`0xFFFF_FFFF` for device-wide calls, or channel handle)
//!    * `28..32`: `kind_or_status: u32` LE:
//!      - TX: `0` = J2534 function call, `1` = `PassThruIoctl`
//!      - RX: J2534 `Status` return code (`0` = `STATUS_NOERROR`, `0x10` = `ERR_BUFFER_EMPTY`, etc.)
//!    * `32..36`: `opcode: u32` LE:
//!      - TX (`kind == 0`): `2` = `Connect`, `3` = `Disconnect`, `4` = `ReadMsgs`,
//!        `5` = `WriteMsgs`, `6` = `StartPeriodicMsg`, `7` = `StopPeriodicMsg`,
//!        `8` = `StartMsgFilter`, `9` = `StopMsgFilter`, `0x0B` = `ReadVersion`
//!      - TX (`kind == 1`): J2534 `IoctlID` (`1` = `GET_CONFIG`, `2` = `SET_CONFIG`,
//!        `3` = `READ_VBATT`, `4` = `FIVE_BAUD_INIT`, `5` = `FAST_INIT`,
//!        `7` = `CLEAR_TX_BUFFER`, `8` = `CLEAR_RX_BUFFER`, `9` = `CLEAR_PERIODIC_MSGS`,
//!        `0x0A` = `CLEAR_MSG_FILTERS`)
//!      - RX: `0`
//!
//! 3. **RPC Arguments / Payload (`36..total_len-4`)**:
//!    * Command-specific 32-bit LE words and/or 4-byte-aligned serialized `PASSTHRU_MSG` records.
//!
//! 4. **4-byte Trailer (`total_len-4..total_len`)**:
//!    * `crc32c_ap200(&frame[16..total_len-4])` as `u32` LE — Castagnoli CRC32-C
//!      (reflected polynomial `0x82F6_3B78`) with **`init = 0x0000_0000, xorout = 0x0000_0000`**.

use super::{BackendChannel, BackendError, BackendInfo, BackendResult, Msg, VciBackend};

#[cfg(target_os = "macos")]
pub mod rfcomm;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Serial port the AP200 SPP link is bound to.
///
/// Override with `VCIBRIDGE_PORT` (e.g. `COM5`, `/dev/rfcomm0`,
/// `/dev/tty.AP200-XXXXXXXX`).
pub fn port_path() -> Option<PathBuf> {
    if let Ok(p) = std::env::var("VCIBRIDGE_PORT") {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    serial2::SerialPort::available_ports()
        .ok()
        .and_then(|ports| {
            ports.into_iter().find(|p| {
                let n = p.to_string_lossy().to_lowercase();
                // The AP200 advertises as `AP-<serial>` (e.g. AP-000000000001).
                n.contains("/cu.ap-") || n.contains("/tty.ap-") || n.contains("ap200")
                    || n.contains("autel") || n.contains("maxidas")
            })
        })
}

/// Default localhost TCP address for the `vcibridge-manager` Connection Manager bridge.
pub const DEFAULT_DAEMON_ADDR: &str = "127.0.0.1:25340";

/// Address of the local Connection Manager daemon (`VCIBRIDGE_DAEMON`, or `127.0.0.1:25340`).
/// Set `VCIBRIDGE_DAEMON=off` to bypass the daemon and open the serial port directly.
pub fn daemon_addr() -> Option<String> {
    match std::env::var("VCIBRIDGE_DAEMON") {
        Ok(v) if v.eq_ignore_ascii_case("off") || v == "0" => None,
        Ok(v) if !v.is_empty() => Some(v),
        _ => Some(DEFAULT_DAEMON_ADDR.to_string()),
    }
}

/// The serial number reported by the connected (or last-known) device.
///
/// The real serial is learned from `GET_DEVICE_INFO` once a device attaches;
/// this placeholder is only what's shown before that succeeds. Override with
/// `VCIBRIDGE_SERIAL` to label a specific unit in logs and `ReadVersion`.
pub fn device_serial() -> String {
    std::env::var("VCIBRIDGE_SERIAL").unwrap_or_else(|_| "UNKNOWN".into())
}

// ---------------------------------------------------------------------------
// Wire format (verified against live AP200 capture)
// ---------------------------------------------------------------------------

/// 4-byte outer frame magic (`[0x55, 0x55, 0xAA, 0xAA]` = `0xAAAA_5555` LE).
pub const FRAME_MAGIC: [u8; 4] = [0x55, 0x55, 0xAA, 0xAA];
pub const FRAME_MAGIC_U32: u32 = 0xAAAA_5555;
pub const DEVICE_CHANNEL: u32 = 0xFFFF_FFFF;

/// How long to wait for the five-baud init reply (ioctl `0x10000`), for every
/// adapter. The TopScan answers ~6.3 s after the request (both inits in the
/// vendor EOBD capture: 6.25 s and 6.29 s); the AP200 answers sooner, so one
/// shared bound covers both.
pub const FIVE_BAUD_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// Link keepalive policy, shared by every adapter and transport that owns the
/// hardware link directly (the manager applies the same policy to its own
/// link): send `READ_VBATT` once the link has been idle this long. It goes
/// through the same turn lock as application requests, so it never overlaps
/// one. This mirrors the proven AP200 path: Autel's app and DAS poll
/// `READ_VBATT` every 2-3 s and never overlap requests.
pub const LINK_KEEPALIVE_IDLE: Duration = Duration::from_secs(3);
pub const MIN_FRAME_LEN: usize = 40;

/// Verified `PassThruOpen` handshake payload (`"J2534-1:MAXI FLASH\0\0"` + `0x66669999` LE).
pub const OPEN_HANDSHAKE_TX: [u8; 24] = [
    0x4A, 0x32, 0x35, 0x33, 0x34, 0x2D, 0x31, 0x3A, 0x4D, 0x41, 0x58, 0x49, 0x20, 0x46, 0x4C, 0x41,
    0x53, 0x48, 0x00, 0x00, 0x99, 0x99, 0x66, 0x66,
];

/// Map a caller's J2534-1 or J2534-2 `ProtocolID` onto its `_PS` (pin-switched)
/// wire `ProtocolID` where supported (`0x8000..0x8012`).
pub fn wire_protocol_id_ps(protocol_id: u32) -> u32 {
    use j2534_spec::protocol as p;
    match protocol_id {
        p::J1850VPW | p::J1850VPW_PS => p::J1850VPW_PS,       // 0x8000
        p::J1850PWM | p::J1850PWM_PS => p::J1850PWM_PS,       // 0x8001
        p::ISO9141 | p::ISO9141_PS => p::ISO9141_PS,          // 0x8002
        p::ISO14230 | p::ISO14230_PS => p::ISO14230_PS,       // 0x8003
        p::CAN | p::CAN_PS => p::CAN_PS,                      // 0x8004
        p::ISO15765 | p::ISO15765_PS => p::ISO15765_PS,       // 0x8005
        p::CAN_FD_PS_ALT => p::FD_CAN_PS,                     // 0x8011
        p::ISO15765_FD_PS_ALT => p::FD_ISO15765_PS,           // 0x8012
        other => other,
    }
}

/// Map a caller's J2534-1 or J2534-2 `ProtocolID` onto the AP200's wire `ProtocolID`
/// (verified from W211 EOBD, Sprinter captures, and AP2500 SRAM table `0x20000034`).
pub fn wire_protocol_id(protocol_id: u32) -> u32 {
    use j2534_spec::protocol as p;
    match protocol_id {
        p::J1850VPW | p::J1850VPW_PS => p::J1850VPW,
        p::J1850PWM | p::J1850PWM_PS => p::J1850PWM,
        p::ISO9141 | p::ISO9141_PS => p::ISO9141_PS,         // 0x8002
        p::ISO14230 | p::ISO14230_PS => p::ISO14230_PS,       // 0x8003
        p::CAN | p::CAN_PS => p::CAN_PS,                     // 0x8004
        p::ISO15765 | p::ISO15765_PS => p::ISO15765_PS,       // 0x8005
        p::CAN_FD_PS_ALT => p::FD_CAN_PS,                     // 0x8011
        p::ISO15765_FD_PS_ALT => p::FD_ISO15765_PS,           // 0x8012
        other => other,
    }
}

/// Identity wire `ProtocolID` mapping (TopScan, FINDINGS F-065/F-066): plain
/// J2534-1 IDs (`1..6`) auto-bind default OBD pins in firmware `Connect`, while
/// J2534-2 `_PS` IDs (`0x8000..0x8012`) leave the hardware driver unbound until
/// `SET_CONFIG(J1962_PINS = 0x8001)` selects `CAN0`/`CAN1`/SW-CAN/FT-CAN/CAN-FD
/// or muxed K-line. Alternate vendor CAN-FD IDs (`0x1000C`/`0x1000D`) normalize
/// to `0x8012`/`0x8011` (`0x08042262`/`0x08041892`).
pub fn wire_protocol_id_identity(protocol_id: u32) -> u32 {
    use j2534_spec::protocol as p;
    match protocol_id {
        p::CAN_FD_PS_ALT => p::FD_CAN_PS,
        p::ISO15765_FD_PS_ALT => p::FD_ISO15765_PS,
        other => other,
    }
}

/// True for the K-line wire protocols (ISO 9141 / ISO 14230, plain or `_PS`).
pub fn is_kline(wire_proto: u32) -> bool {
    use j2534_spec::protocol as p;
    matches!(
        wire_proto,
        p::ISO9141 | p::ISO14230 | p::ISO9141_PS | p::ISO14230_PS
    )
}

/// Smallest READ_MSGS wait we ask the firmware for. Kept non-zero so a
/// firmware that treats 0 as "no timeout" can't park the call.
const MIN_POLL_MS: u32 = 1;

/// Default `J1962_PINS (0x8001)` pin-mux setting for a `_PS` wire protocol (`0x060E` = CAN 6/14, `0x070F` = K/L 7/15).
pub fn default_j1962_pins(wire_proto: u32) -> Option<u32> {
    use j2534_spec::protocol as p;
    match wire_proto {
        p::J1850VPW_PS => Some(0x0200),
        p::J1850PWM_PS => Some(0x020A),
        p::ISO9141_PS | p::ISO14230_PS => Some(0x070F),
        p::CAN_PS
        | p::ISO15765_PS
        | p::FT_CAN_PS
        | p::FT_ISO15765_PS
        | p::FD_CAN_PS
        | p::FD_ISO15765_PS => Some(0x060E),
        p::SW_ISO15765_PS | p::SW_CAN_PS => Some(0x0100),
        _ => None,
    }
}

/// Pins auto-bound by firmware inside `PassThruConnect` when a plain J2534-1
/// `ProtocolID` (`1..6`) is sent on the wire (`None` for `_PS` protocols, which
/// remain unbound until `SET_CONFIG(J1962_PINS)`).
fn auto_bound_j1962_pins(wire_proto: u32, flags: u32) -> Option<u32> {
    use j2534_spec::protocol as p;
    match wire_proto {
        p::J1850VPW => Some(0x0200),
        p::J1850PWM => Some(0x020A),
        p::ISO9141 | p::ISO14230 => Some(
            if (flags & j2534_spec::connect_flags::ISO9141_K_LINE_ONLY) != 0 {
                0x0700
            } else {
                0x070F
            },
        ),
        p::CAN | p::ISO15765 => Some(0x060E),
        _ => None,
    }
}

/// Verified layout constants for the AP200 frame codec.
#[derive(Clone, Debug)]
pub struct WireSpec {
    /// 4-byte magic prefix at offset 0 (`[0x55, 0x55, 0xAA, 0xAA]`).
    pub magic: [u8; 4],
}

impl Default for WireSpec {
    fn default() -> Self {
        WireSpec { magic: FRAME_MAGIC }
    }
}

/// RPC call kinds (`w3` at frame offset 28 on TX).
pub mod kind {
    /// Standard J2534 function call (`PassThruConnect`, `PassThruReadMsgs`, etc.).
    pub const J2534: u32 = 0x0000_0000;
    /// `PassThruIoctl` call (`opcode` is the J2534 `IoctlID`).
    pub const IOCTL: u32 = 0x0000_0001;
}

/// Firmware update commands, refused for every adapter by [`LiveLink`]
/// requests and the manager's frame forwarding. The dangerous class is
/// `kind=2` (0x10003 enter bootloader, 0x10002 image blocks, 0x10004
/// checksum): seen only in the vendor apps' firmware updates, on the TopScan
/// (FINDINGS F-009; it put one into its bootloader) and the AP2500 (F-048).
/// `kind=1` 0x10002-0x10004 are refused too, as a precaution: on Autel
/// adapters 0x10003/0x10004 are ordinary vendor parameter ioctls (F-048), but
/// nothing here needs them and their TopScan meaning is unknown.
pub fn is_firmware_command(call_kind: u32, opcode: u32) -> bool {
    call_kind == 2 || (call_kind == kind::IOCTL && (0x1_0002..=0x1_0004).contains(&opcode))
}

/// Wire opcodes (`w4` at frame offset 32 on TX), verified from live capture.
pub mod cmd {
    // J2534 function opcodes (used with `kind::J2534`)
    pub const OPEN: u32 = 0x00;
    pub const CLOSE: u32 = 0x01;
    pub const CONNECT: u32 = 0x02;
    pub const DISCONNECT: u32 = 0x03;
    pub const READ_MSGS: u32 = 0x04;
    pub const WRITE_MSGS: u32 = 0x05;
    pub const START_PERIODIC_MSG: u32 = 0x06;
    pub const STOP_PERIODIC_MSG: u32 = 0x07;
    pub const START_MSG_FILTER: u32 = 0x08;
    pub const STOP_MSG_FILTER: u32 = 0x09;
    pub const SET_PROGRAMMING_VOLTAGE: u32 = 0x0A;
    pub const READ_VERSION: u32 = 0x0B;

    // Ioctl opcodes (used with `kind::IOCTL`)
    pub const IOCTL_GET_CONFIG: u32 = 0x01;
    pub const IOCTL_SET_CONFIG: u32 = 0x02;
    pub const IOCTL_READ_VBATT: u32 = 0x03;
    pub const IOCTL_FIVE_BAUD_INIT: u32 = 0x04;
    pub const IOCTL_FAST_INIT: u32 = 0x05;
    pub const IOCTL_CLEAR_TX_BUFFER: u32 = 0x07;
    pub const IOCTL_CLEAR_RX_BUFFER: u32 = 0x08;
    pub const IOCTL_CLEAR_PERIODIC_MSGS: u32 = 0x09;
    pub const IOCTL_CLEAR_MSG_FILTERS: u32 = 0x0A;
    /// J2534-2 Single-Wire CAN high-speed / normal-speed mode switches.
    pub const IOCTL_SW_CAN_HS: u32 = 0x0000_8000;
    pub const IOCTL_SW_CAN_NS: u32 = 0x0000_8001;
    /// Autel 5-baud init ioctl (`w3 = 1, op = 0x0001_0000`, verified in W211 EOBD frame `[0451->0452]`).
    pub const IOCTL_FIVE_BAUD_INIT_AUTEL: u32 = 0x0001_0000;
}

pub fn crc32c_table() -> &'static [u32; 256] {
    super::common::crc32c_table()
}

/// Standard RFC 3720 CRC32-C (init `0xFFFFFFFF`, xorout `0xFFFFFFFF`).
pub fn crc32c(data: &[u8]) -> u32 {
    super::common::crc32c(data)
}

/// AP200 wire CRC32-C: Castagnoli (`0x82F6_3B78`) with `init = 0, xorout = 0`,
/// computed over `frame[16..total_len - 4]`.
pub fn crc32c_ap200(data: &[u8]) -> u32 {
    super::common::crc32c_zero_init(data)
}

/// Per-device differences on top of the shared J2534-RPC wire protocol.
///
/// The Topdon TopScan ("ArtiDiag VCI") speaks the same RPC framing as the
/// Autel AP200: the codec, transport, RX pump, keepalive, timeouts, filters
/// and ioctls are shared. Only the differences proven in the car belong here
/// (`project/vci/topscan.md`, FINDINGS F-037):
///
/// * the `Open` handshake string (identity; the TopScan accepts both),
/// * plain J2534-1 `ProtocolID`s on the wire instead of Autel's `*_PS` ids,
/// * a `[1, timeout]` `WriteMsgs` header instead of `[0x8000_0000|n, t]`,
/// * post-connect SET_CONFIGs (AP200: `J1962_PINS` pin mux; TopScan: none),
/// * K-line RX checksum handling and the five-baud setup style,
/// * the TopScan's bootloader status check.
///
/// Don't add a field without a capture *and* an A/B test showing it's needed.
#[derive(Debug, Clone)]
pub struct DeviceProfile {
    /// Backend name reported through `VciBackend::info`; also the adapter
    /// kind id used by the manager (`ap200`, `topscan`).
    pub name: &'static str,
    /// Display name for GUIs and messages ("AP200", "TopScan").
    pub label: &'static str,
    pub description: &'static str,
    pub fw_version_hint: &'static str,
    /// 24-byte payload of the `Open` (opcode 0) request.
    pub open_handshake: [u8; 24],
    /// Maps a caller J2534-1 `ProtocolID` to the id placed on the wire.
    pub wire_proto: fn(u32) -> u32,
    /// Wire ids for which `Msg.extra` carries the K-line checksum.
    pub is_kline: fn(u32) -> bool,
    /// True when the adapter has an electronic pin mux driven by
    /// `SET_CONFIG J1962_PINS (0x8001)` (AP200, AP2500, TopScan; FINDINGS F-060, F-065).
    /// False: fixed OBD routing; an application's J1962_PINS is accepted and not sent.
    pub pin_mux: bool,
    /// True when firmware binds `[channel + 0x178]` once per `Connect` and uses
    /// bits `16..23` of `J1962_PINS` as an optional 3rd K-line pin rather than
    /// Autel's `0xFFFF_0000` clear-pins flag (TopScan `0x08036992`/`0x08047220`,
    /// FINDINGS F-065). False: Autel in-place re-mux via `0xFFFF_0000 | pins`
    /// (`0x08024FF4`, FINDINGS F-060).
    pub remux_reopens_channel: bool,
    /// Checksum mode, frames without a length byte (ISO9141 OBD): true when
    /// the firmware always strips the RX checksum, so the driver always
    /// restores it (TopScan, FINDINGS F-041/F-043). False: the firmware may
    /// keep it, so the restore detects an existing one (AP200: kept in the
    /// 2026-11-14 car run, stripped in an older capture).
    pub rx_unframed_checksum_stripped: bool,
    /// True when `WriteMsgs` carries `[1, timeout_ms, record]` instead of
    /// Autel's `[0x8000_0000 | n, timeout_ms, record]`.
    pub simple_write_header: bool,
    /// Capability `firmware_status`: `ReadVersion` replies carry an
    /// app/bootloader status word (`kind_or_status == 1` means the device is
    /// stuck in its bootloader).
    pub firmware_status: bool,
    /// Five-baud initialisation style.
    pub five_baud: FiveBaudStyle,
    /// `SET_CONFIG` params sent right after `Connect`, per wire protocol id.
    pub post_connect: fn(u32) -> Vec<(u32, u32)>,
    /// Protocol ids reported through `VciBackend::info`.
    pub protocols: &'static [u32],
    /// Lowercase name substrings matching this device in macOS's paired
    /// Bluetooth list, used by the native RFCOMM transport. Empty when the
    /// device has no Bluetooth path.
    pub bt_hints: &'static [&'static str],
    /// Per-channel MCU `FLOW_CONTROL_FILTER` capacity (FINDINGS F-069).
    pub max_flow_control_filters: u32,
    /// Per-channel MCU `PASS_FILTER` capacity (FINDINGS F-069).
    pub max_pass_filters: u32,
    /// Per-channel MCU `BLOCK_FILTER` capacity (FINDINGS F-069).
    pub max_block_filters: u32,
    /// Per-channel MCU periodic message capacity (FINDINGS F-069).
    pub max_periodic_msgs: u32,
    /// Total simultaneous physical hardware channel slots on the MCU (FINDINGS F-069).
    pub max_hw_channels: u32,
    /// Independent physical CAN controllers (FINDINGS F-069).
    pub max_can_controllers: u32,
    /// Pin pair hardwired to `CAN0` when `max_can_controllers >= 2` (TopScan `0x060E`).
    pub dedicated_can0_pins: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FiveBaudStyle {
    /// Autel: dedicated SET_CONFIGs, a 92-byte `0x8002` flow descriptor,
    /// W0..W4 + FIVE_BAUD_MOD, then the `0x10000` ioctl.
    Autel,
    /// TopScan: standard SET_CONFIGs (DATA_RATE, LOOPBACK, P1/P3/P4, P2_MAX,
    /// W0..W4, param 0x29) then the `0x10000` ioctl with `[1, addr]` only.
    TopScan,
}

/// The Autel AP200 profile — the behaviour the backend had before the
/// TopScan support landed; everything routes through the original helpers.
pub const AP200_PROFILE: DeviceProfile = DeviceProfile {
    name: "ap200",
    label: "AP200",
    description: "Autel AP200 (MaxiFlash) J2534-RPC backend",
    fw_version_hint: "V2.06",
    open_handshake: OPEN_HANDSHAKE_TX,
    wire_proto: wire_protocol_id,
    is_kline: is_kline,
    rx_unframed_checksum_stripped: false,
    pin_mux: true,
    remux_reopens_channel: false,
    simple_write_header: false,
    firmware_status: false,
    five_baud: FiveBaudStyle::Autel,
    post_connect: ap200_post_connect,
    protocols: &[
        j2534_spec::protocol::ISO15765,
        j2534_spec::protocol::ISO15765_PS,
        j2534_spec::protocol::CAN,
        j2534_spec::protocol::CAN_PS,
        j2534_spec::protocol::SW_ISO15765_PS,
        j2534_spec::protocol::SW_CAN_PS,
        j2534_spec::protocol::FT_ISO15765_PS,
        j2534_spec::protocol::FT_CAN_PS,
        j2534_spec::protocol::ISO9141,
        j2534_spec::protocol::ISO9141_PS,
        j2534_spec::protocol::ISO14230,
        j2534_spec::protocol::ISO14230_PS,
        j2534_spec::protocol::J1850VPW,
        j2534_spec::protocol::J1850VPW_PS,
        j2534_spec::protocol::J1850PWM,
        j2534_spec::protocol::J1850PWM_PS,
    ],
    // Bluetooth names: `AP-<serial>` (e.g. AP-000000000001), "autel", older
    // units "AP200". `^` = name starts with (see `bt_name_matches`).
    bt_hints: &["^ap-", "autel", "ap200", "maxiflash"],
    // Proven from AP2500 V1.05 firmware disassembly (FINDINGS F-069).
    max_flow_control_filters: 16,
    max_pass_filters: 10,
    max_block_filters: 10,
    max_periodic_msgs: 5,
    max_hw_channels: 3,
    max_can_controllers: 1,
    dedicated_can0_pins: None,
};

fn ap200_post_connect(wire: u32) -> Vec<(u32, u32)> {
    default_j1962_pins(wire)
        .map(|pins| vec![(j2534_spec::config::J1962_PINS, pins)])
        .unwrap_or_default()
}

/// Plain J2534-1 ids (`VPW=1 .. ISO15765=6`), mapping `*_PS` ids onto their
/// base J2534-1 id (kept for A/B testing).
pub fn wire_protocol_id_plain(p: u32) -> u32 {
    use j2534_spec::protocol as pr;
    match p {
        pr::J1850VPW_PS => pr::J1850VPW,
        pr::J1850PWM_PS => pr::J1850PWM,
        pr::ISO9141_PS => pr::ISO9141,
        pr::ISO14230_PS => pr::ISO14230,
        pr::CAN_PS => pr::CAN,
        pr::ISO15765_PS => pr::ISO15765,
        other => other,
    }
}

/// Alias kept for callers checking plain K-line IDs (`is_kline` handles both
/// plain and `_PS`).
pub fn is_kline_plain(wire: u32) -> bool {
    is_kline(wire)
}

/// No SET_CONFIGs after `Connect`. The TopScan uses this: plain J2534-1 IDs
/// (`1..6`) auto-bind standard OBD pins inside `Connect` (`0x080359BA` /
/// `0x08045CCE`, FINDINGS F-037), while `_PS` IDs (`0x8000..0x8008`) wait for
/// the caller's `SET_CONFIG(J1962_PINS)` (FINDINGS F-065).
pub fn no_post_connect(_wire: u32) -> Vec<(u32, u32)> {
    Vec::new()
}

/// The Topdon TopScan profile ("ArtiDiag VCI", firmware V1.63 app / V1.32
/// bootloader). Transport selection is handled by the TopscanBackend wrapper.
pub const TOPSCAN_PROFILE: DeviceProfile = DeviceProfile {
    name: "topscan",
    label: "TopScan",
    description: "Topdon TopScan (ArtiDiag VCI) J2534-RPC backend",
    fw_version_hint: "V1.63",
    open_handshake: {
        // "J2534-1:ArtiDiag VCI" + NUL padding, 24 bytes total.
        let mut b = [0u8; 24];
        let src = b"J2534-1:ArtiDiag VCI";
        let mut i = 0;
        while i < src.len() {
            b[i] = src[i];
            i += 1;
        }
        b
    },
    wire_proto: wire_protocol_id_identity,
    is_kline,
    rx_unframed_checksum_stripped: true,
    pin_mux: true,
    remux_reopens_channel: true,
    simple_write_header: true,
    firmware_status: true,
    five_baud: FiveBaudStyle::TopScan,
    post_connect: no_post_connect,
    protocols: &[
        j2534_spec::protocol::ISO15765,
        j2534_spec::protocol::ISO15765_PS,
        j2534_spec::protocol::CAN,
        j2534_spec::protocol::CAN_PS,
        j2534_spec::protocol::SW_ISO15765_PS,
        j2534_spec::protocol::SW_CAN_PS,
        j2534_spec::protocol::FT_ISO15765_PS,
        j2534_spec::protocol::FT_CAN_PS,
        j2534_spec::protocol::FD_ISO15765_PS,
        j2534_spec::protocol::FD_CAN_PS,
        j2534_spec::protocol::ISO15765_FD_PS_ALT,
        j2534_spec::protocol::CAN_FD_PS_ALT,
        j2534_spec::protocol::ISO9141,
        j2534_spec::protocol::ISO9141_PS,
        j2534_spec::protocol::ISO14230,
        j2534_spec::protocol::ISO14230_PS,
        j2534_spec::protocol::J1850VPW,
        j2534_spec::protocol::J1850VPW_PS,
        j2534_spec::protocol::J1850PWM,
        j2534_spec::protocol::J1850PWM_PS,
    ],
    bt_hints: &["jv11", "topscan", "artidiag"],
    // Proven from TopScan V1.63 firmware disassembly (FINDINGS F-069).
    max_flow_control_filters: 32,
    max_pass_filters: 20,
    max_block_filters: 20,
    max_periodic_msgs: 10,
    max_hw_channels: 3,
    max_can_controllers: 2,
    dedicated_can0_pins: Some(0x060E),
};

/// Autel AP2500 (MaxiAP app). Identical to the AP200 on the wire: the
/// MaxiAP app uses the AP200's handshake, `_PS` ProtocolIDs, `J1962_PINS`
/// pin mux and WriteMsgs header (FINDINGS F-047), through the same Autel
/// host library, and our AP200 vehicle suite passes on it unchanged (F-049).
/// So every wire field comes from [`AP200_PROFILE`]; only the identity
/// differs. Its firmware platform is the TopScan's (F-050), which doesn't
/// change the wire profile. CAN FD (`0x8011`/`0x8012`, F-051) is not in
/// `protocols` until it's shown on the adapter (T-058). Its ReadVersion string has
/// the AP200's format (`<date> <time>  V1.05`), so it's told apart by its
/// Bluetooth name (`AP-25…`), not by detection.
pub const AP2500_PROFILE: DeviceProfile = DeviceProfile {
    name: "ap2500",
    label: "AP2500",
    description: "Autel AP2500 (MaxiAP) J2534-RPC backend (AP200 wire profile)",
    fw_version_hint: "V1.05",
    bt_hints: &["^ap-25", "ap2500"],
    ..AP200_PROFILE
};

/// Serialize a [`Msg`] into the AP200's 4-byte-aligned wire `PASSTHRU_MSG` record.
///
/// Layout (28-byte header + `align4(data.len())` bytes):
/// `record_len(4) | protocol_id(4) | rx_status(4) | tx_flags(4) | timestamp(4) | data_size(4) | extra_data_index(4) | data_padded(...)`
pub fn encode_wire_msg(msg: &Msg) -> Vec<u8> {
    let padded_data_len = (msg.data.len() + 3) & !3;
    let record_len = 28 + padded_data_len;
    let mut out = vec![0u8; record_len];
    out[0..4].copy_from_slice(&(record_len as u32).to_le_bytes());
    out[4..8].copy_from_slice(&msg.protocol_id.to_le_bytes());
    out[8..12].copy_from_slice(&msg.rx_status.to_le_bytes());
    out[12..16].copy_from_slice(&msg.tx_flags.to_le_bytes());
    out[16..20].copy_from_slice(&msg.timestamp.to_le_bytes());
    out[20..24].copy_from_slice(&(msg.data.len() as u32).to_le_bytes());
    out[24..28].copy_from_slice(&msg.extra_data_index.to_le_bytes());
    out[28..28 + msg.data.len()].copy_from_slice(&msg.data);
    out
}

/// Decode one wire `PASSTHRU_MSG` record from `buf`, returning `(Msg, bytes_consumed)`.
pub fn decode_wire_msg(buf: &[u8]) -> Option<(Msg, usize)> {
    if buf.len() < 28 {
        return None;
    }
    let record_len = u32::from_le_bytes(buf[0..4].try_into().ok()?) as usize;
    if record_len < 28 || buf.len() < record_len {
        return None;
    }
    let protocol_id = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    let rx_status = u32::from_le_bytes(buf[8..12].try_into().ok()?);
    let tx_flags = u32::from_le_bytes(buf[12..16].try_into().ok()?);
    let timestamp = u32::from_le_bytes(buf[16..20].try_into().ok()?);
    let data_size = u32::from_le_bytes(buf[20..24].try_into().ok()?) as usize;
    let extra_data_index = u32::from_le_bytes(buf[24..28].try_into().ok()?);
    let avail = record_len - 28;
    let actual = data_size.min(avail);
    let data = buf[28..28 + actual].to_vec();
    Some((
        Msg {
            protocol_id,
            rx_status,
            tx_flags,
            timestamp,
            extra_data_index,
            data,
        },
        record_len,
    ))
}

/// Encode a full AP200 RPC frame.
pub fn encode_rpc(
    spec: &WireSpec,
    req_id: u32,
    channel_id: u32,
    call_kind: u32,
    opcode: u32,
    payload: &[u8],
) -> Vec<u8> {
    let total = MIN_FRAME_LEN + payload.len();
    let body_len = (total - 20) as u32;
    let magic_u32 = u32::from_le_bytes(spec.magic);
    let hdr_sum = magic_u32
        .wrapping_add(total as u32)
        .wrapping_add(req_id);

    let mut f = vec![0u8; total];
    f[0..4].copy_from_slice(&spec.magic);
    f[4..8].copy_from_slice(&(total as u32).to_le_bytes());
    f[8..12].copy_from_slice(&req_id.to_le_bytes());
    f[12..16].copy_from_slice(&hdr_sum.to_le_bytes());
    f[16..20].copy_from_slice(&body_len.to_le_bytes());
    f[20..24].copy_from_slice(&req_id.to_le_bytes());
    f[24..28].copy_from_slice(&channel_id.to_le_bytes());
    f[28..32].copy_from_slice(&call_kind.to_le_bytes());
    f[32..36].copy_from_slice(&opcode.to_le_bytes());
    f[36..36 + payload.len()].copy_from_slice(payload);

    let crc = crc32c_ap200(&f[16..total - 4]);
    f[total - 4..total].copy_from_slice(&crc.to_le_bytes());
    f
}

/// Convenience wrapper for encoding a device-level or channel-level frame.
pub fn encode(spec: &WireSpec, opcode: u32, req_id: u32, payload: &[u8]) -> Vec<u8> {
    encode_rpc(spec, req_id, DEVICE_CHANNEL, kind::J2534, opcode, payload)
}

/// One decoded AP200 RPC frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub req_id: u32,
    pub channel_id: u32,
    /// On TX: `kind::J2534` (0) or `kind::IOCTL` (1). On RX: J2534 `Status` code.
    pub kind_or_status: u32,
    /// On TX: `cmd::*` opcode or `IoctlID`. On RX: `0`.
    pub opcode: u32,
    /// Argument / return bytes at `frame[36..total_len - 4]`.
    pub payload: Vec<u8>,
}

/// Incremental decoder: feed arbitrary byte chunks, get validated [`Frame`]s.
pub struct Decoder {
    spec: WireSpec,
    buf: Vec<u8>,
    /// Frames dropped for magic, header-sum, length, or CRC32-C mismatch.
    pub bad_frames: u64,
}

impl Decoder {
    pub fn new(spec: WireSpec) -> Self {
        Decoder {
            spec,
            buf: Vec::with_capacity(4096),
            bad_frames: 0,
        }
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<Frame> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            while self.buf.len() >= 4 && self.buf[..4] != self.spec.magic {
                self.buf.remove(0);
            }
            if self.buf.len() < 16 {
                break;
            }
            let magic_u32 = u32::from_le_bytes(self.spec.magic);
            let total = u32::from_le_bytes(self.buf[4..8].try_into().unwrap()) as usize;
            let req_id = u32::from_le_bytes(self.buf[8..12].try_into().unwrap());
            let hdr_sum = u32::from_le_bytes(self.buf[12..16].try_into().unwrap());
            let expected_sum = magic_u32
                .wrapping_add(total as u32)
                .wrapping_add(req_id);

            if total < MIN_FRAME_LEN || total > 65536 || hdr_sum != expected_sum {
                self.buf.drain(..4);
                self.bad_frames += 1;
                continue;
            }
            if self.buf.len() < total {
                break;
            }
            let frame: Vec<u8> = self.buf.drain(..total).collect();
            let body_len = u32::from_le_bytes(frame[16..20].try_into().unwrap()) as usize;
            let inner_req_id = u32::from_le_bytes(frame[20..24].try_into().unwrap());
            let want_crc = u32::from_le_bytes(frame[total - 4..total].try_into().unwrap());
            let calc_crc = crc32c_ap200(&frame[16..total - 4]);

            if body_len + 20 != total || inner_req_id != req_id || calc_crc != want_crc {
                self.bad_frames += 1;
                continue;
            }
            let channel_id = u32::from_le_bytes(frame[24..28].try_into().unwrap());
            let kind_or_status = u32::from_le_bytes(frame[28..32].try_into().unwrap());
            let opcode = u32::from_le_bytes(frame[32..36].try_into().unwrap());
            let payload = frame[36..total - 4].to_vec();
            out.push(Frame {
                req_id,
                channel_id,
                kind_or_status,
                opcode,
                payload,
            });
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------

/// Owned by the reader thread; writes go through this channel.
type WriteTx = std::sync::mpsc::SyncSender<Vec<u8>>;

struct LiveLink {
    tx: WriteTx,
    stop: Arc<AtomicBool>,
    reader: Option<thread::JoinHandle<()>>,
    rx: Arc<Mutex<VecDeque<Frame>>>,
    seq: Mutex<u32>,
    /// Held from sending a request until its reply arrives, so only one request
    /// is ever outstanding. Autel's own app never overlaps requests, so we
    /// don't rely on the firmware handling that; the background RX reader
    /// shares the link with application calls.
    turn: Mutex<()>,
    /// When the last request finished (or started, while one is in flight).
    last_activity: Mutex<Instant>,
    /// True when this process owns the hardware link (serial or RFCOMM), so
    /// it is responsible for the keepalive. False for TCP: the manager or
    /// bridge on the other end keeps its own link alive.
    owns_hw_link: bool,
}

impl Drop for LiveLink {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(h) = self.reader.take() {
            let _ = h.join();
        }
    }
}

impl LiveLink {
    fn open_tcp(addr: &str, spec: WireSpec) -> BackendResult<LiveLink> {
        use std::net::{TcpStream, ToSocketAddrs};
        let sock_addr = addr
            .to_socket_addrs()
            .map_err(|_| BackendError::NotConnected)?
            .next()
            .ok_or(BackendError::NotConnected)?;
        let stream = TcpStream::connect_timeout(&sock_addr, Duration::from_millis(80))
            .map_err(|_| BackendError::NotConnected)?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        // The manager or bridge on the other end keeps its own link alive.
        Ok(LiveLink::over_socket(stream, spec, false))
    }

    /// A Unix stream socket that carries the adapter's bytes. On Android, the
    /// app's Kotlin side owns the Bluetooth RFCOMM socket and copies bytes
    /// between it and the other end of a socketpair, so this process owns
    /// the hardware link and runs the keepalive. The socket only moves bytes
    /// (AGENTS.md hard rule 6). The link takes its own handle (`try_clone`),
    /// so the backend can open it again after a close.
    #[cfg(unix)]
    fn open_unix(stream: &std::os::unix::net::UnixStream, spec: WireSpec) -> BackendResult<LiveLink> {
        let stream = stream.try_clone().map_err(|_| BackendError::NotConnected)?;
        let _ = stream.set_read_timeout(Some(Duration::from_millis(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
        Ok(LiveLink::over_socket(stream, spec, true))
    }

    /// The reader thread shared by the socket transports (TCP, Unix). The
    /// caller sets a short read timeout. EOF or a hard error ends the link.
    fn over_socket<S>(mut stream: S, spec: WireSpec, owns_hw_link: bool) -> LiveLink
    where
        S: std::io::Read + std::io::Write + Send + 'static,
    {
        let rx: Arc<Mutex<VecDeque<Frame>>> = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rxq) = std::sync::mpsc::sync_channel::<Vec<u8>>(32);
        let rx2 = rx.clone();
        let stop2 = stop.clone();
        let reader = thread::spawn(move || {
            let mut dec = Decoder::new(spec);
            let mut chunk = [0u8; 1024];
            loop {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                while let Ok(frame) = rxq.try_recv() {
                    if stream.write_all(&frame).is_err() {
                        return;
                    }
                    let _ = stream.flush();
                }
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let frames = dec.push(&chunk[..n]);
                        if !frames.is_empty() {
                            if let Ok(mut q) = rx2.lock() {
                                q.extend(frames);
                            }
                        }
                    }
                    Err(ref e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        LiveLink {
            tx,
            stop,
            reader: Some(reader),
            rx,
            seq: Mutex::new(0x0010_0000),
            turn: Mutex::new(()),
            last_activity: Mutex::new(Instant::now()),
            owns_hw_link,
        }
    }

    fn open(path: &std::path::Path, spec: WireSpec) -> BackendResult<LiveLink> {
        let path = path.to_path_buf();
        let rx: Arc<Mutex<VecDeque<Frame>>> = Arc::new(Mutex::new(VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rxq) = std::sync::mpsc::sync_channel::<Vec<u8>>(32);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(), String>>();
        let rx2 = rx.clone();
        let stop2 = stop.clone();
        let reader = thread::spawn(move || {
            let mut port = match serial2::SerialPort::open(&path, 115200) {
                Ok(p) => {
                    let _ = ready_tx.send(Ok(()));
                    p
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("open {}: {e}", path.display())));
                    return;
                }
            };
            let _ = port.set_read_timeout(Duration::from_millis(2));
            let _ = port.set_write_timeout(Duration::from_millis(500));
            let mut dec = Decoder::new(spec);
            let mut chunk = [0u8; 1024];
            loop {
                if stop2.load(Ordering::SeqCst) {
                    break;
                }
                let mut write_failed = false;
                while let Ok(frame) = rxq.try_recv() {
                    if let Err(e) = port.write_all(&frame).and_then(|()| port.flush()) {
                        crate::trace::log(format_args!(
                            "[serial] write failed on {}: {e}",
                            path.display()
                        ));
                        write_failed = true;
                        break;
                    }
                }
                if write_failed {
                    break;
                }
                match port.read(&mut chunk) {
                    Ok(0) => thread::sleep(Duration::from_millis(5)),
                    Ok(n) => {
                        let frames = dec.push(&chunk[..n]);
                        if !frames.is_empty() {
                            if let Ok(mut q) = rx2.lock() {
                                q.extend(frames);
                            }
                        }
                    }
                    Err(ref e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::TimedOut
                                | std::io::ErrorKind::WouldBlock
                                | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => {}
            Ok(Err(msg)) => {
                let _ = reader.join();
                return Err(BackendError::Failed(msg));
            }
            Err(_) => {
                stop.store(true, Ordering::SeqCst);
                let _ = reader.join();
                return Err(BackendError::Failed("serial open timed out".into()));
            }
        }
        Ok(LiveLink {
            tx,
            stop,
            reader: Some(reader),
            rx,
            seq: Mutex::new(0x0010_0000),
            turn: Mutex::new(()),
            last_activity: Mutex::new(Instant::now()),
            owns_hw_link: true,
        })
    }

    /// Native macOS Bluetooth RFCOMM transport (TopScan and any SPP device
    /// whose profile carries `bt_hints`). `addr` is either a bare MAC
    /// address (`78:5E:E8:...`) or `mac;tty` where `tty` is the phantom
    /// `/dev/cu.*` port to open first (that is what raises the baseband
    /// link on macOS).
    #[cfg(target_os = "macos")]
    fn open_rfcomm(addr: &str, spec: WireSpec, hints: &[&str]) -> BackendResult<LiveLink> {
        let (mac, tty) = match addr.split_once(';') {
            Some((m, t)) => (Some(m.replace('-', ":")), Some(std::path::PathBuf::from(t))),
            None if addr.contains(':') || addr.contains('-') => (Some(addr.replace('-', ":")), None),
            None => (None, None), // no MAC: discover by profile hints
        };
        let link = rfcomm::open(mac, tty, hints, spec)?;
        let (tx, stop, reader, rx) = link.into_parts();
        Ok(LiveLink {
            tx,
            stop,
            reader: Some(reader),
            rx,
            seq: Mutex::new(0x0010_0000),
            turn: Mutex::new(()),
            last_activity: Mutex::new(Instant::now()),
            owns_hw_link: true,
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn open_rfcomm(_addr: &str, _spec: WireSpec, _hints: &[&str]) -> BackendResult<LiveLink> {
        Err(BackendError::NotSupported("rfcomm transport is macOS-only"))
    }

    fn request(
        &self,
        spec: &WireSpec,
        channel_id: u32,
        call_kind: u32,
        opcode: u32,
        payload: &[u8],
        timeout: Duration,
    ) -> BackendResult<Frame> {
        if is_firmware_command(call_kind, opcode) {
            return Err(BackendError::NotSupported("firmware commands are never sent (FINDINGS F-009, F-048)"));
        }
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        *self.last_activity.lock().unwrap() = Instant::now();
        let r = self.exchange(spec, channel_id, call_kind, opcode, payload, timeout);
        *self.last_activity.lock().unwrap() = Instant::now();
        r
    }

    /// Send a `READ_VBATT` keepalive if the link has been idle for `idle`.
    /// Skips immediately if a request is in flight; otherwise it is an
    /// ordinary request, serialized by the turn lock.
    fn keepalive_if_idle(&self, spec: &WireSpec, idle: Duration) {
        {
            let Ok(_turn) = self.turn.try_lock() else {
                return; // a request is in flight: the link isn't idle
            };
            if self.last_activity.lock().unwrap().elapsed() < idle {
                return;
            }
        }
        let _ = self.request(
            spec,
            DEVICE_CHANNEL,
            kind::IOCTL,
            cmd::IOCTL_READ_VBATT,
            &[],
            Duration::from_secs(1),
        );
    }

    /// One request/reply exchange. Caller holds the turn lock.
    fn exchange(
        &self,
        spec: &WireSpec,
        channel_id: u32,
        call_kind: u32,
        opcode: u32,
        payload: &[u8],
        timeout: Duration,
    ) -> BackendResult<Frame> {
        let req_id = {
            let mut s = self.seq.lock().unwrap();
            *s = s.wrapping_add(1);
            *s
        };
        let frame = encode_rpc(spec, req_id, channel_id, call_kind, opcode, payload);
        let rpc_trace = std::env::var("VCIBRIDGE_RPC_TRACE").is_ok();
        // The caller holds the turn lock, so no other request is in flight:
        // anything still queued is an orphan (a reply that arrived after its
        // request timed out, or a stray frame). Drop it so it can't pile up
        // or be mistaken for this request's reply (ISSUES I-002).
        let orphans: Vec<Frame> = self.rx.lock().unwrap().drain(..).collect();
        if rpc_trace {
            for f in &orphans {
                crate::trace::log(format_args!(
                    "rpc RX orphan dropped req={:#X} op=0x{:X} status=0x{:X}",
                    f.req_id, f.opcode, f.kind_or_status
                ));
            }
        }
        if rpc_trace {
            crate::trace::log(format_args!(
                "rpc TX ch=0x{channel_id:X} kind={call_kind} op=0x{opcode:X} req={req_id:#X} frame={:02X?}",
                frame
            ));
        }
        self.tx
            .send(frame)
            .map_err(|_| BackendError::NotConnected)?;
        let deadline = Instant::now() + timeout;
        loop {
            let hit = {
                let mut q = self.rx.lock().unwrap();
                let idx = q.iter().position(|f| f.req_id == req_id);
                idx.map(|i| q.remove(i).unwrap())
            };
            if let Some(f) = hit {
                if rpc_trace {
                    crate::trace::log(format_args!(
                        "rpc RX op=0x{opcode:X} req={req_id:#X} status=0x{:X} payload={:02X?}",
                        f.kind_or_status, f.payload
                    ));
                }
                return Ok(f);
            }
            if Instant::now() >= deadline {
                return Err(BackendError::Timeout);
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn drain(&self) -> Vec<Frame> {
        let mut q = self.rx.lock().unwrap();
        q.drain(..).collect()
    }
}

// ---------------------------------------------------------------------------
// RX path: READ_MSGS decoding and the background reader
// ---------------------------------------------------------------------------

/// How long each background READ_MSGS asks the adapter to wait. Kept tiny:
/// the daemon handles one request at a time, so a long adapter-side wait
/// would hold up writes queued behind it.
const PUMP_WAIT_MS: u32 = 1;
/// Pause after an empty poll so queued application requests get the link
/// and an idle channel doesn't poll flat out.
const PUMP_IDLE_SLEEP: Duration = Duration::from_millis(2);
/// Pause after a failed poll (adapter timeout or error status).
const PUMP_ERROR_SLEEP: Duration = Duration::from_millis(20);
/// Received messages held for the application before the oldest are dropped.
const RX_QUEUE_CAP: usize = 4096;

fn rx_pump_enabled() -> bool {
    !matches!(
        std::env::var("VCIBRIDGE_RX_PUMP").as_deref(),
        Ok("off") | Ok("0") | Ok("false")
    )
}

/// READ_MSGS request payload: `[num_msgs = 1, wait_ms]`. Autel's app always
/// asks for one message per request.
fn read_msgs_payload(wait_ms: u32) -> [u8; 8] {
    let mut p = [0u8; 8];
    p[0..4].copy_from_slice(&1u32.to_le_bytes());
    p[4..8].copy_from_slice(&wait_ms.to_le_bytes());
    p
}

/// Turn a READ_MSGS reply into application messages: set the caller's
/// protocol ID, restore stripped K-line checksums, and timestamp them now.
/// Returns the messages and whether an ISO15765 start-of-message indication
/// was skipped (the full message is still on its way).
/// `restore`: `None` = not a checksum-mode K-line channel; `Some(stripped)` =
/// restore the checksum, with the profile's `rx_unframed_checksum_stripped`.
fn decode_read_reply(reply: &Frame, caller_proto: u32, restore: Option<bool>) -> (Vec<Msg>, bool) {
    let mut out = Vec::new();
    let mut saw_som_only = false;
    // Status 0x10 = ERR_BUFFER_EMPTY; any other non-zero status carries no messages.
    if reply.kind_or_status != 0 || reply.payload.len() < 4 {
        return (out, false);
    }
    let num_msgs = u32::from_le_bytes(reply.payload[0..4].try_into().unwrap()) as usize;
    let now = super::rx_timestamp_us();
    let mut off = 4usize;
    for _ in 0..num_msgs {
        let Some((mut msg, used)) = decode_wire_msg(&reply.payload[off..]) else {
            break;
        };
        off += used;
        msg.protocol_id = caller_proto;
        if msg.rx_status & j2534_spec::rx_status::START_OF_MESSAGE != 0 && msg.data.len() <= 4 {
            saw_som_only = true;
            continue;
        }
        if let Some(stripped) = restore.filter(|_| msg.rx_status & j2534_spec::rx_status::TX_MSG_TYPE == 0) {
            restore_kline_checksum_for(&mut msg, stripped);
        }
        // The adapter's own counter wraps every ~60 s and runs a few percent
        // fast (see docs/protocols/j2534-notes.md), so use host time at arrival.
        msg.timestamp = now;
        out.push(msg);
    }
    (out, saw_som_only)
}

struct RxState {
    queue: VecDeque<Msg>,
    /// The link failed; `receive` reports NotConnected once the queue drains.
    dead: bool,
}

struct RxShared {
    state: Mutex<RxState>,
    ready: Condvar,
    /// Held by the reader across one poll (request + enqueue) and by
    /// `clear_rx` across the adapter clear + queue clear, so a poll can't
    /// deliver pre-clear messages after the clear.
    gate: Mutex<()>,
}

#[derive(Clone)]
struct RxChannelSlot {
    channel: u32,
    caller_proto: u32,
    restore_checksum: Option<bool>,
    shared: Arc<RxShared>,
}

/// Single cooperative background RX scheduler polling all active physical
/// channels round-robin over the one Bluetooth RFCOMM link (T-081 Phase 2).
///
/// With 1 open physical channel, timing is identical to the previous single-
/// channel reader; with 2–3 open channels (e.g. TopScan `CAN0` + `CAN1` or
/// `CAN` + `K-Line`), one thread eliminates inter-thread link contention while
/// keeping per-channel `gate` isolation for `clear_rx`, `five_baud_init`, and
/// TopScan pin-remux reopens.
struct RxScheduler {
    slots: Arc<Mutex<Vec<RxChannelSlot>>>,
    wake: Arc<Condvar>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl RxScheduler {
    fn spawn(link: Arc<LiveLink>, spec: WireSpec) -> RxScheduler {
        let slots = Arc::new(Mutex::new(Vec::<RxChannelSlot>::new()));
        let wake = Arc::new(Condvar::new());
        let stop = Arc::new(AtomicBool::new(false));
        let (sl, wk, st) = (slots.clone(), wake.clone(), stop.clone());
        let handle = thread::spawn(move || run_rx_scheduler(&link, &spec, &sl, &wk, &st));
        RxScheduler {
            slots,
            wake,
            stop,
            handle: Some(handle),
        }
    }

    fn add_channel(
        &self,
        channel: u32,
        caller_proto: u32,
        restore_checksum: Option<bool>,
    ) -> Arc<RxShared> {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = slots.iter().find(|s| s.channel == channel) {
            return existing.shared.clone();
        }
        let shared = Arc::new(RxShared {
            state: Mutex::new(RxState {
                queue: VecDeque::new(),
                dead: false,
            }),
            ready: Condvar::new(),
            gate: Mutex::new(()),
        });
        slots.push(RxChannelSlot {
            channel,
            caller_proto,
            restore_checksum,
            shared: shared.clone(),
        });
        drop(slots);
        self.wake.notify_all();
        shared
    }

    fn get_shared(&self, channel: u32) -> Option<Arc<RxShared>> {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|s| s.channel == channel)
            .map(|s| s.shared.clone())
    }

    #[cfg(test)]
    fn has_channels(&self) -> bool {
        !self.slots.lock().unwrap_or_else(|e| e.into_inner()).is_empty()
    }

    fn remove_channel(&self, channel: u32) {
        let removed = {
            let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            slots
                .iter()
                .position(|s| s.channel == channel)
                .map(|i| slots.remove(i))
        };
        if let Some(slot) = removed {
            // Wait for any in-flight READ_MSGS poll on this channel to finish
            // before the caller sends PassThruDisconnect.
            let _gate = slot.shared.gate.lock().unwrap_or_else(|e| e.into_inner());
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.wake.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl Drop for RxScheduler {
    fn drop(&mut self) {
        self.stop();
    }
}

fn run_rx_scheduler(
    link: &LiveLink,
    spec: &WireSpec,
    slots: &Mutex<Vec<RxChannelSlot>>,
    wake: &Condvar,
    stop: &AtomicBool,
) {
    let payload = read_msgs_payload(PUMP_WAIT_MS);
    let mut cursor: usize = 0;
    while !stop.load(Ordering::SeqCst) {
        let snapshot: Vec<RxChannelSlot> = {
            let mut guard = slots.lock().unwrap_or_else(|e| e.into_inner());
            while guard.is_empty() && !stop.load(Ordering::SeqCst) {
                guard = wake
                    .wait_timeout(guard, Duration::from_millis(50))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            if stop.load(Ordering::SeqCst) {
                return;
            }
            guard.clone()
        };

        let n = snapshot.len();
        if n == 0 {
            continue;
        }
        let start = cursor % n;
        let mut any_msgs = false;
        let mut any_error = false;
        let mut any_polled = false;

        for offset in 0..n {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let slot = &snapshot[(start + offset) % n];
            // Non-blocking gate check so a channel paused for `five_baud_init`
            // or `clear_rx` doesn't block polling sibling channels.
            let Ok(_gate) = slot.shared.gate.try_lock() else {
                continue;
            };
            // Re-check membership after acquiring the gate in case
            // `remove_channel` raced with our snapshot.
            let still_active = slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|s| s.channel == slot.channel);
            if !still_active {
                continue;
            }
            any_polled = true;
            match link.request(
                spec,
                slot.channel,
                kind::J2534,
                cmd::READ_MSGS,
                &payload,
                Duration::from_millis(PUMP_WAIT_MS as u64 + 500),
            ) {
                Ok(reply) => {
                    let (msgs, _) =
                        decode_read_reply(&reply, slot.caller_proto, slot.restore_checksum);
                    if msgs.is_empty() {
                        if reply.kind_or_status != 0x10 && reply.kind_or_status != 0 {
                            any_error = true;
                        }
                    } else {
                        any_msgs = true;
                        let mut st = slot
                            .shared
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        st.queue.extend(msgs);
                        while st.queue.len() > RX_QUEUE_CAP {
                            st.queue.pop_front();
                        }
                        drop(st);
                        slot.shared.ready.notify_all();
                    }
                }
                Err(BackendError::Timeout) => {
                    any_error = true;
                }
                Err(_) => {
                    // Underlying Bluetooth / socket link died: wake all waiters.
                    let all = slots.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    for s in &all {
                        s.shared
                            .state
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .dead = true;
                        s.shared.ready.notify_all();
                    }
                    return;
                }
            }
        }
        cursor = (start + 1) % n;

        if !any_msgs {
            let pause = if !any_polled || !any_error {
                PUMP_IDLE_SLEEP
            } else {
                PUMP_ERROR_SLEEP
            };
            thread::sleep(pause);
        }
    }
}

/// Wait for queued messages: return as soon as `want` are available, or
/// whatever arrived by the deadline.
fn receive_from_pump(shared: &RxShared, want: usize, timeout: Duration) -> BackendResult<Vec<Msg>> {
    let want = want.max(1);
    let deadline = Instant::now() + timeout;
    let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        let n = st.queue.len();
        let now = Instant::now();
        if n >= want || (n > 0 && (now >= deadline || st.dead)) {
            return Ok(st.queue.drain(..n.min(want)).collect());
        }
        if st.dead {
            return Err(BackendError::NotConnected);
        }
        if now >= deadline {
            return Err(BackendError::Timeout);
        }
        st = shared
            .ready
            .wait_timeout(st, deadline - now)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// Parse a GET_CONFIG reply for one parameter. The wire format is inferred,
/// not seen in a capture, so only accept replies that echo the parameter ID:
/// `[count = 1, param, value]` or `[param, value]`.
fn parse_get_config_reply(reply: &Frame, param: u32) -> Option<u32> {
    if reply.kind_or_status != 0 {
        return None;
    }
    let p = &reply.payload;
    let word = |i: usize| u32::from_le_bytes(p[i..i + 4].try_into().unwrap());
    match p.len() {
        12 if word(0) == 1 && word(4) == param => Some(word(8)),
        8 if word(0) == param => Some(word(4)),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------

/// Hardware filter recorded on a channel so it can be replayed across internal
/// firmware channel reopens (Autel `0x8002` 5-baud init, TopScan `J1962_PINS` remux).
#[derive(Clone, Debug)]
struct TrackedFilter {
    caller_hw_id: u32,
    current_fw_id: u32,
    filter_type: u32,
    mask: Vec<u8>,
    pattern: Vec<u8>,
    flow_control: Vec<u8>,
    tx_flags: u32,
}

/// Hardware periodic message recorded on a channel for replay across internal
/// firmware channel reopens (TopScan `J1962_PINS` remux).
#[derive(Clone, Debug)]
struct TrackedPeriodic {
    caller_hw_id: u32,
    current_fw_id: u32,
    msg: Msg,
    interval_ms: u32,
}

/// Generic byte stream accepted by [`J2534RpcBackend::with_io_transport`].
pub trait IoStream: std::io::Read + std::io::Write + Send {}
impl<T: std::io::Read + std::io::Write + Send> IoStream for T {}

type IoFactory = Box<dyn Fn() -> BackendResult<Box<dyn IoStream>> + Send>;

pub struct J2534RpcBackend {
    spec: WireSpec,
    link: Option<Arc<LiveLink>>,
    /// Maps channel handle -> (BackendChannel, caller_protocol_id, wire_protocol_id)
    channels: HashMap<u32, (BackendChannel, u32, u32)>,
    /// Per-channel `(connect_flags, data_rate, bound_j1962_pins_24bit)` so:
    /// - Autel's `0x8002` 5-baud descriptor (`0x080234AC`) preserves baud rate
    ///   and J1962 pin routing instead of resetting to 10,400 / Pin 7+15, and
    /// - `remux_reopens_channel` profiles (TopScan `V1.63`, FINDINGS F-065) track
    ///   whether firmware has bound `[channel + 0x178]` yet (`None` on `_PS`
    ///   until `SET_CONFIG(J1962_PINS)`), including optional bits `16..23` pin3.
    channel_kline_cfg: HashMap<u32, (u32, u32, Option<u32>)>,
    /// Caller-explicit `SET_CONFIG` `(param, value)` pairs per channel (excluding
    /// `J1962_PINS`), in caller order. Preserved across `five_baud_init` (I-032)
    /// and TopScan `remux_reopens_channel` / deferred `_PS` pin binding (I-034).
    channel_explicit_configs: HashMap<u32, Vec<(u32, u32)>>,
    /// Active hardware filters per channel, replayed across internal reopens.
    channel_filters: HashMap<u32, Vec<TrackedFilter>>,
    /// Active hardware periodic messages per channel, replayed across remux reopens.
    channel_periodics: HashMap<u32, Vec<TrackedPeriodic>>,
    /// K-line channels opened without `ISO9141_NO_CHECKSUM`: the firmware
    /// verifies and strips the checksum on RX, so we must put it back.
    kline_checksum_channels: HashSet<u32>,
    /// K-line channels opened without `ISO9141_NO_CHECKSUM` where the host
    /// must append the TX checksum in `transmit`. On `ISO14230_PS` (`0x8003`),
    /// `vt14230[+0xd8]` (`0x0803007F`) validates `DataSize == hdr + payload`
    /// (without checksum) and `vt14230[+0x124]` (`0x08030A57`) appends the
    /// checksum in firmware unless `FiveBaudStyle::Autel` `five_baud_init`
    /// (`0x080234AC`) has re-opened the firmware channel with `0x0200`
    /// (`ISO9141_NO_CHECKSUM`).
    kline_tx_checksum_channels: HashSet<u32>,
    /// Single cooperative background RX scheduler polling all open physical
    /// channels round-robin (absent when `VCIBRIDGE_RX_PUMP=off`).
    rx_scheduler: Option<RxScheduler>,
    /// `VCIBRIDGE_RX_PUMP=off` falls back to polling the adapter inside
    /// `receive`, as the driver did before the background reader existed.
    use_rx_pump: bool,
    next_channel: u32,
    firmware_version: String,
    keepalive: Option<(Arc<AtomicBool>, thread::JoinHandle<()>)>,
    /// Device-specific differences on top of the shared J2534-RPC protocol.
    profile: DeviceProfile,
    /// When set, `open` connects to this TCP address instead of probing the
    /// AP200 daemon / serial port.
    transport_override: Option<String>,
    /// A socket that carries the adapter's bytes (Android: one end of a
    /// socketpair whose other end the app pumps to and from its Bluetooth
    /// socket). When set, it is the only transport: no daemon, no fallback.
    #[cfg(unix)]
    stream_transport: Option<std::os::unix::net::UnixStream>,
    /// Generic cross-platform byte-stream factory (used by desktop
    /// `vcibridge-manager` to bridge its hardware transport into the single
    /// engine state machine without split-brain proxying, T-079).
    io_transport: Option<(IoFactory, bool)>,
}

/// ISO 9141 / ISO 14230 additive checksum (sum of all bytes mod 256).
fn kline_checksum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |a, b| a.wrapping_add(*b))
}

/// Length (header + data, excluding checksum) that an ISO 14230-2 frame
/// declares through its format byte, or `None` if the first byte is not a
/// KWP2000 format byte (e.g. ISO 9141-2 / CARB-mode `48 6B ..` headers).
fn kwp_declared_len(d: &[u8]) -> Option<usize> {
    let fmt = *d.first()?;
    let addr_bytes = match fmt & 0xC0 {
        0x00 => 0,
        0x80 | 0xC0 => 2,
        _ => return None,
    };
    let len_field = (fmt & 0x3F) as usize;
    if len_field == 0 {
        // Separate length byte follows the (optional) address bytes.
        let n = *d.get(1 + addr_bytes)? as usize;
        Some(2 + addr_bytes + n)
    } else {
        Some(1 + addr_bytes + len_field)
    }
}

/// Make a received K-line frame look like J2534-1 says it should when the
/// channel is in checksum mode: checksum byte present at the end of `Data`,
/// `ExtraDataIndex` pointing at it.
///
/// The AP200 firmware strips the checksum and reports
/// `ExtraDataIndex == DataSize`. Mercedes DAS depends on the spec layout:
/// on a reconnect it builds AccessTimingParameters (`83 03 ..`) values from
/// bytes at a fixed offset in the previous `C3 03` reply, so a frame one byte
/// short made it send P2max=0/P3max=0 (ECU NRC 0x12) and wedge.
///
/// If the KWP length byte shows the checksum is already there (e.g. the
/// FAST_INIT reply), only `ExtraDataIndex` is fixed up; a frame whose length
/// disagrees with its format byte is left untouched.
pub fn restore_kline_checksum(msg: &mut Msg) {
    restore_kline_checksum_for(msg, false)
}

/// [`restore_kline_checksum`] with the profile's knowledge: when
/// `unframed_always_stripped`, frames without a length byte always get the
/// checksum appended (no 1-in-256 guess, ISSUES I-018).
pub fn restore_kline_checksum_for(msg: &mut Msg, unframed_always_stripped: bool) {
    let n = msg.data.len();
    if n == 0 {
        return;
    }
    if let Some(declared) = kwp_declared_len(&msg.data) {
        if n == declared + 1 && msg.data[n - 1] == kline_checksum(&msg.data[..n - 1]) {
            msg.extra_data_index = (n - 1) as u32;
            return;
        }
        if n != declared {
            return;
        }
    } else if !unframed_always_stripped && n > 1 && msg.data[n - 1] == kline_checksum(&msg.data[..n - 1]) {
        // No length field (ISO9141 OBD frames): the AP200 leaves the checksum
        // in, the TopScan strips it (FINDINGS F-041/F-043). A valid trailing
        // checksum means it's already there. (A stripped frame whose last
        // byte happens to equal the checksum, 1 in 256, isn't restored; profiles
        // that always strip skip this check, ISSUES I-018.)
        msg.extra_data_index = (n - 1) as u32;
        return;
    }
    let cs = kline_checksum(&msg.data);
    msg.extra_data_index = n as u32;
    msg.data.push(cs);
}

impl Default for J2534RpcBackend {
    fn default() -> Self {
        J2534RpcBackend {
            spec: WireSpec::default(),
            link: None,
            channels: HashMap::new(),
            channel_kline_cfg: HashMap::new(),
            channel_explicit_configs: HashMap::new(),
            channel_filters: HashMap::new(),
            channel_periodics: HashMap::new(),
            kline_checksum_channels: HashSet::new(),
            kline_tx_checksum_channels: HashSet::new(),
            rx_scheduler: None,
            use_rx_pump: rx_pump_enabled(),
            next_channel: 0x83EE_7DE0,
            firmware_version: "V2.06".into(),
            keepalive: None,
            profile: AP200_PROFILE,
            // `VCIBRIDGE_PORT=rfcomm://<mac>[;tty]` selects the native
            // Bluetooth RFCOMM transport, the same one (and the same URI
            // form) the TopScan uses. Any other value keeps the serial path.
            transport_override: std::env::var("VCIBRIDGE_PORT")
                .ok()
                .filter(|v| v.starts_with("rfcomm://")),
            #[cfg(unix)]
            stream_transport: None,
            io_transport: None,
        }
    }
}

/// Keybytes from a five-baud init reply (`0x10000`), shared by all
/// adapters: `status=0`, payload `[len: u32, kw1, kw2, ...]`. Both the
/// AP200 and the TopScan reply `... 08 08 ...` for the W211.
fn parse_five_baud_reply(reply: &Frame) -> BackendResult<[u8; 2]> {
    if reply.kind_or_status != 0 {
        return Err(BackendError::Failed(format!(
            "FIVE_BAUD_INIT status 0x{:x}",
            reply.kind_or_status
        )));
    }
    if reply.payload.len() >= 6 {
        Ok([reply.payload[4], reply.payload[5]])
    } else {
        Err(BackendError::Protocol("short FIVE_BAUD_INIT reply".into()))
    }
}

/// Every adapter profile, in one place. The manager maps kind ids and
/// Bluetooth names to profiles only through this list.
/// Order matters for Bluetooth names: the first match wins, so the AP2500
/// (`AP-25…`) comes before the AP200 (`AP-…`).
pub static PROFILES: &[&DeviceProfile] = &[&AP2500_PROFILE, &AP200_PROFILE, &TOPSCAN_PROFILE];

/// The profile whose kind id (`name`) is `kind` (case-insensitive).
pub fn profile_by_name(kind: &str) -> Option<&'static DeviceProfile> {
    PROFILES.iter().copied().find(|p| p.name.eq_ignore_ascii_case(kind.trim()))
}

/// True if a Bluetooth device name matches one of `hints`: lowercase
/// substrings, or `^prefix` for "starts with". Shared by macOS, Windows and
/// the manager's inventory.
pub fn bt_name_matches(name: &str, hints: &[&str]) -> bool {
    let lower = name.to_lowercase();
    hints.iter().any(|h| match h.strip_prefix('^') {
        Some(p) => lower.starts_with(p),
        None => lower.contains(h),
    })
}

/// The profile whose Bluetooth name hints match `name`, if any.
pub fn profile_for_bt_name(name: &str) -> Option<&'static DeviceProfile> {
    PROFILES.iter().copied().find(|p| bt_name_matches(name, p.bt_hints))
}

/// Filter paired Bluetooth `(mac, name)` entries to those owned by `profile`
/// using full [`profile_for_bt_name`] precedence so a more specific profile
/// (e.g. `AP-25*` for AP2500) is never stolen by a broader hint (`^ap-` for AP200).
pub fn filter_bt_macs_for_profile(
    profile: &DeviceProfile,
    paired: &[(String, String)],
) -> Vec<String> {
    let known = PROFILES.iter().any(|p| p.name == profile.name);
    paired
        .iter()
        .filter(|(_, name)| {
            if known {
                profile_for_bt_name(name).map(|p| p.name) == Some(profile.name)
            } else {
                bt_name_matches(name, profile.bt_hints)
            }
        })
        .map(|(addr, _)| addr.clone())
        .collect()
}

/// Discover paired macOS Bluetooth MAC addresses belonging to `profile`,
/// respecting [`profile_for_bt_name`] specificity.
#[cfg(target_os = "macos")]
pub fn discover_macos_macs_for_profile(profile: &DeviceProfile) -> Vec<String> {
    let paired = rfcomm::paired_devices();
    filter_bt_macs_for_profile(profile, &paired)
}

/// Identify the adapter from its ReadVersion string. Only positive matches:
/// the TopScan reports `TopScanV9 <date> V1.63` (bootloader: `... V1.32`)
/// whichever Open handshake was used (FINDINGS F-039); the AP200 reports a
/// bare `<date> <time>  V2.06`, so anything else keeps the configured profile.
pub fn detect_profile(version: &str) -> Option<DeviceProfile> {
    version.trim_start().starts_with("TopScan").then(|| TOPSCAN_PROFILE.clone())
}

impl J2534RpcBackend {
    /// Switch to the profile the adapter identifies as, if it differs from
    /// the configured one. Lets the production DLL (which starts with the
    /// AP200 profile) drive a TopScan held by the manager without sending it
    /// AP200 ProtocolIDs (FINDINGS F-040). The Open already sent is fine: the
    /// TopScan accepts the AP200 handshake (F-039). A profile with the same
    /// name (e.g. an `--ab` variant) is kept as is.
    fn apply_detected_profile(&mut self, version: &str) {
        if let Some(p) = detect_profile(version) {
            if p.name != self.profile.name {
                crate::trace::log(format_args!(
                    "adapter identified as {} from ReadVersion {version:?}; switching profile from {}",
                    p.name, self.profile.name
                ));
                self.profile = p;
            }
        }
    }

    /// Open the hardware link directly (no manager), the same way for every
    /// adapter. On macOS, find the paired device by the profile's Bluetooth
    /// name hints and open native RFCOMM channel 1 (proven on the AP200 and
    /// the TopScan; the `/dev/cu.*` ttys are unreliable or phantom, FINDINGS
    /// F-035/F-042). Otherwise, or if that fails, use the SPP serial port.
    /// Note: native RFCOMM delivers RX on the main dispatch queue, so the host
    /// process must pump the main run loop (ISSUES I-017).
    fn direct_hw_link(&self) -> BackendResult<LiveLink> {
        let mut last_rfcomm_err = None;
        #[cfg(target_os = "macos")]
        if !self.profile.bt_hints.is_empty() && std::env::var("VCIBRIDGE_PORT").is_err() {
            for mac in discover_macos_macs_for_profile(&self.profile) {
                match LiveLink::open_rfcomm(&mac, self.spec.clone(), self.profile.bt_hints) {
                    Ok(l) => return Ok(l),
                    Err(e) => last_rfcomm_err = Some(e),
                }
            }
        }
        let path = match port_path() {
            Some(p) => p,
            None => return Err(last_rfcomm_err.unwrap_or(BackendError::NotConnected)),
        };
        LiveLink::open(&path, self.spec.clone())
    }

    /// The five-baud init request itself (ioctl `0x10000`, `[1, addr]`),
    /// identical on the wire for every adapter; only the setup around it
    /// differs per [`FiveBaudStyle`].
    fn five_baud_request(
        &self,
        channel: BackendChannel,
        address_byte: u8,
        timeout: Duration,
    ) -> BackendResult<Frame> {
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let mut p = [0u8; 8];
        p[0..4].copy_from_slice(&1u32.to_le_bytes());
        p[4..8].copy_from_slice(&(address_byte as u32).to_le_bytes());
        link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            cmd::IOCTL_FIVE_BAUD_INIT_AUTEL,
            &p,
            timeout.max(FIVE_BAUD_REPLY_TIMEOUT),
        )
    }

    pub fn with_spec(spec: WireSpec) -> Self {
        J2534RpcBackend {
            spec,
            ..Default::default()
        }
    }

    /// Build the backend for a non-AP200 device sharing the same wire
    /// protocol (e.g. `J2534RpcBackend::with_profile(TOPSCAN_PROFILE)`).
    pub fn with_profile(profile: DeviceProfile) -> Self {
        J2534RpcBackend {
            firmware_version: profile.fw_version_hint.into(),
            profile,
            ..Default::default()
        }
    }

    /// Force the transport to a TCP address (bypasses daemon/serial probing).
    pub fn with_tcp_transport(mut self, addr: impl Into<String>) -> Self {
        self.transport_override = Some(addr.into());
        self
    }

    /// Force the transport to a serial device path (bypasses daemon probing).
    pub fn with_serial_transport(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.transport_override = Some(path.into().to_string_lossy().into_owned());
        self
    }

    /// Force the transport with a raw address string (`host:port`, a serial
    /// device path, or `rfcomm://[mac][;tty]`).
    pub fn with_transport_override(mut self, addr: impl Into<String>) -> Self {
        self.transport_override = Some(addr.into());
        self
    }

    /// Force the transport to the native Bluetooth RFCOMM link. `mac` is
    /// the adapter's address; `tty` (optional) is the phantom serial port
    /// to open first. macOS only.
    pub fn with_rfcomm_transport(mut self, mac: Option<&str>, tty: Option<&str>) -> Self {
        let addr = match (mac, tty) {
            (Some(m), Some(t)) => format!("rfcomm://{m};{t}"),
            (Some(m), None) => format!("rfcomm://{m}"),
            (None, Some(t)) => format!("rfcomm://;{t}"),
            (None, None) => "rfcomm://".to_string(),
        };
        self.transport_override = Some(addr);
        self
    }

    /// Use a socket that carries the adapter's bytes as the only transport
    /// (Android: the app relays its Bluetooth RFCOMM socket into the other
    /// end). This process owns the hardware link, so the keepalive runs.
    #[cfg(unix)]
    pub fn with_stream_transport(mut self, stream: std::os::unix::net::UnixStream) -> Self {
        self.stream_transport = Some(stream);
        self
    }

    /// Use a custom cross-platform byte-stream factory as the sole transport
    /// (no daemon probing, no fallback). `owns_hw_link` controls whether
    /// `J2534RpcBackend` spawns its own 3 s idle keepalive thread.
    pub fn with_io_transport<F, S>(mut self, owns_hw_link: bool, factory: F) -> Self
    where
        F: Fn() -> BackendResult<S> + Send + 'static,
        S: std::io::Read + std::io::Write + Send + 'static,
    {
        self.io_transport = Some((
            Box::new(move || Ok(Box::new(factory()?) as Box<dyn IoStream>)),
            owns_hw_link,
        ));
        self
    }
    /// Register `id` on the single cooperative `RxScheduler` if enabled.
    fn spawn_rx_pump_if_needed(&mut self, id: u32) {
        if !self.use_rx_pump {
            return;
        }
        let Some(&(_, caller_proto, _)) = self.channels.get(&id) else {
            return;
        };
        let Some(link) = self.link.clone() else {
            return;
        };
        let restore_checksum = self
            .kline_checksum_channels
            .contains(&id)
            .then_some(self.profile.rx_unframed_checksum_stripped);
        let sched = self
            .rx_scheduler
            .get_or_insert_with(|| RxScheduler::spawn(link, self.spec.clone()));
        let _ = sched.add_channel(id, caller_proto, restore_checksum);
    }

    fn rx_shared(&self, id: u32) -> Option<Arc<RxShared>> {
        self.rx_scheduler.as_ref().and_then(|s| s.get_shared(id))
    }

    /// Record a caller-explicit `SET_CONFIG` `(param, value)` pair on `channel_id`,
    /// preserving insertion order and updating in place on repeat writes.
    fn record_explicit_config(&mut self, channel_id: u32, param: u32, value: u32) {
        let list = self.channel_explicit_configs.entry(channel_id).or_default();
        if let Some(entry) = list.iter_mut().find(|(p, _)| *p == param) {
            entry.1 = value;
        } else {
            list.push((param, value));
        }
    }

    /// Append the K-line additive checksum when `channel_id` is in host TX
    /// checksum mode (`ISO9141` without `ISO9141_NO_CHECKSUM`, or `ISO14230`
    /// after Autel's `0x8002` 5-baud reopen). Shared by `transmit` and
    /// `start_periodic_msg` (ISSUES I-035).
    fn prepare_kline_tx_msg(&self, channel_id: u32, wm: &mut Msg) {
        if self.kline_tx_checksum_channels.contains(&channel_id) {
            let n = wm.data.len();
            let has_cs = n > 1 && wm.data[n - 1] == kline_checksum(&wm.data[..n - 1]);
            if n > 0 && !has_cs {
                let c = kline_checksum(&wm.data);
                wm.data.push(c);
                // As in the vendor captures: index = data size incl. checksum.
                wm.extra_data_index = wm.data.len() as u32;
            }
        }
    }

    fn send_set_config_raw(
        &self,
        link: &LiveLink,
        channel_id: u32,
        param: u32,
        wire_value: u32,
    ) -> BackendResult<()> {
        let mut p = [0u8; 12];
        p[0..4].copy_from_slice(&1u32.to_le_bytes());
        p[4..8].copy_from_slice(&param.to_le_bytes());
        p[8..12].copy_from_slice(&wire_value.to_le_bytes());
        let reply = link.request(
            &self.spec,
            channel_id,
            kind::IOCTL,
            cmd::IOCTL_SET_CONFIG,
            &p,
            Duration::from_secs(1),
        )?;
        if reply.kind_or_status != 0 {
            return Err(BackendError::Failed(format!(
                "SET_CONFIG(0x{param:x}=0x{wire_value:x}) status 0x{:x}",
                reply.kind_or_status
            )));
        }
        Ok(())
    }

    fn send_filter_raw(
        &self,
        link: &LiveLink,
        channel_id: u32,
        wire_proto: u32,
        filter_type: u32,
        mask: &[u8],
        pattern: &[u8],
        flow_control: &[u8],
        tx_flags: u32,
    ) -> BackendResult<Option<u32>> {
        // Forward caller/engine `tx_flags` verbatim (audit M-2: persona
        // `force_iso15765_fc_pad` is applied in `engine.rs`, so strict
        // standard-j2534-2 callers can also create unpadded ISO-TP filters).
        let mk_msg = |bytes: &[u8]| {
            let mut m = Msg::new(wire_proto, bytes.to_vec());
            m.tx_flags = tx_flags;
            // Align-4 records for every adapter. The TopScan app pads the
            // data area to 12 bytes, but align-4 works (FINDINGS F-037).
            encode_wire_msg(&m)
        };
        let mut p = Vec::with_capacity(140);
        p.extend_from_slice(&filter_type.to_le_bytes());
        p.extend_from_slice(&mk_msg(mask));
        p.extend_from_slice(&mk_msg(pattern));
        if filter_type == j2534_spec::filter::FLOW_CONTROL_FILTER && !flow_control.is_empty() {
            p.extend_from_slice(&mk_msg(flow_control));
        }
        let reply = link.request(
            &self.spec,
            channel_id,
            kind::J2534,
            cmd::START_MSG_FILTER,
            &p,
            Duration::from_secs(1),
        )?;
        if reply.kind_or_status != 0 {
            return Err(BackendError::Failed(format!(
                "PassThruStartMsgFilter status 0x{:x}",
                reply.kind_or_status
            )));
        }
        let fid = if reply.payload.len() >= 4 {
            Some(u32::from_le_bytes(reply.payload[0..4].try_into().unwrap()))
        } else {
            None
        };
        Ok(fid)
    }

    fn send_periodic_raw(
        &self,
        link: &LiveLink,
        channel_id: u32,
        wire_proto: u32,
        msg: &Msg,
        interval_ms: u32,
    ) -> BackendResult<Option<u32>> {
        let mut wm = msg.clone();
        wm.protocol_id = wire_proto;
        self.prepare_kline_tx_msg(channel_id, &mut wm);
        let mut p = Vec::with_capacity(64);
        p.extend_from_slice(&interval_ms.to_le_bytes());
        p.extend_from_slice(&encode_wire_msg(&wm));
        let reply = link.request(
            &self.spec,
            channel_id,
            kind::J2534,
            cmd::START_PERIODIC_MSG,
            &p,
            Duration::from_secs(1),
        )?;
        if reply.kind_or_status != 0 {
            return Err(BackendError::Failed(format!(
                "PassThruStartPeriodicMsg status 0x{:x}",
                reply.kind_or_status
            )));
        }
        let pid = if reply.payload.len() >= 4 {
            Some(u32::from_le_bytes(reply.payload[0..4].try_into().unwrap()))
        } else {
            Some(1)
        };
        Ok(pid)
    }

    fn replay_filters(&mut self, link: &LiveLink, channel_id: u32, wire_proto: u32) {
        let Some(filters) = self.channel_filters.get(&channel_id).cloned() else {
            return;
        };
        let mut updated = Vec::with_capacity(filters.len());
        for mut f in filters {
            if let Ok(Some(new_fid)) = self.send_filter_raw(
                link,
                channel_id,
                wire_proto,
                f.filter_type,
                &f.mask,
                &f.pattern,
                &f.flow_control,
                f.tx_flags,
            ) {
                f.current_fw_id = new_fid;
            }
            updated.push(f);
        }
        self.channel_filters.insert(channel_id, updated);
    }

    fn replay_periodics(&mut self, link: &LiveLink, channel_id: u32, wire_proto: u32) {
        let Some(periodics) = self.channel_periodics.get(&channel_id).cloned() else {
            return;
        };
        let mut updated = Vec::with_capacity(periodics.len());
        for mut per in periodics {
            if let Ok(Some(new_pid)) =
                self.send_periodic_raw(link, channel_id, wire_proto, &per.msg, per.interval_ms)
            {
                per.current_fw_id = new_pid;
            }
            updated.push(per);
        }
        self.channel_periodics.insert(channel_id, updated);
    }

    /// Ensure a `_PS` channel whose hardware driver stays unbound until
    /// `SET_CONFIG(J1962_PINS)` (TopScan `V1.63`, FINDINGS F-040/F-065) has
    /// default OBD pins bound before running channel I/O or `FIVE_BAUD_INIT`.
    fn ensure_channel_pinned(&mut self, channel: BackendChannel) -> BackendResult<()> {
        let needs_default = matches!(
            self.channel_kline_cfg.get(&channel.0),
            Some(&(_, _, None))
        );
        if needs_default {
            if let Some(&(_, _, wire_proto)) = self.channels.get(&channel.0) {
                let flags = self
                    .channel_kline_cfg
                    .get(&channel.0)
                    .map(|c| c.0)
                    .unwrap_or(0);
                if let Some(mut def_pins) = default_j1962_pins(wire_proto) {
                    if def_pins == 0x070F
                        && (flags & j2534_spec::connect_flags::ISO9141_K_LINE_ONLY) != 0
                    {
                        def_pins = 0x0700;
                    }
                    self.set_config(channel, j2534_spec::config::J1962_PINS, def_pins)?;
                }
            }
        }
        Ok(())
    }
}

impl VciBackend for J2534RpcBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: self.profile.name.into(),
            description: format!("{} ({})", self.profile.description, device_serial()),
            firmware_version: self.firmware_version.clone(),
            protocols: self.profile.protocols.to_vec(),
            pin_mux: self.profile.pin_mux,
            stamps_rx_time: true,
            max_flow_control_filters: self.profile.max_flow_control_filters,
            max_pass_filters: self.profile.max_pass_filters,
            max_block_filters: self.profile.max_block_filters,
            max_periodic_msgs: self.profile.max_periodic_msgs,
            max_hw_channels: self.profile.max_hw_channels,
            max_can_controllers: self.profile.max_can_controllers,
            dedicated_can0_pins: self.profile.dedicated_can0_pins,
        }
    }

    fn open(&mut self) -> BackendResult<()> {
        let io_link = match &self.io_transport {
            Some((factory, owns_hw)) => {
                let s = factory()?;
                Some(LiveLink::over_socket(s, self.spec.clone(), *owns_hw))
            }
            None => None,
        };
        #[cfg(unix)]
        let stream_link = if io_link.is_some() {
            None
        } else {
            match &self.stream_transport {
                Some(s) => Some(LiveLink::open_unix(s, self.spec.clone())?),
                None => None,
            }
        };
        #[cfg(not(unix))]
        let stream_link: Option<LiveLink> = None;
        let link = if let Some(l) = io_link.or(stream_link) {
            l
        } else if let Some(addr) = self.transport_override.clone() {
            // Explicit transport: no daemon probing, no fallback — a missing
            // transport means "not connected". A `host:port` value opens TCP
            // (e.g. a vcibridge-manager RPC port); anything else is a serial
            // device path (e.g. macOS /dev/cu.<adapter> for a paired SPP link).
            if let Some(rest) = addr.strip_prefix("rfcomm://") {
                LiveLink::open_rfcomm(rest, self.spec.clone(), self.profile.bt_hints)?
            } else if addr.contains(":") && !addr.starts_with('/') {
                LiveLink::open_tcp(&addr, self.spec.clone())?
            } else {
                LiveLink::open(std::path::Path::new(&addr), self.spec.clone())?
            }
        } else if let Some(addr) = daemon_addr() {
            if let Ok(tcp_link) = LiveLink::open_tcp(&addr, self.spec.clone()) {
                tcp_link
            } else {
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
                    let mut connected_tcp = None;
                    for _ in 0..10 {
                        thread::sleep(Duration::from_millis(300));
                        if let Ok(t) = LiveLink::open_tcp(&addr, self.spec.clone()) {
                            connected_tcp = Some(t);
                            break;
                        }
                    }
                    if let Some(t) = connected_tcp {
                        t
                    } else {
                        self.direct_hw_link()?
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    self.direct_hw_link()?
                }
            }
        } else {
            self.direct_hw_link()?
        };
        // Send PassThruOpen handshake once; if the daemon is running in Disconnected state,
        // ask it via HTTP (/api/connect-serial) to establish the Bluetooth RFCOMM link.
        // Only when the link goes to the daemon (TCP): with a hardware link of our
        // own there is no daemon to ask, and on Android another app could be
        // listening on that port.
        if link
            .request(
                &self.spec,
                DEVICE_CHANNEL,
                kind::J2534,
                cmd::OPEN,
                &self.profile.open_handshake,
                Duration::from_millis(600),
            )
            .is_err()
        {
            if link.owns_hw_link {
                // No daemon to ask; the retry below still runs.
            } else if let Ok(mut http) = std::net::TcpStream::connect_timeout(
                &"127.0.0.1:25341".parse().unwrap(),
                Duration::from_millis(200),
            ) {
                use std::io::{Read, Write};
                let _ = http.set_read_timeout(Some(Duration::from_secs(6)));
                let _ = http.write_all(
                    b"POST /api/connect-serial HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
                let _ = http.flush();
                let mut resp = [0u8; 256];
                let _ = http.read(&mut resp);
            }
            let _ = link.request(
                &self.spec,
                DEVICE_CHANNEL,
                kind::J2534,
                cmd::OPEN,
                &self.profile.open_handshake,
                Duration::from_millis(1200),
            );
        }
        let mut got_version = false;
        for _ in 0..4 {
            if let Ok(reply) = link.request(
                &self.spec,
                DEVICE_CHANNEL,
                kind::J2534,
                cmd::READ_VERSION,
                &[],
                Duration::from_millis(700),
            ) {
                if reply.payload.len() >= 28 {
                    let nul = reply
                        .payload
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(reply.payload.len());
                    if let Ok(s) = std::str::from_utf8(&reply.payload[..nul]) {
                        if let Some(ver) = s.split_whitespace().last() {
                            self.firmware_version = ver.to_string();
                        }
                        let s = s.to_string();
                        self.apply_detected_profile(&s);
                    }
                }
                // TopScan: ReadVersion answers with kind_or_status == 1 while
                // the device sits in its bootloader (firmware V1.32 string).
                // Sending anything else there is pointless — and the opcodes
                // that "fix" it are exactly what bricked it once.
                if self.profile.firmware_status && reply.kind_or_status == 1 {
                    return Err(BackendError::Failed(format!(
                        "{} is in its bootloader (ReadVersion status 1, version {:?}). \
                         Restore the application firmware first: see \
                         docs/TOPSCAN_FIRMWARE_RESTORE.md",
                        self.profile.name, self.firmware_version
                    )));
                }
                got_version = true;
                break;
            }
        }
        if !got_version {
            return Err(BackendError::NotConnected);
        }
        let link = Arc::new(link);
        if link.owns_hw_link {
            let stop = Arc::new(AtomicBool::new(false));
            let (ka_link, ka_stop, spec) = (link.clone(), stop.clone(), self.spec.clone());
            let h = thread::spawn(move || {
                while !ka_stop.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(250));
                    ka_link.keepalive_if_idle(&spec, LINK_KEEPALIVE_IDLE);
                }
            });
            self.keepalive = Some((stop, h));
        }
        self.link = Some(link);
        Ok(())
    }

    fn close(&mut self) {
        if let Some((stop, h)) = self.keepalive.take() {
            stop.store(true, Ordering::SeqCst);
            let _ = h.join();
        }
        if let Some(mut sched) = self.rx_scheduler.take() {
            sched.stop(); // joins the single reader; it holds a link clone
        }
        self.link = None;
        self.channels.clear();
        self.channel_kline_cfg.clear();
        self.channel_explicit_configs.clear();
        self.channel_filters.clear();
        self.channel_periodics.clear();
        self.kline_checksum_channels.clear();
        self.kline_tx_checksum_channels.clear();
    }

    fn is_alive(&self) -> bool {
        self.link.is_some()
    }

    fn start_channel(
        &mut self,
        protocol_id: u32,
        flags: u32,
        data_rate: u32,
    ) -> BackendResult<BackendChannel> {
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let id = self.next_channel;
        self.next_channel = self.next_channel.wrapping_add(1);
        let wire_proto = (self.profile.wire_proto)(protocol_id);
        // PassThruConnect (kind 0, opcode 2): [wire_proto: u32, flags: u32, baud_rate: u32]
        let mut p = Vec::with_capacity(12);
        p.extend_from_slice(&wire_proto.to_le_bytes());
        p.extend_from_slice(&flags.to_le_bytes());
        p.extend_from_slice(&data_rate.to_le_bytes());
        let reply = link.request(
            &self.spec,
            id,
            kind::J2534,
            cmd::CONNECT,
            &p,
            Duration::from_secs(2),
        )?;
        if reply.kind_or_status != 0 {
            return Err(BackendError::Failed(format!(
                "PassThruConnect returned status 0x{:x}",
                reply.kind_or_status
            )));
        }
        // Post-Connect configuration: AP200/AP2500 bind default `J1962_PINS`
        // immediately on `_PS` channels; TopScan auto-binds inside `Connect` for
        // plain `1..6` and leaves `_PS` unbound until `SET_CONFIG(J1962_PINS)`.
        let mut bound_pins: Option<u32> = auto_bound_j1962_pins(wire_proto, flags);
        for (param, mut value) in (self.profile.post_connect)(wire_proto) {
            if param == j2534_spec::config::J1962_PINS
                && value == 0x070F
                && (flags & j2534_spec::connect_flags::ISO9141_K_LINE_ONLY) != 0
            {
                // When ISO9141_K_LINE_ONLY (0x1000) is set, bind only Pin 7
                // (0x0700, pin2=0) rather than 0x070F (which ties OBD Pin 15
                // to the L-line driver and contends with Pin 15 K-line ECUs).
                value = 0x0700;
            }
            if param == j2534_spec::config::J1962_PINS && (value & 0xFFFF) != 0 {
                bound_pins = Some(value & 0xFFFF);
            }
            let mut cfg = [0u8; 12];
            cfg[0..4].copy_from_slice(&1u32.to_le_bytes());
            cfg[4..8].copy_from_slice(&param.to_le_bytes());
            cfg[8..12].copy_from_slice(&value.to_le_bytes());
            let _ = link.request(
                &self.spec,
                id,
                kind::IOCTL,
                cmd::IOCTL_SET_CONFIG,
                &cfg,
                Duration::from_secs(1),
            );
        }
        self.channels
            .insert(id, (BackendChannel(id), protocol_id, wire_proto));
        self.channel_kline_cfg
            .insert(id, (flags, data_rate, bound_pins));
        let checksum_mode = (self.profile.is_kline)(wire_proto)
            && flags & j2534_spec::connect_flags::ISO9141_NO_CHECKSUM == 0;
        // Checksum mode (no ISO9141_NO_CHECKSUM): both firmwares strip the
        // RX checksum, so the driver restores it as J2534 specifies (DAS
        // depends on it; FINDINGS F-041, F-043).
        //
        // On TX, both AP2500/AP200 (`0x08030A56`, shared by ISO9141_PS and
        // ISO14230_PS) and TopScan append the checksum in firmware whenever
        // `connect_flags & 0x0200 == 0`. Only Autel's `0x8002` 5-baud
        // descriptor (`0x080234AC`, FINDINGS F-062) silently sets `0x0200` on
        // the firmware channel, so `kline_tx_checksum_channels` is enabled
        // there — never eagerly at `start_channel` (otherwise ISO9141 +
        // FAST_INIT double-appends a checksum and corrupts Sprinter CR3 frames).
        if checksum_mode {
            self.kline_checksum_channels.insert(id);
        }
        // Only start polling `READ_MSGS` once the channel's pins are bound; on
        // un-pinned `_PS` channels (`bound_pins == None`), `set_config(J1962_PINS)`
        // (or `ensure_channel_pinned`) starts the pump right after binding.
        if bound_pins.is_some() {
            self.spawn_rx_pump_if_needed(id);
        }
        Ok(BackendChannel(id))
    }

    fn stop_channel(&mut self, channel: BackendChannel) -> BackendResult<()> {
        if let Some(sched) = self.rx_scheduler.as_ref() {
            sched.remove_channel(channel.0);
        }
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let _ = link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            cmd::IOCTL_CLEAR_PERIODIC_MSGS,
            &[],
            Duration::from_secs(1),
        );
        link.request(
            &self.spec,
            channel.0,
            kind::J2534,
            cmd::DISCONNECT,
            &[],
            Duration::from_secs(2),
        )?;
        self.channels.remove(&channel.0);
        self.channel_kline_cfg.remove(&channel.0);
        self.channel_explicit_configs.remove(&channel.0);
        self.channel_filters.remove(&channel.0);
        self.channel_periodics.remove(&channel.0);
        self.kline_checksum_channels.remove(&channel.0);
        self.kline_tx_checksum_channels.remove(&channel.0);
        Ok(())
    }

    fn transmit(
        &mut self,
        channel: BackendChannel,
        msgs: &[Msg],
        timeout: Duration,
    ) -> BackendResult<usize> {
        self.ensure_channel_pinned(channel)?;
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let wire_proto = self
            .channels
            .get(&channel.0)
            .map(|(_, _, wp)| *wp)
            .ok_or_else(|| BackendError::InvalidParam("unknown channel".into()))?;
        let timeout_ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        let mut accepted = 0;
        for m in msgs {
            let mut wm = m.clone();
            wm.protocol_id = wire_proto;
            self.prepare_kline_tx_msg(channel.0, &mut wm);
            let mut payload = Vec::with_capacity(72);
            // WriteMsgs header: AP200 uses [num_msgs | 0x8000_0000, timeout_ms,
            // wire_msg...]; the TopScan app sends plain [1, timeout_ms, ...].
            let count_word = if self.profile.simple_write_header {
                1u32
            } else {
                0x8000_0001
            };
            payload.extend_from_slice(&count_word.to_le_bytes());
            payload.extend_from_slice(&timeout_ms.to_le_bytes());
            payload.extend_from_slice(&encode_wire_msg(&wm));
            let reply = link.request(
                &self.spec,
                channel.0,
                kind::J2534,
                cmd::WRITE_MSGS,
                &payload,
                timeout.max(Duration::from_millis(500)),
            )?;
            if reply.kind_or_status != 0 {
                return Err(BackendError::Failed(format!(
                    "PassThruWriteMsgs status 0x{:x}",
                    reply.kind_or_status
                )));
            }
            accepted += 1;
        }
        Ok(accepted)
    }

    fn receive(
        &mut self,
        channel: BackendChannel,
        want: usize,
        timeout: Duration,
    ) -> BackendResult<Vec<Msg>> {
        self.ensure_channel_pinned(channel)?;
        if let Some(shared) = self.rx_shared(channel.0) {
            return receive_from_pump(&shared, want, timeout);
        }
        // Fallback (reader disabled): poll the adapter for the caller.
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let caller_proto = self
            .channels
            .get(&channel.0)
            .map(|(_, cp, _)| *cp)
            .ok_or_else(|| BackendError::InvalidParam("unknown channel".into()))?;
        let restore_checksum = self
            .kline_checksum_channels
            .contains(&channel.0)
            .then_some(self.profile.rx_unframed_checksum_stripped);
        let mut out = Vec::new();
        let mut deadline = Instant::now() + timeout;
        while out.len() < want {
            let rem_ms = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(500) as u32;
            // Ask the adapter to wait only as long as the caller allows.
            let poll_ms = rem_ms.max(MIN_POLL_MS);
            let reply = link.request(
                &self.spec,
                channel.0,
                kind::J2534,
                cmd::READ_MSGS,
                &read_msgs_payload(poll_ms),
                Duration::from_millis((poll_ms + 500) as u64),
            )?;
            let (msgs, saw_som_only) = decode_read_reply(&reply, caller_proto, restore_checksum);
            if saw_som_only {
                deadline = deadline.max(Instant::now() + Duration::from_millis(2000));
            }
            out.extend(msgs);
            if Instant::now() >= deadline {
                break;
            }
        }
        if out.is_empty() {
            return Err(BackendError::Timeout);
        }
        Ok(out)
    }

    fn clear_tx(&mut self, channel: BackendChannel) -> BackendResult<()> {
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let _ = link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            cmd::IOCTL_CLEAR_TX_BUFFER,
            &[],
            Duration::from_secs(1),
        )?;
        Ok(())
    }

    fn clear_rx(&mut self, channel: BackendChannel) -> BackendResult<()> {
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let clear = |link: &LiveLink| {
            link.request(
                &self.spec,
                channel.0,
                kind::IOCTL,
                cmd::IOCTL_CLEAR_RX_BUFFER,
                &[],
                Duration::from_secs(1),
            )
        };
        if let Some(shared) = self.rx_shared(channel.0) {
            // Clear between polls: adapter buffer first, then our queue.
            let _gate = shared.gate.lock().unwrap_or_else(|e| e.into_inner());
            clear(link)?;
            shared.state.lock().unwrap_or_else(|e| e.into_inner()).queue.clear();
        } else {
            // No reader, so nothing else is waiting on the link: drop stray
            // late replies along with the adapter's buffer.
            let _ = link.drain();
            clear(link)?;
        }
        Ok(())
    }

    fn set_config(&mut self, channel: BackendChannel, param: u32, value: u32) -> BackendResult<()> {
        if param == j2534_spec::config::J1962_PINS && !self.profile.pin_mux {
            crate::trace::log(format_args!(
                "{}: J1962_PINS=0x{value:X} accepted, not sent (no pin mux)",
                self.profile.name
            ));
            return Ok(());
        }
        if param != j2534_spec::config::J1962_PINS {
            self.record_explicit_config(channel.0, param, value);
            if param == j2534_spec::config::DATA_RATE && value != 0 {
                if let Some(cfg) = self.channel_kline_cfg.get_mut(&channel.0) {
                    cfg.1 = value;
                }
            }
            // If a `_PS` channel has not yet been bound to physical pins
            // (TopScan `remux_reopens_channel`), defer hardware `SET_CONFIG`
            // until `J1962_PINS` binds `[channel + 0x178]` (ISSUES I-034).
            if matches!(self.channel_kline_cfg.get(&channel.0), Some(&(_, _, None))) {
                return Ok(());
            }
            let link = self.link.as_ref().ok_or(BackendError::NotConnected)?.clone();
            return self.send_set_config_raw(&link, channel.0, param, value);
        }

        // `J1962_PINS (0x8001)` normalization (ISSUES I-034):
        // Standard J2534-2 uses 16-bit `0x0000_P1P2`; legacy Autel callers may
        // supply `0xFFFF_P1P2`; TopScan K-line accepts bits `16..23` as a 3rd pin.
        // Reject arbitrary invalid upper bits rather than forwarding raw garbage.
        let upper = value & 0xFFFF_0000;
        let low16 = (value & 0xFFFF) as u16;
        if !self.profile.remux_reopens_channel && upper != 0 && upper != 0xFFFF_0000 {
            if (value & 0xFF00_0000) == 0 {
                return Err(BackendError::NotSupported(
                    "J1962_PINS 3rd K-line pin (bits 16..23)",
                ));
            }
            return Err(BackendError::InvalidParam(format!(
                "invalid J1962_PINS upper word 0x{value:08x}"
            )));
        }
        if self.profile.remux_reopens_channel
            && upper != 0
            && upper != 0xFFFF_0000
            && (value & 0xFF00_0000) != 0
        {
            return Err(BackendError::InvalidParam(format!(
                "invalid J1962_PINS upper byte 0x{value:08x}"
            )));
        }

        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?.clone();
        let was_unpinned = matches!(self.channel_kline_cfg.get(&channel.0), Some(&(_, _, None)));
        let mut reopened = false;
        let pump_shared = self.rx_shared(channel.0);
        let mut gate_guard = None;

        let target_pins24: u32 = if upper == 0xFFFF_0000 {
            low16 as u32
        } else {
            value & 0x00FF_FFFF
        };
        let wire_value = if self.profile.remux_reopens_channel {
            // TopScan (`0x08036992`/`0x08051A5A`/`0x08047220`, FINDINGS F-065):
            // - bits 16..23 carry an optional 3rd K-line pin (`0xFFFF_0000`
            //   must NOT be injected);
            // - once pins are bound (`Some(cur)`), switching to different pins
            //   (including clearing pin3, audit M-4a) reopens the channel as `_PS`.
            let existing = self.channel_kline_cfg.get(&channel.0).copied();
            if let Some((flags, baud_rate, Some(cur_pins))) = existing {
                if cur_pins == target_pins24 {
                    self.spawn_rx_pump_if_needed(channel.0);
                    return Ok(());
                }
                if let Some(&(_, caller_proto, _)) = self.channels.get(&channel.0) {
                    let ps_proto = wire_protocol_id_ps(caller_proto);
                    gate_guard = pump_shared
                        .as_ref()
                        .map(|s| s.gate.lock().unwrap_or_else(|e| e.into_inner()));
                    let _ = link.request(
                        &self.spec,
                        channel.0,
                        kind::J2534,
                        cmd::DISCONNECT,
                        &[],
                        Duration::from_secs(2),
                    )?;
                    let mut conn = Vec::with_capacity(12);
                    conn.extend_from_slice(&ps_proto.to_le_bytes());
                    conn.extend_from_slice(&flags.to_le_bytes());
                    conn.extend_from_slice(&baud_rate.to_le_bytes());
                    let crep = link.request(
                        &self.spec,
                        channel.0,
                        kind::J2534,
                        cmd::CONNECT,
                        &conn,
                        Duration::from_secs(2),
                    )?;
                    if crep.kind_or_status != 0 {
                        return Err(BackendError::Failed(format!(
                            "PassThruConnect(_PS 0x{ps_proto:x}) returned status 0x{:x}",
                            crep.kind_or_status
                        )));
                    }
                    self.channels
                        .insert(channel.0, (channel, caller_proto, ps_proto));
                    if let Some(cfg) = self.channel_kline_cfg.get_mut(&channel.0) {
                        cfg.2 = None;
                    }
                    reopened = true;
                }
            }
            if upper == 0xFFFF_0000 {
                value & 0xFFFF
            } else {
                value & 0x00FF_FFFF
            }
        } else if upper == 0 && low16 != 0 {
            // AP200/AP2500 (`0x08024FF4`, FINDINGS F-060): once `post_connect`
            // has bound default pins, in-place re-mux requires `0xFFFF_0000`.
            0xFFFF_0000 | value
        } else {
            value
        };

        self.send_set_config_raw(&link, channel.0, param, wire_value)?;

        if low16 != 0 {
            if let Some(cfg) = self.channel_kline_cfg.get_mut(&channel.0) {
                cfg.2 = Some(target_pins24);
            }
            // Replay any caller-explicit `SET_CONFIG`s that were queued before
            // initial `_PS` pinning or lost during a TopScan remux reopen, plus
            // active filters and periodics on reopen (ISSUES I-034).
            if was_unpinned || reopened {
                if let Some(explicit) = self.channel_explicit_configs.get(&channel.0).cloned() {
                    for (ep, ev) in explicit {
                        let _ = self.send_set_config_raw(&link, channel.0, ep, ev);
                    }
                }
            }
            if reopened {
                if let Some(&(_, _, wire_proto)) = self.channels.get(&channel.0) {
                    self.replay_filters(&link, channel.0, wire_proto);
                    self.replay_periodics(&link, channel.0, wire_proto);
                }
            }
            drop(gate_guard);
            self.spawn_rx_pump_if_needed(channel.0);
        }
        Ok(())
    }

    /// Ask the adapter for its live value. Any failure or unrecognized reply
    /// returns `None`, and the engine answers from its stored value instead.
    fn get_config(&mut self, channel: BackendChannel, param: u32) -> BackendResult<Option<u32>> {
        let Some(link) = self.link.as_ref() else {
            return Ok(None);
        };
        let mut p = [0u8; 12];
        p[0..4].copy_from_slice(&1u32.to_le_bytes());
        p[4..8].copy_from_slice(&param.to_le_bytes());
        let reply = match link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            cmd::IOCTL_GET_CONFIG,
            &p,
            Duration::from_secs(1),
        ) {
            Ok(r) => r,
            Err(_) => return Ok(None),
        };
        let value = parse_get_config_reply(&reply, param);
        // The format is unverified: log every answer so a real trace can confirm it.
        crate::trace::log(format_args!(
            "ap200 GET_CONFIG param=0x{param:X} status=0x{:X} payload={:02X?} -> {:?}",
            reply.kind_or_status, reply.payload, value
        ));
        Ok(value)
    }

    fn sw_can_mode(&mut self, channel: BackendChannel, high_speed: bool) -> BackendResult<()> {
        self.ensure_channel_pinned(channel)?;
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let op = if high_speed {
            cmd::IOCTL_SW_CAN_HS
        } else {
            cmd::IOCTL_SW_CAN_NS
        };
        let reply = link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            op,
            &[],
            Duration::from_secs(1),
        )?;
        if reply.kind_or_status != 0 {
            return Err(BackendError::Failed(format!(
                "SW_CAN_{} status 0x{:x}",
                if high_speed { "HS" } else { "NS" },
                reply.kind_or_status
            )));
        }
        Ok(())
    }

    fn read_vbatt_mv(&mut self) -> BackendResult<u32> {
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        // IOCTL_READ_VBATT on DEVICE_CHANNEL (0xFFFFFFFF):
        // TX: [40B, w3=1, op=3, payload=[]] -> RX: [44B, status=0, op=0, mv: u32 LE]
        let reply = link.request(
            &self.spec,
            DEVICE_CHANNEL,
            kind::IOCTL,
            cmd::IOCTL_READ_VBATT,
            &[],
            Duration::from_secs(1),
        )?;
        if reply.payload.len() >= 4 {
            Ok(u32::from_le_bytes(reply.payload[0..4].try_into().unwrap()))
        } else {
            Err(BackendError::Protocol("short READ_VBATT reply".into()))
        }
    }

    fn five_baud_init(
        &mut self,
        channel: BackendChannel,
        address_byte: u8,
        timeout: Duration,
    ) -> BackendResult<[u8; 2]> {
        self.ensure_channel_pinned(channel)?;
        // Hold RxPump::gate across the entire 5-baud init sequence so
        // background READ_MSGS polls never interleave with SET_CONFIG / 0x8002
        // reopen / 0x10000 (ISSUES I-041).
        let pump_shared = self.rx_shared(channel.0);
        let _gate = pump_shared
            .as_ref()
            .map(|s| s.gate.lock().unwrap_or_else(|e| e.into_inner()));
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?.clone();
        let explicit_list = self
            .channel_explicit_configs
            .get(&channel.0)
            .cloned()
            .unwrap_or_default();
        let explicit_val = |param: u32| -> Option<u32> {
            explicit_list
                .iter()
                .find(|(p, _)| *p == param)
                .map(|(_, v)| *v)
        };
        let val_or = |param: u32, default: u32| explicit_val(param).unwrap_or(default);

        if self.profile.five_baud == FiveBaudStyle::TopScan {
            // TopScan EOBD capture (channel d3d23b36): standard W0..W4 +
            // param 0x29, then the bare 0x10000 ioctl [1, addr]. Honor
            // caller-explicit W0..W5 values when set (ISSUES I-032).
            let _ = self.send_set_config_raw(&link, channel.0, 0x19, val_or(0x19, 1000)); // W0
            let _ = self.send_set_config_raw(&link, channel.0, 0x0E, val_or(0x0E, 1000)); // W1
            let _ = self.send_set_config_raw(&link, channel.0, 0x0F, val_or(0x0F, 550));  // W2
            let _ = self.send_set_config_raw(&link, channel.0, 0x10, val_or(0x10, 550));  // W3
            let _ = self.send_set_config_raw(&link, channel.0, 0x11, val_or(0x11, 40));   // W4
            if let Some(w5) = explicit_val(0x12) {
                let _ = self.send_set_config_raw(&link, channel.0, 0x12, w5);
            }
            let _ = self.send_set_config_raw(&link, channel.0, 0x29, 1000);
            let reply = self.five_baud_request(channel, address_byte, timeout)?;
            return parse_five_baud_reply(&reply);
        }
        // Apply Autel ISO9141 5-baud timing/mode parameters observed in W211 EOBD [0431..0449],
        // preferring caller-explicit P1/P4 values where programmed (ISSUES I-032).
        let _ = self.send_set_config_raw(&link, channel.0, 0x07, val_or(0x07, 0x1E)); // P1_MAX
        let _ = self.send_set_config_raw(&link, channel.0, 0x0A, 0x07);               // P3_MIN during init
        let _ = self.send_set_config_raw(&link, channel.0, 0x0C, val_or(0x0C, 0x0A)); // P4_MIN
        let _ = self.send_set_config_raw(&link, channel.0, 0x20006, 1);
        let _ = self.send_set_config_raw(&link, channel.0, 0x20001, 1);
        // Send the 92-byte Autel K-line 5-baud descriptor (w3=1, op=0x8002)
        // observed in W211 [0587] and verified against AP2500 `0x080234AC`:
        // - desc[12..16]: protocol mode (1 = ISO9141_PS, 2 = ISO14230_PS)
        // - desc[16..20]: baud rate u32 LE (e.g. 10,400 or 9,600 for MBISO ARS2)
        // - desc[24]:     pin2 (L-line, 0 when K_LINE_ONLY / single-wire pin mux)
        // - desc[26..28]: pin1 u16 LE (K-line OBD pin, e.g. 7, 13, 15, 1, 9)
        // - desc[63]:     5-baud target address byte
        let wire_proto = self
            .channels
            .get(&channel.0)
            .map(|(_, _, wp)| *wp)
            .unwrap_or(j2534_spec::protocol::ISO9141_PS);
        let (flags, baud_rate, bound_pins) = self
            .channel_kline_cfg
            .get(&channel.0)
            .copied()
            .unwrap_or((0, 10_400, Some(0x070F)));
        let pins: u16 = (bound_pins.unwrap_or(
            if (flags & j2534_spec::connect_flags::ISO9141_K_LINE_ONLY) != 0 {
                0x0700
            } else {
                0x070F
            },
        ) & 0xFFFF) as u16;
        let desc_mode: u32 = if matches!(
            wire_proto,
            j2534_spec::protocol::ISO14230 | j2534_spec::protocol::ISO14230_PS
        ) {
            2
        } else {
            1
        };
        let pin1: u16 = {
            let p = (pins >> 8) & 0xFF;
            if p == 0 { 7 } else { p }
        };
        let pin2: u8 = (pins & 0xFF) as u8;
        let baud = if baud_rate == 0 { 10_400 } else { baud_rate };
        let mut desc: [u8; 92] = [
            0x58, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00, 0x50, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0xA0, 0x28, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0F, 0x00, 0x07, 0x00, 0x0C, 0xB5, 0xA7, 0x68,
            0x07, 0x00, 0x00, 0x00, 0x14, 0x00, 0x00, 0x00, 0xC8, 0x00, 0x00, 0x00, 0x32, 0x00, 0x00, 0x00,
            0x05, 0x00, 0x00, 0x00, 0x2C, 0x01, 0x00, 0x00, 0x2C, 0x01, 0x00, 0x00, 0x00, 0x21, 0x00, 0x33,
            0xE8, 0x03, 0x00, 0x00, 0xE8, 0x03, 0x00, 0x00, 0x26, 0x02, 0x00, 0x00, 0x26, 0x02, 0x00, 0x00,
            0x28, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0x7C, 0x00, 0x00, 0x00,
        ];
        desc[12..16].copy_from_slice(&desc_mode.to_le_bytes());
        desc[16..20].copy_from_slice(&baud.to_le_bytes());
        desc[24] = pin2;
        desc[26..28].copy_from_slice(&pin1.to_le_bytes());
        desc[63] = address_byte;
        let _ = link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            0x0000_8002,
            &desc,
            Duration::from_secs(1),
        );
        // Autel's 0x8002 descriptor handler (0x080234AC) internally disconnects
        // and re-opens the firmware channel with connect_flags |= 0x0200
        // (ISO9141_NO_CHECKSUM), so subsequent transmits on a caller-checksum
        // channel must have the checksum appended by the host (F-043, F-062).
        if self.kline_checksum_channels.contains(&channel.0) {
            self.kline_tx_checksum_channels.insert(channel.0);
        }
        let _ = self.send_set_config_raw(&link, channel.0, 0x19, val_or(0x19, 1000)); // W0
        let _ = self.send_set_config_raw(&link, channel.0, 0x0E, val_or(0x0E, 1000)); // W1
        let _ = self.send_set_config_raw(&link, channel.0, 0x0F, val_or(0x0F, 550));  // W2
        let _ = self.send_set_config_raw(&link, channel.0, 0x10, val_or(0x10, 550));  // W3
        let _ = self.send_set_config_raw(&link, channel.0, 0x11, val_or(0x11, 40));   // W4
        if let Some(w5) = explicit_val(0x12) {
            let _ = self.send_set_config_raw(&link, channel.0, 0x12, w5);
        }
        let _ = self.send_set_config_raw(&link, channel.0, 0x21, val_or(0x21, 1));    // FIVE_BAUD_MOD

        // Verified from W211 EOBD frame [0451->0452]:
        // TX: kind=IOCTL(1), op=0x0001_0000, payload=[1u32, address_byte as u32]
        // RX: status=0, op=0, payload=[len: u32 (6), kw1: u8 (0x08), kw2: u8 (0x08), ...]
        // Normal ECU no-sync replies return `Ok(reply)` with non-zero status, so
        // the post-0x8002 restore/replay below still runs; `?` skips extra RPCs
        // only on transport drop or a 10 s silent MCU hang (audit M-5).
        let reply = self.five_baud_request(channel, address_byte, timeout)?;
        // Restore post-init P1/P3/P4 (caller-explicit values win over Autel
        // defaults, ISSUES I-032) and replay any other caller configs + filters
        // wiped by 0x8002's internal channel reopen.
        let _ = self.send_set_config_raw(&link, channel.0, 0x07, val_or(0x07, 0x1E));
        let _ = self.send_set_config_raw(&link, channel.0, 0x0A, val_or(0x0A, 0xF0));
        let _ = self.send_set_config_raw(&link, channel.0, 0x0C, val_or(0x0C, 0x0A));
        if let Some(explicit) = self.channel_explicit_configs.get(&channel.0).cloned() {
            for (ep, ev) in explicit {
                if !matches!(
                    ep,
                    0x01 // DATA_RATE (encoded in 0x8002)
                        | 0x07 // P1_MAX (restored above)
                        | 0x0A // P3_MIN (restored above)
                        | 0x0C // P4_MIN (restored above)
                        | 0x0E // W1
                        | 0x0F // W2
                        | 0x10 // W3
                        | 0x11 // W4
                        | 0x12 // W5
                        | 0x19 // W0
                        | 0x21 // FIVE_BAUD_MOD
                ) {
                    let _ = self.send_set_config_raw(&link, channel.0, ep, ev);
                }
            }
        }
        self.replay_filters(&link, channel.0, wire_proto);

        parse_five_baud_reply(&reply)
    }

    fn fast_init(
        &mut self,
        channel: BackendChannel,
        request: &Msg,
        timeout: Duration,
    ) -> BackendResult<Msg> {
        self.ensure_channel_pinned(channel)?;
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let (caller_proto, wire_proto) = self
            .channels
            .get(&channel.0)
            .map(|(_, cp, wp)| (*cp, *wp))
            .ok_or_else(|| BackendError::InvalidParam("unknown channel".into()))?;
        let mut req_wire = request.clone();
        req_wire.protocol_id = wire_proto;
        let mut p = Vec::with_capacity(48);
        p.extend_from_slice(&0u32.to_le_bytes());
        p.extend_from_slice(&0u32.to_le_bytes());
        p.extend_from_slice(&encode_wire_msg(&req_wire));
        let reply = link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            cmd::IOCTL_FAST_INIT,
            &p,
            timeout.max(Duration::from_secs(2)),
        )?;
        if reply.kind_or_status != 0 {
            return Err(BackendError::Failed(format!(
                "FAST_INIT status 0x{:x}",
                reply.kind_or_status
            )));
        }
        let (mut msg, _) = decode_wire_msg(&reply.payload)
            .ok_or_else(|| BackendError::Protocol("invalid FAST_INIT reply msg".into()))?;
        msg.protocol_id = caller_proto;
        if self.kline_checksum_channels.contains(&channel.0) {
            restore_kline_checksum_for(&mut msg, self.profile.rx_unframed_checksum_stripped);
        }
        Ok(msg)
    }

    fn start_msg_filter(
        &mut self,
        channel: BackendChannel,
        filter_type: u32,
        mask: &[u8],
        pattern: &[u8],
        flow_control: &[u8],
        tx_flags: u32,
    ) -> BackendResult<Option<u32>> {
        self.ensure_channel_pinned(channel)?;
        let wire_proto = self
            .channels
            .get(&channel.0)
            .map(|(_, _, wp)| *wp)
            .ok_or_else(|| BackendError::InvalidParam("unknown channel".into()))?;
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?.clone();
        let fid = self.send_filter_raw(
            &link,
            channel.0,
            wire_proto,
            filter_type,
            mask,
            pattern,
            flow_control,
            tx_flags,
        )?;
        if let Some(hw_id) = fid {
            self.channel_filters
                .entry(channel.0)
                .or_default()
                .push(TrackedFilter {
                    caller_hw_id: hw_id,
                    current_fw_id: hw_id,
                    filter_type,
                    mask: mask.to_vec(),
                    pattern: pattern.to_vec(),
                    flow_control: flow_control.to_vec(),
                    tx_flags,
                });
        }
        Ok(fid)
    }

    fn stop_msg_filter(&mut self, channel: BackendChannel, hw_filter_id: u32) -> BackendResult<()> {
        let fw_id = self
            .channel_filters
            .get_mut(&channel.0)
            .and_then(|list| {
                list.iter()
                    .position(|f| f.caller_hw_id == hw_filter_id)
                    .map(|idx| list.remove(idx).current_fw_id)
            })
            .unwrap_or(hw_filter_id);
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let _ = link.request(
            &self.spec,
            channel.0,
            kind::J2534,
            cmd::STOP_MSG_FILTER,
            &fw_id.to_le_bytes(),
            Duration::from_secs(1),
        )?;
        Ok(())
    }

    fn start_periodic_msg(
        &mut self,
        channel: BackendChannel,
        msg: &Msg,
        interval_ms: u32,
    ) -> BackendResult<Option<u32>> {
        self.ensure_channel_pinned(channel)?;
        let wire_proto = self
            .channels
            .get(&channel.0)
            .map(|(_, _, wp)| *wp)
            .ok_or_else(|| BackendError::InvalidParam("unknown channel".into()))?;
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?.clone();
        let pid = self.send_periodic_raw(&link, channel.0, wire_proto, msg, interval_ms)?;
        if let Some(hw_id) = pid {
            self.channel_periodics
                .entry(channel.0)
                .or_default()
                .push(TrackedPeriodic {
                    caller_hw_id: hw_id,
                    current_fw_id: hw_id,
                    msg: msg.clone(),
                    interval_ms,
                });
        }
        Ok(pid)
    }

    fn stop_periodic_msg(
        &mut self,
        channel: BackendChannel,
        hw_periodic_id: u32,
    ) -> BackendResult<()> {
        let fw_id = self
            .channel_periodics
            .get_mut(&channel.0)
            .and_then(|list| {
                list.iter()
                    .position(|p| p.caller_hw_id == hw_periodic_id)
                    .map(|idx| list.remove(idx).current_fw_id)
            })
            .unwrap_or(hw_periodic_id);
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let _ = link.request(
            &self.spec,
            channel.0,
            kind::J2534,
            cmd::STOP_PERIODIC_MSG,
            &fw_id.to_le_bytes(),
            Duration::from_secs(1),
        )?;
        Ok(())
    }

    fn clear_periodic_msgs(&mut self, channel: BackendChannel) -> BackendResult<()> {
        self.channel_periodics.remove(&channel.0);
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let _ = link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            cmd::IOCTL_CLEAR_PERIODIC_MSGS,
            &[],
            Duration::from_secs(1),
        )?;
        Ok(())
    }

    fn clear_msg_filters(&mut self, channel: BackendChannel) -> BackendResult<()> {
        self.channel_filters.remove(&channel.0);
        let link = self.link.as_ref().ok_or(BackendError::NotConnected)?;
        let _ = link.request(
            &self.spec,
            channel.0,
            kind::IOCTL,
            cmd::IOCTL_CLEAR_MSG_FILTERS,
            &[],
            Duration::from_secs(1),
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // ---- Fake adapter for the background-reader tests ---------------------

    /// Stand-in for vcibridge-manager + firmware: answers one request at a time,
    /// serves READ_MSGS from a scripted queue, and records whether the host
    /// ever sent a request before the previous one was answered.
    struct FakeVci {
        addr: String,
        ecu_rx: Arc<Mutex<VecDeque<Vec<u8>>>>,
        tx_frames: Arc<Mutex<Vec<Frame>>>,
        overlaps: Arc<std::sync::atomic::AtomicUsize>,
        reads: Arc<std::sync::atomic::AtomicUsize>,
        read_channels: Arc<Mutex<Vec<u32>>>,
        current_pins: Arc<std::sync::atomic::AtomicU32>,
        wire_proto: Arc<std::sync::atomic::AtomicU32>,
        connect_flags: Arc<std::sync::atomic::AtomicU32>,
        stop: Arc<AtomicBool>,
    }

    impl FakeVci {
        /// `reply_to_write`: what the "ECU" answers to any WriteMsgs.
        fn start(reply_to_write: Vec<u8>) -> FakeVci {
            use std::io::{Read, Write};
            use std::sync::atomic::{AtomicU32, AtomicUsize};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let ecu_rx: Arc<Mutex<VecDeque<Vec<u8>>>> = Arc::new(Mutex::new(VecDeque::new()));
            let tx_frames: Arc<Mutex<Vec<Frame>>> = Arc::new(Mutex::new(Vec::new()));
            let overlaps = Arc::new(AtomicUsize::new(0));
            let reads = Arc::new(AtomicUsize::new(0));
            let read_channels: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));
            let current_pins = Arc::new(AtomicU32::new(0));
            let wire_proto = Arc::new(AtomicU32::new(0));
            let connect_flags = Arc::new(AtomicU32::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let (q, txf, ov, rd, rch, cur_pins, wp, cflags, st) = (
                ecu_rx.clone(),
                tx_frames.clone(),
                overlaps.clone(),
                reads.clone(),
                read_channels.clone(),
                current_pins.clone(),
                wire_proto.clone(),
                connect_flags.clone(),
                stop.clone(),
            );
            thread::spawn(move || {
                let (mut sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
                let spec = WireSpec::default();
                let mut dec = Decoder::new(spec.clone());
                let mut buf = [0u8; 4096];
                while !st.load(Ordering::SeqCst) {
                    let n = match sock.read(&mut buf) {
                        Ok(0) => return,
                        Ok(n) => n,
                        Err(_) => continue,
                    };
                    let frames = dec.push(&buf[..n]);
                    if frames.len() > 1 {
                        ov.fetch_add(frames.len() - 1, Ordering::SeqCst);
                    }
                    for f in frames {
                        if !(f.kind_or_status == kind::J2534 && f.opcode == cmd::READ_MSGS) {
                            txf.lock().unwrap().push(f.clone());
                        }
                        let (status, payload) = match (f.kind_or_status, f.opcode) {
                            (kind::J2534, cmd::CONNECT) if f.payload.len() >= 12 => {
                                let p = u32::from_le_bytes(f.payload[0..4].try_into().unwrap());
                                let fl = u32::from_le_bytes(f.payload[4..8].try_into().unwrap());
                                wp.store(p, Ordering::SeqCst);
                                cflags.store(fl, Ordering::SeqCst);
                                (0, Vec::new())
                            }
                            (kind::J2534, cmd::READ_MSGS) => {
                                rd.fetch_add(1, Ordering::SeqCst);
                                rch.lock().unwrap().push(f.channel_id);
                                let wait = u32::from_le_bytes(f.payload[4..8].try_into().unwrap());
                                let until = Instant::now() + Duration::from_millis(wait as u64);
                                let mut got = None;
                                loop {
                                    if let Some(d) = q.lock().unwrap().pop_front() {
                                        got = Some(d);
                                        break;
                                    }
                                    if Instant::now() >= until {
                                        break;
                                    }
                                    thread::sleep(Duration::from_micros(200));
                                }
                                match got {
                                    Some(d) => {
                                        let mut m = Msg::new(j2534_spec::protocol::ISO9141_PS, d.clone());
                                        m.extra_data_index = d.len() as u32;
                                        m.timestamp = 12_345;
                                        let mut p = 1u32.to_le_bytes().to_vec();
                                        p.extend(encode_wire_msg(&m));
                                        (0, p)
                                    }
                                    None => (0x10, Vec::new()),
                                }
                            }
                            (kind::J2534, cmd::WRITE_MSGS) => {
                                // Match AP2500/AP200 vt14230[+0xd8] (0x0803007F):
                                // on ISO14230_PS (0x8003), validate DataSize against
                                // FMT and internal connect_flags & ISO9141_NO_CHECKSUM.
                                let invalid_14230 = if wp.load(Ordering::SeqCst)
                                    == j2534_spec::protocol::ISO14230_PS
                                    && f.payload.len() > 8
                                {
                                    decode_wire_msg(&f.payload[8..])
                                        .and_then(|(wm, _)| {
                                            kwp_declared_len(&wm.data).map(|decl| {
                                                let no_cs = (cflags.load(Ordering::SeqCst)
                                                    & j2534_spec::connect_flags::ISO9141_NO_CHECKSUM)
                                                    != 0;
                                                let expected = if no_cs { decl + 1 } else { decl };
                                                wm.data.len() != expected
                                            })
                                        })
                                        .unwrap_or(false)
                                } else {
                                    false
                                };
                                if invalid_14230 {
                                    (0x0A, Vec::new())
                                } else {
                                    q.lock().unwrap().push_back(reply_to_write.clone());
                                    (0, 1u32.to_le_bytes().to_vec())
                                }
                            }
                            (kind::IOCTL, 0x0000_8002) => {
                                // Match AP2500/AP200 0x080234AC: Autel 5-baud descriptor
                                // internally re-opens the channel with connect_flags |= 0x0200.
                                cflags.fetch_or(
                                    j2534_spec::connect_flags::ISO9141_NO_CHECKSUM,
                                    Ordering::SeqCst,
                                );
                                (0, Vec::new())
                            }
                            (kind::IOCTL, cmd::IOCTL_FIVE_BAUD_INIT_AUTEL) => {
                                (0, vec![6, 0, 0, 0, 8, 8, 0, 0])
                            }
                            (kind::IOCTL, cmd::IOCTL_FAST_INIT) => {
                                let d = unhex("83F312C1EF8F");
                                let mut m = Msg::new(wp.load(Ordering::SeqCst), d.clone());
                                m.extra_data_index = d.len() as u32;
                                (0, encode_wire_msg(&m))
                            }
                            (kind::IOCTL, cmd::IOCTL_CLEAR_RX_BUFFER) => {
                                q.lock().unwrap().clear();
                                (0, Vec::new())
                            }
                            (kind::IOCTL, cmd::IOCTL_GET_CONFIG) => {
                                let mut p = 1u32.to_le_bytes().to_vec();
                                p.extend_from_slice(&f.payload[4..8]);
                                p.extend_from_slice(&0x1234u32.to_le_bytes());
                                (0, p)
                            }
                            (kind::IOCTL, cmd::IOCTL_SET_CONFIG) if f.payload.len() >= 12 => {
                                let param = u32::from_le_bytes(f.payload[4..8].try_into().unwrap());
                                let val = u32::from_le_bytes(f.payload[8..12].try_into().unwrap());
                                if param == j2534_spec::config::J1962_PINS {
                                    // Match AP2500 0x08024FF4..0x08025094: first set (current==0)
                                    // accepts 16-bit pins; re-mux requires 0xFFFF_0000 prefix.
                                    let prev = cur_pins.load(Ordering::SeqCst);
                                    if prev != 0 && (val & 0xFFFF_0000) != 0xFFFF_0000 {
                                        (0x14, Vec::new())
                                    } else {
                                        cur_pins.store(val & 0xFFFF, Ordering::SeqCst);
                                        (0, Vec::new())
                                    }
                                } else {
                                    (0, Vec::new())
                                }
                            }
                            _ => (0, Vec::new()),
                        };
                        let out = encode_rpc(&spec, f.req_id, f.channel_id, status, 0, &payload);
                        if sock.write_all(&out).is_err() {
                            return;
                        }
                    }
                }
            });
            FakeVci {
                addr,
                ecu_rx,
                tx_frames,
                overlaps,
                reads,
                read_channels,
                current_pins,
                wire_proto,
                connect_flags,
                stop,
            }
        }

        fn backend(&self, use_rx_pump: bool) -> J2534RpcBackend {
            let mut b = J2534RpcBackend::default();
            b.use_rx_pump = use_rx_pump;
            b.link = Some(Arc::new(LiveLink::open_tcp(&self.addr, WireSpec::default()).unwrap()));
            b
        }

        fn ecu_sends(&self, hex: &str) {
            self.ecu_rx.lock().unwrap().push_back(unhex(hex));
        }
    }

    impl Drop for FakeVci {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    fn kline_channel(b: &mut J2534RpcBackend) -> BackendChannel {
        b.start_channel(j2534_spec::protocol::ISO9141, 0x1000, 10_400).unwrap()
    }

    #[test]
    fn reader_delivers_with_checksum_and_arrival_timestamp() {
        let fake = FakeVci::start(Vec::new());
        let mut b = fake.backend(true);
        let ch = kline_channel(&mut b);
        fake.ecu_sends("82F312C303");
        let before = crate::backend::rx_timestamp_us();
        let rx = b.receive(ch, 1, Duration::from_millis(500)).unwrap();
        assert_eq!(rx[0].data, unhex("82F312C3034D"));
        assert_eq!(rx[0].extra_data_index, 5);
        assert_eq!(rx[0].protocol_id, j2534_spec::protocol::ISO9141);
        // Host arrival time, not the adapter's counter (12_345).
        assert!(rx[0].timestamp >= before, "{} < {before}", rx[0].timestamp);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn short_read_returns_immediately_when_empty() {
        let fake = FakeVci::start(Vec::new());
        let mut b = fake.backend(true);
        let ch = kline_channel(&mut b);
        thread::sleep(Duration::from_millis(30)); // reader running
        let t = Instant::now();
        assert_eq!(b.receive(ch, 1, Duration::from_millis(1)).err(), Some(BackendError::Timeout));
        assert!(t.elapsed() < Duration::from_millis(20), "took {:?}", t.elapsed());
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn reply_to_a_write_reaches_the_queue() {
        let fake = FakeVci::start(unhex("83F3127F8312"));
        let mut b = fake.backend(true);
        let ch = kline_channel(&mut b);
        let req = Msg::new(j2534_spec::protocol::ISO9141, unhex("8712F38303150012000003"));
        b.transmit(ch, &[req], Duration::from_millis(100)).unwrap();
        let rx = b.receive(ch, 1, Duration::from_millis(500)).unwrap();
        assert_eq!(rx[0].data, unhex("83F3127F83129C"));
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn clear_rx_drops_messages_already_read_by_the_reader() {
        let fake = FakeVci::start(Vec::new());
        let mut b = fake.backend(true);
        let ch = kline_channel(&mut b);
        fake.ecu_sends("82F312C303");
        thread::sleep(Duration::from_millis(100)); // reader has queued it
        b.clear_rx(ch).unwrap();
        assert_eq!(b.receive(ch, 1, Duration::from_millis(50)).err(), Some(BackendError::Timeout));
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn reader_and_app_requests_never_overlap_on_the_link() {
        let fake = FakeVci::start(unhex("82F312C303"));
        let mut b = fake.backend(true);
        let ch = kline_channel(&mut b);
        for _ in 0..40 {
            let req = Msg::new(j2534_spec::protocol::ISO9141, unhex("8212F38300"));
            b.transmit(ch, &[req], Duration::from_millis(100)).unwrap();
            b.set_config(ch, j2534_spec::config::P3_MIN, 110).unwrap();
            let _ = b.receive(ch, 1, Duration::from_millis(200)).unwrap();
        }
        b.stop_channel(ch).unwrap();
        assert!(fake.reads.load(Ordering::SeqCst) > 0);
        assert_eq!(fake.overlaps.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn stop_channel_stops_the_reader() {
        let fake = FakeVci::start(Vec::new());
        let mut b = fake.backend(true);
        let ch = kline_channel(&mut b);
        thread::sleep(Duration::from_millis(30));
        let t = Instant::now();
        b.stop_channel(ch).unwrap();
        assert!(t.elapsed() < Duration::from_millis(600));
        let n = fake.reads.load(Ordering::SeqCst);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(fake.reads.load(Ordering::SeqCst), n, "reader still polling after stop");
    }

    #[test]
    fn rx_scheduler_polls_multiple_physical_channels_on_one_thread_without_overlap() {
        let fake = FakeVci::start(Vec::new());
        let mut b = fake.backend(true);
        let ch1 = b
            .start_channel(j2534_spec::protocol::ISO15765, 0, 500_000)
            .unwrap();
        let ch2 = b
            .start_channel(j2534_spec::protocol::ISO9141, 0, 10_400)
            .unwrap();
        assert!(b.rx_scheduler.is_some());

        // Let the single cooperative scheduler poll both physical channels round-robin.
        thread::sleep(Duration::from_millis(40));
        {
            let polled = fake.read_channels.lock().unwrap();
            assert!(polled.contains(&ch1.0), "scheduler did not poll ch1");
            assert!(polled.contains(&ch2.0), "scheduler did not poll ch2");
        }
        assert_eq!(fake.overlaps.load(Ordering::SeqCst), 0);

        // Removing ch1 stops polling ch1 while ch2 keeps receiving cleanly.
        b.stop_channel(ch1).unwrap();
        let reads_before = fake.read_channels.lock().unwrap().len();
        fake.ecu_sends("82F312C303");
        let rx2 = b.receive(ch2, 1, Duration::from_millis(500)).unwrap();
        assert_eq!(rx2[0].data, unhex("82F312C3034D"));
        {
            let polled = fake.read_channels.lock().unwrap();
            assert!(
                !polled[reads_before..].contains(&ch1.0),
                "removed ch1 was still polled"
            );
        }
        assert_eq!(fake.overlaps.load(Ordering::SeqCst), 0);
        b.stop_channel(ch2).unwrap();
    }

    #[test]
    fn fallback_without_reader_still_receives() {
        let fake = FakeVci::start(Vec::new());
        let mut b = fake.backend(false);
        let ch = kline_channel(&mut b);
        assert!(
            b.rx_scheduler
                .as_ref()
                .map(|s| !s.has_channels())
                .unwrap_or(true)
        );
        fake.ecu_sends("82F312C303");
        let rx = b.receive(ch, 1, Duration::from_millis(500)).unwrap();
        assert_eq!(rx[0].data, unhex("82F312C3034D"));
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn get_config_asks_the_adapter_and_checks_the_echo() {
        let fake = FakeVci::start(Vec::new());
        let mut b = fake.backend(false);
        let ch = kline_channel(&mut b);
        assert_eq!(b.get_config(ch, j2534_spec::config::P2_MAX).unwrap(), Some(0x1234));

        let reply = |status: u32, words: &[u32]| Frame {
            req_id: 1,
            channel_id: 0,
            kind_or_status: status,
            opcode: 0,
            payload: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
        };
        assert_eq!(parse_get_config_reply(&reply(0, &[1, 9, 100]), 9), Some(100));
        assert_eq!(parse_get_config_reply(&reply(0, &[9, 100]), 9), Some(100));
        assert_eq!(parse_get_config_reply(&reply(0, &[1, 8, 100]), 9), None); // wrong param
        assert_eq!(parse_get_config_reply(&reply(7, &[1, 9, 100]), 9), None); // error status
        assert_eq!(parse_get_config_reply(&reply(0, &[]), 9), None);
    }

    #[test]
    fn j1962_pins_remux_sets_ffff0000_prefix() {
        let fake = FakeVci::start(Vec::new());
        let mut b = fake.backend(false);
        let ch = kline_channel(&mut b);
        // kline_channel passes flags = 0x1000 (ISO9141_K_LINE_ONLY) -> post_connect binds 0x0700.
        assert_eq!(fake.current_pins.load(Ordering::SeqCst), 0x0700);
        b.set_config(ch, j2534_spec::config::J1962_PINS, 0x0B00).unwrap();
        assert_eq!(fake.current_pins.load(Ordering::SeqCst), 0x0B00);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn iso14230_kline_only_pins_remux_fast_init_and_transmit_no_host_checksum() {
        let fake = FakeVci::start(unhex("82F3125092"));
        let mut b = fake.backend(false);
        // 1. Connect ISO14230 (0x04 -> 0x8003) with ISO9141_K_LINE_ONLY (0x1000)
        let ch = b
            .start_channel(
                j2534_spec::protocol::ISO14230,
                j2534_spec::connect_flags::ISO9141_K_LINE_ONLY,
                10_400,
            )
            .unwrap();
        assert_eq!(
            fake.wire_proto.load(Ordering::SeqCst),
            j2534_spec::protocol::ISO14230_PS
        );
        assert_eq!(fake.current_pins.load(Ordering::SeqCst), 0x0700);
        {
            let frames = fake.tx_frames.lock().unwrap();
            let post_cfg = frames
                .iter()
                .find(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_SET_CONFIG)
                .unwrap();
            assert_eq!(
                u32::from_le_bytes(post_cfg.payload[4..8].try_into().unwrap()),
                j2534_spec::config::J1962_PINS
            );
            assert_eq!(
                u32::from_le_bytes(post_cfg.payload[8..12].try_into().unwrap()),
                0x0700
            );
        }

        // 2. Subsequent set_config(0x8001, 0x0D00) sends 0xFFFF_0D00
        b.set_config(ch, j2534_spec::config::J1962_PINS, 0x0D00).unwrap();
        assert_eq!(fake.current_pins.load(Ordering::SeqCst), 0x0D00);
        {
            let frames = fake.tx_frames.lock().unwrap();
            let remux_cfg = frames
                .iter()
                .rev()
                .find(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_SET_CONFIG)
                .unwrap();
            assert_eq!(
                u32::from_le_bytes(remux_cfg.payload[8..12].try_into().unwrap()),
                0xFFFF_0D00
            );
        }

        // 3. fast_init(81 12 F3 81) sends 4 bytes and restores RX checksum on 83 F3 12 C1 EF 8F
        let fast_req = Msg::new(j2534_spec::protocol::ISO14230, unhex("8112F381"));
        let fast_rx = b
            .fast_init(ch, &fast_req, Duration::from_millis(500))
            .unwrap();
        assert_eq!(fast_rx.protocol_id, j2534_spec::protocol::ISO14230);
        assert_eq!(fast_rx.data, unhex("83F312C1EF8FC7"));
        assert_eq!(fast_rx.extra_data_index, 6);
        {
            let frames = fake.tx_frames.lock().unwrap();
            let fast_f = frames
                .iter()
                .find(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_FAST_INIT)
                .unwrap();
            let (wire_fast, _) = decode_wire_msg(&fast_f.payload[8..]).unwrap();
            assert_eq!(wire_fast.data, unhex("8112F381"));
        }

        // 4. Subsequent transmit(82 12 F3 10 92) sends 5 bytes (DataSize = 5, NO host checksum!)
        // while RX still restores checksum on 82 F3 12 50 92 -> 82 F3 12 50 92 77.
        let tx = Msg::new(j2534_spec::protocol::ISO14230, unhex("8212F31092"));
        assert_eq!(b.transmit(ch, &[tx], Duration::from_millis(200)).unwrap(), 1);
        {
            let frames = fake.tx_frames.lock().unwrap();
            let write_f = frames
                .iter()
                .find(|f| f.kind_or_status == kind::J2534 && f.opcode == cmd::WRITE_MSGS)
                .unwrap();
            let (wm, _) = decode_wire_msg(&write_f.payload[8..]).unwrap();
            assert_eq!(wm.protocol_id, j2534_spec::protocol::ISO14230_PS);
            assert_eq!(wm.data, unhex("8212F31092"));
        }
        let rx = b.receive(ch, 1, Duration::from_millis(500)).unwrap();
        assert_eq!(rx[0].data, unhex("82F312509269"));
        assert_eq!(rx[0].extra_data_index, 5);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn iso9141_after_autel_five_baud_init_appends_tx_checksum() {
        let fake = FakeVci::start(unhex("486B12410C0AA8C4"));
        let mut b = fake.backend(false);
        let ch = b
            .start_channel(j2534_spec::protocol::ISO9141, 0, 10_400)
            .unwrap();
        assert_eq!(fake.current_pins.load(Ordering::SeqCst), 0x070F);
        let kw = b
            .five_baud_init(ch, 0x33, Duration::from_millis(500))
            .unwrap();
        assert_eq!(kw, [0x08, 0x08]);
        assert_ne!(
            fake.connect_flags.load(Ordering::SeqCst)
                & j2534_spec::connect_flags::ISO9141_NO_CHECKSUM,
            0
        );
        let tx = Msg::new(j2534_spec::protocol::ISO9141, unhex("686AF1010C"));
        assert_eq!(b.transmit(ch, &[tx], Duration::from_millis(200)).unwrap(), 1);
        {
            let frames = fake.tx_frames.lock().unwrap();
            let write_f = frames
                .iter()
                .find(|f| f.kind_or_status == kind::J2534 && f.opcode == cmd::WRITE_MSGS)
                .unwrap();
            let (wm, _) = decode_wire_msg(&write_f.payload[8..]).unwrap();
            assert_eq!(wm.protocol_id, j2534_spec::protocol::ISO9141_PS);
            assert_eq!(wm.data, unhex("686AF1010CD0"));
            assert_eq!(wm.extra_data_index, 6);
        }
        let rx = b.receive(ch, 1, Duration::from_millis(500)).unwrap();
        assert_eq!(rx[0].data, unhex("486B12410C0AA8C4"));
        assert_eq!(rx[0].extra_data_index, 7);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn kline_no_checksum_flag_passes_tx_and_rx_untouched() {
        let fake = FakeVci::start(unhex("82F3125092"));
        let mut b = fake.backend(false);
        let ch = b
            .start_channel(
                j2534_spec::protocol::ISO14230,
                j2534_spec::connect_flags::ISO9141_K_LINE_ONLY
                    | j2534_spec::connect_flags::ISO9141_NO_CHECKSUM,
                10_400,
            )
            .unwrap();
        // Raw 6-byte message (caller-supplied checksum 0x28) goes out untouched;
        // 5-byte message without checksum is rejected by vt14230[+0xd8] with 0x0A (ERR_INVALID_MSG).
        let short_tx = Msg::new(j2534_spec::protocol::ISO14230, unhex("8212F31092"));
        let err = b
            .transmit(ch, &[short_tx], Duration::from_millis(200))
            .unwrap_err();
        assert_eq!(err.to_status(), j2534_spec::status::ERR_INVALID_MSG);

        let raw_tx = Msg::new(j2534_spec::protocol::ISO14230, unhex("8212F3109228"));
        assert_eq!(
            b.transmit(ch, &[raw_tx], Duration::from_millis(200)).unwrap(),
            1
        );
        {
            let frames = fake.tx_frames.lock().unwrap();
            let write_f = frames
                .iter()
                .rev()
                .find(|f| f.kind_or_status == kind::J2534 && f.opcode == cmd::WRITE_MSGS)
                .unwrap();
            let (wm, _) = decode_wire_msg(&write_f.payload[8..]).unwrap();
            assert_eq!(wm.data, unhex("8212F3109228"));
        }
        // RX comes back untouched (no checksum appended when ISO9141_NO_CHECKSUM is set).
        let rx = b.receive(ch, 1, Duration::from_millis(500)).unwrap();
        assert_eq!(rx[0].data, unhex("82F3125092"));
        b.stop_channel(ch).unwrap();
    }

    fn kline_rx(hex: &str) -> Msg {
        let d = unhex(hex);
        let mut m = Msg::new(j2534_spec::protocol::ISO9141, d.clone());
        m.extra_data_index = d.len() as u32; // what the firmware reports
        m
    }

    #[test]
    fn restore_checksum_on_stripped_kwp_frames() {
        // Frames exactly as the AP200 delivered them to DAS (checksum stripped).
        for (hex, cs) in [
            ("82F312C303", 0x4D),               // AccessTimingParameters set: C3 03
            ("87F312C30000EF007800", 0xB6),     // AccessTimingParameters read limits
            ("85F3125801251120", 0x39),         // readDTCByStatus
            ("83F3127F8312", 0x9C),             // NRC 7F 83 12
        ] {
            let mut m = kline_rx(hex);
            let n = m.data.len();
            restore_kline_checksum(&mut m);
            assert_eq!(m.data.len(), n + 1, "{hex}");
            assert_eq!(m.data[n], cs, "{hex}");
            assert_eq!(m.extra_data_index as usize, n, "{hex}");
        }
    }

    #[test]
    fn restore_checksum_leaves_present_checksum_alone() {
        // FAST_INIT reply from the Sprinter capture already carries D5.
        let mut m = kline_rx("83F320C1EF8FD5");
        restore_kline_checksum(&mut m);
        assert_eq!(m.data, unhex("83F320C1EF8FD5"));
        assert_eq!(m.extra_data_index, 6);
    }

    #[test]
    fn restore_checksum_separate_length_byte_and_carb_headers() {
        // fmt 0x80 + separate length byte: 80 F3 12 02 C3 03
        let mut m = kline_rx("80F31202C303");
        restore_kline_checksum(&mut m);
        assert_eq!(m.data.len(), 7);
        assert_eq!(m.extra_data_index, 6);
        // ISO 9141-2 CARB header: no KWP length info, always appended.
        let mut m = kline_rx("486B104100BE1FB810");
        restore_kline_checksum(&mut m);
        assert_eq!(m.data.len(), 10);
        assert_eq!(m.data[9], kline_checksum(&unhex("486B104100BE1FB810")));
    }

    #[test]
    fn restore_checksum_skips_inconsistent_kwp_length() {
        // Format byte says 2 data bytes but 4 follow: don't guess.
        let mut m = kline_rx("82F312C3030102");
        restore_kline_checksum(&mut m);
        assert_eq!(m.data, unhex("82F312C3030102"));
        assert_eq!(m.extra_data_index, 7);
    }

    #[test]
    fn crc32c_known_vector() {
        // "123456789" -> 0xE3069283 (RFC 3720 iSCSI check value).
        assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    }

    #[test]
    fn encode_decode_roundtrip() {
        let spec = WireSpec::default();
        let f = encode(&spec, cmd::READ_VERSION, 0x0082_0A62, &[]);
        let mut d = Decoder::new(spec);
        let out = d.push(&f);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].opcode, cmd::READ_VERSION);
        assert_eq!(out[0].req_id, 0x0082_0A62);
        assert_eq!(out[0].channel_id, DEVICE_CHANNEL);
        assert!(out[0].payload.is_empty());
        assert_eq!(d.bad_frames, 0);
    }

    #[test]
    fn live_capture_frames_match_byte_for_byte() {
        let spec = WireSpec::default();

        // 1. Live TX frame [0000]: PassThruWriteMsgs (KWP2000 82 12 F3 21 02 AA on channel 0x2e174d05)
        let raw_tx_write = unhex(
            "5555aaaa540000002a419000d3963aab\
             400000002a419000054d172e000000000500000001000080d0070000\
             240000000380000000000000000000000000000006000000000000008212f32102aa0000\
             89e3a6b2",
        );
        let msg = Msg::new(0x0000_8003, vec![0x82, 0x12, 0xF3, 0x21, 0x02, 0xAA]);
        let mut write_payload = Vec::new();
        write_payload.extend_from_slice(&0x8000_0001u32.to_le_bytes());
        write_payload.extend_from_slice(&2000u32.to_le_bytes());
        write_payload.extend_from_slice(&encode_wire_msg(&msg));
        let built = encode_rpc(
            &spec,
            0x0090_412A,
            0x2E17_4D05,
            kind::J2534,
            cmd::WRITE_MSGS,
            &write_payload,
        );
        assert_eq!(built, raw_tx_write);

        // 2. Live TX frame [1548]: PassThruConnect (channel 0x83ee7de5, proto 0x8003, flags 0x1200, baud 10416)
        let mut conn_payload = Vec::new();
        conn_payload.extend_from_slice(&0x0000_8003u32.to_le_bytes());
        conn_payload.extend_from_slice(&0x0000_1200u32.to_le_bytes());
        conn_payload.extend_from_slice(&10416u32.to_le_bytes());
        let conn_frame = encode_rpc(
            &spec,
            0x001E_AB70,
            0x83EE_7DE5,
            kind::J2534,
            cmd::CONNECT,
            &conn_payload,
        );
        assert_eq!(
            &conn_frame[16..conn_frame.len() - 4],
            &unhex("2000000070ab1e00e57dee8300000000020000000380000000120000b0280000")[..]
        );

        // 3. Live RX frame [0019]: PassThruIoctl(READ_VBATT) -> 0x3577 = 13687 mV
        let raw_rx_vbatt = unhex(
            "5555aaaa2c0000004fae3b00d003e6aa\
             180000004fae3b00ffffffff000000000000000077350000\
             9f268cda",
        );
        let mut d = Decoder::new(spec.clone());
        let decoded = d.push(&raw_rx_vbatt);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].channel_id, DEVICE_CHANNEL);
        assert_eq!(decoded[0].kind_or_status, 0);
        let mv = u32::from_le_bytes(decoded[0].payload[0..4].try_into().unwrap());
        assert_eq!(mv, 13687);

        // 4. Live TX/RX frame [1562->1563]: PassThruIoctl(FAST_INIT) on K-line (81 20 F3 81 15 -> 83 F3 20 C1 EF 8F D5)
        let fast_req = Msg::new(0x0000_8003, vec![0x81, 0x20, 0xF3, 0x81, 0x15]);
        let mut fast_tx_payload = Vec::new();
        fast_tx_payload.extend_from_slice(&0u32.to_le_bytes());
        fast_tx_payload.extend_from_slice(&0u32.to_le_bytes());
        fast_tx_payload.extend_from_slice(&encode_wire_msg(&fast_req));
        let fast_tx = encode_rpc(
            &spec,
            0x0000_2790,
            0x83EE_7DE5,
            kind::IOCTL,
            cmd::IOCTL_FAST_INIT,
            &fast_tx_payload,
        );
        // The captured frame has uninitialized trailing pad bytes `02 6d 0b` after the 5-byte payload;
        // the first 28+5 bytes of the wire PASSTHRU_MSG match identically.
        let cap_fast_tx_body = unhex(
            "4000000090270000e57dee8301000000050000000000000000000000\
             240000000380000000000000000000000000000005000000000000008120f38115",
        );
        assert_eq!(
            &fast_tx[16..16 + cap_fast_tx_body.len()],
            &cap_fast_tx_body[..]
        );

        let cap_fast_rx_payload = unhex(
            "24000000038000000000000000000000228c0e00070000000700000083f320c1ef8fd500",
        );
        let (fast_resp, used) = decode_wire_msg(&cap_fast_rx_payload).unwrap();
        assert_eq!(used, 36);
        assert_eq!(fast_resp.protocol_id, 0x0000_8003);
        assert_eq!(fast_resp.timestamp, 0x000E_8C22);
        assert_eq!(
            fast_resp.data,
            vec![0x83, 0xF3, 0x20, 0xC1, 0xEF, 0x8F, 0xD5]
        );

        // 5. Live TX frame [1554]: PassThruStartMsgFilter (PASS_FILTER=1 on channel 0x83ee7de5)
        let mut filt_payload = Vec::new();
        filt_payload.extend_from_slice(&1u32.to_le_bytes());
        filt_payload.extend_from_slice(&encode_wire_msg(&Msg::new(0x0000_8003, vec![0x00])));
        filt_payload.extend_from_slice(&encode_wire_msg(&Msg::new(0x0000_8003, vec![0x00])));
        let filt_tx = encode_rpc(
            &spec,
            0x007E_6A80,
            0x83EE_7DE5,
            kind::J2534,
            cmd::START_MSG_FILTER,
            &filt_payload,
        );
        assert_eq!(
            &filt_tx[16..filt_tx.len() - 4],
            &unhex(
                "58000000806a7e00e57dee83000000000800000001000000\
                 2000000003800000000000000000000000000000010000000000000000000000\
                 2000000003800000000000000000000000000000010000000000000000000000"
            )[..]
        );

        // 6. W211 EOBD [0001]: PassThruOpen handshake ("J2534-1:MAXI FLASH\0\0" + 0x66669999)
        let open_tx = encode_rpc(
            &spec,
            0x004D_5D90,
            DEVICE_CHANNEL,
            kind::J2534,
            cmd::OPEN,
            &OPEN_HANDSHAKE_TX,
        );
        assert_eq!(
            &open_tx[16..open_tx.len() - 4],
            &unhex("2c000000905d4d00ffffffff00000000000000004a323533342d313a4d41584920464c415348000099996666")[..]
        );

        // 7. W211 EOBD [0141]: ISO15765_PS (0x8005) FLOW_CONTROL_FILTER (07E8 -> 07E0)
        let mk_fc_msg = |can_id: [u8; 4]| {
            let mut m = Msg::new(0x0000_8005, can_id.to_vec());
            m.tx_flags = j2534_spec::tx_flags::ISO15765_FRAME_PAD;
            encode_wire_msg(&m)
        };
        let mut fc_payload = Vec::new();
        fc_payload.extend_from_slice(&3u32.to_le_bytes()); // FLOW_CONTROL_FILTER
        fc_payload.extend_from_slice(&mk_fc_msg([0xFF, 0xFF, 0xFF, 0xFF]));
        fc_payload.extend_from_slice(&mk_fc_msg([0x00, 0x00, 0x07, 0xE8]));
        fc_payload.extend_from_slice(&mk_fc_msg([0x00, 0x00, 0x07, 0xE0]));
        let fc_tx = encode_rpc(
            &spec,
            0x00CF_B7B0,
            0xB336_8BFB,
            kind::J2534,
            cmd::START_MSG_FILTER,
            &fc_payload,
        );
        assert_eq!(
            &fc_tx[16..fc_tx.len() - 4],
            &unhex(
                "78000000b0b7cf00fb8b36b3000000000800000003000000\
                 20000000058000000000000040000000000000000400000000000000ffffffff\
                 20000000058000000000000040000000000000000400000000000000000007e8\
                 20000000058000000000000040000000000000000400000000000000000007e0"
            )[..]
        );
    }

    #[test]
    fn decoder_resyncs_on_garbage() {
        let spec = WireSpec::default();
        let good = encode(&spec, cmd::OPEN, 1, &[0xAA; 8]);
        let mut d = Decoder::new(spec);
        let mut junk = vec![0xFF, 0x00, 0x11, 0x55, 0x55, 0x00];
        junk.extend_from_slice(&good);
        let out = d.push(&junk);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].opcode, cmd::OPEN);
    }

    #[test]
    fn decoder_handles_split_frames() {
        let spec = WireSpec::default();
        let f = encode(&spec, cmd::CONNECT, 2, &[9; 40]);
        let mut d = Decoder::new(spec);
        assert!(d.push(&f[..4]).is_empty());
        assert!(d.push(&f[4..18]).is_empty());
        let out = d.push(&f[18..]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].payload.len(), 40);
    }

    #[test]
    fn bad_crc_is_dropped() {
        let spec = WireSpec::default();
        let mut f = encode(&spec, cmd::OPEN, 1, &[1, 2, 3, 4]);
        let n = f.len();
        f[n - 1] ^= 0xFF;
        let mut d = Decoder::new(spec);
        assert!(d.push(&f).is_empty());
        assert_eq!(d.bad_frames, 1);
    }

    // ---- TopScan profile: wire-level checks against live captures ---------

    /// Fake VCI that records every TX frame and answers generically:
    /// CONNECT → handle, READ_MSGS → empty, START_MSG_FILTER → id,
    /// FIVE_BAUD ioctl → KW reply, everything else → status 0.
    struct Recorder {
        addr: String,
        tx: Arc<Mutex<Vec<Frame>>>,
        stop: Arc<AtomicBool>,
    }

    impl Recorder {
        fn start() -> Recorder {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap().to_string();
            let (tx, stop) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicBool::new(false)));
            let (rec, st) = (tx.clone(), stop.clone());
            thread::spawn(move || {
                let (sock, _) = listener.accept().unwrap();
                sock.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
                Recorder::serve(sock, rec, st);
            });
            Recorder { addr, tx, stop }
        }

        /// The same fake device behind a Unix socketpair (the Android
        /// transport). Returns the host's end.
        #[cfg(unix)]
        fn start_unix() -> (Recorder, std::os::unix::net::UnixStream) {
            let (host, dev) = std::os::unix::net::UnixStream::pair().unwrap();
            dev.set_read_timeout(Some(Duration::from_millis(5))).unwrap();
            let (tx, stop) = (Arc::new(Mutex::new(Vec::new())), Arc::new(AtomicBool::new(false)));
            let (rec, st) = (tx.clone(), stop.clone());
            thread::spawn(move || Recorder::serve(dev, rec, st));
            (Recorder { addr: String::new(), tx, stop }, host)
        }

        fn serve<S: std::io::Read + std::io::Write>(
            mut sock: S,
            rec: Arc<Mutex<Vec<Frame>>>,
            st: Arc<AtomicBool>,
        ) {
            let spec = WireSpec::default();
            let mut dec = Decoder::new(spec.clone());
            let mut buf = [0u8; 8192];
            while !st.load(Ordering::SeqCst) {
                let n = match sock.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(_) => continue,
                };
                for f in dec.push(&buf[..n]) {
                    let payload = match (f.kind_or_status, f.opcode) {
                        (kind::J2534, cmd::OPEN) => b"AD900:SAE J2534\0".to_vec(),
                        (kind::J2534, cmd::READ_VERSION) => {
                            let mut p = vec![0u8; 4];
                            p.extend_from_slice(b"TopScanV9 Jan 29 2026 V1.63");
                            p
                        }
                        (kind::J2534, cmd::CONNECT) => {
                            0x64940dadu32.to_le_bytes().to_vec()
                        }
                        (kind::J2534, cmd::READ_MSGS) => Vec::new(),
                        (kind::J2534, cmd::START_MSG_FILTER) => {
                            0x20000000u32.to_le_bytes().to_vec()
                        }
                        (kind::IOCTL, cmd::IOCTL_FIVE_BAUD_INIT_AUTEL) => {
                            // capture: [len=6, ?, ?, ?, kw1=08, kw2=08, ...]
                            vec![6, 0, 0, 0, 8, 8, 0, 0]
                        }
                        _ => Vec::new(),
                    };
                    let out = encode_rpc(&spec, f.req_id, f.channel_id, 0, 0, &payload);
                    if sock.write_all(&out).is_err() {
                        return;
                    }
                    let mut rec = rec.lock().unwrap();
                    rec.push(f);
                }
            }
        }

        fn backend(&self) -> J2534RpcBackend {
            J2534RpcBackend::with_profile(TOPSCAN_PROFILE.clone())
                .with_tcp_transport(self.addr.clone())
        }

        /// TX frames after the open handshake + ReadVersion.
        fn frames(&self) -> Vec<Frame> {
            self.tx.lock().unwrap().clone()
        }
    }

    impl Drop for Recorder {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
        }
    }

    /// Checksum-mode RX restore for ISO9141 frames (no length field): the
    /// AP200 leaves the checksum in, the TopScan strips it; both must end up
    /// with exactly one checksum byte (live W211 frames, 2026-11-14).
    #[test]
    fn iso9141_rx_checksum_restored_exactly_once() {
        let mut kept = Msg::new(3, vec![0x48, 0x6B, 0x12, 0x41, 0x0C, 0x0A, 0xA8, 0xC4]); // AP200
        restore_kline_checksum(&mut kept);
        assert_eq!(kept.data, vec![0x48, 0x6B, 0x12, 0x41, 0x0C, 0x0A, 0xA8, 0xC4]);
        assert_eq!(kept.extra_data_index, 7);
        let mut stripped = Msg::new(3, vec![0x48, 0x6B, 0x12, 0x41, 0x0C, 0x0A, 0xA4]); // TopScan
        restore_kline_checksum(&mut stripped);
        assert_eq!(stripped.data, vec![0x48, 0x6B, 0x12, 0x41, 0x0C, 0x0A, 0xA4, 0xC0]);
        assert_eq!(stripped.extra_data_index, 7);
    }

    /// TopScan profile: unframed frames are always restored, even when the
    /// last data byte happens to equal the checksum of the rest (I-018).
    #[test]
    fn topscan_unframed_restore_has_no_coincidence_gap() {
        // 48 6B 12 41 0C 0A + data byte equal to the checksum of the prefix.
        let prefix = [0x48u8, 0x6B, 0x12, 0x41, 0x0C, 0x0A];
        let mut d = prefix.to_vec();
        d.push(kline_checksum(&prefix));
        let mut m = Msg::new(3, d.clone());
        restore_kline_checksum_for(&mut m, TOPSCAN_PROFILE.rx_unframed_checksum_stripped);
        assert_eq!(m.data.len(), d.len() + 1, "TopScan strips: must append");
        assert_eq!(m.data[d.len()], kline_checksum(&d));
        // AP200 profile keeps detect-existing (it may leave the checksum in).
        let mut a = Msg::new(3, d.clone());
        restore_kline_checksum_for(&mut a, AP200_PROFILE.rx_unframed_checksum_stripped);
        assert_eq!(a.data, d);
    }

    /// Bluetooth names map to profiles only through their `bt_hints`.
    #[test]
    fn bt_names_map_to_profiles() {
        assert_eq!(profile_for_bt_name("AP-000000000001").map(|p| p.name), Some("ap200"));
        // The AP2500's `AP-25…` also matches the AP200's `^ap-`: the more
        // specific profile is listed first.
        assert_eq!(profile_for_bt_name("AP-250000000002").map(|p| p.name), Some("ap2500"));
        assert_eq!(profile_for_bt_name("JV11000000000001").map(|p| p.name), Some("topscan"));
        assert!(profile_for_bt_name("MX Master 3S").is_none());
        assert!(profile_for_bt_name("LAP-TOP").is_none()); // `^ap-` is a prefix, not a substring
        assert_eq!(profile_by_name("TopScan").map(|p| p.label), Some("TopScan"));
        assert!(AP200_PROFILE.pin_mux && TOPSCAN_PROFILE.pin_mux);
        assert!(!AP200_PROFILE.remux_reopens_channel && TOPSCAN_PROFILE.remux_reopens_channel);
        assert!(TOPSCAN_PROFILE.firmware_status && !AP200_PROFILE.firmware_status);

        // When both an AP2500 and an AP200 are paired (AP2500 listed first),
        // AP200 discovery must skip AP-25* and pick only the AP200.
        let paired = vec![
            ("02-00-00-00-00-03".into(), "AP-250000000002".into()),
            ("02-00-00-00-00-02".into(), "JV11000000000001".into()),
            ("02-00-00-00-00-01".into(), "AP-000000000001".into()),
        ];
        assert_eq!(
            filter_bt_macs_for_profile(&AP200_PROFILE, &paired),
            vec!["02-00-00-00-00-01".to_string()]
        );
        assert_eq!(
            filter_bt_macs_for_profile(&AP2500_PROFILE, &paired),
            vec!["02-00-00-00-00-03".to_string()]
        );
        assert_eq!(
            filter_bt_macs_for_profile(&TOPSCAN_PROFILE, &paired),
            vec!["02-00-00-00-00-02".to_string()]
        );
    }

    /// The AP2500 is the AP200 on the wire (FINDINGS F-047, F-049): only its
    /// identity may differ, so it can't drift into its own code path.
    #[test]
    fn ap2500_profile_is_the_ap200_wire_profile() {
        let (a, b) = (&AP2500_PROFILE, &AP200_PROFILE);
        assert_eq!((a.name, a.label), ("ap2500", "AP2500"));
        assert_eq!(a.open_handshake, b.open_handshake);
        assert_eq!(a.wire_proto as usize, b.wire_proto as usize);
        assert_eq!(a.is_kline as usize, b.is_kline as usize);
        assert_eq!(a.post_connect as usize, b.post_connect as usize);
        assert_eq!(a.rx_unframed_checksum_stripped, b.rx_unframed_checksum_stripped);
        assert_eq!(a.pin_mux, b.pin_mux);
        assert_eq!(a.remux_reopens_channel, b.remux_reopens_channel);
        assert_eq!(a.simple_write_header, b.simple_write_header);
        assert_eq!(a.firmware_status, b.firmware_status);
        assert_eq!(a.five_baud, b.five_baud);
        assert_eq!(a.protocols, b.protocols);
        assert!(detect_profile("Dec  9 2023 16:02:48  V1.05").is_none()); // AP200-format string
    }

    /// Firmware update commands never reach an adapter (F-009, F-048).
    #[test]
    fn firmware_commands_are_never_sent() {
        use std::io::Read;
        assert!(is_firmware_command(2, 0));
        for op in [0x1_0002, 0x1_0003, 0x1_0004] {
            assert!(is_firmware_command(kind::IOCTL, op));
        }
        for op in [0x1_0000, 0x1_0001, 0x1_0005, cmd::IOCTL_READ_VBATT, cmd::IOCTL_SET_CONFIG] {
            assert!(!is_firmware_command(kind::IOCTL, op), "0x{op:X}");
        }
        assert!(!is_firmware_command(kind::J2534, 0x1_0002));
        // The request path refuses before anything is written to the link.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let h = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            let mut got = Vec::new();
            let mut buf = [0u8; 1024];
            while let Ok(n) = sock.read(&mut buf) {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            got
        });
        let link = LiveLink::open_tcp(&addr, WireSpec::default()).unwrap();
        for (k, op) in [(2, 0x1_0002), (kind::IOCTL, 0x1_0003), (kind::IOCTL, 0x1_0004)] {
            let r = link.request(&WireSpec::default(), DEVICE_CHANNEL, k, op, &[], Duration::from_millis(100));
            assert!(matches!(r, Err(BackendError::NotSupported(_))), "{k} 0x{op:X}");
        }
        drop(link);
        assert!(h.join().unwrap().is_empty(), "a firmware command reached the link");
    }

    /// The DLL starts with the AP200 profile; a TopScan behind the manager
    /// must be recognised from ReadVersion so it never gets AP200 ProtocolIDs.
    #[test]
    fn adapter_is_detected_from_read_version() {
        let mut b = J2534RpcBackend::default();
        b.apply_detected_profile("Jun 14 2025 11:13:50  V2.06"); // real AP200 string
        assert_eq!(b.profile.name, "ap200");
        b.apply_detected_profile("TopScanV9 Jan 29 2026 V1.63"); // real TopScan string
        assert_eq!(b.profile.name, "topscan");
        assert_eq!((b.profile.wire_proto)(6), 6);
        assert!(b.profile.simple_write_header);
        // A same-name variant (probe --ab) is kept, not reset to the stock profile.
        let mut v = TOPSCAN_PROFILE.clone();
        v.simple_write_header = false;
        let mut t = J2534RpcBackend::with_profile(v);
        t.apply_detected_profile("TopScanV9 May 30 2023 V1.32"); // bootloader string
        assert!(!t.profile.simple_write_header);
    }

    /// Orphaned replies (their request already timed out) are dropped when
    /// the next request starts, not left in the queue forever (I-002).
    #[test]
    fn orphan_frames_are_dropped_at_next_request() {
        let rec = Recorder::start();
        let link = LiveLink::open_tcp(&rec.addr, WireSpec::default()).unwrap();
        link.rx.lock().unwrap().push_back(Frame {
            req_id: 0xDEAD_BEEF,
            channel_id: DEVICE_CHANNEL,
            kind_or_status: 0,
            opcode: cmd::READ_VERSION,
            payload: vec![],
        });
        let r = link
            .request(&WireSpec::default(), DEVICE_CHANNEL, kind::IOCTL, cmd::IOCTL_READ_VBATT, &[], Duration::from_secs(1))
            .unwrap();
        assert_ne!(r.req_id, 0xDEAD_BEEF);
        assert!(link.rx.lock().unwrap().iter().all(|f| f.req_id != 0xDEAD_BEEF));
    }

    /// Shared keepalive policy (all adapters): READ_VBATT only once the link
    /// is idle, and never while another request is in flight.
    #[test]
    fn keepalive_only_when_idle_and_never_overlaps_a_request() {
        let rec = Recorder::start();
        let link = Arc::new(LiveLink::open_tcp(&rec.addr, WireSpec::default()).unwrap());
        let spec = WireSpec::default();
        let vbatt = |r: &Recorder| {
            r.frames()
                .iter()
                .filter(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_READ_VBATT)
                .count()
        };

        // Recently active: nothing sent.
        link.keepalive_if_idle(&spec, Duration::from_secs(3600));
        thread::sleep(Duration::from_millis(50));
        assert_eq!(vbatt(&rec), 0);

        // A request in flight (turn held): skipped even though "idle" is 0.
        let turn = link.turn.lock().unwrap();
        let l2 = link.clone();
        let s2 = spec.clone();
        thread::spawn(move || l2.keepalive_if_idle(&s2, Duration::ZERO))
            .join()
            .unwrap();
        drop(turn);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(vbatt(&rec), 0, "keepalive overlapped an in-flight request");

        // Idle and free: exactly one READ_VBATT on the device channel.
        link.keepalive_if_idle(&spec, Duration::ZERO);
        thread::sleep(Duration::from_millis(50));
        assert_eq!(vbatt(&rec), 1);
        let f = rec.frames().into_iter().find(|f| f.opcode == cmd::IOCTL_READ_VBATT).unwrap();
        assert_eq!(f.channel_id, DEVICE_CHANNEL);
    }

    #[test]
    fn topscan_open_sends_capture_handshake_and_detects_bootloader() {
        let rec = Recorder::start();
        let mut b = rec.backend();
        b.open().unwrap();
        let frames = rec.frames();
        assert_eq!(frames[0].opcode, cmd::OPEN);
        assert_eq!(&frames[0].payload[..], &TOPSCAN_PROFILE.open_handshake[..]);
        assert_eq!(frames[1].opcode, cmd::READ_VERSION);
        assert_eq!(b.firmware_version, "V1.63");
    }

    /// The Android transport: a socketpair end as the only link. The handshake
    /// and version read run over it, this process owns the link (so the
    /// keepalive runs), and the backend can open it again after a close.
    #[cfg(unix)]
    #[test]
    fn stream_transport_owns_the_link_and_reopens() {
        let (rec, host) = Recorder::start_unix();
        let mut b = J2534RpcBackend::with_profile(TOPSCAN_PROFILE.clone()).with_stream_transport(host);
        b.open().unwrap();
        assert!(b.link.as_ref().unwrap().owns_hw_link);
        assert!(b.keepalive.is_some(), "keepalive must run on a hardware link");
        let frames = rec.frames();
        assert_eq!(frames[0].opcode, cmd::OPEN);
        assert_eq!(frames[1].opcode, cmd::READ_VERSION);
        assert_eq!(b.firmware_version, "V1.63");

        b.close();
        assert!(b.keepalive.is_none());
        b.open().unwrap();
        let ch = b.start_channel(j2534_spec::protocol::ISO15765, 0x900, 500_000).unwrap();
        assert!(rec.frames().iter().any(|f| f.opcode == cmd::CONNECT));
        b.stop_channel(ch).unwrap();
    }

    /// A stream transport whose peer is gone fails the open; it never falls
    /// back to the daemon port or a serial device.
    #[cfg(unix)]
    #[test]
    fn stream_transport_without_peer_does_not_fall_back() {
        let (host, dev) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(dev);
        let mut b = J2534RpcBackend::with_profile(TOPSCAN_PROFILE.clone()).with_stream_transport(host);
        assert!(b.open().is_err());
        assert!(b.link.is_none());
    }

    #[test]
    fn topscan_connect_matches_capture_without_post_connect() {
        let rec = Recorder::start();
        let mut b = rec.backend();
        b.open().unwrap();
        let ch = b.start_channel(j2534_spec::protocol::ISO15765, 0x900, 500_000).unwrap();
        let frames = rec.frames();
        let conn = frames.iter().find(|f| f.opcode == cmd::CONNECT).unwrap();
        // Capture: plain proto 6, flags 0x900, 500000 baud.
        assert_eq!(
            conn.payload,
            [6u32.to_le_bytes(), 0x900u32.to_le_bytes(), 500000u32.to_le_bytes()].concat()
        );
        // No SET_CONFIGs after Connect: the vendor post-connect params aren't
        // needed (FINDINGS F-037), and the Autel J1962_PINS must never be sent.
        assert!(
            !frames
                .iter()
                .any(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_SET_CONFIG),
            "unexpected post-connect SET_CONFIG"
        );
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn topscan_flow_filter_records_use_shared_align4_layout() {
        // Same filter encoding as the AP200 (FINDINGS F-037): align-4
        // records, FRAME_PAD on the flow-control filter, J2534 big-endian
        // CAN IDs passed through unchanged.
        let rec = Recorder::start();
        let mut b = rec.backend();
        b.open().unwrap();
        let ch = b.start_channel(j2534_spec::protocol::ISO15765, 0x900, 500_000).unwrap();
        let fid = b
            .start_msg_filter(
                ch,
                j2534_spec::filter::FLOW_CONTROL_FILTER,
                &[0xFF, 0xFF, 0xFF, 0xFF],
                &0x07E8u32.to_be_bytes(),
                &0x07E0u32.to_be_bytes(),
                j2534_spec::tx_flags::ISO15765_FRAME_PAD,
            )
            .unwrap();
        assert_eq!(fid, Some(0x20000000));
        let f = rec
            .frames()
            .into_iter()
            .find(|f| f.opcode == cmd::START_MSG_FILTER)
            .unwrap();
        let p = &f.payload;
        assert_eq!(&p[0..4], &3u32.to_le_bytes()); // FLOW_CONTROL_FILTER
        for (i, off) in [4usize, 36, 68].into_iter().enumerate() {
            assert_eq!(&p[off..off + 4], &32u32.to_le_bytes(), "record {i} len");
            assert_eq!(&p[off + 4..off + 8], &6u32.to_le_bytes(), "record {i} proto");
            assert_eq!(
                u32::from_le_bytes(p[off + 12..off + 16].try_into().unwrap()),
                j2534_spec::tx_flags::ISO15765_FRAME_PAD,
                "record {i} tx_flags"
            );
        }
        assert_eq!(p.len(), 4 + 3 * 32);
        assert_eq!(&p[36 + 28..36 + 32], &[0x00, 0x00, 0x07, 0xE8]);
        assert_eq!(&p[68 + 28..68 + 32], &[0x00, 0x00, 0x07, 0xE0]);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn topscan_write_msgs_header_is_simple_one() {
        let rec = Recorder::start();
        let mut b = rec.backend();
        b.open().unwrap();
        let ch = b.start_channel(j2534_spec::protocol::ISO15765, 0x900, 500_000).unwrap();
        let m = Msg::new(j2534_spec::protocol::ISO15765, vec![0x07, 0xE0, 0x10, 0x92]);
        b.transmit(ch, &[m], Duration::from_millis(200)).unwrap();
        let f = rec
            .frames()
            .into_iter()
            .find(|f| f.opcode == cmd::WRITE_MSGS)
            .unwrap();
        // Capture: [1, timeout_ms, 32-byte record proto=6 data=07E01092].
        assert_eq!(&f.payload[0..4], &1u32.to_le_bytes());
        assert_eq!(&f.payload[4..8], &200u32.to_le_bytes());
        let (wm, n) = decode_wire_msg(&f.payload[8..]).unwrap();
        assert_eq!(n, 32);
        assert_eq!(wm.protocol_id, 6);
        assert_eq!(wm.data, vec![0x07, 0xE0, 0x10, 0x92]);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn kline_transmit_does_not_double_append_checksum_before_autel_five_baud() {
        // Before Autel's 0x8002 5-baud reopen (e.g. ISO9141 + FAST_INIT on
        // Sprinter CR3, or TopScan), firmware appends the TX checksum natively
        // (`0x08030A56`), so the host must send the un-checksummed payload.
        let rec = Recorder::start();
        let mut b = rec.backend();
        b.open().unwrap();
        let ch = b.start_channel(j2534_spec::protocol::ISO9141, 0x0000_1000, 10_400).unwrap();
        let m = Msg::new(j2534_spec::protocol::ISO9141, vec![0x82, 0x12, 0xF3, 0x83, 0x00]);
        b.transmit(ch, &[m], Duration::from_millis(100)).unwrap();
        let f = rec
            .frames()
            .into_iter()
            .find(|f| f.opcode == cmd::WRITE_MSGS)
            .unwrap();
        let (wm, _) = decode_wire_msg(&f.payload[8..]).unwrap();
        assert_eq!(wm.protocol_id, 3);
        assert_eq!(wm.data, vec![0x82, 0x12, 0xF3, 0x83, 0x00]);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn topscan_five_baud_uses_w_batch_then_bare_ioctl() {
        let rec = Recorder::start();
        let mut b = rec.backend();
        b.open().unwrap();
        let ch = b.start_channel(j2534_spec::protocol::ISO9141, 0x0002_0000, 10_400).unwrap();
        let kw = b.five_baud_init(ch, 0x33, Duration::from_secs(1)).unwrap();
        assert_eq!(kw, [0x08, 0x08]);
        let frames = rec.frames();
        let cfgs: Vec<(u32, u32)> = frames
            .iter()
            .filter(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_SET_CONFIG)
            .map(|f| {
                (
                    u32::from_le_bytes(f.payload[4..8].try_into().unwrap()),
                    u32::from_le_bytes(f.payload[8..12].try_into().unwrap()),
                )
            })
            .collect();
        // post_connect (K-line) followed by the capture's W-batch; no Autel
        // FIVE_BAUD_MOD (0x21) and no P-parameter restore after the ioctl.
        let wbatch = &cfgs[cfgs.len() - 6..];
        assert_eq!(
            wbatch,
            &[
                (0x19, 1000),
                (0x0E, 1000),
                (0x0F, 550),
                (0x10, 550),
                (0x11, 40),
                (0x29, 1000),
            ]
        );
        assert!(!cfgs.iter().any(|(p, _)| *p == 0x21));
        let ioctl = frames
            .iter()
            .find(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_FIVE_BAUD_INIT_AUTEL)
            .unwrap();
        assert_eq!(ioctl.payload, [1u32.to_le_bytes(), 0x33u32.to_le_bytes()].concat());
        // The Autel 92-byte 0x8002 descriptor must never be sent.
        assert!(!frames.iter().any(|f| f.opcode == 0x0000_8002));
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn topscan_bootloader_status_rejected_at_open() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let h = thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            let spec = WireSpec::default();
            let mut dec = Decoder::new(spec.clone());
            let mut buf = [0u8; 4096];
            let mut seen_open = false;
            loop {
                let n = match sock.read(&mut buf) {
                    Ok(0) => return,
                    Ok(n) => n,
                    Err(_) => continue,
                };
                for f in dec.push(&buf[..n]) {
                    let (status, payload) = if f.opcode == cmd::OPEN {
                        seen_open = true;
                        (0, b"AD900:SAE J2534\0".to_vec())
                    } else if seen_open && f.opcode == cmd::READ_VERSION {
                        // status 1 = bootloader, version string V1.32
                        let mut p = vec![0u8; 4];
                        p.extend_from_slice(b"TopScanV9 May 30 2023 V1.32");
                        (1, p)
                    } else {
                        (0, Vec::new())
                    };
                    let out = encode_rpc(&spec, f.req_id, f.channel_id, status, 0, &payload);
                    if sock.write_all(&out).is_err() {
                        return;
                    }
                }
            }
        });
        let mut b = J2534RpcBackend::with_profile(TOPSCAN_PROFILE.clone())
            .with_tcp_transport(addr);
        let err = b.open().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("bootloader"), "unexpected error: {msg}");
        assert!(msg.contains("TOPSCAN_FIRMWARE_RESTORE.md"), "unexpected error: {msg}");
        drop(b);
        let _ = h;
    }

    #[test]
    fn autel_five_baud_descriptor_preserves_custom_pin_and_baud() {
        let rec = Recorder::start();
        let mut b = J2534RpcBackend::with_profile(AP2500_PROFILE.clone())
            .with_tcp_transport(rec.addr.clone());
        b.open().unwrap();
        // T1N Sprinter ARS2 Airbag: ISO9141 + ISO9141_K_LINE_ONLY (0x1000) @ 9600 baud on Pin 13 (0x0D00).
        let ch = b
            .start_channel(
                j2534_spec::protocol::ISO9141,
                j2534_spec::connect_flags::ISO9141_K_LINE_ONLY,
                9_600,
            )
            .unwrap();
        b.set_config(ch, j2534_spec::config::J1962_PINS, 0x0D00)
            .unwrap();
        let _ = b
            .five_baud_init(ch, 0xFF, Duration::from_secs(1))
            .unwrap();
        let frames = rec.frames();
        let desc_frame = frames
            .iter()
            .find(|f| f.kind_or_status == kind::IOCTL && f.opcode == 0x0000_8002)
            .expect("0x8002 5-baud descriptor must be sent on AP2500");
        let d = &desc_frame.payload;
        assert_eq!(d.len(), 92);
        // Mode = 1 (ISO9141_PS)
        assert_eq!(u32::from_le_bytes(d[12..16].try_into().unwrap()), 1);
        // Baud = 9600 (not hardcoded 10400)
        assert_eq!(u32::from_le_bytes(d[16..20].try_into().unwrap()), 9_600);
        // Pin2 = 0 (K_LINE_ONLY / 0x0D00), Pin1 = 13 (OBD Pin 13, not Pin 7!)
        assert_eq!(d[24], 0);
        assert_eq!(u16::from_le_bytes(d[26..28].try_into().unwrap()), 13);
        assert_eq!(d[63], 0xFF);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn topscan_ps_channel_binds_j1962_pins_without_ffff0000_prefix() {
        let rec = Recorder::start();
        let mut b = rec.backend(); // TOPSCAN_PROFILE
        b.open().unwrap();
        // FORScan MS-CAN / HS3-CAN flow: Connect(ISO15765_PS = 0x8005) -> SET_CONFIG(J1962_PINS = 0x030B).
        let ch = b
            .start_channel(j2534_spec::protocol::ISO15765_PS, 0, 125_000)
            .unwrap();
        b.set_config(ch, j2534_spec::config::J1962_PINS, 0x030B)
            .unwrap();
        b.start_msg_filter(
            ch,
            j2534_spec::filter::FLOW_CONTROL_FILTER,
            &[0xFF, 0xFF, 0xFF, 0xFF],
            &0x0768u32.to_be_bytes(),
            &0x0760u32.to_be_bytes(),
            0,
        )
        .unwrap();
        let frames = rec.frames();
        let connects: Vec<&Frame> = frames
            .iter()
            .filter(|f| f.kind_or_status == kind::J2534 && f.opcode == cmd::CONNECT)
            .collect();
        assert_eq!(connects.len(), 1, "must not disconnect/reconnect on first _PS pin bind");
        assert_eq!(
            u32::from_le_bytes(connects[0].payload[0..4].try_into().unwrap()),
            j2534_spec::protocol::ISO15765_PS
        );
        let pin_cfgs: Vec<u32> = frames
            .iter()
            .filter(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_SET_CONFIG)
            .filter_map(|f| {
                let param = u32::from_le_bytes(f.payload[4..8].try_into().unwrap());
                let val = u32::from_le_bytes(f.payload[8..12].try_into().unwrap());
                (param == j2534_spec::config::J1962_PINS).then_some(val)
            })
            .collect();
        // TopScan uses bits 16..23 as optional pin3 (0x08047220), so 0xFFFF_0000 must NOT be added.
        assert_eq!(pin_cfgs, vec![0x0000_030B]);
        b.stop_channel(ch).unwrap();
    }

    #[test]
    fn topscan_plain_remux_reopens_as_ps_and_unpinned_ps_auto_pins_before_five_baud() {
        let rec = Recorder::start();
        let mut b = rec.backend(); // TOPSCAN_PROFILE
        b.open().unwrap();

        // 1. Legacy J2534-1 caller opens plain ISO14230 (4), then switches to Pin 11 (0x0B00).
        let ch = b
            .start_channel(
                j2534_spec::protocol::ISO14230,
                j2534_spec::connect_flags::ISO9141_K_LINE_ONLY,
                10_400,
            )
            .unwrap();
        b.set_config(ch, j2534_spec::config::J1962_PINS, 0x0B00)
            .unwrap();
        let frames = rec.frames();
        let connects: Vec<u32> = frames
            .iter()
            .filter(|f| f.channel_id == ch.0 && f.kind_or_status == kind::J2534 && f.opcode == cmd::CONNECT)
            .map(|f| u32::from_le_bytes(f.payload[0..4].try_into().unwrap()))
            .collect();
        assert_eq!(
            connects,
            vec![j2534_spec::protocol::ISO14230, j2534_spec::protocol::ISO14230_PS],
            "plain channel must reopen as _PS when re-muxed off default pins"
        );
        b.stop_channel(ch).unwrap();

        // 2. F-040 safety guard: opening ISO9141_PS (0x8002) without J1962_PINS must
        // auto-bind default 0x070F before FIVE_BAUD_INIT (0x10000) so [ch + 0x178] is non-null.
        let ch2 = b
            .start_channel(j2534_spec::protocol::ISO9141_PS, 0, 10_400)
            .unwrap();
        let kw = b.five_baud_init(ch2, 0x33, Duration::from_secs(1)).unwrap();
        assert_eq!(kw, [0x08, 0x08]);
        let ch2_frames = rec.frames();
        let pin_pos = ch2_frames
            .iter()
            .position(|f| {
                f.channel_id == ch2.0
                    && f.kind_or_status == kind::IOCTL
                    && f.opcode == cmd::IOCTL_SET_CONFIG
                    && u32::from_le_bytes(f.payload[4..8].try_into().unwrap())
                        == j2534_spec::config::J1962_PINS
                    && u32::from_le_bytes(f.payload[8..12].try_into().unwrap()) == 0x070F
            })
            .expect("default J1962_PINS=0x070F must be bound before FIVE_BAUD_INIT");
        let fb_pos = ch2_frames
            .iter()
            .position(|f| {
                f.channel_id == ch2.0
                    && f.kind_or_status == kind::IOCTL
                    && f.opcode == cmd::IOCTL_FIVE_BAUD_INIT_AUTEL
            })
            .unwrap();
        assert!(pin_pos < fb_pos, "J1962_PINS must precede FIVE_BAUD_INIT");
        b.stop_channel(ch2).unwrap();
    }

    #[test]
    fn j2534_2_sw_can_ft_can_and_can_fd_wire_semantics() {
        let rec = Recorder::start();
        let mut b = rec.backend();
        b.open().unwrap();

        // 1. SW_ISO15765_PS (0x8007) without explicit J1962_PINS auto-binds Pin 1 (0x0100)
        //    before SW_CAN_HS / SW_CAN_NS or FLOW_CONTROL_FILTER.
        let sw_ch = b
            .start_channel(j2534_spec::protocol::SW_ISO15765_PS, 0, 33_333)
            .unwrap();
        b.sw_can_mode(sw_ch, true).unwrap();
        b.sw_can_mode(sw_ch, false).unwrap();
        let fid = b
            .start_msg_filter(
                sw_ch,
                j2534_spec::filter::FLOW_CONTROL_FILTER,
                &[0xFF, 0xFF, 0xFF, 0xFF],
                &[0x00, 0x00, 0x07, 0xE8],
                &[0x00, 0x00, 0x07, 0xE0],
                j2534_spec::tx_flags::ISO15765_FRAME_PAD,
            )
            .unwrap();
        assert_eq!(fid, Some(0x2000_0000));
        b.stop_channel(sw_ch).unwrap();

        let frames = rec.frames();
        assert!(frames.iter().any(|f| {
            f.channel_id == sw_ch.0
                && f.kind_or_status == kind::IOCTL
                && f.opcode == cmd::IOCTL_SET_CONFIG
                && u32::from_le_bytes(f.payload[4..8].try_into().unwrap())
                    == j2534_spec::config::J1962_PINS
                && u32::from_le_bytes(f.payload[8..12].try_into().unwrap()) == 0x0100
        }));
        assert!(frames.iter().any(|f| {
            f.channel_id == sw_ch.0
                && f.kind_or_status == kind::IOCTL
                && f.opcode == cmd::IOCTL_SW_CAN_HS
                && f.payload.is_empty()
        }));
        assert!(frames.iter().any(|f| {
            f.channel_id == sw_ch.0
                && f.kind_or_status == kind::IOCTL
                && f.opcode == cmd::IOCTL_SW_CAN_NS
                && f.payload.is_empty()
        }));
        let sw_flt = frames
            .iter()
            .find(|f| {
                f.channel_id == sw_ch.0
                    && f.kind_or_status == kind::J2534
                    && f.opcode == cmd::START_MSG_FILTER
            })
            .unwrap();
        assert_eq!(sw_flt.payload.len(), 4 + 3 * 32);
        assert_eq!(
            u32::from_le_bytes(sw_flt.payload[4 + 12..4 + 16].try_into().unwrap()),
            j2534_spec::tx_flags::ISO15765_FRAME_PAD
        );

        // 2. Vendor CAN-FD alias `ISO15765_FD_PS_ALT (0x1000C)` normalizes to `FD_ISO15765_PS (0x8012)` on wire.
        let fd_ch = b
            .start_channel(j2534_spec::protocol::ISO15765_FD_PS_ALT, 0, 500_000)
            .unwrap();
        b.set_config(fd_ch, j2534_spec::config::J1962_PINS, 0x060E)
            .unwrap();
        b.set_config(fd_ch, j2534_spec::config::FD_CAN_DATA_PHASE_RATE, 2_000_000)
            .unwrap();
        b.start_msg_filter(
            fd_ch,
            j2534_spec::filter::FLOW_CONTROL_FILTER,
            &[0xFF, 0xFF, 0xFF, 0xFF],
            &[0x00, 0x00, 0x07, 0xE8],
            &[0x00, 0x00, 0x07, 0xE0],
            j2534_spec::tx_flags::ISO15765_FRAME_PAD,
        )
        .unwrap();
        b.stop_channel(fd_ch).unwrap();

        let fd_frames = rec.frames();
        let conn = fd_frames
            .iter()
            .find(|f| {
                f.channel_id == fd_ch.0
                    && f.kind_or_status == kind::J2534
                    && f.opcode == cmd::CONNECT
            })
            .unwrap();
        assert_eq!(
            u32::from_le_bytes(conn.payload[0..4].try_into().unwrap()),
            j2534_spec::protocol::FD_ISO15765_PS
        );
        let fd_flt = fd_frames
            .iter()
            .find(|f| {
                f.channel_id == fd_ch.0
                    && f.kind_or_status == kind::J2534
                    && f.opcode == cmd::START_MSG_FILTER
            })
            .unwrap();
        assert_eq!(fd_flt.payload.len(), 4 + 3 * 32);
        assert_eq!(
            u32::from_le_bytes(fd_flt.payload[4 + 12..4 + 16].try_into().unwrap()),
            j2534_spec::tx_flags::ISO15765_FRAME_PAD
        );
        // AP200 profile exposes SW_CAN/FT_CAN (`0x8007..0x8010`) and omits CAN-FD (`0x8011..0x8012`).
        assert!(AP200_PROFILE.protocols.contains(&j2534_spec::protocol::SW_CAN_PS));
        assert!(AP200_PROFILE.protocols.contains(&j2534_spec::protocol::FT_ISO15765_PS));
        assert!(!AP200_PROFILE.protocols.contains(&j2534_spec::protocol::FD_CAN_PS));
        assert!(TOPSCAN_PROFILE.protocols.contains(&j2534_spec::protocol::FD_CAN_PS));
        assert!(TOPSCAN_PROFILE.protocols.contains(&j2534_spec::protocol::FD_ISO15765_PS));
    }

    /// Phase 1 (I-032, I-041): `five_baud_init` uses caller-explicit W* timers
    /// when programmed, restores caller P1/P3/P4 + LOOPBACK after Autel `0x8002`
    /// reopen, and replays hardware filters wiped by `0x8002`.
    #[test]
    fn five_baud_init_preserves_caller_timers_and_replays_filters() {
        // 1. Autel (AP200/AP2500) path.
        let rec = Recorder::start();
        let mut b = J2534RpcBackend::with_profile(AP200_PROFILE.clone())
            .with_tcp_transport(rec.addr.clone());
        b.open().unwrap();
        let ch = b
            .start_channel(
                j2534_spec::protocol::ISO14230,
                j2534_spec::connect_flags::ISO9141_K_LINE_ONLY,
                10_400,
            )
            .unwrap();
        b.set_config(ch, j2534_spec::config::W1, 400).unwrap();
        b.set_config(ch, j2534_spec::config::W5, 250).unwrap();
        b.set_config(ch, j2534_spec::config::P1_MAX, 0x2A).unwrap();
        b.set_config(ch, j2534_spec::config::P3_MIN, 0x88).unwrap();
        b.set_config(ch, j2534_spec::config::P4_MIN, 0x14).unwrap();
        b.set_config(ch, j2534_spec::config::LOOPBACK, 1).unwrap();
        let fid = b
            .start_msg_filter(ch, j2534_spec::filter::PASS_FILTER, &[0x00], &[0x00], &[], 0)
            .unwrap()
            .unwrap();

        let kw = b.five_baud_init(ch, 0x33, Duration::from_secs(2)).unwrap();
        assert_eq!(kw, [0x08, 0x08]);
        b.stop_msg_filter(ch, fid).unwrap();
        b.stop_channel(ch).unwrap();

        let frames = rec.frames();
        let pos_8002 = frames
            .iter()
            .position(|f| f.kind_or_status == kind::IOCTL && f.opcode == 0x8002)
            .expect("0x8002 descriptor sent");
        let pos_10000 = frames
            .iter()
            .position(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_FIVE_BAUD_INIT_AUTEL)
            .expect("0x10000 five-baud ioctl sent");
        let cfg_pairs = |slice: &[Frame]| -> Vec<(u32, u32)> {
            slice
                .iter()
                .filter(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_SET_CONFIG && f.payload.len() >= 12)
                .map(|f| {
                    (
                        u32::from_le_bytes(f.payload[4..8].try_into().unwrap()),
                        u32::from_le_bytes(f.payload[8..12].try_into().unwrap()),
                    )
                })
                .collect()
        };
        let during_init = cfg_pairs(&frames[pos_8002 + 1..pos_10000]);
        assert!(during_init.contains(&(j2534_spec::config::W1, 400)), "{during_init:?}");
        assert!(during_init.contains(&(j2534_spec::config::W5, 250)), "{during_init:?}");
        // Unset W2 still falls back to Autel default (550).
        assert!(during_init.contains(&(j2534_spec::config::W2, 550)), "{during_init:?}");

        let after_init = cfg_pairs(&frames[pos_10000 + 1..]);
        assert!(after_init.contains(&(j2534_spec::config::P1_MAX, 0x2A)), "{after_init:?}");
        assert!(after_init.contains(&(j2534_spec::config::P3_MIN, 0x88)), "{after_init:?}");
        assert!(after_init.contains(&(j2534_spec::config::P4_MIN, 0x14)), "{after_init:?}");
        assert!(after_init.contains(&(j2534_spec::config::LOOPBACK, 1)), "{after_init:?}");
        // Hardware filter replayed after 0x8002 reopen.
        assert!(
            frames[pos_10000 + 1..]
                .iter()
                .any(|f| f.kind_or_status == kind::J2534 && f.opcode == cmd::START_MSG_FILTER),
            "expected filter replay after Autel 0x8002 reopen"
        );

        // 2. TopScan path honors caller W1/W5 and falls back for unset W2.
        let rec_ts = Recorder::start();
        let mut b_ts = rec_ts.backend();
        b_ts.open().unwrap();
        let ch_ts = b_ts
            .start_channel(j2534_spec::protocol::ISO9141, 0, 10_400)
            .unwrap();
        b_ts.set_config(ch_ts, j2534_spec::config::W1, 420).unwrap();
        b_ts.set_config(ch_ts, j2534_spec::config::W5, 280).unwrap();
        assert_eq!(
            b_ts.five_baud_init(ch_ts, 0x33, Duration::from_secs(2)).unwrap(),
            [0x08, 0x08]
        );
        b_ts.stop_channel(ch_ts).unwrap();
        let ts_frames = rec_ts.frames();
        let ts_10000 = ts_frames
            .iter()
            .position(|f| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_FIVE_BAUD_INIT_AUTEL)
            .unwrap();
        let ts_cfgs = cfg_pairs(&ts_frames[..ts_10000]);
        assert!(ts_cfgs.contains(&(j2534_spec::config::W1, 420)));
        assert!(ts_cfgs.contains(&(j2534_spec::config::W5, 280)));
        assert!(ts_cfgs.contains(&(j2534_spec::config::W2, 550)));
    }

    /// Phase 1 (I-034): TopScan queues pre-pin SET_CONFIG on un-pinned `_PS`
    /// channels until `J1962_PINS` binds, replays configs/filters/periodics
    /// across remux reopen, and Autel rejects arbitrary non-0xFFFF upper words.
    #[test]
    fn topscan_remux_replays_state_and_autel_rejects_bad_pin_upper_word() {
        let rec = Recorder::start();
        let mut b = rec.backend();
        b.open().unwrap();
        let ch = b
            .start_channel(j2534_spec::protocol::ISO15765_PS, 0, 500_000)
            .unwrap();
        // Pre-pin SET_CONFIG must not hit hardware before J1962_PINS binds.
        b.set_config(ch, j2534_spec::config::LOOPBACK, 1).unwrap();
        b.set_config(ch, j2534_spec::config::J1962_PINS, 0x060E).unwrap();
        let fid = b
            .start_msg_filter(
                ch,
                j2534_spec::filter::FLOW_CONTROL_FILTER,
                &[0xFF; 4],
                &[0, 0, 7, 0xE8],
                &[0, 0, 7, 0xE0],
                j2534_spec::tx_flags::ISO15765_FRAME_PAD,
            )
            .unwrap()
            .unwrap();
        let pid = b
            .start_periodic_msg(ch, &Msg::new(j2534_spec::protocol::ISO15765_PS, vec![0, 0, 7, 0xE0, 0x3E, 0x00]), 2000)
            .unwrap()
            .unwrap();

        // Remux to MS-CAN Pins 3+11 triggers DISCONNECT + CONNECT(_PS) + replay.
        b.set_config(ch, j2534_spec::config::J1962_PINS, 0x030B).unwrap();
        b.stop_msg_filter(ch, fid).unwrap();
        b.stop_periodic_msg(ch, pid).unwrap();
        b.stop_channel(ch).unwrap();

        let frames = rec.frames();
        let set_cfgs: Vec<(usize, u32, u32)> = frames
            .iter()
            .enumerate()
            .filter(|(_, f)| f.kind_or_status == kind::IOCTL && f.opcode == cmd::IOCTL_SET_CONFIG && f.payload.len() >= 12)
            .map(|(i, f)| {
                (
                    i,
                    u32::from_le_bytes(f.payload[4..8].try_into().unwrap()),
                    u32::from_le_bytes(f.payload[8..12].try_into().unwrap()),
                )
            })
            .collect();
        // First SET_CONFIG on wire must be J1962_PINS=0x060E, followed by queued LOOPBACK=1.
        assert_eq!((set_cfgs[0].1, set_cfgs[0].2), (j2534_spec::config::J1962_PINS, 0x060E));
        assert_eq!((set_cfgs[1].1, set_cfgs[1].2), (j2534_spec::config::LOOPBACK, 1));
        // After remux to 0x030B, LOOPBACK=1, filter, and periodic are all replayed.
        let remux_idx = set_cfgs
            .iter()
            .find(|(_, p, v)| *p == j2534_spec::config::J1962_PINS && *v == 0x030B)
            .unwrap()
            .0;
        assert!(set_cfgs.iter().any(|(i, p, v)| *i > remux_idx && *p == j2534_spec::config::LOOPBACK && *v == 1));
        assert!(frames[remux_idx + 1..].iter().any(|f| f.kind_or_status == kind::J2534 && f.opcode == cmd::START_MSG_FILTER));
        assert!(frames[remux_idx + 1..].iter().any(|f| f.kind_or_status == kind::J2534 && f.opcode == cmd::START_PERIODIC_MSG));

        // Clearing TopScan 3rd K-line pin (0x000F_0700 -> 0x0000_0700) must reopen and send 0x0700 (audit M-4a).
        let rec_p3 = Recorder::start();
        let mut b_p3 = rec_p3.backend();
        b_p3.open().unwrap();
        let kch = b_p3.start_channel(j2534_spec::protocol::ISO9141_PS, 0, 10_400).unwrap();
        b_p3.set_config(kch, j2534_spec::config::J1962_PINS, 0x000F_0700).unwrap();
        b_p3.set_config(kch, j2534_spec::config::J1962_PINS, 0x0000_0700).unwrap();
        b_p3.stop_channel(kch).unwrap();
        let p3_vals: Vec<u32> = rec_p3
            .frames()
            .into_iter()
            .filter(|f| {
                f.kind_or_status == kind::IOCTL
                    && f.opcode == cmd::IOCTL_SET_CONFIG
                    && f.payload.len() >= 12
                    && u32::from_le_bytes(f.payload[4..8].try_into().unwrap())
                        == j2534_spec::config::J1962_PINS
            })
            .map(|f| u32::from_le_bytes(f.payload[8..12].try_into().unwrap()))
            .collect();
        assert_eq!(p3_vals, vec![0x000F_0700, 0x0000_0700]);

        // Autel rejects non-0xFFFF non-zero upper word on J1962_PINS.
        let rec_ap = Recorder::start();
        let mut b_ap = J2534RpcBackend::with_profile(AP200_PROFILE.clone())
            .with_tcp_transport(rec_ap.addr.clone());
        b_ap.open().unwrap();
        let ch_ap = b_ap.start_channel(j2534_spec::protocol::ISO14230_PS, 0, 10_400).unwrap();
        assert!(matches!(
            b_ap.set_config(ch_ap, j2534_spec::config::J1962_PINS, 0x1234_0B00),
            Err(BackendError::InvalidParam(_))
        ));
        b_ap.stop_channel(ch_ap).unwrap();
    }

    /// Phase 1 (I-035, I-036): `start_msg_filter` preserves caller `TxFlags`
    /// (`CAN_29BIT_ID`, `ISO15765_ADDR_TYPE`) and `start_periodic_msg` appends
    /// the K-line TX checksum on checksum-mode channels.
    #[test]
    fn filter_preserves_tx_flags_and_periodic_kline_appends_checksum() {
        let rec = Recorder::start();
        let mut b = J2534RpcBackend::with_profile(AP200_PROFILE.clone())
            .with_tcp_transport(rec.addr.clone());
        b.open().unwrap();

        let can_ch = b
            .start_channel(j2534_spec::protocol::CAN, j2534_spec::connect_flags::CAN_29BIT_ID, 500_000)
            .unwrap();
        let flags_29 = j2534_spec::tx_flags::CAN_29BIT_ID | j2534_spec::tx_flags::ISO15765_ADDR_TYPE;
        b.start_msg_filter(
            can_ch,
            j2534_spec::filter::PASS_FILTER,
            &[0x1F, 0xFF, 0xFF, 0xFF],
            &[0x18, 0xDA, 0xF1, 0x10],
            &[],
            flags_29,
        )
        .unwrap();
        b.stop_channel(can_ch).unwrap();

        let k_ch = b.start_channel(j2534_spec::protocol::ISO9141, 0, 10_400).unwrap();
        // Simulate Autel 0x8002 5-baud reopen enabling host TX checksum mode.
        b.kline_tx_checksum_channels.insert(k_ch.0);
        let req = Msg::new(j2534_spec::protocol::ISO9141, vec![0x68, 0x6A, 0xF1, 0x01, 0x00]);
        b.start_periodic_msg(k_ch, &req, 1500).unwrap();
        b.stop_channel(k_ch).unwrap();

        // Unpadded ISO-TP FLOW_CONTROL_FILTER (tx_flags=0) stays 0 on the wire (audit M-2).
        let iso_ch = b.start_channel(j2534_spec::protocol::ISO15765, 0, 500_000).unwrap();
        b.start_msg_filter(
            iso_ch,
            j2534_spec::filter::FLOW_CONTROL_FILTER,
            &[0xFF; 4],
            &[0, 0, 7, 0xE8],
            &[0, 0, 7, 0xE0],
            0,
        )
        .unwrap();
        b.stop_channel(iso_ch).unwrap();

        let frames = rec.frames();
        let flt = frames
            .iter()
            .find(|f| f.channel_id == can_ch.0 && f.opcode == cmd::START_MSG_FILTER)
            .unwrap();
        let (mask_msg, _) = decode_wire_msg(&flt.payload[4..]).unwrap();
        assert_eq!(mask_msg.tx_flags, flags_29);

        let iso_flt = frames
            .iter()
            .find(|f| f.channel_id == iso_ch.0 && f.opcode == cmd::START_MSG_FILTER)
            .unwrap();
        let (iso_mask_msg, _) = decode_wire_msg(&iso_flt.payload[4..]).unwrap();
        assert_eq!(iso_mask_msg.tx_flags, 0);

        let per = frames
            .iter()
            .find(|f| f.channel_id == k_ch.0 && f.opcode == cmd::START_PERIODIC_MSG)
            .unwrap();
        let (per_msg, _) = decode_wire_msg(&per.payload[4..]).unwrap();
        let expected_cs = kline_checksum(&[0x68, 0x6A, 0xF1, 0x01, 0x00]);
        assert_eq!(per_msg.data, vec![0x68, 0x6A, 0xF1, 0x01, 0x00, expected_cs]);
        assert_eq!(per_msg.extra_data_index, 6);
    }
}
