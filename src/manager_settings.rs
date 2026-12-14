//! Per-user connection-manager settings (docs/MANAGER_OPTIONS.md, T-045).
//!
//! Manager-only: included by `src/bin/manager.rs` via `#[path]`, never by the
//! library, so the J2534 DLL stays stateless. A tiny JSON reader/writer keeps
//! the crate free of extra dependencies.
//!
//! File: Windows `%APPDATA%\VCI Bridge\settings.json`, macOS
//! `~/Library/Application Support/VCI Bridge/settings.json`, else
//! `~/.config/vcibridge/settings.json`.
//!
//! Precedence (applied by the manager): command-line flag / environment
//! variable > per-adapter value > per-kind value > profile default.

use std::path::PathBuf;
pub use vcibridge::json::{parse, Json};

// ------------------------------------------------------------- settings

/// One known adapter: inventory facts plus its per-adapter options.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AdapterRecord {
    pub kind: String,
    pub name: String,
    pub mac: String,
    pub port: String,
    pub fw: String,
    pub serial: String,
    pub caps: String,
    pub last_seen_ms: u64,
    /// Option: include in auto-connect (default true).
    pub auto_connect: bool,
    /// Option (requires `pin_mux`, overrides the application): a remembered
    /// J1962_PINS lock. Only stored when the user asked to remember it.
    pub pin_override: Option<u32>,
    /// Last verified firmware state for adapters with `firmware_status`
    /// ("application" / "bootloader"; empty = never checked). Read-only
    /// information from the last connect, shown while disconnected.
    pub fw_state: String,
}

/// One tracked client application (discovered via `/api/clients/resolve` or
/// manually configured with a persona override).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClientRecord {
    /// Stable client key: rule id (e.g. `"mercedes-das"`) or exe/package name.
    pub key: String,
    /// Human-readable label shown in the UI.
    pub label: String,
    /// Manual persona override ID (`None` = follow `auto_match_clients` / default).
    pub persona: Option<String>,
    pub last_seen_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Settings {
    /// Global: connect at startup (the `--connect` flag also turns it on).
    pub auto_connect: bool,
    /// Global: `"last_used"` (default) or a fixed adapter MAC.
    pub bind: String,
    /// Global: RPC frame tracing (the `VCIBRIDGE_RPC_TRACE` env var also turns it on).
    pub rpc_trace: bool,
    /// Global: listen on all interfaces (the `--listen-all` flag also turns it on).
    pub listen_all: bool,
    /// Global: automatically match known diagnostic clients to their recommended
    /// compatibility persona (default true; when false, all clients receive
    /// strict `standard-j2534-2` unless manually overridden).
    pub auto_match_clients: bool,
    /// The most recently connected adapter (MAC).
    pub last_adapter: Option<String>,
    /// Per-kind defaults. Reserved: no per-kind options yet; kept as written.
    pub kinds: Json,
    pub adapters: Vec<AdapterRecord>,
    /// Discovered clients and per-client persona overrides.
    pub clients: Vec<ClientRecord>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            auto_connect: false,
            bind: "last_used".into(),
            rpc_trace: false,
            listen_all: false,
            auto_match_clients: true,
            last_adapter: None,
            kinds: Json::Obj(Vec::new()),
            adapters: Vec::new(),
            clients: Vec::new(),
        }
    }
}

/// The per-user settings directory (see the module docs).
pub fn settings_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join("VCI Bridge"));
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support/VCI Bridge"));
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/vcibridge"));
    base
}

pub fn settings_path() -> Option<PathBuf> {
    settings_dir().map(|d| d.join("settings.json"))
}

fn parse_pins(v: Option<&Json>) -> Option<u32> {
    match v? {
        Json::Str(s) => u32::from_str_radix(s.trim_start_matches("0x"), 16).ok(),
        Json::Num(n) => Some(*n as u32),
        _ => None,
    }
}

impl Settings {
    pub fn from_json(j: &Json) -> Settings {
        let mut s = Settings::default();
        if let Some(g) = j.get("global") {
            s.auto_connect = g.get("auto_connect").and_then(Json::as_bool).unwrap_or(s.auto_connect);
            s.bind = g.get("bind").and_then(Json::as_str).unwrap_or(&s.bind).to_string();
            s.rpc_trace = g.get("rpc_trace").and_then(Json::as_bool).unwrap_or(false);
            s.listen_all = g.get("listen_all").and_then(Json::as_bool).unwrap_or(false);
            s.auto_match_clients = g
                .get("auto_match_clients")
                .and_then(Json::as_bool)
                .unwrap_or(true);
        }
        s.last_adapter = j.get("last_adapter").and_then(Json::as_str).map(str::to_string);
        if let Some(k) = j.get("kinds") {
            s.kinds = k.clone();
        }
        if let Some(Json::Arr(list)) = j.get("adapters") {
            for a in list {
                let f = |k: &str| a.get(k).and_then(Json::as_str).unwrap_or("").to_string();
                s.adapters.push(AdapterRecord {
                    kind: f("kind"),
                    name: f("name"),
                    mac: f("mac"),
                    port: f("port"),
                    fw: f("fw"),
                    serial: f("serial"),
                    caps: f("caps"),
                    last_seen_ms: a.get("last_seen").and_then(Json::as_u64).unwrap_or(0),
                    auto_connect: a.get("auto_connect").and_then(Json::as_bool).unwrap_or(true),
                    pin_override: parse_pins(a.get("pin_override")),
                    fw_state: f("fw_state"),
                });
            }
        }
        if let Some(Json::Arr(list)) = j.get("clients") {
            for c in list {
                let key = c.get("key").and_then(Json::as_str).unwrap_or("").to_string();
                if key.is_empty() {
                    continue;
                }
                let label = c
                    .get("label")
                    .and_then(Json::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&key)
                    .to_string();
                let persona = c
                    .get("persona")
                    .and_then(Json::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);
                let last_seen_ms = c.get("last_seen").and_then(Json::as_u64).unwrap_or(0);
                s.clients.push(ClientRecord {
                    key,
                    label,
                    persona,
                    last_seen_ms,
                });
            }
        }
        s
    }

    pub fn to_json(&self) -> Json {
        let st = |v: &str| Json::Str(v.to_string());
        let adapters = self
            .adapters
            .iter()
            .map(|a| {
                Json::Obj(vec![
                    ("kind".into(), st(&a.kind)),
                    ("name".into(), st(&a.name)),
                    ("mac".into(), st(&a.mac)),
                    ("port".into(), st(&a.port)),
                    ("fw".into(), st(&a.fw)),
                    ("serial".into(), st(&a.serial)),
                    ("caps".into(), st(&a.caps)),
                    ("last_seen".into(), Json::Num(a.last_seen_ms as f64)),
                    ("auto_connect".into(), Json::Bool(a.auto_connect)),
                    (
                        "pin_override".into(),
                        a.pin_override.map(|p| Json::Str(format!("0x{p:04X}"))).unwrap_or(Json::Null),
                    ),
                    ("fw_state".into(), st(&a.fw_state)),
                ])
            })
            .collect();
        let clients = self
            .clients
            .iter()
            .map(|c| {
                Json::Obj(vec![
                    ("key".into(), st(&c.key)),
                    ("label".into(), st(&c.label)),
                    (
                        "persona".into(),
                        c.persona.as_deref().map(st).unwrap_or(Json::Null),
                    ),
                    ("last_seen".into(), Json::Num(c.last_seen_ms as f64)),
                ])
            })
            .collect();
        Json::Obj(vec![
            ("version".into(), Json::Num(1.0)),
            (
                "global".into(),
                Json::Obj(vec![
                    ("auto_connect".into(), Json::Bool(self.auto_connect)),
                    ("bind".into(), st(&self.bind)),
                    ("rpc_trace".into(), Json::Bool(self.rpc_trace)),
                    ("listen_all".into(), Json::Bool(self.listen_all)),
                    ("auto_match_clients".into(), Json::Bool(self.auto_match_clients)),
                ]),
            ),
            (
                "last_adapter".into(),
                self.last_adapter.as_deref().map(st).unwrap_or(Json::Null),
            ),
            ("kinds".into(), self.kinds.clone()),
            ("adapters".into(), Json::Arr(adapters)),
            ("clients".into(), Json::Arr(clients)),
        ])
    }

    /// Load `settings.json`; if it doesn't exist yet, build it from the
    /// legacy files via `legacy()` (adapter inventory + last adapter) and
    /// write it. A file that fails to parse is kept aside as `.bad` and
    /// defaults are used, so a hand-edit mistake never stops the manager.
    pub fn load_or_migrate(legacy: impl FnOnce() -> (Vec<AdapterRecord>, Option<String>)) -> (Settings, bool) {
        let Some(path) = settings_path() else {
            return (Settings::default(), false);
        };
        match std::fs::read_to_string(&path) {
            Ok(text) => match parse(&text) {
                Some(j) => (Settings::from_json(&j), false),
                None => {
                    let _ = std::fs::rename(&path, path.with_extension("json.bad"));
                    (Settings::default(), false)
                }
            },
            Err(_) => {
                let (adapters, last) = legacy();
                let s = Settings { adapters, last_adapter: last, ..Settings::default() };
                s.save();
                (s, true)
            }
        }
    }

    pub fn save(&self) {
        if let Some(path) = settings_path() {
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            // Write-then-rename so a crash never leaves a half-written file.
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, self.to_json().to_pretty()).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }

    pub fn adapter_mut(&mut self, mac: &str) -> Option<&mut AdapterRecord> {
        let want = mac_norm(mac);
        self.adapters.iter_mut().find(|a| !a.mac.is_empty() && mac_norm(&a.mac) == want)
    }

    pub fn adapter(&self, mac: &str) -> Option<&AdapterRecord> {
        let want = mac_norm(mac);
        self.adapters.iter().find(|a| !a.mac.is_empty() && mac_norm(&a.mac) == want)
    }

    pub fn client(&self, key: &str) -> Option<&ClientRecord> {
        self.clients
            .iter()
            .find(|c| c.key.eq_ignore_ascii_case(key))
    }

    pub fn upsert_client(&mut self, key: &str, label: &str, now_ms: u64) -> &mut ClientRecord {
        if let Some(pos) = self
            .clients
            .iter()
            .position(|c| c.key.eq_ignore_ascii_case(key))
        {
            let c = &mut self.clients[pos];
            if !label.is_empty() {
                c.label = label.to_string();
            }
            if now_ms > 0 {
                c.last_seen_ms = now_ms;
            }
            return &mut self.clients[pos];
        }
        self.clients.push(ClientRecord {
            key: key.to_string(),
            label: if label.is_empty() {
                key.to_string()
            } else {
                label.to_string()
            },
            persona: None,
            last_seen_ms: now_ms,
        });
        self.clients.last_mut().unwrap()
    }
}

/// `90-e2-fc-…` and `90:E2:FC:…` compare equal.
pub fn mac_norm(mac: &str) -> String {
    mac.replace('-', ":").to_ascii_uppercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_roundtrip() {
        let text = r#"{"a": [1, 2.5, true, null, "x\"yé"], "b": {}, "c": []}"#;
        let j = parse(text).unwrap();
        assert_eq!(parse(&j.to_pretty()).unwrap(), j);
        assert_eq!(j.get("a").unwrap(), &Json::Arr(vec![
            Json::Num(1.0), Json::Num(2.5), Json::Bool(true), Json::Null, Json::Str("x\"yé".into())
        ]));
        assert!(parse("{\"a\":}").is_none());
        assert!(parse("[1,2] x").is_none());
    }

    #[test]
    fn settings_roundtrip_and_defaults() {
        let mut s = Settings::default();
        s.auto_connect = true;
        s.auto_match_clients = false;
        s.last_adapter = Some("02:00:00:00:00:02".into());
        s.clients.push(ClientRecord {
            key: "mercedes-das".into(),
            label: "Mercedes DAS / Xentry".into(),
            persona: Some("das-partj".into()),
            last_seen_ms: 123456,
        });
        s.adapters.push(AdapterRecord {
            kind: "ap200".into(),
            name: "AP-000000000001".into(),
            mac: "02-00-00-00-00-01".into(),
            auto_connect: true,
            pin_override: Some(0x070F),
            fw_state: "application".into(),
            ..Default::default()
        });
        let back = Settings::from_json(&parse(&s.to_json().to_pretty()).unwrap());
        assert_eq!(back, s);
        assert_eq!(back.adapter("02:00:00:00:00:01").unwrap().pin_override, Some(0x070F));
        // Missing fields fall back to defaults; a missing adapter auto_connect means true.
        let partial = Settings::from_json(&parse(r#"{"adapters":[{"kind":"topscan","mac":"x"}]}"#).unwrap());
        assert_eq!(partial.bind, "last_used");
        assert!(partial.adapters[0].auto_connect);
        assert_eq!(partial.adapters[0].pin_override, None);
        assert_eq!(partial.adapters[0].fw_state, "");
    }
}
