//! Tray-only preferences (how the flyout behaves), next to the manager's
//! settings.json but in their own file: the manager never reads them.
//!
//!   Windows  %APPDATA%\VCI Bridge\tray.json
//!   macOS    ~/Library/Application Support/VCI Bridge/tray.json
//!   Linux    ~/.config/vcibridge/tray.json

use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Clone, Default)]
pub struct Prefs {
    /// Hide the flyout when another window gets focus (it keeps its place).
    /// Off by default: the flyout stays open until the tray icon or Esc.
    pub hide_on_blur: bool,
    /// Launch at login: read from (and written to) the OS entry, never
    /// stored here (see autostart.rs).
    pub launch_at_login: bool,
    /// Desktop notifications while the flyout is closed (default on).
    pub notifications: bool,
    /// Show advanced controls (ECU probes, serial port, RPC trace, profile tools).
    /// Off by default (Basic mode).
    pub advanced_mode: bool,
}

fn path() -> Option<PathBuf> {
    let dir = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?).join("VCI Bridge")
    } else if cfg!(target_os = "macos") {
        PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support/VCI Bridge")
    } else {
        PathBuf::from(std::env::var_os("HOME")?).join(".config/vcibridge")
    };
    Some(dir.join("tray.json"))
}

impl Prefs {
    pub fn load() -> Self {
        let v: Value = path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Value::Null);
        Prefs {
            hide_on_blur: v.get("hide_on_blur").and_then(Value::as_bool).unwrap_or(false),
            launch_at_login: crate::autostart::is_enabled(),
            notifications: v.get("notifications").and_then(Value::as_bool).unwrap_or(true),
            advanced_mode: v.get("advanced_mode").and_then(Value::as_bool).unwrap_or(false),
        }
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(d) = p.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let body = serde_json::to_string_pretty(&json!({
            "hide_on_blur": self.hide_on_blur,
            "notifications": self.notifications,
            "advanced_mode": self.advanced_mode,
        }))
        .unwrap_or_default();
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, body).is_ok() {
            let _ = std::fs::rename(&tmp, &p);
        }
    }
}
