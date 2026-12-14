# J2534 behaviors that matter (and AP200 differences)

Trust marks: ✅ seen in our captures · 📚 cross-checked against a cited source · ⚠️ unverified. Source keys are listed in the [README](README.md#sources).

Constant values (protocol IDs, flags, IOCTL IDs, config IDs, RxStatus bits)
live in [`j2534-spec/src/lib.rs`](../../j2534-spec/src/lib.rs). This file covers *behavior*.

Reference notes below cross-check SAE J2534 (2002 edition, see
[REFERENCES.md](../REFERENCES.md)) against live v04.04 behavior; DAS and our
DLL target v04.04, which added flags such as `ISO9141_NO_CHECKSUM` and updated
some timing units. Where 04.04 could differ, it says so below.

## Connect flags for K-line

| Flag | Value | Effect |
|---|---|---|
| `ISO9141_K_LINE_ONLY` | `0x1000` | Use K only, no L line |
| `ISO9141_NO_CHECKSUM` | `0x0200` | App handles the checksum: adapter neither appends on TX nor verifies/strips on RX (04.04 flag; not in the 2002 spec) |

- ✅ DAS connects with `0x1000`, so the adapter owns the checksum.
- ✅ Autel's own app connects with `0x1200` (`live_btsnoop.log`), and so do [RomRaider]'s SSM/NCS connections. Both append/check checksums themselves.

## ISO9141 / ISO14230 checksum and ExtraDataIndex

- **Spec** 📚 [J2534-2002]:
  - §8: "The ExtraDataIndex points to the IFR or checksum/CRC byte(s) when applicable."
  - §8.2: the extra data bytes "follow the body bytes in the Data array".
  - Figures 39 (ISO 9141) and 40 (ISO 14230-4) put the **checksum at `ExtraDataIndex` / `DataSize - 1`**.
  - §8.3.6.1 sizes an ISO 14230 message as 4-byte header + 256 data + 1 checksum.
  - Received K-line messages therefore include the checksum, with `ExtraDataIndex` pointing at it.
- **AP200 firmware** ✅ (DAS traces):
  - In checksum mode it strips the checksum and reports `ExtraDataIndex == DataSize`.
  - The FAST_INIT reply does include the checksum ✅ (Sprinter capture).
- **Driver behavior**: [`restore_kline_checksum`](../../src/backend/j2534_rpc/mod.rs) re-appends the checksum and sets `ExtraDataIndex` to match Figures 39/40. It skips frames whose KWP length shows the checksum is already present.
- **Why it matters**: on reconnect, DAS reads timing parameters from a fixed offset in its stored `C3 03` reply. A frame one byte short sent garbage `83 03` values and wedged DAS ([worked example](README.md#worked-example-das-on-the-sprinter-edc16-k-line)).

## PassThruReadMsgs 📚 [J2534-2002] §7.2.3

- "If a value of 0 is specified the function returns immediately." (Also ✅ DAS relies on this, commit `4d4e5b3`.)
- Figure 7, ERR_TIMEOUT: "If a timeout occurs and there are no available messages, ERR_BUFFER_EMPTY should be returned."
  That matches our empty-read status `0x10` and Openport's.
- "All messages and indications shall be read in the order that they occurred on the bus."
- DAS's reader thread polls with `want=1 t=1` ✅. DAS serializes its J2534 calls, so a slow ReadMsgs delays every other call ✅ (thread timing in trace_clean).

## ISO 14230 extras the 2002 spec puts on the interface 📚 [J2534-2002] §6.5.2

"The interface will handle the tester present message and 0x78 response code
automatically (i.e., without intervention from the PC)." Whether 04.04 keeps
this, and whether the AP200 does it, is ⚠️.

## GET_CONFIG / SET_CONFIG defaults 📚 [J2534-2002] Figures 23A–23C

- `default_params()` in [engine.rs](../../src/engine.rs) now uses the spec values.
- **Units**: the 2002 edition gives P1–P4 in ms. The driver stores them in v04.04's 0.5 ms units.
  - Evidence ✅: Autel's own app sets `P1_MAX = 0x28` (40) and `P4_MIN = 0x0A` (10), exactly double the ISO defaults of 20 ms and 5 ms (`live_btsnoop.log`).
  - The 0.5 ms unit itself is still ⚠️ until a v04.04 copy confirms it.

| Param | Spec default | Stored value |
|---|---|---|
| `DATA_RATE` | none | baud rate from Connect |
| `LOOPBACK` | 0 (off) | 0 |
| `P1_MIN` / `P1_MAX` | 0 / 20 ms | 0 / 40 (×0.5 ms) |
| `P2_MIN` / `P2_MAX` | 25 / 50 ms | 50 / 100 |
| `P3_MIN` / `P3_MAX` | 55 / 5000 ms | 110 / 10000 |
| `P4_MIN` / `P4_MAX` | 5 / 20 ms | 10 / 40 |
| `W1` / `W2` / `W3` / `W4` / `W5` | 300 / 20 / 20 / 50 / 300 ms | same |
| `TIDLE` | = W5 (300 ms) | 300 |
| `TINIL` / `TWUP` | 25 / 50 ms | same |
| `PARITY` | 0 (none) | 0 |
| `BIT_SAMPLE_POINT` / `SYNC_JUMP_WIDTH` | 80 % / 15 % | same |
| `T1_MAX` / `T2_MAX` / `T4_MAX` / `T5_MAX` | 20 / 100 / 20 / 100 ms | same |
| `ISO15765_BS` / `ISO15765_STMIN` | 0 / 0 (interface may override) | same |

Values not in the 2002 edition, all ⚠️: `W0` 300, `T3_MAX` 50, `DATA_BITS` 0, `FIVE_BAUD_MOD` 0, `BS_TX` 8, `STMIN_TX` 0, `ISO15765_PAD_VALUE` 0xCC.

GET_CONFIG asks the adapter first (`IOCTL_GET_CONFIG`, format inferred and not
seen in a capture). It only uses replies that echo the parameter ID, and logs every
answer to the trace (`ap200 GET_CONFIG …`). Otherwise it falls back to the table above.

## AP200 timestamps ✅

The adapter's RX `Timestamp` is not J2534-compliant (from both captures):
- It wraps at roughly 60 million counts (`59,291,498 → 3,561`), not at 2³².
- It runs 3.5–6 % fast relative to the capture clock.

The driver therefore stamps messages with host time
(`backend::rx_timestamp_us`, one process-wide epoch) when the background reader
receives them.

## AP200 RX path

- **Background reader** ([`RxScheduler`](../../src/backend/j2534_rpc/mod.rs)):
  - A single cooperative thread polls `READ_MSGS` round-robin across all active physical channels with a 1 ms adapter wait and queues messages locally.
  - `PassThruReadMsgs` reads that queue, so a 1 ms read returns immediately instead of after a Bluetooth round trip.
- **Requests never overlap on the link**: a turn lock holds each request until its reply arrives.
  - Autel's app never overlaps requests (✅ captures), so we don't rely on the firmware handling it.
  - A fake-adapter test detects any overlap; it saw 74 when the lock was removed.
- **CLEAR_RX_BUFFER** clears the adapter and the local queue between polls, so stale messages can't reappear.
- **Kill switch**: `VCIBRIDGE_RX_PUMP=off` restores direct polling inside ReadMsgs without a rebuild.

## IOCTL IDs seen from DAS ✅

| ID | Name | When |
|---|---|---|
| `0x2` | SET_CONFIG | After Connect, and before most writes |
| `0x3` | READ_VBATT | Every 2 s on thread 1; `ChannelID` = device ID 1 |
| `0x5` | FAST_INIT | Once per K-line connect |
| `0x8` | CLEAR_RX_BUFFER | Before FAST_INIT |

The trace doesn't log SET_CONFIG contents yet; that is worth adding.
