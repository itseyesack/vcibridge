# KWP2000 on K-line (ISO 14230-2 / ISO 14230-3)

Trust marks: ✅ seen in our captures · 📚 cross-checked against a cited source · ⚠️ unverified. Source keys like [NefMoto] are listed in the [README](README.md#sources).

## Frame layout (ISO 14230-2)

```
Fmt [Tgt Src] [Len] Data... CS
```

**Format byte** ✅ (every captured KWP frame) 📚 [NefMoto] `KWP2000AddressMode`

| Bits | Meaning |
|---|---|
| 7–6 `A1 A0` | `00` no address bytes · `01` exception/CARB mode (ISO 9141-2 / J1979 header, *not* KWP length) · `10` physical addressing · `11` functional addressing |
| 5–0 `L` | Data length 1–63. `0` = a separate length byte follows the address bytes (up to 255) |

- Header is 1 to 4 bytes: Fmt, optional Tgt+Src, optional Len.
- "Data" starts with the service ID.
- **CS** is the sum of all preceding bytes mod 256 ✅ (Autel app TX `82 12 F3 21 02` + `AA`; FAST_INIT reply `83 F3 20 C1 EF 8F` + `D5`). It is *not* XOR.
- Maximum frame: 4-byte header + 255 data bytes + checksum. J2534 rejects ISO 14230 messages longer than 261 bytes 📚 [J2534-2002] §8.3.6.1.
- Addresses:

| Address | Meaning | Mark |
|---|---|---|
| `0x33` | OBD functional | 📚 [RomRaider] `TestJ2534OBD`: `C1 33 F1 81` |
| `0xF1` | Standard tester | 📚 [RomRaider] (same request) |
| `0xF3` | DAS's tester address | ✅ |
| `0x12` | Sprinter engine ECU | ✅ |
| `0x20` | Sprinter ECU in the Autel capture | ✅ |

## Timing (ISO 14230-2 normal set)

📚 [freediag] `diag_l2.h` `ISO_14230_TIM_*`, matching the J2534 defaults in [J2534-2002] Figure 23B.

| Param | Meaning | Default min–max |
|---|---|---|
| P1 | ECU inter-byte time | 0–20 ms |
| P2 | Request end → response start (and between responses) | 25–50 ms |
| P2 extended | After NRC `78` (response pending) | 25–5000 ms |
| P3 | Response end → next request | 55 ms–5 s (session drops after P3max) |
| P4 | Tester inter-byte time | 5–20 ms |

These can be changed at runtime with AccessTimingParameters (below). The J2534 config IDs `P1_MAX`..`P4_MAX` set the adapter's side of these; see [j2534-notes.md](j2534-notes.md).

## Initialization

**Fast init** 📚
- The bus must be idle for at least `TIDLE`, which defaults to W5 = 300 ms [J2534-2002].
- Then K-line low for `TiniL` = 25 ms; total wake-up `TWuP` = 50 ms [J2534-2002] Fig 23B. [NefMoto] uses "25 ms low, 25 ms high".
- Then the tester sends StartCommunication `81`. The positive reply is `C1 KB1 KB2`.
- ✅ Sprinter (Autel capture): `81 20 F3 81 15` → `83 F3 20 C1 EF 8F D5`.
- KB2 is `0x8F` for ISO 14230 📚 [freediag] (`KB2 of 0x8F`), [NefMoto] (`0x0F` + parity bit).

**KB1 bits** 📚

| Bit | Meaning | Source |
|---|---|---|
| 0 | Length in format byte supported | [freediag] [NefMoto] |
| 1 | Separate length byte supported | [freediag] [NefMoto] |
| 2 | 1-byte header supported | [freediag] [NefMoto] |
| 3 | Target/source address header supported | [freediag] [NefMoto] |
| 4 | **Extended** timing parameter set | [NefMoto] |
| 5 | **Normal** timing parameter set | [NefMoto]; [RomRaider] treats KB1 `E9` as "Standard timing" |
| 6 | Always 1 | [NefMoto] |
| 7 | Odd parity | [NefMoto] |

- The Sprinter's KB1 `EF` has bit 5 set and bit 4 clear, so it means **normal timing**. (An earlier version of this doc had bits 4/5 swapped.)
- EDC15 ECUs set neither timing bit; NefMoto treats that as normal.

**5-baud init** (ISO 9141-2, also allowed for ISO 14230) 📚 [freediag] `diag_l2_iso9141.[ch]`

1. Tester sends the address at 5 baud (`0x33` for OBD).
2. ECU replies `0x55` (sync), then KB1, KB2.
3. Tester sends ~KB2 after W4.
4. ECU sends ~address.

| Window | Meaning | Range |
|---|---|---|
| W1 | Address → sync | 60–300 ms |
| W2 | Sync → KB1 | 5–20 ms |
| W3 | KB1 → KB2 | 0–20 ms |
| W4 | KB2 → ~KB2, and ~KB2 → ~address | 25–50 ms |
| W5 | Idle before (re)sending the address | ≥ 300 ms |

- Some real ECUs answer later than W1max; [NefMoto] measured an EDC15 at about 405 ms.
- ISO 9141-2 key bytes are `08 08` or `94 94`, and P2min is 25 ms for `08` and 0 for `94` 📚 [freediag]. ✅ W211 EOBD capture: `08 08`.

## Responses

- Positive: SID + `0x40` ✅.
- Negative: `7F <SID> <NRC>` ✅.
- NRC `78` = response pending: the ECU will send the real reply later, within extended P2. Keep reading; don't treat it as a final answer.
- J2534-2002 §6.5.2 requires the interface to handle TesterPresent and `78` automatically on ISO 14230 📚 [J2534-2002].

## Services (ISO 14230-3)

Sources: 📚 = [NefMoto] `KWP2000Constants.cs` and/or the `automotive_diag` crate.

| SID | Rsp | Service | Mark |
|---|---|---|---|
| `10` | `50` | StartDiagnosticSession | 📚 ✅ (`10 92`, `10 81` on CAN, trace_prev) |
| `11` | `51` | ECUReset | 📚 |
| `12` | `52` | ReadFreezeFrameData | 📚 |
| `13` | `53` | ReadDiagnosticTroubleCodes (NefMoto: "KWP2000 spec forbids this") | 📚 |
| `14` | `54` | ClearDiagnosticInformation | 📚 |
| `17` | `57` | ReadStatusOfDiagnosticTroubleCodes | 📚 |
| `18` | `58` | ReadDiagnosticTroubleCodesByStatus | 📚 ✅ |
| `1A` | `5A` | ReadECUIdentification | 📚 ✅ |
| `20` | `60` | StopDiagnosticSession (NefMoto: "KWP2000 spec forbids this") | 📚 |
| `21` | `61` | ReadDataByLocalIdentifier | 📚 ✅ (Autel Sprinter capture) |
| `22` | `62` | ReadDataByCommonIdentifier | 📚 |
| `23` | `63` | ReadMemoryByAddress | 📚 |
| `25` | `65` | StopRepeatedDataTransmission | 📚 |
| `26` | `66` | SetDataRates | 📚 |
| `27` | `67` | SecurityAccess | 📚 ✅ |
| `28` | `68` | DisableNormalMessageTransmission | 📚 |
| `29` | `69` | EnableNormalMessageTransmission | 📚 |
| `2C` | `6C` | DynamicallyDefineLocalIdentifier | 📚 |
| `2E` | `6E` | WriteDataByCommonIdentifier | 📚 |
| `2F` | `6F` | InputOutputControlByCommonIdentifier | 📚 |
| `30` | `70` | InputOutputControlByLocalIdentifier | 📚 ✅ |
| `31` | `71` | **StartRoutineByLocalIdentifier** | 📚 ✅ (`31 62 6A 16`, CAN) |
| `32` | `72` | StopRoutineByLocalIdentifier | 📚 |
| `33` | `73` | RequestRoutineResultsByLocalIdentifier | 📚 |
| `34` | `74` | RequestDownload | 📚 |
| `35` | `75` | RequestUpload | 📚 |
| `36` | `76` | TransferData | 📚 |
| `37` | `77` | RequestTransferExit | 📚 |
| `38` | `78` | StartRoutineByAddress | 📚 |
| `39` | `79` | StopRoutineByAddress | 📚 |
| `3A` | `7A` | RequestRoutineResultsByAddress | 📚 |
| `3B` | `7B` | WriteDataByLocalIdentifier | 📚 |
| `3D` | `7D` | WriteMemoryByAddress | 📚 |
| `3E` | `7E` | **TesterPresent** | 📚 ✅ (`3E 01`, CAN) |
| `80` | | EscapeCode | 📚 |
| `81` | `C1` | StartCommunication (K-line only) | 📚 ✅ (FAST_INIT, Sprinter capture) |
| `82` | `C2` | StopCommunication (K-line only) | 📚 ([RomRaider] sends `C1 33 F1 82`) |
| `83` | `C3` | **AccessTimingParameters** (K-line only) | 📚 ✅ (DAS traces) |
| `85` | `C5` | ControlDTCSetting | 📚 |
| `86` | `C6` | ResponseOnEvent | 📚 |

Per `automotive_diag`: `87`–`B9` reserved, `BA`–`BF` system-supplier specific 📚.

## Sub-functions and parameters

**`10` StartDiagnosticSession** 📚 (values differ by OEM)

| Value | Daimler (`automotive_diag`) | Bosch/VAG/FIAT ([NefMoto]) |
|---|---|---|
| `81` | Normal (default) | Standard session |
| `83` | — | End of line (FIAT) |
| `84` | — | End of line (system supplier) |
| `85` | Reprogramming | Programming |
| `86` | — | Development |
| `87` | — | Adjustment |
| `89` | Standby | Dedicated session for component starting |
| `90` | Passive | — |
| `92` | Extended diagnostics | — |

**`11` ECUReset** 📚: `01` power-on reset · `82` non-volatile memory reset.

**`18` ReadDTCByStatus**: `18 <mode> <group hi> <group lo>` 📚 (`ecu_diagnostics`) ✅

| Mode | Meaning |
|---|---|
| `00` | Stored DTCs, ISO 15031-6 format |
| `01` | Supported DTCs, ISO 15031-6 format |
| `02` | Stored DTCs, KWP format |
| `03` | Supported DTCs, KWP format |
| `04` | Most recent DTC |
| `E0` | Count of remaining supported DTCs |

- Groups: `00 00` powertrain · `40 00` chassis · `80 00` body · `C0 00` network · `FF 00` all.
- Reply: `58 <count> { DTC_hi DTC_lo status }*count`.

**`1A` ReadECUIdentification** 📚
- **Daimler** (`ecu_diagnostics`):

| ID | Contents |
|---|---|
| `86` | Daimler identification block |
| `87` | Daimler+MMC identification |
| `88` | Original VIN |
| `89` | Diagnostic variant code |
| `90` | Current VIN |
| `96` | Calibration ID |
| `97` | CVN |
| `9A` | Code fingerprint |
| `9B` | Data fingerprint |
| `9C` | Code software ID |

- **Generic ISO 14230-3** ([NefMoto]): `80` identification data table, `86` manufacturer-specific, `8A` system supplier, `8C` ECU serial number, `90` VIN, `92` supplier hardware number, `94` supplier software number, `97` system name / engine type. NefMoto's file has the complete `80`–`BF` list.
- Daimler and VAG interpret the same IDs differently. Decide which OEM you are dealing with before decoding.

**`27` SecurityAccess** ✅ 📚
- Odd sub-function = requestSeed, next even = sendKey (`01`/`02`).
- `67 02 34`: `34` = security access allowed ✅.

**`3E` TesterPresent** 📚: `01` response required · `02` no response.

**`83` AccessTimingParameters** 📚 [NefMoto] `TimingParameterIdentifier`; ✅ `00`/`03` in DAS traces; [RomRaider] sends `83 01`

| TPI | Meaning | Request params | Reply |
|---|---|---|---|
| `00` | Read limits of possible timing params | — | `C3 00 P2min P2max P3min P3max P4min` |
| `01` | Set timing params to defaults | — | `C3 01` |
| `02` | Read currently active timing params | — | `C3 02 P2min P2max P3min P3max P4min` |
| `03` | Set timing params to given values | `P2min P2max P3min P3max P4min` | `C3 03` (**no params echoed**) |

Parameter units 📚 [NefMoto] `GetTimingParamsFromData`:

| Param | Unit per bit |
|---|---|
| P2min | 0.5 ms |
| P2max | 25 ms |
| P3min | 0.5 ms |
| P3max | 250 ms |
| P4min | 0.5 ms |

- NefMoto notes that P2max values of `0xF0` and above use a different encoding, and that P3max `0xFF` means infinite.
- The exact `≥ 0xF0` P2max encoding is still ⚠️ (NefMoto leaves it as a TODO).

## Negative response codes (KWP2000) 📚 ([NefMoto], `automotive_diag`)

| NRC | Name | NRC | Name |
|---|---|---|---|
| `10` | generalReject | `52` | canNotUploadFromSpecifiedAddress |
| `11` | serviceNotSupported | `53` | canNotUploadNumberOfBytesRequested |
| `12` | **subFunctionNotSupported-invalidFormat** (covers bad parameters too; UDS splits this into `12`/`13`) | `71` | transferSuspended |
| `21` | busy-repeatRequest | `72` | transferAborted |
| `22` | conditionsNotCorrect-requestSequenceError | `74` | illegalAddressInBlockTransfer |
| `23` | routineNotComplete (deprecated in v2.2) | `75` | illegalByteCountInBlockTransfer |
| `31` | requestOutOfRange | `76` | illegalBlockTransferType |
| `33` | securityAccessDenied | `77` | blockTransferDataChecksumError |
| `35` | invalidKey | `78` | requestCorrectlyReceived-responsePending |
| `36` | exceedNumberOfAttempts | `79` | incorrectByteCountDuringBlockTransfer |
| `37` | requiredTimeDelayNotExpired | `80` | serviceNotSupportedInActiveDiagnosticSession |
| `40` | downloadNotAccepted | `90` | noProgram (VAG-specific, [NefMoto]) |
| `41` | improperDownloadType | `9A` | dataDecompressionFailed (Daimler) |
| `42` | canNotDownloadToSpecifiedAddress | `9B` | dataDecryptionFailed (Daimler) |
| `43` | canNotDownloadNumberOfBytesRequested | `A0` | ecuNotResponding (Daimler gateway) |
| `50` | uploadNotAccepted | `A1` | ecuAddressUnknown (Daimler gateway) |
| `51` | improperUploadType | | |
