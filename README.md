# `uic` — Fast, Session-Based, Resilient UI Control CLI

A minimal, pure-Rust CLI and library for controlling a local **Chrome** browser (via CDP), a native **[Olo Desktop](https://olo-desktop.com/)** session (via local Wayland compositor IPC & AccessKit widget trees), or any remote desktop (via **RDP** with TLS + NLA/CredSSP or **VNC/RFB 3.8**) using the **Gemini Decisions API (`gemini-decision-1`)**.

For AI coding agents: see [llms.txt](llms.txt) for a complete, machine-friendly CLI, JSONL, recipe, and IPC reference.

## Why `gemini-decision-1`?
- **Speed (~150–250ms):** Single forward pass, **0 output tokens**, no JSON generation or prose parsing.
- **UI-Change Resilience:** Zero hardcoded CSS/XPath selectors. Every step extracts live visible actionable DOM + Shadow DOM + iframe elements, overlays Set-of-Mark badges `[1]..[N]` in-memory onto a JPEG screenshot (zero DOM mutation), and evaluates `target` (`choice`) + `blocked` (`noul`) in one request.
- **Session-First Architecture:** Keeps a **single persistent browser-level CDP WebSocket** (or VNC/RDP connection) alive across CLI calls via a lightweight local Unix-socket daemon (`uic session start`) or interactive/JSONL shell (`uic shell`). Works cleanly with Chrome's `chrome://inspect/#remote-debugging` toggle (which returns 404 on `/json/list` and prompts on every new WebSocket connection) with **only one approval prompt per session**.
- **Calibrated Confidence:** Low-confidence decisions automatically escalate fidelity, scroll, dismiss blocking modals, or fail cleanly rather than mis-clicking.
- **Pure Rust Dependencies:** Zero native C/OpenSSL library dependencies, zero Node/Python runtimes — only standard crates from crates.io.

## Quickstart

```bash
export GEMINI_API_KEY="your-key"
cargo build --release
```

### 1. Session Mode (Recommended — works with `chrome://inspect/#remote-debugging`)

Enable remote debugging in your running Chrome at `chrome://inspect/#remote-debugging`, then start a persistent `uic` session:

```bash
# Attach via Chrome's DevToolsActivePort browser WebSocket (triggers Chrome's "Allow" prompt ONCE)
./target/release/uic session start --auto-connect

# Or start a managed headless/Xvfb Chrome session
./target/release/uic session start --url https://app.example.com

# Or attach to a classic --remote-debugging-port Chrome (or explicit ws://.../devtools/browser/...)
./target/release/uic session start --cdp-url http://127.0.0.1:9222

# Subsequent commands automatically reuse the active "default" session over a single WebSocket:
./target/release/uic open https://app.example.com
./target/release/uic inspect --screenshot-out /tmp/annotated.jpg
./target/release/uic click "Sign In button"
./target/release/uic type "Email input" "ada@example.com" --submit
./target/release/uic assert "User dashboard is visible"
./target/release/uic screenshot -o /tmp/page.jpg --annotate
./target/release/uic eval "document.title"

# Manage tabs over the SAME WebSocket (zero additional Chrome prompts):
./target/release/uic tabs
./target/release/uic tab new https://example.com
./target/release/uic tab select 1
./target/release/uic tab close 2

# Inspect or stop sessions (stopping an attached session leaves your Chrome running):
./target/release/uic session status
./target/release/uic session list
./target/release/uic session stop
```

Multiple named sessions are supported via `--name` / `--session` (or `UIC_SESSION`):

```bash
./target/release/uic session start --name work --auto-connect
./target/release/uic --session work tabs
./target/release/uic session stop --name work
```

### 2. Interactive / Piped Single-Process Shell (`uic shell`)

```bash
# Interactive REPL (reuses an active session daemon, or add --direct to hold a single in-process connection)
./target/release/uic shell --direct --auto-connect

# Machine-readable JSON Lines (stdin -> stdout) over one persistent connection
printf '{"op":"open","url":"https://example.com"}\n{"op":"eval","expression":"document.title"}\n' \
  | ./target/release/uic shell --jsonl --direct --auto-connect
```

### 3. Persistent VNC & RDP Sessions (and One-Shot Mode)

```bash
# Persistent VNC session (holds one TCP/WebSocket RFB 3.8 connection across calls)
./target/release/uic session start --vnc --vnc-url vnc://127.0.0.1:5900
./target/release/uic vnc screenshot -o /tmp/desktop.jpg
./target/release/uic vnc click "System Settings icon"
./target/release/uic vnc type "hello" --clear --submit
./target/release/uic session stop --name vnc

# Persistent RDP session (TLS + NLA/CredSSP via IronRDP; password piped over stdin, never in argv/logs)
# Optional repeatable --share-dir [NAME=]PATH redirects local folders as \\tsclient\<name>
printf '%s' "$RDP_PASSWORD" | ./target/release/uic session start --rdp \
  --rdp-url rdp://10.0.0.5:3389 -u alice --password-stdin --width 1280 --height 720 \
  --share-dir transfer=/tmp/rdp-transfer
./target/release/uic rdp screenshot -o /tmp/windows.png
./target/release/uic rdp click "Start button"
./target/release/uic rdp click-xy 640 360 --right
./target/release/uic rdp drag 100 100 400 300
./target/release/uic rdp scroll 3 --x 640 --y 360
./target/release/uic rdp type "hello world" --clear --submit
./target/release/uic rdp key Win+R
./target/release/uic rdp resize 1920 1080
./target/release/uic rdp assert "Notepad window is open"

# RDP file transfer & clipboard controls (RDPDR \\tsclient\<name> + CLIPRDR)
./target/release/uic rdp share list
./target/release/uic rdp share add /tmp/inbox --name inbox
./target/release/uic rdp share remove inbox
./target/release/uic rdp clipboard get
./target/release/uic rdp clipboard set "copied text"
./target/release/uic rdp clipboard files
./target/release/uic rdp clipboard download -o /tmp/from-remote
./target/release/uic rdp clipboard stage /tmp/report.pdf
./target/release/uic rdp download 'C:\Users\alice\Documents\report.xlsx' -o /tmp/report.xlsx
./target/release/uic rdp upload /tmp/report.pdf 'C:\Users\alice\Desktop'
./target/release/uic session stop --name rdp

# One-shot mode still works anytime (pass --no-session to bypass an active default session)
./target/release/uic --no-session --url https://example.com inspect
./target/release/uic run workflow.yaml --json
```

### 4. Native Olo Desktop Mode (`uic olo`)

When running on or alongside [Olo Desktop](https://olo-desktop.com/), `uic olo` speaks directly to Olo's local Unix sockets (`olo-wayland-*.sock` and `olo-menus-<pid>.sock`) — no VNC round-trip and no pixel guessing:

- **Compositor IPC:** Window management (`windows`, `focus`, `close`, `minimize`, `zoom`, `place`, `tile`), compositor screenshots, Unicode `InsertText`, evdev key chords, and occlusion-safe window-scoped clicks (`MoveOn` + `ButtonOn`).
- **Two-Reader Widget Tree + Set-of-Mark:** Reads live AccessKit widget trees for deterministic 0ms targeting (`--role` / `--name`), or overlays Set-of-Mark badges `[1]..[N]` for natural-language `gemini-decision-1` clicks (falling back to a 2-stage visual grid for non-Olo windows).
- **Direct Menu-Bar Invocation:** Lists and invokes app menu commands (`menus` / `invoke`) without opening cascading dropdowns.
- **Event-Driven Settle Detection:** Subscribes to Olo's `Painted` / `Windows` / `Focus` events (`wait-settled`) instead of fixed sleeps.

![Olo Desktop mode demo](docs/olo-demo.gif)

```bash
# Auto-discovers $UIC_OLO_SOCKET, $OLO_SOCKET, or $XDG_RUNTIME_DIR/{olo-vnc/,}olo-wayland-*.sock
./target/release/uic olo windows
./target/release/uic olo tree
./target/release/uic olo screenshot --window 2 --annotate -o /tmp/olo-som.jpg

# Deterministic 0ms widget click (no LLM call)
./target/release/uic olo type "1000/120"
./target/release/uic olo click --role Button --name "="

# Natural-language Set-of-Mark click via Gemini Decisions API
./target/release/uic olo click "square root button"

# Direct menu-bar command invocation & settle wait
./target/release/uic olo menus
./target/release/uic olo invoke "Scientific Keypad"
./target/release/uic olo wait-settled
```

### Example Recipe (`workflow.yaml`)
```yaml
name: login-flow
steps:
  - action: open
    url: https://app.example.com/login
  - action: type
    target: Work Email input
    text: ada@example.com
  - action: click
    target: Sign In button
  - action: assert
    condition: Welcome banner is visible
```

## Configuration

| Environment Variable | Description |
| --- | --- |
| `GEMINI_API_KEY` | API key for the Gemini Decisions API |
| `UIC_DECISIONS_URL` | Optional custom Decisions API endpoint |
| `UIC_SESSION` | Default named persistent session to target |
| `UIC_SESSION_DIR` | Override directory for session Unix sockets & logs (default: `$XDG_RUNTIME_DIR/uic`) |
| `UIC_CDP_URL` | Default Chrome DevTools endpoint (`ws://...`, `http://127.0.0.1:9222`, or `DevToolsActivePort` path) |
| `UIC_CHROME_PATH` | Explicit path to the Chrome executable |
| `UIC_VNC_URL` | Default VNC endpoint (`vnc://host:port` or `ws://...`) |
| `UIC_VNC_HOST` | Optional `host` query parameter for WebSocket VNC proxies |
| `UIC_RDP_URL` | Default RDP endpoint (`rdp://host:port` or `host:port`) |
| `UIC_RDP_USERNAME` | Default RDP username (supports `DOMAIN\user` or `user@domain.com`) |
| `UIC_RDP_PASSWORD` | Default RDP password (prefer `--password-stdin` when starting sessions) |
| `UIC_RDP_DOMAIN` | Optional RDP Windows/AD domain |
| `UIC_RDP_WIDTH` / `UIC_RDP_HEIGHT` | Default RDP desktop dimensions (default: `1280` x `720`) |
| `UIC_RDP_SECURITY` | RDP security protocol: `auto` (NLA with TLS fallback), `nla`, or `tls` |
| `UIC_RDP_STRICT_TLS` | Enforce strict TLS certificate chain & hostname verification (`true`/`false`) |
| `UIC_OLO_SOCKET` | Optional explicit path to Olo compositor socket (`olo-wayland-*.sock`) |

## Integration Tests

```bash
# Fast deterministic tests (unit tests, real Chrome + CDP + DOM/Vision + Mock Decisions API,
# persistent browser/VNC/RDP sessions, TLS+NLA CredSSP RDP server, 404 /json/list single-WS proxy,
# tab management, and JSONL shell)
cargo test

# Live E2E tests against real gemini-decision-1 (includes UI drift + latency breakdown)
cargo test --test integration_live -- --ignored --nocapture
```

## License

MIT
