//! Talking to vcibridge-manager: a tiny HTTP/1.1 client (the manager closes
//! every connection, so "read to EOF" is the whole protocol), the shared
//! state the UI reads, a background status poller and fire-and-forget
//! actions. Nothing here touches the UI thread except `ctx.request_repaint()`.

use serde_json::Value;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Manager HTTP address (host:port), from `VCIBRIDGE_GUI_URL` or the default.
pub fn manager_addr() -> String {
    std::env::var("VCIBRIDGE_GUI_URL")
        .ok()
        .map(|u| u.trim_start_matches("http://").trim_end_matches('/').to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "127.0.0.1:25341".into())
}

/// One request. Returns (status code, body).
pub fn request(addr: &str, method: &str, path: &str, body: Option<&str>, timeout: Duration) -> Result<(u16, String), String> {
    let sa: SocketAddr = addr
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("bad manager address")?;
    let mut s = TcpStream::connect_timeout(&sa, Duration::from_millis(800)).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(timeout)).ok();
    s.set_write_timeout(Some(Duration::from_secs(2))).ok();
    let body = body.unwrap_or("");
    // One write: the manager reads the request with a single read() call.
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&buf);
    let (head, body) = text.split_once("\r\n\r\n").ok_or("malformed reply")?;
    let code = head
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or("malformed status line")?;
    Ok((code, body.to_string()))
}

/// What the UI shows. Written by the poller and action threads.
#[derive(Default)]
pub struct Shared {
    /// Last good /api/status.
    pub status: Option<Value>,
    /// The manager answered recently.
    pub reachable: bool,
    /// Last /api/options (Settings drawer / adapter options).
    pub options: Option<Value>,
    /// Last /api/clients (Clients tab & Client detail drawer).
    pub clients: Option<Value>,
    /// Last /api/clients/<id>/generate-config preview/apply result.
    pub client_config: Option<Value>,
    /// Non-error info toast shown in the client drawer (e.g. "Updated", "Restored").
    pub client_notice: Option<String>,
    /// A long action in flight ("Connecting…"); polls failing meanwhile are expected.
    pub busy: Option<String>,
    /// Incremented on every new long action or Cancel so stale replies are ignored.
    pub busy_gen: u64,
    /// Last action error, shown until dismissed or superseded by success.
    pub error: Option<String>,
    /// Whether raw technical error text is expanded behind the `(i)` toggle.
    pub error_details: bool,
    /// Last POST action `(path, busy_msg)` so the UI can offer a Retry button.
    pub last_post: Option<(String, Option<String>)>,
    /// Poll fast (flyout open) or slow (hidden).
    pub fast: bool,
    /// Poll now instead of waiting out the interval.
    pub poke: bool,
    /// We started a manager and are waiting for it to come up.
    pub starting_manager: Option<Instant>,
}

impl Shared {
    pub fn set_error(&mut self, msg: impl Into<String>) {
        self.error = Some(msg.into());
        self.error_details = false;
    }

    pub fn clear_error(&mut self) {
        self.error = None;
        self.error_details = false;
    }
}

#[derive(Clone)]
pub struct Api {
    pub addr: String,
    pub shared: Arc<Mutex<Shared>>,
    pub ctx: eframe::egui::Context,
}

impl Api {
    pub fn new(ctx: eframe::egui::Context) -> Self {
        Api { addr: manager_addr(), shared: Arc::new(Mutex::new(Shared::default())), ctx }
    }

    pub fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap()
    }

    /// Background poller: /api/status every 0.7 s while the flyout is open,
    /// every 2.5 s otherwise (the tray icon and menu still follow it).
    pub fn spawn_poller(&self) {
        let api = self.clone();
        std::thread::spawn(move || {
            let mut fails = 0u32;
            loop {
                // Connects hold the manager's state lock, so /api/status can
                // take a while to answer; a generous timeout avoids flapping.
                let res = request(&api.addr, "GET", "/api/status", None, Duration::from_secs(5));
                {
                    let mut sh = api.lock();
                    match res.ok().and_then(|(c, b)| (c == 200).then_some(b)).and_then(|b| serde_json::from_str::<Value>(&b).ok()) {
                        Some(v) => {
                            fails = 0;
                            // Clear stale errors once a connection succeeds.
                            let connected = v.get("mode").and_then(Value::as_str).is_some_and(|m| m != "disconnected");
                            if connected && v.get("status_banner").and_then(Value::as_str).unwrap_or("").is_empty() {
                                sh.clear_error();
                            }
                            sh.status = Some(v);
                            sh.reachable = true;
                            sh.starting_manager = None;
                        }
                        None => {
                            fails += 1;
                            if fails >= 2 && sh.busy.is_none() {
                                sh.reachable = false;
                            }
                        }
                    }
                }
                api.ctx.request_repaint();
                let step = Duration::from_millis(100);
                let mut waited = Duration::ZERO;
                loop {
                    std::thread::sleep(step);
                    waited += step;
                    let mut sh = api.lock();
                    let interval = if sh.fast { Duration::from_millis(700) } else { Duration::from_millis(2500) };
                    if sh.poke || waited >= interval {
                        sh.poke = false;
                        break;
                    }
                }
            }
        });
    }

    /// POST an action on a worker thread. `busy` is shown while it runs
    /// (connects can take tens of seconds). A status JSON reply updates the
    /// UI at once; an `error` field in it is shown.
    pub fn post(&self, path: impl Into<String>, busy: Option<&str>) {
        let path = path.into();
        let api = self.clone();
        let my_gen = {
            let mut sh = self.lock();
            if sh.busy.is_some() && busy.is_some() {
                return; // one long action at a time
            }
            sh.clear_error();
            sh.last_post = Some((path.clone(), busy.map(str::to_string)));
            if let Some(msg) = busy {
                sh.busy_gen = sh.busy_gen.wrapping_add(1);
                sh.busy = Some(msg.to_string());
            }
            sh.busy_gen
        };
        self.ctx.request_repaint();
        let long = busy.is_some();
        std::thread::spawn(move || {
            let timeout = if long { Duration::from_secs(90) } else { Duration::from_secs(15) };
            let res = request(&api.addr, "POST", &path, None, timeout);
            {
                let mut sh = api.lock();
                if long && sh.busy_gen != my_gen {
                    // User cancelled while this connect was in flight; discard stale reply.
                    sh.poke = true;
                    return;
                }
                if long {
                    sh.busy = None;
                }
                match res {
                    Ok((_, body)) => match serde_json::from_str::<Value>(&body) {
                        Ok(v) => {
                            if let Some(e) = v.get("error").and_then(Value::as_str) {
                                sh.set_error(e);
                            }
                            if v.get("mode").is_some() {
                                sh.status = Some(v);
                                sh.reachable = true;
                            }
                        }
                        Err(_) if body.trim() == "ok" => {}
                        Err(_) => sh.set_error(format!("unexpected reply: {}", body.chars().take(120).collect::<String>())),
                    },
                    Err(e) => sh.set_error(format!("manager: {e}")),
                }
                sh.poke = true;
            }
            api.ctx.request_repaint();
        });
    }

    /// Cancel an in-flight connection/long action immediately in the UI and
    /// signal the manager's lock-free `/api/cancel-connect` endpoint.
    pub fn cancel_busy(&self) {
        let api = self.clone();
        {
            let mut sh = self.lock();
            sh.busy_gen = sh.busy_gen.wrapping_add(1);
            sh.busy = None;
            sh.clear_error();
            sh.poke = true;
        }
        self.ctx.request_repaint();
        std::thread::spawn(move || {
            let _ = request(&api.addr, "POST", "/api/cancel-connect", None, Duration::from_secs(3));
            api.ctx.request_repaint();
        });
    }

    /// Re-run the last POST action (e.g. from a Retry button on an error banner).
    pub fn retry_last(&self) {
        let last = self.lock().last_post.clone();
        if let Some((path, busy)) = last {
            self.post(path, busy.as_deref());
        }
    }

    /// Clear the current error banner.
    pub fn dismiss_error(&self) {
        self.lock().clear_error();
        self.ctx.request_repaint();
    }

    /// Toggle technical error details visibility.
    pub fn toggle_error_details(&self) {
        let mut sh = self.lock();
        sh.error_details = !sh.error_details;
        self.ctx.request_repaint();
    }

    /// Shut down the running manager and spawn a fresh one (e.g. after `bluetoothd` restarts).
    pub fn restart_manager(&self) {
        let api = self.clone();
        {
            let mut sh = self.lock();
            sh.clear_error();
            sh.busy = None;
            sh.reachable = false;
            sh.starting_manager = Some(Instant::now());
            sh.poke = true;
        }
        self.ctx.request_repaint();
        std::thread::spawn(move || {
            let _ = request(&api.addr, "POST", "/api/shutdown", None, Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(400));
            api.ensure_manager();
            api.ctx.request_repaint();
        });
    }

    /// GET /api/options into `shared.options`.
    pub fn load_options(&self) {
        let api = self.clone();
        std::thread::spawn(move || {
            match request(&api.addr, "GET", "/api/options", None, Duration::from_secs(5)) {
                Ok((200, body)) => match serde_json::from_str::<Value>(&body) {
                    Ok(v) => api.lock().options = Some(v),
                    Err(_) => api.lock().set_error("unexpected options reply from manager"),
                },
                Ok((code, _)) => api.lock().set_error(format!("failed to load options (HTTP {code})")),
                Err(e) => api.lock().set_error(format!("manager: {e}")),
            }
            api.ctx.request_repaint();
        });
    }

    /// PUT options (global: `/api/options`, adapter: `/api/adapters/{mac}/options`),
    /// then reload them. Validation errors come back as `{"error": …}`.
    pub fn put_options(&self, path: String, body: Value) {
        let api = self.clone();
        self.lock().clear_error();
        std::thread::spawn(move || {
            match request(&api.addr, "PUT", &path, Some(&body.to_string()), Duration::from_secs(10)) {
                Ok((_, b)) => {
                    if let Some(e) = serde_json::from_str::<Value>(&b).ok().and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string)) {
                        api.lock().set_error(e);
                    }
                }
                Err(e) => api.lock().set_error(format!("manager: {e}")),
            }
            api.load_options();
            api.load_clients();
        });
    }

    /// GET /api/clients into `shared.clients`.
    pub fn load_clients(&self) {
        let api = self.clone();
        std::thread::spawn(move || {
            match request(&api.addr, "GET", "/api/clients", None, Duration::from_secs(5)) {
                Ok((200, body)) => match serde_json::from_str::<Value>(&body) {
                    Ok(v) => api.lock().clients = Some(v),
                    Err(_) => api.lock().set_error("unexpected clients reply from manager"),
                },
                Ok((code, _)) => api.lock().set_error(format!("failed to load clients (HTTP {code})")),
                Err(e) => api.lock().set_error(format!("manager: {e}")),
            }
            api.ctx.request_repaint();
        });
    }

    /// PUT /api/clients/<key> with `{"persona": id | null}`, then reload clients.
    pub fn set_client_persona(&self, key: String, persona: Option<String>) {
        let api = self.clone();
        self.lock().clear_error();
        std::thread::spawn(move || {
            let path = format!("/api/clients/{}", enc(&key));
            let body = serde_json::json!({ "persona": persona }).to_string();
            match request(&api.addr, "PUT", &path, Some(&body), Duration::from_secs(10)) {
                Ok((_, b)) => {
                    if let Some(e) = serde_json::from_str::<Value>(&b)
                        .ok()
                        .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                    {
                        api.lock().set_error(e);
                    }
                }
                Err(e) => api.lock().set_error(format!("manager: {e}")),
            }
            api.load_clients();
        });
    }

    /// POST /api/clients/<id>/generate-config (`apply = false` for preview/status,
    /// `apply = true` to write with `.vcibridge.bak` backup).
    pub fn generate_client_config(&self, client_id: String, apply: bool) {
        let api = self.clone();
        {
            let mut sh = self.lock();
            sh.clear_error();
            if apply {
                sh.client_notice = None;
            }
        }
        std::thread::spawn(move || {
            let path = format!("/api/clients/{}/generate-config", enc(&client_id));
            let body = serde_json::json!({ "apply": apply }).to_string();
            match request(&api.addr, "POST", &path, Some(&body), Duration::from_secs(10)) {
                Ok((_, b)) => match serde_json::from_str::<Value>(&b) {
                    Ok(v) => {
                        let mut sh = api.lock();
                        if let Some(e) = v.get("error").and_then(Value::as_str) {
                            sh.set_error(e.to_string());
                        } else {
                            if apply {
                                let wrote_any = v
                                    .get("files")
                                    .and_then(Value::as_array)
                                    .map(|fs| fs.iter().any(|f| f.get("wrote").and_then(Value::as_bool).unwrap_or(false)))
                                    .unwrap_or(false);
                                sh.client_notice = Some(if wrote_any {
                                    "Config updated (backup saved as .vcibridge.bak).".into()
                                } else {
                                    "No existing config file found to patch — see preview below.".into()
                                });
                            }
                            sh.client_config = Some(v);
                        }
                    }
                    Err(_) => api.lock().set_error("unexpected config reply"),
                },
                Err(e) => api.lock().set_error(format!("manager: {e}")),
            }
            api.ctx.request_repaint();
        });
    }

    /// POST /api/clients/<id>/restore-config to revert from `.vcibridge.bak`.
    pub fn restore_client_config(&self, client_id: String) {
        let api = self.clone();
        {
            let mut sh = self.lock();
            sh.clear_error();
            sh.client_notice = None;
        }
        std::thread::spawn(move || {
            let path = format!("/api/clients/{}/restore-config", enc(&client_id));
            match request(&api.addr, "POST", &path, Some("{}"), Duration::from_secs(10)) {
                Ok((_, b)) => {
                    if let Ok(v) = serde_json::from_str::<Value>(&b) {
                        let mut sh = api.lock();
                        if let Some(e) = v.get("error").and_then(Value::as_str) {
                            sh.set_error(e.to_string());
                        } else {
                            sh.client_notice = Some("Restored backup (.vcibridge.bak).".into());
                        }
                    }
                }
                Err(e) => api.lock().error = Some(format!("manager: {e}")),
            }
            api.generate_client_config(client_id, false);
        });
    }

    /// POST /api/profiles/reload to pick up local `profiles/*.json` overlays.
    pub fn reload_profiles(&self) {
        let api = self.clone();
        self.lock().clear_error();
        std::thread::spawn(move || {
            match request(&api.addr, "POST", "/api/profiles/reload", Some("{}"), Duration::from_secs(10)) {
                Ok((200, _)) => {}
                Ok((code, _)) => api.lock().set_error(format!("profile reload failed (HTTP {code})")),
                Err(e) => api.lock().set_error(format!("manager: {e}")),
            }
            api.load_clients();
        });
    }

    /// Start vcibridge-manager (next to this executable, or the dev build)
    /// unless one answers. `--no-tray`: this process is the tray.
    pub fn ensure_manager(&self) {
        if request(&self.addr, "GET", "/api/status", None, Duration::from_secs(2)).is_ok() {
            return;
        }
        let exe = if cfg!(windows) { "vcibridge-manager.exe" } else { "vcibridge-manager" };
        let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(exe)));
        let Some(bin) = beside.filter(|p| p.exists()) else {
            self.lock().set_error(format!("{exe} not found next to the tray app"));
            return;
        };
        let mut cmd = std::process::Command::new(bin);
        cmd.args(["--no-gui", "--no-tray"]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        match cmd.spawn() {
            Ok(_) => {
                let mut sh = self.lock();
                sh.starting_manager = Some(Instant::now());
                sh.poke = true;
            }
            Err(e) => self.lock().set_error(format!("could not start the manager: {e}")),
        }
    }
}

/// Percent-encode a query/path value the way the manager decodes it
/// (it only decodes `%3A` and `%2F`).
pub fn enc(s: &str) -> String {
    s.replace(':', "%3A").replace('/', "%2F").replace(' ', "%20")
}

/// Normalised MAC for comparisons (`90-e2-…` and `90:E2:…` are the same adapter).
pub fn mac_norm(m: &str) -> String {
    m.trim().to_uppercase().replace('-', ":")
}

// Small accessors for serde_json values.
pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or("")
}
pub fn b(v: &Value, k: &str) -> bool {
    v.get(k).and_then(Value::as_bool).unwrap_or(false)
}
pub fn n(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(Value::as_i64).unwrap_or(0)
}
pub fn arr<'a>(v: &'a Value, k: &str) -> &'a [Value] {
    v.get(k).and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}
