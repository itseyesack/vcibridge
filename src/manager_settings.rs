//! Per-user connection-manager settings (`docs/MANAGER_OPTIONS.md`).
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

// ---------------------------------------------------------------- JSON

#[derive(Debug, Clone, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(String, Json)>),
}

impl Json {
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Json::Obj(kv) => kv.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Json::Str(s) => Some(s),
            _ => None,
        }
    }
    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Json::Bool(b) => Some(*b),
            _ => None,
        }
    }
    pub fn as_u64(&self) -> Option<u64> {
        match self {
            Json::Num(n) if *n >= 0.0 => Some(*n as u64),
            _ => None,
        }
    }

    fn write(&self, out: &mut String, indent: usize) {
        let pad = |n: usize| "  ".repeat(n);
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Json::Num(n) => {
                if n.fract() == 0.0 && n.abs() < 9.0e15 {
                    out.push_str(&format!("{}", *n as i64));
                } else {
                    out.push_str(&format!("{n}"));
                }
            }
            Json::Str(s) => write_str(out, s),
            Json::Arr(v) if v.is_empty() => out.push_str("[]"),
            Json::Arr(v) => {
                out.push_str("[\n");
                for (i, x) in v.iter().enumerate() {
                    out.push_str(&pad(indent + 1));
                    x.write(out, indent + 1);
                    out.push_str(if i + 1 < v.len() { ",\n" } else { "\n" });
                }
                out.push_str(&pad(indent));
                out.push(']');
            }
            Json::Obj(kv) if kv.is_empty() => out.push_str("{}"),
            Json::Obj(kv) => {
                out.push_str("{\n");
                for (i, (k, x)) in kv.iter().enumerate() {
                    out.push_str(&pad(indent + 1));
                    write_str(out, k);
                    out.push_str(": ");
                    x.write(out, indent + 1);
                    out.push_str(if i + 1 < kv.len() { ",\n" } else { "\n" });
                }
                out.push_str(&pad(indent));
                out.push('}');
            }
        }
    }

    pub fn to_pretty(&self) -> String {
        let mut s = String::new();
        self.write(&mut s, 0);
        s.push('\n');
        s
    }
}

fn write_str(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
}

/// Parse a JSON document. Returns `None` on any syntax error.
pub fn parse(text: &str) -> Option<Json> {
    let mut p = Parser { s: text.as_bytes(), i: 0 };
    let v = p.value()?;
    p.ws();
    (p.i == p.s.len()).then_some(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && self.s[self.i].is_ascii_whitespace() {
            self.i += 1;
        }
    }
    fn eat(&mut self, lit: &str) -> bool {
        if self.s[self.i..].starts_with(lit.as_bytes()) {
            self.i += lit.len();
            true
        } else {
            false
        }
    }
    fn value(&mut self) -> Option<Json> {
        self.ws();
        match *self.s.get(self.i)? {
            b'n' => self.eat("null").then_some(Json::Null),
            b't' => self.eat("true").then_some(Json::Bool(true)),
            b'f' => self.eat("false").then_some(Json::Bool(false)),
            b'"' => self.string().map(Json::Str),
            b'[' => {
                self.i += 1;
                let mut v = Vec::new();
                self.ws();
                if self.eat("]") {
                    return Some(Json::Arr(v));
                }
                loop {
                    v.push(self.value()?);
                    self.ws();
                    if self.eat(",") {
                        continue;
                    }
                    return self.eat("]").then_some(Json::Arr(v));
                }
            }
            b'{' => {
                self.i += 1;
                let mut kv = Vec::new();
                self.ws();
                if self.eat("}") {
                    return Some(Json::Obj(kv));
                }
                loop {
                    self.ws();
                    let k = self.string()?;
                    self.ws();
                    if !self.eat(":") {
                        return None;
                    }
                    kv.push((k, self.value()?));
                    self.ws();
                    if self.eat(",") {
                        continue;
                    }
                    return self.eat("}").then_some(Json::Obj(kv));
                }
            }
            _ => {
                let start = self.i;
                while self.i < self.s.len() && b"+-0123456789.eE".contains(&self.s[self.i]) {
                    self.i += 1;
                }
                std::str::from_utf8(&self.s[start..self.i]).ok()?.parse().ok().map(Json::Num)
            }
        }
    }
    fn string(&mut self) -> Option<String> {
        if !self.eat("\"") {
            return None;
        }
        let mut out = String::new();
        loop {
            let c = *self.s.get(self.i)?;
            self.i += 1;
            match c {
                b'"' => return Some(out),
                b'\\' => {
                    let e = *self.s.get(self.i)?;
                    self.i += 1;
                    match e {
                        b'"' => out.push('"'),
                        b'\\' => out.push('\\'),
                        b'/' => out.push('/'),
                        b'n' => out.push('\n'),
                        b'r' => out.push('\r'),
                        b't' => out.push('\t'),
                        b'b' => out.push('\u{8}'),
                        b'f' => out.push('\u{c}'),
                        b'u' => {
                            let hex = std::str::from_utf8(self.s.get(self.i..self.i + 4)?).ok()?;
                            self.i += 4;
                            out.push(char::from_u32(u32::from_str_radix(hex, 16).ok()?)?);
                        }
                        _ => return None,
                    }
                }
                _ => {
                    // Copy the full UTF-8 sequence starting at this byte.
                    let start = self.i - 1;
                    let len = match c {
                        0x00..=0x7F => 1,
                        0xC0..=0xDF => 2,
                        0xE0..=0xEF => 3,
                        _ => 4,
                    };
                    let chunk = std::str::from_utf8(self.s.get(start..start + len)?).ok()?;
                    out.push_str(chunk);
                    self.i = start + len;
                }
            }
        }
    }
}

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
    /// The most recently connected adapter (MAC).
    pub last_adapter: Option<String>,
    /// Per-kind defaults. Reserved: no per-kind options yet; kept as written.
    pub kinds: Json,
    pub adapters: Vec<AdapterRecord>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            auto_connect: false,
            bind: "last_used".into(),
            rpc_trace: false,
            listen_all: false,
            last_adapter: None,
            kinds: Json::Obj(Vec::new()),
            adapters: Vec::new(),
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
        Json::Obj(vec![
            ("version".into(), Json::Num(1.0)),
            (
                "global".into(),
                Json::Obj(vec![
                    ("auto_connect".into(), Json::Bool(self.auto_connect)),
                    ("bind".into(), st(&self.bind)),
                    ("rpc_trace".into(), Json::Bool(self.rpc_trace)),
                    ("listen_all".into(), Json::Bool(self.listen_all)),
                ]),
            ),
            (
                "last_adapter".into(),
                self.last_adapter.as_deref().map(st).unwrap_or(Json::Null),
            ),
            ("kinds".into(), self.kinds.clone()),
            ("adapters".into(), Json::Arr(adapters)),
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
}

/// `aa-bb-cc-…` and `AA:BB:CC:…` compare equal.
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
        s.last_adapter = Some("AA:BB:CC:44:55:66".into());
        s.adapters.push(AdapterRecord {
            kind: "ap200".into(),
            name: "AP-DEMO00000001".into(),
            mac: "aa-bb-cc-11-22-33".into(),
            auto_connect: true,
            pin_override: Some(0x070F),
            fw_state: "application".into(),
            ..Default::default()
        });
        let back = Settings::from_json(&parse(&s.to_json().to_pretty()).unwrap());
        assert_eq!(back, s);
        assert_eq!(back.adapter("AA:BB:CC:11:22:33").unwrap().pin_override, Some(0x070F));
        // Missing fields fall back to defaults; a missing adapter auto_connect means true.
        let partial = Settings::from_json(&parse(r#"{"adapters":[{"kind":"topscan","mac":"x"}]}"#).unwrap());
        assert_eq!(partial.bind, "last_used");
        assert!(partial.adapters[0].auto_connect);
        assert_eq!(partial.adapters[0].pin_override, None);
        assert_eq!(partial.adapters[0].fw_state, "");
    }
}
