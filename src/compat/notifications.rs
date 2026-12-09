//! Optional external VR notification protocol compatibility listeners (WebSocket and Legacy UDP).
//!
//! Both listeners are disabled by default and support custom ports in `wristrig.json`
//! so they do not conflict with other running VR notification tools.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use futures_util::StreamExt;
use serde::Deserialize;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tracing::{debug, info, warn};

use crate::config::NotificationCompatConfig;
use crate::events::{AppEvent, NotificationEvent};

/// Spawns optional WebSocket and Legacy UDP compatibility listeners for external VR notifications,
/// supporting live enable/disable toggling from VR Settings without restarting WristRig.
#[derive(Debug, Clone)]
pub struct NotificationCompatService {
    config: Arc<Mutex<NotificationCompatConfig>>,
    handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
    event_tx: broadcast::Sender<AppEvent>,
}

impl NotificationCompatService {
    pub fn new(config: NotificationCompatConfig, event_tx: broadcast::Sender<AppEvent>) -> Self {
        Self {
            config: Arc::new(Mutex::new(config)),
            handles: Arc::new(Mutex::new(Vec::new())),
            event_tx,
        }
    }

    /// Spawn enabled compatibility listeners onto the Tokio runtime.
    pub fn spawn_if_enabled(&self) {
        let cfg = self.config.lock().map(|g| g.clone()).unwrap_or_default();
        self.apply_config(cfg);
    }

    /// Live-reconfigure compatibility listeners (aborts old listeners and spawns newly enabled ones).
    pub fn apply_config(&self, new_cfg: NotificationCompatConfig) {
        if let Ok(mut guard) = self.config.lock() {
            *guard = new_cfg.clone();
        }
        if let Ok(mut hs) = self.handles.lock() {
            for h in hs.drain(..) {
                h.abort();
            }
            if new_cfg.websocket_enabled {
                let port = new_cfg.websocket_port;
                let tx = self.event_tx.clone();
                hs.push(tokio::spawn(async move {
                    if let Err(err) = run_websocket_listener(port, tx).await {
                        warn!(port, error = %err, "notification compatibility WebSocket listener exited");
                    }
                }));
            }
            if new_cfg.udp_enabled {
                let port = new_cfg.udp_port;
                let tx = self.event_tx.clone();
                hs.push(tokio::spawn(async move {
                    if let Err(err) = run_udp_listener(port, tx).await {
                        warn!(port, error = %err, "notification compatibility UDP listener exited");
                    }
                }));
            }
        }
    }
}

/// WebSocket command envelope for external VR notification compatibility payloads.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WsCommandEnvelope {
    #[serde(default)]
    sender: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    json_data: Option<String>,
}

/// Notification payload fields shared by WebSocket `jsonData` and Legacy UDP JSON messages.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawCompatNotification {
    #[serde(default)]
    title: String,
    #[serde(default)]
    content: String,
    #[serde(default)]
    source_app: Option<String>,
    #[serde(default)]
    timeout: Option<f32>,
    #[serde(default)]
    opacity: Option<f32>,
    #[serde(default)]
    volume: Option<f32>,
    #[serde(default)]
    use_base64_icon: bool,
}

impl RawCompatNotification {
    fn into_event(self, fallback_source: &str) -> NotificationEvent {
        let timeout_ms = self
            .timeout
            .map(|secs| (secs.max(0.5) * 1000.0) as u64)
            .unwrap_or(3500);
        NotificationEvent {
            title: if self.title.is_empty() {
                "Notification".to_string()
            } else {
                self.title
            },
            content: self.content,
            source: self
                .source_app
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| fallback_source.to_string()),
            timeout_ms,
            opacity: self.opacity,
            volume: self.volume,
            use_base64_icon: self.use_base64_icon,
        }
    }
}

async fn run_websocket_listener(port: u16, event_tx: broadcast::Sender<AppEvent>) -> anyhow::Result<()> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let listener = crate::netbind::bind_tcp(addr, "notification websocket").await?;
    info!(%addr, "notification compatibility WebSocket listener bound");

    loop {
        let (stream, peer) = listener.accept().await?;
        let tx = event_tx.clone();
        tokio::spawn(async move {
            let mut client_name = "compat-ws".to_string();
            let callback = |req: &Request, response: Response| {
                if let Some(query) = req.uri().query() {
                    for pair in query.split('&') {
                        if let Some((k, v)) = pair.split_once('=') {
                            if k == "client" && !v.is_empty() {
                                client_name = v.to_string();
                            }
                        }
                    }
                }
                Ok(response)
            };

            let ws_stream = match tokio_tungstenite::accept_hdr_async(stream, callback).await {
                Ok(ws) => ws,
                Err(err) => {
                    debug!(%peer, error = %err, "WebSocket handshake failed");
                    return;
                }
            };

            debug!(%peer, client = %client_name, "notification compatibility WebSocket client connected");
            let (_, mut read) = ws_stream.split();

            while let Some(msg) = read.next().await {
                match msg {
                    Ok(tokio_tungstenite::tungstenite::Message::Text(text)) => {
                        if let Some(notif) = parse_ws_notification(&text, &client_name) {
                            let _ = tx.send(AppEvent::Notification(notif));
                        }
                    }
                    Ok(tokio_tungstenite::tungstenite::Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(err) => {
                        debug!(%peer, error = %err, "WebSocket read error");
                        break;
                    }
                }
            }
        });
    }
}

async fn run_udp_listener(port: u16, event_tx: broadcast::Sender<AppEvent>) -> anyhow::Result<()> {
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let socket = crate::netbind::bind_udp(addr, "notification udp").await?;
    info!(%addr, "notification compatibility UDP listener bound");

    let mut buf = vec![0u8; 65_535];
    loop {
        let (len, peer) = socket.recv_from(&mut buf).await?;
        let text = match std::str::from_utf8(&buf[..len]) {
            Ok(s) => s,
            Err(_) => {
                debug!(%peer, "ignoring non-UTF-8 UDP payload");
                continue;
            }
        };

        match serde_json::from_str::<RawCompatNotification>(text) {
            Ok(raw) => {
                let event = raw.into_event("compat-udp");
                let _ = event_tx.send(AppEvent::Notification(event));
            }
            Err(err) => {
                debug!(%peer, error = %err, "ignoring unrecognized UDP notification JSON");
            }
        }
    }
}

fn parse_ws_notification(text: &str, client_name: &str) -> Option<NotificationEvent> {
    if let Ok(envelope) = serde_json::from_str::<WsCommandEnvelope>(text) {
        if envelope.command.as_deref() == Some("SendNotification") {
            if let Some(json_data) = envelope.json_data {
                if let Ok(raw) = serde_json::from_str::<RawCompatNotification>(&json_data) {
                    let source = envelope
                        .sender
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(client_name);
                    return Some(raw.into_event(source));
                }
            }
        }
    }

    serde_json::from_str::<RawCompatNotification>(text)
        .ok()
        .map(|raw| raw.into_event(client_name))
}
