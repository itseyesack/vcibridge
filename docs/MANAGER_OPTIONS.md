# Connection Manager Options & Settings

`vcibridge-manager` manages adapter discovery, Bluetooth pairing/reconnection,
keepalives, the localhost J2534 RPC bridge (`127.0.0.1:25340`), and the HTTP
API / web UI (`http://127.0.0.1:25341`). All user-facing options are driven by
a single capability-gated schema rather than adapter-name checks.

---

## 1. Settings File (`settings.json`)

| Platform | Path |
|---|---|
| Windows | `%APPDATA%\VCI Bridge\settings.json` |
| macOS | `~/Library/Application Support/VCI Bridge/settings.json` |
| Linux | `~/.config/vcibridge/settings.json` |

Example structure:

```json
{
  "global": {
    "auto_connect": true,
    "bind": "last_used",
    "rpc_trace": false,
    "listen_all": false
  },
  "last_adapter": "AA:BB:CC:11:22:33",
  "adapters": [
    {
      "kind": "ap200",
      "name": "AP-DEMO00000001",
      "mac": "AA:BB:CC:11:22:33",
      "auto_connect": true
    },
    {
      "kind": "topscan",
      "name": "JV11DEMO00000001",
      "mac": "AA:BB:CC:44:55:66",
      "auto_connect": true
    }
  ]
}
```

**Precedence:** CLI flags / environment variables override per-adapter values,
which override global defaults. If a CLI flag or environment variable forces a
setting, `/api/options` reports `overridden_by` so the UI shows it as
read-only.

---

## 2. Capability-Gated Options

Adapter options depend on capabilities declared in each adapter's compiled
`DeviceProfile`:

| Capability | Meaning | AP200 / AP2500 | TopScan |
|---|---|---|---|
| `pin_mux` | Electronic pin multiplexer (`SET_CONFIG J1962_PINS`) | Yes (in-place `0xFFFF_0000` crossbar) | Yes (`4× CD4051` + dual CAN, reopens as `*_PS` on re-mux) |
| `firmware_status` | `ReadVersion` distinguishes app vs bootloader mode | No | Yes |
| `bt_hints` | Bluetooth name prefixes/substrings used for discovery | `^ap-`, `^ap-25`, `autel`, `ap200`, `maxiflash` | `^jv11`, `topscan`, `artidiag` |

### Global Options
- `auto_connect` (`bool`): connect the bound adapter when the manager starts.
- `bind` (`"last_used"` or adapter MAC): which adapter auto-connect targets.
  Switching adapters in the tray/UI updates `last_adapter`.
- `rpc_trace` (`bool`): log every RPC frame (requires manager restart).
- `listen_all` (`bool`): bind the RPC bridge on `0.0.0.0:25340` so a Windows
  VM or another host on the LAN can use a locally connected Bluetooth adapter
  (requires manager restart).

### Per-Adapter Options
- `auto_connect` (`bool`): whether this adapter is a candidate on first-run
  discovery when nothing is bound yet.
- `pin_override` (`pins`, requires `pin_mux`, marked `overrides_app`):
  overrides the OBD-II pin pair requested by the J2534 application.
  Session-only by default; pass `"remember": true` (or `--remember` in CLI) to
  persist across reconnects.

---

## 3. CLI (`vcibridge-manager config`)

Manage options from a terminal without editing JSON by hand. If a manager is
already running, commands apply live over its HTTP API; otherwise they update
`settings.json` offline with identical validation:

```sh
vcibridge-manager config list [--json]
vcibridge-manager config get <key> [--adapter <mac>]
vcibridge-manager config set <key> <value> [--adapter <mac>] [--remember]
```

## 4. HTTP API

```
GET  /api/status
GET  /api/options
GET  /api/adapters/{mac}/options
PUT  /api/options                      { "<key>": <value> }
PUT  /api/adapters/{mac}/options       { "<key>": <value>, "remember": bool }
```

## 5. Key Environment Variables & Flags

| Flag / Variable | Purpose |
|---|---|
| `--connect`, `--listen-all`, `--rpc-trace` | Override global `settings.json` options for this run |
| `--mock` | Run against the built-in simulated bench ECU |
| `--tray` / `--no-tray` | Start or suppress the companion native tray app (`vcibridge-tray`) |
| `--launch-at-login on\|off` | Toggle OS login startup (`LaunchAgent` on macOS, `HKCU\...\Run` on Windows) |
| `VCIBRIDGE_ADAPTER=<kind\|MAC>` | Override which adapter the manager connects to |
| `VCIBRIDGE_DAEMON=<host:port>` | DLL-side address of a remote `vcibridge-manager` (default `127.0.0.1:25340`) |
| `VCIBRIDGE_PORT=<path>` | Direct serial/RFCOMM port override when running without the manager |
| `VCIBRIDGE_LOG=<path>`, `VCIBRIDGE_RPC_TRACE=1`, `VCIBRIDGE_RFCOMM_TRACE=1` | Diagnostic logging for troubleshooting |

Link policy (3 s idle keepalive, timeouts, request serialization) and firmware
command safety guards (`kind == 2`, `0x10002`–`0x10004`) are non-configurable
built-in invariants.
