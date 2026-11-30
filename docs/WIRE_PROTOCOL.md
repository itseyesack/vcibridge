# J2534-RPC Wire Protocol Specification

This document specifies the Bluetooth SPP wire protocol spoken by the Autel
AP200, Autel AP2500, and Topdon TopScan, verified against over 4,000 live
RFCOMM records (100% header-sum and CRC32-C match) and exercised in CI via a
synthetic session fixture ([tests/wire_fixture.rs](../tests/wire_fixture.rs)).

For adapter-specific profile differences (such as `WriteMsgs` flags,
`J1962_PINS` re-muxing, and K-line checksum rules), see
[ADAPTERS_AND_LINEAGE.md](ADAPTERS_AND_LINEAGE.md).

---

## 1. Transport

- **Bluetooth Classic SPP** (`UUID 00001101-0000-1000-8000-00805F9B34FB`),
  RFCOMM channel 1 (DLCI 2).
- Raw byte stream; frames may split across or coalesce within RFCOMM packets,
  so the receiver resynchronizes on the 4-byte magic and validates both the
  outer header sum and trailing CRC32-C.
- **No per-session wire authentication:** ordinary J2534 RPC calls require only
  the plain `PassThruOpen` handshake string.

---

## 2. Frame Envelope

Every frame in both directions (Host → VCI and VCI → Host) is little-endian
with a minimum length of **40 bytes**:

```
 0                   1                   2                   3
 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1 2 3 4 5 6 7 8 9 0 1
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                     magic = 0xAAAA5555                        | 0..4   (55 55 AA AA)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                         total_len                             | 4..8   (>= 40)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                          req_id                               | 8..12  (echoed in reply)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|         hdr_sum = 0xAAAA5555 + total_len + req_id             | 12..16 (wrapping u32)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                  body_len = total_len - 20                    | 16..20 (CRC32-C span start)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                     req_id (repeated)                         | 20..24
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                        channel_id                             | 24..28 (0xFFFFFFFF = device)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                      kind_or_status                           | 28..32 (TX: kind; RX: status)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                          opcode                               | 32..36 (TX: op; RX: 0/flags)
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|                                                               |
~                    payload (0..N bytes)                       ~ 36..total_len-4
|                                                               |
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
|           crc32c_zero(frame[16 .. total_len - 4])             | total_len-4..total_len
+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+-+
```

- **Outer Header (`0..16`):**
  - `magic`: `0xAAAA_5555` LE (`55 55 AA AA` on the wire).
  - `total_len`: total byte length of the frame (`>= 40`).
  - `req_id`: caller-chosen sequence token echoed in the reply.
  - `hdr_sum`: `0xAAAA_5555u32.wrapping_add(total_len).wrapping_add(req_id)`.
- **Inner RPC Header (`16..36`):**
  - `body_len`: `total_len - 20` (on VCI replies, the upper 16 bits may carry
    `!inner_len` as a complement check; `body_len & 0xFFFF` matches the inner
    length).
  - `req_id`: mirrors the outer `req_id`.
  - `channel_id`: `0xFFFF_FFFF` for device-wide calls, or the J2534 channel ID.
  - `kind_or_status`: on TX, `0` = J2534 function, `1` = `PassThruIoctl`,
    `2` = forbidden firmware class; on RX, the J2534 status code (`0` =
    `STATUS_NOERROR`).
  - `opcode`: on TX, function or ioctl ID; on RX, `0` (or bootloader status on
    TopScan `ReadVersion`).
- **Trailer (`total_len-4..total_len`):**
  - **Castagnoli CRC32-C** (reflected polynomial `0x82F6_3B78`) with
    **`init = 0x0000_0000`** and **`xorout = 0x0000_0000`**, computed over
    `frame[16 .. total_len - 4]`.

---

## 3. Serialized `PASSTHRU_MSG` Record

Used inside `PassThruWriteMsgs`, `PassThruReadMsgs`, `PassThruStartMsgFilter`,
`PassThruStartPeriodicMsg`, and `PassThruIoctl(FAST_INIT)`:

| Offset | Type | Field | Notes |
|---|---|---|---|
| `0..4` | `u32 LE` | `record_len` | `28 + align4(data_size)` |
| `4..8` | `u32 LE` | `protocol_id` | Wire `ProtocolID` |
| `8..12` | `u32 LE` | `rx_status` | `0x02` = `START_OF_MESSAGE`, `0x09` = `TX_MSG_TYPE`, `0x00` = normal |
| `12..16` | `u32 LE` | `tx_flags` | Standard J2534 `TxFlags` (`0x40` = `ISO15765_FRAME_PAD`, etc.) |
| `16..20` | `u32 LE` | `timestamp` | VCI microsecond counter on RX (`0` on TX; stamped with host time by VCI Bridge) |
| `20..24` | `u32 LE` | `data_size` | Unpadded payload length |
| `24..28` | `u32 LE` | `extra_data_index` | Extra-data offset (e.g. checksum index) |
| `28..record_len` | `u8[]` | `data_padded` | Raw PDU bytes, zero-padded to a 4-byte boundary |

CAN and ISO15765 message/filter payloads begin with a standard J2534 **4-byte
big-endian CAN ID** (for example `00 00 07 E8`).

---

## 4. RPC Opcode Tables

### 4.1 J2534 Functions (`kind == 0` on TX)

| Opcode | Function | `channel_id` | TX Payload | RX Payload |
|---|---|---|---|---|
| `0x00` | `PassThruOpen` | `0xFFFF_FFFF` | Handshake string + `99 99 66 66` (`"J2534-1:MAXI FLASH\0\0"` or `"J2534-1:ArtiDiag VCI\0"`) | Reply string + `88 88 77 77` (`"AUTEL:SAE J2534\0"` or `"AD900:SAE J2534\0"`) |
| `0x01` | `PassThruClose` | `0xFFFF_FFFF` | *(empty)* | *(empty)* |
| `0x02` | `PassThruConnect` | `new_chan_id` | `proto:u32, flags:u32, baud:u32` | *(empty or chan_id)* |
| `0x03` | `PassThruDisconnect` | `chan_id` | *(empty)* | *(empty)* |
| `0x04` | `PassThruReadMsgs` | `chan_id` | `max_msgs:u32, timeout_ms:u32` | `num_msgs:u32, wire_msg[num_msgs]` |
| `0x05` | `PassThruWriteMsgs` | `chan_id` | `count_word:u32, timeout_ms:u32, wire_msg[...]` (`count \| 0x8000_0000` on AP200/AP2500; plain `count` on TopScan) | `num_written:u32` |
| `0x06` | `PassThruStartPeriodicMsg` | `chan_id` | `interval_ms:u32, wire_msg` | `periodic_id:u32` |
| `0x07` | `PassThruStopPeriodicMsg` | `chan_id` | `periodic_id:u32` | *(empty)* |
| `0x08` | `PassThruStartMsgFilter` | `chan_id` | `filter_type:u32, mask_msg, pattern_msg[, flow_msg]` | `filter_id:u32` |
| `0x09` | `PassThruStopMsgFilter` | `chan_id` | `filter_id:u32` | *(empty)* |
| `0x0A` | `PassThruSetProgrammingVoltage` | `0xFFFF_FFFF` | `pin:u32, mv:u32` | *(empty)* |
| `0x0B` | `PassThruReadVersion` | `0xFFFF_FFFF` | *(empty)* | 80-byte version string (e.g. `"Jun 14 2025 11:13:50  V2.06"`) |

### 4.2 `PassThruIoctl` Calls (`kind == 1` on TX)

| Opcode | Ioctl | `channel_id` | TX Payload | RX Payload |
|---|---|---|---|---|
| `0x01` | `GET_CONFIG` | `chan_id` | `count:u32, param_id:u32[count]` | `count:u32, (param:u32, val:u32)[count]` |
| `0x02` | `SET_CONFIG` | `chan_id` | `count:u32, (param:u32, val:u32)[count]` | *(empty)* |
| `0x03` | `READ_VBATT` | `0xFFFF_FFFF` | `token:u32` | `millivolts:u32` |
| `0x05` | `FAST_INIT` | `chan_id` | `0u32, 0u32, input_wire_msg` | `output_wire_msg` |
| `0x07` | `CLEAR_TX_BUFFER` | `chan_id` | *(empty)* | *(empty)* |
| `0x08` | `CLEAR_RX_BUFFER` | `chan_id` | *(empty)* | *(empty)* |
| `0x09` | `CLEAR_PERIODIC_MSGS` | `chan_id` | *(empty)* | *(empty)* |
| `0x0A` | `CLEAR_MSG_FILTERS` | `chan_id` | *(empty)* | *(empty)* |
| `0x8000` | `SW_CAN_HS` | `chan_id` | *(empty)* | *(empty)* |
| `0x8001` | `SW_CAN_NS` | `chan_id` | *(empty)* | *(empty)* |
| `0x8002` | Autel 5-baud descriptor | `chan_id` | 92-byte K-line descriptor (mode, baud, L-pin, K-pin, target addr) | *(empty)* |
| `0x10000` | `FIVE_BAUD_INIT` | `chan_id` | `1u32, target_addr:u32` | `len:u32, kw1:u8, kw2:u8, ...` |

> **Safety:** `kind == 2` frames and opcodes `0x10002`–`0x10004` are vendor
> firmware-update commands and are unconditionally blocked by the driver.

---

## 5. Wire `ProtocolID` & `J1962_PINS (0x8001)` Matrix

| J2534 Protocol | Standard ID | Pin-Switched (`*_PS`) ID | Default `J1962_PINS` | Notes |
|---|---|---|---|---|
| `J1850VPW` | `0x0001` | `0x8000` | `0x0200` (Pin 2) | |
| `J1850PWM` | `0x0002` | `0x8001` | `0x020A` (Pins 2/10) | |
| `ISO9141` | `0x0003` | `0x8002` | `0x070F` (Pin 7 K, Pin 15 L) or `0x0700` (`K_LINE_ONLY`) | Supports per-ECU K-line pins (e.g. `0x0B00` Pin 11, `0x0D00` Pin 13) |
| `ISO14230` | `0x0004` | `0x8003` | `0x070F` or `0x0700` (`K_LINE_ONLY`) | KWP2000 5-baud & fast init |
| `CAN` | `0x0005` | `0x8004` | `0x060E` (Pins 6/14) | Secondary CAN pairs (e.g. `0x030B` Pins 3/11) |
| `ISO15765` | `0x0006` | `0x8005` | `0x060E` (Pins 6/14) | Hardware ISO-TP + flow-control filters |
| `SW_ISO15765_PS` | — | `0x8007` | `0x0100` (Pin 1) | Single-wire CAN ISO-TP |
| `SW_CAN_PS` | — | `0x8008` | `0x0100` (Pin 1) | Single-wire CAN raw |
| `FT_CAN_PS` | — | `0x800F` | *(caller-supplied)* | Fault-tolerant CAN raw |
| `FT_ISO15765_PS` | — | `0x8010` | *(caller-supplied)* | Fault-tolerant CAN ISO-TP |
| `FD_CAN_PS` *(experimental)* | — | `0x8011` | `0x060E` (Pins 6/14) | TopScan onboard CAN-FD; vendor alias `0x1000D` |
| `FD_ISO15765_PS` *(experimental)* | — | `0x8012` | `0x060E` (Pins 6/14) | TopScan onboard ISO-TP FD; vendor alias `0x1000C` |

`J1962_PINS` packs `(primary_pin << 8) | secondary_pin` in the low 16 bits. On
AP200/AP2500, re-muxing an already-bound channel sets the upper word to
`0xFFFF_0000`; on TopScan, the upper word is left clear and the driver reopens
the channel as `*_PS` when changing pins.

---

## 6. Verification Summary

The framing specification was validated across three independent adapter
families using `scripts/capture_stats.py` (aggregate counts only; raw captures
are not distributed — see [REFERENCES.md](REFERENCES.md)):

- **AP200 (2 sessions, 4,168 RFCOMM records):** 3,182 / 3,182 decoded frames
  matched both the outer header sum and `CRC32-C(init=0, xorout=0)` with zero
  exceptions.
- **TopScan (2 sessions):** 3,327 / 3,327 frames decoded and re-encoded
  byte-for-byte by the same codec.
- **AP2500 (1 session):** 3,120 / 3,120 complete frames matched the same codec
  and AP200 wire profile.
- **Synthetic CI fixture:** `scripts/gen_fixture.py` generates
  [tests/fixtures/ap200_session.hex](../tests/fixtures/ap200_session.hex),
  verified by `cargo test --test wire_fixture`.
