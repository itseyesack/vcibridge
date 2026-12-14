# Android pass-thru: design

Status: **v1 implemented, tested, and working** — the spec in
[android/spec/PROTOCOL.md](../android/spec/PROTOCOL.md), the session server
(`src/session.rs`, `PassThruService.kt`), the Apache-2.0 client SDK
(`android/client`), and the VCI Bridge app (`android/app`, including TopScan
electronic pin mux).

## Goal

Android has no J2534 equivalent. On Windows, any diagnostic program can find
and load any vendor's pass-thru driver through the registry. On Android,
every VCI vendor ships a closed app with a private stack, and third-party
apps can't use the hardware at all.

We define an **open, vendor-neutral Android pass-thru spec** with J2534-1
(v04.04) semantics. Any VCI maker's app can implement it, and any diagnostic
app can use any implementer. VCI Bridge is the reference implementation, for
the AP200, TopScan and AP2500. This serves G4 (an API for external apps)
and, on Android, G1 and G3.

## Roles

| Part | What | License |
|---|---|---|
| **Spec** | Discovery, consent, session and call protocol | Apache-2.0 |
| **Client SDK** | What diagnostic apps embed: a Kotlin/Java API and a C API shaped like `j2534.h` | Apache-2.0 |
| **Implementer** | The app that owns the VCI link and serves sessions. Ours is the VCI Bridge app: a Kotlin shell around the Rust engine and backend | GPL-3.0 (ours) |

Apps embed the client SDK, so it must be permissively licensed. Most
diagnostic apps are closed-source and couldn't ship a GPL library. They reach
the implementer only over IPC, so it stays GPL. Write the client SDK as new
code; don't derive it from the GPL Rust sources. (The repo has one
copyright holder, so relicensing a file is possible if ever needed.)

Names below use `<ns>`, a reverse-DNS namespace still to be chosen. Don't
put SAE's name in the namespace or the spec title in a way that suggests
SAE endorses it; "J2534-compatible" as a description is fine.

## Spec

### Discovery

An implementer exports a bound service:

```xml
<service android:name=".PassThruService" android:exported="true">
  <intent-filter><action android:name="<ns>.action.PASSTHRU_SERVICE"/></intent-filter>
  <meta-data android:name="<ns>.passthru" android:resource="@xml/passthru"/>
</service>
```

`@xml/passthru` carries what the Windows registry entries carry: spec
version, vendor, device names, supported ProtocolIDs, and an optional
configuration activity (the equivalent of `ConfigApplication`). Clients list
implementers with `PackageManager.queryIntentServices`. From Android 11 on,
clients must declare the action under `<queries>` for package visibility.
The SDK documents this and its manifest merges it in.

### Consent

No shared custom permission. If two implementers declare the same permission
and sign with different keys, the second one fails to install
(`INSTALL_FAILED_DUPLICATE_PERMISSION`), which rules it out for a
multi-vendor spec. Instead, the implementer resolves `Binder.getCallingUid()`
to the calling package and signing certificate and shows its own Allow/Deny
dialog, the way `UsbManager.requestPermission` works. It remembers each grant
per (package, certificate) and lists the grants in its settings so users can
revoke them.

### Session

The AIDL interface stays small and stable:

- `getInfo()`: spec version, devices, link state, and the live connected
  adapter's supported `ProtocolID`s (populated lock-free from the engine once
  attached, rather than relying only on static `@xml/passthru` metadata).
- `openSession(client, out result)`: returns a `ParcelFileDescriptor` (one
  end of an `AF_UNIX` stream socketpair), or null with a status, a message
  and, when the user can fix it, a resolution `PendingIntent` (consent,
  connect an adapter). The implementer resolves the calling package's
  configured **Client Persona** (defaulting to strict `standard-j2534-2`, or
  auto-matched/overridden per app in VCI Bridge's Adapter screen) before
  serving the session. The return value is closed on the implementer's side
  once parceled, so client hang-up reaches the server as EOF.

Every J2534 call travels over that fd, not over Binder:

- **Simple C clients.** A C client only reads and writes the fd. It doesn't
  need libbinder_ndk or generated C++ code (NDK AIDL needs API 29+).
- **Any language for implementers,** and one versioned byte protocol
  documented in one place.
- **Session end equals cleanup.** When the fd closes or the client process
  dies, the implementer does what `PassThruClose` would: stops periodic
  messages and disconnects channels. Binder death notification is the
  backup signal.

### Call protocol

One request frame per J2534 function and one reply per request,
length-prefixed on a stream socket. (`SOCK_SEQPACKET` was the first plan, but
macOS has no Unix seqpacket sockets, and stream framing also works over TCP
later.) Every request carries a request
ID; integers are little-endian. The protocol covers the J2534-1 v04.04
functions: Open, Close, Connect, Disconnect, ReadMsgs, WriteMsgs,
Start/StopPeriodicMsg, Start/StopMsgFilter, SetProgrammingVoltage,
ReadVersion, GetLastError and Ioctl. It also has a fixed encoding for
`PASSTHRU_MSG`, `SCONFIG_LIST` and `SBYTE_ARRAY`. ProtocolIDs and ioctl IDs
pass through unchanged, so J2534-2 extensions (CAN FD `0x8011`/`0x8012`) need
no protocol change. The implementer honours ReadMsgs timeouts. Clients may
pipeline requests, and the implementer may serve them in order. Version
negotiation is the first message on the fd.

### Device policy

One session per device at a time. When the *same* calling package reconnects
(for example after restarting or rebinding), VCI Bridge silently drops its
previous session and opens the new one. When a *different* app already holds
the active session, `openSession` returns `ERR_DEVICE_IN_USE` (`0x0E`) along
with a `SessionTakeoverActivity` resolution `PendingIntent` that lets the user
choose whether to disconnect the current app and hand over the adapter. This
matches J2534 practice, the hardware (the TopScan accepts one RFCOMM client),
and our engine (a single global device slot, `src/engine.rs`).

**Safety lives in the implementer.** A client can send any ioctl. The
firmware guard (`j2534_rpc::is_firmware_command`, AGENTS.md hard rule 1) runs in
the implementer's backend, so no client can reach a firmware command.

## Reference implementation (VCI Bridge app)

```
client app ──fd (spec protocol)──▶ session server ─▶ engine.rs ─▶ J2534RpcBackend ─▶ LiveLink
                                                                                      │ fd transport
                       Kotlin BluetoothSocket ◀──── socketpair, bytes only ◀──────────┘
```

- **Bluetooth in Kotlin.** Apps can't open Bluetooth sockets from native
  code. Use `createInsecureRfcommSocketToServiceRecord(SPP UUID)`, the public
  Android Bluetooth Classic SPP API. Kotlin only copies bytes between the
  socket and a socketpair end.
- **Rust core through JNI (`src/android.rs`, `src/session.rs`).** The engine,
  session server, and backend build for Android unchanged.
  `J2534RpcBackend::with_stream_transport(UnixStream)` takes the Rust end of
  the socketpair. The link owns the hardware, so the shared keepalive runs,
  and it never falls back to the daemon or serial. `src/android.rs` exposes
  the JNI bridge (`VciCore`) and `src/session.rs` serves the pass-thru session
  protocol over the client's `AF_UNIX` stream socketpair, including J2534-2
  extensions (`*_PS`, `SW_CAN_PS` + `SW_CAN_HS`/`SW_CAN_NS`, `FT_CAN_PS`,
  `FD_CAN_PS`, `GET_DEVICE_INFO`, `GET_PROTOCOL_INFO`) and per-session
  `PersonaProfile` enforcement. Desktop `vcibridge-manager` reuses the exact
  same `src/session.rs` server over TCP (`:25340`).
- **Background auto-connect on session open.** Once the user has selected an
  adapter once in VCI Bridge (or has a single supported VCI paired),
  `PassThruService.openSession` calls `Link.ensureConnectedBlocking` to bring
  the Bluetooth link up directly in the background without forcing the user
  to open VCI Bridge first. **Never listen on TCP on Android:** any app with
  the INTERNET permission can connect to localhost ports, which would bypass
  consent. Use a socketpair inside the process.
- **Android plumbing.** Runtime `BLUETOOTH_CONNECT`/`BLUETOOTH_SCAN`
  permissions (API 31+), a `connectedDevice` foreground service while a link
  or session is active (required on API 34+), and a device picker
  filtered by the profiles' Bluetooth name hints.

## Testing

The vehicle suite (`vcibridge-probe run`) runs on Android both in-app and
**through the spec** from a client app, covering SDK, IPC, engine,
backend and transport. Hardware order follows hard rule 8: AP200 first (on
the Pixel), then TopScan and AP2500. `adb shell` binaries can't use
Bluetooth, so the suite has to run inside an app.

## Layout

```
android/
  app/                 GPL-3.0     VCI Bridge app
  spec/                Apache-2.0  spec text (PROTOCOL.md), AIDL, LICENSE
  client/              Apache-2.0  AAR: Kotlin API + libpassthru.so (C J2534 ABI), LICENSE
src/android.rs                     JNI glue (GPL)
src/session.rs                     pass-thru session server (GPL)
src/suite.rs                       the vehicle suite, shared with vcibridge-probe
```

### The app today (T-062, T-063)

The Kotlin side uses AGP + Kotlin + Jetpack Compose (Material 3, the tray's
dark palette), minSdk 26 and compileSdk 36. `./gradlew assembleDebug` in
`android/` runs `scripts/build_android.sh` automatically for both `:app`
(`libvcibridge.so`) and `:client` (`libpassthru.so`).

- `VciCore.kt`: the JNI surface: attach/detach, open/close, firmware,
  battery, last error, `serveSession` / `dropActiveSession` / active session
  queries, the suite and its checks, and profile lookup by Bluetooth name.
- `BtLink.kt`: the SPP socket and the socketpair relay, bytes only.
  `Os.shutdown` on teardown wakes blocked readers.
- `Link.kt`: the connection manager: one link per app, remembered adapter
  auto-connect (`ensureConnectedBlocking`), state as `StateFlow`s, and a
  battery poll every 5 s that pauses during a test or active client session.
- `PassThruService.kt` & `Consent.kt`: exported `IPassThruService` bound
  service, per-(package, SHA-256 signing cert) `ConsentActivity`,
  `SessionTakeoverActivity` when another app requests an already-busy VCI,
  and an adapter-selection resolution `PendingIntent` (`MainActivity` with
  `EXTRA_RETURN_ON_CONNECT`) that automatically returns `RESULT_OK` and
  finishes back to the requesting app as soon as an adapter connects.
- `LinkService.kt`: the `connectedDevice` foreground service and
  notification, with Disconnect.
- `ui/`: Adapter (status, paired, scan, allowed client apps), Vehicle test, Log.

The engine refuses to open when no adapter is attached on Android
(`engine::open`); it never probes the desktop manager's port there.

Build: Gradle, and `scripts/build_android.sh` (cargo-ndk) for the Rust core,
for `arm64-v8a` plus `x86_64` for the emulator. It writes
`dist/android/jniLibs/<abi>/libvcibridge.so`.

## Open questions

1. The namespace and the spec's name.
2. Whether to support J2534 v05.00 as well. Start with v04.04: it's what DAS
   uses and what `engine.rs` implements.
3. minSdk. API 26 is a reasonable floor; NDK AIDL isn't needed because of the
   fd design.
4. Distribution: sideload and F-Droid first (both fit GPL); Play Store later.
5. Whether to approach other VCI makers once the spec and SDK work.
6. OEM background killers (Xiaomi, Samsung) and the foreground service:
   test on more than the Pixel.
