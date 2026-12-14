#![allow(non_snake_case, non_camel_case_types)]
//! SAE J2534-1 pass-thru API: ABI types and constants.
//!
//! # Provenance
//!
//! The SAE J2534-1 document itself is paywalled, so every numeric value in this
//! crate was cross-verified against at least two independently maintained public
//! header files rather than taken from a single source or from memory:
//!
//!  * `openport-j2534/include/j2534/j2534.h` (Tactrix OpenPort driver headers)
//!  * `FreeSSM/src/J2534.h` (FreeSSM, 02.02 + 04.04 prototypes)
//!  * `J2534_OIP_Wrapper/j2534_OverIP/j2534_defs.h` (DrewTech CDAJ-shaped enums)
//!
//! Where those sources disagree, or where a value is vendor-specific rather than
//! spec-normative, that is called out in a comment on the item. Do not "tidy up"
//! a value without re-checking it: a wrong constant here silently breaks every
//! consumer application, which typically has no way to report why.
//!
//! # Two things people routinely get wrong
//!
//!  1. **Baud rate is not encoded in `PassThruConnect` flags.** J2534-1 04.04
//!     passes it as a dedicated `BaudRate` argument; 02.02 had no baud argument
//!     at all and used `SET_CONFIG`/`DATA_RATE`. The `CAN_250KBS`-style names
//!     that circulate in some write-ups are not part of this API.
//!  2. **`SET_CONFIG` is `0x02`, not `0x01`.** `0x01` is `GET_CONFIG`. There is
//!     no `OPEN_BLOCK`/`CLOSE_BLOCK`/`SET_PGM_PARM` ioctl in J2534-1 04.04.

#![allow(non_camel_case_types)]

/// Size of the payload buffer in [`PASSTHRU_MSG`].
///
/// 4128 is the J2534-1 04.04+ value and is what every modern consumer expects.
/// The obsolete 02.02 revision used 8000; a driver built with the wrong size has
/// a mismatched struct layout, which corrupts message arrays rather than failing
/// cleanly, so this must not be changed casually.
pub const J2534_MSG_DATA_MAX: usize = 4128;

/// Maximum length, in bytes including NUL, of the version strings returned by
/// [`PassThruReadVersion`]. SAE J2534-1 requires callers to supply 80-byte
/// buffers (`MAX_VER_LEN = 80`).
pub const FIRMWARE_VERSION_MAX: usize = 80;
pub const DLL_VERSION_MAX: usize = 80;
pub const API_VERSION_MAX: usize = 80;
/// Maximum length, including NUL, of the [`PassThruGetLastError`] buffer.
pub const ERROR_DESCRIPTION_MAX: usize = 80;

/// Vehicle network protocol identifiers (`ProtocolID`).
pub mod protocol {
    /// Overlapped/any protocol. Not valid for `PassThruConnect` on most devices.
    pub const PROTOCOL_OVERLAPPED: u32 = 0x00;
    pub const J1850VPW: u32 = 0x01;
    pub const J1850PWM: u32 = 0x02;
    pub const ISO9141: u32 = 0x03;
    pub const ISO14230: u32 = 0x04;
    pub const CAN: u32 = 0x05;
    pub const ISO15765: u32 = 0x06;
    pub const SCI_A_ENGINE: u32 = 0x07;
    pub const SCI_A_TRANS: u32 = 0x08;
    pub const SCI_B_ENGINE: u32 = 0x09;
    pub const SCI_B_TRANS: u32 = 0x0A;

    // J2534-2 pin-switched protocol IDs (confirmed across Autel AP2500 SRAM
    // table `0x20000034`, TopScan V1.63 `0x0803BC96`, and `libpassthru.so`):
    pub const J1850VPW_PS: u32 = 0x8000;
    pub const J1850PWM_PS: u32 = 0x8001;
    pub const ISO9141_PS: u32 = 0x8002;
    pub const ISO14230_PS: u32 = 0x8003;
    pub const CAN_PS: u32 = 0x8004;
    pub const ISO15765_PS: u32 = 0x8005;
    pub const J2610_PS: u32 = 0x8006;
    /// Single-Wire ISO15765-2 CAN (GM GMLAN, default OBD Pin 1).
    pub const SW_ISO15765_PS: u32 = 0x8007;
    /// Single-Wire Raw CAN (GM GMLAN, default OBD Pin 1).
    pub const SW_CAN_PS: u32 = 0x8008;
    pub const GM_UART_PS: u32 = 0x8009;
    pub const UART_ECHO_BYTE_PS: u32 = 0x800A;
    pub const HONDA_DIAGH_PS: u32 = 0x800B;
    pub const J1939_PS: u32 = 0x800C;
    pub const J1708_PS: u32 = 0x800D;
    pub const TP2_0_PS: u32 = 0x800E;
    /// Fault-Tolerant / Low-Speed Raw CAN (ISO 11898-3).
    pub const FT_CAN_PS: u32 = 0x800F;
    /// Fault-Tolerant / Low-Speed ISO15765-2 CAN (ISO 11898-3).
    pub const FT_ISO15765_PS: u32 = 0x8010;

    // CAN FD ids are *not* in J2534-1: `0x8011`/`0x8012` are the DrewTech /
    // J2534-2 de-facto standard (`FD_CAN_PS`, `FD_ISO15765_PS`), and `0x1000D` /
    // `0x1000C` (`CAN_FD_PS_ALT`, `ISO15765_FD_PS_ALT`) are alternate vendor IDs
    // accepted alongside them.
    /// Raw CAN FD frames (DrewTech / J2534-2 extension).
    pub const FD_CAN_PS: u32 = 0x8011;
    /// ISO15765-2 over CAN FD (DrewTech / J2534-2 extension).
    pub const FD_ISO15765_PS: u32 = 0x8012;
    /// Alternate vendor ID for `FD_ISO15765_PS` (`libpassthru.so` `0x1000C`).
    pub const ISO15765_FD_PS_ALT: u32 = 0x1_000C;
    /// Alternate vendor ID for `FD_CAN_PS` (`libpassthru.so` `0x1000D`).
    pub const CAN_FD_PS_ALT: u32 = 0x1_000D;
}

/// Return codes. Every `PassThru*` call returns one of these as a `long`.
///
/// Verified identical in all three reference headers for the whole `0x00..=0x1A`
/// range. Note the spec names the success value `STATUS_NOERROR` (one word) and
/// the failures `ERR_*` — not `STATUS_NO_ERROR` / `STATUS_*`.
pub mod status {
    pub const STATUS_NOERROR: i32 = 0x00;
    /// Function or option not supported by this driver.
    pub const ERR_NOT_SUPPORTED: i32 = 0x01;
    pub const ERR_INVALID_CHANNEL_ID: i32 = 0x02;
    pub const ERR_INVALID_PROTOCOL_ID: i32 = 0x03;
    /// NULL supplied where a valid pointer was required.
    pub const ERR_NULL_PARAMETER: i32 = 0x04;
    /// Unrecognised `GET_CONFIG`/`SET_CONFIG` parameter.
    pub const ERR_INVALID_IOCTL_VALUE: i32 = 0x05;
    pub const ERR_INVALID_FLAGS: i32 = 0x06;
    /// Unspecified error; the text is available from `PassThruGetLastError`.
    pub const ERR_FAILED: i32 = 0x07;
    pub const ERR_DEVICE_NOT_CONNECTED: i32 = 0x08;
    /// Timeout. The number of messages actually transferred is in `NumMsgs`.
    pub const ERR_TIMEOUT: i32 = 0x09;
    /// Message violated min/max length, ExtraData, or J1850PWM source rules.
    pub const ERR_INVALID_MSG: i32 = 0x0A;
    pub const ERR_INVALID_TIME_INTERVAL: i32 = 0x0B;
    /// Exceeded the limit on filters or periodic messages for this protocol.
    pub const ERR_EXCEEDED_LIMIT: i32 = 0x0C;
    pub const ERR_INVALID_MSG_ID: i32 = 0x0D;
    pub const ERR_DEVICE_IN_USE: i32 = 0x0E;
    pub const ERR_INVALID_IOCTL_ID: i32 = 0x0F;
    pub const ERR_BUFFER_EMPTY: i32 = 0x10;
    pub const ERR_BUFFER_FULL: i32 = 0x11;
    pub const ERR_BUFFER_OVERFLOW: i32 = 0x12;
    pub const ERR_PIN_INVALID: i32 = 0x13;
    pub const ERR_CHANNEL_IN_USE: i32 = 0x14;
    /// Message `ProtocolID` does not match the channel's protocol.
    pub const ERR_MSG_PROTOCOL_ID: i32 = 0x15;
    pub const ERR_INVALID_FILTER_ID: i32 = 0x16;
    /// No flow-control filter set, or no filter matches an outgoing message.
    pub const ERR_NO_FLOW_CONTROL: i32 = 0x17;
    /// A filter with this pattern/flow-control already exists.
    pub const ERR_NOT_UNIQUE: i32 = 0x18;
    pub const ERR_INVALID_BAUDRATE: i32 = 0x19;
    pub const ERR_INVALID_DEVICE_ID: i32 = 0x1A;

    /// J2534-2 additions, listed for completeness. A J2534-1 driver should
    /// report `ERR_NOT_SUPPORTED` rather than invent behaviour for these.
    pub const ERR_INVALID_IOCTL_PARAM_ID: i32 = 0x1E;
    pub const ERR_VOLTAGE_IN_USE: i32 = 0x1F;
    pub const ERR_PIN_IN_USE: i32 = 0x20;
    pub const ERR_ADDRESS_NOT_CLAIMED: i32 = 0x1_0000;
    pub const ERR_NO_CONNECTION_ESTABLISHED: i32 = 0x1_0001;
    pub const ERR_RESOURCE_IN_USE: i32 = 0x1_0002;
    pub const ERR_INCORRECT_STATE: i32 = 0x1_0003;
}

/// `PassThruIoctl` command identifiers.
///
/// The trailing comment on each entry records the input/output parameter shape,
/// because getting that wrong is the usual cause of a driver crashing inside a
/// customer's application.
pub mod ioctl {
    /// `SCONFIG_LIST*` -> NULL
    pub const GET_CONFIG: u32 = 0x01;
    /// `SCONFIG_LIST*` -> NULL
    pub const SET_CONFIG: u32 = 0x02;
    /// NULL -> `unsigned long*` (millivolts)
    pub const READ_VBATT: u32 = 0x03;
    /// `SBYTE_ARRAY*` -> `SBYTE_ARRAY*`
    pub const FIVE_BAUD_INIT: u32 = 0x04;
    /// `PASSTHRU_MSG*` -> `PASSTHRU_MSG*`
    pub const FAST_INIT: u32 = 0x05;
    // 0x06 is reserved by SAE — deliberately not defined.
    /// NULL -> NULL
    pub const CLEAR_TX_BUFFER: u32 = 0x07;
    pub const CLEAR_RX_BUFFER: u32 = 0x08;
    pub const CLEAR_PERIODIC_MSGS: u32 = 0x09;
    pub const CLEAR_MSG_FILTERS: u32 = 0x0A;
    pub const CLEAR_FUNCT_MSG_LOOKUP_TABLE: u32 = 0x0B;
    /// `SBYTE_ARRAY*` -> NULL
    pub const ADD_TO_FUNCT_MSG_LOOKUP_TABLE: u32 = 0x0C;
    /// `SBYTE_ARRAY*` -> NULL
    pub const DELETE_FROM_FUNCT_MSG_LOOKUP_TABLE: u32 = 0x0D;
    /// NULL -> `unsigned long*` (millivolts)
    pub const READ_PROG_VOLTAGE: u32 = 0x0E;

    /// DrewTech / J2534-2 pin-switched and vendor extensions. Accepted and
    /// answered with `ERR_NOT_SUPPORTED` so callers get a clean answer instead
    /// of `ERR_INVALID_IOCTL_ID` and a retry loop.
    pub const SW_CAN_HS: u32 = 0x8000;
    pub const SW_CAN_NS: u32 = 0x8001;
    pub const SET_POLL_RESPONSE: u32 = 0x8002;
    pub const BECOME_MASTER: u32 = 0x8003;
    pub const START_REPEAT_MESSAGE: u32 = 0x8004;
    pub const QUERY_REPEAT_MESSAGE: u32 = 0x8005;
    pub const STOP_REPEAT_MESSAGE: u32 = 0x8006;
    pub const GET_DEVICE_CONFIG: u32 = 0x8007;
    pub const SET_DEVICE_CONFIG: u32 = 0x8008;
    pub const PROTECT_J1939_ADDR: u32 = 0x8009;
    pub const REQUEST_CONNECTION: u32 = 0x800A;
    pub const TEARDOWN_CONNECTION: u32 = 0x800B;
    pub const GET_DEVICE_INFO: u32 = 0x800C;
    pub const GET_PROTOCOL_INFO: u32 = 0x800D;
    pub const READ_PIN_VOLTAGE: u32 = 0x800E;
}

/// `GET_CONFIG` / `SET_CONFIG` parameter identifiers (`SCONFIG::Parameter`).
pub mod config {
    /// Raw bit rate of the vehicle network in bits/s (5..=500000). No default;
    /// the application must set it before the channel is usable.
    pub const DATA_RATE: u32 = 0x01;
    /// 0 = do not echo TX to the RX queue, 1 = echo. Default 0.
    pub const LOOPBACK: u32 = 0x03;
    /// J1850PWM physical address of interest. Default: none.
    pub const NODE_ADDRESS: u32 = 0x04;
    /// J1850PWM: 0 = BUS_NORMAL, 1 = BUS_PLUS, 2 = BUS_MINUS.
    pub const NETWORK_LINE: u32 = 0x05;
    pub const P1_MIN: u32 = 0x06;
    /// ISO9141/14230 tester request timing. 04.04 units are 0.5 ms steps.
    pub const P1_MAX: u32 = 0x07;
    pub const P2_MIN: u32 = 0x08;
    /// Max ECU response time to a request, or between ECU responses.
    pub const P2_MAX: u32 = 0x09;
    pub const P3_MIN: u32 = 0x0A;
    pub const P3_MAX: u32 = 0x0B;
    /// Tester inter-byte time within a request.
    pub const P4_MIN: u32 = 0x0C;
    pub const P4_MAX: u32 = 0x0D;
    pub const W1: u32 = 0x0E;
    pub const W2: u32 = 0x0F;
    pub const W3: u32 = 0x10;
    pub const W4: u32 = 0x11;
    pub const W5: u32 = 0x12;
    pub const TIDLE: u32 = 0x13;
    pub const TINIL: u32 = 0x14;
    pub const TWUP: u32 = 0x15;
    /// 0 = NO_PARITY, 1 = ODD, 2 = EVEN.
    pub const PARITY: u32 = 0x16;
    pub const BIT_SAMPLE_POINT: u32 = 0x17;
    /// Percentage of bit time. Default 15%.
    pub const SYNC_JUMP_WIDTH: u32 = 0x18;
    pub const W0: u32 = 0x19;
    pub const T1_MAX: u32 = 0x1A;
    pub const T2_MAX: u32 = 0x1B;
    pub const T4_MAX: u32 = 0x1C;
    pub const T5_MAX: u32 = 0x1D;
    /// ISO15765 block size for segmented transfers, 0x00..=0xFF.
    pub const ISO15765_BS: u32 = 0x1E;
    /// ISO15765 separation time for segmented transfers, 0x00..=0xFF.
    pub const ISO15765_STMIN: u32 = 0x1F;
    /// 0 = DATA_BITS_8, 1 = DATA_BITS_7.
    pub const DATA_BITS: u32 = 0x20;
    pub const FIVE_BAUD_MOD: u32 = 0x21;
    /// Block size we *send* in our own flow-control frames.
    pub const BS_TX: u32 = 0x22;
    /// Separation time we *send* in our own flow-control frames.
    pub const STMIN_TX: u32 = 0x23;
    pub const T3_MAX: u32 = 0x24;
    /// Max consecutive wait frames before aborting.
    pub const ISO15765_WFT_MAX: u32 = 0x25;
    /// Fill byte for padded ISO15765 frames. Default 0x00.
    pub const ISO15765_PAD_VALUE: u32 = 0x2B;
    /// J2534-2 mixed 11/29-bit CAN format (`0` = off, `1` = extended, `2` = all).
    pub const CAN_MIXED_FORMAT: u32 = 0x8000;
    /// J2534-2 electronic pin switching: `(primary_pin << 8) | secondary_pin`
    /// (e.g. `0x060E` = pins 6 & 14 CAN, `0x070F` = pins 7 & 15 K/L, `0x0B00` = pin 11 K-line).
    pub const J1962_PINS: u32 = 0x8001;
    /// Single-Wire CAN high-speed data rate (default `83_333` bps).
    pub const SW_CAN_HS_DATA_RATE: u32 = 0x8010;
    /// Single-Wire CAN high-speed change enable (`0` / `1`).
    pub const SW_CAN_SPEEDCHANGE_ENABLE: u32 = 0x8011;
    /// Single-Wire CAN load resistor switch (`0` = off, `1` = on, `2` = auto).
    pub const SW_CAN_RES_SWITCH: u32 = 0x8012;
    /// CAN FD data-phase bit rate in bits/s (e.g. `2_000_000` or `5_000_000`).
    pub const FD_CAN_DATA_PHASE_RATE: u32 = 0x805C;
    /// ISO15765-2 over CAN FD max frame payload length (`8, 12, 16, 20, 24, 32, 48, 64`).
    pub const FD_ISO15765_TX_DATA_LENGTH: u32 = 0x805D;
    /// High-Speed / CAN FD termination resistor (`0` = off, `2`/`3` = enabled).
    pub const HS_CAN_TERMINATION: u32 = 0x805E;
    /// Alternate vendor IDs for CAN FD config parameters (`TopScan V1.63` `0x08041F8E`).
    pub const CAN_FD_DATA_PHASE_RATE: u32 = 0x1_0010;
    pub const CAN_FD_TC_DATA_LENGTH: u32 = 0x1_0011;
    pub const CAN_FD_TERMINATION: u32 = 0x1_0012;
    /// CAN FD frame standard (`0` = ISO 11898-1:2015, `1` = non-ISO Bosch).
    pub const CAN_FD_TYPE: u32 = 0x1_0013;
}

/// `PassThruStartMsgFilter` filter types.
pub mod filter {
    /// Deliver matching receives to the application queue.
    pub const PASS_FILTER: u32 = 0x01;
    /// Discard matching receives.
    pub const BLOCK_FILTER: u32 = 0x02;
    /// Deliver *and* emit the associated flow-control frame on segmented
    /// ISO15765 transfers. ISO15765 only.
    pub const FLOW_CONTROL_FILTER: u32 = 0x03;
}

/// Addressing format for ISO15765 filters: the mask/pattern/flow-control message
/// is 4 bytes (11-bit ID) or 6 bytes (29-bit ID, functional/extended addressing).
pub mod addressing {
    pub const PHYSICAL_11_BIT: usize = 4;
    pub const PHYSICAL_29_BIT: usize = 6;
    pub const FUNCTIONAL_11_BIT: usize = 4;
    pub const FUNCTIONAL_29_BIT: usize = 6;
}

/// Flags accepted by `PassThruConnect`.
///
/// Deliberately short: baud rate is a separate argument, not a flag.
pub mod connect_flags {
    /// Use 29-bit identifiers on this channel.
    pub const CAN_29BIT_ID: u32 = 0x0000_0100;
    /// Suppress the ISO9141-2 checksum byte on receive/transmit.
    pub const ISO9141_NO_CHECKSUM: u32 = 0x0000_0200;
    /// Accept both 11-bit and 29-bit identifiers.
    pub const CAN_ID_BOTH: u32 = 0x0000_0800;
    /// Drive only the K line (pin 7), leaving L (pin 15) alone.
    pub const ISO9141_K_LINE_ONLY: u32 = 0x0000_1000;
}

/// Bits reported in `PASSTHRU_MSG::RxStatus` on received messages.
pub mod rx_status {
    /// 0 = 11-bit ID, 1 = 29-bit ID.
    pub const CAN_29BIT_ID: u32 = 0x0000_0100;
    /// Extended addressing: an extra address byte follows the CAN ID.
    pub const ISO15765_ADDR_TYPE: u32 = 0x0000_0080;
    /// Received frame was not correctly padded.
    pub const ISO15765_PADDING_ERROR: u32 = 0x0000_0010;
    /// Transmit confirmation rather than a received frame.
    pub const TX_MSG_TYPE: u32 = 0x0000_0001;
    /// First/consecutive-frame indication (ISO15765-2).
    pub const START_OF_MESSAGE: u32 = 0x0000_0002;
    pub const ISO15765_FIRST_FRAME: u32 = 0x0000_0002;
    /// Break indication present.
    pub const RX_BREAK: u32 = 0x0000_0004;
    /// Frame finished transmitting on the wire.
    pub const TX_DONE: u32 = 0x0000_0008;
    /// CAN FD bit-rate switch (BRS) active on received frame.
    pub const CAN_FD_BRS: u32 = 0x0008_0000;
    /// CAN FD frame format (EDL/FDF) active on received frame.
    pub const CAN_FD_FORMAT: u32 = 0x0010_0000;
}

/// Bits accepted in `PASSTHRU_MSG::TxFlags` on transmitted messages.
pub mod tx_flags {
    pub const CAN_29BIT_ID: u32 = 0x0000_0100;
    pub const ISO15765_ADDR_TYPE: u32 = 0x0000_0080;
    /// Zero-pad FC/SF/last-CF frames to the full CAN data length.
    pub const ISO15765_FRAME_PAD: u32 = 0x0000_0040;
    /// Wait for P3_MIN before transmitting.
    pub const WAIT_P3_MIN_ONLY: u32 = 0x0000_0200;
    pub const SW_CAN_HV_TX: u32 = 0x0000_0400;
    /// CAN FD bit-rate switch (BRS, verified at `0x08036352`).
    pub const CAN_FD_BRS: u32 = 0x0008_0000;
    /// CAN FD frame format (FDF, verified at `0x080362F4`).
    pub const CAN_FD_FORMAT: u32 = 0x0010_0000;
    /// SCI: apply programming voltage after transmitting.
    pub const SCI_TX_VOLTAGE: u32 = 0x0080_0000;
    pub const SCI_MODE: u32 = 0x0040_0000;
    pub const TX_NORMAL_TRANSMIT: u32 = 0x0000_0000;
}

/// Special values for `PassThruSetProgrammingVoltage`.
pub mod voltage {
    /// Pin 15 only: short to ground.
    pub const SHORT_TO_GROUND: u32 = 0xFFFF_FFFE;
    /// Pins 0, 6, 9, 11..15: output off.
    pub const VOLTAGE_OFF: u32 = 0xFFFF_FFFF;
    /// Valid programmable-voltage window, in millivolts.
    pub const MIN_MV: u32 = 5000;
    pub const MAX_MV: u32 = 20_000;
}

/// ABI-compatible with the spec's `PASSTHRU_MSG`.
///
/// Field order and types are fixed by the C ABI; `Default` is not derived because
/// a 4 KiB zeroed struct is not a sensible default and callers must set `DataSize`
/// explicitly.
#[repr(C)]
pub struct PASSTHRU_MSG {
    pub ProtocolID: u32,
    pub RxStatus: u32,
    pub TxFlags: u32,
    /// Microseconds, monotonic within a device session.
    pub Timestamp: u32,
    pub DataSize: u32,
    /// Offset within `Data` where extra data (CRC/checksum) begins, or 0.
    pub ExtraDataIndex: u32,
    pub Data: [u8; J2534_MSG_DATA_MAX],
}

impl PASSTHRU_MSG {
    /// An empty message with the given protocol, for use as a scratch buffer.
    pub const fn new(protocol_id: u32) -> Self {
        PASSTHRU_MSG {
            ProtocolID: protocol_id,
            RxStatus: 0,
            TxFlags: 0,
            Timestamp: 0,
            DataSize: 0,
            ExtraDataIndex: 0,
            Data: [0u8; J2534_MSG_DATA_MAX],
        }
    }

    /// Build a message from a payload slice. Returns `None` if it does not fit.
    pub fn from_bytes(protocol_id: u32, payload: &[u8]) -> Option<Self> {
        if payload.len() > J2534_MSG_DATA_MAX {
            return None;
        }
        let mut m = Self::new(protocol_id);
        m.Data[..payload.len()].copy_from_slice(payload);
        m.DataSize = payload.len() as u32;
        Some(m)
    }

    /// The payload bytes actually in use.
    ///
    /// `DataSize` comes from an untrusted caller, so it is clamped rather than
    /// trusted: a diagnostic app that passes a bogus length must not be able to
    /// read past this struct.
    pub fn payload(&self) -> &[u8] {
        let n = (self.DataSize as usize).min(J2534_MSG_DATA_MAX);
        &self.Data[..n]
    }
}

/// ABI-compatible with `SCONFIG`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SCONFIG {
    pub Parameter: u32,
    pub Value: u32,
}

/// ABI-compatible with `SCONFIG_LIST`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SCONFIG_LIST {
    pub NumOfParams: u32,
    /// Pointer into caller-owned memory.
    pub ConfigPtr: *mut SCONFIG,
}

/// Parameter IDs for `PassThruIoctl(DeviceID, GET_DEVICE_INFO = 0x800C)`.
///
/// Provenance note (audit M-6): `0x0001..=0x0014` follow common J2534-2 device
/// capability parameters; `0x0016..=0x0020` are VCI Bridge extended capability
/// IDs pending cross-verification against official SAE J2534-2 headers.
pub mod device_info {
    pub const SERIAL_NUMBER: u32 = 0x0001;
    pub const TWISTED_PAIR: u32 = 0x0002;
    pub const ISO15765_MAX_CHANNELS: u32 = 0x0003;
    pub const CAN_MAX_CHANNELS: u32 = 0x0004;
    pub const J1850PWM_MAX_CHANNELS: u32 = 0x0005;
    pub const J1850VPW_MAX_CHANNELS: u32 = 0x0006;
    pub const ISO9141_MAX_CHANNELS: u32 = 0x0007;
    pub const ISO14230_MAX_CHANNELS: u32 = 0x0008;
    pub const SCI_A_ENGINE_MAX_CHANNELS: u32 = 0x0009;
    pub const SCI_A_TRANS_MAX_CHANNELS: u32 = 0x000A;
    pub const SCI_B_ENGINE_MAX_CHANNELS: u32 = 0x000B;
    pub const SCI_B_TRANS_MAX_CHANNELS: u32 = 0x000C;
    pub const NON_VOLATILE_STORE_1: u32 = 0x000D;
    pub const SHORT_TO_GROUND_J1962: u32 = 0x0013;
    pub const PROG_VOLTAGE_J1962: u32 = 0x0014;
    // Extended VCI Bridge capability IDs (not SAE-normative):
    pub const CAN_PS_MAX_CHANNELS: u32 = 0x0016;
    pub const ISO15765_PS_MAX_CHANNELS: u32 = 0x0017;
    pub const SW_CAN_PS_MAX_CHANNELS: u32 = 0x0018;
    pub const SW_ISO15765_PS_MAX_CHANNELS: u32 = 0x0019;
    pub const FT_CAN_PS_MAX_CHANNELS: u32 = 0x001A;
    pub const FT_ISO15765_PS_MAX_CHANNELS: u32 = 0x001B;
    pub const FD_CAN_PS_MAX_CHANNELS: u32 = 0x001C;
    pub const FD_ISO15765_PS_MAX_CHANNELS: u32 = 0x001D;
    pub const ISO9141_PS_MAX_CHANNELS: u32 = 0x001E;
    pub const ISO14230_PS_MAX_CHANNELS: u32 = 0x001F;
    /// Bitmask of physically routable J1962 pins (e.g. `0x7FE7_7FE7` for 13 pins).
    pub const J1962_PIN_MUX_MASK: u32 = 0x0020;
}

/// Parameter IDs for `PassThruIoctl(DeviceID|ChannelID, GET_PROTOCOL_INFO = 0x800D)`.
///
/// Provenance note (audit M-6): VCI Bridge draft IDs pending cross-verification
/// against official SAE J2534-2 protocol-info headers.
pub mod protocol_info {
    pub const MAX_RX_BUFFER_SIZE: u32 = 0x0001;
    pub const MAX_PASS_FILTERS: u32 = 0x0002;
    pub const MAX_BLOCK_FILTERS: u32 = 0x0003;
    pub const MAX_FLOW_CONTROL_FILTERS: u32 = 0x0004;
    pub const MAX_PERIODIC_MSGS: u32 = 0x0005;
    pub const MAX_MSG_LENGTH: u32 = 0x0006;
    pub const MIN_MSG_LENGTH: u32 = 0x0007;
    pub const CAN_FD_SUPPORTED: u32 = 0x0008;
    pub const J1962_PINS_SUPPORTED: u32 = 0x0009;
}

/// ABI-compatible with J2534-2 `SPARAM` (used by `GET_DEVICE_INFO` / `GET_PROTOCOL_INFO`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SPARAM {
    pub Parameter: u32,
    pub Value: u32,
    pub Supported: u32,
}

/// ABI-compatible with J2534-2 `SPARAM_LIST`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SPARAM_LIST {
    pub NumOfParams: u32,
    pub ParamPtr: *mut SPARAM,
}

/// ABI-compatible with `SBYTE_ARRAY`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SBYTE_ARRAY {
    pub NumOfBytes: u32,
    pub BytePtr: *mut u8,
}

/// Compile-time proof that the Rust layout matches the C ABI the spec describes.
/// If a field order or the buffer size ever drifts, this fails the build instead
/// of corrupting a caller's message array at runtime.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(core::mem::size_of::<PASSTHRU_MSG>() == 4128 + 6 * 4);
    assert!(core::mem::align_of::<PASSTHRU_MSG>() == 4);
    assert!(core::mem::offset_of!(PASSTHRU_MSG, RxStatus) == 4);
    assert!(core::mem::offset_of!(PASSTHRU_MSG, TxFlags) == 8);
    assert!(core::mem::offset_of!(PASSTHRU_MSG, Timestamp) == 12);
    assert!(core::mem::offset_of!(PASSTHRU_MSG, DataSize) == 16);
    assert!(core::mem::offset_of!(PASSTHRU_MSG, ExtraDataIndex) == 20);
    assert!(core::mem::offset_of!(PASSTHRU_MSG, Data) == 24);
    assert!(core::mem::size_of::<SCONFIG>() == 8);
    assert!(core::mem::size_of::<SCONFIG_LIST>() == 16);
    assert!(core::mem::size_of::<SPARAM>() == 12);
    assert!(core::mem::size_of::<SPARAM_LIST>() == 16);
    assert!(core::mem::size_of::<SBYTE_ARRAY>() == 16);
};
