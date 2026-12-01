mod common;

use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};

use common::{MockDecisionsServer, TestFixtureServer};

const UIC_BIN: &str = env!("CARGO_BIN_EXE_uic");

struct ChromeChildGuard {
    child: Child,
    _temp: TempDir,
}

impl Drop for ChromeChildGuard {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

async fn launch_test_chrome() -> (ChromeChildGuard, u16, String) {
    let temp = TempDir::new().unwrap();
    let profile_dir = temp.path().to_path_buf();
    let chrome_bin = std::env::var("UIC_CHROME_PATH")
        .unwrap_or_else(|_| "/usr/bin/google-chrome".to_string());

    let mut child = Command::new(&chrome_bin)
        .arg("--remote-debugging-port=0")
        .arg(format!("--user-data-dir={}", profile_dir.display()))
        .arg("--no-first-run")
        .arg("--no-default-browser-check")
        .arg("--no-sandbox")
        .arg("--disable-gpu-sandbox")
        .arg("--password-store=basic")
        .arg("--use-mock-keychain")
        .arg("--headless=new")
        .arg("--window-size=1280,900")
        .arg("about:blank")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn test chrome");

    let port_file = profile_dir.join("DevToolsActivePort");
    let deadline = Instant::now() + Duration::from_secs(12);
    let (port, ws_path) = loop {
        if let Ok(Some(st)) = child.try_wait() {
            panic!("test chrome exited early: {st}");
        }
        if let Ok(contents) = tokio::fs::read_to_string(&port_file).await {
            if let Some(dp) = uic::browser::parse_devtools_active_port(&contents) {
                if let Some(path) = dp.ws_path {
                    break (dp.port, path);
                }
            }
        }
        assert!(Instant::now() < deadline, "timed out waiting for DevToolsActivePort");
        tokio::time::sleep(Duration::from_millis(30)).await;
    };

    (
        ChromeChildGuard { child, _temp: temp },
        port,
        ws_path,
    )
}

/// Simulates Chrome's `chrome://inspect/#remote-debugging` mode:
/// - Returns HTTP 404 Not Found on `/json/list` and `/json/version`
/// - Accepts WebSocket connections on the browser path (`/devtools/browser/...`)
///   and proxies raw bytes to the upstream Chrome DevTools socket
/// - Counts total WebSocket upgrade connections so tests can assert exactly 1 WS connection
struct RemoteDebugging404Proxy {
    port: u16,
    ws_connections: Arc<AtomicUsize>,
    json_404_hits: Arc<AtomicUsize>,
    _handle: tokio::task::JoinHandle<()>,
}

impl RemoteDebugging404Proxy {
    async fn start(upstream_port: u16) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let ws_connections = Arc::new(AtomicUsize::new(0));
        let json_404_hits = Arc::new(AtomicUsize::new(0));

        let ws_c = Arc::clone(&ws_connections);
        let hits_c = Arc::clone(&json_404_hits);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                let ws_c = Arc::clone(&ws_c);
                let hits_c = Arc::clone(&hits_c);
                tokio::spawn(async move {
                    let mut buf = Vec::with_capacity(4096);
                    let mut tmp = [0u8; 2048];
                    let header_end = loop {
                        let Ok(n) = client.read(&mut tmp).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        buf.extend_from_slice(&tmp[..n]);
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            break pos + 4;
                        }
                        if buf.len() > 32768 {
                            return;
                        }
                    };

                    let header_str = String::from_utf8_lossy(&buf[..header_end]);
                    let first_line = header_str.lines().next().unwrap_or("");
                    let path = first_line.split_whitespace().nth(1).unwrap_or("/");

                    if path.starts_with("/json") {
                        hits_c.fetch_add(1, Ordering::SeqCst);
                        let body = "Not Found";
                        let resp = format!(
                            "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = client.write_all(resp.as_bytes()).await;
                        return;
                    }

                    // Browser WebSocket upgrade: rewrite Host header to upstream port & forward bidirectionally
                    ws_c.fetch_add(1, Ordering::SeqCst);
                    let Ok(mut upstream) =
                        TcpStream::connect(("127.0.0.1", upstream_port)).await
                    else {
                        return;
                    };

                    let mut rewritten = String::new();
                    for line in header_str[..header_end - 4].split("\r\n") {
                        if line.to_ascii_lowercase().starts_with("host:") {
                            rewritten.push_str(&format!("Host: 127.0.0.1:{upstream_port}\r\n"));
                        } else {
                            rewritten.push_str(line);
                            rewritten.push_str("\r\n");
                        }
                    }
                    rewritten.push_str("\r\n");

                    if upstream.write_all(rewritten.as_bytes()).await.is_err() {
                        return;
                    }
                    if header_end < buf.len()
                        && upstream.write_all(&buf[header_end..]).await.is_err()
                    {
                        return;
                    }

                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });

        Self {
            port,
            ws_connections,
            json_404_hits,
            _handle: handle,
        }
    }
}

async fn run_uic(
    session_dir: &Path,
    decisions_endpoint: &str,
    extra_env: &[(&str, &str)],
    args: &[&str],
) -> (i32, String, String) {
    let mut cmd = Command::new(UIC_BIN);
    cmd.args(args)
        .env("UIC_SESSION_DIR", session_dir)
        .env("UIC_DECISIONS_URL", decisions_endpoint)
        .env("GEMINI_API_KEY", "test-key")
        .env_remove("UIC_CDP_URL")
        .env_remove("UIC_SESSION")
        .env_remove("UIC_VNC_URL")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    for (k, v) in extra_env {
        cmd.env(k, v);
    }

    let out = tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("uic CLI command timed out")
        .expect("failed to execute uic binary");

    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[tokio::test]
async fn test_remote_debugging_404_single_ws_persistent_session() {
    let fixtures = TestFixtureServer::start().await;
    let mock = MockDecisionsServer::start().await;
    let (mut chrome_guard, chrome_port, ws_path) = launch_test_chrome().await;
    let proxy = RemoteDebugging404Proxy::start(chrome_port).await;

    let fake_profile = TempDir::new().unwrap();
    let session_dir = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap();

    // Write DevToolsActivePort pointing at our 404-on-/json/list proxy
    std::fs::write(
        fake_profile.path().join("DevToolsActivePort"),
        format!("{}\n{}\n", proxy.port, ws_path),
    )
    .unwrap();

    let fake_profile_str = fake_profile.path().to_str().unwrap();

    // 1. Start persistent session with --auto-connect (never hits /json/list)
    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &[
            "session",
            "start",
            "--auto-connect",
            "--user-data-dir",
            fake_profile_str,
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "session start failed: stdout={stdout} stderr={stderr}");
    let start_json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(start_json["name"], "default");
    assert_eq!(start_json["owns_browser"], false);
    assert_eq!(start_json["browser_level"], true);
    assert_eq!(proxy.ws_connections.load(Ordering::SeqCst), 1);
    assert_eq!(proxy.json_404_hits.load(Ordering::SeqCst), 0);

    // 2. Run a full multi-command workflow across separate CLI invocations — all reusing the SAME 1 WebSocket!
    let basic_url = format!("{}/basic", fixtures.base_url);
    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["open", &basic_url],
    )
    .await;
    assert_eq!(code, 0, "open failed: {stderr}");

    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["inspect", "--json"],
    )
    .await;
    assert_eq!(code, 0, "inspect failed: {stderr}");
    let snap: Value = serde_json::from_str(&stdout).unwrap();
    assert!(snap["elements"].as_array().unwrap().len() >= 4);

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["type", "Work Email input", "alex@example.com"],
    )
    .await;
    assert_eq!(code, 0, "type failed: {stderr}");

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["select", "Team Role dropdown", "Administrator"],
    )
    .await;
    assert_eq!(code, 0, "select failed: {stderr}");

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["click", "Remember this device checkbox"],
    )
    .await;
    assert_eq!(code, 0, "checkbox click failed: {stderr}");

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["click", "Save Profile button"],
    )
    .await;
    assert_eq!(code, 0, "save click failed: {stderr}");

    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["eval", "document.getElementById('status').textContent"],
    )
    .await;
    assert_eq!(code, 0, "eval failed: {stderr}");
    let eval_val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(
        eval_val["value"],
        "Saved: alex@example.com (admin, remember=true)"
    );

    // 3. Screenshot command (annotated JPEG)
    let shot_path = out_dir.path().join("annotated.jpg");
    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &[
            "screenshot",
            "-o",
            shot_path.to_str().unwrap(),
            "--annotate",
        ],
    )
    .await;
    assert_eq!(code, 0, "screenshot failed: {stderr}");
    let jpg = std::fs::read(&shot_path).unwrap();
    assert!(jpg.len() > 500 && jpg[0] == 0xFF && jpg[1] == 0xD8);

    // 4. Multi-tab operations over the SAME single WebSocket!
    let table_url = format!("{}/table", fixtures.base_url);
    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["tab", "new", &table_url, "--json"],
    )
    .await;
    assert_eq!(code, 0, "tab new failed: {stderr}");

    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["tabs", "--json"],
    )
    .await;
    assert_eq!(code, 0, "tabs failed: {stderr}");
    let tabs: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(tabs.len(), 2, "expected 2 tabs: {stdout}");

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["click", "Delete button for Bob Martinez"],
    )
    .await;
    assert_eq!(code, 0, "tab 2 click failed: {stderr}");

    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["eval", "document.getElementById('log').textContent"],
    )
    .await;
    assert_eq!(code, 0, "tab 2 eval failed: {stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["value"], "Deleted Bob");

    // Switch back to tab 1 by URL substring and verify state is preserved
    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["tab", "select", "/basic"],
    )
    .await;
    assert_eq!(code, 0, "tab select failed: {stderr}");

    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["eval", "document.getElementById('status').textContent"],
    )
    .await;
    assert_eq!(code, 0, "tab 1 eval failed: {stderr}");
    assert_eq!(
        serde_json::from_str::<Value>(&stdout).unwrap()["value"],
        "Saved: alex@example.com (admin, remember=true)"
    );

    // Close tab 2
    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["tab", "close", "/table"],
    )
    .await;
    assert_eq!(code, 0, "tab close failed: {stderr}");

    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["session", "status", "--json"],
    )
    .await;
    assert_eq!(code, 0, "session status failed: {stderr}");
    let status_json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(status_json["tab_count"], 1);
    assert!(status_json["current_url"].as_str().unwrap().ends_with("/basic"));

    // Verify UIC_CDP_URL env var does NOT hijack active default session
    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[("UIC_CDP_URL", "http://127.0.0.1:1")],
        &["eval", "1 + 41"],
    )
    .await;
    assert_eq!(code, 0, "env UIC_CDP_URL broke default session routing: {stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["value"], 42);

    // Stop session
    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["session", "stop", "--json"],
    )
    .await;
    assert_eq!(code, 0, "session stop failed: {stderr}");
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["stopped"], true);

    // CRITICAL: Across ALL 17+ CLI invocations, Chrome received ONLY 1 WebSocket connection!
    assert_eq!(
        proxy.ws_connections.load(Ordering::SeqCst),
        1,
        "expected exactly 1 WebSocket connection across the entire session"
    );

    // Attached Chrome must STILL be alive after `uic session stop`
    assert!(
        chrome_guard.child.try_wait().unwrap().is_none(),
        "stopping an attached session must not kill the user's Chrome"
    );

    // Bonus: Verify `--cdp-url http://127.0.0.1:<proxy_port>` ALSO recovers from 404 via DevToolsActivePort!
    let http_url = format!("http://127.0.0.1:{}", proxy.port);
    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &[
            "session",
            "start",
            "--cdp-url",
            &http_url,
            "--user-data-dir",
            fake_profile_str,
            "--json",
        ],
    )
    .await;
    assert_eq!(
        code, 0,
        "http:// 404 fallback to DevToolsActivePort failed: stdout={stdout} stderr={stderr}"
    );
    assert!(proxy.json_404_hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(proxy.ws_connections.load(Ordering::SeqCst), 2);

    let (code, _, _) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["session", "stop"],
    )
    .await;
    assert_eq!(code, 0);
}

#[tokio::test]
async fn test_managed_session_lifecycle_and_shell_jsonl() {
    let fixtures = TestFixtureServer::start().await;
    let mock = MockDecisionsServer::start().await;
    let session_dir = TempDir::new().unwrap();

    // 1. Start a managed headless Chrome session under a custom name
    let basic_url = format!("{}/basic", fixtures.base_url);
    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &[
            "session",
            "start",
            "--name",
            "ci",
            "--headless",
            "--url",
            &basic_url,
            "--json",
        ],
    )
    .await;
    assert_eq!(code, 0, "managed session start failed: {stderr}");
    let start_json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(start_json["name"], "ci");
    assert_eq!(start_json["owns_browser"], true);

    // 2. Starting same name without --replace must fail cleanly
    let (code, _, _) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["session", "start", "--name", "ci", "--headless"],
    )
    .await;
    assert_ne!(code, 0, "duplicate session start should fail without --replace");

    // 3. Failed assertion over session must exit non-zero AND still print AssertOutcome JSON
    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["--session", "ci", "assert", "Quantum Banana Unicorn Banner"],
    )
    .await;
    assert_ne!(code, 0, "failed assertion must exit non-zero");
    assert!(stderr.contains("assertion failed"), "stderr={stderr}");
    let assert_out: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(assert_out["passed"], false);

    // 4. Pipe JSONL commands into `uic shell --jsonl` attached to the running "ci" session
    let mut child = Command::new(UIC_BIN)
        .args(["--session", "ci", "shell", "--jsonl"])
        .env("UIC_SESSION_DIR", session_dir.path())
        .env("UIC_DECISIONS_URL", &mock.endpoint)
        .env("GEMINI_API_KEY", "test-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let jsonl_input = format!(
        "{{\"op\":\"eval\",\"expression\":\"document.title\"}}\n{{\"op\":\"tab_new\",\"url\":\"{}/table\"}}\n{{\"op\":\"tabs\"}}\n",
        fixtures.base_url
    );
    stdin.write_all(jsonl_input.as_bytes()).await.unwrap();
    drop(stdin);

    let out = tokio::time::timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "shell --jsonl failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["ok"], true);
    assert_eq!(lines[0]["data"]["value"], "Basic Form");
    assert_eq!(lines[1]["ok"], true);
    assert_eq!(lines[2]["ok"], true);
    assert_eq!(lines[2]["data"].as_array().unwrap().len(), 2);

    // 5. List sessions and stop --all
    let (code, stdout, _) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["session", "list", "--json"],
    )
    .await;
    assert_eq!(code, 0);
    let list: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "ci");

    let (code, stdout, _) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["session", "stop", "--all", "--json"],
    )
    .await;
    assert_eq!(code, 0);
    assert_eq!(serde_json::from_str::<Value>(&stdout).unwrap()["stopped"][0], "ci");

    let (code, stdout, _) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &["session", "list", "--json"],
    )
    .await;
    assert_eq!(code, 0);
    assert!(serde_json::from_str::<Vec<Value>>(&stdout).unwrap().is_empty());
}

/// Minimal mock RFB 3.8 server counting TCP connections and input events.
struct MockVncServer {
    port: u16,
    connections: Arc<AtomicUsize>,
    pointer_events: Arc<AtomicUsize>,
    key_events: Arc<AtomicUsize>,
    _handle: tokio::task::JoinHandle<()>,
}

impl MockVncServer {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = Arc::new(AtomicUsize::new(0));
        let pointer_events = Arc::new(AtomicUsize::new(0));
        let key_events = Arc::new(AtomicUsize::new(0));

        let c_cnt = Arc::clone(&connections);
        let p_cnt = Arc::clone(&pointer_events);
        let k_cnt = Arc::clone(&key_events);

        let handle = tokio::spawn(async move {
            const W: u16 = 64;
            const H: u16 = 48;
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                c_cnt.fetch_add(1, Ordering::SeqCst);
                let p_cnt = Arc::clone(&p_cnt);
                let k_cnt = Arc::clone(&k_cnt);
                tokio::spawn(async move {
                    // 1. ServerProtocolVersion
                    if s.write_all(b"RFB 003.008\n").await.is_err() {
                        return;
                    }
                    let mut cver = [0u8; 12];
                    if s.read_exact(&mut cver).await.is_err() {
                        return;
                    }
                    // 2. Security types: 1 type = None (1)
                    if s.write_all(&[1u8, 1u8]).await.is_err() {
                        return;
                    }
                    let mut chosen = [0u8; 1];
                    if s.read_exact(&mut chosen).await.is_err() {
                        return;
                    }
                    // 3. SecurityResult = OK (0)
                    if s.write_all(&0u32.to_be_bytes()).await.is_err() {
                        return;
                    }
                    // 4. ClientInit
                    let mut shared = [0u8; 1];
                    if s.read_exact(&mut shared).await.is_err() {
                        return;
                    }
                    // 5. ServerInit
                    let name = b"MockDesktop";
                    let mut init = Vec::new();
                    init.extend_from_slice(&W.to_be_bytes());
                    init.extend_from_slice(&H.to_be_bytes());
                    init.extend_from_slice(&[0u8; 16]);
                    init.extend_from_slice(&(name.len() as u32).to_be_bytes());
                    init.extend_from_slice(name);
                    if s.write_all(&init).await.is_err() {
                        return;
                    }

                    // Message loop
                    loop {
                        let mut mtype = [0u8; 1];
                        if s.read_exact(&mut mtype).await.is_err() {
                            break;
                        }
                        match mtype[0] {
                            0 => {
                                // SetPixelFormat (19 remaining bytes)
                                let mut rest = [0u8; 19];
                                if s.read_exact(&mut rest).await.is_err() {
                                    break;
                                }
                            }
                            2 => {
                                // SetEncodings
                                let mut hdr = [0u8; 3];
                                if s.read_exact(&mut hdr).await.is_err() {
                                    break;
                                }
                                let n = u16::from_be_bytes([hdr[1], hdr[2]]) as usize;
                                let mut encs = vec![0u8; n * 4];
                                if s.read_exact(&mut encs).await.is_err() {
                                    break;
                                }
                            }
                            3 => {
                                // FramebufferUpdateRequest (9 remaining bytes)
                                let mut rest = [0u8; 9];
                                if s.read_exact(&mut rest).await.is_err() {
                                    break;
                                }
                                // Reply with 1 Raw rectangle W x H
                                let mut resp = Vec::with_capacity(16 + (W as usize * H as usize * 4));
                                resp.push(0); // FramebufferUpdate
                                resp.push(0); // pad
                                resp.extend_from_slice(&1u16.to_be_bytes()); // 1 rect
                                resp.extend_from_slice(&0u16.to_be_bytes()); // x
                                resp.extend_from_slice(&0u16.to_be_bytes()); // y
                                resp.extend_from_slice(&W.to_be_bytes());
                                resp.extend_from_slice(&H.to_be_bytes());
                                resp.extend_from_slice(&0i32.to_be_bytes()); // Raw encoding
                                for _ in 0..(W as usize * H as usize) {
                                    resp.extend_from_slice(&[30, 120, 210, 0]);
                                }
                                if s.write_all(&resp).await.is_err() {
                                    break;
                                }
                            }
                            4 => {
                                // KeyEvent (7 remaining bytes)
                                let mut rest = [0u8; 7];
                                if s.read_exact(&mut rest).await.is_err() {
                                    break;
                                }
                                k_cnt.fetch_add(1, Ordering::SeqCst);
                            }
                            5 => {
                                // PointerEvent (5 remaining bytes)
                                let mut rest = [0u8; 5];
                                if s.read_exact(&mut rest).await.is_err() {
                                    break;
                                }
                                p_cnt.fetch_add(1, Ordering::SeqCst);
                            }
                            _ => break,
                        }
                    }
                });
            }
        });

        Self {
            port,
            connections,
            pointer_events,
            key_events,
            _handle: handle,
        }
    }
}

#[tokio::test]
async fn test_persistent_vnc_session_single_connection() {
    let vnc = MockVncServer::start().await;
    let session_dir = TempDir::new().unwrap();
    let out_dir = TempDir::new().unwrap();
    let vnc_url = format!("vnc://127.0.0.1:{}", vnc.port);

    // Start persistent VNC session (defaults to session name "vnc")
    let (code, stdout, stderr) = run_uic(
        session_dir.path(),
        "http://127.0.0.1:1",
        &[],
        &["session", "start", "--vnc", "--vnc-url", &vnc_url, "--json"],
    )
    .await;
    assert_eq!(code, 0, "vnc session start failed: {stderr}");
    let start_json: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(start_json["name"], "vnc");
    assert_eq!(start_json["kind"], "vnc");
    assert_eq!(start_json["vnc_name"], "MockDesktop");

    // Multiple separate `uic vnc` commands transparently reuse the single TCP connection
    let s1 = out_dir.path().join("frame1.jpg");
    let (code, _, stderr) = run_uic(
        session_dir.path(),
        "http://127.0.0.1:1",
        &[],
        &["vnc", "screenshot", "-o", s1.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "vnc screenshot 1 failed: {stderr}");
    assert!(std::fs::read(&s1).unwrap().starts_with(&[0xFF, 0xD8]));

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        "http://127.0.0.1:1",
        &[],
        &["vnc", "click-xy", "10", "20"],
    )
    .await;
    assert_eq!(code, 0, "vnc click-xy failed: {stderr}");

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        "http://127.0.0.1:1",
        &[],
        &["vnc", "type", "hi", "--submit"],
    )
    .await;
    assert_eq!(code, 0, "vnc type failed: {stderr}");

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        "http://127.0.0.1:1",
        &[],
        &["vnc", "key", "Escape"],
    )
    .await;
    assert_eq!(code, 0, "vnc key failed: {stderr}");

    let s2 = out_dir.path().join("frame2.jpg");
    let (code, _, stderr) = run_uic(
        session_dir.path(),
        "http://127.0.0.1:1",
        &[],
        &["vnc", "screenshot", "-o", s2.to_str().unwrap()],
    )
    .await;
    assert_eq!(code, 0, "vnc screenshot 2 failed: {stderr}");
    assert!(std::fs::read(&s2).unwrap().starts_with(&[0xFF, 0xD8]));

    let (code, _, stderr) = run_uic(
        session_dir.path(),
        "http://127.0.0.1:1",
        &[],
        &["session", "stop", "--name", "vnc"],
    )
    .await;
    assert_eq!(code, 0, "vnc session stop failed: {stderr}");

    // Exactly 1 VNC connection across all 5 CLI commands!
    assert_eq!(vnc.connections.load(Ordering::SeqCst), 1);
    assert!(vnc.pointer_events.load(Ordering::SeqCst) >= 3);
    assert!(vnc.key_events.load(Ordering::SeqCst) >= 6);
}

#[tokio::test]
async fn test_chrome_disconnect_auto_cleans_session_and_direct_shell() {
    let fixtures = TestFixtureServer::start().await;
    let mock = MockDecisionsServer::start().await;
    let (mut chrome_guard, chrome_port, ws_path) = launch_test_chrome().await;
    let proxy = RemoteDebugging404Proxy::start(chrome_port).await;

    let fake_profile = TempDir::new().unwrap();
    let session_dir = TempDir::new().unwrap();
    std::fs::write(
        fake_profile.path().join("DevToolsActivePort"),
        format!("{}\n{}\n", proxy.port, ws_path),
    )
    .unwrap();
    let fake_profile_str = fake_profile.path().to_str().unwrap();

    // 1. Direct single-process `uic shell` (human CLI syntax piped via stdin) uses exactly 1 WS
    let mut shell_child = Command::new(UIC_BIN)
        .args([
            "shell",
            "--direct",
            "--auto-connect",
            "--user-data-dir",
            fake_profile_str,
        ])
        .env("UIC_SESSION_DIR", session_dir.path())
        .env("UIC_DECISIONS_URL", &mock.endpoint)
        .env("GEMINI_API_KEY", "test-key")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = shell_child.stdin.take().unwrap();
    let script = format!(
        "open {}/basic\neval \"document.title\"\ntabs\nexit\n",
        fixtures.base_url
    );
    stdin.write_all(script.as_bytes()).await.unwrap();
    drop(stdin);

    let out = tokio::time::timeout(Duration::from_secs(20), shell_child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        out.status.success(),
        "direct shell failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("\"Basic Form\""), "stdout={stdout}");
    assert_eq!(proxy.ws_connections.load(Ordering::SeqCst), 1);

    // 2. Start daemon session attached to Chrome, then kill Chrome -> daemon must auto-exit & clean up
    let (code, _, stderr) = run_uic(
        session_dir.path(),
        &mock.endpoint,
        &[],
        &[
            "session",
            "start",
            "--name",
            "ephemeral",
            "--auto-connect",
            "--user-data-dir",
            fake_profile_str,
        ],
    )
    .await;
    assert_eq!(code, 0, "session start failed: {stderr}");
    let sock = session_dir.path().join("ephemeral.sock");
    assert!(sock.exists());

    // Kill Chrome underneath the daemon
    let _ = chrome_guard.child.start_kill();
    let _ = chrome_guard.child.wait().await;

    let deadline = Instant::now() + Duration::from_secs(5);
    while sock.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        !sock.exists(),
        "daemon should auto-exit and unlink socket after Chrome disconnects"
    );
}

