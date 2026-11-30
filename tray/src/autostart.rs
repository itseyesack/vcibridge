//! "Launch at login" for the tray app (off by default, user decision
//! 2026-11-15). The OS entry itself is the setting, so the toggle always
//! shows what will really happen at the next login:
//!
//!   macOS    ~/Library/LaunchAgents/com.vcibridge.tray.plist
//!   Windows  HKCU\Software\Microsoft\Windows\CurrentVersion\Run  "VCI Bridge"
//!   Linux    ~/.config/autostart/vcibridge-tray.desktop
//!
//! Not needed for J2534 use: applications load the DLL, which starts the
//! manager, which starts the tray.

use std::path::PathBuf;

#[cfg(target_os = "macos")]
const LABEL: &str = "com.vcibridge.tray";
#[cfg(windows)]
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const RUN_VALUE: &str = "VCI Bridge";

fn exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("can't find the tray executable: {e}"))
}

#[cfg(not(windows))]
fn entry_path() -> Option<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME")?);
    #[cfg(target_os = "macos")]
    return Some(home.join("Library/LaunchAgents").join(format!("{LABEL}.plist")));
    #[cfg(not(target_os = "macos"))]
    return Some(home.join(".config/autostart/vcibridge-tray.desktop"));
}

pub fn is_enabled() -> bool {
    #[cfg(windows)]
    {
        reg(&["query", RUN_KEY, "/v", RUN_VALUE]).is_ok()
    }
    #[cfg(not(windows))]
    {
        entry_path().is_some_and(|p| p.exists())
    }
}

pub fn set(enable: bool) -> Result<(), String> {
    #[cfg(windows)]
    {
        if enable {
            let cmd = format!("\"{}\"", exe()?.display());
            reg(&["add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &cmd, "/f"])
        } else {
            reg(&["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
        }
    }
    #[cfg(not(windows))]
    {
        let path = entry_path().ok_or("no home directory")?;
        if !enable {
            return match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(format!("can't remove {}: {e}", path.display())),
            };
        }
        let exe = exe()?;
        let exe = exe.display().to_string();
        #[cfg(target_os = "macos")]
        let body = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#,
            xml_escape(&exe)
        );
        #[cfg(not(target_os = "macos"))]
        let body = format!(
            "[Desktop Entry]\nType=Application\nName=VCI Bridge\nExec=\"{exe}\"\nX-GNOME-Autostart-enabled=true\n"
        );
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("can't create {}: {e}", d.display()))?;
        }
        std::fs::write(&path, body).map_err(|e| format!("can't write {}: {e}", path.display()))
    }
}

#[cfg(target_os = "macos")]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

#[cfg(windows)]
fn reg(args: &[&str]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("reg")
        .args(args)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: no console flash
        .output()
        .map_err(|e| format!("reg: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}
