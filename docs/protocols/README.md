# Diagnostic protocol reference

Quick-lookup tables for decoding traces from this driver. They summarize
the standards in our own words; the standards themselves are the authority.

| File | Covers |
|---|---|
| [kwp2000-kline.md](kwp2000-kline.md) | ISO 14230-2 K-line framing, checksum, timing, fast/5-baud init; ISO 14230-3 (KWP2000) services, sub-functions, NRCs; Daimler specifics |
| [uds.md](uds.md) | ISO 14229-1 (UDS) services, sub-functions, NRCs; **KWP2000 vs UDS collisions** |
| [obd2.md](obd2.md) | SAE J1979 / ISO 15031-5 services and per-bus headers |
| [iso15765.md](iso15765.md) | ISO-TP (ISO 15765-2) frame types, flow control, J2534 CAN message layout |
| [j2534-notes.md](j2534-notes.md) | J2534 behaviors that matter for DAS, plus known AP200 firmware differences |

## Trust levels

Every row carries one of these. **Only ✅ and 📚 rows are safe to build a
hypothesis on without checking further.**

| Mark | Meaning |
|---|---|
| ✅ | Seen in our own captures/traces (source cited) |
| 📚 | Cross-checked against a cited source below (open-source implementation, crate, or the J2534 spec) |
| ⚠️ | From general knowledge only. Verify against the standard or a capture before relying on it. |

When you verify a ⚠️ row, upgrade its mark and cite the source.

## Sources

The SHAs are the commits read on 2026-11-10. Implementations can be wrong too:
prefer rows backed by two sources or by our own captures.

| Key | Source | Used for |
|---|---|---|
| [J2534-2002] | SAE J2534 Feb 2002 specification (not redistributed; see [REFERENCES.md](../REFERENCES.md)) | Message formats, checksum/ExtraDataIndex, config defaults, ReadMsgs semantics |
| [NefMoto] | [NefMoto/NefMotoOpenSource](https://github.com/NefMoto/NefMotoOpenSource) @ `9d46721a7c`, `Communication/KWP2000{Constants,Interface,Actions}.cs` | KWP2000 K-line: services, NRCs, sessions, key bytes, ATP TPI and units |
| [freediag] | [fenugrec/freediag](https://github.com/fenugrec/freediag) @ `619d96ca53`, `scantool/diag_l2*.{c,h}` | ISO 14230 P1–P4 defaults, 5-baud W1–W5, key bytes, KB2 `8F` |
| [RomRaider] | [RomRaider/RomRaider](https://github.com/RomRaider/RomRaider) @ `dafe0c36c1`, `src/main/java/com/romraider/io/j2534/api/` | Openport usage, KWP OBD requests, KB1 `E9` = standard timing |
| [udsoncan] | [pylessard/python-udsoncan](https://github.com/pylessard/python-udsoncan) @ `07d7be1fcf` | UDS `0x83` sub-functions, suppress-positive-response bit |
| [isotp] | [pylessard/python-can-isotp](https://github.com/pylessard/python-can-isotp) @ `5593c219f3`, `isotp/protocol.py` | ISO-TP PCI, flow control, STmin |
| [elm327-obd] | [jeffcaldwellca/elm327-obd](https://github.com/jeffcaldwellca/elm327-obd) @ `2f266d83e4`, `src/elm327obd/protocol.py` | OBD functional headers per bus, CAN response IDs |
| crates | `automotive_diag` 0.1.28, `ecu_diagnostics` 0.102 (in `~/.cargo/registry/src/*/`) | Daimler KWP2000, UDS and OBD tables |

## Decoding checklist

1. **Find the protocol layer first.** Proto 3/4 (`ISO9141`/`ISO14230`) = K-line,
   so the first byte is a KWP format byte. Proto 6 (`ISO15765`) = the first 4 bytes are the CAN ID.
   KWP2000 can also run over CAN (Daimler does this), so a CAN trace may be KWP, not UDS.
2. **Strip the header**, then read the service ID (SID).
3. **Look up the SID in the table for *that* protocol.** Several SIDs mean
   different things in KWP2000 and UDS (see [uds.md](uds.md#kwp2000-vs-uds-collisions)).
4. **Check the reply:** positive = SID + `0x40`, negative = `7F <SID> <NRC>`.
   If the pairing doesn't hold, your decode is wrong.
5. **Decode the sub-function and parameters** from the per-service tables, including units.
6. **Diff the same exchange across channels/runs/builds.** Payloads that
   change between runs point at uninitialized or out-of-bounds data, not ECU behavior.
7. **Don't inherit labels.** Re-decode raw bytes rather than trusting a
   previous summary. (A previous summary called `0x83` "startRoutine" and
   `83 00` a "keepalive"; both were wrong.)

## Worked example: DAS on the Sprinter EDC16 (K-line)

From `/tmp/trace_clean.txt` (DAS, proto 3, flags `0x1000`). Header
`8L 12 F3` = physical addressing, L data bytes, target `0x12` (engine), source `0xF3` (tester).

| Request | Reply | Decode |
|---|---|---|
| *FAST_INIT* | | `81` StartCommunication (inside the ioctl) |
| `83 00` | `C3 00 00 EF 00 78 00` | AccessTimingParameters, read limits → P2min 0, P2max 0xEF (5975 ms), P3min 0, P3max 0x78 (30 s), P4min 0 |
| `83 03 00 EF 00 78 00` | `C3 03` | AccessTimingParameters, set to given values (= the limits) |
| `1A 86` | `5A 86 …` | ReadECUIdentification, Daimler identification block |
| `27 01` | `67 01 7A 74 D0` | SecurityAccess requestSeed → 3-byte seed |
| `27 02 5B 64 57` | `67 02 34` | SecurityAccess sendKey → `34` = access granted |
| `30 01 01` | `70 01 01 …` | InputOutputControlByLocalIdentifier, LID `01` |
| `18 02 FF 00` | `58 01 25 11 20` | ReadDTCByStatus, stored DTCs (KWP format), all groups → 1 DTC: `2511`, status `20` |
| *Disconnect, reconnect* | | |
| `83 00` | `C3 00 00 EF 00 78 00` | same limits |
| `83 03 15 00 12 00 03` | `7F 83 12` | set timing → P2max 0 / P3max 0 are invalid → NRC `12` subFunctionNotSupported-invalidFormat |

The ch=2 values were read past the end of the stored `C3 03` reply. That
reply was one byte short because the checksum had been stripped (see
[j2534-notes.md](j2534-notes.md#iso9141--iso14230-checksum-and-extradataindex)).
