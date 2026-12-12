use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::time::Duration;

use clap::parser::ValueSource;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use tokio::io::{AsyncBufReadExt, BufReader};

use uic::dom::PageSnapshot;
use uic::session::{
    self, ServeTarget, SessionBackend, SessionEnvelope, SessionMetadata, SessionRequest,
    SessionResponse, SessionStatus, DEFAULT_BROWSER_SESSION, DEFAULT_RDP_SESSION,
    DEFAULT_VNC_SESSION,
};
use uic::{
    olo::{self, OloClient},
    rdp::{self, RdpClient, RdpConfig, RdpMouseButton, RdpSecurity},
    rdp_transfer, vnc, BrowserConfig, BrowserHandle, DecisionsClient, PageTarget, Recipe,
    TaskConfig, UicError, VncClient,
};

#[derive(Debug, Parser)]
#[command(
    name = "uic",
    version,
    about = "Fast, session-based, UI-change-resilient browser, VNC, RDP & Olo control CLI powered by Chrome CDP + Gemini Decisions API"
)]
struct Cli {
    /// Target a named persistent session (default: auto-use running "default" / "vnc" / "rdp" session if active)
    #[arg(long, env = "UIC_SESSION", global = true)]
    session: Option<String>,

    /// Bypass any running persistent session and run one-shot
    #[arg(long, global = true)]
    no_session: bool,

    /// Auto-attach to an already-running Chrome via DevToolsActivePort browser WebSocket
    /// (works cleanly with chrome://inspect/#remote-debugging, which returns 404 on /json/list)
    #[arg(long, global = true)]
    auto_connect: bool,

    /// Attach to an existing Chrome DevTools endpoint (ws://.../devtools/browser/...,
    /// http://127.0.0.1:9222, or path to DevToolsActivePort)
    #[arg(long, env = "UIC_CDP_URL", global = true)]
    cdp_url: Option<String>,

    /// Timeout in milliseconds waiting for CDP connect / Chrome remote-debugging approval prompt
    #[arg(long, default_value_t = 60000, global = true)]
    connect_timeout_ms: u64,

    /// Run Chrome in headless mode (default: non-headless, with automatic Xvfb if no display)
    #[arg(long, global = true)]
    headless: bool,

    /// Disable automatic Xvfb fallback when no DISPLAY/WAYLAND_DISPLAY is set
    #[arg(long, global = true)]
    no_auto_xvfb: bool,

    /// Path to Google Chrome binary
    #[arg(long, env = "UIC_CHROME_PATH", global = true)]
    chrome_path: Option<PathBuf>,

    /// Load the user's default Google Chrome profile (saved passwords, cookies, and sessions)
    #[arg(long, global = true)]
    use_default_profile: bool,

    /// Chrome profile directory name (e.g. "Default", "Profile 1")
    #[arg(long, global = true)]
    profile_directory: Option<String>,

    /// Persistent Chrome user-data-dir (default: fresh temporary profile)
    #[arg(long, global = true)]
    user_data_dir: Option<PathBuf>,

    /// Navigate to this URL before executing the command
    #[arg(id = "navigate_url", long = "url", value_name = "URL", global = true)]
    url: Option<String>,

    /// Minimum calibrated confidence required before acting (0.0 - 1.0)
    #[arg(long, default_value_t = 0.55, global = true)]
    min_confidence: f64,

    /// Output structured JSON
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Manage persistent browser, VNC, and RDP sessions (keeps one WebSocket / connection alive across CLI calls)
    Session {
        #[command(subcommand)]
        action: SessionCommands,
    },

    /// Interactive or piped single-session command loop (reuses a running session or runs in-process)
    Shell {
        /// Read JSON-lines SessionRequest objects from stdin and write SessionResponse JSON lines to stdout
        #[arg(long)]
        jsonl: bool,

        /// Run directly in-process instead of attaching to an existing background session daemon
        #[arg(long)]
        direct: bool,

        /// Start a direct VNC shell instead of Chrome
        #[arg(long)]
        vnc: bool,

        /// VNC endpoint URL (used with --vnc)
        #[arg(long, env = "UIC_VNC_URL", default_value = vnc::DEFAULT_VNC_URL)]
        vnc_url: String,

        /// Optional host query parameter for WebSocket VNC proxies (used with --vnc)
        #[arg(long, env = "UIC_VNC_HOST")]
        host: Option<String>,

        /// Start a direct RDP shell instead of Chrome
        #[arg(long, conflicts_with = "vnc")]
        rdp: bool,

        #[command(flatten)]
        rdp_args: RdpConnectArgs,
    },

    /// Navigate to a URL
    Open { url: String },

    /// Click an actionable UI element matching the description
    Click { target: String },

    /// Focus an input matching the description and type text
    Type {
        target: String,
        /// Text to type (omit if using --text-stdin to avoid exposing secrets in argv)
        text: Option<String>,
        /// Read text to type from stdin (trimmed of trailing newline; safe for passwords/tokens)
        #[arg(long)]
        text_stdin: bool,
        /// Do not clear existing input text before typing
        #[arg(long)]
        no_clear: bool,
        /// Press Enter after typing
        #[arg(long)]
        submit: bool,
    },

    /// Select an option from a native or custom dropdown
    Select { target: String, option: String },

    /// Scroll the page vertically (positive = down, negative = up)
    Scroll {
        #[arg(default_value_t = 600.0)]
        delta_y: f64,
    },

    /// Send a single key press to the active page (Enter, Escape, Tab, Backspace, Space, Up, Down, Left, Right)
    Key { key: String },

    /// Assert a visual/DOM condition using a calibrated Decisions API noul check
    Assert { condition: String },

    /// Poll until a condition becomes true
    WaitFor {
        condition: String,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
        #[arg(long, default_value_t = 250)]
        poll_ms: u64,
    },

    /// Classify the current page state into one of the provided options (key=description)
    Choose {
        question: String,
        #[arg(short = 'o', long = "option", required = true)]
        options: Vec<String>,
    },

    /// Execute a multi-step YAML or JSON recipe file
    Run { recipe: PathBuf },

    /// Inspect extracted actionable elements (and optionally save the annotated screenshot)
    Inspect {
        #[arg(long)]
        screenshot_out: Option<PathBuf>,
    },

    /// Save a JPEG screenshot of the current page (optionally annotated with Set-of-Mark badges)
    Screenshot {
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long)]
        annotate: bool,
        #[arg(long, default_value_t = 80)]
        quality: u8,
    },

    /// Evaluate a JavaScript expression in the active page and print the JSON value
    Eval { expression: String },

    /// List open browser tabs in the current session
    Tabs,

    /// Manage browser tabs over the current browser-level CDP session (zero extra Chrome prompts)
    Tab {
        #[command(subcommand)]
        action: TabCommands,
    },

    /// Control a remote desktop over VNC (RFB 3.8 over TCP or WebSocket)
    Vnc {
        /// VNC endpoint URL (e.g. vnc://127.0.0.1:5900 or ws://127.0.0.1:6080/websockify)
        #[arg(long, env = "UIC_VNC_URL", default_value = vnc::DEFAULT_VNC_URL)]
        vnc_url: String,

        /// Optional host query parameter for WebSocket VNC proxies (appended as ?host=<HOST>)
        #[arg(long, env = "UIC_VNC_HOST")]
        host: Option<String>,

        #[command(subcommand)]
        action: VncCommands,
    },

    /// Control a remote desktop over RDP (TLS + NLA/CredSSP, RDPDR drive shares, CLIPRDR clipboard & file transfers)
    Rdp {
        #[command(flatten)]
        connect: RdpConnectArgs,

        #[command(subcommand)]
        action: RdpCommands,
    },

    /// Native Olo Desktop control via local compositor IPC & AccessKit widget trees
    Olo {
        /// Path to Olo compositor socket (auto-discovered if omitted)
        #[arg(long, env = "UIC_OLO_SOCKET")]
        olo_socket: Option<PathBuf>,

        #[command(subcommand)]
        action: OloCommands,
    },
}

#[derive(Debug, Clone, clap::Args)]
struct RdpConnectArgs {
    /// RDP endpoint URL (e.g. rdp://10.0.0.5:3389 or 10.0.0.5:3389)
    #[arg(long, env = "UIC_RDP_URL", default_value = rdp::DEFAULT_RDP_URL)]
    rdp_url: String,

    /// RDP username (supports DOMAIN\user or user@domain.com)
    #[arg(short = 'u', long, env = "UIC_RDP_USERNAME")]
    username: Option<String>,

    /// RDP password (prefer --password-stdin or UIC_RDP_PASSWORD to avoid exposing secrets in argv)
    #[arg(short = 'p', long, env = "UIC_RDP_PASSWORD")]
    password: Option<String>,

    /// Read RDP password from stdin (trimmed of trailing newline; safe for secrets)
    #[arg(long)]
    password_stdin: bool,

    /// Optional Windows/AD domain name
    #[arg(short = 'd', long, env = "UIC_RDP_DOMAIN")]
    domain: Option<String>,

    /// Requested remote desktop width in pixels
    #[arg(long, env = "UIC_RDP_WIDTH", default_value_t = rdp::DEFAULT_RDP_WIDTH)]
    width: u16,

    /// Requested remote desktop height in pixels
    #[arg(long, env = "UIC_RDP_HEIGHT", default_value_t = rdp::DEFAULT_RDP_HEIGHT)]
    height: u16,

    /// RDP security protocol: auto (NLA with TLS fallback), nla (CredSSP only), or tls (SSL/TLS only)
    #[arg(long, env = "UIC_RDP_SECURITY", default_value = "auto")]
    security: String,

    /// Enforce strict TLS certificate chain & hostname verification (default accepts self-signed RDP certs)
    #[arg(long, env = "UIC_RDP_STRICT_TLS")]
    strict_tls: bool,

    /// Redirect a local directory into the remote desktop as \\tsclient\<name> (repeatable; format: [NAME=]PATH)
    #[arg(long = "share-dir", value_name = "[NAME=]PATH")]
    share_dirs: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum SessionCommands {
    /// Start a persistent background session daemon holding a single Chrome CDP, VNC, or RDP connection
    Start {
        /// Session name (default: "default" for browser, "vnc" for --vnc, "rdp" for --rdp)
        #[arg(long)]
        name: Option<String>,

        /// Replace an existing running session with the same name
        #[arg(long)]
        replace: bool,

        /// Run the session server in the foreground instead of spawning a background daemon
        #[arg(long)]
        foreground: bool,

        /// Optional inactivity timeout in seconds before auto-stopping (0 = never)
        #[arg(long, default_value_t = 0)]
        idle_timeout: u64,

        /// Start a persistent VNC session instead of a Chrome browser session
        #[arg(long)]
        vnc: bool,

        /// VNC endpoint URL (used with --vnc)
        #[arg(long, env = "UIC_VNC_URL", default_value = vnc::DEFAULT_VNC_URL)]
        vnc_url: String,

        /// Optional host query parameter for WebSocket VNC proxies (used with --vnc)
        #[arg(long, env = "UIC_VNC_HOST")]
        host: Option<String>,

        /// Start a persistent RDP session instead of a Chrome browser session
        #[arg(long, conflicts_with = "vnc")]
        rdp: bool,

        #[command(flatten)]
        rdp_args: RdpConnectArgs,
    },

    /// Stop a running persistent session (only closes Chrome if uic launched it)
    Stop {
        /// Session name to stop (default: --session or "default")
        #[arg(long)]
        name: Option<String>,

        /// Stop all running sessions
        #[arg(long)]
        all: bool,
    },

    /// Show live status of a running session
    Status {
        /// Session name to query (default: --session or "default")
        #[arg(long)]
        name: Option<String>,
    },

    /// List all running persistent sessions
    List,

    /// Attach an interactive shell to an existing persistent session
    Attach {
        /// Session name to attach to (default: --session or "default")
        #[arg(long)]
        name: Option<String>,

        /// Use JSON-lines mode over stdin/stdout
        #[arg(long)]
        jsonl: bool,
    },

    /// Internal hidden entrypoint used by `uic session start` to run the daemon process
    #[command(hide = true)]
    Serve {
        #[arg(long)]
        name: String,
        #[arg(long, default_value_t = 0)]
        idle_timeout: u64,
        #[arg(long)]
        startup_sock: Option<PathBuf>,
        #[arg(long)]
        vnc: bool,
        #[arg(long, env = "UIC_VNC_URL", default_value = vnc::DEFAULT_VNC_URL)]
        vnc_url: String,
        #[arg(long, env = "UIC_VNC_HOST")]
        host: Option<String>,
        #[arg(long, conflicts_with = "vnc")]
        rdp: bool,
        #[command(flatten)]
        rdp_args: RdpConnectArgs,
    },
}

#[derive(Debug, Subcommand)]
enum TabCommands {
    /// Open a new tab and switch active control to it
    New {
        /// Optional URL to open in the new tab
        url: Option<String>,
    },

    /// Switch active tab by 1-based index, target ID prefix, or URL/title substring
    Select { selector: String },

    /// Close a tab by selector (or the current active tab if omitted)
    Close { selector: Option<String> },
}

#[derive(Debug, Subcommand)]
enum VncCommands {
    /// Capture a JPEG screenshot of the remote desktop
    Screenshot {
        #[arg(short, long)]
        out: PathBuf,
    },

    /// Visually locate and click a target using Gemini Decisions API (2-stage coarse-to-fine grid)
    Click { target: String },

    /// Click an exact (x, y) pixel coordinate
    ClickXy { x: u16, y: u16 },

    /// Type text into the remote desktop
    Type {
        text: Option<String>,
        #[arg(long)]
        text_stdin: bool,
        #[arg(long)]
        clear: bool,
        #[arg(long)]
        submit: bool,
    },

    /// Send a single key (Enter, Escape, Tab, Backspace, Space, Up, Down, Left, Right)
    Key { key: String },

    /// Assert a visual condition on the VNC desktop using Gemini Decisions API
    Assert { condition: String },

    /// Classify the VNC desktop state into one of the provided options (key=description)
    Choose {
        question: String,
        #[arg(short = 'o', long = "option", required = true)]
        options: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum RdpCommands {
    /// Capture a screenshot of the RDP desktop (PNG if .png extension, otherwise JPEG)
    Screenshot {
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long, default_value_t = 85)]
        quality: u8,
        /// Request a full redraw from the RDP server before capturing
        #[arg(long)]
        refresh: bool,
    },

    /// Visually locate and click a target using Gemini Decisions API (2-stage coarse-to-fine grid)
    Click {
        target: String,
        #[arg(long)]
        right: bool,
        #[arg(long)]
        middle: bool,
        #[arg(long)]
        double: bool,
    },

    /// Click an exact (x, y) pixel coordinate
    ClickXy {
        x: u16,
        y: u16,
        #[arg(long)]
        right: bool,
        #[arg(long)]
        middle: bool,
        #[arg(long)]
        double: bool,
    },

    /// Move the mouse cursor to (x, y)
    Move { x: u16, y: u16 },

    /// Drag from (x1, y1) to (x2, y2)
    Drag {
        x1: u16,
        y1: u16,
        x2: u16,
        y2: u16,
        #[arg(long)]
        right: bool,
        #[arg(long)]
        middle: bool,
    },

    /// Scroll the mouse wheel (positive = down/right, negative = up/left)
    Scroll {
        #[arg(default_value_t = 3, allow_hyphen_values = true)]
        delta: i32,
        #[arg(long)]
        x: Option<u16>,
        #[arg(long)]
        y: Option<u16>,
        #[arg(long)]
        horizontal: bool,
    },

    /// Type Unicode text into the remote desktop (supports --text-stdin for secrets)
    Type {
        text: Option<String>,
        #[arg(long)]
        text_stdin: bool,
        /// Select all (Ctrl+A) and Backspace before typing
        #[arg(long)]
        clear: bool,
        /// Press Enter after typing
        #[arg(long)]
        submit: bool,
    },

    /// Send a key or chord (e.g. Enter, Escape, Ctrl+C, Alt+F4, Win+R, Ctrl+Shift+Esc)
    Key { chord: String },

    /// Request a dynamic desktop resize over MS-RDPEDISP
    Resize { width: u16, height: u16 },

    /// Assert a visual condition on the RDP desktop using Gemini Decisions API
    Assert { condition: String },

    /// Classify the RDP desktop state into one of the provided options (key=description)
    Choose {
        question: String,
        #[arg(short = 'o', long = "option", required = true)]
        options: Vec<String>,
    },

    /// Manage RDPDR redirected local directories (\\tsclient\<name>)
    Share {
        #[command(subcommand)]
        action: RdpShareCommands,
    },

    /// Read/write remote RDP clipboard text and transfer copied files over CLIPRDR
    Clipboard {
        #[command(subcommand)]
        action: RdpClipboardCommands,
    },

    /// Download a remote file or directory from Windows over RDP (uses RDPDR with CLIPRDR fallback)
    Download {
        /// Remote Windows file or directory path (e.g. "C:\Users\alice\Documents\report.xlsx")
        remote_path: String,
        /// Local destination file or directory path
        #[arg(short, long)]
        out: PathBuf,
        /// Maximum time in milliseconds to wait for transfer completion
        #[arg(long, default_value_t = 120_000)]
        timeout_ms: u64,
    },

    /// Upload a local file or directory to a Windows directory over RDP (RDPDR)
    Upload {
        /// Local file or directory path to upload
        local_path: PathBuf,
        /// Remote Windows destination directory (e.g. "C:\Users\alice\Desktop")
        remote_dir: String,
        /// Maximum time in milliseconds to wait for transfer completion
        #[arg(long, default_value_t = 120_000)]
        timeout_ms: u64,
    },
}

#[derive(Debug, Subcommand)]
enum RdpShareCommands {
    /// List redirected local directories currently mounted on the RDP session
    List,

    /// Dynamically mount a local directory as \\tsclient\<name> in the active RDP session
    Add {
        /// Local directory path to share
        path: PathBuf,
        /// Optional share name (defaults to directory basename)
        #[arg(long)]
        name: Option<String>,
        /// Create the local directory if it does not exist yet
        #[arg(long)]
        create: bool,
    },

    /// Dynamically unmount a redirected local directory by share name
    Remove { name: String },
}

#[derive(Debug, Subcommand)]
enum RdpClipboardCommands {
    /// Get current remote desktop text clipboard (CF_UNICODETEXT / CF_TEXT)
    Get,

    /// Set remote desktop text clipboard (paste on remote with Ctrl+V)
    Set {
        /// Text to put on clipboard (omit if using --text-stdin)
        text: Option<String>,
        /// Read clipboard text from stdin
        #[arg(long)]
        text_stdin: bool,
    },

    /// List files currently copied on the remote Windows clipboard (FileGroupDescriptorW)
    Files,

    /// Download all files currently copied on the remote Windows clipboard into a local directory
    Download {
        /// Local directory to write downloaded clipboard files into
        #[arg(short, long)]
        out: PathBuf,
    },

    /// Stage local file(s) or directory(s) onto the RDP clipboard (paste on Windows with Ctrl+V)
    Stage {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum OloCommands {
    /// List open windows on the Olo desktop
    Windows,

    /// Focus/activate a window by ID or title/app_id substring
    Focus {
        /// Window ID or title/app_id substring
        window: String,
    },

    /// Close a window by ID
    Close { id: u64 },

    /// Minimize a window by ID
    Minimize { id: u64 },

    /// Toggle zoom on a window by ID
    Zoom { id: u64 },

    /// Move and resize a window
    Place {
        id: u64,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },

    /// Tile all windows of an app_id
    Tile { app_id: String },

    /// Inspect Olo's live AccessKit widget tree for a window (or all native Olo surfaces)
    Tree {
        /// Optional window ID (defaults to focused window; pass --all for all surfaces)
        #[arg(long)]
        window: Option<u64>,
        /// Dump trees for all native Olo apps & layers (including Deskbar and Desktop)
        #[arg(long)]
        all: bool,
    },

    /// List menu-bar commands for an Olo window
    Menus {
        #[arg(long)]
        window: Option<u64>,
    },

    /// Directly invoke a menu-bar command by command id, "Menu > Label", or label
    Invoke {
        command: String,
        #[arg(long)]
        window: Option<u64>,
        /// Skip waiting for compositor settle after invoking
        #[arg(long)]
        no_settle: bool,
    },

    /// Capture a screenshot directly from Olo's compositor (optional Set-of-Mark --annotate)
    Screenshot {
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long)]
        window: Option<u64>,
        /// Overlay Set-of-Mark numbered badges from Olo's native widget tree
        #[arg(long)]
        annotate: bool,
        #[arg(long, default_value_t = 88)]
        quality: u8,
    },

    /// Click a widget deterministically (--role/--name, 0ms) or via Set-of-Mark + Gemini Decisions API
    Click {
        /// Natural-language target (omit when using --role / --name)
        target: Option<String>,
        #[arg(long)]
        window: Option<u64>,
        /// Exact widget role (e.g. Button, TextInput, MenuItem)
        #[arg(long)]
        role: Option<String>,
        /// Exact or partial widget name/value
        #[arg(long)]
        name: Option<String>,
        /// Match index when multiple widgets match --role/--name
        #[arg(long, default_value_t = 0)]
        index: usize,
        #[arg(long)]
        right: bool,
        #[arg(long)]
        double: bool,
        /// Save the Set-of-Mark annotated JPEG used for targeting
        #[arg(long)]
        annotate_out: Option<PathBuf>,
        /// Skip waiting for compositor settle after clicking
        #[arg(long)]
        no_settle: bool,
    },

    /// Click an exact logical (x, y) coordinate
    ClickXy {
        x: f64,
        y: f64,
        #[arg(long)]
        right: bool,
        #[arg(long)]
        double: bool,
        #[arg(long)]
        no_settle: bool,
    },

    /// Inject Unicode text directly via Olo InsertText IPC (supports --text-stdin for secrets)
    Type {
        text: Option<String>,
        #[arg(long)]
        text_stdin: bool,
        #[arg(long)]
        submit: bool,
        #[arg(long)]
        no_settle: bool,
    },

    /// Send a key chord (e.g. Enter, Escape, Cmd+S, Ctrl+Shift+T)
    Key {
        chord: String,
        #[arg(long)]
        no_settle: bool,
    },

    /// Wait until Olo emits no Painted/Windows/Focus events for quiet-ms
    WaitSettled {
        #[arg(long, default_value_t = 250)]
        quiet_ms: u64,
        #[arg(long, default_value_t = 2000)]
        max_ms: u64,
    },

    /// Assert a visual condition on the Olo desktop or a single window
    Assert {
        condition: String,
        #[arg(long)]
        window: Option<u64>,
    },

    /// Classify the Olo desktop or window state into one of the provided options (key=description)
    Choose {
        question: String,
        #[arg(short = 'o', long = "option", required = true)]
        options: Vec<String>,
        #[arg(long)]
        window: Option<u64>,
    },
}

/// Interactive `uic shell` command parser (no binary name prefix).
#[derive(Debug, Parser)]
#[command(no_binary_name = true, disable_version_flag = true)]
struct ShellLine {
    #[command(subcommand)]
    cmd: ShellCommands,
}

#[derive(Debug, Subcommand)]
enum ShellCommands {
    Status,
    Open { url: String },
    Click { target: String },
    Type {
        target: String,
        text: String,
        #[arg(long)]
        no_clear: bool,
        #[arg(long)]
        submit: bool,
    },
    Select { target: String, option: String },
    Scroll {
        #[arg(default_value_t = 600.0)]
        delta_y: f64,
    },
    Key { key: String },
    Assert { condition: String },
    WaitFor {
        condition: String,
        #[arg(long, default_value_t = 5000)]
        timeout_ms: u64,
        #[arg(long, default_value_t = 250)]
        poll_ms: u64,
    },
    Choose {
        question: String,
        #[arg(short = 'o', long = "option", required = true)]
        options: Vec<String>,
    },
    Run { recipe: PathBuf },
    Inspect {
        #[arg(long)]
        screenshot_out: Option<PathBuf>,
    },
    Screenshot {
        #[arg(short, long)]
        out: PathBuf,
        #[arg(long)]
        annotate: bool,
        #[arg(long, default_value_t = 80)]
        quality: u8,
    },
    Eval { expression: String },
    Tabs,
    Tab {
        #[command(subcommand)]
        action: TabCommands,
    },
    Vnc {
        #[command(subcommand)]
        action: VncCommands,
    },
    Rdp {
        #[command(subcommand)]
        action: RdpCommands,
    },
}

struct CliSources {
    explicit_browser_cli: bool,
    explicit_vnc_cli: bool,
    explicit_rdp_cli: bool,
    explicit_min_confidence: bool,
}

fn inspect_sources(matches: &clap::ArgMatches) -> CliSources {
    let is_cli = |id: &str| matches.value_source(id) == Some(ValueSource::CommandLine);
    let explicit_browser_cli = [
        "cdp_url",
        "auto_connect",
        "headless",
        "no_auto_xvfb",
        "chrome_path",
        "use_default_profile",
        "profile_directory",
        "user_data_dir",
    ]
    .iter()
    .any(|id| is_cli(id));

    let explicit_vnc_cli = matches
        .subcommand_matches("vnc")
        .map(|sub| {
            sub.value_source("vnc_url") == Some(ValueSource::CommandLine)
                || sub.value_source("host") == Some(ValueSource::CommandLine)
        })
        .unwrap_or(false);

    let explicit_rdp_cli = matches
        .subcommand_matches("rdp")
        .map(|sub| {
            [
                "rdp_url",
                "username",
                "password",
                "password_stdin",
                "domain",
                "width",
                "height",
                "security",
                "strict_tls",
                "share_dirs",
            ]
            .iter()
            .any(|id| sub.value_source(id) == Some(ValueSource::CommandLine))
        })
        .unwrap_or(false);

    let explicit_min_confidence = is_cli("min_confidence");

    CliSources {
        explicit_browser_cli,
        explicit_vnc_cli,
        explicit_rdp_cli,
        explicit_min_confidence,
    }
}

#[tokio::main]
async fn main() {
    let matches = Cli::command().get_matches();
    let sources = inspect_sources(&matches);
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    if let Err(err) = run_cli(cli, sources).await {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
}

fn build_browser_config(cli: &Cli) -> BrowserConfig {
    BrowserConfig {
        cdp_url: cli.cdp_url.clone(),
        auto_connect: cli.auto_connect,
        connect_timeout: Duration::from_millis(cli.connect_timeout_ms),
        headless: cli.headless,
        auto_xvfb: !cli.no_auto_xvfb,
        chrome_path: cli.chrome_path.clone(),
        use_default_profile: cli.use_default_profile,
        profile_directory: cli.profile_directory.clone(),
        user_data_dir: cli.user_data_dir.clone(),
        viewport: (1280, 900),
    }
}

fn resolve_client_path(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        p
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&p))
            .unwrap_or(p)
    }
}

fn parse_criteria(options: Vec<String>) -> BTreeMap<String, String> {
    let mut criteria = BTreeMap::new();
    for opt in options {
        if let Some((k, v)) = opt.split_once('=') {
            criteria.insert(k.trim().to_string(), v.trim().to_string());
        } else {
            criteria.insert(opt.trim().to_string(), opt.trim().to_string());
        }
    }
    criteria
}

fn read_text_or_stdin(text: Option<String>, text_stdin: bool) -> uic::Result<String> {
    if text_stdin {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        Ok(buf.trim_end_matches(&['\r', '\n'][..]).to_string())
    } else {
        text.ok_or_else(|| UicError::Config("provide <TEXT> or pass --text-stdin".into()))
    }
}

fn vnc_command_to_request(action: VncCommands) -> uic::Result<SessionRequest> {
    Ok(match action {
        VncCommands::Screenshot { out } => SessionRequest::VncScreenshot {
            out: resolve_client_path(out),
        },
        VncCommands::Click { target } => SessionRequest::VncClick { target },
        VncCommands::ClickXy { x, y } => SessionRequest::VncClickXy { x, y },
        VncCommands::Type {
            text,
            text_stdin,
            clear,
            submit,
        } => SessionRequest::VncType {
            text: read_text_or_stdin(text, text_stdin)?,
            clear,
            submit,
        },
        VncCommands::Key { key } => SessionRequest::VncKey { key },
        VncCommands::Assert { condition } => SessionRequest::VncAssert { condition },
        VncCommands::Choose { question, options } => SessionRequest::VncChoose {
            question,
            criteria: parse_criteria(options),
        },
    })
}

fn rdp_mouse_button(right: bool, middle: bool) -> RdpMouseButton {
    if right {
        RdpMouseButton::Right
    } else if middle {
        RdpMouseButton::Middle
    } else {
        RdpMouseButton::Left
    }
}

fn rdp_command_to_request(action: RdpCommands) -> uic::Result<SessionRequest> {
    Ok(match action {
        RdpCommands::Screenshot {
            out,
            quality,
            refresh,
        } => SessionRequest::RdpScreenshot {
            out: resolve_client_path(out),
            quality,
            refresh,
        },
        RdpCommands::Click {
            target,
            right,
            middle,
            double,
        } => SessionRequest::RdpClick {
            target,
            button: rdp_mouse_button(right, middle),
            double,
        },
        RdpCommands::ClickXy {
            x,
            y,
            right,
            middle,
            double,
        } => SessionRequest::RdpClickXy {
            x,
            y,
            button: rdp_mouse_button(right, middle),
            double,
        },
        RdpCommands::Move { x, y } => SessionRequest::RdpMove { x, y },
        RdpCommands::Drag {
            x1,
            y1,
            x2,
            y2,
            right,
            middle,
        } => SessionRequest::RdpDrag {
            x1,
            y1,
            x2,
            y2,
            button: rdp_mouse_button(right, middle),
        },
        RdpCommands::Scroll {
            delta,
            x,
            y,
            horizontal,
        } => SessionRequest::RdpScroll {
            delta,
            x,
            y,
            horizontal,
        },
        RdpCommands::Type {
            text,
            text_stdin,
            clear,
            submit,
        } => SessionRequest::RdpType {
            text: read_text_or_stdin(text, text_stdin)?,
            clear,
            submit,
        },
        RdpCommands::Key { chord } => SessionRequest::RdpKey { chord },
        RdpCommands::Resize { width, height } => SessionRequest::RdpResize { width, height },
        RdpCommands::Assert { condition } => SessionRequest::RdpAssert { condition },
        RdpCommands::Choose { question, options } => SessionRequest::RdpChoose {
            question,
            criteria: parse_criteria(options),
        },
        RdpCommands::Share { action } => match action {
            RdpShareCommands::List => SessionRequest::RdpShareList,
            RdpShareCommands::Add { path, name, create } => {
                let abs = resolve_client_path(path);
                if create {
                    std::fs::create_dir_all(&abs)?;
                }
                SessionRequest::RdpShareAdd { path: abs, name }
            }
            RdpShareCommands::Remove { name } => SessionRequest::RdpShareRemove { name },
        },
        RdpCommands::Clipboard { action } => match action {
            RdpClipboardCommands::Get => SessionRequest::RdpClipboardGet,
            RdpClipboardCommands::Set { text, text_stdin } => SessionRequest::RdpClipboardSet {
                text: read_text_or_stdin(text, text_stdin)?,
            },
            RdpClipboardCommands::Files => SessionRequest::RdpClipboardFiles,
            RdpClipboardCommands::Download { out } => SessionRequest::RdpClipboardDownload {
                out_dir: resolve_client_path(out),
            },
            RdpClipboardCommands::Stage { paths } => SessionRequest::RdpClipboardStage {
                paths: paths.into_iter().map(resolve_client_path).collect(),
            },
        },
        RdpCommands::Download {
            remote_path,
            out,
            timeout_ms,
        } => SessionRequest::RdpDownload {
            remote_path,
            out: resolve_client_path(out),
            timeout_ms,
        },
        RdpCommands::Upload {
            local_path,
            remote_dir,
            timeout_ms,
        } => SessionRequest::RdpUpload {
            local_path: resolve_client_path(local_path),
            remote_dir,
            timeout_ms,
        },
    })
}

fn read_password_stdin() -> uic::Result<String> {
    use std::io::Read;
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(buf.trim_end_matches(&['\r', '\n'][..]).to_string())
}

fn build_rdp_config(args: &RdpConnectArgs, connect_timeout_ms: u64) -> uic::Result<RdpConfig> {
    let security: RdpSecurity = args.security.parse()?;
    let password = if args.password_stdin {
        Some(read_password_stdin()?)
    } else {
        args.password.clone()
    };
    let mut shares = Vec::with_capacity(args.share_dirs.len());
    for raw in &args.share_dirs {
        shares.push(rdp_transfer::parse_share_spec(raw)?);
    }
    Ok(RdpConfig {
        rdp_url: args.rdp_url.clone(),
        username: args.username.clone(),
        password,
        domain: args.domain.clone(),
        width: args.width,
        height: args.height,
        security,
        strict_tls: args.strict_tls,
        connect_timeout: Duration::from_millis(connect_timeout_ms),
        shares,
    })
}

async fn run_cli(cli: Cli, sources: CliSources) -> uic::Result<()> {
    match &cli.command {
        Commands::Session { .. } => {
            let browser_cfg = build_browser_config(&cli);
            let min_confidence = cli.min_confidence;
            let global_session = cli.session.clone();
            let initial_url = cli.url.clone();
            let as_json = cli.json;
            let connect_timeout_ms = cli.connect_timeout_ms;
            let Commands::Session { action } = cli.command else {
                unreachable!()
            };
            return run_session_command(
                action,
                browser_cfg,
                min_confidence,
                connect_timeout_ms,
                global_session,
                initial_url,
                as_json,
            )
            .await;
        }
        Commands::Shell { .. } => {
            return run_shell_cli(cli, sources).await;
        }
        Commands::Vnc { .. } => {
            return run_vnc_cli(cli, sources).await;
        }
        Commands::Rdp { .. } => {
            return run_rdp_cli(cli, sources).await;
        }
        Commands::Olo { .. } => {
            return run_olo_cli(cli).await;
        }
        _ => {}
    }

    // Build SessionRequest from browser subcommand
    let is_inspect = matches!(cli.command, Commands::Inspect { .. });
    let is_tabs = matches!(cli.command, Commands::Tabs);
    let url_before = cli.url.clone();
    let min_conf_override = if sources.explicit_min_confidence {
        Some(cli.min_confidence)
    } else {
        None
    };

    let req = match &cli.command {
        Commands::Open { url } => SessionRequest::Open { url: url.clone() },
        Commands::Click { target } => SessionRequest::Click {
            target: target.clone(),
        },
        Commands::Type {
            target,
            text,
            text_stdin,
            no_clear,
            submit,
        } => SessionRequest::Type {
            target: target.clone(),
            text: read_text_or_stdin(text.clone(), *text_stdin)?,
            clear: !*no_clear,
            submit: *submit,
        },
        Commands::Select { target, option } => SessionRequest::Select {
            target: target.clone(),
            option: option.clone(),
        },
        Commands::Scroll { delta_y } => SessionRequest::Scroll { delta_y: *delta_y },
        Commands::Key { key } => SessionRequest::Key { key: key.clone() },
        Commands::Assert { condition } => SessionRequest::Assert {
            condition: condition.clone(),
        },
        Commands::WaitFor {
            condition,
            timeout_ms,
            poll_ms,
        } => SessionRequest::WaitFor {
            condition: condition.clone(),
            timeout_ms: *timeout_ms,
            poll_ms: *poll_ms,
        },
        Commands::Choose { question, options } => SessionRequest::Choose {
            question: question.clone(),
            criteria: parse_criteria(options.clone()),
        },
        Commands::Run { recipe } => SessionRequest::RunRecipe {
            recipe: Recipe::from_file(recipe)?,
        },
        Commands::Inspect { screenshot_out } => SessionRequest::Inspect {
            screenshot_out: screenshot_out.clone().map(resolve_client_path),
        },
        Commands::Screenshot {
            out,
            annotate,
            quality,
        } => SessionRequest::Screenshot {
            out: resolve_client_path(out.clone()),
            annotate: *annotate,
            quality: *quality,
        },
        Commands::Eval { expression } => SessionRequest::Eval {
            expression: expression.clone(),
        },
        Commands::Tabs => SessionRequest::Tabs,
        Commands::Tab { action } => match action {
            TabCommands::New { url } => SessionRequest::TabNew { url: url.clone() },
            TabCommands::Select { selector } => SessionRequest::TabSelect {
                selector: selector.clone(),
            },
            TabCommands::Close { selector } => SessionRequest::TabClose {
                selector: selector.clone(),
            },
        },
        Commands::Session { .. }
        | Commands::Shell { .. }
        | Commands::Vnc { .. }
        | Commands::Rdp { .. }
        | Commands::Olo { .. } => unreachable!(),
    };

    let mut env = SessionEnvelope::from_env(req);
    env.url_before = url_before;
    env.min_confidence = min_conf_override;

    // Decide whether to route to a persistent session daemon or execute one-shot
    let target_session: Option<String> = if cli.no_session {
        None
    } else if let Some(explicit) = &cli.session {
        Some(explicit.clone())
    } else if !sources.explicit_browser_cli
        && session::ping_session(DEFAULT_BROWSER_SESSION).await
    {
        Some(DEFAULT_BROWSER_SESSION.to_string())
    } else {
        None
    };

    let resp = if let Some(session_name) = target_session {
        session::send_request(&session_name, env).await?
    } else {
        let browser_cfg = build_browser_config(&cli);
        let task_cfg = TaskConfig {
            min_confidence: cli.min_confidence,
            ..Default::default()
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let printer = tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                eprintln!("{msg}");
            }
        });
        let browser = BrowserHandle::connect_or_launch_with_status(browser_cfg, Some(tx)).await;
        printer.abort();
        let browser = browser?;

        let mut backend = SessionBackend::Browser {
            browser: Box::new(browser),
            default_task_config: task_cfg,
        };
        let meta = backend.metadata("oneshot", PathBuf::new(), PathBuf::new(), 0);
        backend.execute(env, &meta).await
    };

    render_response(resp, is_inspect, is_tabs, cli.json)
}

async fn run_vnc_cli(cli: Cli, sources: CliSources) -> uic::Result<()> {
    let min_conf_override = if sources.explicit_min_confidence {
        Some(cli.min_confidence)
    } else {
        None
    };
    let as_json = cli.json;
    let no_session = cli.no_session;
    let explicit_session = cli.session.clone();
    let default_min_conf = cli.min_confidence;

    let Commands::Vnc {
        vnc_url,
        host,
        action,
    } = cli.command
    else {
        unreachable!()
    };

    let req = vnc_command_to_request(action)?;
    let mut env = SessionEnvelope::from_env(req);
    env.min_confidence = min_conf_override;

    let target_session: Option<String> = if no_session {
        None
    } else if let Some(explicit) = explicit_session {
        Some(explicit)
    } else if !sources.explicit_vnc_cli && session::ping_session(DEFAULT_VNC_SESSION).await {
        Some(DEFAULT_VNC_SESSION.to_string())
    } else {
        None
    };

    let resp = if let Some(session_name) = target_session {
        session::send_request(&session_name, env).await?
    } else {
        let client = VncClient::connect(&vnc_url, host.as_deref()).await?;
        let mut backend = SessionBackend::Vnc {
            client,
            vnc_url,
            host,
            default_min_confidence: default_min_conf,
        };
        let meta = backend.metadata("oneshot-vnc", PathBuf::new(), PathBuf::new(), 0);
        backend.execute(env, &meta).await
    };

    render_response(resp, false, false, as_json)
}

async fn run_rdp_cli(cli: Cli, sources: CliSources) -> uic::Result<()> {
    let min_conf_override = if sources.explicit_min_confidence {
        Some(cli.min_confidence)
    } else {
        None
    };
    let as_json = cli.json;
    let no_session = cli.no_session;
    let explicit_session = cli.session.clone();
    let default_min_conf = cli.min_confidence;
    let connect_timeout_ms = cli.connect_timeout_ms;

    let Commands::Rdp { connect, action } = cli.command else {
        unreachable!()
    };

    let target_session: Option<String> = if no_session {
        None
    } else if let Some(explicit) = explicit_session {
        Some(explicit)
    } else if !sources.explicit_rdp_cli && session::ping_session(DEFAULT_RDP_SESSION).await {
        Some(DEFAULT_RDP_SESSION.to_string())
    } else {
        None
    };

    if target_session.is_none()
        && connect.password_stdin
        && matches!(
            action,
            RdpCommands::Type {
                text_stdin: true,
                ..
            } | RdpCommands::Clipboard {
                action: RdpClipboardCommands::Set {
                    text_stdin: true,
                    ..
                }
            }
        )
    {
        return Err(UicError::Config(
            "cannot combine --password-stdin and --text-stdin in a single one-shot command; start a session with `uic session start --rdp --password-stdin` or set UIC_RDP_PASSWORD".into(),
        ));
    }

    let req = rdp_command_to_request(action)?;
    let mut env = SessionEnvelope::from_env(req);
    env.min_confidence = min_conf_override;

    let resp = if let Some(session_name) = target_session {
        session::send_request(&session_name, env).await?
    } else {
        let rdp_cfg = build_rdp_config(&connect, connect_timeout_ms)?;
        let client = RdpClient::connect(rdp_cfg).await?;
        let mut backend = SessionBackend::Rdp {
            client,
            default_min_confidence: default_min_conf,
        };
        let meta = backend.metadata("oneshot-rdp", PathBuf::new(), PathBuf::new(), 0);
        let resp = backend.execute(env, &meta).await;
        if let SessionBackend::Rdp { client, .. } = backend {
            let _ = client.disconnect().await;
        }
        resp
    };

    render_response(resp, false, false, as_json)
}

async fn run_session_command(
    action: SessionCommands,
    browser_cfg: BrowserConfig,
    min_confidence: f64,
    connect_timeout_ms: u64,
    global_session: Option<String>,
    initial_url: Option<String>,
    as_json: bool,
) -> uic::Result<()> {
    match action {
        SessionCommands::Start {
            name,
            replace,
            foreground,
            idle_timeout,
            vnc,
            vnc_url,
            host,
            rdp,
            rdp_args,
        } => {
            let session_name = name.or(global_session).unwrap_or_else(|| {
                if vnc {
                    DEFAULT_VNC_SESSION.to_string()
                } else if rdp {
                    DEFAULT_RDP_SESSION.to_string()
                } else {
                    DEFAULT_BROWSER_SESSION.to_string()
                }
            });

            if foreground {
                let target = if vnc {
                    ServeTarget::Vnc {
                        vnc_url,
                        host,
                        min_confidence,
                    }
                } else if rdp {
                    ServeTarget::Rdp {
                        rdp_cfg: build_rdp_config(&rdp_args, connect_timeout_ms)?,
                        min_confidence,
                    }
                } else {
                    ServeTarget::Browser {
                        browser_cfg,
                        task_cfg: TaskConfig {
                            min_confidence,
                            ..Default::default()
                        },
                        initial_url,
                    }
                };
                return session::serve_session(
                    &session_name,
                    target,
                    idle_timeout,
                    None,
                    true,
                    as_json,
                )
                .await;
            }

            // Build argv for internal `uic session serve` daemon process (no secrets in argv!)
            let mut args: Vec<String> = vec![
                "--min-confidence".into(),
                min_confidence.to_string(),
                "--connect-timeout-ms".into(),
                connect_timeout_ms.to_string(),
            ];

            if !vnc && !rdp {
                if browser_cfg.auto_connect {
                    args.push("--auto-connect".into());
                }
                if let Some(cdp) = &browser_cfg.cdp_url {
                    args.push("--cdp-url".into());
                    args.push(cdp.clone());
                }
                if browser_cfg.headless {
                    args.push("--headless".into());
                }
                if !browser_cfg.auto_xvfb {
                    args.push("--no-auto-xvfb".into());
                }
                if let Some(cp) = &browser_cfg.chrome_path {
                    args.push("--chrome-path".into());
                    args.push(cp.display().to_string());
                }
                if browser_cfg.use_default_profile {
                    args.push("--use-default-profile".into());
                }
                if let Some(pd) = &browser_cfg.profile_directory {
                    args.push("--profile-directory".into());
                    args.push(pd.clone());
                }
                if let Some(udd) = &browser_cfg.user_data_dir {
                    args.push("--user-data-dir".into());
                    args.push(udd.display().to_string());
                }
                if let Some(u) = &initial_url {
                    args.push("--url".into());
                    args.push(u.clone());
                }
            }

            args.push("session".into());
            args.push("serve".into());
            args.push("--name".into());
            args.push(session_name.clone());
            args.push("--idle-timeout".into());
            args.push(idle_timeout.to_string());

            let mut stdin_secret: Option<String> = None;

            if vnc {
                args.push("--vnc".into());
                args.push("--vnc-url".into());
                args.push(vnc_url);
                if let Some(h) = host {
                    args.push("--host".into());
                    args.push(h);
                }
            } else if rdp {
                // Validate security mode early before spawning daemon
                let sec: RdpSecurity = rdp_args.security.parse()?;
                let parsed = rdp::parse_rdp_url(&rdp_args.rdp_url)?;
                let eff_username = rdp_args
                    .username
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or(parsed.username.clone());
                let eff_domain = rdp_args
                    .domain
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or(parsed.domain.clone());
                let eff_password = if rdp_args.password_stdin {
                    Some(read_password_stdin()?)
                } else {
                    rdp_args.password.clone().or(parsed.password.clone())
                };

                args.push("--rdp".into());
                args.push("--rdp-url".into());
                args.push(parsed.sanitized_endpoint());
                if let Some(u) = eff_username {
                    args.push("--username".into());
                    args.push(u);
                }
                if let Some(d) = eff_domain {
                    args.push("--domain".into());
                    args.push(d);
                }
                args.push("--width".into());
                args.push(rdp_args.width.to_string());
                args.push("--height".into());
                args.push(rdp_args.height.to_string());
                args.push("--security".into());
                args.push(sec.as_str().into());
                if rdp_args.strict_tls {
                    args.push("--strict-tls".into());
                }
                for raw_share in &rdp_args.share_dirs {
                    let spec = rdp_transfer::parse_share_spec(raw_share)?;
                    args.push("--share-dir".into());
                    args.push(format!("{}={}", spec.name, spec.path.display()));
                }
                if let Some(pw) = eff_password {
                    args.push("--password-stdin".into());
                    stdin_secret = Some(pw);
                }
            }

            let status = session::spawn_background_session_with_stdin(
                &session_name,
                args,
                replace,
                Duration::from_millis(connect_timeout_ms),
                stdin_secret,
            )
            .await?;
            print_result(&status, as_json);
            Ok(())
        }
        SessionCommands::Serve {
            name,
            idle_timeout,
            startup_sock,
            vnc,
            vnc_url,
            host,
            rdp,
            rdp_args,
        } => {
            let target = if vnc {
                ServeTarget::Vnc {
                    vnc_url,
                    host,
                    min_confidence,
                }
            } else if rdp {
                ServeTarget::Rdp {
                    rdp_cfg: build_rdp_config(&rdp_args, connect_timeout_ms)?,
                    min_confidence,
                }
            } else {
                ServeTarget::Browser {
                    browser_cfg,
                    task_cfg: TaskConfig {
                        min_confidence,
                        ..Default::default()
                    },
                    initial_url,
                }
            };
            session::serve_session(
                &name,
                target,
                idle_timeout,
                startup_sock.as_deref(),
                false,
                as_json,
            )
            .await
        }
        SessionCommands::Stop { name, all } => {
            if all {
                let stopped = session::stop_all_sessions().await?;
                print_result(&serde_json::json!({ "stopped": stopped }), as_json);
                return Ok(());
            }
            let session_name = name
                .or(global_session)
                .unwrap_or_else(|| DEFAULT_BROWSER_SESSION.to_string());
            let stopped = session::stop_session(&session_name).await?;
            print_result(
                &serde_json::json!({ "name": session_name, "stopped": stopped }),
                as_json,
            );
            Ok(())
        }
        SessionCommands::Status { name } => {
            let session_name = name
                .or(global_session)
                .unwrap_or_else(|| DEFAULT_BROWSER_SESSION.to_string());
            let status = session::session_status(&session_name).await?;
            if as_json {
                print_result(&status, true);
            } else {
                print_session_status_human(&status);
            }
            Ok(())
        }
        SessionCommands::List => {
            let sessions = session::list_sessions().await?;
            if as_json {
                print_result(&sessions, true);
            } else if sessions.is_empty() {
                println!("No active uic sessions. Start one with `uic session start` (or `uic session start --auto-connect`).");
            } else {
                for s in &sessions {
                    print_session_status_human(s);
                }
            }
            Ok(())
        }
        SessionCommands::Attach { name, jsonl } => {
            let session_name = name
                .or(global_session)
                .unwrap_or_else(|| DEFAULT_BROWSER_SESSION.to_string());
            if !session::ping_session(&session_name).await {
                return Err(UicError::Browser(format!(
                    "session '{session_name}' is not running; start it with `uic session start --name {session_name}`"
                )));
            }
            run_shell_loop(
                ShellTarget::Remote(session_name),
                jsonl,
                None,
                as_json,
            )
            .await
        }
    }
}

enum ShellTarget {
    Remote(String),
    Local {
        backend: Box<SessionBackend>,
        meta: SessionMetadata,
    },
}

async fn run_shell_cli(cli: Cli, sources: CliSources) -> uic::Result<()> {
    let as_json = cli.json;
    let min_conf_override = if sources.explicit_min_confidence {
        Some(cli.min_confidence)
    } else {
        None
    };

    let (jsonl, direct, use_vnc, vnc_url, host, use_rdp, rdp_args) = match &cli.command {
        Commands::Shell {
            jsonl,
            direct,
            vnc,
            vnc_url,
            host,
            rdp,
            rdp_args,
        } => (
            *jsonl,
            *direct,
            *vnc,
            vnc_url.clone(),
            host.clone(),
            *rdp,
            rdp_args.clone(),
        ),
        _ => unreachable!(),
    };

    if use_rdp && rdp_args.password_stdin {
        return Err(UicError::Config(
            "cannot use --password-stdin with `uic shell` because stdin carries shell commands; set UIC_RDP_PASSWORD or start a persistent session with `uic session start --rdp --password-stdin` and use `uic session attach --name rdp`".into(),
        ));
    }

    let target = if !direct && !cli.no_session {
        if let Some(explicit) = &cli.session {
            if !session::ping_session(explicit).await {
                return Err(UicError::Browser(format!(
                    "session '{explicit}' is not running; start it with `uic session start --name {explicit}`"
                )));
            }
            Some(ShellTarget::Remote(explicit.clone()))
        } else if use_vnc && session::ping_session(DEFAULT_VNC_SESSION).await {
            Some(ShellTarget::Remote(DEFAULT_VNC_SESSION.to_string()))
        } else if use_rdp && session::ping_session(DEFAULT_RDP_SESSION).await {
            Some(ShellTarget::Remote(DEFAULT_RDP_SESSION.to_string()))
        } else if !use_vnc
            && !use_rdp
            && !sources.explicit_browser_cli
            && session::ping_session(DEFAULT_BROWSER_SESSION).await
        {
            Some(ShellTarget::Remote(DEFAULT_BROWSER_SESSION.to_string()))
        } else {
            None
        }
    } else {
        None
    };

    let target = match target {
        Some(t) => t,
        None => {
            if use_vnc {
                let client = VncClient::connect(&vnc_url, host.as_deref()).await?;
                let backend = SessionBackend::Vnc {
                    client,
                    vnc_url,
                    host,
                    default_min_confidence: cli.min_confidence,
                };
                let meta = backend.metadata("shell-vnc", PathBuf::new(), PathBuf::new(), 0);
                ShellTarget::Local {
                    backend: Box::new(backend),
                    meta,
                }
            } else if use_rdp {
                let rdp_cfg = build_rdp_config(&rdp_args, cli.connect_timeout_ms)?;
                let client = RdpClient::connect(rdp_cfg).await?;
                let backend = SessionBackend::Rdp {
                    client,
                    default_min_confidence: cli.min_confidence,
                };
                let meta = backend.metadata("shell-rdp", PathBuf::new(), PathBuf::new(), 0);
                ShellTarget::Local {
                    backend: Box::new(backend),
                    meta,
                }
            } else {
                let browser_cfg = build_browser_config(&cli);
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
                let printer = tokio::spawn(async move {
                    while let Some(msg) = rx.recv().await {
                        eprintln!("{msg}");
                    }
                });
                let browser =
                    BrowserHandle::connect_or_launch_with_status(browser_cfg, Some(tx)).await;
                printer.abort();
                let browser = browser?;
                if let Some(u) = &cli.url {
                    browser.cdp.navigate(u).await?;
                }
                let backend = SessionBackend::Browser {
                    browser: Box::new(browser),
                    default_task_config: TaskConfig {
                        min_confidence: cli.min_confidence,
                        ..Default::default()
                    },
                };
                let meta = backend.metadata("shell", PathBuf::new(), PathBuf::new(), 0);
                ShellTarget::Local {
                    backend: Box::new(backend),
                    meta,
                }
            }
        }
    };

    run_shell_loop(target, jsonl, min_conf_override, as_json).await
}

async fn run_shell_loop(
    mut target: ShellTarget,
    jsonl: bool,
    min_conf_override: Option<f64>,
    as_json: bool,
) -> uic::Result<()> {
    let interactive = !jsonl && std::io::stdin().is_terminal();
    let mut reader = BufReader::new(tokio::io::stdin());
    let mut line = String::new();
    let mut had_error = false;

    if interactive {
        eprintln!("uic interactive session (type `help` for commands, `exit` to quit)");
    }

    loop {
        if interactive {
            eprint!("uic> ");
            let _ = std::io::stderr().flush();
        }
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if jsonl {
            let env: SessionEnvelope = match serde_json::from_str::<SessionEnvelope>(trimmed) {
                Ok(mut e) => {
                    if e.decisions_api_key.is_none() {
                        e.decisions_api_key = std::env::var("GEMINI_API_KEY")
                            .ok()
                            .filter(|s| !s.is_empty());
                    }
                    if e.decisions_endpoint.is_none() {
                        e.decisions_endpoint = std::env::var("UIC_DECISIONS_URL")
                            .ok()
                            .filter(|s| !s.is_empty());
                    }
                    if e.min_confidence.is_none() {
                        e.min_confidence = min_conf_override;
                    }
                    e
                }
                Err(_) => match serde_json::from_str::<SessionRequest>(trimmed) {
                    Ok(req) => {
                        let mut e = SessionEnvelope::from_env(req);
                        e.min_confidence = min_conf_override;
                        e
                    }
                    Err(err) => {
                        let resp = SessionResponse::err(UicError::Config(format!(
                            "invalid JSONL request: {err}"
                        )));
                        println!("{}", serde_json::to_string(&resp).unwrap());
                        let _ = std::io::stdout().flush();
                        continue;
                    }
                },
            };

            let is_stop = matches!(env.request, SessionRequest::Stop);
            let resp = execute_shell_envelope(&mut target, env).await;
            println!("{}", serde_json::to_string(&resp).unwrap());
            let _ = std::io::stdout().flush();
            if is_stop {
                break;
            }
            continue;
        }

        let words = match session::parse_shell_words(trimmed) {
            Ok(w) => w,
            Err(e) => {
                eprintln!("error: {e}");
                had_error = true;
                continue;
            }
        };
        if words.is_empty() {
            continue;
        }
        match words[0].as_str() {
            "exit" | "quit" | "q" => break,
            "help" | "?" => {
                eprintln!(
                    "Commands: open <url>, click <target>, type <target> <text> [--no-clear] [--submit], \
                     select <target> <option>, scroll [delta_y], key <key>, assert <cond>, \
                     wait-for <cond>, choose <q> -o k=v, inspect [--screenshot-out path], \
                     screenshot -o <path> [--annotate], eval <js>, run <recipe>, \
                     tabs, tab new|select|close, vnc <action>, \
                     rdp <screenshot|click|click-xy|move|drag|scroll|type|key|resize|assert|choose|share|clipboard|download|upload>, \
                     status, exit"
                );
                continue;
            }
            _ => {}
        }

        let parsed = match ShellLine::try_parse_from(&words) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("{e}");
                had_error = true;
                continue;
            }
        };

        let is_inspect = matches!(parsed.cmd, ShellCommands::Inspect { .. });
        let is_tabs = matches!(parsed.cmd, ShellCommands::Tabs);
        let req_res: uic::Result<SessionRequest> = match parsed.cmd {
            ShellCommands::Status => Ok(SessionRequest::Status),
            ShellCommands::Open { url } => Ok(SessionRequest::Open { url }),
            ShellCommands::Click { target } => Ok(SessionRequest::Click { target }),
            ShellCommands::Type {
                target,
                text,
                no_clear,
                submit,
            } => Ok(SessionRequest::Type {
                target,
                text,
                clear: !no_clear,
                submit,
            }),
            ShellCommands::Select { target, option } => {
                Ok(SessionRequest::Select { target, option })
            }
            ShellCommands::Scroll { delta_y } => Ok(SessionRequest::Scroll { delta_y }),
            ShellCommands::Key { key } => Ok(SessionRequest::Key { key }),
            ShellCommands::Assert { condition } => Ok(SessionRequest::Assert { condition }),
            ShellCommands::WaitFor {
                condition,
                timeout_ms,
                poll_ms,
            } => Ok(SessionRequest::WaitFor {
                condition,
                timeout_ms,
                poll_ms,
            }),
            ShellCommands::Choose { question, options } => Ok(SessionRequest::Choose {
                question,
                criteria: parse_criteria(options),
            }),
            ShellCommands::Run { recipe } => {
                Recipe::from_file(&recipe).map(|r| SessionRequest::RunRecipe { recipe: r })
            }
            ShellCommands::Inspect { screenshot_out } => Ok(SessionRequest::Inspect {
                screenshot_out: screenshot_out.map(resolve_client_path),
            }),
            ShellCommands::Screenshot {
                out,
                annotate,
                quality,
            } => Ok(SessionRequest::Screenshot {
                out: resolve_client_path(out),
                annotate,
                quality,
            }),
            ShellCommands::Eval { expression } => Ok(SessionRequest::Eval { expression }),
            ShellCommands::Tabs => Ok(SessionRequest::Tabs),
            ShellCommands::Tab { action } => Ok(match action {
                TabCommands::New { url } => SessionRequest::TabNew { url },
                TabCommands::Select { selector } => SessionRequest::TabSelect { selector },
                TabCommands::Close { selector } => SessionRequest::TabClose { selector },
            }),
            ShellCommands::Vnc { action } => vnc_command_to_request(action),
            ShellCommands::Rdp { action } => rdp_command_to_request(action),
        };

        let req = match req_res {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: {e}");
                had_error = true;
                continue;
            }
        };

        let mut env = SessionEnvelope::from_env(req);
        env.min_confidence = min_conf_override;
        let resp = execute_shell_envelope(&mut target, env).await;
        if let Err(e) = render_response(resp, is_inspect, is_tabs, as_json) {
            eprintln!("error: {e}");
            had_error = true;
        }
        let _ = std::io::stdout().flush();
    }

    if !interactive && !jsonl && had_error {
        return Err(UicError::Config(
            "one or more shell commands failed".into(),
        ));
    }
    Ok(())
}

async fn execute_shell_envelope(
    target: &mut ShellTarget,
    env: SessionEnvelope,
) -> SessionResponse {
    match target {
        ShellTarget::Remote(name) => match session::send_request(name, env).await {
            Ok(resp) => resp,
            Err(e) => SessionResponse::err(e),
        },
        ShellTarget::Local { backend, meta } => backend.execute(env, meta).await,
    }
}

fn render_response(
    resp: SessionResponse,
    is_inspect: bool,
    is_tabs: bool,
    as_json: bool,
) -> uic::Result<()> {
    if let Some(data) = &resp.data {
        if is_inspect && !as_json {
            if let Ok(snap) = serde_json::from_value::<PageSnapshot>(data.clone()) {
                println!(
                    "URL: {} ({} actionable elements)",
                    snap.url,
                    snap.elements.len()
                );
                for el in &snap.elements {
                    println!("  {}", el.describe());
                }
            } else {
                print_result(data, as_json);
            }
        } else if is_tabs && !as_json {
            if let Ok(tabs) = serde_json::from_value::<Vec<PageTarget>>(data.clone()) {
                for t in &tabs {
                    let marker = if t.active { "*" } else { " " };
                    println!(
                        "{marker} [{}] {} — {} ({})",
                        t.index, t.target_id, t.title, t.url
                    );
                }
            } else {
                print_result(data, as_json);
            }
        } else {
            print_result(data, as_json);
        }
    }

    if !resp.ok {
        return Err(resp
            .error
            .map(|e| e.into_uic_error())
            .unwrap_or_else(|| UicError::Browser("session command failed".into())));
    }
    Ok(())
}

fn print_session_status_human(s: &SessionStatus) {
    let kind = match s.metadata.kind {
        session::SessionKind::Browser => "browser",
        session::SessionKind::Vnc => "vnc",
        session::SessionKind::Rdp => "rdp",
    };
    let owner = if s.metadata.owns_browser {
        "managed"
    } else {
        "attached"
    };
    println!(
        "session={} kind={} ({}) pid={} uptime={}s endpoint={}",
        s.metadata.name, kind, owner, s.metadata.pid, s.uptime_secs, s.metadata.endpoint
    );
    if let Some(url) = &s.current_url {
        let title = s.current_title.as_deref().unwrap_or("");
        let tabs = s
            .tab_count
            .map(|n| format!(" tabs={n}"))
            .unwrap_or_default();
        println!("  page=\"{title}\" url={url}{tabs}");
    }
    if let Some(vn) = &s.vnc_name {
        println!(
            "  vnc=\"{}\" {}x{}",
            vn,
            s.vnc_width.unwrap_or(0),
            s.vnc_height.unwrap_or(0)
        );
    }
    if let Some(rw) = s.rdp_width {
        let user = s
            .rdp_username
            .as_deref()
            .map(|u| format!(" user={u}"))
            .unwrap_or_default();
        println!("  rdp={}x{}{user}", rw, s.rdp_height.unwrap_or(0));
    }
    for sh in &s.rdp_shares {
        println!(
            "  share={} ({}) -> {} [{:?}]",
            sh.name, sh.unc_path, sh.local_path, sh.status
        );
    }
    println!(
        "  socket={} log={}",
        s.metadata.socket_path.display(),
        s.metadata.log_path.display()
    );
}

fn print_result<T: serde::Serialize>(val: &T, as_json: bool) {
    if as_json {
        println!("{}", serde_json::to_string_pretty(val).unwrap());
    } else {
        println!("{}", serde_json::to_string(val).unwrap());
    }
}

async fn run_olo_cli(cli: Cli) -> uic::Result<()> {
    let as_json = cli.json;
    let Commands::Olo { olo_socket, action } = cli.command else {
        unreachable!();
    };
    let client = OloClient::discover(olo_socket.as_deref())?;

    match action {
        OloCommands::Windows => {
            let wins = client.list_windows().await?;
            if as_json {
                print_result(&wins, true);
            } else if wins.is_empty() {
                println!("no open windows");
            } else {
                for w in &wins {
                    let flags = [
                        w.focused.then_some("focused"),
                        w.minimized.then_some("minimized"),
                        w.zoomed.then_some("zoomed"),
                    ]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(",");
                    let flag_str = if flags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{flags}]")
                    };
                    println!(
                        "#{} ({}) \"{}\"{flag_str}",
                        w.id, w.app_id, w.title
                    );
                }
            }
        }
        OloCommands::Focus { window } => {
            let win = if let Ok(id) = window.parse::<u64>() {
                client.resolve_window(Some(id), None).await?
            } else {
                client.resolve_window(None, Some(&window)).await?
            }
            .ok_or_else(|| UicError::TargetNotFound(format!("window '{window}' not found")))?;
            client.activate(win.id).await?;
            print_result(&serde_json::json!({"ok": true, "window": win}), as_json);
        }
        OloCommands::Close { id } => {
            client.close(id).await?;
            print_result(&serde_json::json!({"ok": true, "closed": id}), as_json);
        }
        OloCommands::Minimize { id } => {
            client.minimize(id).await?;
            print_result(&serde_json::json!({"ok": true, "minimized": id}), as_json);
        }
        OloCommands::Zoom { id } => {
            client.zoom(id).await?;
            print_result(&serde_json::json!({"ok": true, "zoomed": id}), as_json);
        }
        OloCommands::Place {
            id,
            x,
            y,
            width,
            height,
        } => {
            client.place(id, x, y, width, height).await?;
            print_result(
                &serde_json::json!({"ok": true, "id": id, "x": x, "y": y, "width": width, "height": height}),
                as_json,
            );
        }
        OloCommands::Tile { app_id } => {
            client.tile_app(&app_id).await?;
            print_result(&serde_json::json!({"ok": true, "tiled": app_id}), as_json);
        }
        OloCommands::Tree { window, all } => {
            if all {
                let all_trees = client.all_native_trees().await?;
                if as_json {
                    print_result(&all_trees, true);
                } else {
                    for (pid, tree) in &all_trees {
                        println!("[pid {pid}]\n{}", olo::format_tree_outline(std::slice::from_ref(tree)));
                    }
                }
            } else {
                let win = client
                    .resolve_window(window, None)
                    .await?
                    .ok_or_else(|| UicError::TargetNotFound("no target window found".into()))?;
                let trees = client.window_trees(&win).await?;
                if as_json {
                    print_result(&serde_json::json!({"window": win, "trees": trees}), true);
                } else if trees.is_empty() {
                    println!(
                        "window #{} ({}) has no native Olo AccessKit tree",
                        win.id, win.app_id
                    );
                } else {
                    println!("{}", olo::format_tree_outline(&trees));
                }
            }
        }
        OloCommands::Menus { window } => {
            let win = client
                .resolve_window(window, None)
                .await?
                .ok_or_else(|| UicError::TargetNotFound("no target window found".into()))?;
            let menus = client.menus(&win).await?;
            if as_json {
                print_result(&menus, true);
            } else {
                for e in &menus.entries {
                    let path = if e.path.is_empty() {
                        e.label.clone()
                    } else {
                        format!("{} > {}", e.path.join(" > "), e.label)
                    };
                    let keys = e
                        .keys
                        .as_deref()
                        .map(|k| format!("  ({k})"))
                        .unwrap_or_default();
                    let dis = if e.enabled { "" } else { " [disabled]" };
                    println!("{path}  [{}]{keys}{dis}", e.command);
                }
            }
        }
        OloCommands::Invoke {
            command,
            window,
            no_settle,
        } => {
            let win = client
                .resolve_window(window, None)
                .await?
                .ok_or_else(|| UicError::TargetNotFound("no target window found".into()))?;
            let out = client.invoke_menu(&win, &command, !no_settle).await?;
            print_result(&out, as_json);
        }
        OloCommands::Screenshot {
            out,
            window,
            annotate,
            quality,
        } => {
            let bytes = if annotate {
                let win = client
                    .resolve_window(window, None)
                    .await?
                    .ok_or_else(|| UicError::TargetNotFound("no target window found".into()))?;
                let trees = client.window_trees(&win).await?;
                let elements = olo::trees_to_actionable(&win, &trees, window.is_none());
                let (raw_jpeg, img_w, img_h) = client.screenshot_jpeg(window, quality).await?;
                let (vw, vh) = if window.is_some() {
                    let fw = win
                        .frame
                        .as_ref()
                        .map(|f| f.width as f64)
                        .filter(|&v| v > 0.0)
                        .unwrap_or(img_w as f64);
                    let fh = win
                        .frame
                        .as_ref()
                        .map(|f| f.height as f64)
                        .filter(|&v| v > 0.0)
                        .unwrap_or(img_h as f64);
                    (fw, fh)
                } else {
                    let scale = client
                        .outputs()
                        .await
                        .ok()
                        .and_then(|o| o.first().map(|x| x.scale))
                        .filter(|&s| s > 0.0)
                        .unwrap_or(1.0);
                    (img_w as f64 / scale, img_h as f64 / scale)
                };
                uic::vision::annotate_screenshot_jpeg(&raw_jpeg, &elements, vw, vh, quality)?
            } else {
                let ext = out
                    .extension()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if ext == "jpg" || ext == "jpeg" {
                    client.screenshot_jpeg(window, quality).await?.0
                } else {
                    client.screenshot_png(window).await?
                }
            };
            tokio::fs::write(&out, &bytes)
                .await
                .map_err(|e| UicError::Olo(format!("failed to write {}: {e}", out.display())))?;
            print_result(
                &serde_json::json!({"ok": true, "path": out, "bytes": bytes.len(), "annotated": annotate}),
                as_json,
            );
        }
        OloCommands::Click {
            target,
            window,
            role,
            name,
            index,
            right,
            double,
            annotate_out,
            no_settle,
        } => {
            if role.is_some() || name.is_some() {
                let win = client
                    .resolve_window(window, None)
                    .await?
                    .ok_or_else(|| UicError::TargetNotFound("no target window found".into()))?;
                let out = client
                    .click_node(
                        &win,
                        role.as_deref(),
                        name.as_deref(),
                        index,
                        right,
                        double,
                        !no_settle,
                    )
                    .await?;
                print_result(&out, as_json);
            } else if let Some(target_desc) = target {
                let decisions = DecisionsClient::from_env()?;
                let out = client
                    .click_target(
                        &decisions,
                        &target_desc,
                        window,
                        right,
                        double,
                        !no_settle,
                        annotate_out.as_deref(),
                    )
                    .await?;
                print_result(&out, as_json);
            } else {
                return Err(UicError::Config(
                    "provide either a natural-language <TARGET> or --role/--name".into(),
                ));
            }
        }
        OloCommands::ClickXy {
            x,
            y,
            right,
            double,
            no_settle,
        } => {
            client.click_xy(x, y, right, double).await?;
            let settled = if !no_settle {
                client
                    .wait_settled(Duration::from_millis(250), Duration::from_secs(2))
                    .await
            } else {
                false
            };
            print_result(
                &serde_json::json!({"ok": true, "x": x, "y": y, "settled": settled}),
                as_json,
            );
        }
        OloCommands::Type {
            text,
            text_stdin,
            submit,
            no_settle,
        } => {
            let value = read_text_or_stdin(text, text_stdin)?;
            client.insert_text(&value).await?;
            if submit {
                client.press_key_chord("Enter").await?;
            }
            let settled = if !no_settle {
                client
                    .wait_settled(Duration::from_millis(250), Duration::from_secs(2))
                    .await
            } else {
                false
            };
            print_result(
                &serde_json::json!({"ok": true, "chars": value.chars().count(), "submitted": submit, "settled": settled}),
                as_json,
            );
        }
        OloCommands::Key { chord, no_settle } => {
            client.press_key_chord(&chord).await?;
            let settled = if !no_settle {
                client
                    .wait_settled(Duration::from_millis(250), Duration::from_secs(2))
                    .await
            } else {
                false
            };
            print_result(
                &serde_json::json!({"ok": true, "chord": chord, "settled": settled}),
                as_json,
            );
        }
        OloCommands::WaitSettled { quiet_ms, max_ms } => {
            let settled = client
                .wait_settled(
                    Duration::from_millis(quiet_ms),
                    Duration::from_millis(max_ms),
                )
                .await;
            print_result(&serde_json::json!({"settled": settled}), as_json);
        }
        OloCommands::Assert { condition, window } => {
            let decisions = DecisionsClient::from_env()?;
            let out = client.assert_condition(&decisions, &condition, window).await?;
            print_result(&out, as_json);
            if !out.passed {
                std::process::exit(2);
            }
        }
        OloCommands::Choose {
            question,
            options,
            window,
        } => {
            let decisions = DecisionsClient::from_env()?;
            let map = parse_criteria(options);
            let out = client.choose(&decisions, &question, map, window).await?;
            print_result(&out, as_json);
        }
    }

    Ok(())
}
