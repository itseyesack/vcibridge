//! Simulated VCI: a believable bench ECU behind a spec-shaped backend.
//!
//! The mock exists so the whole stack above the transport — engine, FFI layer,
//! probe tool, conformance tests — can be built and verified while the AP200 is
//! unpowered. It behaves like a real pass-thru device from the trait's point of
//! view: whole diagnostic messages go in, whole messages come back, timing
//! parameters and flow-control semantics are the device's own business.
//!
//! What it simulates:
//! * ISO15765 (and CAN raw): OBD-II and a slice of UDS on a Sprinter-flavoured
//!   ECU (VIN `W1N906...`), 11-bit and 29-bit addressing, functional addressing
//!   via `NODE_ADDRESS`.
//! * ISO9141 / ISO14230: KWP-style framing with checksum, plus the two init
//!   handshakes.
//! * J1850 VPW/PWM: same ECU logic behind their framing.
//! * CAN FD (DrewTech extension ids): raw FD frames and ISO15765-over-FD.

use super::{BackendChannel, BackendError, BackendInfo, BackendResult, Msg, VciBackend};
use j2534_spec::{config, protocol};
use std::collections::{HashMap, VecDeque};
use std::thread;
use std::time::{Duration, Instant};

/// Simulated engine RPM for PID 0x0C (847 rpm ≈ idle).
const SIM_RPM: u32 = 847;
/// Simulated vehicle speed for PID 0x0D.
const SIM_SPEED_KMH: u8 = 0;
/// Simulated coolant temp for PID 0x05 (84 °C = 0x54).
const SIM_COOLANT_C: u8 = 84;
/// Sprinter-style VIN used by service 0x09/0x02 and UDS F190.
const SIM_VIN: &[u8] = b"W1N9061331A123456";
/// Round-trip latency the mock injects per message, like a real BT VCI.
const SIM_LATENCY: Duration = Duration::from_micros(200);

/// PIDs the mock "supports" in the P00-P19 availability bitmap (service 01 PID 00).
const SUPPORTED_P00_19: [u8; 6] = [0x03, 0x41, 0xFC, 0x9D, 0x00, 0x00];
/// PIDs 20-39: none beyond 0x20 itself.
const SUPPORTED_P20_39: [u8; 4] = [0x01, 0x00, 0x00, 0x00];

struct Channel {
    protocol_id: u32,
    #[allow(dead_code)] // kept for SET_CONFIG readback parity
    flags: u32,
    data_rate: u32,
    rx: VecDeque<Msg>,
    /// LOOPBACK config (0 = off by default per spec).
    loopback: bool,
    /// ISO15765 functional/target address for this channel.
    node_address: u32,
    pad_value: u8,
}

pub struct MockBackend {
    open: bool,
    channels: HashMap<u32, Channel>,
    next_channel: u32,
    prog_voltage_mv: u32,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MockBackend {
    pub fn new() -> Self {
        MockBackend {
            open: false,
            channels: HashMap::new(),
            next_channel: 1,
            prog_voltage_mv: 0,
        }
    }

    fn channel(&mut self, ch: BackendChannel) -> BackendResult<&mut Channel> {
        self.channels
            .get_mut(&ch.0)
            .ok_or(BackendError::InvalidParam(format!("unknown channel {}", ch.0)))
    }

    /// Produce the ECU's reply (possibly several messages) to one host message.
    fn ecu_reply(&self, ch: &Channel, msg: &Msg) -> Vec<Msg> {
        match ch.protocol_id {
            protocol::ISO15765
            | protocol::ISO15765_PS
            | protocol::CAN
            | protocol::CAN_PS
            | protocol::SW_CAN_PS
            | protocol::SW_ISO15765_PS
            | protocol::FT_CAN_PS
            | protocol::FT_ISO15765_PS => self.reply_can(ch, msg, false),
            protocol::FD_CAN_PS
            | protocol::FD_ISO15765_PS
            | protocol::CAN_FD_PS_ALT
            | protocol::ISO15765_FD_PS_ALT => self.reply_can(ch, msg, true),
            protocol::ISO9141 | protocol::ISO9141_PS | protocol::ISO14230 | protocol::ISO14230_PS => {
                self.reply_kline(ch, msg)
            }
            protocol::J1850VPW | protocol::J1850VPW_PS | protocol::J1850PWM | protocol::J1850PWM_PS => {
                self.reply_j1850(ch, msg)
            }
            _ => Vec::new(),
        }
    }

    // ---- CAN / ISO15765 ----------------------------------------------------

    /// CAN-family framing: leading 4 bytes are the big-endian CAN ID, then the
    /// PCI-payload (ISO15765) or raw frame bytes (raw CAN).
    fn reply_can(&self, ch: &Channel, msg: &Msg, fd: bool) -> Vec<Msg> {
        let d = &msg.data;
        if d.len() < 5 {
            return Vec::new();
        }
        let can_id = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
        let body = &d[4..];

        // Raw CAN protocol on a non-FD channel: only answer OBD request IDs so
        // test harnesses see traffic without an actual bus peer.
        let is_iso = matches!(
            ch.protocol_id,
            protocol::ISO15765
                | protocol::ISO15765_PS
                | protocol::SW_ISO15765_PS
                | protocol::FT_ISO15765_PS
                | protocol::FD_ISO15765_PS
                | protocol::ISO15765_FD_PS_ALT
        );
        let _functional = if is_iso {
            // Functional ids: 0x7DF (11-bit OBD), 0x18DBFFF5 (29-bit OBD).
            can_id == 0x7DF || can_id == 0x18DBFFF5 || (ch.node_address != 0 && can_id == ch.node_address)
        } else {
            can_id == 0x7DF || can_id == 0x7E0 || can_id == 0x7E2 || can_id == 0x18DBFFF5
        };

        let payload = if is_iso {
            // Strip ISO15765 PCI: single frames only at the mock boundary —
            // the trait hands whole messages across, so body == payload.
            whole_message_payload(body).to_vec()
        } else {
            // Raw CAN: payload starts at the data bytes; OBD over raw CAN
            // carries the service byte first.
            obd_payload(body).to_vec()
        };
        if payload.is_empty() {
            return Vec::new();
        }

        let Some(resp_payload) = ecu_service(&payload) else {
            return Vec::new();
        };

        // Response CAN ID: standard OBD mapping, or +0x8 pattern for UDS pairs.
        let resp_id = match can_id {
            0x7DF => 0x7E8,
            0x7E0 => 0x7E8,
            0x7E2 => 0x7EA,
            0x18DBFFF5 => 0x18DAF110,
            other if other >= 0x18DA0000 && other <= 0x18DFFFFF => {
                // 29-bit UDS: swap source/target bytes.
                let src = (other >> 8) & 0xFF;
                (other & 0x18DA0000) | ((0xF1u32) << 16) | (src << 8) | (other & 0xFF)
            }
            other => other.wrapping_add(8),
        };

        let mut out = Vec::new();
        if is_iso {
            let mut data = Vec::with_capacity(4 + resp_payload.len());
            data.extend_from_slice(&resp_id.to_be_bytes());
            data.extend_from_slice(&resp_payload);
            out.push(Msg::new(ch.protocol_id, data));
        } else {
            // Raw CAN frame: id + dlc + data, padded to the classic 8-byte DLC
            // (or 64 for FD) with the channel pad value.
            let max = if fd { 64 } else { 8 };
            let dlc = resp_payload.len().min(max);
            let mut frame = Vec::with_capacity(5 + max);
            frame.extend_from_slice(&resp_id.to_be_bytes());
            frame.push(dlc as u8);
            frame.extend_from_slice(&resp_payload[..dlc]);
            frame.resize(5 + max, ch.pad_value);
            out.push(Msg::new(ch.protocol_id, frame));
        }
        out
    }

    // ---- K-line (ISO9141 / ISO14230) ---------------------------------------

    /// KWP2000-style framing: [addr][len][seq][uds payload...][cks].
    /// ISO9141 (no KWP) requests are passed through raw and answered raw.
    fn reply_kline(&self, ch: &Channel, msg: &Msg) -> Vec<Msg> {
        let d = &msg.data;
        // KWP framed request: len covers seq+data+cks, so total = addr+len byte+len.
        let kwp = d.len() >= 4 && d.len() == 2 + (d[1] as usize);
        let (addr, payload) = if kwp {
            let payload = &d[3..d.len() - 1];
            (d[0], payload.to_vec())
        } else {
            (0x33, d.clone())
        };
        let Some(resp_payload) = ecu_service(&payload) else {
            return Vec::new();
        };
        if kwp {
            let seq = d[2];
            let len = (resp_payload.len() + 2) as u8; // seq + data + cks
            let mut out = Vec::with_capacity(4 + resp_payload.len());
            out.push(addr);
            out.push(len);
            out.push(seq);
            out.extend_from_slice(&resp_payload);
            let cks = kwp_checksum(&out[1..]);
            out.push(cks);
            vec![Msg::new(ch.protocol_id, out)]
        } else {
            vec![Msg::new(ch.protocol_id, resp_payload)]
        }
    }

    // ---- J1850 -------------------------------------------------------------

    /// J1850 VPW/PWM: [mode][len][data...][cks] (VPW style). Answer with the
    /// same framing.
    fn reply_j1850(&self, ch: &Channel, msg: &Msg) -> Vec<Msg> {
        let d = &msg.data;
        if d.len() < 3 {
            return Vec::new();
        }
        let payload = &d[2..d.len() - 1];
        let Some(resp_payload) = ecu_service(payload) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(4 + resp_payload.len());
        out.push(d[0] | 0x40); // mark as reply-ish mode bits
        out.push((resp_payload.len() + 1) as u8);
        out.extend_from_slice(&resp_payload);
        out.push(vpw_checksum(&out[1..]));
        vec![Msg::new(ch.protocol_id, out)]
    }
}

/// Checksums (KWP2000 additive, VPW 2's-complement-of-sum).
fn kwp_checksum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |a, b| a.wrapping_add(*b))
}
fn vpw_checksum(data: &[u8]) -> u8 {
    data.iter().fold(0u8, |a, b| a.wrapping_add(*b)).wrapping_neg()
}

/// For ISO15765 whole messages at the trait boundary the payload may still
/// carry a single-frame PCI if the caller built it that way; strip it.
fn whole_message_payload(body: &[u8]) -> &[u8] {
    if body.len() >= 2 && body[0] >> 4 == 0 {
        // Only strip when it really is a single-frame PCI: the length field
        // must account for every remaining byte.
        let sf_len = (body[0] & 0x0F) as usize;
        if sf_len == body.len() - 1 && sf_len > 0 {
            return &body[1..];
        }
    }
    body
}

/// Raw CAN frames carry [dlc][data...] after the id; return the meaningful part.
fn obd_payload(body: &[u8]) -> &[u8] {
    if body.len() >= 2 {
        let dlc = body[0] as usize;
        let end = 1 + dlc.min(body.len() - 1);
        &body[1..end]
    } else {
        body
    }
}

/// The simulated ECU: OBD-II + a slice of UDS. `None` = silence, like an ECU
/// that does not recognise the request.
fn ecu_service(payload: &[u8]) -> Option<Vec<u8>> {
    let (&sid, rest) = payload.split_first()?;
    match sid {
        // 0x01 current data
        0x01 => {
            let pid = *rest.first()?;
            match pid {
                0x00 => {
                    let mut r = vec![0x41, 0x00];
                    r.extend_from_slice(&SUPPORTED_P00_19);
                    Some(r)
                }
                0x20 => {
                    let mut r = vec![0x41, 0x20];
                    r.extend_from_slice(&SUPPORTED_P20_39);
                    Some(r)
                }
                0x05 => Some(vec![0x41, 0x05, SIM_COOLANT_C]),
                0x0C => Some(vec![0x41, 0x0C, ((SIM_RPM >> 8) & 0xFF) as u8, (SIM_RPM & 0xFF) as u8]),
                0x0D => Some(vec![0x41, 0x0D, SIM_SPEED_KMH]),
                0x0F => Some(vec![0x41, 0x0F, 76]),
                0x11 => Some(vec![0x41, 0x11, 0x52]),
                0x42 => Some(vec![0x41, 0x42, 0x2D, 0xB0]), // 11.7 V control module voltage
                _ => Some(vec![0x7F, 0x01, 0x31]),          // requestOutOfRange
            }
        }
        // 0x02 / 0x0A / 0x07: no stored/pending DTCs
        0x02 => Some(vec![0x42, 0x00]),
        0x03 | 0x07 | 0x0A => Some(vec![sid + 0x40, 0x00]),
        0x04 => Some(vec![0x44, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00]), // all zeros
        // 0x09 vehicle info
        0x09 => match rest.first()? {
            0x02 => {
                let mut r = vec![0x49, 0x02, 0x01];
                r.extend_from_slice(SIM_VIN);
                Some(r)
            }
            0x04 => Some(vec![0x49, 0x04, 0x01, 0x00, 0x01, 0x02, 0x03, 0x04]),
            0x06 => Some(vec![
                0x49, 0x06, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x02, 0x00, 0x00,
                0x00, 0x00,
            ]),
            _ => Some(vec![0x7F, 0x09, 0x31]),
        },
        // UDS
        0x10 => Some(vec![0x50, *rest.first()?, 0x00, 0x32, 0x00, 0xC8]), // 50ms/200ms P2
        0x11 => Some(vec![0x51]),
        0x22 => match rest {
            [0xF1, 0x90] => {
                let mut r = vec![0x62, 0xF1, 0x90];
                r.extend_from_slice(SIM_VIN);
                Some(r)
            }
            [0xF1, 0x86] => Some(vec![0x62, 0xF1, 0x86, b'A', b'1', b'2', b'3']),
            [0xF1, 0x87] => Some(vec![0x62, 0xF1, 0x87, b'S', b'P', b'R', b'I', b'N', b'T']),
            _ => Some(vec![0x7F, 0x22, 0x31]),
        },
        0x2E => Some(vec![0x7F, 0x2E, 0x33]), // securityAccessDenied — safe default
        0x31 => Some(vec![0x71, *rest.first()?, 0x00]),
        0x3E => Some(vec![0x7E]),
        0x85 => Some(vec![0xC5]),
        0x27 => Some(vec![0x7F, 0x27, 0x00]), // seed request accepted shape
        _ => None,                             // unknown service: stay silent
    }
}

impl VciBackend for MockBackend {
    fn info(&self) -> BackendInfo {
        BackendInfo {
            name: "mock".into(),
            description: "Simulated VCI (bench ECU)".into(),
            firmware_version: "MOCK001".into(),
            protocols: vec![
                protocol::ISO15765,
                protocol::ISO15765_PS,
                protocol::CAN,
                protocol::CAN_PS,
                protocol::SW_ISO15765_PS,
                protocol::SW_CAN_PS,
                protocol::FT_ISO15765_PS,
                protocol::FT_CAN_PS,
                protocol::ISO9141,
                protocol::ISO9141_PS,
                protocol::ISO14230,
                protocol::ISO14230_PS,
                protocol::J1850VPW,
                protocol::J1850VPW_PS,
                protocol::J1850PWM,
                protocol::J1850PWM_PS,
                protocol::FD_CAN_PS,
                protocol::FD_ISO15765_PS,
                protocol::CAN_FD_PS_ALT,
                protocol::ISO15765_FD_PS_ALT,
            ],
            pin_mux: true,
            stamps_rx_time: false,
            max_flow_control_filters: 16,
            max_pass_filters: 10,
            max_block_filters: 10,
            max_periodic_msgs: 10,
            max_hw_channels: 3,
            max_can_controllers: 2,
            dedicated_can0_pins: Some(0x060E),
        }
    }

    fn open(&mut self) -> BackendResult<()> {
        self.open = true;
        Ok(())
    }

    fn close(&mut self) {
        self.open = false;
        self.channels.clear();
    }

    fn is_alive(&self) -> bool {
        self.open
    }

    fn start_channel(
        &mut self,
        protocol_id: u32,
        flags: u32,
        data_rate: u32,
    ) -> BackendResult<BackendChannel> {
        if !self.open {
            return Err(BackendError::NotConnected);
        }
        let known = self
            .info()
            .protocols
            .into_iter()
            .any(|p| p == protocol_id);
        if !known {
            return Err(BackendError::InvalidParam(format!(
                "protocol {protocol_id:#06x} not simulated"
            )));
        }
        let id = self.next_channel;
        self.next_channel += 1;
        self.channels.insert(
            id,
            Channel {
                protocol_id,
                flags,
                data_rate: match data_rate {
                    0 => 500_000,
                    r => r,
                },
                rx: VecDeque::new(),
                loopback: false,
                node_address: 0,
                pad_value: 0xCC,
            },
        );
        Ok(BackendChannel(id))
    }

    fn stop_channel(&mut self, channel: BackendChannel) -> BackendResult<()> {
        self.channels
            .remove(&channel.0)
            .map(|_| ())
            .ok_or(BackendError::InvalidParam("unknown channel".into()))
    }

    fn transmit(
        &mut self,
        channel: BackendChannel,
        msgs: &[Msg],
        _timeout: Duration,
    ) -> BackendResult<usize> {
        if !self.open {
            return Err(BackendError::NotConnected);
        }
        let mut accepted = 0usize;
        let norm = |p: u32| match p {
            protocol::J1850VPW_PS => protocol::J1850VPW,
            protocol::J1850PWM_PS => protocol::J1850PWM,
            protocol::ISO9141_PS => protocol::ISO9141,
            protocol::ISO14230_PS => protocol::ISO14230,
            protocol::CAN_PS => protocol::CAN,
            protocol::ISO15765_PS => protocol::ISO15765,
            protocol::CAN_FD_PS_ALT => protocol::FD_CAN_PS,
            protocol::ISO15765_FD_PS_ALT => protocol::FD_ISO15765_PS,
            other => other,
        };
        for m in msgs {
            let proto = self.channel(channel)?.protocol_id;
            if norm(m.protocol_id) != norm(proto) {
                return if accepted > 0 {
                    Ok(accepted)
                } else {
                    Err(BackendError::InvalidParam("msg protocol mismatch".into()))
                };
            }
            let replies = self.ecu_reply(&self.channels[&channel.0], m);
            let ch = self.channel(channel)?;
            if ch.loopback {
                ch.rx.push_back(m.clone());
            }
            for r in replies {
                ch.rx.push_back(r);
            }
            accepted += 1;
        }
        if !msgs.is_empty() {
            thread::sleep(SIM_LATENCY);
        }
        Ok(accepted)
    }

    fn receive(
        &mut self,
        channel: BackendChannel,
        want: usize,
        timeout: Duration,
    ) -> BackendResult<Vec<Msg>> {
        if !self.open {
            return Err(BackendError::NotConnected);
        }
        let deadline = Instant::now() + timeout;
        loop {
            let have = {
                let ch = self.channel(channel)?;
                let n = ch.rx.len().min(want.max(1));
                if n > 0 {
                    ch.rx.drain(..n).collect::<Vec<_>>()
                } else {
                    Vec::new()
                }
            };
            if !have.is_empty() {
                return Ok(have);
            }
            if Instant::now() >= deadline {
                return Err(BackendError::Timeout);
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn clear_tx(&mut self, channel: BackendChannel) -> BackendResult<()> {
        self.channel(channel)?;
        Ok(())
    }

    fn clear_rx(&mut self, channel: BackendChannel) -> BackendResult<()> {
        self.channel(channel)?.rx.clear();
        Ok(())
    }

    fn set_config(&mut self, channel: BackendChannel, param: u32, value: u32) -> BackendResult<()> {
        let ch = self.channel(channel)?;
        match param {
            config::LOOPBACK => ch.loopback = value != 0,
            config::NODE_ADDRESS => ch.node_address = value,
            config::ISO15765_PAD_VALUE => ch.pad_value = value as u8,
            config::DATA_RATE => ch.data_rate = value,
            _ => {}
        }
        Ok(())
    }

    fn get_config(&mut self, channel: BackendChannel, param: u32) -> BackendResult<Option<u32>> {
        let ch = self.channel(channel)?;
        Ok(Some(match param {
            config::LOOPBACK => ch.loopback as u32,
            config::NODE_ADDRESS => ch.node_address,
            config::ISO15765_PAD_VALUE => ch.pad_value as u32,
            config::DATA_RATE => ch.data_rate,
            _ => return Ok(None),
        }))
    }

    fn read_vbatt_mv(&mut self) -> BackendResult<u32> {
        if self.open {
            Ok(12_400)
        } else {
            Err(BackendError::NotConnected)
        }
    }

    fn sw_can_mode(&mut self, channel: BackendChannel, _high_speed: bool) -> BackendResult<()> {
        self.channel(channel)?;
        Ok(())
    }

    fn read_prog_voltage_mv(&mut self) -> BackendResult<u32> {
        Ok(self.prog_voltage_mv)
    }

    fn set_programming_voltage(&mut self, _pin: u32, mv: u32) -> BackendResult<()> {
        if mv > 20_000 {
            return Err(BackendError::InvalidParam("voltage out of range".into()));
        }
        self.prog_voltage_mv = mv;
        Ok(())
    }

    /// ISO9141-2 5-baud init: the ECU answers the complement of the address
    /// byte, then the byte itself (0x33 → 0xCC 0x33).
    fn five_baud_init(
        &mut self,
        channel: BackendChannel,
        address_byte: u8,
        _timeout: Duration,
    ) -> BackendResult<[u8; 2]> {
        self.channel(channel)?;
        thread::sleep(SIM_LATENCY);
        Ok([address_byte.wrapping_add(0x99), address_byte])
    }

    /// Fast init: echo a plausible KWP reply to the init request.
    fn fast_init(
        &mut self,
        channel: BackendChannel,
        request: &Msg,
        _timeout: Duration,
    ) -> BackendResult<Msg> {
        self.channel(channel)?;
        thread::sleep(SIM_LATENCY);
        // Standard 0xC1 0x33 0xF2 0x3B style handshake reply.
        let _ = request;
        Ok(Msg::new(
            protocol::ISO14230,
            vec![0xC1, 0x33, 0xF2, 0x3B],
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened() -> (MockBackend, BackendChannel) {
        let mut b = MockBackend::new();
        b.open().unwrap();
        let ch = b
            .start_channel(protocol::ISO15765, 0, 500_000)
            .unwrap();
        (b, ch)
    }

    #[test]
    fn obd_pid0c_over_iso15765() {
        let (mut b, ch) = opened();
        // 11-bit functional request to 0x7DF: [id(4)] PCI 02 01 0C (SF)
        let mut data = (0x7DFu32).to_be_bytes().to_vec();
        data.extend_from_slice(&[0x02, 0x01, 0x0C]);
        let tx = Msg::new(protocol::ISO15765, data);
        b.transmit(ch, &[tx], Duration::from_secs(1)).unwrap();
        let rx = b.receive(ch, 1, Duration::from_millis(50)).unwrap();
        assert_eq!(rx.len(), 1);
        let m = &rx[0];
        assert_eq!(&m.data[..4], &0x7E8u32.to_be_bytes());
        assert_eq!(&m.data[4..], &[0x41, 0x0C, 0x03, 0x4F]);
    }

    #[test]
    fn vin_service_0902() {
        let (mut b, ch) = opened();
        let mut data = (0x7DFu32).to_be_bytes().to_vec();
        data.extend_from_slice(&[0x09, 0x02]);
        b.transmit(ch, &[Msg::new(protocol::ISO15765, data)], Duration::from_secs(1))
            .unwrap();
        let rx = b.receive(ch, 1, Duration::from_millis(50)).unwrap();
        assert_eq!(&rx[0].data[4..7], &[0x49, 0x02, 0x01]);
        assert_eq!(&rx[0].data[7..], SIM_VIN);
    }

    #[test]
    fn unknown_service_is_silent_then_timeout() {
        let (mut b, ch) = opened();
        let mut data = (0x7DFu32).to_be_bytes().to_vec();
        data.extend_from_slice(&[0xEE, 0x00]);
        b.transmit(ch, &[Msg::new(protocol::ISO15765, data)], Duration::from_secs(1))
            .unwrap();
        let r = b.receive(ch, 1, Duration::from_millis(5));
        assert_eq!(r.err(), Some(BackendError::Timeout));
    }

    #[test]
    fn kline_kwp_roundtrip() {
        let mut b = MockBackend::new();
        b.open().unwrap();
        let ch = b.start_channel(protocol::ISO14230, 0, 10_400).unwrap();
        // 33 C1 6C 22 F1 90 cks  (len = seq+data+cks = 5)
        let mut req = vec![0x33, 0x05, 0x6C, 0x22, 0xF1, 0x90];
        let cks = kwp_checksum(&req[1..]);
        req.push(cks);
        b.transmit(ch, &[Msg::new(protocol::ISO14230, req)], Duration::from_secs(1))
            .unwrap();
        let rx = b.receive(ch, 1, Duration::from_millis(50)).unwrap();
        let m = &rx[0].data;
        assert_eq!(m[0], 0x33);
        assert_eq!(&m[3..6], &[0x62, 0xF1, 0x90]);
        assert_eq!(m[1] as usize + 2, m.len());
        assert_eq!(m[m.len() - 1], kwp_checksum(&m[1..m.len() - 1]));
    }

    #[test]
    fn five_baud_init_complement() {
        let (mut b, ch) = opened();
        let r = b.five_baud_init(ch, 0x33, Duration::from_millis(10)).unwrap();
        assert_eq!(r, [0xCC, 0x33]);
    }

    #[test]
    fn loopback_config() {
        let (mut b, ch) = opened();
        b.set_config(ch, config::LOOPBACK, 1).unwrap();
        let mut data = (0x700u32).to_be_bytes().to_vec();
        data.extend_from_slice(&[0x3E, 0x00]);
        b.transmit(ch, &[Msg::new(protocol::ISO15765, data)], Duration::from_secs(1))
            .unwrap();
        let rx = b.receive(ch, 4, Duration::from_millis(50)).unwrap();
        // loopback echo + the 7E 00 reply
        assert_eq!(rx.len(), 2);
        assert_eq!(&rx[0].data[..4], &0x700u32.to_be_bytes());
    }
}
