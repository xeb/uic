use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex, Notify, RwLock};
use tokio_tungstenite::tungstenite::Message;

use crate::error::{Result, UicError};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageTarget {
    pub index: usize,
    pub target_id: String,
    pub target_type: String,
    pub title: String,
    pub url: String,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PageInfo {
    pub target_id: Option<String>,
    pub url: String,
    pub title: String,
}

#[derive(Debug, Clone)]
struct ActiveTarget {
    target_id: String,
    session_id: String,
}

#[derive(Clone)]
pub struct CdpClient {
    tx: mpsc::UnboundedSender<String>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>>,
    next_id: Arc<AtomicU64>,
    load_notify: Arc<Notify>,
    disconnected: Arc<AtomicBool>,
    disconnect_notify: Arc<Notify>,
    browser_level: Arc<AtomicBool>,
    active_session: Arc<RwLock<Option<ActiveTarget>>>,
}

impl CdpClient {
    pub async fn connect(ws_url: &str) -> Result<Self> {
        Self::connect_with_timeout(ws_url, Duration::from_secs(60), None).await
    }

    pub async fn connect_with_timeout(
        ws_url: &str,
        connect_timeout: Duration,
        status_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> Result<Self> {
        let status_notice_task = status_tx.clone().map(|tx| {
            let url_copy = ws_url.to_string();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1200)).await;
                let _ = tx.send(format!(
                    "Waiting for Chrome remote debugging connection ({url_copy}) — if Chrome shows an \"Allow remote debugging?\" prompt, click Allow..."
                ));
            })
        });

        let connect_res =
            tokio::time::timeout(connect_timeout, tokio_tungstenite::connect_async(ws_url)).await;

        let (ws_stream, _) = match connect_res {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                if let Some(h) = status_notice_task {
                    h.abort();
                }
                return Err(UicError::Cdp(format!(
                    "WebSocket connect failed ({ws_url}): {e}"
                )));
            }
            Err(_) => {
                if let Some(h) = status_notice_task {
                    h.abort();
                }
                return Err(UicError::Timeout(format!(
                    "timed out waiting for CDP WebSocket connection ({ws_url}); if Chrome prompted to allow remote debugging, click Allow"
                )));
            }
        };

        let (mut write, mut read) = ws_stream.split();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let load_notify = Arc::new(Notify::new());
        let disconnected = Arc::new(AtomicBool::new(false));
        let disconnect_notify = Arc::new(Notify::new());
        let is_browser_url = ws_url.contains("/devtools/browser/");
        let browser_level = Arc::new(AtomicBool::new(is_browser_url));
        let active_session: Arc<RwLock<Option<ActiveTarget>>> = Arc::new(RwLock::new(None));

        // Writer loop
        tokio::spawn(async move {
            while let Some(msg) = rx.recv().await {
                if write.send(Message::Text(msg)).await.is_err() {
                    break;
                }
            }
        });

        // Reader loop
        let pending_reader = Arc::clone(&pending);
        let load_notify_reader = Arc::clone(&load_notify);
        let disconnected_reader = Arc::clone(&disconnected);
        let disconnect_notify_reader = Arc::clone(&disconnect_notify);
        let active_session_reader = Arc::clone(&active_session);
        tokio::spawn(async move {
            while let Some(frame) = read.next().await {
                let text = match frame {
                    Ok(Message::Text(t)) => t,
                    Ok(Message::Close(_)) => break,
                    Ok(_) => continue,
                    Err(_) => break,
                };

                let Ok(val) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    if let Some(sender) = pending_reader.lock().await.remove(&id) {
                        if let Some(err) = val.get("error") {
                            let _ = sender.send(Err(UicError::Cdp(err.to_string())));
                        } else {
                            let _ = sender
                                .send(Ok(val.get("result").cloned().unwrap_or(Value::Null)));
                        }
                    }
                } else if let Some(method) = val.get("method").and_then(|v| v.as_str()) {
                    if method == "Page.loadEventFired" || method == "Page.frameStoppedLoading" {
                        let event_sid = val.get("sessionId").and_then(|v| v.as_str());
                        let active_sid = active_session_reader
                            .read()
                            .await
                            .as_ref()
                            .map(|a| a.session_id.clone());
                        let matches = match (active_sid.as_deref(), event_sid) {
                            (Some(cur), Some(ev)) => cur == ev,
                            (None, None) => true,
                            _ => false,
                        };
                        if matches {
                            load_notify_reader.notify_waiters();
                        }
                    } else if method == "Target.detachedFromTarget" {
                        if let Some(detached_sid) =
                            val.pointer("/params/sessionId").and_then(|v| v.as_str())
                        {
                            let mut guard = active_session_reader.write().await;
                            if guard.as_ref().map(|a| a.session_id.as_str()) == Some(detached_sid) {
                                *guard = None;
                            }
                        }
                    }
                }
            }

            disconnected_reader.store(true, Ordering::SeqCst);
            disconnect_notify_reader.notify_waiters();

            // Fail any remaining in-flight calls on disconnect
            let mut map = pending_reader.lock().await;
            for (_, sender) in map.drain() {
                let _ = sender.send(Err(UicError::Cdp("CDP WebSocket disconnected".into())));
            }
        });

        let client = Self {
            tx,
            pending,
            next_id: Arc::new(AtomicU64::new(1)),
            load_notify,
            disconnected,
            disconnect_notify,
            browser_level,
            active_session,
        };

        let init_res = if is_browser_url {
            client.attach_best_page_target(connect_timeout).await.map(|_| ())
        } else {
            // Direct page target WebSocket (or custom proxy URL)
            match client
                .send_session_with_timeout(None, "Page.enable", json!({}), connect_timeout)
                .await
            {
                Ok(_) => {
                    let _ = client.send_session(None, "Runtime.enable", json!({})).await;
                    let _ = client.send_session(None, "DOM.enable", json!({})).await;
                    Ok(())
                }
                Err(UicError::Cdp(msg)) if is_method_not_found(&msg) => {
                    // Proxy or non-standard URL turned out to be a browser-level endpoint
                    client.browser_level.store(true, Ordering::SeqCst);
                    client.attach_best_page_target(connect_timeout).await.map(|_| ())
                }
                Err(e) => Err(e),
            }
        };

        if let Some(h) = status_notice_task {
            h.abort();
        }

        init_res?;
        Ok(client)
    }

    pub fn is_browser_level(&self) -> bool {
        self.browser_level.load(Ordering::SeqCst)
    }

    pub fn is_disconnected(&self) -> bool {
        self.disconnected.load(Ordering::SeqCst)
    }

    pub async fn wait_disconnected(&self) {
        if self.is_disconnected() {
            return;
        }
        let notified = self.disconnect_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_disconnected() {
            return;
        }
        notified.await;
    }

    pub async fn active_target_id(&self) -> Option<String> {
        self.active_session
            .read()
            .await
            .as_ref()
            .map(|a| a.target_id.clone())
    }

    /// Sends a browser-level CDP command (without a target `sessionId`).
    pub async fn send_browser(&self, method: &str, params: Value) -> Result<Value> {
        self.send_session(None, method, params).await
    }

    /// Sends a page-level CDP command. When connected via a browser-level WebSocket,
    /// automatically routes through the active page target's flattened `sessionId`
    /// (reattaching transparently if the previous tab was closed).
    pub async fn send(&self, method: &str, params: Value) -> Result<Value> {
        if !self.is_browser_level() {
            return self.send_session(None, method, params).await;
        }

        const RETRY_DELAYS_MS: [u64; 3] = [100, 250, 500];
        let mut attempt = 0;
        loop {
            let sid = self.ensure_active_session().await?;
            match self.send_session(Some(&sid), method, params.clone()).await {
                Ok(v) => return Ok(v),
                Err(UicError::Cdp(msg))
                    if is_session_gone(&msg) && attempt < RETRY_DELAYS_MS.len() =>
                {
                    {
                        let mut guard = self.active_session.write().await;
                        if guard.as_ref().map(|a| a.session_id.as_str()) == Some(sid.as_str()) {
                            *guard = None;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(RETRY_DELAYS_MS[attempt])).await;
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub async fn send_session(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value> {
        self.send_session_with_timeout(session_id, method, params, Duration::from_secs(20))
            .await
    }

    async fn send_session_with_timeout(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value> {
        if self.is_disconnected() {
            return Err(UicError::Cdp("CDP WebSocket disconnected".into()));
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut payload = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Some(sid) = session_id {
            payload["sessionId"] = json!(sid);
        }

        let (resp_tx, resp_rx) = oneshot::channel();
        self.pending.lock().await.insert(id, resp_tx);

        if self.tx.send(payload.to_string()).is_err() {
            self.pending.lock().await.remove(&id);
            return Err(UicError::Cdp("CDP writer channel closed".into()));
        }

        match tokio::time::timeout(timeout, resp_rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(UicError::Cdp(format!(
                "CDP response channel dropped: {method}"
            ))),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(UicError::Timeout(format!("CDP call timed out: {method}")))
            }
        }
    }

    async fn ensure_active_session(&self) -> Result<String> {
        if let Some(active) = self.active_session.read().await.as_ref() {
            return Ok(active.session_id.clone());
        }
        let target = self.attach_best_page_target(Duration::from_secs(15)).await?;
        Ok(target.session_id)
    }

    async fn attach_best_page_target(&self, initial_timeout: Duration) -> Result<ActiveTarget> {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut first = true;
        let target_id = loop {
            let call_timeout = if first {
                first = false;
                initial_timeout
            } else {
                Duration::from_secs(10)
            };
            let val = self
                .send_session_with_timeout(None, "Target.getTargets", json!({}), call_timeout)
                .await?;
            let infos = val
                .get("targetInfos")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();

            if let Some(best) = pick_best_page_target(&infos) {
                if let Some(tid) = best.get("targetId").and_then(|v| v.as_str()) {
                    break tid.to_string();
                }
            }

            if Instant::now() >= deadline {
                // No page tab exists yet (e.g., all tabs closed); create one.
                let created = self
                    .send_browser("Target.createTarget", json!({ "url": "about:blank" }))
                    .await?;
                let tid = created
                    .get("targetId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| UicError::Cdp("Target.createTarget missing targetId".into()))?;
                break tid.to_string();
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        };

        self.attach_page_target(&target_id, false).await
    }

    async fn attach_page_target(
        &self,
        target_id: &str,
        activate: bool,
    ) -> Result<ActiveTarget> {
        let attached = self
            .send_browser(
                "Target.attachToTarget",
                json!({ "targetId": target_id, "flatten": true }),
            )
            .await?;
        let session_id = attached
            .get("sessionId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| UicError::Cdp("Target.attachToTarget missing sessionId".into()))?
            .to_string();

        if activate {
            let _ = self
                .send_browser("Target.activateTarget", json!({ "targetId": target_id }))
                .await;
        }

        // Enable domains on the newly attached page session
        let _ = self
            .send_session(Some(&session_id), "Page.enable", json!({}))
            .await;
        let _ = self
            .send_session(Some(&session_id), "Runtime.enable", json!({}))
            .await;
        let _ = self
            .send_session(Some(&session_id), "DOM.enable", json!({}))
            .await;

        let new_active = ActiveTarget {
            target_id: target_id.to_string(),
            session_id: session_id.clone(),
        };

        let old = {
            let mut guard = self.active_session.write().await;
            guard.replace(new_active.clone())
        };

        // Detach prior session if we switched away from a different session
        if let Some(prev) = old {
            if prev.session_id != new_active.session_id {
                self.detach_session(&prev.session_id).await;
            }
        }

        Ok(new_active)
    }

    pub async fn detach_session(&self, session_id: &str) {
        let _ = self
            .send_browser("Target.detachFromTarget", json!({ "sessionId": session_id }))
            .await;
    }

    pub async fn list_tabs(&self) -> Result<Vec<PageTarget>> {
        if !self.is_browser_level() {
            let info = self.current_page_info().await?;
            return Ok(vec![PageTarget {
                index: 1,
                target_id: info.target_id.unwrap_or_else(|| "current".to_string()),
                target_type: "page".to_string(),
                title: info.title,
                url: info.url,
                active: true,
            }]);
        }

        let active_tid = self.active_target_id().await;
        let val = self.send_browser("Target.getTargets", json!({})).await?;
        let infos = val
            .get("targetInfos")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();

        let mut tabs = Vec::new();
        for info in infos {
            let ttype = info.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let url = info.get("url").and_then(|v| v.as_str()).unwrap_or("");
            if ttype != "page" || url.starts_with("devtools://") {
                continue;
            }
            let Some(target_id) = info.get("targetId").and_then(|v| v.as_str()) else {
                continue;
            };
            let title = info
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let idx = tabs.len() + 1;
            tabs.push(PageTarget {
                index: idx,
                target_id: target_id.to_string(),
                target_type: ttype.to_string(),
                title,
                url: url.to_string(),
                active: active_tid.as_deref() == Some(target_id),
            });
        }
        Ok(tabs)
    }

    pub async fn select_tab(&self, selector: &str) -> Result<PageTarget> {
        if !self.is_browser_level() {
            return Err(UicError::Browser(
                "tab switching requires a browser-level CDP connection (connect via --auto-connect, DevToolsActivePort, or ws://.../devtools/browser/...)".into(),
            ));
        }

        let tabs = self.list_tabs().await?;
        let chosen = match_tab(&tabs, selector).ok_or_else(|| {
            UicError::TargetNotFound(format!("no open tab matches '{selector}'"))
        })?;

        self.attach_page_target(&chosen.target_id, true).await?;
        let mut out = chosen.clone();
        out.active = true;
        Ok(out)
    }

    pub async fn new_tab(&self, url: Option<&str>) -> Result<PageTarget> {
        if !self.is_browser_level() {
            return Err(UicError::Browser(
                "creating tabs requires a browser-level CDP connection (connect via --auto-connect, DevToolsActivePort, or ws://.../devtools/browser/...)".into(),
            ));
        }

        let created = self
            .send_browser("Target.createTarget", json!({ "url": "about:blank" }))
            .await?;
        let target_id = created
            .get("targetId")
            .and_then(|v| v.as_str())
            .ok_or_else(|| UicError::Cdp("Target.createTarget missing targetId".into()))?
            .to_string();

        self.attach_page_target(&target_id, true).await?;

        if let Some(u) = url {
            if !u.is_empty() && u != "about:blank" {
                self.navigate(u).await?;
            }
        }

        let tabs = self.list_tabs().await?;
        if let Some(found) = tabs.into_iter().find(|t| t.target_id == target_id) {
            return Ok(found);
        }
        let info = self.current_page_info().await?;
        Ok(PageTarget {
            index: 1,
            target_id,
            target_type: "page".to_string(),
            title: info.title,
            url: info.url,
            active: true,
        })
    }

    pub async fn close_tab(&self, selector: Option<&str>) -> Result<String> {
        if !self.is_browser_level() {
            return Err(UicError::Browser(
                "closing tabs requires a browser-level CDP connection".into(),
            ));
        }

        let tabs = self.list_tabs().await?;
        if tabs.len() <= 1 {
            return Err(UicError::Browser(
                "cannot close the last remaining tab".into(),
            ));
        }
        let target_id = match selector {
            Some(sel) => match_tab(&tabs, sel)
                .ok_or_else(|| UicError::TargetNotFound(format!("no open tab matches '{sel}'")))?
                .target_id
                .clone(),
            None => self
                .active_target_id()
                .await
                .or_else(|| tabs.first().map(|t| t.target_id.clone()))
                .ok_or_else(|| UicError::TargetNotFound("no active tab to close".into()))?,
        };

        let closing_active = self.active_target_id().await.as_deref() == Some(target_id.as_str());
        self.send_browser("Target.closeTarget", json!({ "targetId": target_id }))
            .await?;

        if closing_active {
            *self.active_session.write().await = None;
            // Best-effort reattach to another remaining page tab if any exists
            let remaining = self.list_tabs().await.unwrap_or_default();
            if let Some(next_tab) = remaining.first() {
                let _ = self.attach_page_target(&next_tab.target_id, false).await;
            }
        }

        Ok(target_id)
    }

    pub async fn current_page_info(&self) -> Result<PageInfo> {
        let target_id = self.active_target_id().await;
        let val = self
            .evaluate("({ url: window.location.href, title: document.title || '' })")
            .await?;
        let url = val
            .get("url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let title = val
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        Ok(PageInfo {
            target_id,
            url,
            title,
        })
    }

    pub async fn set_viewport(&self, width: u32, height: u32) -> Result<()> {
        self.send(
            "Emulation.setDeviceMetricsOverride",
            json!({
                "width": width,
                "height": height,
                "deviceScaleFactor": 1,
                "mobile": false,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn navigate(&self, url: &str) -> Result<()> {
        let notified = self.load_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let res = self.send("Page.navigate", json!({ "url": url })).await?;
        if let Some(err_text) = res.get("errorText").and_then(|v| v.as_str()) {
            return Err(UicError::Cdp(format!("navigation error: {err_text}")));
        }
        // Wait for load event (or short timeout for SPA hash/in-page navigations)
        let _ = tokio::time::timeout(Duration::from_secs(8), notified).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        Ok(())
    }

    pub async fn evaluate(&self, expression: &str) -> Result<Value> {
        self.evaluate_in_session(None, expression).await
    }

    pub async fn evaluate_in_session(
        &self,
        session_id: Option<&str>,
        expression: &str,
    ) -> Result<Value> {
        let params = json!({
            "expression": expression,
            "returnByValue": true,
            "awaitPromise": true,
        });
        let res = match session_id {
            Some(sid) => self.send_session(Some(sid), "Runtime.evaluate", params).await?,
            None => self.send("Runtime.evaluate", params).await?,
        };

        if let Some(exc) = res.get("exceptionDetails") {
            return Err(UicError::Cdp(format!("JS exception: {exc}")));
        }
        Ok(res
            .pointer("/result/value")
            .cloned()
            .unwrap_or(Value::Null))
    }

    /// Discovers visible cross-origin iframe targets attached to the active page, returning
    /// `(session_id, offset_x, offset_y)` for each iframe whose box model can be resolved.
    pub async fn attach_iframe_targets(&self) -> Vec<(String, f64, f64)> {
        let Ok(targets_val) = self.send_browser("Target.getTargets", json!({})).await else {
            return Vec::new();
        };
        let Some(infos) = targets_val.get("targetInfos").and_then(|v| v.as_array()) else {
            return Vec::new();
        };

        let mut out = Vec::new();
        for info in infos {
            let ttype = info.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if ttype != "iframe" {
                continue;
            }
            let Some(target_id) = info.get("targetId").and_then(|v| v.as_str()) else {
                continue;
            };
            // Resolve iframe viewport offset via DOM.getFrameOwner + DOM.getBoxModel on the active page
            let Ok(owner) = self
                .send("DOM.getFrameOwner", json!({ "frameId": target_id }))
                .await
            else {
                continue;
            };
            let Some(backend_node_id) = owner.get("backendNodeId").and_then(|v| v.as_i64()) else {
                continue;
            };
            let Ok(box_model) = self
                .send("DOM.getBoxModel", json!({ "backendNodeId": backend_node_id }))
                .await
            else {
                continue;
            };
            let Some(content) = box_model
                .pointer("/model/content")
                .and_then(|v| v.as_array())
            else {
                continue;
            };
            if content.len() < 6 {
                continue;
            }
            let ox = content[0].as_f64().unwrap_or(0.0);
            let oy = content[1].as_f64().unwrap_or(0.0);
            let w = content[2].as_f64().unwrap_or(0.0) - ox;
            let h = content[5].as_f64().unwrap_or(0.0) - oy;
            if w < 10.0 || h < 10.0 {
                continue;
            }

            if let Ok(attached) = self
                .send_browser(
                    "Target.attachToTarget",
                    json!({ "targetId": target_id, "flatten": true }),
                )
                .await
            {
                if let Some(sid) = attached.get("sessionId").and_then(|v| v.as_str()) {
                    out.push((sid.to_string(), ox, oy));
                }
            }
        }
        out
    }

    pub async fn capture_screenshot_jpeg(&self, quality: u8) -> Result<Vec<u8>> {
        let res = self
            .send(
                "Page.captureScreenshot",
                json!({
                    "format": "jpeg",
                    "quality": quality.clamp(20, 95),
                    "fromSurface": true,
                }),
            )
            .await?;

        let b64 = res
            .get("data")
            .and_then(|v| v.as_str())
            .ok_or_else(|| UicError::Cdp("missing screenshot data in CDP response".into()))?;

        base64::engine::general_purpose::STANDARD
            .decode(b64)
            .map_err(|e| UicError::Cdp(format!("base64 decode screenshot failed: {e}")))
    }

    pub async fn click_point(&self, x: f64, y: f64) -> Result<()> {
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseMoved",
                "x": x,
                "y": y,
            }),
        )
        .await?;
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
        )
        .await?;
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "clickCount": 1,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn insert_text(&self, text: &str) -> Result<()> {
        self.send("Input.insertText", json!({ "text": text }))
            .await?;
        Ok(())
    }

    pub async fn press_key(&self, key: &str) -> Result<()> {
        let (code, vk, text) = match key {
            "Enter" | "Return" => ("Enter", 13, Some("\r")),
            "Escape" | "Esc" => ("Escape", 27, None),
            "Tab" => ("Tab", 9, None),
            "Backspace" => ("Backspace", 8, None),
            "Space" | " " => ("Space", 32, Some(" ")),
            "ArrowUp" | "Up" => ("ArrowUp", 38, None),
            "ArrowDown" | "Down" => ("ArrowDown", 40, None),
            "ArrowLeft" | "Left" => ("ArrowLeft", 37, None),
            "ArrowRight" | "Right" => ("ArrowRight", 39, None),
            other => (other, 0, None),
        };
        let normalized_key = match key {
            "Return" => "Enter",
            "Esc" => "Escape",
            "Space" => " ",
            "Up" => "ArrowUp",
            "Down" => "ArrowDown",
            "Left" => "ArrowLeft",
            "Right" => "ArrowRight",
            other => other,
        };
        let event_type = if text.is_some() {
            "keyDown"
        } else {
            "rawKeyDown"
        };
        let mut down = json!({
            "type": event_type,
            "key": normalized_key,
            "code": code,
            "windowsVirtualKeyCode": vk,
            "nativeVirtualKeyCode": vk,
        });
        if let Some(t) = text {
            down["text"] = json!(t);
            down["unmodifiedText"] = json!(t);
        }
        self.send("Input.dispatchKeyEvent", down).await?;
        self.send(
            "Input.dispatchKeyEvent",
            json!({
                "type": "keyUp",
                "key": normalized_key,
                "code": code,
                "windowsVirtualKeyCode": vk,
                "nativeVirtualKeyCode": vk,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn scroll(&self, x: f64, y: f64, delta_y: f64) -> Result<()> {
        self.send(
            "Input.dispatchMouseEvent",
            json!({
                "type": "mouseWheel",
                "x": x,
                "y": y,
                "deltaX": 0.0,
                "deltaY": delta_y,
            }),
        )
        .await?;
        tokio::time::sleep(Duration::from_millis(120)).await;
        Ok(())
    }
}

fn pick_best_page_target(infos: &[Value]) -> Option<&Value> {
    let pages: Vec<&Value> = infos
        .iter()
        .filter(|info| {
            let ttype = info.get("type").and_then(|v| v.as_str()).unwrap_or("");
            let url = info.get("url").and_then(|v| v.as_str()).unwrap_or("");
            ttype == "page"
                && info.get("targetId").and_then(|v| v.as_str()).is_some()
                && !url.starts_with("devtools://")
                && !url.starts_with("chrome-extension://")
        })
        .collect();

    if let Some(t) = pages.iter().find(|info| {
        let url = info.get("url").and_then(|v| v.as_str()).unwrap_or("");
        !url.starts_with("chrome://")
            && !url.starts_with("chrome-untrusted://")
            && url != "about:blank"
    }) {
        return Some(*t);
    }
    if let Some(t) = pages
        .iter()
        .find(|info| info.get("url").and_then(|v| v.as_str()).unwrap_or("") == "about:blank")
    {
        return Some(*t);
    }
    pages.first().copied()
}

fn match_tab<'a>(tabs: &'a [PageTarget], selector: &str) -> Option<&'a PageTarget> {
    let sel = selector.trim();
    if sel.is_empty() {
        return None;
    }
    // 1. Exact targetId
    if let Some(t) = tabs.iter().find(|t| t.target_id == sel) {
        return Some(t);
    }
    // 2. 1-based index
    if let Ok(idx) = sel.parse::<usize>() {
        if idx >= 1 && idx <= tabs.len() {
            return Some(&tabs[idx - 1]);
        }
    }
    let lower = sel.to_lowercase();
    // 3. Target ID prefix
    if let Some(t) = tabs
        .iter()
        .find(|t| t.target_id.to_lowercase().starts_with(&lower))
    {
        return Some(t);
    }
    // 4. URL or title substring
    tabs.iter().find(|t| {
        t.url.to_lowercase().contains(&lower) || t.title.to_lowercase().contains(&lower)
    })
}

fn is_method_not_found(msg: &str) -> bool {
    msg.contains("-32601") || msg.contains("wasn't found")
}

fn is_session_gone(msg: &str) -> bool {
    msg.contains("-32001")
        || msg.contains("Session with given id not found")
        || msg.contains("Target closed")
        || msg.contains("Inspected target navigated or closed")
        || msg.contains("Not attached to an active page")
}

#[cfg(test)]
mod tests {
    use super::is_session_gone;

    #[test]
    fn detects_transient_session_detach_errors() {
        assert!(is_session_gone(
            r#"{"code":-32000,"message":"Not attached to an active page"}"#
        ));
        assert!(is_session_gone(
            r#"{"code":-32001,"message":"Session with given id not found"}"#
        ));
        assert!(is_session_gone("Inspected target navigated or closed"));
        assert!(!is_session_gone("Cannot read properties of null"));
    }
}
