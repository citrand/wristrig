//! Widget Protocol v1 local IPC servers & runtime discovery:
//! - Writes `%APPDATA%\WristRig\runtime.json` on startup and removes it on drop
//! - Loopback-only (`127.0.0.1`) with strict `Origin` rejection and `Host` validation (DNS rebinding guard)
//! - Bidirectional WebSocket (JSON, `protocol_version: 1`, `register_ack`, `error`, `ui_event` with `value`)
//! - HTTP `POST /api/widgets/<id>/state` (`Content-Type: application/json`, `?ttl_ms=`, `?replace=true`, 64 KiB cap)
//!   and `DELETE /api/widgets/<id>/state`
//! - Optional UDP OSC receiver

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use rosc::{OscPacket, OscType};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tracing::{debug, info, warn};

use crate::config::WidgetHostConfig;
use crate::widgets::store::{WidgetStateStore, is_valid_widget_id};

pub const WIDGET_PROTOCOL_VERSION: u32 = 1;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024;

/// Manages `%APPDATA%\WristRig\runtime.json` so External Widgets can discover live ports.
pub struct RuntimeDiscoveryFile {
    path: Option<PathBuf>,
}

#[derive(Serialize)]
struct RuntimeDiscoveryPayload {
    protocol_version: u32,
    pid: u32,
    ws_url: String,
    http_url: String,
}

impl RuntimeDiscoveryFile {
    pub fn write(config: &WidgetHostConfig) -> Self {
        let base_dir = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("WristRig");
        if let Err(err) = std::fs::create_dir_all(&base_dir) {
            warn!(error = %err, "failed to create WristRig AppData directory");
            return Self { path: None };
        }

        let path = base_dir.join("runtime.json");
        let payload = RuntimeDiscoveryPayload {
            protocol_version: WIDGET_PROTOCOL_VERSION,
            pid: std::process::id(),
            ws_url: format!("ws://127.0.0.1:{}", config.ws_port),
            http_url: format!("http://127.0.0.1:{}", config.http_port),
        };

        match serde_json::to_string_pretty(&payload) {
            Ok(json) => {
                if let Err(err) = std::fs::write(&path, json) {
                    warn!(path = %path.display(), error = %err, "failed to write runtime.json");
                    return Self { path: None };
                }
                info!(path = %path.display(), "wrote runtime discovery file");
                Self { path: Some(path) }
            }
            Err(_) => Self { path: None },
        }
    }
}

impl Drop for RuntimeDiscoveryFile {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Incoming JSON message from a Managed or External Widget over WebSocket.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WidgetInboundMessage {
    Register {
        widget: String,
        #[serde(default)]
        version: String,
        #[serde(default)]
        protocol_version: Option<u32>,
    },
    StateUpdate {
        widget: String,
        #[serde(default)]
        replace: bool,
        #[serde(default)]
        ttl_ms: Option<u64>,
        data: Map<String, Value>,
    },
    RescanApps,
    /// Text typed for a field of another app (sent by the keyboard app). Delivered to app
    /// `to` as a `ui_event` with `event: "text_input"`, the field as `target`, and
    /// `{ "text": ..., "done": ... }` as value; `done` is true when the user pressed Enter.
    TextInput {
        to: String,
        target: String,
        #[serde(default)]
        text: String,
        #[serde(default)]
        done: bool,
    },
}

/// Outbound JSON message sent from WristRig to a connected Widget.
#[derive(Debug, Serialize)]
struct WidgetOutboundEvent<'a> {
    #[serde(rename = "type")]
    msg_type: &'static str,
    widget: &'a str,
    event: &'a str,
    target: &'a str,
    value: Option<Value>,
}

/// Routes UI events and shutdown signals from WristRig to connected WebSocket widgets.
#[derive(Debug, Clone, Default)]
pub struct WidgetRouter {
    clients: Arc<RwLock<HashMap<String, mpsc::UnboundedSender<String>>>>,
    saved_settings: Arc<RwLock<HashMap<String, HashMap<String, Value>>>>,
    active_theme: Arc<RwLock<Option<Value>>>,
}

impl WidgetRouter {
    pub fn set_saved_settings(&self, settings: HashMap<String, HashMap<String, Value>>) {
        if let Ok(mut map) = self.saved_settings.write() {
            *map = settings;
        }
    }

    pub fn update_saved_setting(&self, widget_id: &str, key: &str, value: Value) {
        if let Ok(mut map) = self.saved_settings.write() {
            map.entry(widget_id.to_string())
                .or_default()
                .insert(key.to_string(), value);
        }
    }

    pub fn replay_saved_settings(&self, widget_id: &str) {
        let entries: Vec<(String, Value)> = self
            .saved_settings
            .read()
            .ok()
            .and_then(|m| m.get(widget_id).map(|kmap| kmap.iter().map(|(k, v)| (k.clone(), v.clone())).collect()))
            .unwrap_or_default();
        for (k, v) in entries {
            self.send_ui_event_with_value(widget_id, "setting_changed", &k, Some(v));
        }
    }

    pub fn set_active_theme(&self, theme_payload: Value) {
        if let Ok(mut slot) = self.active_theme.write() {
            *slot = Some(theme_payload.clone());
        }
        let ids: Vec<String> = self
            .clients
            .read()
            .ok()
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default();
        for id in ids {
            self.send_ui_event_with_value(&id, "theme_changed", "theme", Some(theme_payload.clone()));
        }
    }

    pub fn replay_active_theme(&self, widget_id: &str) {
        let val = self.active_theme.read().ok().and_then(|s| s.clone());
        if let Some(v) = val {
            self.send_ui_event_with_value(widget_id, "theme_changed", "theme", Some(v));
        }
    }

    pub fn register(&self, widget_id: String, tx: mpsc::UnboundedSender<String>) {
        if let Ok(mut map) = self.clients.write() {
            map.insert(widget_id, tx);
        }
    }

    pub fn unregister(&self, widget_id: &str) {
        if let Ok(mut map) = self.clients.write() {
            map.remove(widget_id);
        }
    }

    /// Send a UI or setting event with an optional JSON payload to a connected widget.
    pub fn send_ui_event_with_value(
        &self,
        widget_id: &str,
        event: &str,
        target: &str,
        value: Option<Value>,
    ) -> bool {
        let payload = WidgetOutboundEvent {
            msg_type: "ui_event",
            widget: widget_id,
            event,
            target,
            value,
        };
        let Ok(json) = serde_json::to_string(&payload) else {
            return false;
        };
        if let Ok(map) = self.clients.read() {
            if let Some(tx) = map.get(widget_id) {
                return tx.send(json).is_ok();
            }
        }
        false
    }

    /// Broadcast `{"type": "shutdown"}` to all connected widgets before exiting.
    pub fn send_shutdown_all(&self) {
        if let Ok(map) = self.clients.read() {
            for tx in map.values() {
                let _ = tx.send(r#"{"type":"shutdown"}"#.to_string());
            }
        }
    }
}

/// Spawn configured Widget Host listeners (WebSocket, HTTP POST/DELETE, TTL sweeper, optional OSC).
pub fn spawn_widget_servers(
    config: WidgetHostConfig,
    store: WidgetStateStore,
    router: WidgetRouter,
    event_tx: tokio::sync::broadcast::Sender<crate::events::AppEvent>,
) {
    // Periodic TTL sweeper for HTTP-pushed widgets.
    let sweep_store = store.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(500));
        loop {
            interval.tick().await;
            sweep_store.sweep_expired();
        }
    });

    if config.ws_port > 0 {
        let ws_port = config.ws_port;
        let ws_store = store.clone();
        let ws_router = router.clone();
        let ws_event_tx = event_tx.clone();
        tokio::spawn(async move {
            if let Err(err) = run_ws_server(ws_port, ws_store, ws_router, ws_event_tx).await {
                warn!(port = ws_port, error = %err, "Widget Host WebSocket server exited");
            }
        });
    }

    if config.http_port > 0 {
        let http_port = config.http_port;
        let http_store = store.clone();
        let http_event_tx = event_tx.clone();
        tokio::spawn(async move {
            if let Err(err) = run_http_server(http_port, http_store, http_event_tx).await {
                warn!(port = http_port, error = %err, "Widget Host HTTP server exited");
            }
        });
    }

    if config.osc_receive_enabled && config.osc_receive_port > 0 {
        let osc_port = config.osc_receive_port;
        let osc_store = store.clone();
        tokio::spawn(async move {
            if let Err(err) = run_osc_receiver(osc_port, osc_store).await {
                warn!(port = osc_port, error = %err, "Widget Host OSC receiver exited");
            }
        });
    }
}

fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    let hostname = trimmed.split(':').next().unwrap_or("");
    hostname.eq_ignore_ascii_case("127.0.0.1") || hostname.eq_ignore_ascii_case("localhost")
}

async fn run_ws_server(
    port: u16,
    store: WidgetStateStore,
    router: WidgetRouter,
    event_tx: tokio::sync::broadcast::Sender<crate::events::AppEvent>,
) -> anyhow::Result<()> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let listener = crate::netbind::bind_tcp(addr, "widget websocket").await?;
    info!(%addr, "Widget Host WebSocket v1 listening");

    loop {
        let (stream, peer) = listener.accept().await?;
        let store = store.clone();
        let router = router.clone();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let hdr_check = |req: &Request, response: Response| -> Result<Response, ErrorResponse> {
                if req.headers().contains_key("origin") {
                    let mut err = ErrorResponse::new(Some("Origin header rejected".into()));
                    *err.status_mut() = StatusCode::FORBIDDEN;
                    return Err(err);
                }
                if let Some(host_val) = req.headers().get("host").and_then(|v| v.to_str().ok()) {
                    if !is_loopback_host(host_val) {
                        let mut err = ErrorResponse::new(Some("Non-loopback Host rejected".into()));
                        *err.status_mut() = StatusCode::FORBIDDEN;
                        return Err(err);
                    }
                }
                Ok(response)
            };

            let ws = match tokio_tungstenite::accept_hdr_async(stream, hdr_check).await {
                Ok(ws) => ws,
                Err(err) => {
                    debug!(%peer, error = %err, "widget WS handshake rejected/failed");
                    return;
                }
            };

            let (mut write, mut read) = ws.split();
            let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();

            let writer_task = tokio::spawn(async move {
                while let Some(msg) = out_rx.recv().await {
                    if write.send(Message::Text(msg.into())).await.is_err() {
                        break;
                    }
                }
            });

            let mut registered_id: Option<String> = None;
            while let Some(Ok(msg)) = read.next().await {
                if let Message::Text(text) = msg {
                    if text.len() > MAX_PAYLOAD_BYTES {
                        let _ = out_tx.send(
                            r#"{"type":"error","code":"payload_too_large","message":"Message exceeds 64 KiB limit"}"#
                                .to_string(),
                        );
                        continue;
                    }

                    match serde_json::from_str::<WidgetInboundMessage>(&text) {
                        Ok(WidgetInboundMessage::Register {
                            widget,
                            version,
                            protocol_version,
                        }) => {
                            if !is_valid_widget_id(&widget) {
                                let _ = out_tx.send(
                                    r#"{"type":"error","code":"invalid_widget_id","message":"Widget ID must match ^[a-z0-9][a-z0-9_-]{0,31}$"}"#
                                        .to_string(),
                                );
                                continue;
                            }
                            if let Some(pv) = protocol_version {
                                if pv != WIDGET_PROTOCOL_VERSION {
                                    let _ = out_tx.send(
                                        serde_json::json!({
                                            "type": "register_ack",
                                            "ok": false,
                                            "protocol_version": WIDGET_PROTOCOL_VERSION,
                                            "widget": widget,
                                            "error": format!("unsupported protocol_version {pv}")
                                        })
                                        .to_string(),
                                    );
                                    continue;
                                }
                            }
                            info!(%peer, widget = %widget, version = %version, "widget registered");
                            store.set(&widget, "_connected", Value::Bool(true));
                            router.register(widget.clone(), out_tx.clone());
                            registered_id = Some(widget.clone());
                            let ack = serde_json::json!({
                                "type": "register_ack",
                                "ok": true,
                                "protocol_version": WIDGET_PROTOCOL_VERSION,
                                "widget": widget
                            })
                            .to_string();
                            let _ = out_tx.send(ack);
                            router.replay_saved_settings(&widget);
                            router.replay_active_theme(&widget);
                        }
                        Ok(WidgetInboundMessage::StateUpdate {
                            widget,
                            replace,
                            ttl_ms,
                            data,
                        }) => {
                            if !is_valid_widget_id(&widget) {
                                let _ = out_tx.send(
                                    r#"{"type":"error","code":"invalid_widget_id","message":"Invalid widget ID"}"#
                                        .to_string(),
                                );
                                continue;
                            }
                            if registered_id.is_none() {
                                router.register(widget.clone(), out_tx.clone());
                                registered_id = Some(widget.clone());
                            }
                            store.set_many_with_options(&widget, data, replace, ttl_ms);
                        }
                        Ok(WidgetInboundMessage::RescanApps) => {
                            let _ = event_tx.send(crate::events::AppEvent::RescanApps);
                        }
                        Ok(WidgetInboundMessage::TextInput { to, target, text, done }) => {
                            // Only a registered app may type, and only into a valid app id.
                            if registered_id.is_some() && is_valid_widget_id(&to) {
                                router.send_ui_event_with_value(
                                    &to,
                                    "text_input",
                                    &target,
                                    Some(serde_json::json!({ "text": text, "done": done })),
                                );
                            }
                        }
                        Err(err) => {
                            let err_msg = serde_json::json!({
                                "type": "error",
                                "code": "invalid_json",
                                "message": err.to_string()
                            })
                            .to_string();
                            let _ = out_tx.send(err_msg);
                        }
                    }
                }
            }

            if let Some(id) = registered_id {
                router.unregister(&id);
                store.set(&id, "_connected", Value::Bool(false));
                info!(widget = %id, "widget disconnected");
            }
            writer_task.abort();
        });
    }
}

/// Hardened HTTP/1.1 handler for `/api/widgets/<id>/state` and `/api/notifications`.
async fn run_http_server(
    port: u16,
    store: WidgetStateStore,
    event_tx: tokio::sync::broadcast::Sender<crate::events::AppEvent>,
) -> anyhow::Result<()> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let listener = crate::netbind::bind_tcp(addr, "widget http").await?;
    info!(%addr, "Widget Host HTTP v1 listening (/api/widgets/<id>/state, /api/notifications)");

    loop {
        let (mut socket, peer) = listener.accept().await?;
        let store = store.clone();
        let event_tx = event_tx.clone();
        tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_PAYLOAD_BYTES + 4096];
            let Ok(n) = socket.read(&mut buf).await else {
                return;
            };
            if n == 0 {
                return;
            }
            let req = String::from_utf8_lossy(&buf[..n]);
            let mut parts = req.splitn(2, "\r\n\r\n");
            let header_block = parts.next().unwrap_or("");
            let body = parts.next().unwrap_or("").trim();

            let mut lines = header_block.lines();
            let first_line = lines.next().unwrap_or("");
            let mut line_tokens = first_line.split_whitespace();
            let method = line_tokens.next().unwrap_or("");
            let target = line_tokens.next().unwrap_or("");

            // Security checks: reject Origin header and non-loopback Host header.
            let mut has_origin = false;
            let mut host_header: Option<String> = None;
            let mut content_type: Option<String> = None;
            let mut content_length: usize = 0;

            for line in lines {
                if let Some((k, v)) = line.split_once(':') {
                    let key_lower = k.trim().to_ascii_lowercase();
                    let val = v.trim();
                    match key_lower.as_str() {
                        "origin" => has_origin = true,
                        "host" => host_header = Some(val.to_string()),
                        "content-type" => content_type = Some(val.to_ascii_lowercase()),
                        "content-length" => {
                            content_length = val.parse::<usize>().unwrap_or(0);
                        }
                        _ => {}
                    }
                }
            }

            if has_origin {
                write_http_response(&mut socket, 403, "Forbidden", "Origin header rejected").await;
                return;
            }
            if let Some(host) = &host_header {
                if !is_loopback_host(host) {
                    write_http_response(&mut socket, 403, "Forbidden", "Non-loopback Host rejected").await;
                    return;
                }
            }
            if content_length > MAX_PAYLOAD_BYTES || body.len() > MAX_PAYLOAD_BYTES {
                write_http_response(&mut socket, 413, "Payload Too Large", "Max 64 KiB").await;
                return;
            }

            let (path, query) = target.split_once('?').unwrap_or((target, ""));
            if path == "/api/notifications" {
                match method {
                    "POST" => {
                        let is_json = content_type
                            .as_deref()
                            .map(|ct| ct.starts_with("application/json"))
                            .unwrap_or(false);
                        if !is_json {
                            write_http_response(
                                &mut socket,
                                415,
                                "Unsupported Media Type",
                                "Content-Type must be application/json",
                            )
                            .await;
                            return;
                        }
                        let parse_one = |obj: &Map<String, Value>| -> crate::events::NotificationEvent {
                            let title = obj
                                .get("title")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("Notification")
                                .to_string();
                            let content = obj
                                .get("content")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string();
                            let source = obj
                                .get("source")
                                .or_else(|| obj.get("sourceApp"))
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("HTTP")
                                .to_string();
                            let timeout_ms = obj
                                .get("timeout_ms")
                                .and_then(Value::as_u64)
                                .or_else(|| {
                                    obj.get("timeout")
                                        .and_then(Value::as_f64)
                                        .map(|s| (s.max(0.5) * 1000.0) as u64)
                                })
                                .unwrap_or(0);
                            crate::events::NotificationEvent {
                                title,
                                content,
                                source,
                                timeout_ms,
                                opacity: obj.get("opacity").and_then(Value::as_f64).map(|v| v as f32),
                                volume: None,
                                use_base64_icon: false,
                            }
                        };
                        match serde_json::from_str::<Value>(body) {
                            Ok(Value::Object(map)) => {
                                let _ = event_tx.send(crate::events::AppEvent::Notification(parse_one(&map)));
                                write_http_response(&mut socket, 200, "OK", "OK").await;
                            }
                            Ok(Value::Array(arr)) => {
                                for item in arr {
                                    if let Value::Object(map) = item {
                                        let _ = event_tx.send(crate::events::AppEvent::Notification(parse_one(&map)));
                                    }
                                }
                                write_http_response(&mut socket, 200, "OK", "OK").await;
                            }
                            _ => {
                                write_http_response(&mut socket, 400, "Bad Request", "Expected JSON object or array").await;
                            }
                        }
                    }
                    "DELETE" => {
                        store.set("notifications", "count", Value::from(0));
                        store.set("notifications", "items", Value::Array(Vec::new()));
                        write_http_response(&mut socket, 200, "OK", "Cleared").await;
                    }
                    _ => {
                        write_http_response(&mut socket, 405, "Method Not Allowed", "Use POST or DELETE").await;
                    }
                }
                return;
            }
            let widget_id_opt = if path.starts_with("/api/apps/") && path.ends_with("/state") {
                Some(
                    path.trim_start_matches("/api/apps/")
                        .trim_end_matches("/state")
                        .trim_matches('/'),
                )
            } else if path.starts_with("/api/widgets/") && path.ends_with("/state") {
                Some(
                    path.trim_start_matches("/api/widgets/")
                        .trim_end_matches("/state")
                        .trim_matches('/'),
                )
            } else {
                None
            };
            let Some(widget_id) = widget_id_opt else {
                write_http_response(&mut socket, 404, "Not Found", "Not Found").await;
                return;
            };
            if !is_valid_widget_id(widget_id) {
                write_http_response(&mut socket, 400, "Bad Request", "Invalid widget ID").await;
                return;
            }

            match method {
                "POST" => {
                    let is_json = content_type
                        .as_deref()
                        .map(|ct| ct.starts_with("application/json"))
                        .unwrap_or(false);
                    if !is_json {
                        write_http_response(
                            &mut socket,
                            415,
                            "Unsupported Media Type",
                            "Content-Type must be application/json",
                        )
                        .await;
                        return;
                    }

                    let mut ttl_ms: Option<u64> = None;
                    let mut replace = false;
                    for pair in query.split('&') {
                        if let Some((k, v)) = pair.split_once('=') {
                            match k {
                                "ttl_ms" => ttl_ms = v.parse::<u64>().ok(),
                                "replace" => replace = v == "true" || v == "1",
                                _ => {}
                            }
                        }
                    }

                    match serde_json::from_str::<Value>(body) {
                        Ok(Value::Object(map)) => {
                            store.set_many_with_options(widget_id, map, replace, ttl_ms);
                            debug!(%peer, widget = %widget_id, ?ttl_ms, replace, "HTTP state update");
                            write_http_response(&mut socket, 200, "OK", "OK").await;
                        }
                        _ => {
                            write_http_response(&mut socket, 400, "Bad Request", "Expected JSON object").await;
                        }
                    }
                }
                "DELETE" => {
                    store.clear_widget(widget_id);
                    debug!(%peer, widget = %widget_id, "HTTP state cleared");
                    write_http_response(&mut socket, 200, "OK", "Cleared").await;
                }
                _ => {
                    write_http_response(&mut socket, 405, "Method Not Allowed", "Use POST or DELETE").await;
                }
            }
        });
    }
}

async fn write_http_response(
    socket: &mut tokio::net::TcpStream,
    code: u16,
    reason: &str,
    body: &str,
) {
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = socket.write_all(resp.as_bytes()).await;
}

/// Optional UDP OSC receiver storing incoming OSC values under `osc.<address>`.
async fn run_osc_receiver(port: u16, store: WidgetStateStore) -> anyhow::Result<()> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let socket = crate::netbind::bind_udp(addr, "widget osc").await?;
    info!(%addr, "Widget Host UDP OSC receiver listening");

    let mut buf = vec![0u8; 65_535];
    loop {
        let (len, _) = socket.recv_from(&mut buf).await?;
        if let Ok((_, packet)) = rosc::decoder::decode_udp(&buf[..len]) {
            ingest_osc_packet(&store, packet);
        }
    }
}

fn ingest_osc_packet(store: &WidgetStateStore, packet: OscPacket) {
    match packet {
        OscPacket::Message(msg) => {
            if let Some(first) = msg.args.into_iter().next() {
                let val = match first {
                    OscType::Bool(b) => Value::Bool(b),
                    OscType::Int(i) => Value::from(i),
                    OscType::Float(f) => Value::from(f),
                    OscType::String(s) => Value::String(s),
                    _ => return,
                };
                store.set("osc", &msg.addr, val);
            }
        }
        OscPacket::Bundle(bundle) => {
            for p in bundle.content {
                ingest_osc_packet(store, p);
            }
        }
    }
}
