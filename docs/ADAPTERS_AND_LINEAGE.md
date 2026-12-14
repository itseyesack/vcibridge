# Adapters, Hardware Architecture & Protocol Lineage

This brief summarizes the verified hardware, firmware, and protocol-level
findings across the VCI adapters supported by VCI Bridge. All three supported
adapters share one J2534-RPC backend (`src/backend/j2534_rpc/`), parameterized
by small `DeviceProfile` records.

---

## 1. Shared Protocol Lineage

Despite carrying different retail brands and companion apps, the **Autel
MaxiSys AP200**, **Autel AP2500**, and **Topdon TopScan ("ArtiDiag VCI")** all
speak the same Bluetooth Classic SPP (`RFCOMM` channel 1) J2534-RPC framing
([WIRE_PROTOCOL.md](WIRE_PROTOCOL.md)):

- **Autel AP200 (reference):** Older Autel hardware generation (`V2.06`
  observed). Accepts `"J2534-1:MAXI FLASH"`, maps J2534 protocols to `*_PS`
  wire IDs, and routes OBD-II pins through an electronic crossbar.
- **Autel AP2500:** Identical to the AP200 on the host J2534 wire (same
  handshake, `*_PS` protocol IDs, `J1962_PINS` semantics, and `WriteMsgs`
  header). Internally it uses the newer firmware platform generation shared
  with the TopScan (same `kind=2` firmware update block framing and device
  telemetry ioctls `0x800C` / `0x10001`). Distinguished from the AP200 by its
  `AP-25…` Bluetooth name.
- **Topdon TopScan ("ArtiDiag VCI"):** Built on the same J2534-RPC firmware
  family (`V1.63` app / `V1.32` bootloader observed). Its `PassThruOpen`
  accepts multiple family handshakes (`"J2534-1:ArtiDiag VCI"` →
  `"AD900:SAE J2534"`, `"J2534-1:MAXI FLASH"` → `"AUTEL:SAE J2534"`, and
  `"J2534-1:EUCLEIA T500"` → `"EUCLEIA:SAE J2534"`) without changing
  downstream RPC behavior. VCI Bridge detects the TopScan from its
  `ReadVersion` string (`TopScan…`) and switches automatically to
  `TOPSCAN_PROFILE`.
- **ThinkCar ThinkDiag (unsupported / on hold):** Unrelated Launch DPU wire
  architecture (`STM32F207` main MCU behind a Feasycom `FSC-BT986` / Yichip
  `YC11xx` Bluetooth bridge). Not currently supported.

---

## 2. Hardware & Transceiver Comparison

| Aspect | Autel AP200 | Autel AP2500 | Topdon TopScan (`V1.63`) |
|---|---|---|---|
| **Main MCU** | STM32/GD32 Cortex-M3 family | `STM32F105` / `GD32F105` (Cortex-M3 CL) + Barrot BT/MFi co-processor | GigaDevice `GD32F305` (Cortex-M4F with FPU) |
| **Bluetooth link** | Classic SPP (RFCOMM ch 1), persistent pairing | Classic SPP (RFCOMM ch 1), Barrot controller | Classic SPP (RFCOMM ch 1), persistent pairing; single client at a time |
| **Electronic pin mux** | 13-pin SPI crossbar (`1, 2, 3, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15`) | 13-pin SPI crossbar (same 13 non-power OBD pins) | Four 8:1 analog multiplexers (`CD4051`/`74HC4051`) covering all 13 non-power OBD pins |
| **CAN controllers** | Internal CAN + SW-CAN / FT-CAN | Internal `bxCAN` + SW-CAN / FT-CAN | Dual internal `bxCAN` (`CAN0` dedicated to Pins 6+14; `CAN1` muxed to non-standard pairs such as Pins 3+11) + dedicated Pin 1 SW-CAN + FT-CAN |
| **CAN-FD (`0x8011`/`0x8012`)** | None | None onboard (firmware queries for an external Autel CAN-FD adapter module) | Onboard `MCP2517FD`/`MCP2518FD` over `SPI1` *(implemented in driver; experimental / unverified on a live CAN-FD vehicle)* |
| **Per-channel MCU caps** | 16 FC / 10 PASS / 10 BLOCK / 5 MCU periodics *(engine overflows to 10)*; 3 HW channel slots, 1 CAN controller | 16 FC / 10 PASS / 10 BLOCK / 5 MCU periodics *(engine overflows to 10)*; 3 HW channel slots, 1 CAN controller | 32 FC / 20 PASS / 20 BLOCK / 10 MCU periodics; 3 HW channel slots, 2 CAN controllers (`CAN0` `6+14`, `CAN1` muxed) |
| **Idle link behavior** | Stable with periodic `READ_VBATT` keepalive | Stable with periodic `READ_VBATT` keepalive | Drops RFCOMM after ~20 s idle; kept alive by shared 3 s idle `READ_VBATT` keepalive |

---

## 3. Verified Profile Differences

Every difference between `AP200_PROFILE` / `AP2500_PROFILE` and
`TOPSCAN_PROFILE` is captured in `DeviceProfile`:

### 3.1 `WriteMsgs` Header Flag
- **AP200 / AP2500:** Sends `[0x8000_0000 | num_msgs, timeout_ms]`. Bit 31
  instructs the firmware to flush the channel TX queue before transmitting and
  is masked off before looping over messages.
- **TopScan:** Does not mask bit 31; sending `0x8000_0001` causes the loop to
  read past message 0 and fail with `ERR_MSG_PROTOCOL_ID (0x15)`. The TopScan
  profile sends `[num_msgs, timeout_ms]` (`simple_write_header: true`).

### 3.2 `*_PS` Protocol IDs & `J1962_PINS (0x8001)` Binding
- **AP200 / AP2500:**
  - Maps standard J2534-1 IDs (`3..6`) to `*_PS` wire IDs (`0x8002..0x8005`)
    and immediately configures default OBD pins (`0x060E` CAN, `0x070F` K+L,
    or `0x0700` when `ISO9141_K_LINE_ONLY` is set).
  - Once pins are bound on a channel, re-muxing in place requires setting the
    upper word to `0xFFFF_0000` (e.g., `0xFFFF_0B00`); a plain 16-bit value
    fails with `ERR_CHANNEL_IN_USE (0x14)`.
- **TopScan:**
  - Uses identity wire protocol IDs: plain J2534-1 IDs (`1..6`) auto-bind
    standard OBD pins inside `PassThruConnect`, whereas `*_PS` IDs
    (`0x8000..0x8012`) leave the channel's hardware driver unbound until
    `SET_CONFIG(J1962_PINS = 0x8001)` is sent. Calling channel I/O or
    `FIVE_BAUD_INIT` on an un-pinned `*_PS` channel returns
    `ERR_PIN_INVALID (0x13)` or hangs `FIVE_BAUD_INIT`, so VCI Bridge
    automatically binds default pins before I/O if the application omitted
    `J1962_PINS`.
  - Bits `16..23` of `J1962_PINS` carry an optional 3rd K-line pin, so
    `0xFFFF_0000` must **not** be added. Because TopScan binds the pin driver
    once per `Connect`, re-muxing an already-bound channel transparently
    reopens it as `*_PS` (`remux_reopens_channel: true`).

### 3.3 K-Line Checksum, 5-Baud Init & Fast Init
- **5-baud init:**
  - **AP200 / AP2500:** Sends a 92-byte vendor descriptor via `ioctl 0x8002`
    carrying protocol mode (`ISO9141_PS` / `ISO14230_PS`), channel baud rate,
    L-line pin, K-line pin, and 5-baud target address, followed by
    `ioctl 0x10000`. That descriptor handler internally reopens the channel
    with `ISO9141_NO_CHECKSUM (0x0200)`, so subsequent transmits on a
    checksum-mode channel require the host to append the K-line checksum.
  - **TopScan:** Configures standard `W0`–`W4` timing parameters via
    `SET_CONFIG`, then invokes `ioctl 0x10000` directly (reply takes ~3–6.5 s;
    covered by a shared 10 s timeout).
- **K-line TX checksum (`ISO9141` / `ISO14230`):** When `ISO9141_NO_CHECKSUM`
  is clear and Autel `0x8002` 5-baud init was not run (including `ISO9141` +
  `FAST_INIT`, `ISO14230` + `FAST_INIT`, and all TopScan K-line channels),
  both Autel and TopScan firmware append the TX checksum natively. Host-side
  TX checksum insertion is therefore enabled **only** after Autel's `0x8002`
  5-baud descriptor reopens the channel with `0x0200`.
- **K-line RX checksum restoration:** In checksum mode, firmware strips the
  trailing checksum on KWP frames (and on ISO9141 frames on TopScan). VCI
  Bridge restores the checksum byte and sets `ExtraDataIndex = DataSize - 1` as
  required by J2534-1 (`rx_unframed_checksum_stripped: true` on TopScan avoids
  the 1-in-256 coincidence ambiguity for unframed ISO9141 replies).

### 3.4 Link Serialization & Bootloader Detection
- **Strict request serialization:** Requests never overlap on the RFCOMM link.
  Keepalives (`READ_VBATT` after 3 s idle) acquire the same request lock so a
  keepalive can never interrupt a multi-second 5-baud init.
- **Post-connect retry:** The AP200 can ignore the first frame immediately
  after RFCOMM opens; the shared `open()` path retries cleanly.
- **Bootloader detection (TopScan):** `ReadVersion` returns status `0` in
  application firmware (`TopScan… V1.63`) and status `1` in the bootloader
  (`V1.32`). VCI Bridge refuses to operate when bootloader mode is reported.

---

## 4. Firmware-Update Safety Guard

Across both **TopScan** and **AP2500** (and guarded uniformly for every
adapter), RPC frames with **`kind == 2`** and opcodes **`0x10002`** (firmware
image block), **`0x10003`** (enter bootloader), and **`0x10004`** (firmware
checksum) are vendor firmware-flashing commands. Sending them can drop an
adapter into its bootloader, requiring a full vendor firmware recovery.

VCI Bridge enforces `ap200::is_firmware_command(kind, opcode)` in both
`LiveLink::request` and `vcibridge-manager`, unconditionally rejecting:
- all frames with `kind == 2`, and
- `kind == 1` opcodes `0x10002..=0x10004` as an extra precaution.

No desktop client or Android pass-thru client can ever transmit a firmware
command through VCI Bridge.
