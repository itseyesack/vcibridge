# Design: adapter-specific options in the connection manager

Options are capability-gated against `DeviceProfile`, never adapter-name
checks (`kind == ...`), so every supported adapter shares one code path.

## Problem

Settings are spread across 8 command-line flags, 13 `VCIBRIDGE_*`
environment variables, an in-memory pin override and a `last_adapter` file,
and the manager checks adapter *names* in five places (`kind == "topscan"`).
Each new adapter would add more of both.

## Three layers

### 1. Device facts: `DeviceProfile` (compiled in, never an option)

Wire ProtocolIDs, WriteMsgs header, checksum handling, five-baud style,
Bluetooth name hints. They change only with proof (a capture and an A/B
test, recorded in `project/FINDINGS.md`). The profile also declares
**capabilities**, which is all the manager and GUI may ask about an adapter:

| Capability | Meaning | AP200 / AP2500 | TopScan |
|---|---|---|---|
| `pin_mux` | electronic pin mux via `J1962_PINS` | yes (in-place `0xFFFF_0000` crossbar) | yes (`4× 4051` + dual `CAN0`/`CAN1`, `remux_reopens_channel`) |
| `firmware_status` | ReadVersion reports app vs bootloader | no | yes |
| `bt_hints` | names to find it in the paired list | `ap-cap`, `ap-25`, … | `jv11`, `topscan`, … |
| `label` | display name, error messages | "AP200" / "AP2500" | "TopScan" |

**Rule:** manager and GUI code never compare `kind` strings. They ask the
profile (`profile.pin_mux`, `profile.bt_hints`, …). `profile_for(kind)` is
the only place a kind string maps to anything.

### 2. Options: declared once in a schema

Each option is declared in one table (Rust) with:
- `key`, type, default, one-line description
- **scope**: `global`, `adapter` (per MAC), or `kind` (default for every
  adapter of that kind; a per-adapter value wins)
- **requires**: the capability needed (an option for an adapter without it
  isn't shown, accepted or applied)
- **overrides_app**: true if it changes what the J2534 application asked for
  (e.g. the pin override). These are shown with a warning, logged on every
  connect, and **session-only unless the user ticks "remember"**.

The HTTP API and the GUI are generated from the schema, so nothing
adapter-specific is hand-written in the GUI.

### 3. Settings: one file per user

| OS | Path |
|---|---|
| Windows | `%APPDATA%\VCI Bridge\settings.json` |
| macOS | `~/Library/Application Support/VCI Bridge/settings.json` |
| Linux | `~/.config/vcibridge/settings.json` |

```json
{
  "global":   { "auto_connect": true, "bind": "last_used", "rpc_trace": false,
                "listen_all": false },
  "last_adapter": "02:00:00:00:00:02",
  "kinds":    { "ap200": {} },
  "adapters": {
    "02:00:00:00:00:01": { "kind": "ap200",   "name": "AP200",   "auto_connect": true },
    "02:00:00:00:00:02": { "kind": "topscan", "name": "TopScan", "auto_connect": true }
  }
}
```

**Precedence:** command-line flag / environment variable, then per-adapter
value, then per-kind value, then profile default. Environment variables stay
for development, CI and `scripts/car_session.sh`; they're no longer the normal
way to configure anything.

## Boundaries

- **The DLL stays stateless.** It never reads `settings.json`. Behind the
  manager, the manager is the only authority and the DLL learns the adapter
  by ReadVersion detection. In direct mode it uses defaults plus env vars.
  (DLL-side settings that must exist, such as the daemon address, come from
  the J2534 registry entry written by `install-driver.ps1`, or an env var.)
- **Link policy isn't an option.** Keepalive, timeouts and request
  serialization are shared, proven behaviour (FINDINGS F-007, F-036). No
  per-adapter knobs for them.
- **Dangerous operations aren't options.** Firmware restore and anything in
  the TopScan `kind=2` class stay separate, guarded tools. The manager may
  *show* firmware status (read-only) for adapters with `firmware_status`.
- **Binding:** auto-connect uses one adapter (the env var, else
  `last_adapter`) and never silently switches. Switching is explicit (GUI
  connect-adapter), and that becomes `last_adapter`. Only a first run with
  nothing remembered tries the known adapters in turn.

## API

```
GET  /api/options                         schema + effective values for global and the active adapter
GET  /api/adapters/{mac}/options          effective values for one adapter
PUT  /api/options        {key: value}     global
PUT  /api/adapters/{mac}/options {key: value, "remember": bool}
```
Server-side validation against the schema (type, scope, `requires`).
`/api/pin-override` becomes a thin alias for the `pin_override` option.

## Mapping the current settings

| Today | Becomes |
|---|---|
| `--connect` | `global.auto_connect` (flag still overrides) |
| `--listen-all` | `global.listen_all` |
| `--pair` | stays an action, not an option |
| `--mock`, `--no-gui`, `--tray`, `--no-tray`, `--post-install`, `--stop-running` | stay flags (dev / UI / installer actions; `--no-tray`: started by the tray app) |
| `VCIBRIDGE_ADAPTER`, `last_adapter` file | `last_adapter` + `global.bind`; env var still overrides |
| `VCIBRIDGE_MAC`, `VCIBRIDGE_PORT`, `VCIBRIDGE_TOPSCAN_MAC`, `VCIBRIDGE_TOPSCAN_PORT` | adapter entries (MAC / transport); env vars kept as dev overrides |
| in-memory pin override | `adapters.<mac>.pin_override` (`requires: pin_mux`, `overrides_app`) |
| `VCIBRIDGE_LOG`, `VCIBRIDGE_RPC_TRACE`, `VCIBRIDGE_RFCOMM_TRACE` | `global.log_path`, `global.rpc_trace`, `global.rfcomm_trace` (manager); the DLL keeps reading env |
| `VCIBRIDGE_HTTP`, `VCIBRIDGE_GUI_URL` | `global.http_addr` |
| `VCIBRIDGE_DAEMON` | DLL side: registry/env (not the manager's settings) |
| `VCIBRIDGE_RX_PUMP` | stays an env-only developer kill switch |
| `VCIBRIDGE_SERIAL` | deprecated (the serial comes from the adapter) |

## Adapter-name checks to replace (`src/bin/manager.rs`)

| Where | Today | Becomes |
|---|---|---|
| `profile_for` | kind → profile | stays: the one allowed mapping |
| `connect_adapter` | `a.kind == "ap200"` port handling | transport from the adapter entry |
| `connect_win_rfcomm` | TopScan vs AP200 hints/label | `profile.bt_hints`, `profile.label` (both no pairing removal now) |
| `apply_pin_override_now` | `active_kind != "topscan"` | `profile.pin_mux` |
| `adapter_candidates` / `preferred_adapter` | AP200-first ordering | `last_adapter`, then first-run order from settings |

## Phases

1. **T-044 (done 2026-11-15):** capability checks. Replaced the kind
   checks above; added `label`; renamed `bootloader_status_check` →
   `firmware_status`; one shared `bt_name_matches`.
2. **T-045 (done 2026-11-15):** `settings.json` (`src/manager_settings.rs`),
   with precedence, migration of `last_adapter` and `~/.vcibridge/adapters.json`,
   and the pin override persisted per adapter (session-only unless
   `remember=1`). Adapters are stored as a list (with `mac`), not a map;
   capability strings are derived from the profile on load.
3. **T-046 (done 2026-11-15):** option schema (`OPTIONS` in
   `src/bin/manager.rs`) + `/api/options` endpoints and validation. Global
   values carry `overridden_by` when a flag/env var forces them.
4. **T-047 (done 2026-11-15):** Settings tab rendered from the schema;
   firmware status shown read-only; Pin Mux tab has "remember". The old
   `/api/pin-override` stays (now with `&remember=1`).
5. **T-048 (done 2026-11-16):** `vcibridge-manager config list [--json] |
   get <key> [--adapter <mac>] | set <key> <value> [--adapter <mac>]
   [--remember]`, for headless and WinRM use. Same schema and validation as
   `/api/options`; goes through a running manager's HTTP API (applies live,
   isn't overwritten), else edits settings.json.
