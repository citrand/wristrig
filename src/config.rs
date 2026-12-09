//! Configuration schema and loader for `wristrig.json`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Top-level application configuration loaded from `wristrig.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_language")]
    pub language: String,
    /// When true, opens a debug console window and outputs tracing logs.
    #[serde(default)]
    pub debug_console: bool,
    /// How themes show the date: `auto` (follows the language) or a format id from
    /// `datefmt::FORMATS` (`en`, `dmy`, `ja`, `ja_short`, `iso`).
    #[serde(default = "default_date_format")]
    pub date_format: String,
    /// Let a theme that fixes its own date format keep it. Off: the setting above always wins.
    #[serde(default = "default_true_flag")]
    pub theme_date_format: bool,
    #[serde(default, rename = "theme", alias = "skin")]
    pub skin: SkinConfig,
    #[serde(default)]
    pub wrist: WristConfig,
    #[serde(default, rename = "apps", alias = "widgets")]
    pub widgets: WidgetHostConfig,
    #[serde(default)]
    pub notifications: HudNotificationConfig,
    #[serde(default)]
    pub updates: UpdateConfig,
    #[serde(default)]
    pub compat: CompatConfig,
    #[serde(default)]
    pub actions: Vec<ActionConfig>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            language: default_language(),
            debug_console: false,
            date_format: default_date_format(),
            theme_date_format: true,
            skin: SkinConfig::default(),
            wrist: WristConfig::default(),
            widgets: WidgetHostConfig::default(),
            notifications: HudNotificationConfig::default(),
            updates: UpdateConfig::default(),
            compat: CompatConfig::default(),
            actions: Vec::new(),
        }
    }
}

impl AppConfig {
    /// Load configuration from a JSON file on disk.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path_ref = path.as_ref();
        let raw = fs::read_to_string(path_ref)
            .with_context(|| format!("failed to read config file: {}", path_ref.display()))?;
        let config: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse config JSON: {}", path_ref.display()))?;
        Ok(config)
    }

    /// Save configuration to `<app_root>/wristrig.json` (never overwrites `wristrig.example.json`).
    pub fn save_user_config(&self) -> Result<()> {
        let path = resolve_app_root().join("wristrig.json");
        let json = serde_json::to_string_pretty(self)
            .context("failed to serialize AppConfig to JSON")?;
        fs::write(&path, json)
            .with_context(|| format!("failed to write config file: {}", path.display()))?;
        Ok(())
    }

    /// Return the path of the active config file (`wristrig.json` or `wristrig.example.json`).
    pub fn active_config_path() -> std::path::PathBuf {
        let root = resolve_app_root();
        let primary = root.join("wristrig.json");
        if primary.exists() {
            return primary;
        }
        root.join("wristrig.example.json")
    }

    /// Load `wristrig.json` if present, otherwise fall back to `wristrig.example.json` or defaults.
    pub fn load_default() -> Result<Self> {
        let path = Self::active_config_path();
        if path.exists() {
            return Self::load_from_path(path);
        }

        Ok(Self::default())
    }
}

/// Resolve the application root directory containing `themes/` (or legacy `skins/`) and `wristrig.json`.
/// Works whether launched from the repo root or directly from `target/debug/wristrig.exe`.
pub fn resolve_app_root() -> std::path::PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if cwd.join("themes").is_dir() || cwd.join("skins").is_dir() {
        return cwd;
    }

    if let Ok(exe) = std::env::current_exe() {
        for ancestor in exe.ancestors().skip(1).take(4) {
            if ancestor.join("themes").is_dir() || ancestor.join("skins").is_dir() {
                return ancestor.to_path_buf();
            }
        }
    }

    cwd
}

/// Visual skin state mode (kept for internal events).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[allow(dead_code)]
pub enum SkinState {
    Hidden,
    Shade,
    Watch,
    Expanded,
}

impl Default for SkinState {
    fn default() -> Self {
        Self::Watch
    }
}

/// Theme loading and color accent settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkinConfig {
    #[serde(default = "default_skin_name")]
    pub active: String,
    #[serde(default = "default_theme_name", rename = "color", alias = "theme")]
    pub theme: String,
    #[serde(default = "default_skin_state")]
    pub default_state: String,
    #[serde(default = "default_true")]
    pub hot_reload: bool,
}

impl Default for SkinConfig {
    fn default() -> Self {
        Self {
            active: default_skin_name(),
            theme: default_theme_name(),
            default_state: default_skin_state(),
            hot_reload: true,
        }
    }
}

/// Widget Host IPC and managed/external widget enablement configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetHostConfig {
    #[serde(default = "default_widget_ws_port")]
    pub ws_port: u16,
    #[serde(default = "default_widget_http_port")]
    pub http_port: u16,
    #[serde(default)]
    pub osc_receive_enabled: bool,
    #[serde(default = "default_widget_osc_port")]
    pub osc_receive_port: u16,
    /// Unified list of enabled widget IDs (applies to both Managed and External widgets).
    #[serde(default)]
    pub enabled: Vec<String>,
    /// Pinned favorite widget IDs shown in a theme's `favorites_bar` (Android-style Home Dock).
    #[serde(default)]
    pub favorites: Vec<String>,
    /// User-arranged Android-style Home Board placements (`home_board` grid cells).
    #[serde(default)]
    pub home_board: Vec<HomeBoardItem>,
    /// Legacy alias for enabled Managed widgets (merged with `enabled` on load).
    #[serde(default)]
    pub managed: Vec<String>,
    /// Per-widget module settings persisted by the unified settings registry (`widget_id -> key -> value`).
    #[serde(default)]
    pub settings: HashMap<String, HashMap<String, serde_json::Value>>,
}

impl WidgetHostConfig {
    /// Return true if `id` is enabled in either `enabled` or legacy `managed`.
    pub fn is_enabled(&self, id: &str) -> bool {
        self.enabled.iter().any(|x| x == id) || self.managed.iter().any(|x| x == id)
    }

    /// Toggle `id` in `enabled` (and clean up legacy `managed`), returning the new enabled state.
    pub fn toggle_enabled(&mut self, id: &str) -> bool {
        let currently = self.is_enabled(id);
        self.managed.retain(|x| x != id);
        if currently {
            self.enabled.retain(|x| x != id);
            false
        } else {
            self.enabled.push(id.to_string());
            true
        }
    }
    /// Return true if `id` is pinned in `favorites`.
    pub fn is_favorite(&self, id: &str) -> bool {
        self.favorites.iter().any(|x| x == id)
    }

    /// Toggle `id` in `favorites`, returning the new pinned state.
    pub fn toggle_favorite(&mut self, id: &str) -> bool {
        if self.is_favorite(id) {
            self.favorites.retain(|x| x != id);
            false
        } else {
            self.favorites.push(id.to_string());
            true
        }
    }
}

impl Default for WidgetHostConfig {
    fn default() -> Self {
        Self {
            ws_port: default_widget_ws_port(),
            http_port: default_widget_http_port(),
            osc_receive_enabled: false,
            osc_receive_port: default_widget_osc_port(),
            enabled: Vec::new(),
            favorites: Vec::new(),
            home_board: Vec::new(),
            managed: Vec::new(),
            settings: HashMap::new(),
        }
    }
}

/// A single item (App shortcut or inline Home Widget embed) placed on an Android-style `home_board`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HomeBoardItem {
    pub col: usize,
    pub row: usize,
    #[serde(default = "default_span_one")]
    pub span_x: usize,
    #[serde(default = "default_span_one")]
    pub span_y: usize,
    /// `"app"` (shortcut tile) or `"embed"` (inline home widget card).
    pub kind: String,
    pub app_id: String,
    #[serde(default)]
    pub variant: Option<String>,
}

fn default_span_one() -> usize {
    1
}

/// What the main panel is mounted on: a controller, the headset, or a spot in the play space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WristHand {
    Left,
    Right,
    /// Follows the headset, in front of the face.
    Head,
    /// Stays where it was put in the play space.
    World,
}

impl WristHand {
    /// Whether the panel rides on a controller (and so shows when the wrist is raised).
    pub fn is_controller(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

impl Default for WristHand {
    fn default() -> Self {
        Self::Left
    }
}

/// Ergonomic mounting preset on the wrist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WristPreset {
    BackOfWrist,
    InnerWrist,
}

impl Default for WristPreset {
    fn default() -> Self {
        Self::BackOfWrist
    }
}

/// Wrist attachment transform, curvature, and gaze hysteresis settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WristConfig {
    #[serde(default)]
    pub hand: WristHand,
    #[serde(default)]
    pub preset: WristPreset,
    #[serde(default = "default_position_offset")]
    pub position_offset: [f32; 3],
    #[serde(default = "default_rotation_offset")]
    pub rotation_offset: [f32; 3],
    /// Offset from the default spot in front of the face while `hand` is `head`.
    #[serde(default)]
    pub head_position_offset: [f32; 3],
    #[serde(default)]
    pub head_rotation_offset: [f32; 3],
    /// Pose in the play space while `hand` is `world`. Unset until the panel is first placed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_position: Option<[f32; 3]>,
    #[serde(default)]
    pub world_rotation: [f32; 3],
    /// Panel width while it is on a wrist (`hand` is `left` or `right`).
    #[serde(default = "default_width_meters")]
    pub width_meters: f32,
    /// Panel width while `hand` is `head`.
    #[serde(default = "default_head_width_meters")]
    pub head_width_meters: f32,
    /// Panel width while `hand` is `world`.
    #[serde(default = "default_world_width_meters")]
    pub world_width_meters: f32,
    /// How solid panel backgrounds are (0..1). Text, icons and controls are always drawn solid.
    #[serde(default = "default_opacity")]
    pub opacity: f32,
    #[serde(default = "default_curvature")]
    pub curvature: f32,
    #[serde(default = "default_show_angle_deg")]
    pub show_angle_deg: f32,
    #[serde(default = "default_hide_angle_deg")]
    pub hide_angle_deg: f32,
}

impl WristConfig {
    /// Smallest and largest panel width (metres) that makes sense for the current mount.
    pub fn mount_width_range(&self) -> (f32, f32) {
        match self.hand {
            WristHand::Left | WristHand::Right => (0.08, 0.30),
            WristHand::Head => (0.10, 0.80),
            WristHand::World => (0.10, 2.00),
        }
    }

    /// Panel width for the current mount. Each mount keeps its own size.
    pub fn mount_width(&self) -> f32 {
        let (min, max) = self.mount_width_range();
        match self.hand {
            WristHand::Left | WristHand::Right => self.width_meters,
            WristHand::Head => self.head_width_meters,
            WristHand::World => self.world_width_meters,
        }
        .clamp(min, max)
    }

    /// Store a panel width for the current mount only.
    pub fn set_mount_width(&mut self, width_meters: f32) {
        let (min, max) = self.mount_width_range();
        let width = width_meters.clamp(min, max);
        match self.hand {
            WristHand::Left | WristHand::Right => self.width_meters = width,
            WristHand::Head => self.head_width_meters = width,
            WristHand::World => self.world_width_meters = width,
        }
    }
}

impl Default for WristConfig {
    fn default() -> Self {
        Self {
            hand: WristHand::Left,
            preset: WristPreset::BackOfWrist,
            position_offset: default_position_offset(),
            rotation_offset: default_rotation_offset(),
            head_position_offset: [0.0; 3],
            head_rotation_offset: [0.0; 3],
            world_position: None,
            world_rotation: [0.0; 3],
            width_meters: default_width_meters(),
            head_width_meters: default_head_width_meters(),
            world_width_meters: default_world_width_meters(),
            opacity: default_opacity(),
            curvature: default_curvature(),
            show_angle_deg: default_show_angle_deg(),
            hide_angle_deg: default_hide_angle_deg(),
        }
    }
}

/// Third-party protocol compatibility configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompatConfig {
    #[serde(default)]
    pub notification_bridge: NotificationCompatConfig,
}

/// Optional compatibility listener settings for external VR notification protocols.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationCompatConfig {
    #[serde(default)]
    pub websocket_enabled: bool,
    #[serde(default = "default_compat_ws_port")]
    pub websocket_port: u16,
    #[serde(default)]
    pub udp_enabled: bool,
    #[serde(default = "default_compat_udp_port")]
    pub udp_port: u16,
}

impl Default for NotificationCompatConfig {
    fn default() -> Self {
        Self {
            websocket_enabled: false,
            websocket_port: default_compat_ws_port(),
            udp_enabled: false,
            udp_port: default_compat_udp_port(),
        }
    }
}

/// Action entry configured in `wristrig.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionConfig {
    pub id: String,
    pub label: String,
    #[serde(default = "default_action_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(flatten)]
    pub transport: ActionTransport,
}

/// Typed argument for OSC action payloads.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "lowercase")]
pub enum OscArgValue {
    Bool(bool),
    Int(i32),
    Float(f32),
    String(String),
}

/// Supported action transports.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum ActionTransport {
    Osc {
        target: String,
        address: String,
        #[serde(default)]
        args: Vec<OscArgValue>,
    },
    Http {
        #[serde(default = "default_http_method")]
        method: String,
        url: String,
        #[serde(default)]
        body: Option<serde_json::Value>,
    },
    Ws {
        url: String,
        message: String,
    },
    Launch {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Hotkey {
        keys: Vec<String>,
    },
}

fn default_skin_name() -> String {
    "vision-glass".to_string()
}

fn default_theme_name() -> String {
    "blue".to_string()
}

fn default_skin_state() -> String {
    "compact".to_string()
}

fn default_widget_ws_port() -> u16 {
    42100
}

fn default_widget_http_port() -> u16 {
    42101
}

fn default_widget_osc_port() -> u16 {
    9001
}

fn default_true() -> bool {
    true
}

fn default_position_offset() -> [f32; 3] {
    [0.0, 0.0, 0.0]
}

fn default_rotation_offset() -> [f32; 3] {
    [0.0, 0.0, 0.0]
}

fn default_width_meters() -> f32 {
    0.14
}

fn default_date_format() -> String {
    "auto".to_string()
}

fn default_true_flag() -> bool {
    true
}

fn default_head_width_meters() -> f32 {
    0.30
}

fn default_world_width_meters() -> f32 {
    0.45
}

fn default_opacity() -> f32 {
    1.0
}

fn default_curvature() -> f32 {
    0.08
}

fn default_show_angle_deg() -> f32 {
    55.0
}

fn default_hide_angle_deg() -> f32 {
    75.0
}

fn default_compat_ws_port() -> u16 {
    42070
}

fn default_compat_udp_port() -> u16 {
    42069
}

fn default_action_timeout_ms() -> u64 {
    1500
}

/// HMD-attached floating notification toast settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudNotificationConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// `"bottom"` or `"top"` in the user's HMD field of view.
    #[serde(default = "default_notif_position")]
    pub position: String,
    /// Default display duration per toast in seconds (clamped 1.5..=15.0).
    #[serde(default = "default_notif_duration_sec")]
    pub duration_sec: f32,
}

impl Default for HudNotificationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            position: default_notif_position(),
            duration_sec: default_notif_duration_sec(),
        }
    }
}

/// Zero-cost GitHub Releases core updater and static `registry.json` catalog settings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateConfig {
    #[serde(default = "default_true")]
    pub check_on_startup: bool,
    /// GitHub `owner/repo` checked via GitHub Releases API for WristRig core updates + release notes.
    #[serde(default = "default_core_repo")]
    pub core_repo: String,
    /// Static `registry.json` catalog URLs (or local file paths) for Apps & Themes discovery.
    #[serde(default = "default_catalog_urls")]
    pub catalog_urls: Vec<String>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            check_on_startup: true,
            core_repo: default_core_repo(),
            catalog_urls: default_catalog_urls(),
        }
    }
}

fn default_core_repo() -> String {
    "citrand/wristrig".to_string()
}

fn default_catalog_urls() -> Vec<String> {
    vec!["https://raw.githubusercontent.com/citrand/wristrig/main/registry.json".to_string()]
}

fn default_language() -> String {
    "auto".to_string()
}

fn default_notif_position() -> String {
    "bottom".to_string()
}

fn default_notif_duration_sec() -> f32 {
    4.0
}

fn default_http_method() -> String {
    "POST".to_string()
}
