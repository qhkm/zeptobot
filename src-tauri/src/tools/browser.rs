//! Browser automation tools with triple backend:
//!
//! **Primary**: Chrome extension WebSocket bridge (port 3847).
//!   Works with the user's existing Chrome — no restart, all logins preserved.
//!   Only a paired extension can connect: see `bridge_auth`.
//!
//! **Secondary**: agent-browser CLI (Vercel).
//!   Accessibility-tree based browser control. Can use existing Chrome via `--cdp`.
//!
//! **Fallback**: Chrome DevTools Protocol via chromiumoxide.
//!   Launches a dedicated Chrome instance on a random debug port and attaches
//!   only to that instance (found through its own profile,
//!   `~/.zeptobot/chrome-profile`), never to a fixed port such as 9222.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use async_trait::async_trait;
use chromiumoxide::browser::Browser;
use chromiumoxide::Page;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;
use tracing::{info, warn};
use zeptoclaw::tools::ToolOutput;
use zeptoclaw::{Result as ZeptoResult, Tool, ToolCategory, ToolContext};

const WS_PORT: u16 = 3847;
static REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn next_id() -> String {
    format!("req_{}", REQUEST_ID.fetch_add(1, Ordering::Relaxed))
}

// ===========================================================================
// Extension bridge: origin check + mutual pairing handshake
// ===========================================================================

/// How long one handshake step may take, and the whole handshake.
const HANDSHAKE_STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const HANDSHAKE_TOTAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Connections allowed to be mid-handshake at once; more are dropped.
const MAX_PENDING_HANDSHAKES: usize = 8;
/// Largest handshake message (they are a few hundred bytes).
const MAX_HANDSHAKE_MESSAGE: usize = 4096;
/// Largest message accepted from the extension (page text is capped well below).
const MAX_WS_MESSAGE: usize = 8 * 1024 * 1024;

type PendingMap = Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>;
type WsTxSlot = Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>>;
type WsStream = tokio_tungstenite::WebSocketStream<TcpStream>;
type WsWrite = futures_util::stream::SplitSink<WsStream, Message>;
type WsRead = futures_util::stream::SplitStream<WsStream>;

#[derive(Clone)]
struct BridgeShared {
    ws_tx: WsTxSlot,
    pending: PendingMap,
    connected: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    generation: Arc<AtomicU64>,
    handshakes: Arc<tokio::sync::Semaphore>,
}

/// Only a Chrome extension may open the bridge. Browsers always send the real
/// Origin of a web page, so this stops any website from connecting. Other
/// local programs can fake the header; the pairing handshake stops those.
fn origin_allowed(origin: Option<&str>) -> bool {
    let Some(origin) = origin else { return false };
    let Some(id) = origin.strip_prefix("chrome-extension://") else {
        return false;
    };
    let id = id.trim_end_matches('/');
    // An unpacked extension ID is 32 letters a-p.
    let id_ok = id.len() == 32 && id.chars().all(|c| ('a'..='p').contains(&c));
    if !id_ok {
        return false;
    }
    // Optional pin to one extension ID.
    match std::env::var("ZEPTOBOT_EXTENSION_ID") {
        Ok(pinned) if !pinned.trim().is_empty() => pinned.trim() == id,
        _ => true,
    }
}

async fn next_text(read: &mut WsRead) -> Result<Value, String> {
    loop {
        match tokio::time::timeout(HANDSHAKE_STEP_TIMEOUT, read.next()).await {
            Err(_) => return Err("handshake timed out".into()),
            Ok(None) => return Err("closed during handshake".into()),
            Ok(Some(Err(e))) => return Err(format!("socket error: {e}")),
            Ok(Some(Ok(Message::Text(t)))) => {
                if t.len() > MAX_HANDSHAKE_MESSAGE {
                    return Err("handshake message too large".into());
                }
                return serde_json::from_str(&t).map_err(|_| "bad JSON in handshake".to_string());
            }
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => continue,
            Ok(Some(Ok(_))) => return Err("unexpected message in handshake".into()),
        }
    }
}

/// Steps 1–4 of the pairing handshake (see `bridge_auth`).
async fn pair_extension(write: &mut WsWrite, read: &mut WsRead, code: &str) -> Result<(), String> {
    use super::bridge_auth::{proof, random_hex, valid_nonce, verify, CLIENT_LABEL, SERVER_LABEL};

    // 1. hello with the extension's nonce
    let hello = next_text(read).await?;
    if hello.get("type").and_then(Value::as_str) != Some("hello") {
        return Err("expected hello".into());
    }
    let client_nonce = hello
        .get("nonce")
        .and_then(Value::as_str)
        .filter(|n| valid_nonce(n))
        .ok_or("hello without a valid nonce (extension needs updating?)")?
        .to_string();

    // 2. challenge: our nonce plus proof that we hold the pairing code
    let server_nonce = random_hex(32);
    let challenge = json!({
        "type": "challenge",
        "nonce": server_nonce,
        "proof": proof(code, SERVER_LABEL, &client_nonce, &server_nonce),
    });
    write
        .send(Message::Text(challenge.to_string()))
        .await
        .map_err(|e| format!("send challenge: {e}"))?;

    // 3. the extension's proof
    let auth = next_text(read).await?;
    let given = auth
        .get("proof")
        .and_then(Value::as_str)
        .filter(|_| auth.get("type").and_then(Value::as_str) == Some("auth"))
        .unwrap_or("");
    if !verify(code, CLIENT_LABEL, &client_nonce, &server_nonce, given) {
        let _ = write
            .send(Message::Text(
                json!({"type": "rejected", "reason": "pairing"}).to_string(),
            ))
            .await;
        let _ = write.close().await;
        return Err("wrong pairing code".into());
    }
    Ok(())
}

async fn serve_bridge_connection(
    stream: TcpStream,
    shared: BridgeShared,
    handshake_slot: tokio::sync::OwnedSemaphorePermit,
) -> Result<(), String> {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::http::StatusCode;
    use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

    // ErrorResponse is tungstenite's own type for refusing an upgrade.
    #[allow(clippy::result_large_err)]
    let check_origin = |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        let origin = req.headers().get("origin").and_then(|v| v.to_str().ok());
        if origin_allowed(origin) {
            Ok(resp)
        } else {
            let mut err = ErrorResponse::new(Some("forbidden".into()));
            *err.status_mut() = StatusCode::FORBIDDEN;
            Err(err)
        }
    };

    let config = WebSocketConfig {
        max_message_size: Some(MAX_WS_MESSAGE),
        max_frame_size: Some(MAX_WS_MESSAGE),
        ..Default::default()
    };

    let ws = tokio::time::timeout(
        HANDSHAKE_STEP_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(stream, check_origin, Some(config)),
    )
    .await
    .map_err(|_| "HTTP upgrade timed out".to_string())?
    .map_err(|e| format!("upgrade refused: {e}"))?;

    let (mut write, mut read) = ws.split();

    // Watch for "New code" before reading the code, so a reset that lands
    // during the handshake is not missed.
    let mut resets = super::bridge_auth::subscribe_resets();
    // Read on every connection, so a new code applies to new connections at once.
    let code = super::bridge_auth::load_or_create_code()?;

    tokio::time::timeout(
        HANDSHAKE_TOTAL_TIMEOUT,
        pair_extension(&mut write, &mut read, &code),
    )
    .await
    .map_err(|_| "handshake took too long".to_string())??;
    if resets.has_changed().unwrap_or(true) {
        return Err("pairing code changed during the handshake".into());
    }
    drop(handshake_slot);

    // 4. paired
    write
        .send(Message::Text(json!({"type": "ready"}).to_string()))
        .await
        .map_err(|e| format!("send ready: {e}"))?;
    info!("[WS] Extension paired and connected");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    // Take the slot and the generation number together, under the slot lock,
    // so an older connection that is closing cannot clear the new one.
    let my_generation = {
        let mut slot = shared.ws_tx.lock().await;
        let generation = shared.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *slot = Some(tx);
        shared.connected.store(true, Ordering::Relaxed);
        generation
    };
    shared.notify.notify_waiters();

    let write_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if write.send(Message::Text(msg)).await.is_err() {
                break;
            }
        }
        let _ = write.close().await;
    });

    loop {
        let msg = tokio::select! {
            msg = read.next() => msg,
            // "New code" cuts off every connection paired with the old one.
            _ = resets.changed() => {
                info!("[WS] Pairing code changed; closing the extension connection");
                break;
            }
        };
        let Some(Ok(msg)) = msg else { break };
        let Message::Text(text) = msg else { continue };
        let Ok(val) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str).is_some() {
            continue;
        }
        if let Some(id) = val.get("id").and_then(Value::as_str) {
            if let Some(sender) = shared.pending.lock().await.remove(id) {
                let _ = sender.send(val);
            }
        }
    }

    info!("[WS] Extension disconnected");
    {
        let mut slot = shared.ws_tx.lock().await;
        // Only clear the slot if no newer connection has taken it.
        if shared.generation.load(Ordering::SeqCst) == my_generation {
            *slot = None;
            shared.connected.store(false, Ordering::Relaxed);
        }
    }
    // Dropping our sender (above or when replaced) ends the write task, which
    // closes the socket; abort in case it is stuck on a slow send.
    write_task.abort();
    Ok(())
}

/// What `describe_target` found on the page.
struct TargetInfo {
    input_type: String,
    autocomplete: String,
    names: String,
    label: String,
}

impl TargetInfo {
    /// Password, one-time code or card field.
    fn is_credential(&self) -> bool {
        self.input_type == "password"
            || self.autocomplete.starts_with("cc-")
            || matches!(
                self.autocomplete.as_str(),
                "current-password" | "new-password" | "one-time-code"
            )
            || super::gate::credential_word(&self.names).is_some()
    }
}

// ===========================================================================
// Dedicated Chrome profile (CDP fallback)
// ===========================================================================

/// `~/.zeptobot/chrome-profile`, created readable by this user only.
fn chrome_profile_dir() -> Result<std::path::PathBuf, String> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    let base = std::path::PathBuf::from(home).join(".zeptobot");
    let profile = base.join("chrome-profile");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&profile)
        .map_err(|e| format!("create {}: {e}", profile.display()))?;
    for dir in [&base, &profile] {
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(profile)
}

/// Port and browser path from the DevToolsActivePort file Chrome writes into
/// ZeptoBot's profile, if that Chrome is running.
fn read_devtools_active_port() -> Option<(u16, String)> {
    let profile = chrome_profile_dir().ok()?;
    let text = std::fs::read_to_string(profile.join("DevToolsActivePort")).ok()?;
    parse_devtools_active_port(&text)
}

fn parse_devtools_active_port(text: &str) -> Option<(u16, String)> {
    let mut lines = text.lines();
    let port: u16 = lines.next()?.trim().parse().ok().filter(|p| *p != 0)?;
    let path = lines.next()?.trim().to_string();
    path.starts_with("/devtools/browser/")
        .then_some((port, path))
}

// ===========================================================================
// Active backend
// ===========================================================================

#[derive(Clone, Copy, Debug, PartialEq)]
enum Backend {
    Extension,
    AgentBrowser,
    Cdp,
}

// ===========================================================================
// Shared browser state
// ===========================================================================

pub struct BrowserState {
    active_backend: Mutex<Option<Backend>>,

    // ---- Extension (WebSocket) state ----
    ws_tx: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    ws_server_started: AtomicBool,
    ws_connected: Arc<AtomicBool>,
    ws_notify: Arc<tokio::sync::Notify>,
    /// Bumped for every authenticated connection, so a closing old connection
    /// does not clear the slot of the newer one.
    ws_generation: Arc<AtomicU64>,

    // ---- agent-browser state ----
    ab_session: Mutex<Option<String>>,

    // ---- CDP state ----
    cdp: Mutex<Option<CdpConn>>,
}

struct CdpConn {
    browser: Arc<Browser>,
    _handler: tokio::task::JoinHandle<()>,
}

impl Default for BrowserState {
    fn default() -> Self {
        Self::new()
    }
}

impl BrowserState {
    pub fn new() -> Self {
        Self {
            active_backend: Mutex::new(None),
            ws_tx: Arc::new(Mutex::new(None)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            ws_server_started: AtomicBool::new(false),
            ws_connected: Arc::new(AtomicBool::new(false)),
            ws_notify: Arc::new(tokio::sync::Notify::new()),
            ws_generation: Arc::new(AtomicU64::new(0)),
            ab_session: Mutex::new(None),
            cdp: Mutex::new(None),
        }
    }

    // -------------------------------------------------------------------
    // Extension helpers
    // -------------------------------------------------------------------

    async fn ensure_ws_server(&self) -> Result<(), String> {
        if self.ws_server_started.load(Ordering::Relaxed) {
            return Ok(());
        }

        // Make sure a pairing code exists before anything can connect.
        super::bridge_auth::load_or_create_code()?;

        let listener = TcpListener::bind(format!("127.0.0.1:{WS_PORT}"))
            .await
            .map_err(|e| format!("WS bind failed on port {WS_PORT}: {e}"))?;

        self.ws_server_started.store(true, Ordering::Relaxed);
        info!("[WS] Server listening on ws://127.0.0.1:{WS_PORT} (pairing required)");

        let shared = BridgeShared {
            ws_tx: self.ws_tx.clone(),
            pending: self.pending.clone(),
            connected: self.ws_connected.clone(),
            notify: self.ws_notify.clone(),
            generation: self.ws_generation.clone(),
            handshakes: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_HANDSHAKES)),
        };

        tokio::spawn(async move {
            loop {
                let Ok((stream, addr)) = listener.accept().await else {
                    continue;
                };
                // Each connection is handled on its own task, so a client that
                // stalls during the handshake cannot block the real extension.
                // Too many half-open handshakes: drop the newcomer.
                let Ok(slot) = shared.handshakes.clone().try_acquire_owned() else {
                    warn!("[WS] Too many pending handshakes; dropping {addr}");
                    continue;
                };
                let shared = shared.clone();
                tokio::spawn(async move {
                    if let Err(e) = serve_bridge_connection(stream, shared, slot).await {
                        warn!("[WS] Connection from {addr} rejected: {e}");
                    }
                });
            }
        });

        Ok(())
    }

    async fn ws_send(&self, action: &str, params: Value) -> Result<Value, String> {
        let tx = {
            let g = self.ws_tx.lock().await;
            g.as_ref().ok_or("Extension not connected")?.clone()
        };

        let id = next_id();
        let cmd = json!({ "id": id, "action": action, "params": params });

        let (resp_tx, resp_rx) = oneshot::channel();
        self.pending.lock().await.insert(id.clone(), resp_tx);

        tx.send(cmd.to_string())
            .map_err(|_| "WS send failed".to_string())?;

        match tokio::time::timeout(std::time::Duration::from_secs(15), resp_rx).await {
            Ok(Ok(val)) => {
                if val.get("success").and_then(Value::as_bool) == Some(true) {
                    Ok(val)
                } else {
                    Err(val
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                        .to_string())
                }
            }
            Ok(Err(_)) => {
                self.pending.lock().await.remove(&id);
                Err("Response channel closed".into())
            }
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err("Extension timeout (15s)".into())
            }
        }
    }

    async fn ws_cmd(&self, action: &str, params: Value) -> Result<String, String> {
        let val = self.ws_send(action, params).await?;
        Ok(val
            .get("result")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default())
    }

    // -------------------------------------------------------------------
    // agent-browser helpers
    // -------------------------------------------------------------------

    /// Check if `agent-browser` binary is available.
    fn ab_available() -> bool {
        std::process::Command::new("agent-browser")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Start agent-browser daemon session, connecting to existing Chrome CDP if
    /// available on port 9222, otherwise launching its own browser.
    async fn ab_start(&self) -> Result<String, String> {
        let session = format!("zeptobot-{}", std::process::id());

        let mut cmd = tokio::process::Command::new("agent-browser");
        cmd.arg("--session").arg(&session);

        // Attach only to the dedicated Chrome ZeptoBot launched itself, never
        // to whatever happens to listen on a well-known debug port.
        let live_port = match read_devtools_active_port() {
            Some((port, _)) if TcpStream::connect(("127.0.0.1", port)).await.is_ok() => Some(port),
            _ => None,
        };
        if let Some(port) = live_port {
            cmd.arg("--cdp").arg(port.to_string());
            info!("[AB] Connecting to ZeptoBot's own Chrome on CDP port {port}");
        } else {
            info!("[AB] Launching agent-browser with its own browser");
        }

        cmd.arg("screenshot")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        let output = cmd
            .output()
            .await
            .map_err(|e| format!("agent-browser launch failed: {e}"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("agent-browser failed: {stderr}"));
        }

        *self.ab_session.lock().await = Some(session.clone());
        Ok(session)
    }

    /// Run an agent-browser CLI command and return its stdout.
    async fn ab_exec(&self, args: &[&str]) -> Result<String, String> {
        let session = self.ab_session.lock().await;
        let session = session.as_ref().ok_or("agent-browser not started")?;

        let mut cmd = tokio::process::Command::new("agent-browser");
        cmd.arg("--session").arg(session);
        for arg in args {
            cmd.arg(arg);
        }
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // A caller that stops waiting (a timeout) also stops the command.
            .kill_on_drop(true);

        let output = tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
            .await
            .map_err(|_| "agent-browser timeout (30s)".to_string())?
            .map_err(|e| format!("agent-browser exec: {e}"))?;

        let stdout = String::from_utf8_lossy(&output.stdout).to_string();
        if output.status.success() {
            Ok(stdout)
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(format!(
                "agent-browser error: {}",
                if stderr.is_empty() {
                    &stdout
                } else {
                    stderr.as_ref()
                }
            ))
        }
    }

    /// Execute an action using agent-browser CLI.
    async fn run_ab(&self, action: &str, params: Value) -> Result<String, String> {
        match action {
            "get_tabs" => {
                // agent-browser doesn't have a tabs list — return session info
                let _ = self.ab_exec(&["screenshot"]).await?;
                Ok(r#"[{"id":0,"title":"agent-browser session","url":""}]"#.to_string())
            }
            "navigate" => {
                let url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or("Missing 'url'")?;
                // `open` returns once the page's load event has fired, so no
                // extra sleep is needed.
                self.ab_exec(&["open", url]).await?;
                Ok(format!("Navigated to {url}"))
            }
            "click" => {
                if let Some(sel) = params.get("selector").and_then(Value::as_str) {
                    self.ab_exec(&["click", sel]).await
                } else if let Some(txt) = params.get("text").and_then(Value::as_str) {
                    self.ab_exec(&["click", txt]).await
                } else {
                    Err("Provide 'selector' or 'text'".into())
                }
            }
            "type" => {
                let value = params
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or("Missing 'value'")?;
                if let Some(sel) = params.get("selector").and_then(Value::as_str) {
                    self.ab_exec(&["click", sel]).await?;
                    self.ab_exec(&["type", value]).await
                } else {
                    self.ab_exec(&["type", value]).await
                }
            }
            "read" => {
                let out = self.ab_exec(&["content"]).await?;
                let truncated = if out.len() > 5000 { &out[..5000] } else { &out };
                Ok(truncated.to_string())
            }
            "list_elements" => {
                // Use observe to get accessibility tree
                let out = self.ab_exec(&["observe"]).await?;
                let truncated = if out.len() > 5000 { &out[..5000] } else { &out };
                Ok(truncated.to_string())
            }
            "execute_js" => {
                let code = params
                    .get("code")
                    .and_then(Value::as_str)
                    .ok_or("Missing 'code'")?;
                self.ab_exec(&["evaluate", code]).await
            }
            "wait_for" => {
                let timeout = params
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(5000)
                    .min(15000);
                // agent-browser waits in the page and returns the moment the
                // element or text appears. (The old loop called `observe`,
                // which agent-browser does not have, so it always timed out.)
                let (args, found) =
                    if let Some(sel) = params.get("selector").and_then(Value::as_str) {
                        (vec!["wait", sel], format!("Found: {sel}"))
                    } else if let Some(txt) = params.get("text").and_then(Value::as_str) {
                        (vec!["wait", "--text", txt], format!("Found text: {txt}"))
                    } else {
                        return Err("Provide 'selector' or 'text'".into());
                    };
                match tokio::time::timeout(
                    std::time::Duration::from_millis(timeout),
                    self.ab_exec(&args),
                )
                .await
                {
                    Ok(Ok(_)) => Ok(found),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(format!("Timeout after {timeout}ms")),
                }
            }
            _ => Err(format!("Unknown agent-browser action: {action}")),
        }
    }

    // -------------------------------------------------------------------
    // CDP helpers
    // -------------------------------------------------------------------

    async fn cdp_connect(&self) -> Result<Arc<Browser>, String> {
        let mut guard = self.cdp.lock().await;
        if let Some(conn) = guard.as_ref() {
            return Ok(conn.browser.clone());
        }

        // Only ZeptoBot's own Chrome: its profile holds the port and the
        // per-launch browser id that Chrome writes to DevToolsActivePort.
        let (port, path) = read_devtools_active_port().ok_or("ZeptoBot's Chrome is not running")?;
        let url = format!("ws://127.0.0.1:{port}{path}");
        info!("[CDP] Connecting to ZeptoBot's Chrome on port {port}...");

        match Browser::connect(url).await {
            Ok((browser, mut handler)) => {
                let h = tokio::spawn(async move { while let Some(_ev) = handler.next().await {} });
                let browser = Arc::new(browser);
                *guard = Some(CdpConn {
                    browser: browser.clone(),
                    _handler: h,
                });
                info!("[CDP] Connected");
                Ok(browser)
            }
            Err(e) => Err(format!("CDP connect failed: {e}")),
        }
    }

    async fn cdp_launch_and_connect(&self) -> Result<(Arc<Browser>, usize), String> {
        let profile = chrome_profile_dir()?;

        let bins = [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Google Chrome Canary.app/Contents/MacOS/Google Chrome Canary",
        ];
        let bin = bins
            .iter()
            .find(|p| std::path::Path::new(p).exists())
            .ok_or("Google Chrome not found")?;

        // A stale file from an earlier run would point at a dead or reused port.
        let _ = std::fs::remove_file(profile.join("DevToolsActivePort"));

        info!("[CDP] Launching dedicated Chrome at {bin}");
        std::process::Command::new(bin)
            // Port 0: Chrome picks a free port and writes it to the profile.
            .arg("--remote-debugging-port=0")
            .arg("--remote-debugging-address=127.0.0.1")
            .arg(format!("--user-data-dir={}", profile.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .spawn()
            .map_err(|e| format!("Chrome launch failed: {e}"))?;

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while read_devtools_active_port().is_none() {
            if tokio::time::Instant::now() >= deadline {
                return Err("Chrome started but did not open its debug port".into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }

        let browser = self.cdp_connect().await?;
        let pages = browser.pages().await.unwrap_or_default();
        Ok((browser, pages.len()))
    }

    async fn cdp_active_page(&self) -> Result<Page, String> {
        let browser = self.cdp_connect().await?;
        let pages = browser.pages().await.map_err(|e| format!("pages: {e}"))?;
        if pages.is_empty() {
            info!("[CDP] No tabs, creating one...");
            let page = browser
                .new_page("about:blank")
                .await
                .map_err(|e| format!("new_page: {e}"))?;
            return Ok(page);
        }
        Ok(pages.into_iter().last().unwrap())
    }

    // -------------------------------------------------------------------
    // Unified dispatch
    // -------------------------------------------------------------------

    async fn backend(&self) -> Option<Backend> {
        *self.active_backend.lock().await
    }

    /// What a click or typing would hit: the element for `selector`, or the
    /// focused element when there is none. Read with an internal page script
    /// (not the user-approved `browser_js` tool). Best effort: `None` if the
    /// page cannot be read.
    async fn describe_target(&self, selector: Option<&str>) -> Option<TargetInfo> {
        let sel = serde_json::to_string(&selector).ok()?;
        let code = format!(
            r#"(() => {{
                const sel = {sel};
                let el = null;
                try {{ el = sel ? document.querySelector(sel) : document.activeElement; }} catch (e) {{ return null; }}
                if (!el) return null;
                const a = (n) => (el.getAttribute && el.getAttribute(n)) || "";
                const tag = (el.tagName || "").toLowerCase();
                const val = (tag === "input" && /^(submit|button|reset)$/i.test(el.type || "")) ? (el.value || "") : "";
                return JSON.stringify({{
                    tag,
                    type: (el.type || "").toLowerCase(),
                    autocomplete: (a("autocomplete") || "").toLowerCase(),
                    names: [a("name"), a("id"), a("placeholder"), a("aria-label")].join(" "),
                    label: [a("aria-label"), a("title"), val, (el.innerText || el.textContent || "")]
                        .filter(Boolean).join(" ").replace(/\s+/g, " ").slice(0, 200)
                }});
            }})()"#
        );
        let raw = self.run("execute_js", json!({ "code": code })).await.ok()?;
        let mut v: Value = serde_json::from_str(raw.trim()).ok()?;
        // Some backends return the JSON text as a JSON string.
        if let Value::String(inner) = &v {
            v = serde_json::from_str(inner).ok()?;
        }
        let field = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
        Some(TargetInfo {
            input_type: field("type"),
            autocomplete: field("autocomplete"),
            names: field("names"),
            label: field("label"),
        })
    }

    /// Run a command through whichever backend is active.
    async fn run(&self, action: &str, params: Value) -> Result<String, String> {
        match self.backend().await {
            Some(Backend::Extension) => self.ws_cmd(action, params).await,
            Some(Backend::AgentBrowser) => self.run_ab(action, params).await,
            Some(Backend::Cdp) => self.run_cdp(action, params).await,
            None => Err("Not connected. Call browser_connect first.".into()),
        }
    }

    /// CDP fallback: execute an action using chromiumoxide.
    async fn run_cdp(&self, action: &str, params: Value) -> Result<String, String> {
        match action {
            "get_tabs" => {
                let browser = self.cdp_connect().await?;
                let pages = browser.pages().await.unwrap_or_default();
                let tabs: Vec<Value> = pages
                    .iter()
                    .enumerate()
                    .map(|(i, _)| json!({ "id": i, "title": "(cdp tab)", "url": "" }))
                    .collect();
                Ok(serde_json::to_string(&tabs).unwrap_or_default())
            }
            "navigate" => {
                let url = params
                    .get("url")
                    .and_then(Value::as_str)
                    .ok_or("Missing 'url'")?;
                let page = self.cdp_active_page().await?;
                // goto returns once the page's load event has fired.
                page.goto(url).await.map_err(|e| format!("goto: {e}"))?;
                let title = page
                    .evaluate("document.title")
                    .await
                    .ok()
                    .and_then(|v| v.into_value::<String>().ok())
                    .unwrap_or_default();
                Ok(format!("Navigated to {url} — title: \"{title}\""))
            }
            "click" => {
                let page = self.cdp_active_page().await?;
                let selector = params.get("selector").and_then(Value::as_str);
                let text = params.get("text").and_then(Value::as_str);
                if let Some(sel) = selector {
                    let el = page
                        .find_element(sel)
                        .await
                        .map_err(|e| format!("not found: {e}"))?;
                    el.click().await.map_err(|e| format!("click: {e}"))?;
                    Ok(format!("clicked: {sel}"))
                } else if let Some(txt) = text {
                    let js = format!(
                        r#"(() => {{
                            const lower = '{lower}';
                            const xpath = `//*[contains(translate(text(),'ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz'), '${{lower}}')]`;
                            const r = document.evaluate(xpath, document, null, XPathResult.FIRST_ORDERED_NODE_TYPE, null);
                            if (r.singleNodeValue) {{ r.singleNodeValue.click(); return 'clicked text: {txt}'; }}
                            const a = document.querySelector('[aria-label*="{txt}" i]');
                            if (a) {{ a.click(); return 'clicked aria: {txt}'; }}
                            return 'not_found: {txt}';
                        }})()"#,
                        lower = txt.to_lowercase().replace('\'', "\\'"),
                        txt = txt.replace('"', "\\\"")
                    );
                    let val = page.evaluate(js).await.map_err(|e| format!("js: {e}"))?;
                    let r = val.into_value::<String>().unwrap_or_default();
                    if r.starts_with("not_found") {
                        Err(r)
                    } else {
                        Ok(r)
                    }
                } else {
                    Err("Provide 'selector' or 'text'".into())
                }
            }
            "type" => {
                let page = self.cdp_active_page().await?;
                let value = params
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or("Missing 'value'")?;
                if let Some(sel) = params.get("selector").and_then(Value::as_str) {
                    let el = page
                        .find_element(sel)
                        .await
                        .map_err(|e| format!("not found: {e}"))?;
                    let _ = el.click().await;
                    if params
                        .get("clear_first")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                    {
                        let _ = page
                            .evaluate(format!(
                                "document.querySelector('{}').value = ''",
                                sel.replace('\'', "\\'")
                            ))
                            .await;
                    }
                    el.type_str(value).await.map_err(|e| format!("type: {e}"))?;
                    Ok(format!("typed into {sel}"))
                } else {
                    // Type into focused element using native setter (React-compatible)
                    let js = format!(
                        r#"(() => {{
                            const el = document.activeElement;
                            if (!el || !(el.tagName==='INPUT'||el.tagName==='TEXTAREA'||el.isContentEditable)) {{
                                return 'no focused input';
                            }}
                            if (el.isContentEditable) {{
                                el.textContent = '{val}';
                                el.dispatchEvent(new Event('input', {{bubbles:true}}));
                            }} else {{
                                // Use native setter to trigger React/Vue/Angular state updates
                                const proto = el.tagName === 'TEXTAREA'
                                    ? HTMLTextAreaElement.prototype
                                    : HTMLInputElement.prototype;
                                const setter = Object.getOwnPropertyDescriptor(proto, 'value').set;
                                setter.call(el, '{val}');
                                el.dispatchEvent(new Event('input', {{bubbles:true}}));
                                el.dispatchEvent(new Event('change', {{bubbles:true}}));
                            }}
                            return 'typed';
                        }})()"#,
                        val = value.replace('\'', "\\'").replace('\\', "\\\\")
                    );
                    let val = page.evaluate(js).await.map_err(|e| format!("js: {e}"))?;
                    Ok(val.into_value::<String>().unwrap_or_default())
                }
            }
            "read" => {
                let page = self.cdp_active_page().await?;
                let selector = params.get("selector").and_then(Value::as_str);
                let full = params
                    .get("page_text")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let js = if let Some(sel) = selector {
                    format!(
                        "(() => {{ const e = document.querySelector('{}'); return e ? (e.innerText||e.textContent||'').substring(0,3000) : 'not found'; }})()",
                        sel.replace('\'', "\\'")
                    )
                } else if full {
                    "(document.body.innerText||'').substring(0,5000)".into()
                } else {
                    r#"JSON.stringify({title:document.title,url:location.href})"#.into()
                };
                let val = page.evaluate(js).await.map_err(|e| format!("js: {e}"))?;
                Ok(val.into_value::<String>().unwrap_or_default())
            }
            "list_elements" => {
                let page = self.cdp_active_page().await?;
                let filter = params.get("filter").and_then(Value::as_str).unwrap_or("");
                let js = format!(
                    r#"(() => {{
                        const els = []; const f = '{}';
                        for (const el of document.querySelectorAll('a,button,input,textarea,select,[role="button"],[role="link"],[aria-label]')) {{
                            const t = (el.innerText||el.value||el.placeholder||el.getAttribute('aria-label')||'').trim().substring(0,80);
                            if (f && !t.toLowerCase().includes(f.toLowerCase())) continue;
                            const tag = el.tagName.toLowerCase();
                            const id = el.id ? '#'+el.id : '';
                            const cls = el.className && typeof el.className==='string' ? '.'+el.className.split(' ').filter(Boolean).slice(0,2).join('.') : '';
                            els.push({{ tag, text: t, type: el.type||el.getAttribute('role')||'', selector: tag+id+cls }});
                            if (els.length >= 100) break;
                        }}
                        return JSON.stringify(els);
                    }})()"#,
                    filter.replace('\'', "\\'")
                );
                let val = page.evaluate(js).await.map_err(|e| format!("js: {e}"))?;
                Ok(val.into_value::<String>().unwrap_or_default())
            }
            "execute_js" => {
                let page = self.cdp_active_page().await?;
                let code = params
                    .get("code")
                    .and_then(Value::as_str)
                    .ok_or("Missing 'code'")?;
                let val = page.evaluate(code).await.map_err(|e| format!("js: {e}"))?;
                Ok(val
                    .into_value::<serde_json::Value>()
                    .map(|v| match v {
                        Value::String(s) => s,
                        o => o.to_string(),
                    })
                    .unwrap_or_else(|_| "undefined".into()))
            }
            "wait_for" => {
                let page = self.cdp_active_page().await?;
                let selector = params.get("selector").and_then(Value::as_str);
                let text = params.get("text").and_then(Value::as_str);
                let timeout = params
                    .get("timeout_ms")
                    .and_then(Value::as_u64)
                    .unwrap_or(5000)
                    .min(15000);

                let js = if let Some(sel) = selector {
                    format!(
                        "(() => {{ const e = document.querySelector('{}'); return e ? (e.innerText||e.textContent||'found') : null; }})()",
                        sel.replace('\'', "\\'")
                    )
                } else if let Some(txt) = text {
                    format!(
                        r#"(() => {{
                            const w = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT,
                                n => /^(SCRIPT|STYLE|NOSCRIPT|TEMPLATE)$/.test(n.parentElement && n.parentElement.tagName)
                                    ? NodeFilter.FILTER_REJECT : NodeFilter.FILTER_ACCEPT);
                            while (w.nextNode()) {{ if (w.currentNode.textContent.toLowerCase().includes('{}')) return w.currentNode.parentElement.innerText.substring(0,200); }}
                            return null;
                        }})()"#,
                        txt.to_lowercase().replace('\'', "\\'")
                    )
                } else {
                    return Err("Provide 'selector' or 'text'".into());
                };

                let deadline =
                    tokio::time::Instant::now() + std::time::Duration::from_millis(timeout);
                loop {
                    if let Ok(val) = page.evaluate(js.as_str()).await {
                        if let Ok(result) = val.into_value::<String>() {
                            return Ok(result);
                        }
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(format!("Timeout after {timeout}ms"));
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            }
            _ => Err(format!("Unknown CDP action: {action}")),
        }
    }
}

// ===========================================================================
// BrowserConnectTool
// ===========================================================================

pub struct BrowserConnectTool {
    pub state: Arc<BrowserState>,
}

#[async_trait]
impl Tool for BrowserConnectTool {
    fn name(&self) -> &str {
        "browser_connect"
    }

    fn description(&self) -> &str {
        "Connect to Chrome for web page automation. Tries: (1) ZeptoBot Bridge extension \
         (existing Chrome, all logins preserved), (2) agent-browser CLI (accessibility-tree \
         based), (3) CDP with dedicated Chrome instance. Call this before other browser_ tools."
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object", "properties": {}, "required": [] })
    }

    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }

    async fn execute(&self, _args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        // ------- Try 1: Extension bridge -------
        let _ = self.state.ensure_ws_server().await;

        if self.state.ws_connected.load(Ordering::Relaxed) {
            if let Ok(tabs) = self.state.ws_cmd("get_tabs", json!({})).await {
                let n: Vec<Value> = serde_json::from_str(&tabs).unwrap_or_default();
                *self.state.active_backend.lock().await = Some(Backend::Extension);
                return Ok(ToolOutput::llm_only(format!(
                    "Connected to Chrome via extension bridge. {} tab(s) open. \
                     All logins preserved. Use browser_navigate to open URLs.",
                    n.len()
                )));
            }
        }

        // Wait briefly for extension
        info!("[WS] Waiting for extension (3s)...");
        if tokio::time::timeout(
            std::time::Duration::from_secs(3),
            self.state.ws_notify.notified(),
        )
        .await
        .is_ok()
        {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if let Ok(tabs) = self.state.ws_cmd("get_tabs", json!({})).await {
                let n: Vec<Value> = serde_json::from_str(&tabs).unwrap_or_default();
                *self.state.active_backend.lock().await = Some(Backend::Extension);
                return Ok(ToolOutput::llm_only(format!(
                    "Connected to Chrome via extension bridge. {} tab(s) open. \
                     All logins preserved. Use browser_navigate to open URLs.",
                    n.len()
                )));
            }
        }

        // ------- Try 2: agent-browser CLI -------
        if BrowserState::ab_available() {
            info!("[AB] agent-browser found, starting session...");
            match self.state.ab_start().await {
                Ok(session) => {
                    *self.state.active_backend.lock().await = Some(Backend::AgentBrowser);
                    return Ok(ToolOutput::llm_only(format!(
                        "Connected via agent-browser (session: {session}). \
                         Accessibility-tree based control. Use browser_navigate to open URLs."
                    )));
                }
                Err(e) => {
                    info!("[AB] agent-browser failed: {e}, trying CDP...");
                }
            }
        }

        // ------- Try 3: CDP on existing debug Chrome -------
        info!("[CDP] Trying CDP fallback...");
        if let Ok(browser) = self.state.cdp_connect().await {
            let pages = browser.pages().await.unwrap_or_default();
            *self.state.active_backend.lock().await = Some(Backend::Cdp);
            return Ok(ToolOutput::llm_only(format!(
                "Connected to Chrome via CDP. {} tab(s) open. \
                 Use browser_navigate to open URLs.",
                pages.len()
            )));
        }

        // ------- Try 4: Launch dedicated Chrome with CDP -------
        info!("[CDP] Launching dedicated Chrome instance...");
        match self.state.cdp_launch_and_connect().await {
            Ok((_browser, n)) => {
                *self.state.active_backend.lock().await = Some(Backend::Cdp);
                Ok(ToolOutput::llm_only(format!(
                    "Launched dedicated Chrome with CDP (fresh profile). {} tab(s). \
                     Note: this is a separate profile — you may need to sign in. \
                     For zero-setup: install the ZeptoBot Bridge extension. \
                     Use browser_navigate to open URLs.",
                    n
                )))
            }
            Err(e) => Ok(ToolOutput::error(format!(
                "All connection methods failed.\n\
                 Best: Install ZeptoBot Bridge extension (chrome://extensions → Load unpacked → zeptobot/extension/).\n\
                 Alt: Install agent-browser (npm install -g agent-browser && agent-browser install).\n\
                 CDP fallback error: {e}"
            ))),
        }
    }
}

// ===========================================================================
// Tool structs (thin wrappers over state.run())
// ===========================================================================

pub struct BrowserClickTool {
    pub state: Arc<BrowserState>,
}

#[async_trait]
impl Tool for BrowserClickTool {
    fn name(&self) -> &str {
        "browser_click"
    }
    fn description(&self) -> &str {
        "Click an element by CSS selector or text content. \
         Examples: selector='button.compose', text='Compose'"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "selector": { "type": "string", "description": "CSS selector" },
                "text": { "type": "string", "description": "Visible text to click" }
            },
            "required": []
        })
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        let selector = args
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        // Judge the button by its visible label (text, aria-label, title or
        // value). The selector is only used when the label cannot be read.
        let label = if selector.is_empty() {
            String::new()
        } else {
            self.state
                .describe_target(Some(&selector))
                .await
                .map(|t| t.label)
                .unwrap_or_default()
        };
        let judged = if text.is_empty() && label.trim().is_empty() {
            selector.clone()
        } else {
            format!("{text} {label}")
        };
        if let Some(word) = super::gate::risky_word(&judged) {
            let detail = format!(
                "Button: {}\nSelector: {}\n(looks like \"{word}\")",
                if text.is_empty() {
                    label.trim()
                } else {
                    text.as_str()
                },
                if selector.is_empty() {
                    "-"
                } else {
                    selector.as_str()
                },
            );
            if !super::gate::approve("Click this in your browser?", &detail).await {
                return Ok(ToolOutput::error(super::gate::denied("browser_click")));
            }
        }
        match self.state.run("click", args).await {
            Ok(r) => Ok(ToolOutput::llm_only(r)),
            Err(e) => Ok(ToolOutput::error(e)),
        }
    }
}

pub struct BrowserTypeTool {
    pub state: Arc<BrowserState>,
}

#[async_trait]
impl Tool for BrowserTypeTool {
    fn name(&self) -> &str {
        "browser_type"
    }
    fn description(&self) -> &str {
        "Type text into an input field. Find by CSS selector, label text, or focused element. \
         Examples: selector='input[name=to]' value='john@example.com'"
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "selector": { "type": "string", "description": "CSS selector for input" },
                "text": { "type": "string", "description": "Find input by label text" },
                "value": { "type": "string", "description": "Text to type" },
                "clear_first": { "type": "boolean", "description": "Clear before typing (default: true)" }
            },
            "required": ["value"]
        })
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        let selector = args.get("selector").and_then(Value::as_str);
        let label_text = args.get("text").and_then(Value::as_str).unwrap_or("");
        // Look at the real field (by selector, or the focused one) rather than
        // trusting the words in the arguments.
        let field = if label_text.is_empty() || selector.is_some() {
            self.state.describe_target(selector).await
        } else {
            None
        };
        let credential = field.as_ref().is_some_and(TargetInfo::is_credential)
            || super::gate::credential_word(&format!("{} {label_text}", selector.unwrap_or("")))
                .is_some();
        if credential {
            let shown = field
                .as_ref()
                .map(|f| format!("{} {}", f.names.trim(), f.input_type))
                .unwrap_or_else(|| format!("{} {label_text}", selector.unwrap_or("")));
            if !super::gate::approve(
                "Type into a password, PIN or card field?",
                &format!("Field: {}", shown.trim()),
            )
            .await
            {
                return Ok(ToolOutput::error(super::gate::denied(
                    "browser_type into a credential field",
                )));
            }
        }
        match self.state.run("type", args).await {
            Ok(r) => Ok(ToolOutput::llm_only(r)),
            Err(e) => Ok(ToolOutput::error(e)),
        }
    }
}

pub struct BrowserReadTool {
    pub state: Arc<BrowserState>,
}

#[async_trait]
impl Tool for BrowserReadTool {
    fn name(&self) -> &str {
        "browser_read"
    }
    fn description(&self) -> &str {
        "Read text from the page — specific element by selector, full body text, or title/URL."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "selector": { "type": "string", "description": "CSS selector to read" },
                "page_text": { "type": "boolean", "description": "Read full page text" }
            },
            "required": []
        })
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        match self.state.run("read", args).await {
            Ok(r) => Ok(ToolOutput::llm_only(r)),
            Err(e) => Ok(ToolOutput::error(e)),
        }
    }
}

pub struct BrowserListElementsTool {
    pub state: Arc<BrowserState>,
}

#[async_trait]
impl Tool for BrowserListElementsTool {
    fn name(&self) -> &str {
        "browser_list_elements"
    }
    fn description(&self) -> &str {
        "List interactive elements (buttons, links, inputs) on the page."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "filter": { "type": "string", "description": "Only show elements containing this text" }
            },
            "required": []
        })
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        match self.state.run("list_elements", args).await {
            Ok(raw) => {
                let elements: Vec<Value> = serde_json::from_str(&raw).unwrap_or_default();
                if elements.is_empty() {
                    return Ok(ToolOutput::llm_only("No interactive elements found."));
                }
                let mut lines = vec![format!("{} interactive elements:", elements.len())];
                for el in &elements {
                    let tag = el["tag"].as_str().unwrap_or("");
                    let text = el["text"].as_str().unwrap_or("");
                    let typ = el["type"].as_str().unwrap_or("");
                    let sel = el["selector"].as_str().unwrap_or("");
                    if !text.is_empty() {
                        lines.push(format!("  <{tag}> \"{text}\" type={typ} sel={sel}"));
                    } else {
                        lines.push(format!("  <{tag}> type={typ} sel={sel}"));
                    }
                }
                Ok(ToolOutput::llm_only(lines.join("\n")))
            }
            Err(e) => Ok(ToolOutput::error(e)),
        }
    }
}

pub struct BrowserNavigateTool {
    pub state: Arc<BrowserState>,
}

#[async_trait]
impl Tool for BrowserNavigateTool {
    fn name(&self) -> &str {
        "browser_navigate"
    }
    fn description(&self) -> &str {
        "Navigate the active Chrome tab to a URL. Waits for load. Use instead of open_url for web apps."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "url": { "type": "string", "description": "URL to navigate to" }
            },
            "required": ["url"]
        })
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        let url = args.get("url").and_then(Value::as_str).unwrap_or("");
        let why = if !super::gate::is_navigable_web_url(url) {
            // file://, javascript:, chrome:// and app links can read local
            // files, run code or change settings.
            Some("Open this in your browser? It is not a web page.")
        } else if super::gate::carries_payload(url) {
            Some("Open this link? It carries a lot of data, which could be your page text.")
        } else {
            None
        };
        if let Some(why) = why {
            if !super::gate::approve(why, url).await {
                return Ok(ToolOutput::error(super::gate::denied("browser_navigate")));
            }
        }
        match self.state.run("navigate", args).await {
            Ok(r) => Ok(ToolOutput::llm_only(r)),
            Err(e) => Ok(ToolOutput::error(e)),
        }
    }
}

pub struct BrowserJsTool {
    pub state: Arc<BrowserState>,
}

#[async_trait]
impl Tool for BrowserJsTool {
    fn name(&self) -> &str {
        "browser_js"
    }
    fn description(&self) -> &str {
        "Execute JavaScript on the active tab. Most powerful browser tool — \
         can do multiple actions in one call. Returns the result."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "code": { "type": "string", "description": "JavaScript to execute" }
            },
            "required": ["code"]
        })
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        // Page scripts run with the user's logged-in session (cookies, mail,
        // banking), so every script is shown to the user first.
        let code = args.get("code").and_then(Value::as_str).unwrap_or("");
        if code.chars().count() > super::gate::MAX_SCRIPT {
            return Ok(ToolOutput::error(super::gate::script_too_long(
                code.chars().count(),
            )));
        }
        if !super::gate::approve("Run this JavaScript in your browser tab?", code).await {
            return Ok(ToolOutput::error(super::gate::denied("browser_js")));
        }
        match self.state.run("execute_js", args).await {
            Ok(r) => Ok(ToolOutput::llm_only(r)),
            Err(e) => Ok(ToolOutput::error(e)),
        }
    }
}

pub struct BrowserWaitForTool {
    pub state: Arc<BrowserState>,
}

#[async_trait]
impl Tool for BrowserWaitForTool {
    fn name(&self) -> &str {
        "browser_wait_for"
    }
    fn description(&self) -> &str {
        "Wait for an element to appear on the page. Returns its text when found. \
         Much faster than wait + screenshot."
    }
    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "selector": { "type": "string", "description": "CSS selector to wait for" },
                "text": { "type": "string", "description": "Wait for text to appear" },
                "timeout_ms": { "type": "integer", "description": "Max wait ms (default: 5000)" }
            },
            "required": []
        })
    }
    fn category(&self) -> ToolCategory {
        ToolCategory::Shell
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> ZeptoResult<ToolOutput> {
        match self.state.run("wait_for", args).await {
            Ok(r) => Ok(ToolOutput::llm_only(r)),
            Err(e) => Ok(ToolOutput::error(e)),
        }
    }
}

// ===========================================================================
// Factory
// ===========================================================================

pub fn all_browser_tools() -> (Arc<BrowserState>, Vec<Box<dyn Tool>>) {
    let state = Arc::new(BrowserState::new());
    let tools: Vec<Box<dyn Tool>> = vec![
        Box::new(BrowserConnectTool {
            state: state.clone(),
        }),
        Box::new(BrowserClickTool {
            state: state.clone(),
        }),
        Box::new(BrowserTypeTool {
            state: state.clone(),
        }),
        Box::new(BrowserReadTool {
            state: state.clone(),
        }),
        Box::new(BrowserListElementsTool {
            state: state.clone(),
        }),
        Box::new(BrowserNavigateTool {
            state: state.clone(),
        }),
        Box::new(BrowserJsTool {
            state: state.clone(),
        }),
        Box::new(BrowserWaitForTool {
            state: state.clone(),
        }),
    ];
    (state, tools)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_must_be_a_chrome_extension() {
        let ext = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";
        assert!(origin_allowed(Some(ext)));
        assert!(!origin_allowed(None));
        assert!(!origin_allowed(Some("https://evil.example")));
        assert!(!origin_allowed(Some("null")));
        assert!(!origin_allowed(Some("chrome-extension://short")));
        assert!(!origin_allowed(Some(
            "chrome-extension://ABCDEFGHIJKLMNOPABCDEFGHIJKLMNOP"
        )));
    }

    /// Runs the real bridge handshake over a socket, against a temporary HOME.
    #[tokio::test]
    async fn bridge_handshake_end_to_end() {
        use crate::tools::bridge_auth::{proof, random_hex, verify, CLIENT_LABEL, SERVER_LABEL};
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let home = std::env::temp_dir().join(format!("zeptobot-test-{}", random_hex(6)));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("HOME", &home);
        std::env::remove_var("ZEPTOBOT_EXTENSION_ID");
        let code = crate::tools::bridge_auth::load_or_create_code().unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = BrowserState::new();
        let shared = BridgeShared {
            ws_tx: state.ws_tx.clone(),
            pending: state.pending.clone(),
            connected: state.ws_connected.clone(),
            notify: state.ws_notify.clone(),
            generation: state.ws_generation.clone(),
            handshakes: Arc::new(tokio::sync::Semaphore::new(MAX_PENDING_HANDSHAKES)),
        };
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let slot = shared.handshakes.clone().try_acquire_owned().unwrap();
                let shared = shared.clone();
                tokio::spawn(async move {
                    let _ = serve_bridge_connection(stream, shared, slot).await;
                });
            }
        });

        let request = |origin: &str| {
            let mut req = format!("ws://{addr}").into_client_request().unwrap();
            req.headers_mut().insert("origin", origin.parse().unwrap());
            req
        };
        let ext_origin = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

        // A web page cannot even open the socket.
        assert!(
            tokio_tungstenite::connect_async(request("https://evil.example"))
                .await
                .is_err()
        );

        // Runs the client side; returns the last message type the server sent.
        async fn pair(
            req: tokio_tungstenite::tungstenite::handshake::client::Request,
            code: &str,
        ) -> (
            String,
            Option<
                tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
            >,
        ) {
            let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();
            let cn = random_hex(16);
            ws.send(Message::Text(
                json!({"type":"hello","nonce":cn}).to_string(),
            ))
            .await
            .unwrap();
            let Some(Ok(Message::Text(t))) = ws.next().await else {
                panic!("no challenge")
            };
            let ch: Value = serde_json::from_str(&t).unwrap();
            let sn = ch["nonce"].as_str().unwrap().to_string();
            // The server proves it holds the real code (checked with the real code).
            assert!(verify(
                &crate::tools::bridge_auth::load_or_create_code().unwrap(),
                SERVER_LABEL,
                &cn,
                &sn,
                ch["proof"].as_str().unwrap()
            ));
            let p = proof(code, CLIENT_LABEL, &cn, &sn);
            ws.send(Message::Text(json!({"type":"auth","proof":p}).to_string()))
                .await
                .unwrap();
            match ws.next().await {
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).unwrap();
                    (v["type"].as_str().unwrap_or("").to_string(), Some(ws))
                }
                _ => ("closed".into(), None),
            }
        }

        // Wrong code: rejected, and the bridge stays unconnected.
        let (kind, _) = pair(request(ext_origin), &random_hex(32)).await;
        assert_eq!(kind, "rejected");
        assert!(!state.ws_connected.load(Ordering::Relaxed));

        // A client that stalls in the handshake does not block the real one.
        let stalled = tokio_tungstenite::connect_async(request(ext_origin))
            .await
            .unwrap();

        // Right code: ready, and commands flow both ways.
        let (kind, ws) = pair(request(ext_origin), &code).await;
        assert_eq!(kind, "ready");
        let mut ws = ws.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(state.ws_connected.load(Ordering::Relaxed));
        tokio::spawn(async move {
            if let Some(Ok(Message::Text(t))) = ws.next().await {
                let cmd: Value = serde_json::from_str(&t).unwrap();
                let reply = json!({"id": cmd["id"], "success": true, "result": "pong"});
                ws.send(Message::Text(reply.to_string())).await.unwrap();
                let _ = ws.next().await;
            }
        });
        assert_eq!(state.ws_cmd("get_tabs", json!({})).await.unwrap(), "pong");
        drop(stalled);

        // "New code" cuts off the paired extension.
        crate::tools::bridge_auth::reset_code().unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!state.ws_connected.load(Ordering::Relaxed));
        assert!(state.ws_cmd("get_tabs", json!({})).await.is_err());

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn devtools_active_port_parsing() {
        assert_eq!(
            parse_devtools_active_port("51234\n/devtools/browser/0b1c-uuid\n"),
            Some((51234, "/devtools/browser/0b1c-uuid".to_string()))
        );
        assert_eq!(parse_devtools_active_port("0\n/devtools/browser/x"), None);
        assert_eq!(parse_devtools_active_port("9222\n/json"), None);
        assert_eq!(parse_devtools_active_port(""), None);
    }
}
