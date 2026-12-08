//! Asynchronous launcher action dispatcher across OSC, HTTP/WS, Launch, and Hotkey transports.

pub mod hotkey;
pub mod http_ws;
pub mod launch;
pub mod osc;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use thiserror::Error;
use tokio::sync::broadcast;
use tracing::warn;

use crate::config::{ActionConfig, ActionTransport};
use crate::events::{ActionFeedbackEvent, ActionStatus, AppEvent};

/// Errors produced when executing a configured launcher action.
#[derive(Debug, Error)]
#[allow(dead_code)]
pub enum ActionError {
    #[error("action not found: {0}")]
    NotFound(String),
    #[error("action timed out after {0} ms")]
    Timeout(u64),
    #[error("transport error: {0}")]
    Transport(String),
}

/// Dispatches configured actions asynchronously with timeouts and reports feedback to the event bus.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ActionDispatcher {
    actions: Arc<Mutex<HashMap<String, ActionConfig>>>,
    event_tx: broadcast::Sender<AppEvent>,
}

impl ActionDispatcher {
    pub fn new(configs: Vec<ActionConfig>, event_tx: broadcast::Sender<AppEvent>) -> Self {
        let actions = configs.into_iter().map(|cfg| (cfg.id.clone(), cfg)).collect();
        Self {
            actions: Arc::new(Mutex::new(actions)),
            event_tx,
        }
    }

    /// Dynamically register additional actions discovered during live app rescan.
    pub fn register_actions(&self, configs: Vec<ActionConfig>) {
        if let Ok(mut map) = self.actions.lock() {
            for cfg in configs {
                map.insert(cfg.id.clone(), cfg);
            }
        }
    }

    /// Spawn asynchronous execution for a configured action by ID.
    #[allow(dead_code)]
    pub fn trigger(&self, action_id: &str) -> Result<(), ActionError> {
        let action = self
            .actions
            .lock()
            .ok()
            .and_then(|map| map.get(action_id).cloned())
            .ok_or_else(|| ActionError::NotFound(action_id.to_string()))?;

        let tx = self.event_tx.clone();
        tokio::spawn(async move {
            let _ = tx.send(AppEvent::ActionFeedback(ActionFeedbackEvent {
                action_id: action.id.clone(),
                status: ActionStatus::Running,
                message: "running".to_string(),
                response_json: None,
            }));

            let timeout = Duration::from_millis(action.timeout_ms.max(100));
            let result = tokio::time::timeout(timeout, execute_transport(&action.transport)).await;

            let feedback = match result {
                Ok(Ok((msg, response_json))) => ActionFeedbackEvent {
                    action_id: action.id.clone(),
                    status: ActionStatus::Active,
                    message: msg,
                    response_json,
                },
                Ok(Err(err)) => {
                    warn!(action_id = %action.id, error = %err, "action execution failed");
                    ActionFeedbackEvent {
                        action_id: action.id.clone(),
                        status: ActionStatus::Error,
                        message: err.to_string(),
                        response_json: None,
                    }
                }
                Err(_) => {
                    let err = ActionError::Timeout(action.timeout_ms);
                    warn!(action_id = %action.id, error = %err, "action execution timed out");
                    ActionFeedbackEvent {
                        action_id: action.id.clone(),
                        status: ActionStatus::Error,
                        message: err.to_string(),
                        response_json: None,
                    }
                }
            };

            let _ = tx.send(AppEvent::ActionFeedback(feedback));
        });

        Ok(())
    }
}

#[allow(dead_code)]
async fn execute_transport(
    transport: &ActionTransport,
) -> Result<(String, Option<serde_json::Value>), ActionError> {
    match transport {
        ActionTransport::Osc {
            target,
            address,
            args,
        } => osc::send_osc(target, address, args).await.map(|m| (m, None)),
        ActionTransport::Http { method, url, body } => {
            http_ws::send_http(method, url, body.as_ref()).await
        }
        ActionTransport::Ws { url, message } => http_ws::send_ws(url, message).await.map(|m| (m, None)),
        ActionTransport::Launch { program, args } => {
            launch::execute_launch(program, args).await.map(|m| (m, None))
        }
        ActionTransport::Hotkey { keys } => hotkey::dispatch_hotkey(keys).await.map(|m| (m, None)),
    }
}
