use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use reqwest::Client;
use serde::Deserialize;
use tempfile::TempDir;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::cdp::CdpClient;
use crate::error::{Result, UicError};

#[derive(Debug, Clone)]
pub struct BrowserConfig {
    /// Attach to an already-running Chrome instance (e.g. `ws://127.0.0.1:9222/devtools/browser/...`,
    /// `http://127.0.0.1:9222`, or path to a `DevToolsActivePort` file).
    pub cdp_url: Option<String>,
    /// Auto-attach to a running Chrome via its `DevToolsActivePort` browser WebSocket
    /// (works cleanly with `chrome://inspect/#remote-debugging`, which returns 404 on `/json/list`).
    pub auto_connect: bool,
    /// Timeout for WebSocket connect / initial Chrome remote-debugging approval prompt.
    pub connect_timeout: Duration,
    /// Launch Chrome in headless mode instead of non-headless.
    pub headless: bool,
    /// When non-headless and DISPLAY/WAYLAND_DISPLAY are unset, auto-spawn Xvfb.
    pub auto_xvfb: bool,
    /// Explicit Google Chrome executable path (auto-detected if None).
    pub chrome_path: Option<PathBuf>,
    /// Load the user's default Google Chrome profile (preserves saved passwords, cookies, and sessions).
    pub use_default_profile: bool,
    /// Profile subdirectory inside user-data-dir (e.g. `"Default"`, `"Profile 1"`).
    pub profile_directory: Option<String>,
    /// Persistent user data directory (uses a fresh temporary profile if None and `use_default_profile` is false).
    pub user_data_dir: Option<PathBuf>,
    /// Initial viewport width and height (applied only when uic launches Chrome).
    pub viewport: (u32, u32),
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            cdp_url: None,
            auto_connect: false,
            connect_timeout: Duration::from_secs(60),
            headless: false,
            auto_xvfb: true,
            chrome_path: None,
            use_default_profile: false,
            profile_directory: None,
            user_data_dir: None,
            viewport: (1280, 900),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevToolsActivePort {
    pub port: u16,
    pub ws_path: Option<String>,
}

impl DevToolsActivePort {
    pub fn browser_ws_url(&self) -> Option<String> {
        self.ws_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| {
                let slash = if p.starts_with('/') { "" } else { "/" };
                format!("ws://127.0.0.1:{}{}{}", self.port, slash, p)
            })
    }

    pub fn http_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
}

pub struct BrowserHandle {
    pub cdp: CdpClient,
    pub cdp_http_url: String,
    pub ws_url: String,
    chrome_child: Option<Child>,
    xvfb_child: Option<Child>,
    _temp_profile: Option<TempDir>,
}

impl BrowserHandle {
    pub fn owns_browser(&self) -> bool {
        self.chrome_child.is_some()
    }
}

impl Drop for BrowserHandle {
    fn drop(&mut self) {
        if let Some(mut child) = self.chrome_child.take() {
            let _ = child.start_kill();
        }
        if let Some(mut child) = self.xvfb_child.take() {
            let _ = child.start_kill();
        }
    }
}

#[derive(Debug, Deserialize)]
struct TargetInfo {
    #[serde(rename = "type")]
    target_type: String,
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: Option<String>,
    url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct VersionInfo {
    #[serde(rename = "webSocketDebuggerUrl")]
    ws_url: Option<String>,
}

impl BrowserHandle {
    pub async fn connect_or_launch(cfg: BrowserConfig) -> Result<Self> {
        Self::connect_or_launch_with_status(cfg, None).await
    }

    pub async fn connect_or_launch_with_status(
        cfg: BrowserConfig,
        status_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<Self> {
        // 1. Explicit CDP endpoint (ws://, http://, or DevToolsActivePort path)
        if let Some(cdp_url) = cfg.cdp_url {
            let ws_url = resolve_cdp_ws_url(&cdp_url, cfg.user_data_dir.as_deref()).await?;
            let cdp =
                CdpClient::connect_with_timeout(&ws_url, cfg.connect_timeout, status_tx).await?;
            return Ok(Self {
                cdp,
                cdp_http_url: cdp_url,
                ws_url,
                chrome_child: None,
                xvfb_child: None,
                _temp_profile: None,
            });
        }

        // 2. Auto-connect to an already-running Chrome via DevToolsActivePort (works with
        //    chrome://inspect/#remote-debugging without touching /json/list)
        if cfg.auto_connect {
            return connect_via_devtools_active_port(
                cfg.user_data_dir.as_deref(),
                cfg.connect_timeout,
                status_tx,
            )
            .await;
        }

        // 3. Launch or attach to default/custom/temp Chrome profile
        let chrome_bin = find_chrome_binary(cfg.chrome_path.as_deref())?;
        let (profile_dir, temp_profile) = match (cfg.user_data_dir, cfg.use_default_profile) {
            (Some(dir), _) => (dir, None),
            (None, true) => {
                let default_dir = default_chrome_user_data_dir()?;
                // If Chrome is already running with remote debugging enabled on this profile
                // (via chrome://inspect/#remote-debugging or --remote-debugging-port), attach directly.
                if let Some(dp) = read_devtools_active_port(&default_dir).await {
                    let ws_url = match dp.browser_ws_url() {
                        Some(ws) => Ok(ws),
                        None => resolve_cdp_ws_url(&dp.http_url(), Some(&default_dir)).await,
                    };
                    if let Ok(ws) = ws_url {
                        match CdpClient::connect_with_timeout(
                            &ws,
                            cfg.connect_timeout,
                            status_tx.clone(),
                        )
                        .await
                        {
                            Ok(cdp) => {
                                return Ok(Self {
                                    cdp,
                                    cdp_http_url: dp.http_url(),
                                    ws_url: ws,
                                    chrome_child: None,
                                    xvfb_child: None,
                                    _temp_profile: None,
                                });
                            }
                            Err(err @ UicError::Timeout(_)) => return Err(err),
                            Err(_) => {
                                // Likely a stale DevToolsActivePort file; fall through to SingletonLock check.
                            }
                        }
                    }
                }
                if default_dir.join("SingletonLock").exists() {
                    return Err(UicError::Browser(format!(
                        "default Chrome profile ({}) is currently locked by a running Chrome instance without an active remote debugging socket; enable remote debugging at chrome://inspect/#remote-debugging and run `uic session start --auto-connect`, or close Chrome, or restart Chrome with --remote-debugging-port=9222",
                        default_dir.display()
                    )));
                }
                (default_dir, None)
            }
            (None, false) => {
                let tmp = TempDir::new()?;
                let p = tmp.path().to_path_buf();
                (p, Some(tmp))
            }
        };

        let mut xvfb_child: Option<Child> = None;
        let mut display_override: Option<String> = None;

        if !cfg.headless && !has_active_display() {
            if cfg.auto_xvfb {
                let (display, child) = spawn_xvfb(cfg.viewport.0, cfg.viewport.1).await?;
                display_override = Some(display);
                xvfb_child = Some(child);
            } else {
                return Err(UicError::Browser(
                    "no DISPLAY/WAYLAND_DISPLAY set for non-headless Chrome (enable --auto-xvfb or pass --headless)".into(),
                ));
            }
        }

        let mut cmd = Command::new(&chrome_bin);
        cmd.arg("--remote-debugging-port=0")
            .arg(format!("--user-data-dir={}", profile_dir.display()))
            .arg("--no-first-run")
            .arg("--no-default-browser-check")
            .arg("--disable-background-timer-throttling")
            .arg("--disable-renderer-backgrounding")
            .arg("--disable-ipc-flooding-protection")
            .arg("--disable-popup-blocking")
            .arg("--disable-gpu-sandbox")
            .arg("--no-sandbox")
            .arg(format!("--window-size={},{}", cfg.viewport.0, cfg.viewport.1))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        // Fresh temporary profiles should never stall waiting on Linux D-Bus Secret Service / macOS Keychain.
        if temp_profile.is_some() {
            cmd.arg("--password-store=basic")
                .arg("--use-mock-keychain");
        }

        if let Some(prof) = &cfg.profile_directory {
            cmd.arg(format!("--profile-directory={prof}"));
        } else if cfg.use_default_profile {
            cmd.arg("--profile-directory=Default");
        }
        cmd.arg("about:blank");

        if cfg.headless {
            cmd.arg("--headless=new");
        }
        if let Some(disp) = &display_override {
            cmd.env("DISPLAY", disp);
        }

        let mut chrome_child = cmd.spawn().map_err(|e| {
            UicError::Browser(format!(
                "failed to launch Chrome ({}): {e}",
                chrome_bin.display()
            ))
        })?;

        let dp = wait_for_devtools_active_port(
            &profile_dir,
            &mut chrome_child,
            Duration::from_secs(12),
        )
        .await?;
        let cdp_http_url = dp.http_url();
        let ws_url = match dp.browser_ws_url() {
            Some(ws) => ws,
            None => resolve_cdp_ws_url(&cdp_http_url, Some(&profile_dir)).await?,
        };
        let cdp = CdpClient::connect_with_timeout(&ws_url, Duration::from_secs(15), None).await?;
        let _ = cdp.set_viewport(cfg.viewport.0, cfg.viewport.1).await;

        Ok(Self {
            cdp,
            cdp_http_url,
            ws_url,
            chrome_child: Some(chrome_child),
            xvfb_child,
            _temp_profile: temp_profile,
        })
    }
}

async fn connect_via_devtools_active_port(
    explicit_user_data_dir: Option<&Path>,
    connect_timeout: Duration,
    status_tx: Option<mpsc::UnboundedSender<String>>,
) -> Result<BrowserHandle> {
    let dirs: Vec<PathBuf> = match explicit_user_data_dir {
        Some(dir) => vec![dir.to_path_buf()],
        None => candidate_chrome_user_data_dirs(),
    };

    let mut found_any = false;
    let mut last_err: Option<UicError> = None;

    for dir in &dirs {
        let Some(dp) = read_devtools_active_port(dir).await else {
            continue;
        };
        found_any = true;
        let ws_url = match dp.browser_ws_url() {
            Some(ws) => ws,
            None => match resolve_cdp_ws_url(&dp.http_url(), Some(dir)).await {
                Ok(ws) => ws,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            },
        };

        match CdpClient::connect_with_timeout(&ws_url, connect_timeout, status_tx.clone()).await {
            Ok(cdp) => {
                return Ok(BrowserHandle {
                    cdp,
                    cdp_http_url: dp.http_url(),
                    ws_url,
                    chrome_child: None,
                    xvfb_child: None,
                    _temp_profile: None,
                });
            }
            Err(err @ UicError::Timeout(_)) => return Err(err),
            Err(e) => {
                last_err = Some(e);
            }
        }
    }

    if !found_any {
        let searched = dirs
            .iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(UicError::Browser(format!(
            "no DevToolsActivePort file found (searched: {searched}). Open chrome://inspect/#remote-debugging in Chrome and enable remote debugging, or pass --user-data-dir <profile-dir> or --cdp-url <ws-or-http-url>"
        )));
    }

    Err(last_err.unwrap_or_else(|| {
        UicError::Browser(
            "found DevToolsActivePort, but could not connect to Chrome (the file may be stale or Chrome denied the connection)".into(),
        )
    }))
}

fn has_active_display() -> bool {
    let x11 = std::env::var("DISPLAY")
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    let wayland = std::env::var("WAYLAND_DISPLAY")
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    x11 || wayland
}

fn find_chrome_binary(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(p) = explicit {
        if p.exists() {
            return Ok(p.to_path_buf());
        }
        return Err(UicError::Browser(format!(
            "specified Chrome binary does not exist: {}",
            p.display()
        )));
    }
    if let Ok(env_path) = std::env::var("UIC_CHROME_PATH") {
        let p = PathBuf::from(env_path);
        if p.exists() {
            return Ok(p);
        }
    }
    let candidates = [
        "/usr/bin/google-chrome",
        "/usr/bin/google-chrome-stable",
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
    ];
    for c in candidates {
        let p = Path::new(c);
        if p.exists() {
            return Ok(p.to_path_buf());
        }
    }
    Err(UicError::Browser(
        "could not find Google Chrome binary; pass --chrome-path or set UIC_CHROME_PATH".into(),
    ))
}

/// Resolves the OS-standard Google Chrome user data directory (preserving saved passwords,
/// cookies, autofill, and active sessions via the system keyring).
pub fn default_chrome_user_data_dir() -> Result<PathBuf> {
    if cfg!(target_os = "macos") {
        let home = std::env::var("HOME")
            .map_err(|_| UicError::Browser("HOME environment variable not set".into()))?;
        Ok(PathBuf::from(home).join("Library/Application Support/Google/Chrome"))
    } else if cfg!(target_os = "windows") {
        let local = std::env::var("LOCALAPPDATA")
            .map_err(|_| UicError::Browser("LOCALAPPDATA environment variable not set".into()))?;
        Ok(PathBuf::from(local).join("Google\\Chrome\\User Data"))
    } else {
        let base = std::env::var("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map_err(|_| UicError::Browser("HOME/XDG_CONFIG_HOME not set".into()))?;
        Ok(base.join("google-chrome"))
    }
}

/// Returns candidate Chrome/Chromium user data directories in priority order.
pub fn candidate_chrome_user_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(def) = default_chrome_user_data_dir() {
        dirs.push(def);
    }
    if cfg!(target_os = "macos") {
        if let Ok(home) = std::env::var("HOME") {
            let base = PathBuf::from(home).join("Library/Application Support");
            for rel in [
                "Google/Chrome Beta",
                "Google/Chrome Canary",
                "Google/Chrome Dev",
                "Chromium",
            ] {
                let p = base.join(rel);
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
    } else if cfg!(target_os = "windows") {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let base = PathBuf::from(local);
            for rel in [
                "Google\\Chrome Beta\\User Data",
                "Google\\Chrome SxS\\User Data",
                "Chromium\\User Data",
            ] {
                let p = base.join(rel);
                if !dirs.contains(&p) {
                    dirs.push(p);
                }
            }
        }
    } else if let Ok(base) = std::env::var("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|_| std::env::var("HOME").map(|h| PathBuf::from(h).join(".config")))
    {
        for name in [
            "google-chrome-beta",
            "google-chrome-unstable",
            "chromium",
        ] {
            let p = base.join(name);
            if !dirs.contains(&p) {
                dirs.push(p);
            }
        }
    }
    dirs
}

/// Reads Chrome's `DevToolsActivePort` file (either given directly or inside a profile directory),
/// extracting both the TCP port (line 1) and browser WebSocket path (line 2, e.g. `/devtools/browser/<guid>`).
pub async fn read_devtools_active_port(path_or_dir: &Path) -> Option<DevToolsActivePort> {
    let path = if path_or_dir.is_file()
        || path_or_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n == "DevToolsActivePort")
            .unwrap_or(false)
    {
        path_or_dir.to_path_buf()
    } else {
        path_or_dir.join("DevToolsActivePort")
    };
    let contents = tokio::fs::read_to_string(&path).await.ok()?;
    parse_devtools_active_port(&contents)
}

pub fn parse_devtools_active_port(contents: &str) -> Option<DevToolsActivePort> {
    let mut lines = contents.lines().map(str::trim).filter(|l| !l.is_empty());
    let port = lines.next()?.parse::<u16>().ok()?;
    let ws_path = lines.next().map(ToString::to_string);
    Some(DevToolsActivePort { port, ws_path })
}

static NEXT_XVFB_DISPLAY: AtomicU32 = AtomicU32::new(110);

async fn spawn_xvfb(width: u32, height: u32) -> Result<(String, Child)> {
    let screen = format!("{}x{}x24", width.max(1280), height.max(900));

    for _ in 0..80 {
        let n = NEXT_XVFB_DISPLAY.fetch_add(1, Ordering::Relaxed);
        let lock = format!("/tmp/.X{n}-lock");
        let sock = format!("/tmp/.X11-unix/X{n}");
        if Path::new(&lock).exists() || Path::new(&sock).exists() {
            continue;
        }
        let disp = format!(":{n}");
        let mut child = Command::new("Xvfb")
            .arg(&disp)
            .arg("-screen")
            .arg("0")
            .arg(&screen)
            .arg("-nolisten")
            .arg("tcp")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| UicError::Browser(format!("failed to spawn Xvfb: {e}")))?;

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if let Ok(Some(_)) = child.try_wait() {
                break; // Display collided with another process; try next display number
            }
            if Path::new(&sock).exists() {
                return Ok((disp, child));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = child.start_kill();
    }

    Err(UicError::Browser(
        "could not allocate a free Xvfb display".into(),
    ))
}

async fn wait_for_devtools_active_port(
    profile_dir: &Path,
    child: &mut Child,
    timeout: Duration,
) -> Result<DevToolsActivePort> {
    let port_file = profile_dir.join("DevToolsActivePort");
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(UicError::Browser(format!(
                "Chrome exited prematurely with status {status}"
            )));
        }
        if let Ok(contents) = tokio::fs::read_to_string(&port_file).await {
            if let Some(dp) = parse_devtools_active_port(&contents) {
                return Ok(dp);
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    Err(UicError::Timeout(
        "timed out waiting for Chrome DevToolsActivePort".into(),
    ))
}

/// Resolves a CDP endpoint specification into a WebSocket URL.
/// Prefers browser-level WebSockets (`/devtools/browser/...`) so multi-tab control and
/// `chrome://inspect/#remote-debugging` work over a single persistent WebSocket.
pub async fn resolve_cdp_ws_url(
    cdp_url: &str,
    user_data_dir: Option<&Path>,
) -> Result<String> {
    if cdp_url.starts_with("ws://") || cdp_url.starts_with("wss://") {
        return Ok(cdp_url.to_string());
    }

    // Allow passing a file:// URL or local filesystem path to DevToolsActivePort (or profile dir)
    let maybe_path = cdp_url.strip_prefix("file://").unwrap_or(cdp_url);
    if !cdp_url.starts_with("http://") && !cdp_url.starts_with("https://") {
        let p = Path::new(maybe_path);
        if p.exists() {
            if let Some(dp) = read_devtools_active_port(p).await {
                if let Some(ws) = dp.browser_ws_url() {
                    return Ok(ws);
                }
                return Box::pin(resolve_cdp_ws_url(&dp.http_url(), Some(p))).await;
            }
            return Err(UicError::Browser(format!(
                "could not parse DevToolsActivePort at {}",
                p.display()
            )));
        }
    }

    let base = cdp_url.trim_end_matches('/');
    let http = Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| UicError::Browser(e.to_string()))?;

    let version_url = format!("{base}/json/version");
    let list_url = format!("{base}/json/list");
    let deadline = Instant::now() + Duration::from_secs(8);

    loop {
        let mut saw_404 = false;

        // 1. Prefer /json/version -> browser-level WebSocket URL (supports tabs & single-WS session)
        if let Ok(resp) = http.get(&version_url).send().await {
            if resp.status().is_success() {
                if let Ok(ver) = resp.json::<VersionInfo>().await {
                    if let Some(ws) = ver.ws_url {
                        if !ws.is_empty() {
                            return Ok(ws);
                        }
                    }
                }
            } else if resp.status().as_u16() == 404 {
                saw_404 = true;
            }
        }

        // 2. Fallback to /json/list (e.g. minimal proxies/mocks that only implement /json/list)
        if let Ok(resp) = http.get(&list_url).send().await {
            if resp.status().is_success() {
                if let Ok(targets) = resp.json::<Vec<TargetInfo>>().await {
                    if let Some(t) = targets.iter().find(|t| {
                        t.target_type == "page"
                            && t.ws_url.is_some()
                            && !t
                                .url
                                .as_deref()
                                .unwrap_or("")
                                .starts_with("devtools://")
                    }) {
                        return Ok(t.ws_url.clone().unwrap());
                    }
                }
            } else if resp.status().as_u16() == 404 {
                saw_404 = true;
            }
        }

        // 3. On HTTP 404 (chrome://inspect/#remote-debugging disables /json/version and /json/list),
        //    check DevToolsActivePort for a matching localhost port so we can connect directly to
        //    the browser WebSocket without failing!
        if saw_404 {
            if let Some(port) = extract_localhost_port(base) {
                let mut dirs = Vec::new();
                if let Some(ud) = user_data_dir {
                    dirs.push(ud.to_path_buf());
                }
                for d in candidate_chrome_user_data_dirs() {
                    if !dirs.contains(&d) {
                        dirs.push(d);
                    }
                }
                for dir in dirs {
                    if let Some(dp) = read_devtools_active_port(&dir).await {
                        if dp.port == port {
                            if let Some(ws) = dp.browser_ws_url() {
                                return Ok(ws);
                            }
                        }
                    }
                }
            }
            return Err(UicError::Browser(format!(
                "Chrome endpoint {base} returned HTTP 404 on /json/version and /json/list (expected when using chrome://inspect/#remote-debugging). Use `uic session start --auto-connect`, pass `--user-data-dir <chrome-profile-dir>`, or pass the `ws://127.0.0.1:<port>/devtools/browser/<id>` URL from DevToolsActivePort."
            )));
        }

        if Instant::now() >= deadline {
            return Err(UicError::Browser(format!(
                "no attachable Chrome DevTools target found at {base} (tried /json/version and /json/list)"
            )));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn extract_localhost_port(http_base: &str) -> Option<u16> {
    let rest = http_base
        .strip_prefix("http://")
        .or_else(|| http_base.strip_prefix("https://"))?;
    let host_port = rest.split('/').next()?;
    let (host, port_str) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let (h, rem) = after_bracket.split_once(']')?;
        let p = rem.strip_prefix(':')?;
        (h, p)
    } else {
        host_port.rsplit_once(':')?
    };
    let is_local = host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "::1";
    if !is_local {
        return None;
    }
    port_str.parse::<u16>().ok()
}
