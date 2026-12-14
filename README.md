# VCI Bridge

**VCI Bridge** turns supported budget Bluetooth OBD-II adapters into standard
**SAE J2534-1 / J2534-2** pass-thru interfaces on **Windows**, **macOS**,
**Android**, and **Linux**.

Use the dongle you already own with standard J2534 diagnostic tools — such as
Mercedes DAS/Xentry, FORScan, Vediamo, DTS Monaco, PyJ2534, or Android apps
built on our Apache-2.0 pass-thru client SDK — without vendor subscriptions or
breakout cables for multiplexed OBD pins.

---

## Supported Adapters

All supported adapters share one Rust backend and connection manager, with
small capability-driven device profiles.

| Adapter | Transport | Status | Electronic Pin Mux (`J1962_PINS`) | CAN-FD (`0x8011`/`0x8012`) |
|---|---|---|---|---|
| **Autel MaxiSys AP200** | Bluetooth Classic SPP | ✅ Supported | ✅ 13-pin SPI crossbar | — (not present in hardware) |
| **Autel AP2500** | Bluetooth Classic SPP | ✅ Supported | ✅ 13-pin SPI crossbar | — (requires external CAN-FD module) |
| **Topdon TopScan** *(ArtiDiag VCI)* | Bluetooth Classic SPP | ✅ Supported | ✅ 13-pin mux (`4× CD4051` + dual CAN; tested on Android) | ⚠️ Experimental *(implemented; unverified on a live CAN-FD vehicle)* |
| **ThinkCar ThinkDiag** | Bluetooth Classic SPP | ⏸ Unsupported / on hold | — | — |

> **Proven on real vehicles:** tested end-to-end on Windows (DAS/Xentry,
> FORScan), macOS, and Android across CAN/ISO15765, K-line 5-baud/fast-init,
> live data, fault codes, coding, and electronic per-ECU K-line/CAN pin
> switching. **ECU flashing/reprogramming and CAN-FD have not yet been
> live-tested on vehicles.**

---

## Supported J2534 Protocols

- **SAE J2534-1 (`04.04`):** `CAN`, `ISO15765` (hardware ISO-TP + flow-control
  filters), `ISO9141` (5-baud & fast init + K-line checksum handling),
  `ISO14230` (KWP2000 5-baud and fast init), `J1850VPW`, `J1850PWM`.
- **SAE J2534-2 Capability Discovery & Pin-Switching:** `GET_DEVICE_INFO
  (0x800C)`, `GET_PROTOCOL_INFO (0x800D)` (live hardware capacities per
  adapter), and `*_PS` + `SET_CONFIG(J1962_PINS = 0x8001)` (`CAN_PS 0x8004`,
  `ISO15765_PS 0x8005`, `ISO9141_PS 0x8002`, `ISO14230_PS 0x8003`,
  `J1850VPW_PS 0x8000`, `J1850PWM_PS 0x8001`) on all three supported adapters.
- **Multi-Channel & Multi-Bus Engine:**
  - **Same-bus logical multiplexing:** up to 8 logical `ISO15765` / `CAN`
    channels share one physical MCU channel with per-channel RX demux queues,
    isolated `CLEAR_RX_BUFFER` / `CLEAR_MSG_FILTERS` / `Periodic` ownership,
    and automatic host-scheduled periodic overflow past AP200/AP2500's 5-entry
    MCU limit (keeping `TesterPresent` and diagnostic sessions alive across
    coexisting ECU channels).
  - **Silicon-gated multi-bus concurrency:** a single cooperative round-robin
    `RxScheduler` polls up to 3 active physical channels over one Bluetooth
    link with strict J1962 pin-overlap and transceiver-slot enforcement
    (including TopScan dual-CAN `CAN0` `6+14` + `CAN1` muxed pins).
- **Single-Wire & Fault-Tolerant CAN:** `SW_ISO15765_PS (0x8007)`,
  `SW_CAN_PS (0x8008)` (`SW_CAN_HS = 0x8000` / `SW_CAN_NS = 0x8001`),
  `FT_CAN_PS (0x800F)`, `FT_ISO15765_PS (0x8010)`.
- **CAN-FD *(experimental / unverified on a live vehicle)*:**
  `FD_CAN_PS (0x8011)` and `FD_ISO15765_PS (0x8012)` (plus data-phase rate and
  termination parameters) for TopScan's onboard `MCP2517FD`/`MCP2518FD`
  controller.

---

## Quick Install & Usage

### Windows (Windows 10 / 11)

Install using one of the packaged releases (or build from source with
`scripts/package_windows.sh`), then click **Rescan** in VCI Bridge to discover
and pair your Bluetooth VCI directly (or pair it first in Windows Bluetooth
settings):

1. **MSI installer:** run `VCI-Bridge-<version>-x64.msi` on 64-bit Windows
   (installs both 64-bit and 32-bit WOW64 drivers — DAS/Xentry and FORScan are
   32-bit) or `VCI-Bridge-<version>-x86.msi` on 32-bit Windows. Supports silent
   installs via `msiexec /i VCI-Bridge-<version>-x64.msi /qn`.
2. **Zip + reversible script:** unzip `VCI-Bridge-<version>-windows.zip` and
   run in an elevated PowerShell:
   ```powershell
   powershell -ExecutionPolicy Bypass -File windows_install.ps1
   # Undo and restore a previous installation:
   powershell -ExecutionPolicy Bypass -File windows_install.ps1 -Restore
   ```

Both register `VCI Bridge` under `HKLM\SOFTWARE\PassThruSupport.04.04` (64-bit
and 32-bit), configure DAS/Xentry and FORScan, and start the native tray app.
See [scripts/windows-install.md](scripts/windows-install.md) for manual
registration and Windows-VM bridging options.

### macOS

Build `VCI Bridge.app` with `scripts/package_macos.sh` (or download a release
zip), move `VCI Bridge.app` to Applications, and right-click → **Open** on the
first launch (ad-hoc signed). Allow Bluetooth access when prompted.

- Connects directly over native IOBluetooth RFCOMM — no `/dev/cu.*` serial port
  setup required.
- Launch `VCI Bridge.app` for the menu-bar tray app (`vcibridge-tray`) and
  background connection manager (`vcibridge-manager`).
- Pass `--listen-all` to `vcibridge-manager` (or enable **Listen on all
  interfaces** in Settings) to bridge a macOS-hosted Bluetooth adapter to a
  Windows VM over TCP (`:25340`).

### Android (Android 8.0+ / API 26+)

Build and install the VCI Bridge Android app from `android/`:

```sh
(cd android && ./gradlew :app:assembleDebug)
```

Grant Bluetooth permissions and select your paired VCI once in the app.
Third-party Android diagnostic apps can embed the **Apache-2.0 client SDK**
(`android/client/`, Kotlin API + `libpassthru.so` C J2534 ABI) and discover
VCI Bridge over `org.vcibridge.passthru.action.PASSTHRU_SERVICE`. VCI Bridge
manages per-app user consent, background auto-connect to your remembered VCI,
and session handover prompts. See [docs/ANDROID_PASSTHRU.md](docs/ANDROID_PASSTHRU.md)
and [android/spec/PROTOCOL.md](android/spec/PROTOCOL.md).

### Linux

Build from source and bind the adapter's SPP channel (`1`):

```sh
cargo build --release
sudo cp target/release/libvcibridge.so /usr/local/lib/
sudo rfcomm bind 0 <VCI-MAC> 1
VCIBRIDGE_PORT=/dev/rfcomm0 your-j2534-app
```

---

## Connection Manager & Native Tray

`vcibridge-manager` owns the single unified J2534 state machine (`engine.rs` +
`J2534RpcBackend`), holds the Bluetooth RFCOMM link open across rapid
`PassThruOpen`/`PassThruClose` cycles, sends idle `READ_VBATT` keepalives
(never overlapping active requests), serves J2534 clients over localhost
(`127.0.0.1:25340`), manages per-client presentation personas
(`standard-j2534-2`, `das-partj`, `openport-2.0`, `opentopscan-vendor`,
`true-hardware`), and provides an HTTP API and browser UI
(`http://127.0.0.1:25341`).

`vcibridge-tray` is the lightweight native menu-bar / system-tray UI (`egui` +
`tray-icon`) for Windows and macOS:
- **Adapters:** discover nearby Bluetooth VCIs (including unpaired adapters on
  Windows 11 via live Classic inquiry), switch between adapters, or use the
  built-in bench simulator (`--mock`).
- **Pins:** live OBD-II pin indicator and optional manual `J1962_PINS` override.
- **Settings:** capability-gated options persisted to `settings.json` (also
  configurable from the CLI via `vcibridge-manager config list|get|set`; see
  [docs/MANAGER_OPTIONS.md](docs/MANAGER_OPTIONS.md)), plus client persona
  selection and DAS `slave.ini` setup preview/apply in the web UI.
- **Log:** real-time RPC frame log for troubleshooting.

---

## Building & Testing from Source

Requires Rust `1.95+` (pinned in [rust-toolchain.toml](rust-toolchain.toml)).

```sh
cargo build --workspace --release   # driver library, manager, probe, native tray
cargo test --workspace              # unit, conformance, tray layout & synthetic wire fixture tests
cargo run --bin vcibridge-probe -- selftest
```

- **Packaging:** `scripts/package_macos.sh`, `scripts/package_windows.sh`
  (requires mingw targets + `wixl`), `scripts/build_android.sh` (requires
  `cargo-ndk` + Android NDK).
- **macOS CLT note:** if your macOS Command Line Tools linker fails on a newer
  SDK `.tbd` file, see [.cargo/config.toml.example](.cargo/config.toml.example).
- **Using from Python / ctypes:** see
  [examples/benz_j2534_probe.py](examples/benz_j2534_probe.py).

---

## Architecture & Technical Docs

```
Desktop J2534 app ─ C ABI ─▶ vcibridge (cdylib) ─▶ remote_session.rs ─▶ TCP :25340
                                                                            │
  vcibridge-tray ◀─ HTTP :25341 ─▶ vcibridge-manager (session.rs ─▶ engine.rs ─▶ J2534RpcBackend)

Android client app ─ libpassthru.so ─▶ AF_UNIX fd ─▶ session.rs ─▶ engine.rs ─▶ Kotlin BT SPP
```

| Document | Contents |
|---|---|
| [docs/ADAPTERS_AND_LINEAGE.md](docs/ADAPTERS_AND_LINEAGE.md) | Hardware, firmware lineage, profile differences, and safety guards across AP200, AP2500, and TopScan |
| [docs/WIRE_PROTOCOL.md](docs/WIRE_PROTOCOL.md) | J2534-RPC wire framing, CRC32-C, opcodes, and `J1962_PINS` matrix |
| [docs/ANDROID_PASSTHRU.md](docs/ANDROID_PASSTHRU.md) | Android pass-thru architecture, consent model, and reference app |
| [docs/MANAGER_OPTIONS.md](docs/MANAGER_OPTIONS.md) | `settings.json`, capability-gated options, HTTP API, and `config` CLI |
| [docs/protocols/](docs/protocols/README.md) | Diagnostic protocol reference tables (ISO 15765, KWP2000, UDS, OBD-II, J2534 notes) |
| [docs/REFERENCES.md](docs/REFERENCES.md) | Third-party reference provenance and non-redistribution policy |

---

## Feedback & Scope

Bug reports and user feedback are very welcome — please open an issue with your
OS, adapter model, diagnostic software, and relevant (scrubbed) logs.

Suggestions are also welcome, though **we do not plan to significantly change
the project's scope or architecture**. VCI Bridge is focused on providing a
reliable, shared-codebase SAE J2534 pass-thru driver, connection manager, and
Android pass-thru service for its supported Bluetooth VCI family rather than
becoming a full standalone scan tool or a sprawling per-adapter framework.

### Supporting New Adapters

- **Pull requests to support new adapters are welcome**, especially when they
  fit cleanly into the shared J2534-RPC backend and profile model.
- **Adapter support requests are also welcome** if you are willing to ship a
  **brand-new, unopened adapter** to the maintainer so we can capture initial
  setup and firmware updates and test using the trial license in the adapter's
  native app.
- **Testing bar:** we will not claim support for any adapter until it passes
  sufficient end-to-end testing on real hardware and vehicles.

---

## Disclaimer & License

Independent open-source project, not affiliated with or endorsed by Autel,
Topdon, or SAE International. It redistributes no vendor software, firmware, or
captured vehicle data and bypasses no manufacturer licensing — it speaks the
J2534 transport framing accepted by adapters you own. Use on vehicles you own,
at your own risk.

- **Driver, connection manager, tray app, and Android implementer app
  (`src/`, `tray/`, `j2534-spec/`, `android/app/`):** **GPL-3.0-or-later** —
  see [LICENSE](LICENSE).
- **Android pass-thru spec & client SDK (`android/spec/`, `android/client/`):**
  **Apache-2.0** so third-party Android diagnostic apps can embed the client
  SDK and communicate with VCI Bridge over IPC.

