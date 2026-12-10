//! Native Olo Desktop IPC backend (`olo-wayland-*.sock` + `olo-menus-<pid>.sock`).
//!
//! Provides four Olo-native capabilities directly over local Unix sockets:
//! 1. Compositor IPC: window management, compositor screenshots, Unicode `insert_text`,
//!    evdev key chords, and occlusion-safe window-scoped clicks (`MoveOn` + `ButtonOn`).
//! 2. Widget-tree grounding: reads Olo's AccessKit widget trees from `olo-menus-<pid>.sock`,
//!    supporting both deterministic `--role`/`--name` targeting (zero LLM latency) and
//!    Set-of-Mark + `gemini-decision-1` natural-language targeting (falling back to 2-stage
//!    visual grid when a window has no native Olo tree).
//! 3. Menu-bar inspection & direct command invocation (`menus` / `invoke`).
//! 4. Event-driven settle detection (`SubscribeTo` `Painted`/`Windows`/`Focus`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::time::timeout;

use crate::decisions::{DecisionsClient, Question, MAX_CHOICES_PER_CALL};
use crate::dom::{ActionableElement, ElementRect};
use crate::error::{Result, UicError};
use crate::vision::{annotate_screenshot_jpeg, draw_grid_overlay_jpeg, encode_rgb_jpeg};

const EVDEV_BTN_LEFT: u32 = 0x110;
const EVDEV_BTN_RIGHT: u32 = 0x111;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloFrame {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloWindow {
    pub id: u64,
    pub app_id: String,
    pub title: String,
    #[serde(default)]
    pub pid: Option<i32>,
    #[serde(default)]
    pub workspace: u32,
    #[serde(default)]
    pub minimized: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub zoomed: bool,
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub surface: Option<u32>,
    #[serde(default)]
    pub frame: Option<OloFrame>,
    #[serde(default)]
    pub content: Option<OloFrame>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloMode {
    pub width: i32,
    pub height: i32,
    #[serde(default)]
    pub refresh: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloOutput {
    pub name: String,
    #[serde(default)]
    pub current_mode: Option<OloMode>,
    #[serde(default = "default_scale")]
    pub scale: f64,
    #[serde(default)]
    pub position: [i32; 2],
    #[serde(default)]
    pub main: bool,
}

fn default_scale() -> f64 {
    1.0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloMenuEntry {
    #[serde(default)]
    pub path: Vec<String>,
    pub label: String,
    pub command: String,
    #[serde(default)]
    pub keys: Option<String>,
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub checked: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OloMenus {
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub entries: Vec<OloMenuEntry>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OloUiNode {
    pub id: u64,
    #[serde(default)]
    pub parent: Option<u64>,
    pub role: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub value: Option<String>,
    #[serde(default)]
    pub x: f32,
    #[serde(default)]
    pub y: f32,
    #[serde(default)]
    pub width: f32,
    #[serde(default)]
    pub height: f32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub clickable: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub checked: Option<bool>,
    #[serde(default)]
    pub selected: Option<bool>,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub offscreen: bool,
    #[serde(default)]
    pub busy: bool,
    #[serde(default)]
    pub command: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloWindowTree {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub width: i32,
    #[serde(default)]
    pub height: i32,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub layer: Option<String>,
    #[serde(default)]
    pub surface: Option<u32>,
    #[serde(default)]
    pub nodes: Vec<OloUiNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloClickOutcome {
    pub target: String,
    pub method: String,
    pub window_id: Option<u64>,
    pub x: f64,
    pub y: f64,
    pub confidence: f64,
    pub settled: bool,
    pub elapsed_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matched_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloAssertOutcome {
    pub condition: String,
    pub passed: bool,
    pub probability: f64,
    pub confidence: f64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloChoiceOutcome {
    pub question: String,
    pub choice: String,
    pub confidence: f64,
    pub probabilities: BTreeMap<String, f64>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OloInvokeOutcome {
    pub command: String,
    pub label: String,
    pub ok: bool,
    pub settled: bool,
    pub elapsed_ms: u64,
}

/// Client for Olo Desktop's compositor IPC and per-app AccessKit/menu sockets.
#[derive(Debug, Clone)]
pub struct OloClient {
    socket_path: PathBuf,
    runtime_dir: PathBuf,
}

impl OloClient {
    /// Discover the active Olo compositor socket from an explicit path, `UIC_OLO_SOCKET`,
    /// `OLO_SOCKET`, `$XDG_RUNTIME_DIR/olo-vnc/olo-wayland-*.sock`, or `$XDG_RUNTIME_DIR/olo-wayland-*.sock`.
    pub fn discover(explicit: Option<&Path>) -> Result<Self> {
        if let Some(p) = explicit {
            return Self::from_socket(p.to_path_buf());
        }
        for var in ["UIC_OLO_SOCKET", "OLO_SOCKET"] {
            if let Ok(val) = std::env::var(var) {
                let p = PathBuf::from(val);
                if p.exists() {
                    return Self::from_socket(p);
                }
            }
        }
        let xdg = std::env::var("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("/run/user/1000"));
        let candidates = [xdg.join("olo-vnc"), xdg];
        for dir in &candidates {
            if let Some(sock) = find_olo_socket_in(dir) {
                return Self::from_socket(sock);
            }
        }
        Err(UicError::Config(
            "could not find Olo compositor socket (set --olo-socket or UIC_OLO_SOCKET)".into(),
        ))
    }

    pub fn from_socket(socket_path: PathBuf) -> Result<Self> {
        if !socket_path.exists() {
            return Err(UicError::Config(format!(
                "Olo socket does not exist: {}",
                socket_path.display()
            )));
        }
        let runtime_dir = socket_path
            .parent()
            .map(Path::to_path_buf)
            .ok_or_else(|| UicError::Config("Olo socket has no parent directory".into()))?;
        Ok(Self {
            socket_path,
            runtime_dir,
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.runtime_dir
    }

    /// Send one newline-delimited JSON request to `olo-wayland-*.sock` and read one reply line.
    pub async fn request(&self, payload: &Value) -> Result<Value> {
        unix_json_rpc(&self.socket_path, payload, Duration::from_secs(5)).await
    }

    /// Send one newline-delimited JSON request to an app's `olo-menus-<pid>.sock`.
    pub async fn app_request(&self, pid: i32, payload: &Value) -> Result<Value> {
        let sock = self.runtime_dir.join(format!("olo-menus-{pid}.sock"));
        unix_json_rpc(&sock, payload, Duration::from_secs(3)).await
    }

    pub async fn list_windows(&self) -> Result<Vec<OloWindow>> {
        let reply = self.request(&json!({"type": "list_windows"})).await?;
        let arr = reply
            .get("windows")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        serde_json::from_value(arr)
            .map_err(|e| UicError::Olo(format!("failed to parse Olo windows: {e}")))
    }

    pub async fn outputs(&self) -> Result<Vec<OloOutput>> {
        let reply = self.request(&json!({"type": "outputs"})).await?;
        let arr = reply
            .get("outputs")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new()));
        serde_json::from_value(arr)
            .map_err(|e| UicError::Olo(format!("failed to parse Olo outputs: {e}")))
    }

    pub async fn activate(&self, window_id: u64) -> Result<()> {
        let reply = self
            .request(&json!({"type": "activate", "id": window_id}))
            .await?;
        check_ok_reply(&reply)
    }

    pub async fn close(&self, window_id: u64) -> Result<()> {
        let reply = self
            .request(&json!({"type": "close", "id": window_id}))
            .await?;
        check_ok_reply(&reply)
    }

    pub async fn minimize(&self, window_id: u64) -> Result<()> {
        let reply = self
            .request(&json!({"type": "minimize", "id": window_id}))
            .await?;
        check_ok_reply(&reply)
    }

    pub async fn zoom(&self, window_id: u64) -> Result<()> {
        let reply = self
            .request(&json!({"type": "toggle_zoom", "id": window_id}))
            .await?;
        check_ok_reply(&reply)
    }

    pub async fn place(
        &self,
        window_id: u64,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<()> {
        let reply = self
            .request(&json!({
                "type": "place",
                "id": window_id,
                "frame": {"x": x, "y": y, "width": width, "height": height}
            }))
            .await?;
        check_ok_reply(&reply)
    }

    pub async fn tile_app(&self, app_id: &str) -> Result<()> {
        let reply = self
            .request(&json!({"type": "tile_app", "app_id": app_id}))
            .await?;
        check_ok_reply(&reply)
    }

    /// Resolve a target window by explicit ID, substring match on title/app_id, or focused window.
    pub async fn resolve_window(
        &self,
        window_id: Option<u64>,
        app_or_title: Option<&str>,
    ) -> Result<Option<OloWindow>> {
        let wins = self.list_windows().await?;
        if let Some(id) = window_id {
            return Ok(wins.into_iter().find(|w| w.id == id));
        }
        if let Some(q) = app_or_title {
            let ql = q.to_lowercase();
            if let Some(w) = wins.iter().find(|w| {
                !w.minimized
                    && (w.app_id.to_lowercase().contains(&ql)
                        || w.title.to_lowercase().contains(&ql))
            }) {
                return Ok(Some(w.clone()));
            }
            return Ok(wins.into_iter().find(|w| {
                w.app_id.to_lowercase().contains(&ql) || w.title.to_lowercase().contains(&ql)
            }));
        }
        if let Some(focused) = wins.iter().find(|w| w.focused && !w.minimized) {
            return Ok(Some(focused.clone()));
        }
        Ok(wins.into_iter().find(|w| !w.minimized))
    }

    /// Capture a PNG screenshot directly from Olo's compositor.
    /// Writes into `runtime_dir` (shared between host and container) and removes the temp file.
    pub async fn screenshot_png(&self, window_id: Option<u64>) -> Result<Vec<u8>> {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_path = self
            .runtime_dir
            .join(format!("uic-shot-{}-{nonce}.png", std::process::id()));
        let mut req = json!({
            "type": "screenshot",
            "path": tmp_path.to_string_lossy(),
        });
        if let Some(id) = window_id {
            req["window"] = json!(id);
        }
        let reply = self.request(&req).await?;
        let res = check_ok_reply(&reply);
        let bytes = if res.is_ok() {
            tokio::fs::read(&tmp_path).await.map_err(|e| {
                UicError::Olo(format!(
                    "failed to read Olo screenshot {}: {e}",
                    tmp_path.display()
                ))
            })
        } else {
            Err(res.unwrap_err())
        };
        let _ = tokio::fs::remove_file(&tmp_path).await;
        bytes
    }

    /// Capture the desktop or a single window as a JPEG along with its pixel dimensions.
    pub async fn screenshot_jpeg(&self, window_id: Option<u64>, quality: u8) -> Result<(Vec<u8>, u32, u32)> {
        let png = self.screenshot_png(window_id).await?;
        let img = image::load_from_memory(&png)
            .map_err(|e| UicError::Vision(format!("failed to decode Olo PNG: {e}")))?
            .to_rgb8();
        let (w, h) = img.dimensions();
        let jpeg = encode_rgb_jpeg(&img, quality)?;
        Ok((jpeg, w, h))
    }

    /// Read the AccessKit widget tree(s) for a specific Olo window (requires native Olo app PID).
    pub async fn window_trees(&self, win: &OloWindow) -> Result<Vec<OloWindowTree>> {
        let Some(pid) = win.pid.filter(|&p| p > 0) else {
            return Ok(Vec::new());
        };
        let sock = self.runtime_dir.join(format!("olo-menus-{pid}.sock"));
        if !sock.exists() {
            return Ok(Vec::new());
        }
        let reply = self.app_request(pid, &json!({"tree": true})).await?;
        let trees: Vec<OloWindowTree> = serde_json::from_value(reply)
            .map_err(|e| UicError::Olo(format!("failed to parse Olo widget tree: {e}")))?;
        if let Some(surface) = win.surface {
            let matched: Vec<OloWindowTree> = trees
                .iter()
                .filter(|t| t.surface == Some(surface))
                .cloned()
                .collect();
            if !matched.is_empty() {
                return Ok(matched);
            }
        }
        Ok(trees)
    }

    /// Read all live native Olo widget trees across all `olo-menus-*.sock` sockets in `runtime_dir`.
    pub async fn all_native_trees(&self) -> Result<Vec<(i32, OloWindowTree)>> {
        let mut out = Vec::new();
        let mut rd = tokio::fs::read_dir(&self.runtime_dir)
            .await
            .map_err(|e| UicError::Olo(format!("failed to read runtime dir: {e}")))?;
        while let Some(entry) = rd
            .next_entry()
            .await
            .map_err(|e| UicError::Olo(format!("failed to scan runtime dir: {e}")))?
        {
            let name = entry.file_name().to_string_lossy().to_string();
            if let Some(pid_str) = name
                .strip_prefix("olo-menus-")
                .and_then(|s| s.strip_suffix(".sock"))
            {
                if let Ok(pid) = pid_str.parse::<i32>() {
                    if let Ok(val) = self.app_request(pid, &json!({"tree": true})).await {
                        if let Ok(trees) = serde_json::from_value::<Vec<OloWindowTree>>(val) {
                            for t in trees {
                                out.push((pid, t));
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// List menu-bar entries for an Olo window.
    pub async fn menus(&self, win: &OloWindow) -> Result<OloMenus> {
        let pid = win.pid.filter(|&p| p > 0).ok_or_else(|| {
            UicError::Olo(format!(
                "window {} ({}) has no native Olo menu socket",
                win.id, win.app_id
            ))
        })?;
        let req = match win.surface {
            Some(surface) => json!({"menus_in": surface}),
            None => json!({"menus": true}),
        };
        let reply = self.app_request(pid, &req).await?;
        if reply.get("unscoped").and_then(Value::as_bool) == Some(true) {
            let fallback = self.app_request(pid, &json!({"menus": true})).await?;
            return serde_json::from_value(fallback)
                .map_err(|e| UicError::Olo(format!("failed to parse Olo menus: {e}")));
        }
        serde_json::from_value(reply)
            .map_err(|e| UicError::Olo(format!("failed to parse Olo menus: {e}")))
    }

    /// Invoke a menu command by exact command id, `"Menu > Label"` path, or case-insensitive label.
    pub async fn invoke_menu(
        &self,
        win: &OloWindow,
        command_or_label: &str,
        settle: bool,
    ) -> Result<OloInvokeOutcome> {
        let t0 = Instant::now();
        let pid = win.pid.filter(|&p| p > 0).ok_or_else(|| {
            UicError::Olo(format!(
                "window {} ({}) has no native Olo menu socket",
                win.id, win.app_id
            ))
        })?;
        let menus = self.menus(win).await?;
        let matched = match_menu_entry(&menus.entries, command_or_label).ok_or_else(|| {
            UicError::TargetNotFound(format!(
                "menu command '{command_or_label}' not found in {}",
                win.title
            ))
        })?;

        let req = match win.surface {
            Some(surface) => json!({"invoke_in": {"surface": surface, "command": matched.command}}),
            None => json!({"invoke": matched.command}),
        };
        let mut reply = self.app_request(pid, &req).await?;
        if reply.get("unscoped").and_then(Value::as_bool) == Some(true) {
            reply = self
                .app_request(pid, &json!({"invoke": matched.command}))
                .await?;
        }
        let ok = reply.get("ok").and_then(Value::as_bool).unwrap_or(false);
        let settled = if settle && ok {
            self.wait_settled(Duration::from_millis(250), Duration::from_secs(2))
                .await
        } else {
            false
        };
        Ok(OloInvokeOutcome {
            command: matched.command.clone(),
            label: matched.label.clone(),
            ok,
            settled,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        })
    }

    /// Send synthetic input events to `olo-app-server`.
    pub async fn synthetic(&self, events: Vec<Value>) -> Result<()> {
        let reply = self
            .request(&json!({"type": "synthetic", "events": events}))
            .await?;
        check_ok_reply(&reply)
    }

    /// Global logical-coordinate click.
    pub async fn click_xy(&self, x: f64, y: f64, right: bool, double: bool) -> Result<()> {
        let btn = if right { EVDEV_BTN_RIGHT } else { EVDEV_BTN_LEFT };
        let mut events = vec![
            json!({"type": "move", "x": x, "y": y}),
            json!({"type": "button", "button": btn, "pressed": true}),
            json!({"type": "button", "button": btn, "pressed": false}),
        ];
        if double {
            events.push(json!({"type": "button", "button": btn, "pressed": true}));
            events.push(json!({"type": "button", "button": btn, "pressed": false}));
        }
        self.synthetic(events).await
    }

    /// Occlusion-safe window-scoped click (`MoveOn` + `ButtonOn`) in window content coordinates.
    pub async fn click_on_window(
        &self,
        window_id: u64,
        x: f64,
        y: f64,
        right: bool,
        double: bool,
    ) -> Result<()> {
        let btn = if right { EVDEV_BTN_RIGHT } else { EVDEV_BTN_LEFT };
        let mut events = vec![
            json!({"type": "move_on", "window": window_id, "x": x, "y": y}),
            json!({"type": "button_on", "window": window_id, "button": btn, "pressed": true}),
            json!({"type": "button_on", "window": window_id, "button": btn, "pressed": false}),
        ];
        if double {
            events.push(json!({"type": "button_on", "window": window_id, "button": btn, "pressed": true}));
            events.push(json!({"type": "button_on", "window": window_id, "button": btn, "pressed": false}));
        }
        self.synthetic(events).await
    }

    /// Inject Unicode text directly via Olo's `InsertText` IPC (no keymap drift).
    pub async fn insert_text(&self, text: &str) -> Result<()> {
        let reply = self
            .request(&json!({"type": "insert_text", "text": text}))
            .await?;
        check_ok_reply(&reply)
    }

    /// Press a key chord such as `"Enter"`, `"Escape"`, `"Cmd+S"`, or `"Ctrl+Shift+T"`.
    pub async fn press_key_chord(&self, chord: &str) -> Result<()> {
        let codes = parse_key_chord(chord)?;
        let reply = self
            .request(&json!({"type": "press_keys", "keys": codes}))
            .await?;
        check_ok_reply(&reply)
    }

    /// Wait until Olo emits no `Painted`/`Windows`/`Focus` events for `quiet`, up to `max_wait`.
    pub async fn wait_settled(&self, quiet: Duration, max_wait: Duration) -> bool {
        let Ok(stream) = UnixStream::connect(&self.socket_path).await else {
            tokio::time::sleep(quiet).await;
            return false;
        };
        let (read_half, mut write_half) = stream.into_split();
        let sub = "{\"type\":\"subscribe_to\",\"events\":[\"Painted\",\"Windows\",\"Focus\"]}\n";
        if write_half.write_all(sub.as_bytes()).await.is_err() {
            tokio::time::sleep(quiet).await;
            return false;
        }
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        // Consume initial subscription ack if any.
        let _ = timeout(Duration::from_millis(100), reader.read_line(&mut line)).await;

        let deadline = Instant::now() + max_wait;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let remaining = deadline - now;
            let step = quiet.min(remaining);
            line.clear();
            match timeout(step, reader.read_line(&mut line)).await {
                Err(_) => return true, // quiet window elapsed with no new events
                Ok(Ok(0)) => return true,
                Ok(Ok(_)) => continue, // saw an event, keep waiting for quiet
                Ok(Err(_)) => return false,
            }
        }
    }

    /// Deterministic widget-tree click by `--role` and/or `--name` (zero LLM latency).
    pub async fn click_node(
        &self,
        win: &OloWindow,
        role: Option<&str>,
        name: Option<&str>,
        index: usize,
        right: bool,
        double: bool,
        settle: bool,
    ) -> Result<OloClickOutcome> {
        let t0 = Instant::now();
        let trees = self.window_trees(win).await?;
        let matches = find_matching_nodes(&trees, role, name);
        let node = matches.get(index).ok_or_else(|| {
            UicError::TargetNotFound(format!(
                "no Olo widget matched role={role:?} name={name:?} index={index} in '{}'",
                win.title
            ))
        })?;
        let cx = (node.x + node.width / 2.0) as f64;
        let cy = (node.y + node.height / 2.0) as f64;

        if let Some(cmd) = &node.command {
            let _ = self.invoke_menu(win, cmd, false).await?;
        } else {
            self.click_on_window(win.id, cx, cy, right, double).await?;
        }
        let settled = if settle {
            self.wait_settled(Duration::from_millis(250), Duration::from_secs(2))
                .await
        } else {
            false
        };
        Ok(OloClickOutcome {
            target: format!("role={role:?} name={name:?}"),
            method: "tree-exact".into(),
            window_id: Some(win.id),
            x: cx,
            y: cy,
            confidence: 1.0,
            settled,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            matched_role: Some(node.role.clone()),
            matched_name: node.name.clone(),
        })
    }

    /// Natural-language click using Olo's native widget tree + Set-of-Mark + `gemini-decision-1`.
    /// Falls back to a 2-stage coarse-to-fine visual grid when the target window has no native tree.
    pub async fn click_target(
        &self,
        decisions: &DecisionsClient,
        target: &str,
        window_id: Option<u64>,
        right: bool,
        double: bool,
        settle: bool,
        annotate_out: Option<&Path>,
    ) -> Result<OloClickOutcome> {
        let t0 = Instant::now();
        let win = self.resolve_window(window_id, None).await?;

        if let Some(ref w) = win {
            let trees = self.window_trees(w).await?;
            let (content_ox, content_oy) = window_content_offset(w);
            let elements = trees_to_actionable(w, &trees, false);
            if !elements.is_empty() {
                let (raw_jpeg, img_w, img_h) = self.screenshot_jpeg(Some(w.id), 82).await?;
                let frame_w = w
                    .frame
                    .as_ref()
                    .map(|f| f.width as f64)
                    .filter(|&v| v > 0.0)
                    .unwrap_or(img_w as f64);
                let frame_h = w
                    .frame
                    .as_ref()
                    .map(|f| f.height as f64)
                    .filter(|&v| v > 0.0)
                    .unwrap_or(img_h as f64);
                let capped: Vec<ActionableElement> =
                    elements.into_iter().take(MAX_CHOICES_PER_CALL - 1).collect();
                let annotated = annotate_screenshot_jpeg(&raw_jpeg, &capped, frame_w, frame_h, 82)?;
                if let Some(out_path) = annotate_out {
                    let _ = tokio::fs::write(out_path, &annotated).await;
                }

                let mut criteria = BTreeMap::new();
                for el in &capped {
                    criteria.insert(el.index.to_string(), el.describe());
                }
                criteria.insert("NONE".into(), "Target is not visible in this window".into());

                let mut questions = BTreeMap::new();
                questions.insert(
                    "target".into(),
                    Question::Choice {
                        instructions: format!(
                            "Which numbered red badge [1]..[{}] in this Olo window corresponds to: \"{target}\"? Return NONE if not visible.",
                            capped.len()
                        ),
                        criteria,
                    },
                );

                let resp = decisions
                    .decide(
                        vec![
                            DecisionsClient::image_block_jpeg(&annotated),
                            DecisionsClient::text_block(format!(
                                "Window: \"{}\" ({}). Choose the exact numbered widget matching: {target}",
                                w.title, w.app_id
                            )),
                        ],
                        questions,
                    )
                    .await?;

                let (choice, confidence, _) = resp
                    .answers
                    .get("target")
                    .and_then(|a| a.as_choice())
                    .ok_or_else(|| {
                        UicError::DecisionsApi("missing target choice answer".into())
                    })?;

                if choice == "NONE" {
                    return Err(UicError::TargetNotFound(format!(
                        "Olo widget '{target}' not visible in '{}'",
                        w.title
                    )));
                }
                let idx: usize = choice.parse().map_err(|_| {
                    UicError::DecisionsApi(format!("invalid widget index '{choice}'"))
                })?;
                let chosen = capped
                    .iter()
                    .find(|e| e.index == idx)
                    .ok_or_else(|| UicError::TargetNotFound(format!("widget index {idx} out of range")))?;

                // Convert frame-relative badge center back to content-relative coordinates for MoveOn/ButtonOn.
                let click_x = (chosen.rect.cx - content_ox).max(0.0);
                let click_y = (chosen.rect.cy - content_oy).max(0.0);
                self.click_on_window(w.id, click_x, click_y, right, double)
                    .await?;
                let settled = if settle {
                    self.wait_settled(Duration::from_millis(250), Duration::from_secs(2))
                        .await
                } else {
                    false
                };
                return Ok(OloClickOutcome {
                    target: target.to_string(),
                    method: "tree-som".into(),
                    window_id: Some(w.id),
                    x: click_x,
                    y: click_y,
                    confidence,
                    settled,
                    elapsed_ms: t0.elapsed().as_millis() as u64,
                    matched_role: Some(chosen.role.clone()),
                    matched_name: Some(chosen.label.clone()),
                });
            }
        }

        // Vision fallback: 2-stage coarse-to-fine grid over full compositor screenshot.
        let png = self.screenshot_png(None).await?;
        let full = image::load_from_memory(&png)
            .map_err(|e| UicError::Vision(format!("failed to decode Olo PNG: {e}")))?
            .to_rgb8();
        let (img_w, img_h) = full.dimensions();
        let (coarse_jpeg, coarse_cells) = draw_grid_overlay_jpeg(&full, 6, 4, 80)?;
        if let Some(out_path) = annotate_out {
            let _ = tokio::fs::write(out_path, &coarse_jpeg).await;
        }

        let mut coarse_criteria = BTreeMap::new();
        for (i, (c, r)) in coarse_cells.iter().enumerate() {
            coarse_criteria.insert((i + 1).to_string(), format!("Grid cell [{}] (col {}, row {})", i + 1, c + 1, r + 1));
        }
        coarse_criteria.insert("NONE".into(), "Target is not visible on the desktop".into());

        let mut q1 = BTreeMap::new();
        q1.insert(
            "cell".into(),
            Question::Choice {
                instructions: format!(
                    "Which numbered grid cell [1]..[{}] contains: \"{target}\"? Return NONE if not visible.",
                    coarse_cells.len()
                ),
                criteria: coarse_criteria,
            },
        );
        let r1 = decisions
            .decide(vec![DecisionsClient::image_block_jpeg(&coarse_jpeg)], q1)
            .await?;
        let (c1_str, _, _) = r1
            .answers
            .get("cell")
            .and_then(|a| a.as_choice())
            .ok_or_else(|| UicError::DecisionsApi("missing coarse cell answer".into()))?;
        if c1_str == "NONE" {
            return Err(UicError::TargetNotFound(format!(
                "target '{target}' not visible on Olo desktop"
            )));
        }
        let c1_idx: usize = c1_str
            .parse::<usize>()
            .map_err(|_| UicError::DecisionsApi(format!("invalid coarse cell '{c1_str}'")))?;
        let &(col, row) = coarse_cells
            .get(c1_idx.saturating_sub(1))
            .ok_or_else(|| UicError::TargetNotFound("coarse cell out of range".into()))?;

        let cell_w = img_w as f64 / 6.0;
        let cell_h = img_h as f64 / 4.0;
        let crop_x0 = ((col as f64 - 0.25) * cell_w).max(0.0).floor() as u32;
        let crop_y0 = ((row as f64 - 0.25) * cell_h).max(0.0).floor() as u32;
        let crop_x1 = ((col as f64 + 1.25) * cell_w).min(img_w as f64).ceil() as u32;
        let crop_y1 = ((row as f64 + 1.25) * cell_h).min(img_h as f64).ceil() as u32;
        let crop_w = (crop_x1 - crop_x0).max(1);
        let crop_h = (crop_y1 - crop_y0).max(1);
        let cropped = image::imageops::crop_imm(&full, crop_x0, crop_y0, crop_w, crop_h).to_image();

        let (fine_jpeg, fine_cells) = draw_grid_overlay_jpeg(&cropped, 5, 5, 85)?;
        let mut fine_criteria = BTreeMap::new();
        for (i, (c, r)) in fine_cells.iter().enumerate() {
            fine_criteria.insert((i + 1).to_string(), format!("Cell [{}] (col {}, row {})", i + 1, c + 1, r + 1));
        }
        let mut q2 = BTreeMap::new();
        q2.insert(
            "cell".into(),
            Question::Choice {
                instructions: format!(
                    "Which numbered cell [1]..[{}] is centered on: \"{target}\"?",
                    fine_cells.len()
                ),
                criteria: fine_criteria,
            },
        );
        let r2 = decisions
            .decide(vec![DecisionsClient::image_block_jpeg(&fine_jpeg)], q2)
            .await?;
        let (c2_str, confidence, _) = r2
            .answers
            .get("cell")
            .and_then(|a| a.as_choice())
            .ok_or_else(|| UicError::DecisionsApi("missing fine cell answer".into()))?;
        let c2_idx: usize = c2_str
            .parse::<usize>()
            .map_err(|_| UicError::DecisionsApi(format!("invalid fine cell '{c2_str}'")))?;
        let &(fcol, frow) = fine_cells
            .get(c2_idx.saturating_sub(1))
            .ok_or_else(|| UicError::TargetNotFound("fine cell out of range".into()))?;

        let scale = self
            .outputs()
            .await
            .ok()
            .and_then(|o| o.first().map(|out| out.scale))
            .filter(|&s| s > 0.0)
            .unwrap_or(1.0);
        let px_x = crop_x0 as f64 + (fcol as f64 + 0.5) * (crop_w as f64 / 5.0);
        let px_y = crop_y0 as f64 + (frow as f64 + 0.5) * (crop_h as f64 / 5.0);
        let log_x = px_x / scale;
        let log_y = px_y / scale;

        self.click_xy(log_x, log_y, right, double).await?;
        let settled = if settle {
            self.wait_settled(Duration::from_millis(250), Duration::from_secs(2))
                .await
        } else {
            false
        };
        Ok(OloClickOutcome {
            target: target.to_string(),
            method: "vision-grid".into(),
            window_id: win.map(|w| w.id),
            x: log_x,
            y: log_y,
            confidence,
            settled,
            elapsed_ms: t0.elapsed().as_millis() as u64,
            matched_role: None,
            matched_name: None,
        })
    }

    pub async fn assert_condition(
        &self,
        decisions: &DecisionsClient,
        condition: &str,
        window_id: Option<u64>,
    ) -> Result<OloAssertOutcome> {
        let t0 = Instant::now();
        let (jpeg, _, _) = self.screenshot_jpeg(window_id, 82).await?;
        let mut questions = BTreeMap::new();
        questions.insert(
            "check".into(),
            Question::Noul {
                instructions: format!(
                    "Is the following condition true on this Olo desktop screenshot? {condition}"
                ),
            },
        );
        let resp = decisions
            .decide(vec![DecisionsClient::image_block_jpeg(&jpeg)], questions)
            .await?;
        let (passed, probability, confidence) = resp
            .answers
            .get("check")
            .and_then(|a| a.as_noul())
            .ok_or_else(|| UicError::DecisionsApi("missing check noul answer".into()))?;
        Ok(OloAssertOutcome {
            condition: condition.to_string(),
            passed,
            probability,
            confidence,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        })
    }

    pub async fn choose(
        &self,
        decisions: &DecisionsClient,
        question: &str,
        options: BTreeMap<String, String>,
        window_id: Option<u64>,
    ) -> Result<OloChoiceOutcome> {
        let t0 = Instant::now();
        let (jpeg, _, _) = self.screenshot_jpeg(window_id, 82).await?;
        let mut questions = BTreeMap::new();
        questions.insert(
            "state".into(),
            Question::Choice {
                instructions: question.to_string(),
                criteria: options,
            },
        );
        let resp = decisions
            .decide(vec![DecisionsClient::image_block_jpeg(&jpeg)], questions)
            .await?;
        let (choice, confidence, probs) = resp
            .answers
            .get("state")
            .and_then(|a| a.as_choice())
            .ok_or_else(|| UicError::DecisionsApi("missing state choice answer".into()))?;
        Ok(OloChoiceOutcome {
            question: question.to_string(),
            choice: choice.to_string(),
            confidence,
            probabilities: probs.clone(),
            elapsed_ms: t0.elapsed().as_millis() as u64,
        })
    }
}

/// Offset from a window's outer frame (yellow tab + border) to its content area.
pub fn window_content_offset(win: &OloWindow) -> (f64, f64) {
    match (&win.frame, &win.content) {
        (Some(f), Some(c)) => ((c.x - f.x) as f64, (c.y - f.y) as f64),
        _ => (0.0, 0.0),
    }
}

/// Convert Olo AccessKit `WindowTree`s into `uic`'s `ActionableElement`s for Set-of-Mark.
/// When `global_coords` is true, offsets each node by `win.content.{x,y}` (for full-screen
/// screenshots); otherwise offsets by `(content.x - frame.x, content.y - frame.y)` so badges
/// align cleanly with single-window screenshots (which include Olo's yellow tab and border).
pub fn trees_to_actionable(
    win: &OloWindow,
    trees: &[OloWindowTree],
    global_coords: bool,
) -> Vec<ActionableElement> {
    let (ox, oy) = if global_coords {
        win.content
            .as_ref()
            .map(|c| (c.x as f64, c.y as f64))
            .unwrap_or((0.0, 0.0))
    } else {
        window_content_offset(win)
    };
    let mut out = Vec::new();
    for tree in trees {
        for n in &tree.nodes {
            if !n.enabled || n.offscreen || n.width < 2.0 || n.height < 2.0 {
                continue;
            }
            if !is_interactive_node(n) {
                continue;
            }
            let x = ox + n.x as f64;
            let y = oy + n.y as f64;
            let width = n.width as f64;
            let height = n.height as f64;
            out.push(ActionableElement {
                index: out.len() + 1,
                id: n.id.to_string(),
                tag: n.role.clone(),
                role: n.role.clone(),
                input_type: String::new(),
                label: n.name.clone().unwrap_or_default(),
                placeholder: String::new(),
                value: n.value.clone().unwrap_or_default(),
                context: tree.title.clone(),
                checked: n.checked,
                options: n.options.clone(),
                in_shadow_dom: false,
                rect: ElementRect {
                    x,
                    y,
                    width,
                    height,
                    cx: x + width / 2.0,
                    cy: y + height / 2.0,
                },
            });
        }
    }
    out
}

fn is_interactive_node(n: &OloUiNode) -> bool {
    if n.clickable {
        return true;
    }
    matches!(
        n.role.as_str(),
        "Button"
            | "MenuButton"
            | "MenuItem"
            | "TextInput"
            | "SearchBox"
            | "CheckBox"
            | "RadioButton"
            | "Switch"
            | "ComboBox"
            | "Slider"
            | "Tab"
            | "Link"
            | "ListItem"
            | "Clickable"
    )
}

/// Match nodes by optional role and/or name (exact match preferred over case-insensitive substring).
pub fn find_matching_nodes<'a>(
    trees: &'a [OloWindowTree],
    role: Option<&str>,
    name: Option<&str>,
) -> Vec<&'a OloUiNode> {
    let role_l = role.map(|s| s.to_lowercase());
    let name_l = name.map(|s| s.to_lowercase());
    let mut exact = Vec::new();
    let mut partial = Vec::new();

    for t in trees {
        for n in &t.nodes {
            if !n.enabled || n.offscreen {
                continue;
            }
            if let Some(ref rl) = role_l {
                if n.role.to_lowercase() != *rl {
                    continue;
                }
            }
            if let Some(ref nl) = name_l {
                let n_name = n.name.as_deref().unwrap_or("").to_lowercase();
                let n_val = n.value.as_deref().unwrap_or("").to_lowercase();
                if n_name == *nl || n_val == *nl {
                    exact.push(n);
                } else if n_name.contains(nl) || n_val.contains(nl) {
                    partial.push(n);
                }
            } else {
                exact.push(n);
            }
        }
    }
    if !exact.is_empty() {
        exact
    } else {
        partial
    }
}

/// Match a menu entry by exact command id, `"Path > Label"` string, or case-insensitive label.
pub fn match_menu_entry<'a>(entries: &'a [OloMenuEntry], query: &str) -> Option<&'a OloMenuEntry> {
    let q = query.trim();
    let ql = q.to_lowercase();
    if let Some(e) = entries.iter().find(|e| e.command == q) {
        return Some(e);
    }
    if let Some(e) = entries.iter().find(|e| {
        let full = if e.path.is_empty() {
            e.label.clone()
        } else {
            format!("{} > {}", e.path.join(" > "), e.label)
        };
        full.eq_ignore_ascii_case(q)
    }) {
        return Some(e);
    }
    if let Some(e) = entries.iter().find(|e| e.label.eq_ignore_ascii_case(q)) {
        return Some(e);
    }
    entries
        .iter()
        .find(|e| e.label.to_lowercase().contains(&ql) || e.command.to_lowercase().contains(&ql))
}

/// Format a window's AccessKit widget tree into a compact human-readable outline.
pub fn format_tree_outline(trees: &[OloWindowTree]) -> String {
    let mut lines = Vec::new();
    for t in trees {
        lines.push(format!(
            "Window \"{}\" ({}x{}{})",
            t.title,
            t.width,
            t.height,
            t.layer
                .as_deref()
                .map(|l| format!(", layer={l}"))
                .unwrap_or_default()
        ));
        for n in &t.nodes {
            if n.offscreen {
                continue;
            }
            let name = n
                .name
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" \"{s}\""))
                .unwrap_or_default();
            let val = n
                .value
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!(" value=\"{s}\""))
                .unwrap_or_default();
            let focus = if n.focused { " focused" } else { "" };
            lines.push(format!(
                "  #{id} {role}{name}{val} at {x:.0},{y:.0} {w:.0}x{h:.0}{focus}",
                id = n.id,
                role = n.role,
                x = n.x,
                y = n.y,
                w = n.width,
                h = n.height,
            ));
        }
    }
    lines.join("\n")
}

/// Parse a chord string like `"Cmd+S"`, `"Ctrl+Shift+T"`, `"Enter"`, `"Esc"` into Linux evdev codes.
pub fn parse_key_chord(chord: &str) -> Result<Vec<u32>> {
    let mut codes = Vec::new();
    for part in chord.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        codes.push(key_name_to_evdev(part)?);
    }
    if codes.is_empty() {
        return Err(UicError::Config("empty key chord".into()));
    }
    Ok(codes)
}

fn key_name_to_evdev(name: &str) -> Result<u32> {
    match name.to_lowercase().as_str() {
        "esc" | "escape" => Ok(1),
        "1" => Ok(2),
        "2" => Ok(3),
        "3" => Ok(4),
        "4" => Ok(5),
        "5" => Ok(6),
        "6" => Ok(7),
        "7" => Ok(8),
        "8" => Ok(9),
        "9" => Ok(10),
        "0" => Ok(11),
        "-" | "minus" => Ok(12),
        "=" | "equal" | "equals" => Ok(13),
        "backspace" => Ok(14),
        "tab" => Ok(15),
        "q" => Ok(16),
        "w" => Ok(17),
        "e" => Ok(18),
        "r" => Ok(19),
        "t" => Ok(20),
        "y" => Ok(21),
        "u" => Ok(22),
        "i" => Ok(23),
        "o" => Ok(24),
        "p" => Ok(25),
        "[" => Ok(26),
        "]" => Ok(27),
        "enter" | "return" => Ok(28),
        "ctrl" | "control" | "lctrl" => Ok(29),
        "a" => Ok(30),
        "s" => Ok(31),
        "d" => Ok(32),
        "f" => Ok(33),
        "g" => Ok(34),
        "h" => Ok(35),
        "j" => Ok(36),
        "k" => Ok(37),
        "l" => Ok(38),
        ";" => Ok(39),
        "'" => Ok(40),
        "`" | "grave" => Ok(41),
        "shift" | "lshift" => Ok(42),
        "\\" => Ok(43),
        "z" => Ok(44),
        "x" => Ok(45),
        "c" => Ok(46),
        "v" => Ok(47),
        "b" => Ok(48),
        "n" => Ok(49),
        "m" => Ok(50),
        "," | "comma" => Ok(51),
        "." | "period" | "dot" => Ok(52),
        "/" | "slash" => Ok(53),
        "rshift" => Ok(54),
        "alt" | "option" | "lalt" => Ok(56),
        "space" | " " => Ok(57),
        "f1" => Ok(59),
        "f2" => Ok(60),
        "f3" => Ok(61),
        "f4" => Ok(62),
        "f5" => Ok(63),
        "f6" => Ok(64),
        "f7" => Ok(65),
        "f8" => Ok(66),
        "f9" => Ok(67),
        "f10" => Ok(68),
        "f11" => Ok(87),
        "f12" => Ok(88),
        "home" => Ok(102),
        "up" => Ok(103),
        "pageup" | "pgup" => Ok(104),
        "left" => Ok(105),
        "right" => Ok(106),
        "end" => Ok(107),
        "down" => Ok(108),
        "pagedown" | "pgdn" => Ok(109),
        "delete" | "del" => Ok(111),
        "cmd" | "super" | "meta" | "win" | "lmeta" => Ok(125),
        other => other
            .parse::<u32>()
            .map_err(|_| UicError::Config(format!("unknown key name '{other}'"))),
    }
}

fn find_olo_socket_in(dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut matches: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                return false;
            };
            name.starts_with("olo-wayland-") && name.ends_with(".sock")
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

async fn unix_json_rpc(path: &Path, payload: &Value, dur: Duration) -> Result<Value> {
    let mut stream = timeout(dur, UnixStream::connect(path))
        .await
        .map_err(|_| UicError::Timeout(format!("timed out connecting to {}", path.display())))?
        .map_err(|e| UicError::Olo(format!("failed to connect to {}: {e}", path.display())))?;

    let mut wire = serde_json::to_string(payload)
        .map_err(|e| UicError::Olo(format!("JSON encode failed: {e}")))?;
    wire.push('\n');
    stream
        .write_all(wire.as_bytes())
        .await
        .map_err(|e| UicError::Olo(format!("IPC write failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| UicError::Olo(format!("IPC flush failed: {e}")))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = timeout(dur, reader.read_line(&mut line))
        .await
        .map_err(|_| UicError::Timeout(format!("timed out reading reply from {}", path.display())))?
        .map_err(|e| UicError::Olo(format!("IPC read failed: {e}")))?;
    if n == 0 {
        return Err(UicError::Olo(format!(
            "empty IPC reply from {}",
            path.display()
        )));
    }
    serde_json::from_str(line.trim())
        .map_err(|e| UicError::Olo(format!("invalid JSON from {}: {e}", path.display())))
}

fn check_ok_reply(reply: &Value) -> Result<()> {
    if reply.get("type").and_then(Value::as_str) == Some("error") {
        let msg = reply
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown Olo IPC error");
        return Err(UicError::Olo(format!("Olo IPC error: {msg}")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_chords_to_evdev() {
        assert_eq!(parse_key_chord("Enter").unwrap(), vec![28]);
        assert_eq!(parse_key_chord("Cmd+S").unwrap(), vec![125, 31]);
        assert_eq!(parse_key_chord("Ctrl+Shift+T").unwrap(), vec![29, 42, 20]);
    }

    #[test]
    fn matches_nodes_exact_before_substring() {
        let tree = OloWindowTree {
            title: "DeskCalc".into(),
            width: 266,
            height: 238,
            active: true,
            layer: None,
            surface: Some(10),
            nodes: vec![
                OloUiNode {
                    id: 1,
                    role: "Button".into(),
                    name: Some("70".into()),
                    x: 10.0,
                    y: 10.0,
                    width: 40.0,
                    height: 30.0,
                    enabled: true,
                    clickable: true,
                    ..Default::default()
                },
                OloUiNode {
                    id: 2,
                    role: "Button".into(),
                    name: Some("7".into()),
                    x: 60.0,
                    y: 10.0,
                    width: 40.0,
                    height: 30.0,
                    enabled: true,
                    clickable: true,
                    ..Default::default()
                },
            ],
        };
        let trees = [tree];
        let found = find_matching_nodes(&trees, Some("Button"), Some("7"));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, 2);
    }

    #[test]
    fn matches_menu_entries_by_command_path_or_label() {
        let entries = vec![OloMenuEntry {
            path: vec!["File".into()],
            label: "New Folder".into(),
            command: "file.new_folder".into(),
            keys: Some("⌘N".into()),
            enabled: true,
            checked: false,
        }];
        assert_eq!(
            match_menu_entry(&entries, "file.new_folder").unwrap().command,
            "file.new_folder"
        );
        assert_eq!(
            match_menu_entry(&entries, "File > New Folder").unwrap().command,
            "file.new_folder"
        );
        assert_eq!(
            match_menu_entry(&entries, "new folder").unwrap().command,
            "file.new_folder"
        );
    }
}
