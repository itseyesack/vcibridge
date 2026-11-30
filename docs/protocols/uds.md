# UDS (ISO 14229-1)

Trust marks: ✅ seen in our captures · 📚 cross-checked against a cited source · ⚠️ unverified. Source keys are listed in the [README](README.md#sources).

- Usually runs over ISO-TP on CAN ([iso15765.md](iso15765.md)).
- Positive reply = SID + `0x40`; negative = `7F <SID> <NRC>` 📚.
- Bit 7 of a sub-function byte is "suppress positive response". For example, `3E 80` asks the ECU not to reply 📚 [udsoncan] `Request.py` (`subfunction |= 0x80`).

## KWP2000 vs UDS collisions

Decide which protocol you are in **before** looking anything up. Daimler
ECUs of the DAS era speak KWP2000 over CAN too (`10 92`, `1A 86`, `31 …` in trace_prev).

| Byte | KWP2000 | UDS |
|---|---|---|
| SID `10` sub `81`/`92` vs `01`/`03` | session IDs `81` normal, `92` extended | `01` default, `03` extended |
| SID `18` | ReadDTCByStatus | not defined |
| SID `19` | not defined | ReadDTCInformation |
| SID `1A` | ReadECUIdentification | not defined (use `22`) |
| SID `21` | ReadDataByLocalIdentifier | not defined |
| SID `28`/`29` | Disable/EnableNormalMessageTransmission | CommunicationControl / Authentication |
| SID `30` | IOControlByLocalIdentifier | not defined |
| SID `31` | StartRoutineByLocalIdentifier | RoutineControl (sub `01` start, `02` stop, `03` results) |
| SID `3B` | WriteDataByLocalIdentifier | not defined |
| SID `3E` sub | `01` response required, `02` none | `00` (or `80` suppressed) |
| SID `83` | AccessTimingParameters, TPI `00`–`03` (see KWP doc) | AccessTimingParameter, sub-functions **shifted by one**: `01` read extended set, `02` set defaults, `03` read active, `04` set given 📚 [udsoncan] |
| NRC `12` | subFunctionNotSupported-**invalidFormat** | subFunctionNotSupported only (format is `13`) |
| NRC `22` | conditionsNotCorrect-**requestSequenceError** | conditionsNotCorrect only (sequence is `24`) |
| NRC `80` | serviceNotSupportedInActiveSession | not used (UDS uses `7F`) |
| NRCs `81`–`93` | (none) | vehicle-condition codes |

## Services 📚

| SID | Service | SID | Service |
|---|---|---|---|
| `10` | DiagnosticSessionControl | `2C` | DynamicallyDefineDataIdentifier |
| `11` | ECUReset | `2E` | WriteDataByIdentifier |
| `14` | ClearDiagnosticInformation | `2F` | InputOutputControlByIdentifier |
| `19` | ReadDTCInformation | `31` | RoutineControl |
| `22` | ReadDataByIdentifier | `34` | RequestDownload |
| `23` | ReadMemoryByAddress | `35` | RequestUpload |
| `24` | ReadScalingDataByIdentifier | `36` | TransferData |
| `27` | SecurityAccess | `37` | RequestTransferExit |
| `28` | CommunicationControl | `38` | RequestFileTransfer |
| `29` | Authentication | `3D` | WriteMemoryByAddress |
| `2A` | ReadDataByPeriodicIdentifier | `3E` | TesterPresent |
| `83` | AccessTimingParameter 📚 [udsoncan] | `84` | SecuredDataTransmission |
| `85` | ControlDTCSetting | `86` | ResponseOnEvent |
| `87` | LinkControl | | |

## Common sub-functions 📚

| Service | Values |
|---|---|
| `10` session | `01` default · `02` programming · `03` extended · `04` safety system |
| `11` reset | `01` hard · `02` key off/on · `03` soft · `04` enable rapid power shutdown · `05` disable it |
| `27` security | odd = requestSeed, even = sendKey (`01`/`02`, `03`/`04`, …) |
| `31` routine | `01` start · `02` stop · `03` request results; then 2-byte routine ID |
| `85` DTC setting | `01` on · `02` off |

## Negative response codes 📚

| NRC | Name | NRC | Name |
|---|---|---|---|
| `10` | generalReject | `72` | generalProgrammingFailure |
| `11` | serviceNotSupported | `73` | wrongBlockSequenceCounter |
| `12` | subFunctionNotSupported | `78` | requestCorrectlyReceived-responsePending |
| `13` | incorrectMessageLengthOrInvalidFormat | `7E` | subFunctionNotSupportedInActiveSession |
| `14` | responseTooLong | `7F` | serviceNotSupportedInActiveSession |
| `21` | busyRepeatRequest | `81` | rpmTooHigh |
| `22` | conditionsNotCorrect | `82` | rpmTooLow |
| `24` | requestSequenceError | `83` | engineIsRunning |
| `25` | noResponseFromSubnetComponent | `84` | engineIsNotRunning |
| `26` | failurePreventsExecutionOfRequestedAction | `85` | engineRunTimeTooLow |
| `31` | requestOutOfRange | `86` | temperatureTooHigh |
| `33` | securityAccessDenied | `87` | temperatureTooLow |
| `35` | invalidKey | `88` | vehicleSpeedTooHigh |
| `36` | exceedNumberOfAttempts | `89` | vehicleSpeedTooLow |
| `37` | requiredTimeDelayNotExpired | `8A` | throttle/pedalTooHigh |
| `70` | uploadDownloadNotAccepted | `8B` | throttle/pedalTooLow |
| `71` | transferDataSuspended | `8C` | transmissionRangeNotInNeutral |
| | | `8D` | transmissionRangeNotInGear |
| | | `8F` | brakeSwitchesNotClosed |
| | | `90` | shifterLeverNotInPark |
| | | `91` | torqueConverterClutchLocked |
| | | `92` | voltageTooHigh |
| | | `93` | voltageTooLow |
