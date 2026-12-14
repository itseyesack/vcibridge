# Android pass-thru protocol, version 1 (draft)

SPDX-License-Identifier: Apache-2.0

**Draft.** The `org.vcibridge.passthru` namespace is a placeholder and will
change before the spec is published. Design rationale:
[docs/ANDROID_PASSTHRU.md](../../docs/ANDROID_PASSTHRU.md).

This spec lets any Android app use any vehicle interface (VCI) through a
J2534-1 (v04.04) style API. An **implementer** app owns the VCI and offers a
bound service. A **client** app finds the service, gets the user's consent,
opens a session, and makes J2534 calls over the session socket. The
reference client library (`android/client`) exports those calls as the C
functions `PassThruOpen` … in `libpassthru.so`.

## 1. Discovery

An implementer exports a service with this intent filter:

```xml
<service android:name=".PassThruService" android:exported="true">
  <intent-filter>
    <action android:name="org.vcibridge.passthru.action.PASSTHRU_SERVICE" />
  </intent-filter>
  <meta-data android:name="org.vcibridge.passthru" android:resource="@xml/passthru" />
</service>
```

Clients list implementers with `PackageManager.queryIntentServices` and
must declare the action under `<queries>` (Android 11+). The client library's
manifest already does.

## 2. Binder interface

`IPassThruService.aidl`:

- `Bundle getInfo()`: `specVersion`, `implementer`, `deviceConnected`,
  `deviceName`, `firmware`, `activeClient`, plus optional live keys when
  connected: `protocols` (`IntArray` of J2534 protocol IDs), `adapterProfile`,
  `activePersona`.
- `ParcelFileDescriptor openSession(in Bundle client, out Bundle result)`.
  `client` carries `clientName` (for display). On success it returns one end
  of a stream socketpair, with `status` set to 0. On failure it returns null,
  and `result` holds:

| `status` | Meaning | `resolution` |
|---|---|---|
| `0x10100` CONSENT_REQUIRED | The user hasn't allowed this app | Consent screen; retry after `RESULT_OK` |
| `0x08` DEVICE_NOT_CONNECTED | No VCI connected in the implementer | Implementer's main screen (optional if auto-connect failed) |
| `0x0E` DEVICE_IN_USE | Another app holds the session | Optional session-takeover prompt; retry after `RESULT_OK` |
| `0x07` FAILED | Anything else | none |

`message` is always human-readable. Launch `resolution` (a `PendingIntent`)
from a foreground activity, for example with
`ActivityResultContracts.StartIntentSenderForResult`.

**Consent.** The implementer identifies the caller with
`Binder.getCallingUid()` and remembers the user's choice per (package,
signing certificate). A spec-wide custom permission isn't used: two
implementers that declare the same permission with different signing keys
can't both be installed.

**One session per device.** The session ends when either side closes its
socket. The implementer then releases everything the session left open:
channels, filters, periodic messages and opens.

## 3. Session protocol

The session socket is an `AF_UNIX` stream socket. Integers are
little-endian. A **frame** is:

| Field | Type |
|---|---|
| length of the rest | `u32` |
| request id | `u32` (the reply echoes it) |
| function | `u16` |
| flags | `u16`, 0 (reserved) |
| body | `length - 8` bytes |

Every reply body starts with an `i32` **status**, which is a J2534 status
code. With a non-zero status the reply has no more fields. For `READ_MSGS`
and `WRITE_MSGS` the outer status is 0 whenever the call ran. Their J2534
status comes next, because J2534 returns messages together with a timeout.

Value encodings:

- **str**: `u32` byte length, then UTF-8 bytes.
- **msg** (`PASSTHRU_MSG`): `u32` ProtocolID, RxStatus, TxFlags, Timestamp,
  ExtraDataIndex, then data as `u32` length (at most 4128) and bytes.
- **param** (ioctl): `u8` kind, then: 0 none; 1 config list (`u32 n`, then
  `n` pairs of `u32` parameter and `u32` value); 2 bytes (`u32 n`, `n`
  bytes); 3 msg; 4 `u32`; 5 param list (`u32 n`, then `n` triples of `u32`
  parameter, `u32` value, `u32` supported).

| Code | Function | Request body | Reply after status |
|---|---|---|---|
| 0x00 | HELLO | `u32` version (1), str client | `u32` version, str implementer |
| 0x01 | OPEN | str name | `u32` device id |
| 0x02 | CLOSE | `u32` device | |
| 0x03 | CONNECT | `u32` device, protocol, flags, baud | `u32` channel |
| 0x04 | DISCONNECT | `u32` channel | |
| 0x05 | READ_MSGS | `u32` channel, max msgs, timeout ms | `i32` J2534 status, `u32` n, n × msg |
| 0x06 | WRITE_MSGS | `u32` channel, timeout ms, n; n × msg | `i32` J2534 status, `u32` written |
| 0x07 | START_PERIODIC_MSG | `u32` channel, msg, `u32` interval ms | `u32` msg id |
| 0x08 | STOP_PERIODIC_MSG | `u32` channel, msg id | |
| 0x09 | START_MSG_FILTER | `u32` channel, type; mask msg, pattern msg; `u8` has-flow; [flow msg] | `u32` filter id |
| 0x0A | STOP_MSG_FILTER | `u32` channel, filter id | |
| 0x0B | SET_PROGRAMMING_VOLTAGE | `u32` device, pin, voltage | |
| 0x0C | READ_VERSION | `u32` device | str firmware, str dll, str api |
| 0x0D | GET_LAST_ERROR | | str |
| 0x0E | IOCTL | `u32` handle, ioctl id; param in | param out |

The first frame on a session is HELLO, and the implementer refuses other
versions with `ERR_NOT_SUPPORTED`. A client sends one request at a time and
waits for its reply (J2534 devices serialize calls anyway). The implementer
answers every request, so the only failure without a reply is the socket
closing.

**Ioctls** (J2534-1 v04.04). A client only sends ioctls whose parameter
shapes it knows, and returns `ERR_INVALID_IOCTL_ID` locally for others:

| Ioctl | In | Out |
|---|---|---|
| GET_CONFIG (0x01) | config list | config list (values filled in) |
| SET_CONFIG (0x02) | config list | none |
| READ_VBATT (0x03), READ_PROG_VOLTAGE (0x0E) | none | `u32` mV |
| FIVE_BAUD_INIT (0x04) | bytes | bytes (key bytes) |
| FAST_INIT (0x05) | msg | msg |
| CLEAR_* (0x07–0x0B) | none | none |
| ADD_TO / DELETE_FROM_FUNCT_MSG_LOOKUP_TABLE (0x0C, 0x0D) | bytes | none |
| SW_CAN_HS (0x8000), SW_CAN_NS (0x8001) | none | none |
| GET_DEVICE_INFO (0x800C), GET_PROTOCOL_INFO (0x800D) | param list | param list (values + supported flags filled in) |

**Safety.** Implementers enforce their own safety rules, such as refusing
adapter firmware commands, whatever a client sends.
