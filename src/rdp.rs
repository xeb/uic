//! Pure-Rust Remote Desktop Protocol (RDP) client powered by IronRDP.
//!
//! Supports TLS + Network Level Authentication (CredSSP / NLA) and legacy TLS security,
//! continuous background PDU processing (handling graphics updates, AutoDetect keepalives,
//! and Deactivation-Reactivation sequences including dynamic resolution changes),
//! fast-path & slow-path input fallback, Unicode + XT/AT scancode keyboard chords,
//! MS-RDPEDISP dynamic display resizing, and Gemini Decisions API visual targeting.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use image::{imageops, RgbImage};
use ironrdp_cliprdr::chunked_fetch::{ChunkedFetch, ChunkedFetchProgress};
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, FileContentsResponse,
    FileDescriptor,
};
use ironrdp_cliprdr::CliprdrClient;
use ironrdp_connector::connection_activation::ConnectionActivationState;
use ironrdp_connector::{
    ClientConnector, ConnectionOutcome, Credentials, DesktopSize, ServerName,
};
use ironrdp_core::WriteBuf;
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_displaycontrol::pdu::MonitorLayoutEntry;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_input::{
    Database as InputDatabase, MouseButton, MousePosition, Operation, Scancode, WheelRotations,
};
use ironrdp_pdu::gcc;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags as FastPathKeyboardFlags};
use ironrdp_pdu::input::{
    scan_code, sync, unicode, InputEvent, InputEventPdu, ScanCodePdu, SyncPdu, UnicodePdu,
};
use ironrdp_pdu::rdp::capability_sets::{InputFlags, MajorPlatformType, RailSupportLevel};
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_pdu::rdp::headers::ShareDataPdu;
use ironrdp_rdpdr::Rdpdr;
use ironrdp_rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use ironrdp_tls::CertificateValidation;
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use ironrdp_tokio::{FramedWrite as _, TokioFramed};
use serde::{Deserialize, Serialize};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, Notify};

use crate::decisions::{DecisionsClient, Question};
use crate::error::{Result, UicError};
use crate::rdp_transfer::{
    self, ClipEvent, MultiDriveRdpdrBackend, RdpClipboardDownloadOutcome, RdpClipboardFile,
    RdpShareInfo, RdpShareSpec, RdpShareStatus, RdpTransferOutcome, RdpTransferredFile,
    RdpdrShareRegistry, StagedLocalFile, UicCliprdrBackend, CLIPBOARD_FETCH_CHUNK_SIZE,
    MAX_CLIPBOARD_FILE_BYTES,
};
use crate::vision;

pub const DEFAULT_RDP_URL: &str = "rdp://127.0.0.1:3389";
pub const DEFAULT_RDP_PORT: u16 = 3389;
pub const DEFAULT_RDP_WIDTH: u16 = 1280;
pub const DEFAULT_RDP_HEIGHT: u16 = 720;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RdpSecurity {
    /// Negotiate NLA (CredSSP/HYBRID_EX/HYBRID) when supported, or fall back to TLS (SSL).
    #[default]
    Auto,
    /// Require Network Level Authentication (CredSSP/HYBRID_EX/HYBRID) only.
    Nla,
    /// Use legacy TLS (SSL) security without CredSSP/NLA.
    Tls,
}

impl std::str::FromStr for RdpSecurity {
    type Err = UicError;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "nla" | "credssp" | "hybrid" => Ok(Self::Nla),
            "tls" | "ssl" => Ok(Self::Tls),
            other => Err(UicError::Config(format!(
                "invalid RDP security mode '{other}' (expected auto, nla, or tls)"
            ))),
        }
    }
}

impl RdpSecurity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nla => "nla",
            Self::Tls => "tls",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RdpMouseButton {
    #[default]
    Left,
    Right,
    Middle,
}

impl RdpMouseButton {
    fn to_ironrdp(self) -> MouseButton {
        match self {
            Self::Left => MouseButton::Left,
            Self::Right => MouseButton::Right,
            Self::Middle => MouseButton::Middle,
        }
    }
}

/// Configuration for connecting to an RDP server.
#[derive(Clone)]
pub struct RdpConfig {
    pub rdp_url: String,
    pub username: Option<String>,
    pub password: Option<String>,
    pub domain: Option<String>,
    pub width: u16,
    pub height: u16,
    pub security: RdpSecurity,
    pub strict_tls: bool,
    pub connect_timeout: Duration,
    /// Local directories to redirect as RDPDR drives (`\\tsclient\<name>`).
    pub shares: Vec<RdpShareSpec>,
}

impl Default for RdpConfig {
    fn default() -> Self {
        Self {
            rdp_url: DEFAULT_RDP_URL.to_string(),
            username: None,
            password: None,
            domain: None,
            width: DEFAULT_RDP_WIDTH,
            height: DEFAULT_RDP_HEIGHT,
            security: RdpSecurity::Auto,
            strict_tls: false,
            connect_timeout: Duration::from_secs(30),
            shares: Vec::new(),
        }
    }
}

impl fmt::Debug for RdpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RdpConfig")
            .field("rdp_url", &sanitize_rdp_url(&self.rdp_url))
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("domain", &self.domain)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("security", &self.security)
            .field("strict_tls", &self.strict_tls)
            .field("connect_timeout", &self.connect_timeout)
            .field("shares", &self.shares)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ParsedRdpEndpoint {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub domain: Option<String>,
}

impl fmt::Debug for ParsedRdpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedRdpEndpoint")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("domain", &self.domain)
            .finish()
    }
}

impl ParsedRdpEndpoint {
    /// Returns a safe, password-free endpoint string (`rdp://host:port`).
    pub fn sanitized_endpoint(&self) -> String {
        if self.host.contains(':') {
            format!("rdp://[{}]:{}", self.host, self.port)
        } else {
            format!("rdp://{}:{}", self.host, self.port)
        }
    }
}

/// Strips any embedded credentials from an RDP URL for safe logging and session metadata.
pub fn sanitize_rdp_url(raw: &str) -> String {
    parse_rdp_url(raw)
        .map(|p| p.sanitized_endpoint())
        .unwrap_or_else(|_| {
            // Strip userinfo conservatively if URL parsing failed
            let body = raw
                .strip_prefix("rdp://")
                .or_else(|| raw.strip_prefix("tcp://"))
                .unwrap_or(raw);
            let after_at = body.rsplit_once('@').map(|(_, h)| h).unwrap_or(body);
            format!("rdp://{after_at}")
        })
}

/// Parses an RDP endpoint (`rdp://[domain\\user[:pass]@]host[:port]`, `host:port`, `[::1]:3389`, or `host`).
pub fn parse_rdp_url(raw: &str) -> Result<ParsedRdpEndpoint> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(UicError::Config("RDP URL cannot be empty".into()));
    }

    let without_scheme = trimmed
        .strip_prefix("rdp://")
        .or_else(|| trimmed.strip_prefix("RDP://"))
        .or_else(|| trimmed.strip_prefix("tcp://"))
        .unwrap_or(trimmed);

    // Strip any trailing slash / path component
    let authority = without_scheme.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return Err(UicError::Config(format!(
            "invalid RDP URL '{raw}': missing host"
        )));
    }

    // Use rsplit_once('@') so UPN usernames like user@corp.example@host work properly.
    let (userinfo, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };

    let (username, password, domain) = if let Some(u) = userinfo {
        let (user_part, pass_part) = match u.split_once(':') {
            Some((usr, pwd)) => (usr, Some(pwd.to_string())),
            None => (u, None),
        };
        let (dom, usr) = split_domain_username(user_part);
        (
            if usr.is_empty() { None } else { Some(usr) },
            pass_part,
            dom,
        )
    } else {
        (None, None, None)
    };

    let (host, port) = if let Some(rest) = hostport.strip_prefix('[') {
        let (h, after_bracket) = rest.split_once(']').ok_or_else(|| {
            UicError::Config(format!("invalid IPv6 address in RDP URL '{raw}'"))
        })?;
        if h.is_empty() {
            return Err(UicError::Config(format!(
                "invalid RDP URL '{raw}': empty IPv6 host"
            )));
        }
        let port = if let Some(p_str) = after_bracket.strip_prefix(':') {
            p_str.parse::<u16>().map_err(|_| {
                UicError::Config(format!("invalid port '{p_str}' in RDP URL '{raw}'"))
            })?
        } else if after_bracket.is_empty() {
            DEFAULT_RDP_PORT
        } else {
            return Err(UicError::Config(format!(
                "unexpected suffix '{after_bracket}' in RDP URL '{raw}'"
            )));
        };
        (h.to_string(), port)
    } else if let Some((h, p_str)) = hostport.rsplit_once(':') {
        // Distinguish bare IPv6 (multiple colons) from host:port (single colon)
        if h.contains(':') {
            (hostport.to_string(), DEFAULT_RDP_PORT)
        } else {
            let port = p_str.parse::<u16>().map_err(|_| {
                UicError::Config(format!("invalid port '{p_str}' in RDP URL '{raw}'"))
            })?;
            (h.to_string(), port)
        }
    } else {
        (hostport.to_string(), DEFAULT_RDP_PORT)
    };

    if host.is_empty() {
        return Err(UicError::Config(format!(
            "invalid RDP URL '{raw}': missing host"
        )));
    }

    Ok(ParsedRdpEndpoint {
        host,
        port,
        username,
        password,
        domain,
    })
}

fn split_domain_username(raw: &str) -> (Option<String>, String) {
    if let Some((dom, usr)) = raw.split_once('\\').or_else(|| raw.split_once('/')) {
        if !dom.is_empty() && !usr.is_empty() {
            return (Some(dom.to_string()), usr.to_string());
        }
    }
    (None, raw.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpClickOutcome {
    pub target: String,
    pub x: u16,
    pub y: u16,
    pub coarse_cell: String,
    pub coarse_confidence: f64,
    pub fine_cell: String,
    pub fine_confidence: f64,
    pub capture_ms: u64,
    pub decision_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpAssertOutcome {
    pub condition: String,
    pub passed: bool,
    pub probability: f64,
    pub confidence: f64,
    pub capture_ms: u64,
    pub decision_ms: u64,
    pub total_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpChoiceOutcome {
    pub question: String,
    pub choice: String,
    pub confidence: f64,
    pub probabilities: BTreeMap<String, f64>,
    pub capture_ms: u64,
    pub decision_ms: u64,
    pub total_ms: u64,
}

/// Cloneable disconnect monitor so session daemons can detect remote disconnects without holding a lock.
#[derive(Clone)]
pub struct RdpDisconnectHandle {
    disconnected: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

impl RdpDisconnectHandle {
    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::SeqCst)
    }

    pub async fn wait_disconnected(&self) {
        if self.is_disconnected() {
            return;
        }
        let notified = self.notify.notified();
        if self.is_disconnected() {
            return;
        }
        notified.await;
    }
}

enum RdpCmd {
    SendOps {
        ops: Vec<Operation>,
        reply: oneshot::Sender<Result<()>>,
    },
    CaptureFrame {
        refresh: bool,
        reply: oneshot::Sender<Result<RgbImage>>,
    },
    Resize {
        width: u16,
        height: u16,
        reply: oneshot::Sender<Result<(u16, u16)>>,
    },
    ShareAdd {
        spec: RdpShareSpec,
        reply: oneshot::Sender<Result<RdpShareInfo>>,
    },
    ShareRemove {
        name: String,
        reply: oneshot::Sender<Result<RdpShareInfo>>,
    },
    ClipboardGet {
        reply: oneshot::Sender<Result<String>>,
    },
    ClipboardSet {
        text: String,
        reply: oneshot::Sender<Result<()>>,
    },
    ClipboardFiles {
        reply: oneshot::Sender<Result<Vec<RdpClipboardFile>>>,
    },
    ClipboardDownload {
        out_dir: PathBuf,
        reply: oneshot::Sender<Result<RdpClipboardDownloadOutcome>>,
    },
    ClipboardStage {
        paths: Vec<PathBuf>,
        reply: oneshot::Sender<Result<Vec<RdpClipboardFile>>>,
    },
    Disconnect {
        reply: oneshot::Sender<Result<()>>,
    },
}

struct PendingCapture {
    refresh: bool,
    seq_at_request: u64,
    requested_at: Instant,
    first_update_at: Option<Instant>,
    sent_redraw_nudge: bool,
    reply: oneshot::Sender<Result<RgbImage>>,
}

/// Asynchronous pure-Rust RDP client keeping an active background PDU loop.
pub struct RdpClient {
    cmd_tx: mpsc::UnboundedSender<RdpCmd>,
    endpoint: String,
    username: Option<String>,
    width: Arc<AtomicU16>,
    height: Arc<AtomicU16>,
    supports_unicode: Arc<AtomicBool>,
    disconnected: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
    disconnect_reason: Arc<Mutex<Option<String>>>,
    share_registry: Arc<Mutex<RdpdrShareRegistry>>,
    share_notify: Arc<Notify>,
}

impl RdpClient {
    pub async fn connect(cfg: RdpConfig) -> Result<Self> {
        let parsed = parse_rdp_url(&cfg.rdp_url)?;
        let endpoint = parsed.sanitized_endpoint();

        // Merge credentials: explicit config overrides URL-embedded values
        let raw_username = cfg
            .username
            .filter(|s| !s.is_empty())
            .or(parsed.username)
            .unwrap_or_default();
        let (split_dom, username) = if cfg.domain.is_none() {
            split_domain_username(&raw_username)
        } else {
            (None, raw_username)
        };
        let domain = cfg
            .domain
            .filter(|s| !s.is_empty())
            .or(split_dom)
            .or(parsed.domain);
        let password = cfg.password.or(parsed.password).unwrap_or_default();

        let connect_timeout = cfg.connect_timeout.max(Duration::from_secs(1));
        let host = parsed.host.clone();
        let port = parsed.port;

        let tcp_stream = tokio::time::timeout(
            connect_timeout,
            TcpStream::connect((host.as_str(), port)),
        )
        .await
        .map_err(|_| {
            UicError::Timeout(format!(
                "timed out connecting to RDP server {endpoint} after {}ms",
                connect_timeout.as_millis()
            ))
        })?
        .map_err(|e| UicError::Rdp(format!("RDP TCP connect failed ({endpoint}): {e}")))?;

        let _ = tcp_stream.set_nodelay(true);
        let client_addr = tcp_stream
            .local_addr()
            .map_err(|e| UicError::Rdp(format!("failed to read local TCP address: {e}")))?;

        let req_width = cfg.width.clamp(200, 8192) & !1;
        let req_height = cfg.height.clamp(200, 8192);

        let enable_tls = matches!(cfg.security, RdpSecurity::Auto | RdpSecurity::Tls);
        let enable_credssp = matches!(cfg.security, RdpSecurity::Auto | RdpSecurity::Nla);
        let autologon = !username.is_empty() && !password.is_empty();

        let connector_cfg = ironrdp_connector::Config {
            desktop_size: DesktopSize {
                width: req_width,
                height: req_height,
            },
            monitor_layout: None,
            desktop_scale_factor: 0,
            desktop_physical_size: None,
            desktop_orientation: None,
            device_scale_factor: None,
            monitor_extended_layout: None,
            relative_mouse_input: false,
            enable_tls,
            enable_credssp,
            enable_standard_rdp_security: false,
            credentials: Credentials::UsernamePassword {
                username: username.clone(),
                password,
            },
            domain,
            client_build: 0,
            client_name: "uic".to_string(),
            keyboard_type: gcc::KeyboardType::IBM_ENHANCED,
            keyboard_subtype: 0,
            keyboard_functional_keys_count: 12,
            keyboard_layout: 0x0409, // US English
            connection_type: gcc::ConnectionType::Lan,
            ime_file_name: String::new(),
            bitmap: None,
            dig_product_id: String::new(),
            client_dir: "C:\\Windows\\System32\\mstscax.dll".to_string(),
            alternate_shell: String::new(),
            work_dir: String::new(),
            remote_application_mode: false,
            rail_support_level: RailSupportLevel::empty(),
            platform: current_platform(),
            hardware_id: None,
            request_data: None,
            autologon,
            enable_audio_playback: false,
            enable_audio_capture: false,
            performance_flags: PerformanceFlags::default(),
            license_cache: None,
            timezone_info: TimezoneInfo::default(),
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
            multitransport_flags: None,
            support_dyn_vc_gfx_protocol: false,
        };

        let (share_registry, initial_drives, share_notify) =
            RdpdrShareRegistry::new(&cfg.shares);
        let rdpdr_backend = MultiDriveRdpdrBackend::new(Arc::clone(&share_registry));
        let rdpdr = Rdpdr::new(Box::new(rdpdr_backend), "uic".to_string()).with_drives(
            if initial_drives.is_empty() {
                None
            } else {
                Some(initial_drives)
            },
        );
        let rdpsnd = Rdpsnd::new(Box::new(NoopRdpsndBackend));
        let (clip_tx, clip_rx) = mpsc::unbounded_channel();
        let cliprdr = CliprdrClient::new(Box::new(UicCliprdrBackend::new(clip_tx)));

        let mut connector = ClientConnector::new(connector_cfg, client_addr)
            .with_static_channel(
                DrdynvcClient::new()
                    .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new()))),
            )
            // [MS-RDPEFS] Appendix A<1>: rdpsnd must be advertised alongside rdpdr for Windows to activate rdpdr
            .with_static_channel(rdpsnd)
            .with_static_channel(rdpdr)
            .with_static_channel(cliprdr);

        let mut framed = TokioFramed::new(tcp_stream);

        let should_upgrade = tokio::time::timeout(
            connect_timeout,
            ironrdp_tokio::connect_begin(&mut framed, &mut connector),
        )
        .await
        .map_err(|_| UicError::Timeout(format!("RDP negotiation timed out ({endpoint})")))?
        .map_err(|e| UicError::Rdp(format!("RDP connection initiation failed ({endpoint}): {e}")))?;

        let initial_stream = framed.into_inner_no_leftover();

        let cert_validation = if cfg.strict_tls {
            CertificateValidation::Strict
        } else {
            CertificateValidation::DangerouslyAcceptInvalidCertificate
        };

        let (tls_stream, tls_cert) = tokio::time::timeout(
            connect_timeout,
            ironrdp_tls::upgrade_with_certificate_validation(
                initial_stream,
                &host,
                cert_validation,
            ),
        )
        .await
        .map_err(|_| UicError::Timeout(format!("RDP TLS handshake timed out ({endpoint})")))?
        .map_err(|e| UicError::Rdp(format!("RDP TLS handshake failed ({endpoint}): {e}")))?;

        let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
            .ok_or_else(|| {
                UicError::Rdp("RDP server TLS certificate has unaligned or missing public key".into())
            })?
            .to_vec();

        let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);
        let mut upgraded_framed = TokioFramed::new(tls_stream);
        let mut network_client = ReqwestNetworkClient::new();

        let outcome = tokio::time::timeout(
            connect_timeout,
            ironrdp_tokio::connect_finalize(
                upgraded,
                connector,
                &mut upgraded_framed,
                &mut network_client,
                ServerName::new(&host),
                server_public_key,
                None,
            ),
        )
        .await
        .map_err(|_| UicError::Timeout(format!("RDP handshake finalization timed out ({endpoint})")))?
        .map_err(|e| {
            UicError::Rdp(format!(
                "RDP authentication/finalization failed ({endpoint}): {e}"
            ))
        })?;

        let conn_result = match outcome {
            ConnectionOutcome::Connected(res) => res,
            ConnectionOutcome::Redirected(redir) => {
                return Err(UicError::Rdp(format!(
                    "RDP server requested redirection to session {} (redirection not yet followed)",
                    redir.session_id
                )));
            }
        };

        let initial_w = conn_result.desktop_size.width;
        let initial_h = conn_result.desktop_size.height;
        let initial_unicode = conn_result.input_flags.contains(InputFlags::UNICODE);

        let image = DecodedImage::new(PixelFormat::RgbA32, initial_w, initial_h);

        let mut active_stage = ActiveStageBuilder {
            static_channels: conn_result.static_channels,
            user_channel_id: conn_result.user_channel_id,
            io_channel_id: conn_result.io_channel_id,
            message_channel_id: conn_result.message_channel_id,
            share_id: conn_result.share_id,
            compression_type: conn_result.compression_type,
            enable_server_pointer: conn_result.enable_server_pointer,
            pointer_software_rendering: conn_result.pointer_software_rendering,
        }
        .build();
        active_stage.set_window_support_level(conn_result.window_support_level);

        let width = Arc::new(AtomicU16::new(initial_w));
        let height = Arc::new(AtomicU16::new(initial_h));
        let supports_unicode = Arc::new(AtomicBool::new(initial_unicode));
        let disconnected = Arc::new(AtomicBool::new(false));
        let disconnect_notify = Arc::new(Notify::new());
        let disconnect_reason = Arc::new(std::sync::Mutex::new(None));

        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();

        let task_width = Arc::clone(&width);
        let task_height = Arc::clone(&height);
        let task_unicode = Arc::clone(&supports_unicode);
        let task_disc = Arc::clone(&disconnected);
        let task_notify = Arc::clone(&disconnect_notify);
        let task_reason = Arc::clone(&disconnect_reason);
        let task_shares = Arc::clone(&share_registry);

        tokio::spawn(async move {
            let reason = run_rdp_loop(
                upgraded_framed,
                active_stage,
                image,
                conn_result.activation_factory,
                conn_result.input_flags,
                conn_result.refresh_rect_support,
                conn_result.suppress_output_support,
                cmd_rx,
                clip_rx,
                task_shares,
                task_width,
                task_height,
                task_unicode,
            )
            .await;

            if let Ok(mut guard) = task_reason.lock() {
                *guard = reason;
            }
            task_disc.store(true, Ordering::SeqCst);
            task_notify.notify_waiters();
        });

        Ok(Self {
            cmd_tx,
            endpoint,
            username: if username.is_empty() {
                None
            } else {
                Some(username)
            },
            width,
            height,
            supports_unicode,
            disconnected,
            disconnect_notify,
            disconnect_reason,
            share_registry,
            share_notify,
        })
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn username(&self) -> Option<&str> {
        self.username.as_deref()
    }

    pub fn width(&self) -> u16 {
        self.width.load(Ordering::SeqCst)
    }

    pub fn height(&self) -> u16 {
        self.height.load(Ordering::SeqCst)
    }

    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::SeqCst)
    }

    pub fn disconnect_handle(&self) -> RdpDisconnectHandle {
        RdpDisconnectHandle {
            disconnected: Arc::clone(&self.disconnected),
            notify: Arc::clone(&self.disconnect_notify),
        }
    }

    fn disconnected_error(&self) -> UicError {
        let reason = self
            .disconnect_reason
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or_else(|| "RDP session disconnected".to_string());
        UicError::Rdp(reason)
    }

    async fn send_ops(&self, ops: Vec<Operation>) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::SendOps { ops, reply: tx })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Captures the current RDP desktop framebuffer as an RGB image.
    ///
    /// On initial connect, waits briefly for the first graphics update burst to finish painting.
    /// When `refresh` is true, requests a full redraw from the server before snapshotting.
    pub async fn capture_frame(&self, refresh: bool) -> Result<RgbImage> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::CaptureFrame { refresh, reply: tx })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    pub async fn move_mouse(&self, x: u16, y: u16) -> Result<()> {
        self.send_ops(vec![Operation::MouseMove(MousePosition { x, y })])
            .await
    }

    pub async fn click_xy(
        &self,
        x: u16,
        y: u16,
        button: RdpMouseButton,
        double: bool,
    ) -> Result<()> {
        let btn = button.to_ironrdp();
        self.send_ops(vec![Operation::MouseMove(MousePosition { x, y })])
            .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.send_ops(vec![Operation::MouseButtonPressed(btn)])
            .await?;
        tokio::time::sleep(Duration::from_millis(35)).await;
        self.send_ops(vec![Operation::MouseButtonReleased(btn)])
            .await?;

        if double {
            tokio::time::sleep(Duration::from_millis(45)).await;
            self.send_ops(vec![Operation::MouseButtonPressed(btn)])
                .await?;
            tokio::time::sleep(Duration::from_millis(35)).await;
            self.send_ops(vec![Operation::MouseButtonReleased(btn)])
                .await?;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(())
    }

    pub async fn drag(
        &self,
        x1: u16,
        y1: u16,
        x2: u16,
        y2: u16,
        button: RdpMouseButton,
    ) -> Result<()> {
        let btn = button.to_ironrdp();
        self.send_ops(vec![Operation::MouseMove(MousePosition { x: x1, y: y1 })])
            .await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.send_ops(vec![Operation::MouseButtonPressed(btn)])
            .await?;
        tokio::time::sleep(Duration::from_millis(25)).await;

        const STEPS: u32 = 10;
        for step in 1..=STEPS {
            let t = step as f64 / STEPS as f64;
            let nx = (x1 as f64 + (x2 as f64 - x1 as f64) * t).round() as u16;
            let ny = (y1 as f64 + (y2 as f64 - y1 as f64) * t).round() as u16;
            self.send_ops(vec![Operation::MouseMove(MousePosition { x: nx, y: ny })])
                .await?;
            tokio::time::sleep(Duration::from_millis(12)).await;
        }

        self.send_ops(vec![Operation::MouseButtonReleased(btn)])
            .await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        Ok(())
    }

    /// Scrolls the mouse wheel by `notches` clicks.
    ///
    /// Convention matches `uic scroll`:
    /// - Vertical (`horizontal = false`): positive scrolls down, negative scrolls up.
    /// - Horizontal (`horizontal = true`): positive scrolls right, negative scrolls left.
    pub async fn scroll(
        &self,
        notches: i32,
        pos: Option<(u16, u16)>,
        horizontal: bool,
    ) -> Result<()> {
        if let Some((x, y)) = pos {
            self.move_mouse(x, y).await?;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        if notches == 0 {
            return Ok(());
        }

        // MS-RDPBCGR 2.2.8.1.1.3.1.1.3:
        // Vertical: positive rotation = away from user (scroll up); negative = toward user (scroll down).
        // Horizontal: positive = scroll right; negative = scroll left.
        let unit: i16 = if horizontal {
            if notches > 0 {
                120
            } else {
                -120
            }
        } else if notches > 0 {
            -120
        } else {
            120
        };

        let count = notches.unsigned_abs().min(50);
        for _ in 0..count {
            self.send_ops(vec![Operation::WheelRotations(WheelRotations {
                is_vertical: !horizontal,
                rotation_units: unit,
            })])
            .await?;
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        Ok(())
    }

    pub async fn clear_field(&self) -> Result<()> {
        self.press_key_chord("Ctrl+A").await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.press_key_chord("Backspace").await?;
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(())
    }

    pub async fn type_text(&self, text: &str, clear: bool, submit: bool) -> Result<()> {
        if clear {
            self.clear_field().await?;
        }
        let use_unicode = self.supports_unicode.load(Ordering::SeqCst);

        for ch in text.chars() {
            match ch {
                '\n' | '\r' => {
                    let enter = Scancode::from_u8(false, 0x1C);
                    self.tap_scancode(enter).await?;
                }
                '\t' => {
                    let tab = Scancode::from_u8(false, 0x0F);
                    self.tap_scancode(tab).await?;
                }
                _ if use_unicode => {
                    self.send_ops(vec![Operation::UnicodeKeyPressed(ch)]).await?;
                    tokio::time::sleep(Duration::from_millis(8)).await;
                    self.send_ops(vec![Operation::UnicodeKeyReleased(ch)]).await?;
                    tokio::time::sleep(Duration::from_millis(8)).await;
                }
                _ => {
                    if let Some((sc, shifted)) = ascii_to_scancode(ch) {
                        if shifted {
                            let lshift = Scancode::from_u8(false, 0x2A);
                            self.send_ops(vec![Operation::KeyPressed(lshift)]).await?;
                            tokio::time::sleep(Duration::from_millis(8)).await;
                            self.tap_scancode(sc).await?;
                            self.send_ops(vec![Operation::KeyReleased(lshift)]).await?;
                            tokio::time::sleep(Duration::from_millis(8)).await;
                        } else {
                            self.tap_scancode(sc).await?;
                        }
                    } else {
                        // Fall back to Unicode event even if flag wasn't advertised
                        self.send_ops(vec![Operation::UnicodeKeyPressed(ch)]).await?;
                        tokio::time::sleep(Duration::from_millis(8)).await;
                        self.send_ops(vec![Operation::UnicodeKeyReleased(ch)]).await?;
                        tokio::time::sleep(Duration::from_millis(8)).await;
                    }
                }
            }
        }

        if submit {
            tokio::time::sleep(Duration::from_millis(40)).await;
            self.tap_scancode(Scancode::from_u8(false, 0x1C)).await?;
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        Ok(())
    }

    async fn tap_scancode(&self, sc: Scancode) -> Result<()> {
        self.send_ops(vec![Operation::KeyPressed(sc)]).await?;
        tokio::time::sleep(Duration::from_millis(12)).await;
        self.send_ops(vec![Operation::KeyReleased(sc)]).await?;
        tokio::time::sleep(Duration::from_millis(12)).await;
        Ok(())
    }

    /// Sends a single key or modifier chord (e.g. `Enter`, `Escape`, `Ctrl+C`, `Alt+F4`, `Win+R`).
    pub async fn press_key_chord(&self, chord: &str) -> Result<()> {
        let keys = parse_key_chord(chord)?;
        let (modifiers, main_keys) = if keys.len() > 1 {
            (&keys[..keys.len() - 1], &keys[keys.len() - 1..])
        } else {
            (&[][..], &keys[..])
        };

        for &m in modifiers {
            self.send_ops(vec![Operation::KeyPressed(m)]).await?;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for &k in main_keys {
            self.send_ops(vec![Operation::KeyPressed(k)]).await?;
            tokio::time::sleep(Duration::from_millis(15)).await;
            self.send_ops(vec![Operation::KeyReleased(k)]).await?;
        }
        for &m in modifiers.iter().rev() {
            tokio::time::sleep(Duration::from_millis(10)).await;
            self.send_ops(vec![Operation::KeyReleased(m)]).await?;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        Ok(())
    }

    /// Requests a dynamic desktop resize over MS-RDPEDISP.
    pub async fn resize(&self, width: u16, height: u16) -> Result<(u16, u16)> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::Resize {
                width,
                height,
                reply: tx,
            })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Lists currently redirected local directories (`RDPDR` drives).
    pub fn share_list(&self) -> Vec<RdpShareInfo> {
        self.share_registry
            .lock()
            .map(|r| r.list_infos())
            .unwrap_or_default()
    }

    /// Dynamically mounts a local directory into the active RDP session as `\\tsclient\<name>`.
    pub async fn share_add(&self, path: &Path, name: Option<&str>) -> Result<RdpShareInfo> {
        let canonical = std::fs::canonicalize(path).map_err(|e| {
            UicError::Config(format!(
                "RDP share directory '{}' does not exist or cannot be accessed: {e}",
                path.display()
            ))
        })?;
        if !canonical.is_dir() {
            return Err(UicError::Config(format!(
                "RDP share path '{}' is not a directory",
                canonical.display()
            )));
        }
        let share_name = match name {
            Some(n) => rdp_transfer::sanitize_share_name(n)?,
            None => {
                let base = canonical
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("share");
                rdp_transfer::sanitize_share_name(base)?
            }
        };
        let spec = RdpShareSpec {
            name: share_name,
            path: canonical,
        };
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::ShareAdd { spec, reply: tx })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Waits up to `timeout` for a mounted share's status to leave `Pending`.
    pub async fn wait_share_ready(
        &self,
        device_id: u32,
        timeout: Duration,
    ) -> Result<RdpShareStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            let notified = self.share_notify.notified();
            let status = self
                .share_registry
                .lock()
                .ok()
                .and_then(|r| r.share_status(device_id));
            match status {
                Some(RdpShareStatus::Active) => return Ok(RdpShareStatus::Active),
                Some(s @ RdpShareStatus::Rejected { .. }) => return Ok(s),
                None => {
                    return Err(UicError::Rdp(format!(
                        "RDP share device {device_id} is no longer mounted"
                    )))
                }
                Some(RdpShareStatus::Pending) => {}
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(RdpShareStatus::Pending);
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// Dynamically unmounts a redirected local directory from the active RDP session.
    pub async fn share_remove(&self, name: &str) -> Result<RdpShareInfo> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::ShareRemove {
                name: name.to_string(),
                reply: tx,
            })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Reads the current remote desktop text clipboard (`CF_UNICODETEXT` / `CF_TEXT`) over CLIPRDR.
    pub async fn clipboard_get(&self) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::ClipboardGet { reply: tx })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Sets the remote desktop text clipboard over CLIPRDR so `Ctrl+V` pastes it on the remote side.
    pub async fn clipboard_set(&self, text: &str) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::ClipboardSet {
                text: text.to_string(),
                reply: tx,
            })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Lists files currently copied to the remote Windows clipboard (`FileGroupDescriptorW`).
    pub async fn clipboard_files(&self) -> Result<Vec<RdpClipboardFile>> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::ClipboardFiles { reply: tx })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Downloads all files currently copied on the remote Windows clipboard into `out_dir` via CLIPRDR.
    pub async fn clipboard_download(&self, out_dir: &Path) -> Result<RdpClipboardDownloadOutcome> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::ClipboardDownload {
                out_dir: out_dir.to_path_buf(),
                reply: tx,
            })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Stages local file(s)/folder(s) onto the RDP clipboard so `Ctrl+V` on Windows pastes them.
    pub async fn clipboard_stage(&self, paths: &[PathBuf]) -> Result<Vec<RdpClipboardFile>> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(RdpCmd::ClipboardStage {
                paths: paths.to_vec(),
                reply: tx,
            })
            .map_err(|_| self.disconnected_error())?;
        rx.await.map_err(|_| self.disconnected_error())?
    }

    /// Downloads a remote file or directory from a Windows RDP desktop to `local_dest`.
    ///
    /// Mounts a temporary sandboxed `RDPDR` share (`\\tsclient\<share>`), invokes a hidden
    /// PowerShell `Copy-Item -LiteralPath ...` script stored on that share (avoiding Run-dialog
    /// length and quoting limits), waits for completion, unmounts the share, and places the
    /// transferred file(s) at `local_dest`. Falls back to `CLIPRDR` (`Set-Clipboard -LiteralPath`
    /// + `clipboard_download`) if the server rejects or disables `RDPDR` drive redirection.
    pub async fn download(
        &self,
        remote_path: &str,
        local_dest: &Path,
        timeout: Duration,
    ) -> Result<RdpTransferOutcome> {
        let t0 = Instant::now();
        let remote_trimmed = remote_path.trim();
        if remote_trimmed.is_empty() {
            return Err(UicError::Config("remote path cannot be empty".into()));
        }

        // Create an isolated staging directory (prefer next to local_dest so final move is atomic)
        let stage_parent = if local_dest.is_dir() {
            local_dest.to_path_buf()
        } else if let Some(parent) = local_dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
            parent.to_path_buf()
        } else {
            std::env::current_dir()?
        };
        let stage_tmp = tempfile::Builder::new()
            .prefix(".uic-rdp-dl-")
            .tempdir_in(&stage_parent)
            .or_else(|_| tempfile::Builder::new().prefix(".uic-rdp-dl-").tempdir())?;
        let out_stage = stage_tmp.path().join("out");
        std::fs::create_dir_all(&out_stage)?;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() % 100_000)
            .unwrap_or(1);
        let share_name = format!("uicdl{}", nonce);

        let rdpdr_outcome: std::result::Result<RdpShareStatus, String> =
            match self.share_add(stage_tmp.path(), Some(&share_name)).await {
                Ok(share_info) => match self
                    .wait_share_ready(share_info.device_id, Duration::from_secs(5))
                    .await
                {
                    Ok(status) => Ok(status),
                    Err(e) => Err(e.to_string()),
                },
                Err(e) => Err(e.to_string()),
            };

        if matches!(rdpdr_outcome, Ok(RdpShareStatus::Active)) {
            // Brief settle for Windows MUP/tsclient redirector to register the dynamic share
            tokio::time::sleep(Duration::from_millis(350)).await;

            let script = format!(
                "$ErrorActionPreference = 'Stop'\r\n\
                 $share = '\\\\tsclient\\{share_name}'\r\n\
                 try {{\r\n\
                   Copy-Item -LiteralPath {src} -Destination \"$share\\out\" -Recurse -Force\r\n\
                   Set-Content -Path \"$share\\.uic_done\" -Value 'OK' -Encoding ASCII\r\n\
                 }} catch {{\r\n\
                   Set-Content -Path \"$share\\.uic_err\" -Value ($_.Exception.Message) -Encoding UTF8\r\n\
                 }}\r\n",
                src = rdp_transfer::ps_single_quote(remote_trimmed),
            );
            let script_path = stage_tmp.path().join("j.ps1");
            std::fs::write(&script_path, script.as_bytes())?;

            let run_cmd = format!(r"powershell -NoP -W Hidden -EP Bypass -F \\tsclient\{share_name}\j.ps1");
            self.launch_windows_run(&run_cmd).await?;

            let done_file = stage_tmp.path().join(".uic_done");
            let err_file = stage_tmp.path().join(".uic_err");
            let wait_res = wait_for_transfer_sentinel(&done_file, &err_file, timeout).await;
            let _ = self.share_remove(&share_name).await;
            wait_res?;

            let (files, total_bytes, final_dest) =
                finalize_staged_download(&out_stage, local_dest)?;

            return Ok(RdpTransferOutcome {
                method: "rdpdr".to_string(),
                source: remote_trimmed.to_string(),
                destination: final_dest.display().to_string(),
                files,
                total_bytes,
                elapsed_ms: t0.elapsed().as_millis() as u64,
            });
        }

        // RDPDR not active or rejected by server Group Policy: unmount & fall back to CLIPRDR
        let _ = self.share_remove(&share_name).await;

        let ps_cmd = format!(
            "powershell -NoP -STA -W Hidden -C \"Set-Clipboard -Path {}\"",
            rdp_transfer::ps_single_quote(remote_trimmed)
        );
        self.launch_windows_run(&ps_cmd).await?;

        let deadline = Instant::now() + timeout.min(Duration::from_secs(15));
        loop {
            tokio::time::sleep(Duration::from_millis(350)).await;
            if let Ok(files) = self.clipboard_files().await {
                if !files.is_empty() {
                    break;
                }
            }
            if Instant::now() >= deadline {
                return Err(UicError::Rdp(format!(
                    "RDPDR drive redirection was not accepted ({rdpdr_outcome:?}) and CLIPRDR fallback did not receive remote file list for '{remote_trimmed}'"
                )));
            }
        }

        let dl = self.clipboard_download(&out_stage).await?;
        let (files, total_bytes, final_dest) = finalize_staged_download(&out_stage, local_dest)?;
        let _ = dl;
        Ok(RdpTransferOutcome {
            method: "cliprdr".to_string(),
            source: remote_trimmed.to_string(),
            destination: final_dest.display().to_string(),
            files,
            total_bytes,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        })
    }

    /// Uploads a local file or directory to `remote_dir` on a Windows RDP desktop over `RDPDR`.
    pub async fn upload(
        &self,
        local_src: &Path,
        remote_dir: &str,
        timeout: Duration,
    ) -> Result<RdpTransferOutcome> {
        let t0 = Instant::now();
        let canonical = std::fs::canonicalize(local_src).map_err(|e| {
            UicError::Config(format!(
                "local upload path '{}' does not exist or cannot be read: {e}",
                local_src.display()
            ))
        })?;
        let base_name = canonical
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| {
                UicError::Config(format!(
                    "local upload path '{}' has invalid UTF-8 filename",
                    canonical.display()
                ))
            })?
            .to_string();
        let remote_trimmed = remote_dir.trim();
        if remote_trimmed.is_empty() {
            return Err(UicError::Config("remote destination directory cannot be empty".into()));
        }

        // Stage into a clean temp dir (NixRdpdrBackend blocks symlinks, so hardlink or copy)
        let stage_tmp = tempfile::Builder::new().prefix(".uic-rdp-ul-").tempdir()?;
        let in_dir = stage_tmp.path().join("in");
        std::fs::create_dir_all(&in_dir)?;
        let staged_target = in_dir.join(&base_name);
        let (files, total_bytes) = stage_local_for_upload(&canonical, &staged_target)?;

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.subsec_nanos() % 100_000)
            .unwrap_or(2);
        let share_name = format!("uicul{}", nonce);

        let share_info = self.share_add(stage_tmp.path(), Some(&share_name)).await?;
        let rdpdr_status = self
            .wait_share_ready(share_info.device_id, Duration::from_secs(5))
            .await?;

        if rdpdr_status != RdpShareStatus::Active {
            let _ = self.share_remove(&share_name).await;
            return Err(UicError::Rdp(format!(
                "RDPDR drive redirection was not accepted by the remote server ({rdpdr_status:?}); try `uic rdp clipboard stage` + Ctrl+V"
            )));
        }

        tokio::time::sleep(Duration::from_millis(350)).await;

        let script = format!(
            "$ErrorActionPreference = 'Stop'\r\n\
             $share = '\\\\tsclient\\{share_name}'\r\n\
             $dest = {dest}\r\n\
             try {{\r\n\
               if (-not (Test-Path -LiteralPath $dest)) {{ New-Item -ItemType Directory -Path $dest -Force | Out-Null }}\r\n\
               Copy-Item -LiteralPath (Join-Path \"$share\\in\" {name}) -Destination $dest -Recurse -Force\r\n\
               Set-Content -Path \"$share\\.uic_done\" -Value 'OK' -Encoding ASCII\r\n\
             }} catch {{\r\n\
               Set-Content -Path \"$share\\.uic_err\" -Value ($_.Exception.Message) -Encoding UTF8\r\n\
             }}\r\n",
            dest = rdp_transfer::ps_single_quote(remote_trimmed),
            name = rdp_transfer::ps_single_quote(&base_name),
        );
        std::fs::write(stage_tmp.path().join("j.ps1"), script.as_bytes())?;

        let run_cmd =
            format!(r"powershell -NoP -W Hidden -EP Bypass -F \\tsclient\{share_name}\j.ps1");
        self.launch_windows_run(&run_cmd).await?;

        let done_file = stage_tmp.path().join(".uic_done");
        let err_file = stage_tmp.path().join(".uic_err");
        let wait_res = wait_for_transfer_sentinel(&done_file, &err_file, timeout).await;
        let _ = self.share_remove(&share_name).await;
        wait_res?;

        Ok(RdpTransferOutcome {
            method: "rdpdr".to_string(),
            source: canonical.display().to_string(),
            destination: remote_trimmed.to_string(),
            files,
            total_bytes,
            elapsed_ms: t0.elapsed().as_millis() as u64,
        })
    }

    async fn launch_windows_run(&self, command: &str) -> Result<()> {
        self.press_key_chord("Win+R").await?;
        tokio::time::sleep(Duration::from_millis(450)).await;
        self.type_text(command, true, true).await
    }

    /// Sends a graceful shutdown request and closes the RDP session.
    pub async fn disconnect(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(RdpCmd::Disconnect { reply: tx }).is_err() {
            return Ok(());
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), rx).await;
        Ok(())
    }

    /// 2-stage coarse-to-fine visual grid click using Gemini Decisions API (`gemini-decision-1`).
    pub async fn click_target(
        &self,
        decisions: &DecisionsClient,
        target: &str,
        min_confidence: f64,
        button: RdpMouseButton,
        double: bool,
    ) -> Result<RdpClickOutcome> {
        let total_t0 = Instant::now();
        let cap_t0 = Instant::now();
        let frame = self.capture_frame(false).await?;
        let capture_ms = cap_t0.elapsed().as_millis() as u64;

        let fw = frame.width();
        let fh = frame.height();

        let stage1_img = if fw > 1280 {
            let nh = ((fh as f64) * (1280.0 / fw as f64)).round() as u32;
            imageops::resize(&frame, 1280, nh, imageops::FilterType::Triangle)
        } else {
            frame.clone()
        };

        let cols1 = 4usize;
        let rows1 = 3usize;
        let (jpeg1, cells1) = vision::draw_grid_overlay_jpeg(&stage1_img, cols1, rows1, 80)?;

        let mut criteria1 = BTreeMap::new();
        for (idx, (c, r)) in cells1.iter().enumerate() {
            let key = format!("c{}", idx + 1);
            criteria1.insert(
                key,
                format!(
                    "Region [{}] (column {} of {}, row {} of {})",
                    idx + 1,
                    c + 1,
                    cols1,
                    r + 1,
                    rows1
                ),
            );
        }
        criteria1.insert(
            "none".to_string(),
            "Completely absent: the target UI element is not visible anywhere on the screen."
                .to_string(),
        );

        let mut q1 = BTreeMap::new();
        q1.insert(
            "cell".to_string(),
            Question::Choice {
                instructions: format!(
                    "The desktop screenshot is divided into {} large numbered regions [1]..[{}] ({} columns x {} rows). Which numbered region contains: \"{target}\"? Only pick 'none' if it is truly not on the screen.",
                    cols1 * rows1,
                    cols1 * rows1,
                    cols1,
                    rows1
                ),
                criteria: criteria1,
            },
        );

        let d_t0 = Instant::now();
        let resp1 = decisions
            .decide(
                vec![
                    DecisionsClient::text_block(format!(
                        "RDP desktop '{}' ({}x{}). Locate: {target}",
                        self.endpoint, fw, fh
                    )),
                    DecisionsClient::image_block_jpeg(&jpeg1),
                ],
                q1,
            )
            .await?;

        let (choice1, conf1, _) = resp1
            .answers
            .get("cell")
            .and_then(|a| a.as_choice())
            .ok_or_else(|| UicError::DecisionsApi("missing stage-1 'cell' answer".into()))?;

        if choice1 == "none" {
            return Err(UicError::TargetNotFound(target.to_string()));
        }
        if conf1 < min_confidence {
            return Err(UicError::LowConfidence {
                target: target.to_string(),
                confidence: conf1,
                threshold: min_confidence,
            });
        }

        let idx1: usize = choice1
            .strip_prefix('c')
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .saturating_sub(1);
        let (col1, row1) = cells1[idx1.min(cells1.len() - 1)];

        // Stage 2: Zoomed crop around winning cell from full-res frame
        let cell_w = fw as f64 / cols1 as f64;
        let cell_h = fh as f64 / rows1 as f64;
        let pad_x = cell_w * 0.25;
        let pad_y = cell_h * 0.25;
        let crop_x0 = ((col1 as f64 * cell_w) - pad_x).max(0.0).floor() as u32;
        let crop_y0 = ((row1 as f64 * cell_h) - pad_y).max(0.0).floor() as u32;
        let crop_x1 = (((col1 + 1) as f64 * cell_w) + pad_x)
            .min(fw as f64)
            .ceil() as u32;
        let crop_y1 = (((row1 + 1) as f64 * cell_h) + pad_y)
            .min(fh as f64)
            .ceil() as u32;
        let crop_w = (crop_x1 - crop_x0).max(16);
        let crop_h = (crop_y1 - crop_y0).max(16);

        let cropped = imageops::crop_imm(&frame, crop_x0, crop_y0, crop_w, crop_h).to_image();
        let zoom_w = crop_w.max(480);
        let zoom_h = ((crop_h as f64) * (zoom_w as f64 / crop_w as f64)).round() as u32;
        let zoomed = imageops::resize(&cropped, zoom_w, zoom_h, imageops::FilterType::Triangle);

        let cols2 = 5usize;
        let rows2 = 4usize;
        let (jpeg2, cells2) = vision::draw_grid_overlay_jpeg(&zoomed, cols2, rows2, 84)?;

        let mut criteria2 = BTreeMap::new();
        for (idx, (c, r)) in cells2.iter().enumerate() {
            criteria2.insert(
                format!("s{}", idx + 1),
                format!("Sub-cell [{}] (col {}, row {})", idx + 1, c + 1, r + 1),
            );
        }
        let mut q2 = BTreeMap::new();
        q2.insert(
            "subcell".to_string(),
            Question::Choice {
                instructions: format!(
                    "This is a zoomed-in crop around the target, divided into a {}x{} grid [1]..[{}]. Which sub-cell [N] is closest to the clickable center of: \"{target}\"?",
                    cols2,
                    rows2,
                    cols2 * rows2
                ),
                criteria: criteria2,
            },
        );

        let resp2 = decisions
            .decide(
                vec![
                    DecisionsClient::text_block(format!("Zoomed crop for target: {target}")),
                    DecisionsClient::image_block_jpeg(&jpeg2),
                ],
                q2,
            )
            .await?;
        let decision_ms = d_t0.elapsed().as_millis() as u64;

        let (choice2, conf2, _) = resp2
            .answers
            .get("subcell")
            .and_then(|a| a.as_choice())
            .ok_or_else(|| UicError::DecisionsApi("missing stage-2 'subcell' answer".into()))?;

        let idx2: usize = choice2
            .strip_prefix('s')
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1)
            .saturating_sub(1);
        let (col2, row2) = cells2[idx2.min(cells2.len() - 1)];

        let click_x = (crop_x0 as f64 + (col2 as f64 + 0.5) * (crop_w as f64 / cols2 as f64))
            .round()
            .clamp(0.0, (fw.saturating_sub(1)) as f64) as u16;
        let click_y = (crop_y0 as f64 + (row2 as f64 + 0.5) * (crop_h as f64 / rows2 as f64))
            .round()
            .clamp(0.0, (fh.saturating_sub(1)) as f64) as u16;

        self.click_xy(click_x, click_y, button, double).await?;

        Ok(RdpClickOutcome {
            target: target.to_string(),
            x: click_x,
            y: click_y,
            coarse_cell: choice1.to_string(),
            coarse_confidence: conf1,
            fine_cell: choice2.to_string(),
            fine_confidence: conf2,
            capture_ms,
            decision_ms,
            total_ms: total_t0.elapsed().as_millis() as u64,
        })
    }

    pub async fn assert_condition(
        &self,
        decisions: &DecisionsClient,
        condition: &str,
    ) -> Result<RdpAssertOutcome> {
        let total_t0 = Instant::now();
        let cap_t0 = Instant::now();
        let frame = self.capture_frame(false).await?;
        let capture_ms = cap_t0.elapsed().as_millis() as u64;

        let img = if frame.width() > 1280 {
            let nh = ((frame.height() as f64) * (1280.0 / frame.width() as f64)).round() as u32;
            imageops::resize(&frame, 1280, nh, imageops::FilterType::Triangle)
        } else {
            frame
        };
        let jpeg = vision::encode_rgb_jpeg(&img, 78)?;

        let mut q = BTreeMap::new();
        q.insert(
            "assertion".to_string(),
            Question::Noul {
                instructions: format!(
                    "Evaluate whether the following statement is currently TRUE on this desktop screenshot: {condition}"
                ),
            },
        );

        let d_t0 = Instant::now();
        let resp = decisions
            .decide(
                vec![
                    DecisionsClient::text_block(format!("RDP desktop '{}'", self.endpoint)),
                    DecisionsClient::image_block_jpeg(&jpeg),
                ],
                q,
            )
            .await?;
        let decision_ms = d_t0.elapsed().as_millis() as u64;

        let (passed, probability, confidence) = resp
            .answers
            .get("assertion")
            .and_then(|a| a.as_noul())
            .ok_or_else(|| UicError::DecisionsApi("missing 'assertion' noul answer".into()))?;

        Ok(RdpAssertOutcome {
            condition: condition.to_string(),
            passed,
            probability,
            confidence,
            capture_ms,
            decision_ms,
            total_ms: total_t0.elapsed().as_millis() as u64,
        })
    }

    pub async fn choose(
        &self,
        decisions: &DecisionsClient,
        question: &str,
        criteria: BTreeMap<String, String>,
    ) -> Result<RdpChoiceOutcome> {
        let total_t0 = Instant::now();
        let cap_t0 = Instant::now();
        let frame = self.capture_frame(false).await?;
        let capture_ms = cap_t0.elapsed().as_millis() as u64;

        let img = if frame.width() > 1280 {
            let nh = ((frame.height() as f64) * (1280.0 / frame.width() as f64)).round() as u32;
            imageops::resize(&frame, 1280, nh, imageops::FilterType::Triangle)
        } else {
            frame
        };
        let jpeg = vision::encode_rgb_jpeg(&img, 78)?;

        let mut q = BTreeMap::new();
        q.insert(
            "choice".to_string(),
            Question::Choice {
                instructions: question.to_string(),
                criteria,
            },
        );

        let d_t0 = Instant::now();
        let resp = decisions
            .decide(
                vec![
                    DecisionsClient::text_block(format!("RDP desktop '{}'", self.endpoint)),
                    DecisionsClient::image_block_jpeg(&jpeg),
                ],
                q,
            )
            .await?;
        let decision_ms = d_t0.elapsed().as_millis() as u64;

        let (choice, confidence, probs) = resp
            .answers
            .get("choice")
            .and_then(|a| a.as_choice())
            .ok_or_else(|| UicError::DecisionsApi("missing 'choice' answer".into()))?;

        Ok(RdpChoiceOutcome {
            question: question.to_string(),
            choice: choice.to_string(),
            confidence,
            probabilities: probs.clone(),
            capture_ms,
            decision_ms,
            total_ms: total_t0.elapsed().as_millis() as u64,
        })
    }
}

struct ActiveClipDownload {
    out_dir: PathBuf,
    files: Vec<FileDescriptor>,
    clip_data_id: Option<u32>,
    next_index: usize,
    current_fetch: Option<(PathBuf, ChunkedFetch)>,
    completed: Vec<RdpTransferredFile>,
    total_bytes: u64,
    started_at: Instant,
    reply: oneshot::Sender<Result<RdpClipboardDownloadOutcome>>,
}

struct ClipLoopState {
    ready: bool,
    remote_formats: Vec<ClipboardFormat>,
    remote_files: Option<(Vec<FileDescriptor>, Option<u32>)>,
    local_text: Option<String>,
    staged_files: Vec<StagedLocalFile>,
    next_stream_id: u32,
    pending_text_get: Option<(ClipboardFormatId, Instant, oneshot::Sender<Result<String>>)>,
    pending_file_list: Option<(Instant, oneshot::Sender<Result<Vec<RdpClipboardFile>>>)>,
    pending_download_dir: Option<(
        PathBuf,
        Instant,
        oneshot::Sender<Result<RdpClipboardDownloadOutcome>>,
    )>,
    active_download: Option<ActiveClipDownload>,
}

impl ClipLoopState {
    fn new() -> Self {
        Self {
            ready: false,
            remote_formats: Vec::new(),
            remote_files: None,
            local_text: None,
            staged_files: Vec::new(),
            next_stream_id: 1,
            pending_text_get: None,
            pending_file_list: None,
            pending_download_dir: None,
            active_download: None,
        }
    }

    fn alloc_stream_id(&mut self) -> u32 {
        let id = self.next_stream_id;
        self.next_stream_id = self.next_stream_id.wrapping_add(1).max(1);
        id
    }

    fn has_pending_work(&self) -> bool {
        self.pending_text_get.is_some()
            || self.pending_file_list.is_some()
            || self.pending_download_dir.is_some()
            || self.active_download.is_some()
    }

    fn fail_all(&mut self, msg: &str) {
        if let Some((_, _, reply)) = self.pending_text_get.take() {
            let _ = reply.send(Err(UicError::Rdp(msg.to_string())));
        }
        if let Some((_, reply)) = self.pending_file_list.take() {
            let _ = reply.send(Err(UicError::Rdp(msg.to_string())));
        }
        if let Some((_, _, reply)) = self.pending_download_dir.take() {
            let _ = reply.send(Err(UicError::Rdp(msg.to_string())));
        }
        if let Some(dl) = self.active_download.take() {
            let _ = dl.reply.send(Err(UicError::Rdp(msg.to_string())));
        }
    }

    fn expire_timeouts(&mut self) {
        let now = Instant::now();
        if self
            .pending_text_get
            .as_ref()
            .is_some_and(|(_, t, _)| now.duration_since(*t) >= Duration::from_secs(10))
        {
            if let Some((_, _, reply)) = self.pending_text_get.take() {
                let _ = reply.send(Err(UicError::Timeout(
                    "timed out waiting for remote clipboard text".into(),
                )));
            }
        }
        if self
            .pending_file_list
            .as_ref()
            .is_some_and(|(t, _)| now.duration_since(*t) >= Duration::from_secs(10))
        {
            if let Some((_, reply)) = self.pending_file_list.take() {
                let _ = reply.send(Err(UicError::Timeout(
                    "timed out waiting for remote clipboard file list".into(),
                )));
            }
        }
        if self
            .pending_download_dir
            .as_ref()
            .is_some_and(|(_, t, _)| now.duration_since(*t) >= Duration::from_secs(10))
        {
            if let Some((_, _, reply)) = self.pending_download_dir.take() {
                let _ = reply.send(Err(UicError::Timeout(
                    "timed out waiting for remote clipboard file list".into(),
                )));
            }
        }
    }
}

/// Synchronously drains queued `ClipEvent`s and produces encoded wire frames (never borrows `ActiveStage` across `.await`).
fn drain_clip_events(
    clip_rx: &mut mpsc::UnboundedReceiver<ClipEvent>,
    clip_state: &mut ClipLoopState,
    active_stage: &mut ActiveStage,
) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();

    while let Ok(ev) = clip_rx.try_recv() {
        match ev {
            ClipEvent::Ready => {
                clip_state.ready = true;
            }
            ClipEvent::RequestInitialFormatList => {
                let msgs = active_stage
                    .get_svc_processor_mut::<CliprdrClient>()
                    .and_then(|c| c.initiate_copy(&[]).ok());
                if let Some(m) = msgs {
                    if let Ok(frame) = active_stage.process_svc_processor_messages(m) {
                        if !frame.is_empty() {
                            frames.push(frame);
                        }
                    }
                }
            }
            ClipEvent::RemoteFormatsChanged(formats) => {
                clip_state.remote_formats = formats;
                clip_state.remote_files = None;
            }
            ClipEvent::FormatDataRequest(req) => {
                let resp = rdp_transfer::encode_local_text_response(
                    req.format,
                    clip_state.local_text.as_deref(),
                );
                let msgs = active_stage
                    .get_svc_processor_mut::<CliprdrClient>()
                    .and_then(|c| c.submit_format_data(resp).ok());
                if let Some(m) = msgs {
                    if let Ok(frame) = active_stage.process_svc_processor_messages(m) {
                        if !frame.is_empty() {
                            frames.push(frame);
                        }
                    }
                }
            }
            ClipEvent::FormatDataResponse { is_error, data } => {
                if let Some((fmt, _, reply)) = clip_state.pending_text_get.take() {
                    let res = if is_error {
                        Err(UicError::Rdp(
                            "remote clipboard returned error for text request".into(),
                        ))
                    } else {
                        rdp_transfer::decode_clipboard_text(fmt, &data)
                    };
                    let _ = reply.send(res);
                }
            }
            ClipEvent::RemoteFileList {
                files,
                clip_data_id,
            } => {
                clip_state.remote_files = Some((files.clone(), clip_data_id));
                if let Some((_, reply)) = clip_state.pending_file_list.take() {
                    let list = files
                        .iter()
                        .enumerate()
                        .map(|(i, f)| rdp_transfer::descriptor_to_clipboard_file(i, f))
                        .collect();
                    let _ = reply.send(Ok(list));
                }
                if let Some((out_dir, _, reply)) = clip_state.pending_download_dir.take() {
                    start_clip_download(
                        clip_state,
                        active_stage,
                        out_dir,
                        files,
                        clip_data_id,
                        reply,
                        &mut frames,
                    );
                }
            }
            ClipEvent::FileContentsRequest(req) => {
                let resp = rdp_transfer::handle_staged_file_contents_request(
                    &clip_state.staged_files,
                    &req,
                );
                let msgs = active_stage
                    .get_svc_processor_mut::<CliprdrClient>()
                    .and_then(|c| c.submit_file_contents(resp).ok());
                if let Some(m) = msgs {
                    if let Ok(frame) = active_stage.process_svc_processor_messages(m) {
                        if !frame.is_empty() {
                            frames.push(frame);
                        }
                    }
                }
            }
            ClipEvent::FileContentsResponse {
                stream_id,
                is_error,
                data,
            } => {
                let fcr = if is_error {
                    FileContentsResponse::new_error(stream_id)
                } else {
                    FileContentsResponse::new_data_response(stream_id, data)
                };
                advance_clip_download_on_response(clip_state, active_stage, &fcr, &mut frames);
            }
        }
    }

    frames
}

fn start_clip_download(
    clip_state: &mut ClipLoopState,
    active_stage: &mut ActiveStage,
    out_dir: PathBuf,
    files: Vec<FileDescriptor>,
    clip_data_id: Option<u32>,
    reply: oneshot::Sender<Result<RdpClipboardDownloadOutcome>>,
    out_frames: &mut Vec<Vec<u8>>,
) {
    if files.is_empty() {
        let _ = reply.send(Err(UicError::Rdp(
            "remote clipboard contains no files to download".into(),
        )));
        return;
    }
    if let Err(e) = std::fs::create_dir_all(&out_dir) {
        let _ = reply.send(Err(UicError::Io(e)));
        return;
    }

    clip_state.active_download = Some(ActiveClipDownload {
        out_dir,
        files,
        clip_data_id,
        next_index: 0,
        current_fetch: None,
        completed: Vec::new(),
        total_bytes: 0,
        started_at: Instant::now(),
        reply,
    });
    pump_clip_download(clip_state, active_stage, out_frames);
}

fn advance_clip_download_on_response(
    clip_state: &mut ClipLoopState,
    active_stage: &mut ActiveStage,
    resp: &FileContentsResponse<'_>,
    out_frames: &mut Vec<Vec<u8>>,
) {
    let mut finished_file: Option<(PathBuf, Vec<u8>)> = None;
    let mut next_req = None;
    let mut failed = false;

    if let Some(dl) = clip_state.active_download.as_mut() {
        if let Some((dest_path, mut fetch)) = dl.current_fetch.take() {
            if fetch.stream_id() == resp.stream_id() {
                match fetch.on_response(resp) {
                    ChunkedFetchProgress::InProgress => {
                        next_req = fetch.next_request();
                        dl.current_fetch = Some((dest_path, fetch));
                    }
                    ChunkedFetchProgress::Complete => {
                        finished_file = Some((dest_path, fetch.into_data()));
                    }
                    ChunkedFetchProgress::Failed => {
                        failed = true;
                    }
                }
            } else {
                // Stale stream_id response; keep waiting for active stream
                dl.current_fetch = Some((dest_path, fetch));
                return;
            }
        }
    }

    if failed {
        if let Some(dl) = clip_state.active_download.take() {
            let _ = dl.reply.send(Err(UicError::Rdp(
                "remote clipboard file contents transfer failed".into(),
            )));
        }
        return;
    }

    if let Some(req) = next_req {
        let encoded = active_stage
            .get_svc_processor_mut::<CliprdrClient>()
            .and_then(|c| c.request_file_contents(req).ok())
            .and_then(|m| active_stage.process_svc_processor_messages(m).ok());
        if let Some(frame) = encoded {
            if !frame.is_empty() {
                out_frames.push(frame);
            }
        } else if let Some(dl) = clip_state.active_download.take() {
            let _ = dl.reply.send(Err(UicError::Rdp(
                "failed to encode next clipboard file chunk request".into(),
            )));
        }
        return;
    }

    if let Some((dest_path, bytes)) = finished_file {
        if let Some(parent) = dest_path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                if let Some(dl) = clip_state.active_download.take() {
                    let _ = dl.reply.send(Err(UicError::Io(e)));
                }
                return;
            }
        }
        if let Err(e) = std::fs::write(&dest_path, &bytes) {
            if let Some(dl) = clip_state.active_download.take() {
                let _ = dl.reply.send(Err(UicError::Io(e)));
            }
            return;
        }
        if let Some(dl) = clip_state.active_download.as_mut() {
            let len = bytes.len() as u64;
            dl.total_bytes = dl.total_bytes.saturating_add(len);
            dl.completed.push(RdpTransferredFile {
                path: dest_path.display().to_string(),
                bytes: len,
                is_dir: false,
            });
        }
        pump_clip_download(clip_state, active_stage, out_frames);
    }
}

fn pump_clip_download(
    clip_state: &mut ClipLoopState,
    active_stage: &mut ActiveStage,
    out_frames: &mut Vec<Vec<u8>>,
) {
    loop {
        let Some(dl) = clip_state.active_download.as_mut() else {
            return;
        };
        if dl.current_fetch.is_some() {
            return;
        }
        if dl.next_index >= dl.files.len() {
            let dl = clip_state.active_download.take().unwrap();
            let outcome = RdpClipboardDownloadOutcome {
                out_dir: dl.out_dir.display().to_string(),
                files: dl.completed,
                total_bytes: dl.total_bytes,
                elapsed_ms: dl.started_at.elapsed().as_millis() as u64,
            };
            let _ = dl.reply.send(Ok(outcome));
            return;
        }

        let idx = dl.next_index;
        dl.next_index += 1;
        let desc = dl.files[idx].clone();
        let dest = match rdp_transfer::resolve_safe_dest_path(
            &dl.out_dir,
            desc.relative_path.as_deref(),
            &desc.name,
        ) {
            Ok(p) => p,
            Err(e) => {
                let dl = clip_state.active_download.take().unwrap();
                let _ = dl.reply.send(Err(e));
                return;
            }
        };

        let is_dir = desc
            .attributes
            .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY));
        if is_dir {
            if let Err(e) = std::fs::create_dir_all(&dest) {
                let dl = clip_state.active_download.take().unwrap();
                let _ = dl.reply.send(Err(UicError::Io(e)));
                return;
            }
            dl.completed.push(RdpTransferredFile {
                path: dest.display().to_string(),
                bytes: 0,
                is_dir: true,
            });
            continue;
        }

        if desc.file_size == Some(0) {
            if let Some(parent) = dest.parent() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    let dl = clip_state.active_download.take().unwrap();
                    let _ = dl.reply.send(Err(UicError::Io(e)));
                    return;
                }
            }
            if let Err(e) = std::fs::write(&dest, []) {
                let dl = clip_state.active_download.take().unwrap();
                let _ = dl.reply.send(Err(UicError::Io(e)));
                return;
            }
            dl.completed.push(RdpTransferredFile {
                path: dest.display().to_string(),
                bytes: 0,
                is_dir: false,
            });
            continue;
        }

        let clip_data_id = dl.clip_data_id;
        let stream_id = clip_state.alloc_stream_id();
        let file_index = match i32::try_from(idx) {
            Ok(i) => i,
            Err(_) => {
                let dl = clip_state.active_download.take().unwrap();
                let _ = dl
                    .reply
                    .send(Err(UicError::Rdp("too many files in clipboard".into())));
                return;
            }
        };

        let mut fetch = match desc.file_size {
            Some(sz) => ChunkedFetch::new(
                stream_id,
                file_index,
                sz,
                CLIPBOARD_FETCH_CHUNK_SIZE,
                clip_data_id,
                MAX_CLIPBOARD_FILE_BYTES,
            ),
            None => ChunkedFetch::new_with_size_query(
                stream_id,
                file_index,
                CLIPBOARD_FETCH_CHUNK_SIZE,
                clip_data_id,
                MAX_CLIPBOARD_FILE_BYTES,
            ),
        };

        let Some(req) = fetch.next_request() else {
            let dl = clip_state.active_download.take().unwrap();
            let _ = dl.reply.send(Err(UicError::Rdp(format!(
                "file '{}' exceeds max clipboard download size ({} bytes)",
                desc.name, MAX_CLIPBOARD_FILE_BYTES
            ))));
            return;
        };

        let encoded = active_stage
            .get_svc_processor_mut::<CliprdrClient>()
            .and_then(|c| c.request_file_contents(req).ok())
            .and_then(|m| active_stage.process_svc_processor_messages(m).ok());

        match encoded {
            Some(frame) => {
                if !frame.is_empty() {
                    out_frames.push(frame);
                }
                if let Some(dl) = clip_state.active_download.as_mut() {
                    dl.current_fetch = Some((dest, fetch));
                }
                return;
            }
            None => {
                let dl = clip_state.active_download.take().unwrap();
                let _ = dl.reply.send(Err(UicError::Rdp(
                    "failed to send CLIPRDR file contents request".into(),
                )));
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_rdp_loop(
    mut framed: TokioFramed<ironrdp_tls::TlsStream<TcpStream>>,
    mut active_stage: ActiveStage,
    mut image: DecodedImage,
    activation_factory: ironrdp_connector::connection_activation::ConnectionActivationFactory,
    mut input_flags: InputFlags,
    mut refresh_rect_support: bool,
    mut suppress_output_support: bool,
    mut cmd_rx: mpsc::UnboundedReceiver<RdpCmd>,
    mut clip_rx: mpsc::UnboundedReceiver<ClipEvent>,
    share_registry: Arc<Mutex<RdpdrShareRegistry>>,
    shared_width: Arc<AtomicU16>,
    shared_height: Arc<AtomicU16>,
    shared_unicode: Arc<AtomicBool>,
) -> Option<String> {
    let mut input_db = InputDatabase::new();
    let mut clip_state = ClipLoopState::new();
    let mut has_frame = false;
    let mut frame_seq: u64 = 0;
    let mut last_graphics_at = Instant::now();
    let mut pending_captures: Vec<PendingCapture> = Vec::new();
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut clip_timeout_tick = tokio::time::interval(Duration::from_secs(1));
    clip_timeout_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let disconnect_reason: Option<String> = loop {
        // Drain any synchronous CLIPRDR callbacks emitted during active_stage processing
        let clip_frames = drain_clip_events(&mut clip_rx, &mut clip_state, &mut active_stage);
        let mut clip_write_err: Option<String> = None;
        for frame in clip_frames {
            if let Err(e) = framed.write_all(&frame).await {
                clip_write_err = Some(format!("RDP clipboard write failed: {e}"));
                break;
            }
        }
        if let Some(err) = clip_write_err {
            break Some(err);
        }

        // Flush any ready capture requests before awaiting I/O
        if !pending_captures.is_empty() {
            let redraw_frames = flush_pending_captures(
                &mut pending_captures,
                &image,
                has_frame,
                frame_seq,
                last_graphics_at,
                &active_stage,
                refresh_rect_support,
                suppress_output_support,
            );
            for frame in redraw_frames {
                let _ = framed.write_all(&frame).await;
            }
        }

        tokio::select! {
            biased;

            pdu_res = framed.read_pdu() => {
                match pdu_res {
                    Ok((action, payload)) => {
                        let received_at = framed.last_read_at();
                        let outputs = match active_stage.process(&mut image, action, &payload, received_at) {
                            Ok(o) => o,
                            Err(e) => break Some(format!("RDP active stage error: {e}")),
                        };

                        let mut terminate_reason: Option<String> = None;
                        let mut need_reactivate = false;

                        for out in outputs {
                            match out {
                                ActiveStageOutput::ResponseFrame(frame) if !frame.is_empty() => {
                                    if let Err(e) = framed.write_all(&frame).await {
                                        terminate_reason = Some(format!("RDP write failed: {e}"));
                                        break;
                                    }
                                }
                                ActiveStageOutput::GraphicsUpdate(_rect) => {
                                    has_frame = true;
                                    frame_seq = frame_seq.wrapping_add(1);
                                    last_graphics_at = Instant::now();
                                    for cap in &mut pending_captures {
                                        if cap.first_update_at.is_none() && frame_seq > cap.seq_at_request {
                                            cap.first_update_at = Some(last_graphics_at);
                                        }
                                    }
                                }
                                ActiveStageOutput::DeactivateAll => {
                                    need_reactivate = true;
                                }
                                ActiveStageOutput::Terminate(reason) => {
                                    terminate_reason = Some(format!(
                                        "RDP session terminated: {}",
                                        reason.description()
                                    ));
                                    break;
                                }
                                ActiveStageOutput::ServerRedirection(redir) => {
                                    terminate_reason = Some(format!(
                                        "RDP server redirected active session to session {}",
                                        redir.session_id
                                    ));
                                    break;
                                }
                                _ => {}
                            }
                        }

                        if let Some(reason) = terminate_reason {
                            break Some(reason);
                        }

                        if need_reactivate {
                            match handle_reactivation(
                                &mut framed,
                                &activation_factory,
                                &mut active_stage,
                                &mut image,
                            )
                            .await
                            {
                                Ok(react) => {
                                    if react.resized {
                                        has_frame = false;
                                        shared_width.store(image.width(), Ordering::SeqCst);
                                        shared_height.store(image.height(), Ordering::SeqCst);
                                    }
                                    input_flags = react.input_flags;
                                    refresh_rect_support = react.refresh_rect_support;
                                    suppress_output_support = react.suppress_output_support;
                                    shared_unicode.store(
                                        input_flags.contains(InputFlags::UNICODE),
                                        Ordering::SeqCst,
                                    );
                                }
                                Err(e) => {
                                    break Some(format!("RDP reactivation failed: {e}"));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        break Some(format!("RDP connection closed: {e}"));
                    }
                }
            }

            cmd_opt = cmd_rx.recv() => {
                match cmd_opt {
                    Some(RdpCmd::SendOps { ops, reply }) => {
                        let events = input_db.apply(ops);
                        let res = send_input_events(
                            &mut framed,
                            &mut active_stage,
                            &mut image,
                            input_flags,
                            &events,
                        )
                        .await;
                        let is_io_err = res.is_err();
                        let err_msg = res.as_ref().err().map(|e| e.to_string());
                        let _ = reply.send(res);
                        if is_io_err {
                            break err_msg;
                        }
                    }
                    Some(RdpCmd::CaptureFrame { refresh, reply }) => {
                        if refresh {
                            if let Ok(frames) = active_stage.request_full_redraw(
                                image.width(),
                                image.height(),
                                refresh_rect_support,
                                suppress_output_support,
                            ) {
                                for frame in frames {
                                    let _ = framed.write_all(&frame).await;
                                }
                            }
                        }
                        pending_captures.push(PendingCapture {
                            refresh,
                            seq_at_request: frame_seq,
                            requested_at: Instant::now(),
                            first_update_at: None,
                            sent_redraw_nudge: refresh,
                            reply,
                        });
                    }
                    Some(RdpCmd::Resize { width, height, reply }) => {
                        let (adj_w, adj_h) = MonitorLayoutEntry::adjust_display_size(
                            u32::from(width),
                            u32::from(height),
                        );
                        let res = match active_stage.encode_resize(adj_w, adj_h, None, None) {
                            Some(Ok(frame)) => match framed.write_all(&frame).await {
                                Ok(()) => Ok((adj_w as u16, adj_h as u16)),
                                Err(e) => Err(UicError::Rdp(format!("RDP resize write failed: {e}"))),
                            },
                            Some(Err(e)) => Err(UicError::Rdp(format!("RDP resize encode failed: {e}"))),
                            None => Err(UicError::Rdp(
                                "remote RDP server does not support Display Control (MS-RDPEDISP) dynamic resize".into(),
                            )),
                        };
                        let _ = reply.send(res);
                    }
                    Some(RdpCmd::ShareAdd { spec, reply }) => {
                        let encoded_res: Result<(RdpShareInfo, Option<Vec<u8>>)> = (|| {
                            let (device_id, info) = share_registry
                                .lock()
                                .map_err(|_| UicError::Rdp("share registry lock poisoned".into()))?
                                .register_dynamic(spec.clone())?;
                            let announce_res: Result<Option<Vec<u8>>> = (|| {
                                let msgs = {
                                    let rdpdr = active_stage
                                        .get_svc_processor_mut::<Rdpdr>()
                                        .ok_or_else(|| {
                                            UicError::Rdp("RDPDR static virtual channel is not available on this connection".into())
                                        })?;
                                    rdpdr
                                        .add_dynamic_drive(device_id, spec.name.clone())
                                        .map_err(|e| UicError::Rdp(format!("failed to announce RDPDR drive '{}': {e}", spec.name)))?
                                };
                                if msgs.is_empty() {
                                    Ok(None)
                                } else {
                                    active_stage
                                        .process_svc_messages_by_name(&Rdpdr::NAME, msgs)
                                        .map(Some)
                                        .map_err(|e| UicError::Rdp(format!("failed to encode RDPDR announce: {e}")))
                                }
                            })();
                            match announce_res {
                                Ok(frame) => Ok((info, frame)),
                                Err(e) => {
                                    if let Ok(mut reg) = share_registry.lock() {
                                        reg.remove_entry(device_id);
                                    }
                                    Err(e)
                                }
                            }
                        })();

                        match encoded_res {
                            Ok((info, Some(frame))) => match framed.write_all(&frame).await {
                                Ok(()) => {
                                    let _ = reply.send(Ok(info));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(UicError::Rdp(format!("RDPDR announce write failed: {e}"))));
                                }
                            },
                            Ok((info, None)) => {
                                let _ = reply.send(Ok(info));
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                    Some(RdpCmd::ShareRemove { name, reply }) => {
                        let encoded_res: Result<(RdpShareInfo, Option<Vec<u8>>)> = (|| {
                            let (device_id, prev_info) = {
                                let reg = share_registry
                                    .lock()
                                    .map_err(|_| UicError::Rdp("share registry lock poisoned".into()))?;
                                let id = reg.find_by_name(&name).ok_or_else(|| {
                                    UicError::TargetNotFound(format!("RDP share '{name}' is not mounted"))
                                })?;
                                let info = reg
                                    .list_infos()
                                    .into_iter()
                                    .find(|s| s.device_id == id)
                                    .unwrap();
                                (id, info)
                            };
                            let msgs = {
                                let rdpdr = active_stage
                                    .get_svc_processor_mut::<Rdpdr>()
                                    .ok_or_else(|| {
                                        UicError::Rdp("RDPDR static virtual channel is not available".into())
                                    })?;
                                rdpdr
                                    .remove_drive(device_id)
                                    .map_err(|e| UicError::Rdp(format!("failed to remove RDPDR drive '{name}': {e}")))?
                            };
                            let frame = if msgs.is_empty() {
                                None
                            } else {
                                Some(
                                    active_stage
                                        .process_svc_messages_by_name(&Rdpdr::NAME, msgs)
                                        .map_err(|e| UicError::Rdp(format!("failed to encode RDPDR removal: {e}")))?,
                                )
                            };
                            if let Ok(mut reg) = share_registry.lock() {
                                reg.remove_entry(device_id);
                            }
                            Ok((prev_info, frame))
                        })();

                        match encoded_res {
                            Ok((info, Some(frame))) => match framed.write_all(&frame).await {
                                Ok(()) => {
                                    let _ = reply.send(Ok(info));
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(UicError::Rdp(format!("RDPDR remove write failed: {e}"))));
                                }
                            },
                            Ok((info, None)) => {
                                let _ = reply.send(Ok(info));
                            }
                            Err(e) => {
                                let _ = reply.send(Err(e));
                            }
                        }
                    }
                    Some(RdpCmd::ClipboardGet { reply }) => {
                        if !clip_state.ready {
                            let _ = reply.send(Err(UicError::Rdp(
                                "RDP clipboard channel (CLIPRDR) is not ready on this server".into(),
                            )));
                        } else if let Some(fmt) = rdp_transfer::find_text_format_id(&clip_state.remote_formats) {
                            let frame_res = (|| -> Result<Vec<u8>> {
                                let msgs = active_stage
                                    .get_svc_processor_mut::<CliprdrClient>()
                                    .ok_or_else(|| UicError::Rdp("CLIPRDR channel unavailable".into()))?
                                    .initiate_paste(fmt)
                                    .map_err(|e| UicError::Rdp(format!("clipboard paste failed: {e}")))?;
                                active_stage
                                    .process_svc_processor_messages(msgs)
                                    .map_err(|e| UicError::Rdp(format!("clipboard paste encode failed: {e}")))
                            })();
                            match frame_res {
                                Ok(frame) => {
                                    if let Err(e) = framed.write_all(&frame).await {
                                        let _ = reply.send(Err(UicError::Rdp(format!("clipboard write failed: {e}"))));
                                    } else {
                                        clip_state.pending_text_get = Some((fmt, Instant::now(), reply));
                                    }
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        } else {
                            let _ = reply.send(Err(UicError::Rdp(
                                "remote clipboard currently has no text format available".into(),
                            )));
                        }
                    }
                    Some(RdpCmd::ClipboardSet { text, reply }) => {
                        if !clip_state.ready {
                            let _ = reply.send(Err(UicError::Rdp(
                                "RDP clipboard channel (CLIPRDR) is not ready on this server".into(),
                            )));
                        } else {
                            clip_state.local_text = Some(text);
                            clip_state.staged_files.clear();
                            let formats = [
                                ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT),
                                ClipboardFormat::new(ClipboardFormatId::CF_TEXT),
                            ];
                            let frame_res = (|| -> Result<Vec<u8>> {
                                let msgs = active_stage
                                    .get_svc_processor_mut::<CliprdrClient>()
                                    .ok_or_else(|| UicError::Rdp("CLIPRDR channel unavailable".into()))?
                                    .initiate_copy(&formats)
                                    .map_err(|e| UicError::Rdp(format!("clipboard copy failed: {e}")))?;
                                active_stage
                                    .process_svc_processor_messages(msgs)
                                    .map_err(|e| UicError::Rdp(format!("clipboard copy encode failed: {e}")))
                            })();
                            match frame_res {
                                Ok(frame) => {
                                    let res = framed
                                        .write_all(&frame)
                                        .await
                                        .map_err(|e| UicError::Rdp(format!("clipboard write failed: {e}")));
                                    let _ = reply.send(res);
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                    }
                    Some(RdpCmd::ClipboardFiles { reply }) => {
                        if !clip_state.ready {
                            let _ = reply.send(Err(UicError::Rdp(
                                "RDP clipboard channel (CLIPRDR) is not ready on this server".into(),
                            )));
                        } else if let Some((files, _)) = &clip_state.remote_files {
                            let list = files
                                .iter()
                                .enumerate()
                                .map(|(i, f)| rdp_transfer::descriptor_to_clipboard_file(i, f))
                                .collect();
                            let _ = reply.send(Ok(list));
                        } else if let Some(fmt_id) = rdp_transfer::find_file_list_format_id(&clip_state.remote_formats) {
                            let frame_res = (|| -> Result<Vec<u8>> {
                                let msgs = active_stage
                                    .get_svc_processor_mut::<CliprdrClient>()
                                    .ok_or_else(|| UicError::Rdp("CLIPRDR channel unavailable".into()))?
                                    .initiate_paste(fmt_id)
                                    .map_err(|e| UicError::Rdp(format!("clipboard file list request failed: {e}")))?;
                                active_stage
                                    .process_svc_processor_messages(msgs)
                                    .map_err(|e| UicError::Rdp(format!("clipboard file list encode failed: {e}")))
                            })();
                            match frame_res {
                                Ok(frame) => {
                                    if let Err(e) = framed.write_all(&frame).await {
                                        let _ = reply.send(Err(UicError::Rdp(format!("clipboard write failed: {e}"))));
                                    } else {
                                        clip_state.pending_file_list = Some((Instant::now(), reply));
                                    }
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        } else {
                            let _ = reply.send(Ok(Vec::new()));
                        }
                    }
                    Some(RdpCmd::ClipboardDownload { out_dir, reply }) => {
                        if !clip_state.ready {
                            let _ = reply.send(Err(UicError::Rdp(
                                "RDP clipboard channel (CLIPRDR) is not ready on this server".into(),
                            )));
                        } else if let Some((files, clip_data_id)) = clip_state.remote_files.clone() {
                            let mut frames = Vec::new();
                            start_clip_download(
                                &mut clip_state,
                                &mut active_stage,
                                out_dir,
                                files,
                                clip_data_id,
                                reply,
                                &mut frames,
                            );
                            for frame in frames {
                                let _ = framed.write_all(&frame).await;
                            }
                        } else if let Some(fmt_id) = rdp_transfer::find_file_list_format_id(&clip_state.remote_formats) {
                            let frame_res = (|| -> Result<Vec<u8>> {
                                let msgs = active_stage
                                    .get_svc_processor_mut::<CliprdrClient>()
                                    .ok_or_else(|| UicError::Rdp("CLIPRDR channel unavailable".into()))?
                                    .initiate_paste(fmt_id)
                                    .map_err(|e| UicError::Rdp(format!("clipboard file list request failed: {e}")))?;
                                active_stage
                                    .process_svc_processor_messages(msgs)
                                    .map_err(|e| UicError::Rdp(format!("clipboard file list encode failed: {e}")))
                            })();
                            match frame_res {
                                Ok(frame) => {
                                    if let Err(e) = framed.write_all(&frame).await {
                                        let _ = reply.send(Err(UicError::Rdp(format!("clipboard write failed: {e}"))));
                                    } else {
                                        clip_state.pending_download_dir = Some((out_dir, Instant::now(), reply));
                                    }
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        } else {
                            let _ = reply.send(Err(UicError::Rdp(
                                "remote clipboard has no copied files (select files on Windows and press Ctrl+C first, or use `uic rdp download`)".into(),
                            )));
                        }
                    }
                    Some(RdpCmd::ClipboardStage { paths, reply }) => {
                        if !clip_state.ready {
                            let _ = reply.send(Err(UicError::Rdp(
                                "RDP clipboard channel (CLIPRDR) is not ready on this server".into(),
                            )));
                        } else {
                            match rdp_transfer::collect_staged_files(&paths) {
                                Ok(staged) => {
                                    let descs: Vec<FileDescriptor> =
                                        staged.iter().map(|s| s.descriptor.clone()).collect();
                                    let summary: Vec<RdpClipboardFile> = descs
                                        .iter()
                                        .enumerate()
                                        .map(|(i, d)| rdp_transfer::descriptor_to_clipboard_file(i, d))
                                        .collect();
                                    let frame_res = (|| -> Result<Vec<u8>> {
                                        let msgs = active_stage
                                            .get_svc_processor_mut::<CliprdrClient>()
                                            .ok_or_else(|| UicError::Rdp("CLIPRDR channel unavailable".into()))?
                                            .initiate_file_copy(descs)
                                            .map_err(|e| UicError::Rdp(format!("clipboard file stage failed: {e}")))?;
                                        active_stage
                                            .process_svc_processor_messages(msgs)
                                            .map_err(|e| UicError::Rdp(format!("clipboard file stage encode failed: {e}")))
                                    })();
                                    match frame_res {
                                        Ok(frame) => match framed.write_all(&frame).await {
                                            Ok(()) => {
                                                clip_state.local_text = None;
                                                clip_state.staged_files = staged;
                                                let _ = reply.send(Ok(summary));
                                            }
                                            Err(e) => {
                                                let _ = reply.send(Err(UicError::Rdp(format!("clipboard write failed: {e}"))));
                                            }
                                        },
                                        Err(e) => {
                                            let _ = reply.send(Err(e));
                                        }
                                    }
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(e));
                                }
                            }
                        }
                    }
                    Some(RdpCmd::Disconnect { reply }) => {
                        if let Ok(outputs) = active_stage.graceful_shutdown() {
                            for out in outputs {
                                if let ActiveStageOutput::ResponseFrame(frame) = out {
                                    let _ = framed.write_all(&frame).await;
                                }
                            }
                        }
                        let _ = reply.send(Ok(()));
                        break None;
                    }
                    None => {
                        if let Ok(outputs) = active_stage.graceful_shutdown() {
                            for out in outputs {
                                if let ActiveStageOutput::ResponseFrame(frame) = out {
                                    let _ = framed.write_all(&frame).await;
                                }
                            }
                        }
                        break None;
                    }
                }
            }

            _ = tick.tick(), if !pending_captures.is_empty() => {}

            _ = clip_timeout_tick.tick(), if clip_state.ready || clip_state.has_pending_work() => {
                clip_state.expire_timeouts();
                let timeout_frame = active_stage
                    .get_svc_processor_mut::<CliprdrClient>()
                    .and_then(|c| c.drive_timeouts().ok())
                    .and_then(|m| active_stage.process_svc_processor_messages(m).ok());
                if let Some(frame) = timeout_frame {
                    if !frame.is_empty() {
                        let _ = framed.write_all(&frame).await;
                    }
                }
            }
        }
    };

    // Fail any in-flight capture or clipboard waiters if the loop ended
    let err_text = disconnect_reason
        .clone()
        .unwrap_or_else(|| "RDP session closed".to_string());
    for cap in pending_captures {
        let _ = cap.reply.send(Err(UicError::Rdp(err_text.clone())));
    }
    clip_state.fail_all(&err_text);

    disconnect_reason
}

async fn wait_for_transfer_sentinel(
    done_file: &Path,
    err_file: &Path,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        if err_file.exists() {
            // Give Windows a brief beat to flush the error message
            tokio::time::sleep(Duration::from_millis(80)).await;
            let msg = std::fs::read_to_string(err_file)
                .unwrap_or_else(|_| "remote PowerShell copy failed".to_string());
            return Err(UicError::Rdp(format!(
                "remote file transfer error: {}",
                msg.trim()
            )));
        }
        if done_file.exists() {
            tokio::time::sleep(Duration::from_millis(80)).await;
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(UicError::Timeout(format!(
                "timed out waiting for RDP file transfer after {}ms",
                timeout.as_millis()
            )));
        }
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
}

fn finalize_staged_download(
    out_stage: &Path,
    local_dest: &Path,
) -> Result<(Vec<RdpTransferredFile>, u64, PathBuf)> {
    let entries: Vec<PathBuf> = std::fs::read_dir(out_stage)?
        .filter_map(std::result::Result::ok)
        .map(|e| e.path())
        .collect();
    if entries.is_empty() {
        return Err(UicError::Rdp(
            "remote transfer finished but no files appeared in staging directory".into(),
        ));
    }

    let dest_is_dir = local_dest.is_dir()
        || local_dest
            .to_str()
            .is_some_and(|s| s.ends_with('/') || s.ends_with('\\'))
        || entries.len() > 1;

    let mut files = Vec::new();
    let mut total_bytes = 0u64;

    let final_dest = if dest_is_dir {
        std::fs::create_dir_all(local_dest)?;
        for src in &entries {
            let name = src.file_name().ok_or_else(|| {
                UicError::Rdp(format!("staged entry missing filename: {}", src.display()))
            })?;
            let dst = local_dest.join(name);
            move_or_copy_path(src, &dst)?;
            collect_transferred_summary(&dst, &mut files, &mut total_bytes)?;
        }
        if entries.len() == 1 {
            local_dest.join(entries[0].file_name().unwrap())
        } else {
            local_dest.to_path_buf()
        }
    } else {
        if let Some(parent) = local_dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        move_or_copy_path(&entries[0], local_dest)?;
        collect_transferred_summary(local_dest, &mut files, &mut total_bytes)?;
        local_dest.to_path_buf()
    };

    Ok((files, total_bytes, final_dest))
}

fn move_or_copy_path(src: &Path, dst: &Path) -> Result<()> {
    if dst.exists() {
        if dst.is_dir() {
            std::fs::remove_dir_all(dst)?;
        } else {
            std::fs::remove_file(dst)?;
        }
    }
    if std::fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_recursive(src, dst)
}

fn stage_local_for_upload(src: &Path, dst: &Path) -> Result<(Vec<RdpTransferredFile>, u64)> {
    if src.is_file() {
        if std::fs::hard_link(src, dst).is_err() {
            std::fs::copy(src, dst)?;
        }
    } else {
        copy_recursive(src, dst)?;
    }
    let mut files = Vec::new();
    let mut total_bytes = 0u64;
    collect_transferred_summary(dst, &mut files, &mut total_bytes)?;
    Ok((files, total_bytes))
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<()> {
    let meta = std::fs::metadata(src)?;
    if meta.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

fn collect_transferred_summary(
    path: &Path,
    out: &mut Vec<RdpTransferredFile>,
    total_bytes: &mut u64,
) -> Result<()> {
    let meta = std::fs::metadata(path)?;
    if meta.is_dir() {
        out.push(RdpTransferredFile {
            path: path.display().to_string(),
            bytes: 0,
            is_dir: true,
        });
        let mut entries: Vec<_> = std::fs::read_dir(path)?
            .filter_map(std::result::Result::ok)
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            collect_transferred_summary(&entry.path(), out, total_bytes)?;
        }
    } else {
        let len = meta.len();
        *total_bytes = total_bytes.saturating_add(len);
        out.push(RdpTransferredFile {
            path: path.display().to_string(),
            bytes: len,
            is_dir: false,
        });
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn flush_pending_captures(
    pending: &mut Vec<PendingCapture>,
    image: &DecodedImage,
    has_frame: bool,
    frame_seq: u64,
    last_graphics_at: Instant,
    active_stage: &ActiveStage,
    refresh_rect_support: bool,
    suppress_output_support: bool,
) -> Vec<Vec<u8>> {
    let now = Instant::now();
    let mut remaining = Vec::with_capacity(pending.len());
    let mut redraw_frames = Vec::new();

    for mut cap in pending.drain(..) {
        let elapsed = now.duration_since(cap.requested_at);
        let quiet_for = now.duration_since(last_graphics_at);

        let ready = if cap.refresh {
            let got_new = frame_seq > cap.seq_at_request;
            (got_new && quiet_for >= Duration::from_millis(120))
                || elapsed >= Duration::from_millis(1500)
        } else if !has_frame {
            // Proactively nudge server once if initial paint hasn't arrived after 500ms
            if !cap.sent_redraw_nudge && elapsed >= Duration::from_millis(500) {
                cap.sent_redraw_nudge = true;
                if let Ok(frames) = active_stage.request_full_redraw(
                    image.width(),
                    image.height(),
                    refresh_rect_support,
                    suppress_output_support,
                ) {
                    redraw_frames.extend(frames);
                }
            }
            elapsed >= Duration::from_secs(6)
        } else if let Some(first_at) = cap.first_update_at {
            // Fresh updates arrived while waiting: wait for 120ms quiet or 800ms max burst
            quiet_for >= Duration::from_millis(120)
                || now.duration_since(first_at) >= Duration::from_millis(800)
                || elapsed >= Duration::from_secs(3)
        } else if cap.seq_at_request == 0 && frame_seq > 0 {
            // Initial frame just arrived after capture request
            cap.first_update_at = Some(last_graphics_at);
            quiet_for >= Duration::from_millis(120)
        } else {
            // Frame already painted previously: allow a brief 40ms drain for any in-flight tiles
            (elapsed >= Duration::from_millis(40) && quiet_for >= Duration::from_millis(40))
                || elapsed >= Duration::from_millis(250)
        };

        if ready {
            let rgb = decoded_image_to_rgb(image);
            let _ = cap.reply.send(Ok(rgb));
        } else {
            remaining.push(cap);
        }
    }

    *pending = remaining;
    redraw_frames
}

struct ReactivationOutcome {
    resized: bool,
    input_flags: InputFlags,
    refresh_rect_support: bool,
    suppress_output_support: bool,
}

async fn handle_reactivation(
    framed: &mut TokioFramed<ironrdp_tls::TlsStream<TcpStream>>,
    activation_factory: &ironrdp_connector::connection_activation::ConnectionActivationFactory,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
) -> Result<ReactivationOutcome> {
    let mut activation = activation_factory.create();
    let mut buf = WriteBuf::new();

    loop {
        ironrdp_tokio::single_sequence_step(framed, &mut activation, &mut buf)
            .await
            .map_err(|e| UicError::Rdp(format!("reactivation step failed: {e}")))?;

        match activation.connection_activation_state() {
            ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                input_flags,
                static_channel_chunk_size,
                enable_server_pointer,
                pointer_software_rendering,
                refresh_rect_support,
                suppress_output_support,
                window_support_level,
            } => {
                let resized =
                    desktop_size.width != image.width() || desktop_size.height != image.height();
                if resized {
                    *image = DecodedImage::new(
                        PixelFormat::RgbA32,
                        desktop_size.width,
                        desktop_size.height,
                    );
                }
                if !active_stage.reactivate(
                    activation_factory.io_channel_id(),
                    activation_factory.user_channel_id(),
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                ) {
                    return Err(UicError::Rdp(
                        "failed to reactivate RDP active stage (invalid static channel chunk size)"
                            .into(),
                    ));
                }
                active_stage.set_window_support_level(window_support_level);
                return Ok(ReactivationOutcome {
                    resized,
                    input_flags,
                    refresh_rect_support,
                    suppress_output_support,
                });
            }
            ConnectionActivationState::Redirected { redirection } => {
                return Err(UicError::Rdp(format!(
                    "RDP server redirected during reactivation (session {})",
                    redirection.session_id
                )));
            }
            _ => {}
        }
    }
}

async fn send_input_events(
    framed: &mut TokioFramed<ironrdp_tls::TlsStream<TcpStream>>,
    active_stage: &mut ActiveStage,
    image: &mut DecodedImage,
    input_flags: InputFlags,
    events: &[FastPathInputEvent],
) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }

    if input_flags.intersects(InputFlags::FASTPATH_INPUT | InputFlags::FASTPATH_INPUT_2) {
        let outputs = active_stage
            .process_fastpath_input(image, events)
            .map_err(|e| UicError::Rdp(format!("failed to encode fast-path input: {e}")))?;
        for out in outputs {
            if let ActiveStageOutput::ResponseFrame(frame) = out {
                framed
                    .write_all(&frame)
                    .await
                    .map_err(|e| UicError::Rdp(format!("RDP input write failed: {e}")))?;
            }
        }
    } else {
        // Fallback to slow-path ShareDataPdu::Input for servers without fast-path input support
        let slow_events = fastpath_to_slowpath_events(events);
        if !slow_events.is_empty() {
            let mut buf = WriteBuf::new();
            active_stage
                .encode_static(&mut buf, ShareDataPdu::Input(InputEventPdu(slow_events)))
                .map_err(|e| UicError::Rdp(format!("failed to encode slow-path input: {e}")))?;
            framed
                .write_all(buf.filled())
                .await
                .map_err(|e| UicError::Rdp(format!("RDP slow-path input write failed: {e}")))?;
        }
    }
    Ok(())
}

pub fn fastpath_to_slowpath_events(events: &[FastPathInputEvent]) -> Vec<InputEvent> {
    let mut out = Vec::with_capacity(events.len());
    for ev in events {
        match ev {
            FastPathInputEvent::KeyboardEvent(flags, code) => {
                let mut slow_flags = scan_code::KeyboardFlags::empty();
                if flags.contains(FastPathKeyboardFlags::RELEASE) {
                    slow_flags |= scan_code::KeyboardFlags::RELEASE;
                }
                if flags.contains(FastPathKeyboardFlags::EXTENDED) {
                    slow_flags |= scan_code::KeyboardFlags::EXTENDED;
                }
                if flags.contains(FastPathKeyboardFlags::EXTENDED1) {
                    slow_flags |= scan_code::KeyboardFlags::EXTENDED_1;
                }
                out.push(InputEvent::ScanCode(ScanCodePdu {
                    flags: slow_flags,
                    key_code: u16::from(*code),
                }));
            }
            FastPathInputEvent::UnicodeKeyboardEvent(flags, code) => {
                let mut slow_flags = unicode::KeyboardFlags::empty();
                if flags.contains(FastPathKeyboardFlags::RELEASE) {
                    slow_flags |= unicode::KeyboardFlags::RELEASE;
                }
                out.push(InputEvent::Unicode(UnicodePdu {
                    flags: slow_flags,
                    unicode_code: *code,
                }));
            }
            FastPathInputEvent::MouseEvent(m) => out.push(InputEvent::Mouse(*m)),
            FastPathInputEvent::MouseEventEx(m) => out.push(InputEvent::MouseX(*m)),
            FastPathInputEvent::MouseEventRel(m) => out.push(InputEvent::MouseRel(*m)),
            FastPathInputEvent::SyncEvent(flags) => out.push(InputEvent::Sync(SyncPdu {
                flags: sync::SyncToggleFlags::from_bits_retain(u32::from(flags.bits())),
            })),
            FastPathInputEvent::QoeEvent(_) => {}
        }
    }
    out
}

fn decoded_image_to_rgb(img: &DecodedImage) -> RgbImage {
    let w = u32::from(img.width());
    let h = u32::from(img.height());
    let src = img.data();
    let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for px in src.as_chunks::<4>().0 {
        rgb.push(px[0]);
        rgb.push(px[1]);
        rgb.push(px[2]);
    }
    RgbImage::from_raw(w, h, rgb).unwrap_or_else(|| RgbImage::new(w.max(1), h.max(1)))
}

fn current_platform() -> MajorPlatformType {
    #[cfg(windows)]
    {
        MajorPlatformType::WINDOWS
    }
    #[cfg(target_os = "macos")]
    {
        MajorPlatformType::MACINTOSH
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        MajorPlatformType::UNIX
    }
}

/// Parses a single key or chord like `"Enter"`, `"Ctrl+C"`, `"Alt+F4"`, `"Ctrl+Shift+Esc"`, `"Win+R"`
/// into IBM PC XT/AT Set 1 RDP scancodes.
pub fn parse_key_chord(chord: &str) -> Result<Vec<Scancode>> {
    let trimmed = chord.trim();
    if trimmed.is_empty() {
        return Err(UicError::Config("empty RDP key name/chord".into()));
    }
    if trimmed == "+" {
        return Ok(vec![Scancode::from_u8(false, 0x0D)]);
    }

    let mut parts: Vec<&str> = Vec::new();
    let mut rest = trimmed;
    loop {
        if rest == "+" {
            parts.push("+");
            break;
        }
        if let Some((head, tail)) = rest.split_once('+') {
            if !head.is_empty() {
                parts.push(head);
            }
            if tail == "+" {
                parts.push("+");
                break;
            }
            rest = tail;
        } else {
            if !rest.is_empty() {
                parts.push(rest);
            }
            break;
        }
    }

    if parts.is_empty() {
        return Err(UicError::Config(format!("invalid RDP key chord: '{chord}'")));
    }

    let mut out = Vec::with_capacity(parts.len());
    for part in parts {
        let sc = key_name_to_scancode(part.trim())
            .ok_or_else(|| UicError::Config(format!("unsupported RDP key name: '{part}'")))?;
        out.push(sc);
    }
    Ok(out)
}

/// Maps common key names to IBM PC XT/AT Set 1 scancodes (`(extended, code)`).
pub fn key_name_to_scancode(name: &str) -> Option<Scancode> {
    let lower = name.to_ascii_lowercase();
    let (ext, code): (bool, u8) = match lower.as_str() {
        // Control & whitespace
        "esc" | "escape" => (false, 0x01),
        "backspace" | "back" => (false, 0x0E),
        "tab" => (false, 0x0F),
        "enter" | "return" => (false, 0x1C),
        "space" | "spacebar" => (false, 0x39),

        // Modifiers
        "ctrl" | "control" | "lctrl" | "leftctrl" => (false, 0x1D),
        "rctrl" | "rightctrl" => (true, 0x1D),
        "shift" | "lshift" | "leftshift" => (false, 0x2A),
        "rshift" | "rightshift" => (false, 0x36),
        "alt" | "option" | "lalt" | "leftalt" => (false, 0x38),
        "ralt" | "rightalt" | "altgr" => (true, 0x38),
        "win" | "super" | "meta" | "cmd" | "command" | "lwin" | "leftwin" => (true, 0x5B),
        "rwin" | "rightwin" => (true, 0x5C),
        "menu" | "apps" | "contextmenu" => (true, 0x5D),

        // Function keys
        "f1" => (false, 0x3B),
        "f2" => (false, 0x3C),
        "f3" => (false, 0x3D),
        "f4" => (false, 0x3E),
        "f5" => (false, 0x3F),
        "f6" => (false, 0x40),
        "f7" => (false, 0x41),
        "f8" => (false, 0x42),
        "f9" => (false, 0x43),
        "f10" => (false, 0x44),
        "f11" => (false, 0x57),
        "f12" => (false, 0x58),

        // Navigation (extended 0xE0)
        "insert" | "ins" => (true, 0x52),
        "delete" | "del" => (true, 0x53),
        "home" => (true, 0x47),
        "end" => (true, 0x4F),
        "pageup" | "pgup" | "prior" => (true, 0x49),
        "pagedown" | "pgdn" | "next" => (true, 0x51),
        "up" | "arrowup" => (true, 0x48),
        "down" | "arrowdown" => (true, 0x50),
        "left" | "arrowleft" => (true, 0x4B),
        "right" | "arrowright" => (true, 0x4D),

        // Locks & system
        "capslock" | "caps" => (false, 0x3A),
        "numlock" => (false, 0x45),
        "scrolllock" => (false, 0x46),
        "printscreen" | "prtsc" | "sysrq" => (true, 0x37),

        // Named punctuation
        "minus" | "hyphen" | "-" => (false, 0x0C),
        "equal" | "equals" | "plus" | "=" | "+" => (false, 0x0D),
        "lbracket" | "[" => (false, 0x1A),
        "rbracket" | "]" => (false, 0x1B),
        "backslash" | "\\" => (false, 0x2B),
        "semicolon" | ";" => (false, 0x27),
        "apostrophe" | "quote" | "'" => (false, 0x28),
        "grave" | "backtick" | "`" => (false, 0x29),
        "comma" | "," => (false, 0x33),
        "period" | "dot" | "." => (false, 0x34),
        "slash" | "/" => (false, 0x35),

        // Single alphanumeric characters
        other if other.chars().count() == 1 => {
            let ch = other.chars().next()?;
            let (sc, _) = ascii_to_scancode(ch)?;
            return Some(sc);
        }
        _ => return None,
    };
    Some(Scancode::from_u8(ext, code))
}

/// US-QWERTY ASCII-to-(Scancode, needs_shift) table for fallback on servers without Unicode input.
fn ascii_to_scancode(ch: char) -> Option<(Scancode, bool)> {
    let (code, shift): (u8, bool) = match ch {
        'a' => (0x1E, false),
        'b' => (0x30, false),
        'c' => (0x2E, false),
        'd' => (0x20, false),
        'e' => (0x12, false),
        'f' => (0x21, false),
        'g' => (0x22, false),
        'h' => (0x23, false),
        'i' => (0x17, false),
        'j' => (0x24, false),
        'k' => (0x25, false),
        'l' => (0x26, false),
        'm' => (0x32, false),
        'n' => (0x31, false),
        'o' => (0x18, false),
        'p' => (0x19, false),
        'q' => (0x10, false),
        'r' => (0x13, false),
        's' => (0x1F, false),
        't' => (0x14, false),
        'u' => (0x16, false),
        'v' => (0x2F, false),
        'w' => (0x11, false),
        'x' => (0x2D, false),
        'y' => (0x15, false),
        'z' => (0x2C, false),
        'A'..='Z' => {
            let (sc, _) = ascii_to_scancode(ch.to_ascii_lowercase())?;
            return Some((sc, true));
        }
        '1' => (0x02, false),
        '2' => (0x03, false),
        '3' => (0x04, false),
        '4' => (0x05, false),
        '5' => (0x06, false),
        '6' => (0x07, false),
        '7' => (0x08, false),
        '8' => (0x09, false),
        '9' => (0x0A, false),
        '0' => (0x0B, false),
        '!' => (0x02, true),
        '@' => (0x03, true),
        '#' => (0x04, true),
        '$' => (0x05, true),
        '%' => (0x06, true),
        '^' => (0x07, true),
        '&' => (0x08, true),
        '*' => (0x09, true),
        '(' => (0x0A, true),
        ')' => (0x0B, true),
        ' ' => (0x39, false),
        '-' => (0x0C, false),
        '_' => (0x0C, true),
        '=' => (0x0D, false),
        '+' => (0x0D, true),
        '[' => (0x1A, false),
        '{' => (0x1A, true),
        ']' => (0x1B, false),
        '}' => (0x1B, true),
        '\\' => (0x2B, false),
        '|' => (0x2B, true),
        ';' => (0x27, false),
        ':' => (0x27, true),
        '\'' => (0x28, false),
        '"' => (0x28, true),
        '`' => (0x29, false),
        '~' => (0x29, true),
        ',' => (0x33, false),
        '<' => (0x33, true),
        '.' => (0x34, false),
        '>' => (0x34, true),
        '/' => (0x35, false),
        '?' => (0x35, true),
        _ => return None,
    };
    Some((Scancode::from_u8(false, code), shift))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rdp_urls_and_redacts_secrets() {
        let p = parse_rdp_url("rdp://10.0.0.5").unwrap();
        assert_eq!(p.host, "10.0.0.5");
        assert_eq!(p.port, 3389);
        assert_eq!(p.username, None);
        assert_eq!(p.sanitized_endpoint(), "rdp://10.0.0.5:3389");

        let p = parse_rdp_url("rdp://CORP\\alice:s3cr3t@winbox.local:3390").unwrap();
        assert_eq!(p.host, "winbox.local");
        assert_eq!(p.port, 3390);
        assert_eq!(p.domain.as_deref(), Some("CORP"));
        assert_eq!(p.username.as_deref(), Some("alice"));
        assert_eq!(p.password.as_deref(), Some("s3cr3t"));
        assert_eq!(p.sanitized_endpoint(), "rdp://winbox.local:3390");
        assert!(!format!("{p:?}").contains("s3cr3t"));

        let p = parse_rdp_url("rdp://[::1]:3391").unwrap();
        assert_eq!(p.host, "::1");
        assert_eq!(p.port, 3391);
        assert_eq!(p.sanitized_endpoint(), "rdp://[::1]:3391");

        let p = parse_rdp_url("192.168.1.20:4000").unwrap();
        assert_eq!(p.host, "192.168.1.20");
        assert_eq!(p.port, 4000);

        let p = parse_rdp_url("rdp://alice@corp.com@10.0.0.9").unwrap();
        assert_eq!(p.username.as_deref(), Some("alice@corp.com"));
        assert_eq!(p.host, "10.0.0.9");
        assert_eq!(p.port, 3389);

        let (dom, usr) = split_domain_username("CORP/alice");
        assert_eq!(dom.as_deref(), Some("CORP"));
        assert_eq!(usr, "alice");
        let (dom, usr) = split_domain_username("CORP\\alice");
        assert_eq!(dom.as_deref(), Some("CORP"));
        assert_eq!(usr, "alice");
        let (dom, usr) = split_domain_username("alice@corp.com");
        assert_eq!(dom, None);
        assert_eq!(usr, "alice@corp.com");

        let cfg = RdpConfig {
            rdp_url: "rdp://alice:topsecret@10.0.0.9:3389".into(),
            password: Some("topsecret".into()),
            ..Default::default()
        };
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("topsecret"));
        assert!(dbg.contains("<redacted>"));
    }

    #[test]
    fn parses_key_chords_to_xt_scancodes() {
        assert_eq!(
            parse_key_chord("Enter").unwrap(),
            vec![Scancode::from_u8(false, 0x1C)]
        );
        assert_eq!(
            parse_key_chord("Ctrl+Shift+Esc").unwrap(),
            vec![
                Scancode::from_u8(false, 0x1D),
                Scancode::from_u8(false, 0x2A),
                Scancode::from_u8(false, 0x01),
            ]
        );
        assert_eq!(
            parse_key_chord("Alt+F4").unwrap(),
            vec![
                Scancode::from_u8(false, 0x38),
                Scancode::from_u8(false, 0x3E),
            ]
        );
        assert_eq!(
            parse_key_chord("Win+R").unwrap(),
            vec![
                Scancode::from_u8(true, 0x5B),
                Scancode::from_u8(false, 0x13),
            ]
        );
        assert_eq!(
            parse_key_chord("Ctrl++").unwrap(),
            vec![
                Scancode::from_u8(false, 0x1D),
                Scancode::from_u8(false, 0x0D),
            ]
        );
        assert_eq!(
            parse_key_chord("Delete").unwrap(),
            vec![Scancode::from_u8(true, 0x53)]
        );
        assert!(parse_key_chord("NonexistentKey").is_err());
    }

    #[test]
    fn converts_fastpath_to_slowpath_input() {
        let fast = vec![
            FastPathInputEvent::KeyboardEvent(
                FastPathKeyboardFlags::EXTENDED | FastPathKeyboardFlags::RELEASE,
                0x53,
            ),
            FastPathInputEvent::UnicodeKeyboardEvent(FastPathKeyboardFlags::empty(), 'A' as u16),
        ];
        let slow = fastpath_to_slowpath_events(&fast);
        assert_eq!(slow.len(), 2);
        match &slow[0] {
            InputEvent::ScanCode(sc) => {
                assert_eq!(sc.key_code, 0x53);
                assert!(sc.flags.contains(scan_code::KeyboardFlags::EXTENDED));
                assert!(sc.flags.contains(scan_code::KeyboardFlags::RELEASE));
            }
            other => panic!("expected ScanCode, got {other:?}"),
        }
        match &slow[1] {
            InputEvent::Unicode(u) => {
                assert_eq!(u.unicode_code, 'A' as u16);
                assert!(u.flags.is_empty());
            }
            other => panic!("expected Unicode, got {other:?}"),
        }
    }
}
