//! Desktop notifications (project T-053) for things worth knowing while the
//! flyout is closed: an adapter connected or disconnected, the connection
//! manager stopped, a connect failed (also when DAS started it), or a tray
//! action failed.
//!
//!   macOS    UNUserNotificationCenter. Needs the app bundle
//!            (scripts/package_macos.sh); dev runs from target/ skip it.
//!   Windows  WinRT toasts under our own app ID, registered per user in
//!            HKCU\Software\Classes\AppUserModelId (no installer needed).

use crate::api::{arr, b, s};
use serde_json::Value;

/// Decides which state changes deserve a notification. The first poll only
/// records the state (no "connected" toast for an existing session).
#[derive(Default)]
pub struct Watch {
    primed: bool,
    reachable: bool,
    /// What's connected: adapter label, "Bench simulator", or "".
    connected: String,
    banner: String,
    error: String,
}

fn connected_label(st: &Value) -> String {
    match s(st, "mode") {
        "mock" => "Bench simulator".into(),
        "hardware" => arr(st, "adapters")
            .iter()
            .find(|a| b(a, "connected"))
            .map(|a| s(a, "label").to_string())
            .filter(|l| !l.is_empty())
            .unwrap_or_else(|| s(st, "active_label").to_string()),
        _ => String::new(),
    }
}

impl Watch {
    /// Feed the latest state; returns the (title, body) notifications due.
    pub fn update(&mut self, reachable: bool, st: Option<&Value>, error: Option<&str>) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let connected = if reachable { st.map(connected_label).unwrap_or_default() } else { String::new() };
        let banner = if reachable { st.map(|v| s(v, "status_banner").to_string()).unwrap_or_default() } else { String::new() };
        let error = error.unwrap_or("").to_string();
        if !self.primed {
            if st.is_some() || !reachable {
                *self = Watch { primed: true, reachable, connected, banner, error };
            }
            return out;
        }
        if self.reachable && !reachable {
            out.push((
                "Connection manager stopped".to_string(),
                "J2534 applications start it again when they need it.".to_string(),
            ));
        } else if reachable && connected != self.connected {
            if !connected.is_empty() {
                let mv = st.map(|v| crate::api::n(v, "vbatt_mv")).unwrap_or(0);
                let body = if mv > 0 {
                    format!("{:.1} V · ready for J2534 applications", mv as f32 / 1000.0)
                } else {
                    "Ready for J2534 applications".to_string()
                };
                out.push((format!("{connected} connected"), body));
            } else if !self.connected.is_empty() {
                out.push((format!("{} disconnected", self.connected), String::new()));
            }
        }
        if !banner.is_empty() && banner != self.banner {
            out.push(("Adapter problem".to_string(), banner.clone()));
        }
        if !error.is_empty() && error != self.error {
            out.push(("VCI Bridge".to_string(), error.clone()));
        }
        *self = Watch { primed: true, reachable, connected, banner, error };
        out
    }
}

// ------------------------------------------------------------------ macOS

#[cfg(target_os = "macos")]
mod imp {
    use block2::RcBlock;
    use objc2::runtime::Bool;
    use objc2_foundation::{NSBundle, NSError, NSString};
    use objc2_user_notifications::{
        UNAuthorizationOptions, UNMutableNotificationContent, UNNotificationRequest, UNUserNotificationCenter,
    };
    use std::sync::atomic::{AtomicU64, Ordering};

    /// UNUserNotificationCenter aborts outside an app bundle.
    fn bundled() -> bool {
        NSBundle::mainBundle().bundleIdentifier().is_some()
    }

    pub fn init() {
        if !bundled() {
            return;
        }
        let center = UNUserNotificationCenter::currentNotificationCenter();
        let done = RcBlock::new(|_granted: Bool, _err: *mut NSError| {});
        center.requestAuthorizationWithOptions_completionHandler(
            UNAuthorizationOptions::Alert | UNAuthorizationOptions::Sound,
            &done,
        );
    }

    pub fn send(title: &str, body: &str) {
        static N: AtomicU64 = AtomicU64::new(0);
        if !bundled() {
            return;
        }
        let content = UNMutableNotificationContent::new();
        content.setTitle(&NSString::from_str(title));
        content.setBody(&NSString::from_str(body));
        let id = NSString::from_str(&format!("vcibridge-{}", N.fetch_add(1, Ordering::Relaxed)));
        let req = UNNotificationRequest::requestWithIdentifier_content_trigger(&id, &content, None);
        UNUserNotificationCenter::currentNotificationCenter().addNotificationRequest_withCompletionHandler(&req, None);
    }
}

// ------------------------------------------------------------------ Windows

#[cfg(windows)]
mod imp {
    use std::os::windows::process::CommandExt;
    use std::path::PathBuf;

    const APP_ID: &str = "VCIBridge.Tray";
    const ICO: &[u8] = include_bytes!("../../scripts/vcibridge.ico");

    /// The largest PNG entry of our .ico (make_icons.py writes PNG entries).
    fn icon_png() -> Option<&'static [u8]> {
        let n = u16::from_le_bytes([ICO[4], ICO[5]]) as usize;
        (0..n)
            .filter_map(|i| {
                let e = &ICO[6 + 16 * i..6 + 16 * (i + 1)];
                let w = if e[0] == 0 { 256 } else { e[0] as u32 };
                let len = u32::from_le_bytes([e[8], e[9], e[10], e[11]]) as usize;
                let off = u32::from_le_bytes([e[12], e[13], e[14], e[15]]) as usize;
                ICO.get(off..off + len).map(|d| (w, d))
            })
            .max_by_key(|(w, _)| *w)
            .map(|(_, d)| d)
    }

    fn reg_add(key: &str, name: &str, value: &str) {
        let _ = std::process::Command::new("reg")
            .args(["add", key, "/v", name, "/t", "REG_SZ", "/d", value, "/f"])
            .creation_flags(0x0800_0000)
            .output();
    }

    /// Register our app ID so toasts say "VCI Bridge" with our icon.
    pub fn init() {
        let key = format!(r"HKCU\Software\Classes\AppUserModelId\{APP_ID}");
        reg_add(&key, "DisplayName", "VCI Bridge");
        if let (Some(dir), Some(png)) = (std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("VCI Bridge")), icon_png()) {
            let path = dir.join("vcibridge.png");
            if std::fs::create_dir_all(&dir).is_ok() && std::fs::write(&path, png).is_ok() {
                reg_add(&key, "IconUri", &path.display().to_string());
            }
        }
    }

    pub fn send(title: &str, body: &str) {
        let (title, body) = (title.to_string(), body.to_string());
        std::thread::spawn(move || {
            let mut t = tauri_winrt_notification::Toast::new(APP_ID).title(&title);
            if !body.is_empty() {
                t = t.text1(&body);
            }
            let _ = t.show();
        });
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod imp {
    pub fn init() {}
    pub fn send(_title: &str, _body: &str) {}
}

pub use imp::{init, send};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn st(mode: &str, connected: bool, banner: &str) -> Value {
        json!({"mode": mode, "status_banner": banner, "vbatt_mv": 12400, "active_label": "AP200",
               "adapters": [{"label": "AP200", "mac": "x", "connected": connected}]})
    }

    #[test]
    fn notifies_on_changes_only() {
        let mut w = Watch::default();
        // First poll: an existing session is not news.
        assert!(w.update(true, Some(&st("hardware", true, "")), None).is_empty());
        assert!(w.update(true, Some(&st("hardware", true, "")), None).is_empty());
        let n = w.update(true, Some(&st("disconnected", false, "")), None);
        assert_eq!(n, vec![("AP200 disconnected".to_string(), String::new())]);
        let n = w.update(true, Some(&st("hardware", true, "")), None);
        assert_eq!(n[0].0, "AP200 connected");
        assert!(n[0].1.starts_with("12.4 V"));
        // Manager gone: one notification, and no extra "disconnected".
        let n = w.update(false, Some(&st("hardware", true, "")), None);
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].0, "Connection manager stopped");
        assert!(w.update(true, Some(&st("disconnected", false, "")), None).is_empty());
        // A failed connect (banner) and a tray action error, once each.
        let n = w.update(true, Some(&st("disconnected", false, "no reply")), Some("manager: timed out"));
        assert_eq!(n.len(), 2);
        assert!(w.update(true, Some(&st("disconnected", false, "no reply")), Some("manager: timed out")).is_empty());
        let n = w.update(true, Some(&st("mock", false, "")), None);
        assert_eq!(n[0].0, "Bench simulator connected");
    }
}
