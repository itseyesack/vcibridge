//! Topdon TopScan ("ArtiDiag VCI") backend.
//!
//! The TopScan speaks the **same J2534-RPC wire protocol as the Autel AP200**:
//! the outer framing, CRC32-C trailer, RPC opcodes, RX pump, filters and
//! ioctls are all shared. This module is therefore a thin wrapper around
//! [`crate::backend::j2534_rpc::J2534RpcBackend`] parameterised with
//! [`TOPSCAN_PROFILE`]. The proven profile differences and how they were
//! tested are in `project/vci/topscan.md` (FINDINGS F-001, F-033, F-037).
//!
//! # Transport
//!
//! The adapter is a Bluetooth SPP device. On macOS the backend opens native
//! RFCOMM channel 1 (the `/dev/cu.JV11...` tty is a phantom). See the
//! transport section below for the resolution order.
//!
//! # Firmware safety — READ THIS BEFORE ADDING CODE
//!
//! Opcodes `0x10002` (`FirmwareDownload`), `0x10003`
//! (`FirmwareSetBootMode`) and `0x10004` (`FirmwareCheckSum`) are the
//! adapter's firmware-update commands, confirmed from `libstdcomm.so`
//! (`CPassthruDevice::Firmware*`). A reference capture turned out to be a
//! firmware update (V1.62 → bootloader V1.32 → V1.63), **not** a diagnostic
//! session, and sending those commands already bricked this adapter into its
//! bootloader once. This backend never sends them, and nothing here should:
//! if a device is stuck in the bootloader, `open()` detects it (ReadVersion
//! status 1) and points at `docs/TOPSCAN_FIRMWARE_RESTORE.md`.

// ---------------------------------------------------------------------------
// Transport
// ---------------------------------------------------------------------------
//
// The adapter is a Bluetooth SPP (RFCOMM) device.
//
// Resolution order for `TopscanBackend::default()`:
// 1. `VCIBRIDGE_TOPSCAN_PORT`, used verbatim: `rfcomm://[mac]`,
//    `host:port`/`tcp://host:port` (a J2534-RPC server such as
//    `vcibridge-manager`), or a serial device path (e.g. `COM7`).
//    `VCIBRIDGE_TOPSCAN_MAC` overrides only the RFCOMM device address.
// 2. macOS: the native IOBluetooth RFCOMM transport
//    (`src/backend/j2534_rpc/rfcomm.rs`), device discovered from the paired
//    list by name hints, MAC via `VCIBRIDGE_TOPSCAN_MAC` if set.
// 3. An auto-discovered SPP serial port whose name matches the adapter.
// 4. Native RFCOMM discovery at `open()` time (fails cleanly if the adapter
//    isn't paired; non-macOS: not supported yet, see ISSUES/TASKS T-020).
//
// Only one RFCOMM client may hold the adapter at a time — if the Topdon
// phone app is connected, disconnect it first.

use super::j2534_rpc::{J2534RpcBackend, TOPSCAN_PROFILE};
use super::{BackendInfo, BackendResult, VciBackend};

/// Transport override from `VCIBRIDGE_TOPSCAN_PORT` (a bare `host:port`,
/// `tcp://host:port`, or a serial device path), if set.
pub fn transport_override() -> Option<String> {
    std::env::var("VCIBRIDGE_TOPSCAN_PORT")
        .ok()
        .map(|v| v.trim().trim_start_matches("tcp://").to_string())
        .filter(|v| !v.is_empty())
}

/// Substrings identifying the TopScan's macOS SPP serial port. The device
/// advertises as `JV11<serial>`; other firmwares surface as `TopScan`.
const PORT_HINTS: [&str; 3] = ["jv11", "topscan", "artidiag"];

/// Auto-discover the paired adapter's SPP serial port, if present.
pub fn serial_port() -> Option<std::path::PathBuf> {
    serial2::SerialPort::available_ports()
        .ok()
        .and_then(|ports| {
            ports.into_iter().find(|p| {
                let n = p.to_string_lossy().to_lowercase();
                n.starts_with("/dev/cu.") && PORT_HINTS.iter().any(|h| n.contains(h))
            })
        })
}

/// TopScan backend: the shared J2534-RPC backend with the TopScan device
/// profile and the best available transport (native RFCOMM, serial, or TCP).
pub struct TopscanBackend(J2534RpcBackend);

impl Default for TopscanBackend {
    fn default() -> Self {
        Self::with_profile(TOPSCAN_PROFILE)
    }
}

impl TopscanBackend {
    /// The TopScan transport selection with a caller-supplied profile. Used by
    /// `vcibridge-probe run --topscan --ab ...` to A/B one profile row at a
    /// time against the AP200 value (T-012); everything else is identical.
    pub fn with_profile(profile: super::j2534_rpc::DeviceProfile) -> Self {
        let backend = J2534RpcBackend::with_profile(profile);
        match transport_override() {
            Some(addr) if addr.starts_with("rfcomm://") => {
                TopscanBackend(backend.with_transport_override(addr))
            }
            Some(addr) if addr.contains(":") && !addr.starts_with('/') => {
                TopscanBackend(backend.with_tcp_transport(addr))
            }
            Some(path) => TopscanBackend(backend.with_serial_transport(path)),
            None => {
                // macOS: the native IOBluetooth RFCOMM transport is the only
                // one that carries bytes (the SPP tty is a phantom). The tty
                // doesn't need to be opened first: the full vehicle suite
                // passes without it (FINDINGS F-042).
                #[cfg(target_os = "macos")]
                {
                    let hints = TOPSCAN_PROFILE.bt_hints;
                    if let Some(mac) =
                        super::j2534_rpc::rfcomm::discover(hints).or_else(|| mac_from_env())
                    {
                        return TopscanBackend(
                            backend.with_rfcomm_transport(Some(mac.as_str()), None),
                        );
                    }
                }
                match serial_port() {
                    Some(path) => TopscanBackend(backend.with_serial_transport(path)),
                    None => TopscanBackend(backend.with_transport_override("rfcomm://")),
                }
            }
        }
    }
}

/// Optional MAC override for the native RFCOMM transport.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_from_env() -> Option<String> {
    std::env::var("VCIBRIDGE_TOPSCAN_MAC")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

impl VciBackend for TopscanBackend {
    fn info(&self) -> BackendInfo {
        self.0.info()
    }
    fn open(&mut self) -> BackendResult<()> {
        self.0.open()
    }
    fn close(&mut self) {
        self.0.close()
    }
    fn is_alive(&self) -> bool {
        self.0.is_alive()
    }
    fn start_channel(
        &mut self,
        protocol_id: u32,
        flags: u32,
        data_rate: u32,
    ) -> BackendResult<super::BackendChannel> {
        self.0.start_channel(protocol_id, flags, data_rate)
    }
    fn stop_channel(&mut self, channel: super::BackendChannel) -> BackendResult<()> {
        self.0.stop_channel(channel)
    }
    fn transmit(
        &mut self,
        channel: super::BackendChannel,
        msgs: &[super::Msg],
        timeout: std::time::Duration,
    ) -> BackendResult<usize> {
        self.0.transmit(channel, msgs, timeout)
    }
    fn receive(
        &mut self,
        channel: super::BackendChannel,
        want: usize,
        timeout: std::time::Duration,
    ) -> BackendResult<Vec<super::Msg>> {
        self.0.receive(channel, want, timeout)
    }
    fn clear_tx(&mut self, channel: super::BackendChannel) -> BackendResult<()> {
        self.0.clear_tx(channel)
    }
    fn clear_rx(&mut self, channel: super::BackendChannel) -> BackendResult<()> {
        self.0.clear_rx(channel)
    }
    fn set_config(&mut self, channel: super::BackendChannel, param: u32, value: u32) -> BackendResult<()> {
        self.0.set_config(channel, param, value)
    }
    fn get_config(&mut self, channel: super::BackendChannel, param: u32) -> BackendResult<Option<u32>> {
        self.0.get_config(channel, param)
    }
    fn sw_can_mode(&mut self, channel: super::BackendChannel, high_speed: bool) -> BackendResult<()> {
        self.0.sw_can_mode(channel, high_speed)
    }
    fn read_vbatt_mv(&mut self) -> BackendResult<u32> {
        self.0.read_vbatt_mv()
    }
    fn five_baud_init(
        &mut self,
        channel: super::BackendChannel,
        address_byte: u8,
        timeout: std::time::Duration,
    ) -> BackendResult<[u8; 2]> {
        self.0.five_baud_init(channel, address_byte, timeout)
    }
    fn fast_init(
        &mut self,
        channel: super::BackendChannel,
        request: &super::Msg,
        timeout: std::time::Duration,
    ) -> BackendResult<super::Msg> {
        self.0.fast_init(channel, request, timeout)
    }
    fn start_msg_filter(
        &mut self,
        channel: super::BackendChannel,
        filter_type: u32,
        mask: &[u8],
        pattern: &[u8],
        flow_control: &[u8],
        tx_flags: u32,
    ) -> BackendResult<Option<u32>> {
        self.0
            .start_msg_filter(channel, filter_type, mask, pattern, flow_control, tx_flags)
    }
    fn stop_msg_filter(&mut self, channel: super::BackendChannel, hw_filter_id: u32) -> BackendResult<()> {
        self.0.stop_msg_filter(channel, hw_filter_id)
    }
    fn start_periodic_msg(
        &mut self,
        channel: super::BackendChannel,
        msg: &super::Msg,
        interval_ms: u32,
    ) -> BackendResult<Option<u32>> {
        self.0.start_periodic_msg(channel, msg, interval_ms)
    }
    fn stop_periodic_msg(&mut self, channel: super::BackendChannel, periodic_id: u32) -> BackendResult<()> {
        self.0.stop_periodic_msg(channel, periodic_id)
    }
    fn clear_periodic_msgs(&mut self, channel: super::BackendChannel) -> BackendResult<()> {
        self.0.clear_periodic_msgs(channel)
    }
    fn clear_msg_filters(&mut self, channel: super::BackendChannel) -> BackendResult<()> {
        self.0.clear_msg_filters(channel)
    }
}

#[cfg(test)]
mod tests {
    use super::super::j2534_rpc::{
        decode_wire_msg, encode_wire_msg, TOPSCAN_PROFILE,
    };
    use super::super::Msg;

    #[test]
    fn open_handshake_matches_capture() {
        // Captured TX: "J2534-1:ArtiDiag VCI" NUL-padded to 24 bytes.
        let want = b"J2534-1:ArtiDiag VCI\0\0\0\0";
        assert_eq!(&TOPSCAN_PROFILE.open_handshake[..], &want[..]);
    }

    #[test]
    fn wire_protocol_ids_preserve_plain_and_ps() {
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(6), 6); // ISO15765 (auto-binds CAN0 6/14)
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(3), 3); // ISO9141 (auto-binds Pin 7)
        // Pin-switched *_PS ids pass through unchanged so `SET_CONFIG(J1962_PINS)`
        // binds CAN1 / muxed K-line via the 4x 4051 muxes (FINDINGS F-065).
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x8005), 0x8005); // ISO15765_PS
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x8004), 0x8004); // CAN_PS
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x8002), 0x8002); // ISO9141_PS
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x8003), 0x8003); // ISO14230_PS
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x8008), 0x8008); // SW_CAN_PS
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x800F), 0x800F); // FT_CAN_PS
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x8011), 0x8011); // FD_CAN_PS
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x1000D), 0x8011); // CAN_FD_PS_ALT -> FD_CAN_PS
        assert_eq!((TOPSCAN_PROFILE.wire_proto)(0x1000C), 0x8012); // ISO15765_FD_PS_ALT -> FD_ISO15765_PS
        assert!(TOPSCAN_PROFILE.pin_mux);
        assert!(TOPSCAN_PROFILE.remux_reopens_channel);
    }

    #[test]
    fn post_connect_is_empty() {
        // A/B-tested in the car (FINDINGS F-037): the vendor post-connect
        // params aren't needed, and the TopScan must never get J1962_PINS.
        for proto in [3u32, 4, 5, 6] {
            assert!((TOPSCAN_PROFILE.post_connect)(proto).is_empty(), "proto {proto}");
        }
    }

    #[test]
    fn kline_tx_record_roundtrips_like_capture() {
        // The captured ISO9141 WriteMsgs record: proto=3, dsize=6, extra=6.
        let mut m = Msg::new(3, vec![0x68, 0x6A, 0xF1, 0x01, 0x00, 0xC4]);
        m.extra_data_index = 6;
        let rec = encode_wire_msg(&m);
        assert_eq!(rec.len(), 28 + 8); // align-4 data area for the TX path
        let (back, n) = decode_wire_msg(&rec).unwrap();
        assert_eq!(n, rec.len());
        assert_eq!(back.protocol_id, 3);
        assert_eq!(back.data, m.data);
        assert_eq!(back.extra_data_index, 6);
    }
}
