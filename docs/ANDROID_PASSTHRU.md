# Android Pass-Thru Architecture & Usage

Status: **v1 implemented, tested, and working** on Android 8.0+ (API 26+)
across the Autel AP200, Autel AP2500, and Topdon TopScan (including electronic
pin muxing). Wire spec: [android/spec/PROTOCOL.md](../android/spec/PROTOCOL.md).

## Goal

Android has no built-in J2534 registry. VCI Bridge defines an **open,
vendor-neutral Android pass-thru service** with J2534-1 (`04.04`) and J2534-2
semantics: any implementer app can expose a bound service, and any Android
diagnostic app can embed the permissively licensed client SDK to talk to the
user's VCI.

## Components & Licensing

| Path | Role | License |
|---|---|---|
| `android/spec/` | Discovery metadata, AIDL interface, and `PROTOCOL.md` | **Apache-2.0** |
| `android/client/` | Embeddable AAR: Kotlin `PassThruClient` API + native `libpassthru.so` (J2534 C ABI) | **Apache-2.0** |
| `android/app/` | VCI Bridge implementer app (Jetpack Compose UI + Rust JNI core in `src/android.rs` & `src/session.rs`) | **GPL-3.0-or-later** |

Because client apps only talk to the implementer over IPC (`Binder` + an
`AF_UNIX` stream socketpair), third-party apps can embed `android/client/`
under Apache-2.0 regardless of their own license.

## Architecture

```
client app ──fd (spec protocol)──▶ session.rs ─▶ engine.rs ─▶ Ap200Backend ─▶ LiveLink
                                                                                 │ fd transport
                       Kotlin BluetoothSocket ◀──── socketpair, bytes only ◀─────┘
```

### Discovery
An implementer exports a bound service with action
`org.vcibridge.passthru.action.PASSTHRU_SERVICE` and metadata `@xml/passthru`.
Clients list available implementers with `PackageManager.queryIntentServices`
(the client SDK manifest automatically declares the `<queries>` entry required
on Android 11+).

### Consent
Rather than a shared custom permission (which causes signature conflicts
between multiple implementers), VCI Bridge identifies the caller via
`Binder.getCallingUid()`, resolves its package name and SHA-256 signing
certificate, and prompts the user via `ConsentActivity`. Grants are stored per
`(package, certificate)` and can be managed in the app.

### Session & Handover
`IPassThruService.openSession()` returns a `ParcelFileDescriptor` (one end of
an `AF_UNIX` stream socketpair) on success, or a status code plus a resolution
`PendingIntent` when user action is required:
- `CONSENT_REQUIRED (0x10100)`: launches `ConsentActivity`.
- `DEVICE_NOT_CONNECTED (0x08)`: if a remembered VCI is configured (or a
  single supported VCI is paired), VCI Bridge attempts background auto-connect
  first; if manual selection is needed, launches `MainActivity` with
  return-on-connect handoff so control returns to the calling app as soon as
  the adapter connects.
- `DEVICE_IN_USE (0x0E)`: when another app holds the active session, launches
  `SessionTakeoverActivity` so the user can decide whether to hand over the
  VCI. (Reconnects from the *same* package transparently replace its previous
  session.)

When the client closes its socket or exits, `src/session.rs` receives EOF and
cleans up all open channels, filters, and periodic messages automatically.
Firmware-update commands (`kind == 2`, `0x10002`–`0x10004`) are enforced and
rejected inside the implementer's backend regardless of what a client sends.

### Bluetooth Transport
Android apps cannot open Bluetooth RFCOMM sockets directly from native code,
so `BtLink.kt` opens the public SPP socket
(`createInsecureRfcommSocketToServiceRecord(00001101-0000-1000-8000-00805F9B34FB)`)
and relays bytes over an internal `AF_UNIX` socketpair into
`Ap200Backend::with_stream_transport`. No TCP listener is ever opened on
Android, ensuring all IPC passes through Binder consent. A `connectedDevice`
foreground service (`LinkService.kt`) keeps the Bluetooth link alive while a
session is active.

## Building

Requires Android SDK, Android NDK, and `cargo-ndk` (`cargo install cargo-ndk`).
Gradle invokes `scripts/build_android.sh` automatically to build both
`libvcibridge.so` (`:app`) and `libpassthru.so` (`:client`) for `arm64-v8a`
and `x86_64` with 16 KB ELF segment alignment:

```sh
(cd android && ./gradlew :app:assembleDebug :client:assembleRelease)
```
