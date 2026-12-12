use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, Mutex, Notify};

use crate::browser::{BrowserConfig, BrowserHandle};
use crate::decisions::DecisionsClient;
use crate::dom;
use crate::error::{Result, UicError};
use crate::rdp::{RdpClient, RdpConfig, RdpMouseButton};
use crate::rdp_transfer::RdpShareInfo;
use crate::recipe::Recipe;
use crate::tasks::{TaskConfig, TaskRunner};
use crate::vision;
use crate::vnc::VncClient;

pub const DEFAULT_BROWSER_SESSION: &str = "default";
pub const DEFAULT_VNC_SESSION: &str = "vnc";
pub const DEFAULT_RDP_SESSION: &str = "rdp";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    Browser,
    Vnc,
    Rdp,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub name: String,
    pub kind: SessionKind,
    pub pid: u32,
    pub socket_path: PathBuf,
    pub log_path: PathBuf,
    pub started_at_unix: u64,
    pub endpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_level: Option<bool>,
    pub owns_browser: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionStatus {
    #[serde(flatten)]
    pub metadata: SessionMetadata,
    pub uptime_secs: u64,
    pub alive: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_target_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vnc_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vnc_width: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vnc_height: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rdp_width: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rdp_height: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rdp_username: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rdp_shares: Vec<RdpShareInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionEnvelope {
    pub request: SessionRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url_before: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_confidence: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decisions_api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decisions_endpoint: Option<String>,
}

impl SessionEnvelope {
    pub fn from_env(request: SessionRequest) -> Self {
        let decisions_api_key = std::env::var("GEMINI_API_KEY")
            .ok()
            .filter(|s| !s.is_empty());
        let decisions_endpoint = std::env::var("UIC_DECISIONS_URL")
            .ok()
            .filter(|s| !s.is_empty());
        Self {
            request,
            url_before: None,
            min_confidence: None,
            decisions_api_key,
            decisions_endpoint,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_screenshot_quality() -> u8 {
    80
}

fn default_rdp_quality() -> u8 {
    85
}

fn default_rdp_scroll() -> i32 {
    3
}

fn default_rdp_transfer_timeout_ms() -> u64 {
    120_000
}

fn default_timeout_ms() -> u64 {
    5000
}

fn default_poll_ms() -> u64 {
    250
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum SessionRequest {
    Ping,
    Status,
    Stop,

    // Browser operations
    Open {
        url: String,
    },
    Click {
        target: String,
    },
    Type {
        target: String,
        text: String,
        #[serde(default = "default_true")]
        clear: bool,
        #[serde(default)]
        submit: bool,
    },
    Select {
        target: String,
        option: String,
    },
    Scroll {
        delta_y: f64,
    },
    Key {
        key: String,
    },
    Assert {
        condition: String,
    },
    WaitFor {
        condition: String,
        #[serde(default = "default_timeout_ms")]
        timeout_ms: u64,
        #[serde(default = "default_poll_ms")]
        poll_ms: u64,
    },
    Choose {
        question: String,
        criteria: BTreeMap<String, String>,
    },
    RunRecipe {
        recipe: Recipe,
    },
    Inspect {
        #[serde(default)]
        screenshot_out: Option<PathBuf>,
    },
    Screenshot {
        out: PathBuf,
        #[serde(default)]
        annotate: bool,
        #[serde(default = "default_screenshot_quality")]
        quality: u8,
    },
    Eval {
        expression: String,
    },
    Tabs,
    TabNew {
        #[serde(default)]
        url: Option<String>,
    },
    TabSelect {
        selector: String,
    },
    TabClose {
        #[serde(default)]
        selector: Option<String>,
    },

    // VNC operations
    VncScreenshot {
        out: PathBuf,
    },
    VncClick {
        target: String,
    },
    VncClickXy {
        x: u16,
        y: u16,
    },
    VncType {
        text: String,
        #[serde(default)]
        clear: bool,
        #[serde(default)]
        submit: bool,
    },
    VncKey {
        key: String,
    },
    VncAssert {
        condition: String,
    },
    VncChoose {
        question: String,
        criteria: BTreeMap<String, String>,
    },

    // RDP operations
    RdpScreenshot {
        out: PathBuf,
        #[serde(default = "default_rdp_quality")]
        quality: u8,
        #[serde(default)]
        refresh: bool,
    },
    RdpClick {
        target: String,
        #[serde(default)]
        button: RdpMouseButton,
        #[serde(default)]
        double: bool,
    },
    RdpClickXy {
        x: u16,
        y: u16,
        #[serde(default)]
        button: RdpMouseButton,
        #[serde(default)]
        double: bool,
    },
    RdpMove {
        x: u16,
        y: u16,
    },
    RdpDrag {
        x1: u16,
        y1: u16,
        x2: u16,
        y2: u16,
        #[serde(default)]
        button: RdpMouseButton,
    },
    RdpScroll {
        #[serde(default = "default_rdp_scroll")]
        delta: i32,
        #[serde(default)]
        x: Option<u16>,
        #[serde(default)]
        y: Option<u16>,
        #[serde(default)]
        horizontal: bool,
    },
    RdpType {
        text: String,
        #[serde(default)]
        clear: bool,
        #[serde(default)]
        submit: bool,
    },
    RdpKey {
        chord: String,
    },
    RdpResize {
        width: u16,
        height: u16,
    },
    RdpAssert {
        condition: String,
    },
    RdpChoose {
        question: String,
        criteria: BTreeMap<String, String>,
    },
    RdpShareList,
    RdpShareAdd {
        path: PathBuf,
        #[serde(default)]
        name: Option<String>,
    },
    RdpShareRemove {
        name: String,
    },
    RdpClipboardGet,
    RdpClipboardSet {
        text: String,
    },
    RdpClipboardFiles,
    RdpClipboardDownload {
        out_dir: PathBuf,
    },
    RdpClipboardStage {
        paths: Vec<PathBuf>,
    },
    RdpDownload {
        remote_path: String,
        out: PathBuf,
        #[serde(default = "default_rdp_transfer_timeout_ms")]
        timeout_ms: u64,
    },
    RdpUpload {
        local_path: PathBuf,
        remote_dir: String,
        #[serde(default = "default_rdp_transfer_timeout_ms")]
        timeout_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionResponse {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<SessionError>,
}

impl SessionResponse {
    pub fn ok_val(val: Value) -> Self {
        Self {
            ok: true,
            data: Some(val),
            error: None,
        }
    }

    pub fn ok_ser<T: Serialize>(val: &T) -> Self {
        match serde_json::to_value(val) {
            Ok(v) => Self::ok_val(v),
            Err(e) => Self::err(UicError::Config(format!("serialization error: {e}"))),
        }
    }

    pub fn err(e: UicError) -> Self {
        Self {
            ok: false,
            data: None,
            error: Some(SessionError::from_uic_error(&e)),
        }
    }

    pub fn err_with_data<T: Serialize>(val: &T, e: UicError) -> Self {
        Self {
            ok: false,
            data: serde_json::to_value(val).ok(),
            error: Some(SessionError::from_uic_error(&e)),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionError {
    pub kind: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub probability: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
}

impl SessionError {
    pub fn from_uic_error(e: &UicError) -> Self {
        match e {
            UicError::Browser(m) => Self::simple("browser", m),
            UicError::Cdp(m) => Self::simple("cdp", m),
            UicError::Dom(m) => Self::simple("dom", m),
            UicError::Vision(m) => Self::simple("vision", m),
            UicError::DecisionsApi(m) => Self::simple("decisions_api", m),
            UicError::LowConfidence {
                target,
                confidence,
                threshold,
            } => Self {
                kind: "low_confidence".into(),
                message: e.to_string(),
                condition: None,
                probability: None,
                target: Some(target.clone()),
                confidence: Some(*confidence),
                threshold: Some(*threshold),
            },
            UicError::TargetNotFound(m) => Self::simple("target_not_found", m),
            UicError::AssertionFailed {
                condition,
                probability,
            } => Self {
                kind: "assertion_failed".into(),
                message: e.to_string(),
                condition: Some(condition.clone()),
                probability: Some(*probability),
                target: None,
                confidence: None,
                threshold: None,
            },
            UicError::Timeout(m) => Self::simple("timeout", m),
            UicError::Config(m) => Self::simple("config", m),
            UicError::Olo(m) => Self::simple("olo", m),
            UicError::Rdp(m) => Self::simple("rdp", m),
            UicError::Io(ioe) => Self::simple("io", &ioe.to_string()),
        }
    }

    fn simple(kind: &str, msg: &str) -> Self {
        Self {
            kind: kind.to_string(),
            message: msg.to_string(),
            condition: None,
            probability: None,
            target: None,
            confidence: None,
            threshold: None,
        }
    }

    pub fn into_uic_error(self) -> UicError {
        match self.kind.as_str() {
            "browser" => UicError::Browser(self.message),
            "cdp" => UicError::Cdp(self.message),
            "dom" => UicError::Dom(self.message),
            "vision" => UicError::Vision(self.message),
            "decisions_api" => UicError::DecisionsApi(self.message),
            "low_confidence" => UicError::LowConfidence {
                target: self.target.unwrap_or_default(),
                confidence: self.confidence.unwrap_or(0.0),
                threshold: self.threshold.unwrap_or(0.0),
            },
            "target_not_found" => UicError::TargetNotFound(self.message),
            "assertion_failed" => UicError::AssertionFailed {
                condition: self.condition.unwrap_or(self.message),
                probability: self.probability.unwrap_or(0.0),
            },
            "timeout" => UicError::Timeout(self.message),
            "config" => UicError::Config(self.message),
            "olo" => UicError::Olo(self.message),
            "rdp" => UicError::Rdp(self.message),
            "io" => UicError::Io(std::io::Error::other(self.message)),
            _ => UicError::Browser(self.message),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum StartupMessage {
    Status {
        message: String,
    },
    Ready {
        status: Box<SessionStatus>,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<SessionError>,
    },
}

pub fn validate_session_name(name: &str) -> Result<&str> {
    if name.is_empty() || name.len() > 64 {
        return Err(UicError::Config(format!(
            "invalid session name '{name}': must be 1..=64 characters"
        )));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        || name.starts_with('.')
    {
        return Err(UicError::Config(format!(
            "invalid session name '{name}': use letters, digits, '-', '_', or '.' (not starting with '.')"
        )));
    }
    Ok(name)
}

pub fn session_dir() -> Result<PathBuf> {
    let dir = if let Ok(custom) = std::env::var("UIC_SESSION_DIR") {
        if !custom.trim().is_empty() {
            PathBuf::from(custom)
        } else {
            default_runtime_session_dir()
        }
    } else {
        default_runtime_session_dir()
    };

    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(dir)
}

fn default_runtime_session_dir() -> PathBuf {
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("uic");
        }
    }
    let suffix = std::env::var("USER")
        .or_else(|_| std::env::var("LOGNAME"))
        .unwrap_or_else(|_| "user".to_string());
    std::env::temp_dir().join(format!("uic-sessions-{suffix}"))
}

pub fn session_socket_path(name: &str) -> Result<PathBuf> {
    let name = validate_session_name(name)?;
    Ok(session_dir()?.join(format!("{name}.sock")))
}

pub fn session_meta_path(name: &str) -> Result<PathBuf> {
    let name = validate_session_name(name)?;
    Ok(session_dir()?.join(format!("{name}.json")))
}

pub fn session_log_path(name: &str) -> Result<PathBuf> {
    let name = validate_session_name(name)?;
    Ok(session_dir()?.join(format!("{name}.log")))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub enum SessionBackend {
    Browser {
        browser: Box<BrowserHandle>,
        default_task_config: TaskConfig,
    },
    Vnc {
        client: VncClient,
        vnc_url: String,
        host: Option<String>,
        default_min_confidence: f64,
    },
    Rdp {
        client: RdpClient,
        default_min_confidence: f64,
    },
}

impl SessionBackend {
    pub fn kind(&self) -> SessionKind {
        match self {
            SessionBackend::Browser { .. } => SessionKind::Browser,
            SessionBackend::Vnc { .. } => SessionKind::Vnc,
            SessionBackend::Rdp { .. } => SessionKind::Rdp,
        }
    }

    pub fn metadata(
        &self,
        name: &str,
        socket_path: PathBuf,
        log_path: PathBuf,
        started_at_unix: u64,
    ) -> SessionMetadata {
        match self {
            SessionBackend::Browser { browser, .. } => SessionMetadata {
                name: name.to_string(),
                kind: SessionKind::Browser,
                pid: std::process::id(),
                socket_path,
                log_path,
                started_at_unix,
                endpoint: browser.ws_url.clone(),
                browser_level: Some(browser.cdp.is_browser_level()),
                owns_browser: browser.owns_browser(),
            },
            SessionBackend::Vnc { vnc_url, .. } => SessionMetadata {
                name: name.to_string(),
                kind: SessionKind::Vnc,
                pid: std::process::id(),
                socket_path,
                log_path,
                started_at_unix,
                endpoint: vnc_url.clone(),
                browser_level: None,
                owns_browser: false,
            },
            SessionBackend::Rdp { client, .. } => SessionMetadata {
                name: name.to_string(),
                kind: SessionKind::Rdp,
                pid: std::process::id(),
                socket_path,
                log_path,
                started_at_unix,
                endpoint: client.endpoint().to_string(),
                browser_level: None,
                owns_browser: false,
            },
        }
    }

    pub async fn status(&self, meta: &SessionMetadata) -> SessionStatus {
        let uptime_secs = now_unix_secs().saturating_sub(meta.started_at_unix);
        match self {
            SessionBackend::Browser { browser, .. } => {
                let page_info = browser.cdp.current_page_info().await.ok();
                let tab_count = browser.cdp.list_tabs().await.ok().map(|t| t.len());
                let active_target_id = browser.cdp.active_target_id().await;
                SessionStatus {
                    metadata: meta.clone(),
                    uptime_secs,
                    alive: !browser.cdp.is_disconnected(),
                    active_target_id,
                    current_url: page_info.as_ref().map(|p| p.url.clone()),
                    current_title: page_info.as_ref().map(|p| p.title.clone()),
                    tab_count,
                    vnc_name: None,
                    vnc_width: None,
                    vnc_height: None,
                    rdp_width: None,
                    rdp_height: None,
                    rdp_username: None,
                    rdp_shares: Vec::new(),
                }
            }
            SessionBackend::Vnc { client, .. } => SessionStatus {
                metadata: meta.clone(),
                uptime_secs,
                alive: true,
                active_target_id: None,
                current_url: None,
                current_title: None,
                tab_count: None,
                vnc_name: Some(client.name.clone()),
                vnc_width: Some(client.width),
                vnc_height: Some(client.height),
                rdp_width: None,
                rdp_height: None,
                rdp_username: None,
                rdp_shares: Vec::new(),
            },
            SessionBackend::Rdp { client, .. } => SessionStatus {
                metadata: meta.clone(),
                uptime_secs,
                alive: !client.is_disconnected(),
                active_target_id: None,
                current_url: None,
                current_title: None,
                tab_count: None,
                vnc_name: None,
                vnc_width: None,
                vnc_height: None,
                rdp_width: Some(client.width()),
                rdp_height: Some(client.height()),
                rdp_username: client.username().map(ToString::to_string),
                rdp_shares: client.share_list(),
            },
        }
    }

    pub async fn execute(&mut self, env: SessionEnvelope, meta: &SessionMetadata) -> SessionResponse {
        match env.request {
            SessionRequest::Ping => SessionResponse::ok_val(json!({
                "pong": true,
                "name": meta.name,
                "kind": meta.kind,
                "pid": meta.pid,
            })),
            SessionRequest::Status => {
                let st = self.status(meta).await;
                SessionResponse::ok_ser(&st)
            }
            SessionRequest::Stop => {
                if let SessionBackend::Rdp { client, .. } = self {
                    let _ = client.disconnect().await;
                }
                SessionResponse::ok_val(json!({
                    "stopped": true,
                    "name": meta.name,
                }))
            }
            other => match self {
                SessionBackend::Browser {
                    browser,
                    default_task_config,
                } => {
                    execute_browser_request(
                        browser,
                        default_task_config,
                        other,
                        env.url_before.as_deref(),
                        env.min_confidence,
                        env.decisions_api_key.as_deref(),
                        env.decisions_endpoint.as_deref(),
                    )
                    .await
                }
                SessionBackend::Vnc {
                    client,
                    vnc_url,
                    host,
                    default_min_confidence,
                } => {
                    execute_vnc_request(
                        client,
                        vnc_url,
                        host.as_deref(),
                        *default_min_confidence,
                        other,
                        env.min_confidence,
                        env.decisions_api_key.as_deref(),
                        env.decisions_endpoint.as_deref(),
                    )
                    .await
                }
                SessionBackend::Rdp {
                    client,
                    default_min_confidence,
                } => {
                    execute_rdp_request(
                        client,
                        *default_min_confidence,
                        other,
                        env.min_confidence,
                        env.decisions_api_key.as_deref(),
                        env.decisions_endpoint.as_deref(),
                    )
                    .await
                }
            },
        }
    }
}

fn build_decisions_client(
    api_key_override: Option<&str>,
    endpoint_override: Option<&str>,
    required: bool,
) -> Result<DecisionsClient> {
    let endpoint = endpoint_override
        .map(ToString::to_string)
        .or_else(|| std::env::var("UIC_DECISIONS_URL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| crate::decisions::DEFAULT_DECISIONS_URL.to_string());

    let api_key = api_key_override
        .map(ToString::to_string)
        .or_else(|| std::env::var("GEMINI_API_KEY").ok().filter(|s| !s.is_empty()))
        .unwrap_or_default();

    if required && api_key.is_empty() && endpoint == crate::decisions::DEFAULT_DECISIONS_URL {
        return Err(UicError::Config(
            "GEMINI_API_KEY environment variable is not set".into(),
        ));
    }
    DecisionsClient::with_endpoint(api_key, endpoint)
}

async fn execute_browser_request(
    browser: &BrowserHandle,
    default_task_config: &TaskConfig,
    req: SessionRequest,
    url_before: Option<&str>,
    min_confidence: Option<f64>,
    decisions_api_key: Option<&str>,
    decisions_endpoint: Option<&str>,
) -> SessionResponse {
    if matches!(
        req,
        SessionRequest::VncScreenshot { .. }
            | SessionRequest::VncClick { .. }
            | SessionRequest::VncClickXy { .. }
            | SessionRequest::VncType { .. }
            | SessionRequest::VncKey { .. }
            | SessionRequest::VncAssert { .. }
            | SessionRequest::VncChoose { .. }
    ) {
        return SessionResponse::err(UicError::Config(
            "this is a browser session, not a VNC session (start one with `uic session start --vnc` or pass --session <vnc-session>)".into(),
        ));
    }
    if matches!(
        req,
        SessionRequest::RdpScreenshot { .. }
            | SessionRequest::RdpClick { .. }
            | SessionRequest::RdpClickXy { .. }
            | SessionRequest::RdpMove { .. }
            | SessionRequest::RdpDrag { .. }
            | SessionRequest::RdpScroll { .. }
            | SessionRequest::RdpType { .. }
            | SessionRequest::RdpKey { .. }
            | SessionRequest::RdpResize { .. }
            | SessionRequest::RdpAssert { .. }
            | SessionRequest::RdpChoose { .. }
            | SessionRequest::RdpShareList
            | SessionRequest::RdpShareAdd { .. }
            | SessionRequest::RdpShareRemove { .. }
            | SessionRequest::RdpClipboardGet
            | SessionRequest::RdpClipboardSet { .. }
            | SessionRequest::RdpClipboardFiles
            | SessionRequest::RdpClipboardDownload { .. }
            | SessionRequest::RdpClipboardStage { .. }
            | SessionRequest::RdpDownload { .. }
            | SessionRequest::RdpUpload { .. }
    ) {
        return SessionResponse::err(UicError::Config(
            "this is a browser session, not an RDP session (start one with `uic session start --rdp` or pass --session <rdp-session>)".into(),
        ));
    }

    if let Some(u) = url_before {
        if let Err(e) = browser.cdp.navigate(u).await {
            return SessionResponse::err(e);
        }
    }

    let mut task_cfg = default_task_config.clone();
    if let Some(mc) = min_confidence {
        task_cfg.min_confidence = mc;
    }

    let needs_decisions = matches!(
        req,
        SessionRequest::Click { .. }
            | SessionRequest::Type { .. }
            | SessionRequest::Select { .. }
            | SessionRequest::Assert { .. }
            | SessionRequest::WaitFor { .. }
            | SessionRequest::Choose { .. }
            | SessionRequest::RunRecipe { .. }
    );

    let decisions = match build_decisions_client(
        decisions_api_key,
        decisions_endpoint,
        needs_decisions,
    ) {
        Ok(d) => d,
        Err(e) => return SessionResponse::err(e),
    };

    let runner = TaskRunner::new(&browser.cdp, &decisions, task_cfg);

    match req {
        SessionRequest::Open { url } => match runner.open(&url).await {
            Ok(out) => SessionResponse::ok_ser(&out),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::Click { target } => match runner.click(&target).await {
            Ok(out) => SessionResponse::ok_ser(&out),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::Type {
            target,
            text,
            clear,
            submit,
        } => match runner.type_text(&target, &text, clear, submit).await {
            Ok(out) => SessionResponse::ok_ser(&out),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::Select { target, option } => {
            match runner.select_option(&target, &option).await {
                Ok(out) => SessionResponse::ok_ser(&out),
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::Scroll { delta_y } => match runner.scroll(delta_y).await {
            Ok(out) => SessionResponse::ok_ser(&out),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::Key { key } => match browser.cdp.press_key(&key).await {
            Ok(()) => SessionResponse::ok_val(json!({ "action": "key", "key": key })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::Assert { condition } => match runner.assert_condition(&condition).await {
            Ok(out) => {
                if out.passed {
                    SessionResponse::ok_ser(&out)
                } else {
                    let err = UicError::AssertionFailed {
                        condition: out.condition.clone(),
                        probability: out.probability,
                    };
                    SessionResponse::err_with_data(&out, err)
                }
            }
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::WaitFor {
            condition,
            timeout_ms,
            poll_ms,
        } => match runner
            .wait_for(
                &condition,
                Duration::from_millis(timeout_ms),
                Duration::from_millis(poll_ms),
            )
            .await
        {
            Ok(out) => SessionResponse::ok_ser(&out),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::Choose { question, criteria } => {
            match runner.choose(&question, criteria).await {
                Ok(out) => SessionResponse::ok_ser(&out),
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::RunRecipe { recipe } => match recipe.run(&runner).await {
            Ok(report) => SessionResponse::ok_ser(&report),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::Inspect { screenshot_out } => {
            let snap = match dom::extract_snapshot(&browser.cdp).await {
                Ok(s) => s,
                Err(e) => return SessionResponse::err(e),
            };
            if let Some(out_path) = screenshot_out {
                let raw = match browser.cdp.capture_screenshot_jpeg(80).await {
                    Ok(r) => r,
                    Err(e) => return SessionResponse::err(e),
                };
                let ann = match vision::annotate_screenshot_jpeg(
                    &raw,
                    &snap.elements,
                    snap.viewport_width,
                    snap.viewport_height,
                    80,
                ) {
                    Ok(a) => a,
                    Err(e) => return SessionResponse::err(e),
                };
                if let Err(e) = std::fs::write(&out_path, ann) {
                    return SessionResponse::err(UicError::Io(e));
                }
            }
            SessionResponse::ok_ser(&snap)
        }
        SessionRequest::Screenshot {
            out,
            annotate,
            quality,
        } => {
            let raw = match browser.cdp.capture_screenshot_jpeg(quality).await {
                Ok(r) => r,
                Err(e) => return SessionResponse::err(e),
            };
            let bytes = if annotate {
                let snap = match dom::extract_snapshot(&browser.cdp).await {
                    Ok(s) => s,
                    Err(e) => return SessionResponse::err(e),
                };
                match vision::annotate_screenshot_jpeg(
                    &raw,
                    &snap.elements,
                    snap.viewport_width,
                    snap.viewport_height,
                    quality,
                ) {
                    Ok(a) => a,
                    Err(e) => return SessionResponse::err(e),
                }
            } else {
                raw
            };
            if let Err(e) = std::fs::write(&out, &bytes) {
                return SessionResponse::err(UicError::Io(e));
            }
            let info = browser.cdp.current_page_info().await.ok();
            SessionResponse::ok_val(json!({
                "action": "screenshot",
                "saved_to": out.display().to_string(),
                "bytes": bytes.len(),
                "annotated": annotate,
                "url": info.as_ref().map(|i| i.url.as_str()).unwrap_or(""),
                "title": info.as_ref().map(|i| i.title.as_str()).unwrap_or(""),
            }))
        }
        SessionRequest::Eval { expression } => match browser.cdp.evaluate(&expression).await {
            Ok(val) => SessionResponse::ok_val(json!({ "value": val })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::Tabs => match browser.cdp.list_tabs().await {
            Ok(tabs) => SessionResponse::ok_ser(&tabs),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::TabNew { url } => match browser.cdp.new_tab(url.as_deref()).await {
            Ok(tab) => SessionResponse::ok_ser(&tab),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::TabSelect { selector } => match browser.cdp.select_tab(&selector).await {
            Ok(tab) => SessionResponse::ok_ser(&tab),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::TabClose { selector } => {
            match browser.cdp.close_tab(selector.as_deref()).await {
                Ok(closed_id) => SessionResponse::ok_val(json!({
                    "action": "tab_close",
                    "closed_target_id": closed_id,
                    "active_target_id": browser.cdp.active_target_id().await,
                })),
                Err(e) => SessionResponse::err(e),
            }
        }
        _ => unreachable!(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_vnc_request(
    client: &mut VncClient,
    vnc_url: &str,
    host: Option<&str>,
    default_min_confidence: f64,
    req: SessionRequest,
    min_confidence: Option<f64>,
    decisions_api_key: Option<&str>,
    decisions_endpoint: Option<&str>,
) -> SessionResponse {
    let mc = min_confidence.unwrap_or(default_min_confidence);
    match req {
        SessionRequest::VncScreenshot { out } => {
            let frame = match client.capture_frame().await {
                Ok(f) => f,
                Err(e) => return SessionResponse::err(e),
            };
            let jpeg = match vision::encode_rgb_jpeg(&frame, 85) {
                Ok(j) => j,
                Err(e) => return SessionResponse::err(e),
            };
            if let Err(e) = std::fs::write(&out, &jpeg) {
                return SessionResponse::err(UicError::Io(e));
            }
            SessionResponse::ok_val(json!({
                "url": vnc_url,
                "host": host,
                "name": client.name,
                "width": client.width,
                "height": client.height,
                "saved_to": out.display().to_string(),
            }))
        }
        SessionRequest::VncClick { target } => {
            let decisions =
                match build_decisions_client(decisions_api_key, decisions_endpoint, true) {
                    Ok(d) => d,
                    Err(e) => return SessionResponse::err(e),
                };
            match client.click_target(&decisions, &target, mc).await {
                Ok(out) => SessionResponse::ok_ser(&out),
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::VncClickXy { x, y } => match client.click_xy(x, y).await {
            Ok(()) => SessionResponse::ok_val(json!({ "action": "click_xy", "x": x, "y": y })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::VncType {
            text,
            clear,
            submit,
        } => match client.type_text(&text, clear, submit).await {
            Ok(()) => SessionResponse::ok_val(json!({
                "action": "type",
                "clear": clear,
                "submit": submit,
            })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::VncKey { key } => match client.press_key_name(&key).await {
            Ok(()) => SessionResponse::ok_val(json!({ "action": "key", "key": key })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::VncAssert { condition } => {
            let decisions =
                match build_decisions_client(decisions_api_key, decisions_endpoint, true) {
                    Ok(d) => d,
                    Err(e) => return SessionResponse::err(e),
                };
            match client.assert_condition(&decisions, &condition).await {
                Ok(out) => {
                    if out.passed {
                        SessionResponse::ok_ser(&out)
                    } else {
                        let err = UicError::AssertionFailed {
                            condition: out.condition.clone(),
                            probability: out.probability,
                        };
                        SessionResponse::err_with_data(&out, err)
                    }
                }
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::VncChoose { question, criteria } => {
            let decisions =
                match build_decisions_client(decisions_api_key, decisions_endpoint, true) {
                    Ok(d) => d,
                    Err(e) => return SessionResponse::err(e),
                };
            match client.choose(&decisions, &question, criteria).await {
                Ok(out) => SessionResponse::ok_ser(&out),
                Err(e) => SessionResponse::err(e),
            }
        }
        _ => SessionResponse::err(UicError::Config(
            "this is a VNC session, not a browser session (use `uic vnc ...` or pass --session <browser-session>)".into(),
        )),
    }
}

async fn execute_rdp_request(
    client: &RdpClient,
    default_min_confidence: f64,
    req: SessionRequest,
    min_confidence: Option<f64>,
    decisions_api_key: Option<&str>,
    decisions_endpoint: Option<&str>,
) -> SessionResponse {
    let mc = min_confidence.unwrap_or(default_min_confidence);
    match req {
        SessionRequest::RdpScreenshot {
            out,
            quality,
            refresh,
        } => {
            let frame = match client.capture_frame(refresh).await {
                Ok(f) => f,
                Err(e) => return SessionResponse::err(e),
            };
            let is_png = out
                .extension()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("png"))
                .unwrap_or(false);
            let bytes = if is_png {
                let mut buf = std::io::Cursor::new(Vec::with_capacity(65536));
                if let Err(e) = frame.write_to(&mut buf, image::ImageFormat::Png) {
                    return SessionResponse::err(UicError::Vision(format!(
                        "failed to encode RDP PNG screenshot: {e}"
                    )));
                }
                buf.into_inner()
            } else {
                match vision::encode_rgb_jpeg(&frame, quality) {
                    Ok(j) => j,
                    Err(e) => return SessionResponse::err(e),
                }
            };
            if let Err(e) = std::fs::write(&out, &bytes) {
                return SessionResponse::err(UicError::Io(e));
            }
            SessionResponse::ok_val(json!({
                "url": client.endpoint(),
                "width": frame.width(),
                "height": frame.height(),
                "bytes": bytes.len(),
                "saved_to": out.display().to_string(),
            }))
        }
        SessionRequest::RdpClick {
            target,
            button,
            double,
        } => {
            let decisions =
                match build_decisions_client(decisions_api_key, decisions_endpoint, true) {
                    Ok(d) => d,
                    Err(e) => return SessionResponse::err(e),
                };
            match client
                .click_target(&decisions, &target, mc, button, double)
                .await
            {
                Ok(out) => SessionResponse::ok_ser(&out),
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::RdpClickXy {
            x,
            y,
            button,
            double,
        } => match client.click_xy(x, y, button, double).await {
            Ok(()) => SessionResponse::ok_val(json!({
                "action": "click_xy",
                "x": x,
                "y": y,
                "button": button,
                "double": double,
            })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpMove { x, y } => match client.move_mouse(x, y).await {
            Ok(()) => SessionResponse::ok_val(json!({ "action": "move", "x": x, "y": y })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpDrag {
            x1,
            y1,
            x2,
            y2,
            button,
        } => match client.drag(x1, y1, x2, y2, button).await {
            Ok(()) => SessionResponse::ok_val(json!({
                "action": "drag",
                "x1": x1,
                "y1": y1,
                "x2": x2,
                "y2": y2,
                "button": button,
            })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpScroll {
            delta,
            x,
            y,
            horizontal,
        } => {
            let pos = x.zip(y);
            match client.scroll(delta, pos, horizontal).await {
                Ok(()) => SessionResponse::ok_val(json!({
                    "action": "scroll",
                    "delta": delta,
                    "horizontal": horizontal,
                })),
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::RdpType {
            text,
            clear,
            submit,
        } => match client.type_text(&text, clear, submit).await {
            Ok(()) => SessionResponse::ok_val(json!({
                "action": "type",
                "clear": clear,
                "submit": submit,
            })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpKey { chord } => match client.press_key_chord(&chord).await {
            Ok(()) => SessionResponse::ok_val(json!({ "action": "key", "chord": chord })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpResize { width, height } => match client.resize(width, height).await {
            Ok((w, h)) => SessionResponse::ok_val(json!({
                "action": "resize",
                "width": w,
                "height": h,
            })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpAssert { condition } => {
            let decisions =
                match build_decisions_client(decisions_api_key, decisions_endpoint, true) {
                    Ok(d) => d,
                    Err(e) => return SessionResponse::err(e),
                };
            match client.assert_condition(&decisions, &condition).await {
                Ok(out) => {
                    if out.passed {
                        SessionResponse::ok_ser(&out)
                    } else {
                        let err = UicError::AssertionFailed {
                            condition: out.condition.clone(),
                            probability: out.probability,
                        };
                        SessionResponse::err_with_data(&out, err)
                    }
                }
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::RdpChoose { question, criteria } => {
            let decisions =
                match build_decisions_client(decisions_api_key, decisions_endpoint, true) {
                    Ok(d) => d,
                    Err(e) => return SessionResponse::err(e),
                };
            match client.choose(&decisions, &question, criteria).await {
                Ok(out) => SessionResponse::ok_ser(&out),
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::RdpShareList => {
            let shares = client.share_list();
            SessionResponse::ok_ser(&shares)
        }
        SessionRequest::RdpShareAdd { path, name } => {
            match client.share_add(&path, name.as_deref()).await {
                Ok(mut info) => {
                    if let Ok(st) = client
                        .wait_share_ready(info.device_id, Duration::from_secs(3))
                        .await
                    {
                        info.status = st;
                    }
                    SessionResponse::ok_ser(&info)
                }
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::RdpShareRemove { name } => match client.share_remove(&name).await {
            Ok(info) => SessionResponse::ok_val(json!({
                "removed": true,
                "share": info,
            })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpClipboardGet => match client.clipboard_get().await {
            Ok(text) => SessionResponse::ok_val(json!({ "text": text })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpClipboardSet { text } => match client.clipboard_set(&text).await {
            Ok(()) => SessionResponse::ok_val(json!({
                "action": "clipboard_set",
                "chars": text.chars().count(),
            })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpClipboardFiles => match client.clipboard_files().await {
            Ok(files) => SessionResponse::ok_ser(&files),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpClipboardDownload { out_dir } => {
            match client.clipboard_download(&out_dir).await {
                Ok(out) => SessionResponse::ok_ser(&out),
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::RdpClipboardStage { paths } => match client.clipboard_stage(&paths).await {
            Ok(files) => SessionResponse::ok_val(json!({
                "action": "clipboard_stage",
                "files": files,
            })),
            Err(e) => SessionResponse::err(e),
        },
        SessionRequest::RdpDownload {
            remote_path,
            out,
            timeout_ms,
        } => {
            match client
                .download(&remote_path, &out, Duration::from_millis(timeout_ms))
                .await
            {
                Ok(outcome) => SessionResponse::ok_ser(&outcome),
                Err(e) => SessionResponse::err(e),
            }
        }
        SessionRequest::RdpUpload {
            local_path,
            remote_dir,
            timeout_ms,
        } => {
            match client
                .upload(&local_path, &remote_dir, Duration::from_millis(timeout_ms))
                .await
            {
                Ok(outcome) => SessionResponse::ok_ser(&outcome),
                Err(e) => SessionResponse::err(e),
            }
        }
        _ => SessionResponse::err(UicError::Config(
            "this is an RDP session (use `uic rdp ...` or pass --session <other-session>)".into(),
        )),
    }
}

/// Configuration for running a session server (foreground or background daemon).
pub enum ServeTarget {
    Browser {
        browser_cfg: BrowserConfig,
        task_cfg: TaskConfig,
        initial_url: Option<String>,
    },
    Vnc {
        vnc_url: String,
        host: Option<String>,
        min_confidence: f64,
    },
    Rdp {
        rdp_cfg: RdpConfig,
        min_confidence: f64,
    },
}

struct StartupReporter {
    stream: Option<UnixStream>,
    foreground: bool,
}

impl StartupReporter {
    async fn connect(startup_sock: Option<&Path>, foreground: bool) -> Self {
        let stream = match startup_sock {
            Some(p) => UnixStream::connect(p).await.ok(),
            None => None,
        };
        Self { stream, foreground }
    }

    async fn send(&mut self, msg: &StartupMessage) {
        if let Some(s) = &mut self.stream {
            if let Ok(mut line) = serde_json::to_string(msg) {
                line.push('\n');
                let _ = s.write_all(line.as_bytes()).await;
                let _ = s.flush().await;
            }
        } else if self.foreground {
            if let StartupMessage::Status { message } = msg {
                eprintln!("{message}");
            }
        }
    }
}

struct SessionCleanupGuard {
    socket_path: PathBuf,
    meta_path: PathBuf,
    pid: u32,
}

impl Drop for SessionCleanupGuard {
    fn drop(&mut self) {
        // Only remove files if metadata still belongs to this process (avoid racing a --replace start)
        let should_remove = match std::fs::read_to_string(&self.meta_path) {
            Ok(raw) => serde_json::from_str::<SessionMetadata>(&raw)
                .map(|m| m.pid == self.pid)
                .unwrap_or(true),
            Err(_) => true,
        };
        if should_remove {
            let _ = std::fs::remove_file(&self.socket_path);
            let _ = std::fs::remove_file(&self.meta_path);
        }
    }
}

/// Runs a persistent session server until stopped, signaled, idle-timed-out, or disconnected.
pub async fn serve_session(
    name: &str,
    target: ServeTarget,
    idle_timeout_secs: u64,
    startup_sock: Option<&Path>,
    foreground: bool,
    as_json: bool,
) -> Result<()> {
    let name = validate_session_name(name)?.to_string();
    let socket_path = session_socket_path(&name)?;
    let meta_path = session_meta_path(&name)?;
    let log_path = session_log_path(&name)?;

    let mut reporter = StartupReporter::connect(startup_sock, foreground).await;

    // Ensure no live daemon is already using this name
    if ping_session(&name).await {
        let msg = format!(
            "session '{name}' is already running; use `uic session stop --name {name}` or pass --replace"
        );
        reporter
            .send(&StartupMessage::Error {
                message: msg.clone(),
                error: Some(SessionError::from_uic_error(&UicError::Config(msg.clone()))),
            })
            .await;
        return Err(UicError::Config(msg));
    }
    let _ = std::fs::remove_file(&socket_path);
    let _ = std::fs::remove_file(&meta_path);

    // Connect backend, streaming any slow-connect status notices (e.g. Chrome Allow prompt)
    let (status_tx, mut status_rx) = mpsc::unbounded_channel::<String>();

    let backend_res = match target {
        ServeTarget::Browser {
            browser_cfg,
            task_cfg,
            initial_url,
        } => {
            let connect_fut =
                BrowserHandle::connect_or_launch_with_status(browser_cfg, Some(status_tx));
            tokio::pin!(connect_fut);
            let browser = loop {
                tokio::select! {
                    res = &mut connect_fut => break res,
                    Some(msg) = status_rx.recv() => {
                        reporter.send(&StartupMessage::Status { message: msg }).await;
                    }
                }
            };
            match browser {
                Ok(b) => {
                    if let Some(u) = initial_url {
                        if let Err(e) = b.cdp.navigate(&u).await {
                            Err(e)
                        } else {
                            Ok(SessionBackend::Browser {
                                browser: Box::new(b),
                                default_task_config: task_cfg,
                            })
                        }
                    } else {
                        Ok(SessionBackend::Browser {
                            browser: Box::new(b),
                            default_task_config: task_cfg,
                        })
                    }
                }
                Err(e) => Err(e),
            }
        }
        ServeTarget::Vnc {
            vnc_url,
            host,
            min_confidence,
        } => {
            drop(status_tx);
            VncClient::connect(&vnc_url, host.as_deref())
                .await
                .map(|client| SessionBackend::Vnc {
                    client,
                    vnc_url,
                    host,
                    default_min_confidence: min_confidence,
                })
        }
        ServeTarget::Rdp {
            rdp_cfg,
            min_confidence,
        } => {
            drop(status_tx);
            RdpClient::connect(rdp_cfg)
                .await
                .map(|client| SessionBackend::Rdp {
                    client,
                    default_min_confidence: min_confidence,
                })
        }
    };

    let backend = match backend_res {
        Ok(b) => b,
        Err(e) => {
            reporter
                .send(&StartupMessage::Error {
                    message: e.to_string(),
                    error: Some(SessionError::from_uic_error(&e)),
                })
                .await;
            return Err(e);
        }
    };

    let listener = match UnixListener::bind(&socket_path) {
        Ok(l) => l,
        Err(e) => {
            let err = UicError::Io(e);
            reporter
                .send(&StartupMessage::Error {
                    message: err.to_string(),
                    error: Some(SessionError::from_uic_error(&err)),
                })
                .await;
            return Err(err);
        }
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
    }

    let started_at_unix = now_unix_secs();
    let meta = backend.metadata(&name, socket_path.clone(), log_path.clone(), started_at_unix);
    let _cleanup = SessionCleanupGuard {
        socket_path: socket_path.clone(),
        meta_path: meta_path.clone(),
        pid: meta.pid,
    };

    if let Ok(meta_json) = serde_json::to_string_pretty(&meta) {
        let _ = std::fs::write(&meta_path, meta_json);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o600));
        }
    }

    let initial_status = backend.status(&meta).await;
    reporter
        .send(&StartupMessage::Ready {
            status: Box::new(initial_status.clone()),
        })
        .await;
    drop(reporter);

    if foreground {
        if as_json {
            println!("{}", serde_json::to_string_pretty(&initial_status).unwrap());
        } else {
            println!("{}", serde_json::to_string(&initial_status).unwrap());
        }
    }

    // Grab optional CDP / RDP handles for disconnect monitoring without holding the backend mutex
    let cdp_watch = match &backend {
        SessionBackend::Browser { browser, .. } => Some(browser.cdp.clone()),
        SessionBackend::Vnc { .. } | SessionBackend::Rdp { .. } => None,
    };
    let rdp_watch = match &backend {
        SessionBackend::Rdp { client, .. } => Some(client.disconnect_handle()),
        SessionBackend::Browser { .. } | SessionBackend::Vnc { .. } => None,
    };

    let backend = Arc::new(Mutex::new(backend));
    let meta = Arc::new(meta);
    let shutdown = Arc::new(Notify::new());
    let last_activity = Arc::new(Mutex::new(Instant::now()));

    let idle_dur = if idle_timeout_secs > 0 {
        Some(Duration::from_secs(idle_timeout_secs))
    } else {
        None
    };

    #[cfg(unix)]
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();

    let mut idle_tick = tokio::time::interval(Duration::from_secs(5));
    idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let cdp_disc = async {
            if let Some(cdp) = &cdp_watch {
                cdp.wait_disconnected().await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        let rdp_disc = async {
            if let Some(rdp) = &rdp_watch {
                rdp.wait_disconnected().await;
            } else {
                std::future::pending::<()>().await;
            }
        };

        let term_fut = async {
            #[cfg(unix)]
            {
                if let Some(s) = sigterm.as_mut() {
                    s.recv().await;
                    return;
                }
            }
            std::future::pending::<()>().await;
        };

        tokio::select! {
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _)) => {
                        let backend_c = Arc::clone(&backend);
                        let meta_c = Arc::clone(&meta);
                        let shutdown_c = Arc::clone(&shutdown);
                        let activity_c = Arc::clone(&last_activity);
                        tokio::spawn(async move {
                            handle_ipc_connection(stream, backend_c, meta_c, shutdown_c, activity_c).await;
                        });
                    }
                    Err(e) => {
                        eprintln!("session accept error: {e}");
                        break;
                    }
                }
            }
            _ = shutdown.notified() => {
                break;
            }
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            _ = term_fut => {
                break;
            }
            _ = cdp_disc => {
                eprintln!("CDP WebSocket disconnected; shutting down session '{}'", meta.name);
                break;
            }
            _ = rdp_disc => {
                eprintln!("RDP connection closed; shutting down session '{}'", meta.name);
                break;
            }
            _ = idle_tick.tick(), if idle_dur.is_some() => {
                if let Some(limit) = idle_dur {
                    if last_activity.lock().await.elapsed() >= limit {
                        eprintln!("session '{}' idle timeout reached; shutting down", meta.name);
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}

async fn handle_ipc_connection(
    stream: UnixStream,
    backend: Arc<Mutex<SessionBackend>>,
    meta: Arc<SessionMetadata>,
    shutdown: Arc<Notify>,
    last_activity: Arc<Mutex<Instant>>,
) {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let Ok(n) = reader.read_line(&mut line).await else {
        return;
    };
    if n == 0 {
        return;
    }

    *last_activity.lock().await = Instant::now();

    let env: SessionEnvelope = match serde_json::from_str(&line) {
        Ok(e) => e,
        Err(e) => {
            let resp = SessionResponse::err(UicError::Config(format!(
                "invalid session IPC request: {e}"
            )));
            let _ = write_json_line(&mut write_half, &resp).await;
            return;
        }
    };

    match &env.request {
        SessionRequest::Ping => {
            let resp = SessionResponse::ok_val(json!({
                "pong": true,
                "name": meta.name,
                "kind": meta.kind,
                "pid": meta.pid,
            }));
            let _ = write_json_line(&mut write_half, &resp).await;
            return;
        }
        SessionRequest::Stop => {
            {
                let guard = backend.lock().await;
                if let SessionBackend::Rdp { client, .. } = &*guard {
                    let _ = client.disconnect().await;
                }
            }
            let resp = SessionResponse::ok_val(json!({
                "stopped": true,
                "name": meta.name,
                "pid": meta.pid,
            }));
            let _ = write_json_line(&mut write_half, &resp).await;
            shutdown.notify_waiters();
            return;
        }
        _ => {}
    }

    let resp = {
        let mut guard = backend.lock().await;
        guard.execute(env, &meta).await
    };
    *last_activity.lock().await = Instant::now();
    let _ = write_json_line(&mut write_half, &resp).await;
}

async fn write_json_line<W: AsyncWriteExt + Unpin, T: Serialize>(
    w: &mut W,
    val: &T,
) -> std::io::Result<()> {
    let mut s = serde_json::to_string(val).unwrap_or_else(|_| r#"{"ok":false}"#.to_string());
    s.push('\n');
    w.write_all(s.as_bytes()).await?;
    w.flush().await
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Spawns a detached background session daemon via the current `uic` binary and waits
/// on a dedicated startup Unix socket until the daemon finishes connecting (or fails).
pub async fn spawn_background_session(
    name: &str,
    serve_args: Vec<String>,
    replace: bool,
    connect_timeout: Duration,
) -> Result<SessionStatus> {
    spawn_background_session_with_stdin(name, serve_args, replace, connect_timeout, None).await
}

/// Same as [`spawn_background_session`], optionally piping a secret payload (such as an RDP
/// password) to the daemon over stdin so it never appears in process arguments or files.
pub async fn spawn_background_session_with_stdin(
    name: &str,
    serve_args: Vec<String>,
    replace: bool,
    connect_timeout: Duration,
    stdin_secret: Option<String>,
) -> Result<SessionStatus> {
    let name = validate_session_name(name)?.to_string();

    if ping_session(&name).await {
        if replace {
            let _ = stop_session(&name).await;
            let sock = session_socket_path(&name)?;
            let deadline = Instant::now() + Duration::from_secs(5);
            while sock.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        } else {
            return Err(UicError::Config(format!(
                "session '{name}' is already running; use `uic session status --name {name}` to inspect, `uic session stop --name {name}` to stop, or pass --replace"
            )));
        }
    } else {
        // Clean stale socket/metadata if any
        if let Ok(p) = session_socket_path(&name) {
            let _ = std::fs::remove_file(p);
        }
        if let Ok(p) = session_meta_path(&name) {
            let _ = std::fs::remove_file(p);
        }
    }

    let dir = session_dir()?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let startup_sock = dir.join(format!(
        ".startup-{name}-{}-{nanos}.sock",
        std::process::id()
    ));
    let _startup_guard = TempFileGuard(startup_sock.clone());

    let startup_listener = UnixListener::bind(&startup_sock)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&startup_sock, std::fs::Permissions::from_mode(0o600));
    }

    let log_path = session_log_path(&name)?;
    let log_file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&log_path, std::fs::Permissions::from_mode(0o600));
    }
    let log_file_err = log_file.try_clone()?;

    let exe = std::env::current_exe().map_err(|e| {
        UicError::Browser(format!("could not resolve current uic executable path: {e}"))
    })?;

    let mut cmd = tokio::process::Command::new(exe);
    cmd.args(&serve_args)
        .arg("--startup-sock")
        .arg(&startup_sock)
        .env_remove("UIC_RDP_PASSWORD")
        .stdin(if stdin_secret.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_file_err));

    #[cfg(unix)]
    {
        // Put the daemon in its own process group so terminal SIGINT/SIGHUP don't kill it
        cmd.process_group(0);
    }

    let mut child = cmd.spawn().map_err(|e| {
        UicError::Browser(format!("failed to spawn uic session daemon: {e}"))
    })?;

    if let Some(secret) = stdin_secret {
        if let Some(mut child_stdin) = child.stdin.take() {
            let _ = child_stdin.write_all(secret.as_bytes()).await;
            let _ = child_stdin.flush().await;
            drop(child_stdin);
        }
    }

    let total_timeout = connect_timeout + Duration::from_secs(20);
    let deadline = tokio::time::sleep(total_timeout);
    tokio::pin!(deadline);

    // Wait for daemon to connect to startup_sock (or exit prematurely)
    let stream = tokio::select! {
        res = startup_listener.accept() => {
            match res {
                Ok((s, _)) => s,
                Err(e) => {
                    let _ = child.start_kill();
                    return Err(UicError::Io(e));
                }
            }
        }
        status = child.wait() => {
            let log_tail = read_log_tail(&log_path);
            return Err(UicError::Browser(format!(
                "uic session daemon exited prematurely ({:?}){}",
                status.ok(),
                if log_tail.is_empty() { String::new() } else { format!(": {log_tail}") }
            )));
        }
        _ = &mut deadline => {
            let _ = child.start_kill();
            return Err(UicError::Timeout(format!(
                "timed out waiting for session '{name}' to start (see {})",
                log_path.display()
            )));
        }
    };

    let mut reader = BufReader::new(stream);
    loop {
        let mut line = String::new();
        tokio::select! {
            read_res = reader.read_line(&mut line) => {
                match read_res {
                    Ok(0) => {
                        let log_tail = read_log_tail(&log_path);
                        return Err(UicError::Browser(format!(
                            "session daemon closed startup channel unexpectedly{}",
                            if log_tail.is_empty() { String::new() } else { format!(": {log_tail}") }
                        )));
                    }
                    Ok(_) => {
                        if let Ok(msg) = serde_json::from_str::<StartupMessage>(&line) {
                            match msg {
                                StartupMessage::Status { message } => {
                                    eprintln!("{message}");
                                }
                                StartupMessage::Ready { status } => {
                                    return Ok(*status);
                                }
                                StartupMessage::Error { message, error } => {
                                    return Err(error
                                        .map(SessionError::into_uic_error)
                                        .unwrap_or_else(|| UicError::Browser(message)));
                                }
                            }
                        }
                    }
                    Err(e) => return Err(UicError::Io(e)),
                }
            }
            _ = &mut deadline => {
                let _ = child.start_kill();
                return Err(UicError::Timeout(format!(
                    "timed out waiting for session '{name}' to become ready (see {})",
                    log_path.display()
                )));
            }
        }
    }
}

fn read_log_tail(path: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(path) else {
        return String::new();
    };
    let trimmed = text.trim();
    if trimmed.len() <= 500 {
        trimmed.to_string()
    } else {
        trimmed[trimmed.len() - 500..].to_string()
    }
}

/// Sends a single request envelope to a running named session over its Unix domain socket.
pub async fn send_request(name: &str, envelope: SessionEnvelope) -> Result<SessionResponse> {
    let sock = session_socket_path(name)?;
    let mut stream = UnixStream::connect(&sock).await.map_err(|e| {
        // Clean stale socket if connection was refused
        if e.kind() == std::io::ErrorKind::ConnectionRefused {
            let _ = std::fs::remove_file(&sock);
            if let Ok(m) = session_meta_path(name) {
                let _ = std::fs::remove_file(m);
            }
        }
        UicError::Browser(format!(
            "session '{name}' is not running (socket {}): {e}. Start it with `uic session start`",
            sock.display()
        ))
    })?;

    write_json_line(&mut stream, &envelope).await?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        return Err(UicError::Browser(format!(
            "session '{name}' closed the connection without replying"
        )));
    }
    serde_json::from_str::<SessionResponse>(&line)
        .map_err(|e| UicError::Browser(format!("invalid response from session '{name}': {e}")))
}

/// Returns true if a session daemon with `name` is alive and responds to Ping.
pub async fn ping_session(name: &str) -> bool {
    let Ok(sock) = session_socket_path(name) else {
        return false;
    };
    if !sock.exists() {
        return false;
    }
    let ping = tokio::time::timeout(
        Duration::from_millis(800),
        send_request(name, SessionEnvelope::from_env(SessionRequest::Ping)),
    )
    .await;
    matches!(ping, Ok(Ok(resp)) if resp.ok)
}

/// Queries live status of a named session.
pub async fn session_status(name: &str) -> Result<SessionStatus> {
    let resp = send_request(name, SessionEnvelope::from_env(SessionRequest::Status)).await?;
    if !resp.ok {
        return Err(resp
            .error
            .map(|e| e.into_uic_error())
            .unwrap_or_else(|| UicError::Browser(format!("session '{name}' status failed"))));
    }
    let data = resp
        .data
        .ok_or_else(|| UicError::Browser("missing status payload".into()))?;
    serde_json::from_value(data)
        .map_err(|e| UicError::Browser(format!("failed to parse session status: {e}")))
}

/// Stops a running named session daemon (and cleans stale files if already dead).
pub async fn stop_session(name: &str) -> Result<bool> {
    let sock = session_socket_path(name)?;
    let meta = session_meta_path(name)?;
    if !sock.exists() && !meta.exists() {
        return Ok(false);
    }
    match send_request(name, SessionEnvelope::from_env(SessionRequest::Stop)).await {
        Ok(_) => {
            // Wait briefly for daemon to remove its socket cleanly
            let deadline = Instant::now() + Duration::from_secs(3);
            while sock.exists() && Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Ok(true)
        }
        Err(_) => {
            let _ = std::fs::remove_file(&sock);
            let _ = std::fs::remove_file(&meta);
            Ok(false)
        }
    }
}

/// Lists all active sessions in the session directory, automatically removing stale sockets.
pub async fn list_sessions() -> Result<Vec<SessionStatus>> {
    let dir = session_dir()?;
    let mut names = Vec::new();
    let entries = std::fs::read_dir(&dir)?;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if fname.starts_with('.') {
            continue;
        }
        if let Some(stem) = fname
            .strip_suffix(".sock")
            .or_else(|| fname.strip_suffix(".json"))
        {
            if !names.iter().any(|n| n == stem) {
                names.push(stem.to_string());
            }
        }
    }
    names.sort();

    let mut active = Vec::new();
    for name in names {
        match tokio::time::timeout(Duration::from_secs(2), session_status(&name)).await {
            Ok(Ok(st)) => active.push(st),
            _ => {
                // Clean stale files for dead sessions
                if let Ok(s) = session_socket_path(&name) {
                    let _ = std::fs::remove_file(s);
                }
                if let Ok(m) = session_meta_path(&name) {
                    let _ = std::fs::remove_file(m);
                }
            }
        }
    }
    Ok(active)
}

/// Stops all active sessions and returns the names of sessions that were stopped.
pub async fn stop_all_sessions() -> Result<Vec<String>> {
    let sessions = list_sessions().await?;
    let mut stopped = Vec::new();
    for s in sessions {
        if stop_session(&s.metadata.name).await.unwrap_or(false) {
            stopped.push(s.metadata.name);
        }
    }
    Ok(stopped)
}

/// Parses a shell-like command line (supporting single quotes, double quotes, and backslash escapes)
/// into argument tokens for `uic shell`.
pub fn parse_shell_words(input: &str) -> Result<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    current.push(c);
                }
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            current.push(chars.next().unwrap());
                        } else {
                            current.push(c);
                        }
                    } else {
                        current.push(c);
                    }
                } else {
                    current.push(c);
                }
            }
            Some(_) => current.push(c),
            None => match c {
                '#' if !in_word => break,
                '\'' | '"' => {
                    quote = Some(c);
                    in_word = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        in_word = true;
                    }
                }
                w if w.is_whitespace() => {
                    if in_word {
                        words.push(std::mem::take(&mut current));
                        in_word = false;
                    }
                }
                _ => {
                    current.push(c);
                    in_word = true;
                }
            },
        }
    }

    if let Some(q) = quote {
        return Err(UicError::Config(format!("unclosed quote ({q}) in command")));
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_shell_words() {
        assert_eq!(
            parse_shell_words(r#"type "Work Email" 'ada@example.com' --submit"#).unwrap(),
            vec!["type", "Work Email", "ada@example.com", "--submit"]
        );
        assert_eq!(
            parse_shell_words(r#"click "Sign \"In\" button" # comment"#).unwrap(),
            vec!["click", r#"Sign "In" button"#]
        );
        assert!(parse_shell_words(r#"click "unterminated"#).is_err());
        assert_eq!(parse_shell_words("   # comment only").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn test_validate_session_name() {
        assert!(validate_session_name("default").is_ok());
        assert!(validate_session_name("work-1_chrome.dev").is_ok());
        assert!(validate_session_name("").is_err());
        assert!(validate_session_name("../escape").is_err());
        assert!(validate_session_name(".hidden").is_err());
        assert!(validate_session_name("a/b").is_err());
    }
}
