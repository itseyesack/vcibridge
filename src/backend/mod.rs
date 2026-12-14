//! Pluggable VCI transport layer.
//!
//! The J2534 API layer in [`crate::engine`] is hardware-agnostic: it owns the
//! spec semantics (channel identity, filters, periodic messages, queues, timing
//! parameters, error strings). Everything specific to a piece of hardware lives
//! behind [`VciBackend`].
//!
//! # Where ISO15765-2 segmentation belongs
//!
//! In a real pass-thru device the *device firmware* implements ISO15765-2
//! segmentation, flow control and padding; the driver hands whole diagnostic
//! messages down and gets whole messages back. Segmentation is therefore part of
//! the backend contract, not the engine: a backend that surfaced raw CAN frames
//! would force the transport protocol to be reimplemented in the wrong place, and
//! its timing behaviour would not match a real VCI.

use std::fmt;
use std::time::Duration;

/// Owned counterpart of [`j2534_spec::PASSTHRU_MSG`].
///
/// The FFI struct carries a 4 KiB inline array, which makes it awkward to move
/// and expensive to clone, so the engine converts to this heap-bounded form at
/// the boundary and keeps queues compact.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Msg {
    pub protocol_id: u32,
    pub rx_status: u32,
    pub tx_flags: u32,
    pub timestamp: u32,
    pub extra_data_index: u32,
    pub data: Vec<u8>,
}

impl Msg {
    pub fn new(protocol_id: u32, data: impl Into<Vec<u8>>) -> Self {
        Msg {
            protocol_id,
            rx_status: 0,
            tx_flags: 0,
            timestamp: 0,
            extra_data_index: 0,
            data: data.into(),
        }
    }

    /// Copy out of a caller-owned FFI message, clamping the untrusted length.
    pub fn from_ffi(m: &j2534_spec::PASSTHRU_MSG) -> Self {
        Msg {
            protocol_id: m.ProtocolID,
            rx_status: m.RxStatus,
            tx_flags: m.TxFlags,
            timestamp: m.Timestamp,
            extra_data_index: m.ExtraDataIndex,
            data: m.payload().to_vec(),
        }
    }

    /// Copy into a caller-owned FFI message. Returns `false` (leaving the
    /// destination untouched) if the payload does not fit.
    pub fn write_to_ffi(&self, out: &mut j2534_spec::PASSTHRU_MSG) -> bool {
        if self.data.len() > j2534_spec::J2534_MSG_DATA_MAX {
            return false;
        }
        out.ProtocolID = self.protocol_id;
        out.RxStatus = self.rx_status;
        out.TxFlags = self.tx_flags;
        out.Timestamp = self.timestamp;
        out.DataSize = self.data.len() as u32;
        out.ExtraDataIndex = self.extra_data_index;
        out.Data[..self.data.len()].copy_from_slice(&self.data);
        true
    }
}

/// Why an operation failed, mapped onto J2534 status codes by the engine.
///
/// Backends must not invent their own codes: adding a variant here forces an
/// explicit decision about which `ERR_*` a consumer application will observe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendError {
    /// Transport not usable (unplugged, Bluetooth link dropped).
    NotConnected,
    /// This hardware genuinely cannot do the requested thing.
    NotSupported(&'static str),
    /// The device did not answer in time.
    Timeout,
    /// The device answered with something we could not parse.
    Protocol(String),
    /// A parameter was out of range for this hardware.
    InvalidParam(String),
    /// Anything else; surfaces as `ERR_FAILED`.
    Failed(String),
}

impl BackendError {
    /// The J2534 status code a consumer application should observe.
    pub fn to_status(&self) -> i32 {
        use j2534_spec::status as s;
        match self {
            BackendError::NotConnected => s::ERR_DEVICE_NOT_CONNECTED,
            BackendError::NotSupported(_) => s::ERR_NOT_SUPPORTED,
            BackendError::Timeout => s::ERR_TIMEOUT,
            BackendError::Protocol(_) => s::ERR_FAILED,
            BackendError::Failed(msg) => parse_fw_status(msg).unwrap_or(s::ERR_FAILED),
            BackendError::InvalidParam(_) => s::ERR_INVALID_MSG,
        }
    }
}

fn parse_fw_status(msg: &str) -> Option<i32> {
    let hex = msg.rsplit_once("status 0x")?.1;
    let code = i32::from_str_radix(hex.trim(), 16).ok()?;
    (0x01..=0x20).contains(&code).then_some(code)
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackendError::NotConnected => f.write_str("VCI not connected"),
            BackendError::NotSupported(what) => write!(f, "not supported by this VCI: {what}"),
            BackendError::Timeout => f.write_str("VCI did not respond in time"),
            BackendError::Protocol(m) => write!(f, "VCI protocol error: {m}"),
            BackendError::InvalidParam(m) => write!(f, "invalid parameter: {m}"),
            BackendError::Failed(m) => write!(f, "VCI failure: {m}"),
        }
    }
}

impl std::error::Error for BackendError {}

pub type BackendResult<T> = Result<T, BackendError>;

/// A logical network channel already opened on the device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BackendChannel(pub u32);

/// What a backend can tell us about itself before anyone connects.
#[derive(Clone, Debug)]
pub struct BackendInfo {
    /// Short stable identifier used in logs and by the probe tool.
    pub name: String,
    /// Human-readable device description.
    pub description: String,
    /// Firmware version string, up to 80 chars including NUL (J2534-1 `MAX_VER_LEN`).
    pub firmware_version: String,
    /// Protocols this backend can serve, as `j2534_spec::protocol` ids.
    pub protocols: Vec<u32>,
    /// True if the physical adapter has an electronic J1962 pin multiplexer.
    pub pin_mux: bool,
    /// True if `receive` already fills `Msg::timestamp` from [`rx_timestamp_us`]
    /// at the moment the message arrived. Otherwise the engine stamps it when
    /// the application reads it.
    pub stamps_rx_time: bool,
    /// Per-channel MCU `FLOW_CONTROL_FILTER` table capacity (FINDINGS F-069).
    pub max_flow_control_filters: u32,
    /// Per-channel MCU `PASS_FILTER` table capacity (FINDINGS F-069).
    pub max_pass_filters: u32,
    /// Per-channel MCU `BLOCK_FILTER` table capacity (FINDINGS F-069).
    pub max_block_filters: u32,
    /// Per-channel MCU hardware-offloaded periodic message capacity (FINDINGS F-069).
    /// The engine overflows additional periodics to host scheduling up to J2534's 10.
    pub max_periodic_msgs: u32,
    /// Total simultaneous physical hardware channel slots on the MCU (FINDINGS F-069).
    pub max_hw_channels: u32,
    /// Independent physical CAN controllers (1 = AP200/AP2500 `CAN1`;
    /// 2 = TopScan `CAN0` dedicated `6+14` + `CAN1` muxed pins, FINDINGS F-069).
    pub max_can_controllers: u32,
    /// When `max_can_controllers >= 2`, pin pair hardwired to `CAN0` (TopScan `0x060E`).
    /// Non-matching muxed pin pairs share `CAN1`.
    pub dedicated_can0_pins: Option<u32>,
}

/// Process-wide clock origin for J2534 `Timestamp`s. Set once at first use and
/// never reset by Connect/Disconnect, so timestamps keep increasing across a
/// channel reconnect.
static TS_EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Microseconds since [`TS_EPOCH`], wrapping at 2^32 like a J2534 timestamp.
pub fn rx_timestamp_us() -> u32 {
    TS_EPOCH
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_micros() as u32
}

/// The contract every VCI implementation must satisfy.
///
/// Implementations are driven from a single mutex by the engine, so `&mut self`
/// is available and interior mutability is unnecessary.
pub trait VciBackend: Send {
    fn info(&self) -> BackendInfo;

    /// Bring the transport up. Must be idempotent.
    fn open(&mut self) -> BackendResult<()>;

    /// Tear the transport down, releasing the port or radio. Must be idempotent.
    fn close(&mut self);

    /// Cheap liveness check, used to report `ERR_DEVICE_NOT_CONNECTED` without a
    /// round trip.
    fn is_alive(&self) -> bool;

    /// Reserve a protocol on the device. `data_rate` is the resolved baud rate in
    /// bits/s (0 = protocol default).
    fn start_channel(
        &mut self,
        protocol_id: u32,
        flags: u32,
        data_rate: u32,
    ) -> BackendResult<BackendChannel>;

    fn stop_channel(&mut self, channel: BackendChannel) -> BackendResult<()>;

    /// Push whole diagnostic messages toward the network. Returns how many were
    /// accepted; the engine needs that count even on `Timeout`, because J2534
    /// requires `NumMsgs` to report the partial count on a timed-out write.
    fn transmit(
        &mut self,
        channel: BackendChannel,
        msgs: &[Msg],
        timeout: Duration,
    ) -> BackendResult<usize>;

    /// Pull up to `want` whole messages received since the last call. Must not
    /// block longer than `timeout`.
    fn receive(
        &mut self,
        channel: BackendChannel,
        want: usize,
        timeout: Duration,
    ) -> BackendResult<Vec<Msg>>;

    fn clear_tx(&mut self, channel: BackendChannel) -> BackendResult<()>;
    fn clear_rx(&mut self, channel: BackendChannel) -> BackendResult<()>;

    /// A `SET_CONFIG` parameter the engine does not itself interpret. Backends
    /// needing no hardware action may leave the default.
    fn set_config(&mut self, channel: BackendChannel, param: u32, value: u32) -> BackendResult<()> {
        let _ = (channel, param, value);
        Ok(())
    }

    /// A `GET_CONFIG` parameter the engine does not itself interpret. `Ok(None)`
    /// means "I don't know this parameter", which lets the engine answer
    /// `ERR_INVALID_IOCTL_VALUE`.
    fn get_config(&mut self, channel: BackendChannel, param: u32) -> BackendResult<Option<u32>> {
        let _ = (channel, param);
        Ok(None)
    }

    /// J2534-2 Single-Wire CAN bus-speed mode switch (`SW_CAN_HS = 0x8000` when
    /// `high_speed == true`, `SW_CAN_NS = 0x8001` when `false`).
    fn sw_can_mode(&mut self, channel: BackendChannel, high_speed: bool) -> BackendResult<()> {
        let _ = (channel, high_speed);
        Err(BackendError::NotSupported("SW_CAN mode switch"))
    }

    fn read_vbatt_mv(&mut self) -> BackendResult<u32> {
        Err(BackendError::NotSupported("READ_VBATT"))
    }

    fn read_prog_voltage_mv(&mut self) -> BackendResult<u32> {
        Err(BackendError::NotSupported("READ_PROG_VOLTAGE"))
    }

    fn set_programming_voltage(&mut self, pin: u32, mv: u32) -> BackendResult<()> {
        let _ = (pin, mv);
        Err(BackendError::NotSupported("SetProgrammingVoltage"))
    }

    /// ISO9141-2 / ISO14230 keyword handshake at 5 baud.
    fn five_baud_init(
        &mut self,
        channel: BackendChannel,
        address_byte: u8,
        timeout: Duration,
    ) -> BackendResult<[u8; 2]> {
        let _ = (channel, address_byte, timeout);
        Err(BackendError::NotSupported("FIVE_BAUD_INIT"))
    }

    /// Fast initialisation handshake.
    fn fast_init(
        &mut self,
        channel: BackendChannel,
        request: &Msg,
        timeout: Duration,
    ) -> BackendResult<Msg> {
        let _ = (channel, request, timeout);
        Err(BackendError::NotSupported("FAST_INIT"))
    }

    /// Optional hardware filter installation on the VCI.
    fn start_msg_filter(
        &mut self,
        channel: BackendChannel,
        filter_type: u32,
        mask: &[u8],
        pattern: &[u8],
        flow_control: &[u8],
        tx_flags: u32,
    ) -> BackendResult<Option<u32>> {
        let _ = (channel, filter_type, mask, pattern, flow_control, tx_flags);
        Ok(None)
    }

    /// Optional hardware filter removal on the VCI.
    fn stop_msg_filter(&mut self, channel: BackendChannel, hw_filter_id: u32) -> BackendResult<()> {
        let _ = (channel, hw_filter_id);
        Ok(())
    }

    /// Optional hardware-offloaded periodic message on the VCI (`Ok(Some(hw_id))` if offloaded).
    fn start_periodic_msg(
        &mut self,
        channel: BackendChannel,
        msg: &Msg,
        interval_ms: u32,
    ) -> BackendResult<Option<u32>> {
        let _ = (channel, msg, interval_ms);
        Ok(None)
    }

    /// Optional hardware-offloaded periodic message removal on the VCI.
    fn stop_periodic_msg(&mut self, channel: BackendChannel, hw_periodic_id: u32) -> BackendResult<()> {
        let _ = (channel, hw_periodic_id);
        Ok(())
    }

    fn clear_periodic_msgs(&mut self, channel: BackendChannel) -> BackendResult<()> {
        let _ = channel;
        Ok(())
    }

    fn clear_msg_filters(&mut self, channel: BackendChannel) -> BackendResult<()> {
        let _ = channel;
        Ok(())
    }
}

pub mod common;
pub mod j2534_rpc;
pub mod mock;
pub mod topscan;

pub use j2534_rpc::device_serial;
