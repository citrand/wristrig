//! Internal event types shared across VR tracking, actions, compatibility listeners, and skins.

use serde::{Deserialize, Serialize};

use crate::config::SkinState;

/// Unified internal event bus message.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AppEvent {
    Telemetry(TelemetrySnapshot),
    Notification(NotificationEvent),
    ActionFeedback(ActionFeedbackEvent),
    SkinStateChanged(SkinState),
    RescanApps,
}

/// Battery status for a single tracked VR device.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeviceBattery {
    pub percent: Option<u8>,
    pub charging: bool,
}

/// Periodic telemetry snapshot pushed to the active skin.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TelemetrySnapshot {
    pub local_time_hhmm: String,
    pub local_time_seconds: String,
    pub local_date: String,
    pub session_elapsed_secs: u64,
    pub hmd_battery: DeviceBattery,
    pub left_controller_battery: DeviceBattery,
    pub right_controller_battery: DeviceBattery,
    pub fps: Option<f32>,
    pub frametime_ms: Option<f32>,
    pub media_summary: Option<String>,
}

/// Normalized notification item from internal sources or external compatibility listeners.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationEvent {
    pub title: String,
    pub content: String,
    pub source: String,
    pub timeout_ms: u64,
    pub opacity: Option<f32>,
    pub volume: Option<f32>,
    pub use_base64_icon: bool,
}

/// Execution state reported back to the active skin for a launcher action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActionStatus {
    Idle,
    Running,
    Active,
    Error,
}

/// Result and toggle feedback emitted after running an action.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionFeedbackEvent {
    pub action_id: String,
    pub status: ActionStatus,
    pub message: String,
    #[serde(default)]
    pub response_json: Option<serde_json::Value>,
}
