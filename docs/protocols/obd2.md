# OBD-II (SAE J1979 / ISO 15031-5)

Trust marks: ✅ seen in our captures · 📚 cross-checked against a cited source · ⚠️ unverified. Source keys are listed in the [README](README.md#sources).

Positive reply = service + `0x40` (e.g. `01 0C` → `41 0C …`) ✅ (mock + W211 CAN captures).

## Services 📚 (`automotive_diag`; names from [NefMoto] `SAEJ1979_*`)

| Svc | Meaning |
|---|---|
| `01` | Current powertrain data (PIDs) |
| `02` | Freeze-frame data |
| `03` | Stored (confirmed) DTCs |
| `04` | Clear DTCs and stored values |
| `05` | Oxygen-sensor test results ("non-CAN only" is ⚠️) |
| `06` | Test results, non-continuously monitored systems |
| `07` | Pending DTCs |
| `08` | Special control mode (control of on-board system/test) |
| `09` | Vehicle information (`09 02` = VIN) |
| `0A` | Permanent DTCs |

## Headers by physical layer

Request headers 📚 [elm327-obd] `protocol.py` functional headers (ELM327 defaults), [RomRaider] for KWP.

| Bus | Request header | Response header |
|---|---|---|
| ISO 9141-2 | `68 6A F1` 📚 | `48 6B <ecu>` 📚 (SwiftOBD2 and meatpi test vectors) |
| ISO 14230-4 (KWP) | `C<len> 33 F1` functional, e.g. `C2 33 F1 01 00` 📚 (ELM stores it as `C133F1` and fills in the length) | `8<len> F1 <ecu>` ⚠️ |
| J1850 VPW | `68 6A F1` 📚 | `48 6B <ecu>` ⚠️ |
| J1850 PWM | `61 6A F1` 📚 | `41 6B <ecu>` ⚠️ |
| CAN 11-bit | ID `7DF` functional 📚, `7E0`–`7E7` physical ⚠️ | `7E8` engine, `7E9` transmission … (request ID + 8) 📚 [elm327-obd] |
| CAN 29-bit | `18DB33F1` functional 📚, `18DA<ecu>F1` physical ⚠️ | `18DAF1<ecu>`, e.g. `18DAF110` 📚 (oobd, kartaview) |

- ISO 9141-2 and J1850 frames end with a checksum/CRC byte. ISO 9141-2 uses the same sum-mod-256 checksum as KWP.
- ISO 9141-2 headers (`48`/`68`) have address mode `01` in KWP format-byte terms, so they carry **no** length information.
