//! Configuration schema and loader for `wristrig.json`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// Top-level application configuration loaded from `wristrig.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    /// Which shape of settings file this is. A file from an older version (or one with no
    /// number at all) is brought up to `SETTINGS_VERSION` when it is loaded.
    #[serde(default)]
    pub settings_version: u32,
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
            settings_version: SETTINGS_VERSION,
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

/// The current shape of the settings file. Raise it together with a step in
/// `AppConfig::bring_up_to_date` whenever a setting changes its name, unit or meaning, so
/// people who update keep what they had set.
pub const SETTINGS_VERSION: u32 = 2;

impl AppConfig {
    /// Carry settings written by an older version over to the current shape. Version 0 is
    /// every file from before the number existed; nothing in it needs converting.
    fn bring_up_to_date(&mut self) {
        // Steps run oldest first; add the next one as `if self.settings_version < 3 { ... }`.
        if self.settings_version < 2 {
            // Themes moved to a catalog of their own. A settings file saved before that lists
            // only the app catalog, so the themes would never show up for people who update.
            for url in default_catalog_urls() {
                if !self.updates.catalog_urls.contains(&url) {
                    self.updates.catalog_urls.push(url);
                }
            }
        }
        // A file from a newer version keeps its number: it is read as far as it is understood.
        if self.settings_version < SETTINGS_VERSION {
            self.settings_version = SETTINGS_VERSION;
        }
    }

    /// Load configuration from a JSON file on disk.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self> {
        let path_ref = path.as_ref();
        let raw = fs::read_to_string(path_ref)
            .with_context(|| format!("failed to read config file: {}", path_ref.display()))?;
        let config: Self = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse config JSON: {}", path_ref.display()))?;
        Ok(config)
    }

    /// Save configuration to `wristrig.json` in the user data folder (see [`user_data_dir`]).
    pub fn save_user_config(&self) -> Result<()> {
        let dir = user_data_dir();
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create settings folder: {}", dir.display()))?;
        let path = dir.join("wristrig.json");
        let json = serde_json::to_string_pretty(self)
            .context("failed to serialize AppConfig to JSON")?;
        write_replacing(&path, &json)
            .with_context(|| format!("failed to write config file: {}", path.display()))?;
        Ok(())
    }

    /// Return the path of the active config file (`wristrig.json` or `wristrig.example.json`).
    pub fn active_config_path() -> std::path::PathBuf {
        let primary = user_data_dir().join("wristrig.json");
        if primary.exists() {
            return primary;
        }
        resolve_app_root().join("wristrig.example.json")
    }

    /// Load the settings, or the built-in safe mode settings when the file cannot be read.
    /// An unreadable `wristrig.json` is moved aside first, so nothing the user wrote is lost
    /// and later saves cannot be mistaken for it.
    pub fn load_or_safe_mode() -> (Self, Option<crate::safe_mode::Reason>) {
        Self::load_or_safe_mode_at(&user_data_dir(), &resolve_app_root())
    }

    /// `data` holds the user's `wristrig.json`; `root` is the install folder, which older
    /// versions kept the settings in and which ships `wristrig.example.json`.
    pub(crate) fn load_or_safe_mode_at(data: &Path, root: &Path) -> (Self, Option<crate::safe_mode::Reason>) {
        let primary = data.join("wristrig.json");
        adopt_install_folder_settings(&primary, &root.join("wristrig.json"));
        let path = if primary.exists() { primary.clone() } else { root.join("wristrig.example.json") };
        if !path.exists() {
            return (Self::default(), None);
        }
        match Self::load_from_path(&path) {
            Ok(mut cfg) => {
                cfg.bring_up_to_date();
                (cfg, None)
            }
            Err(err) => {
                eprintln!("settings could not be loaded, starting in safe mode: {err:#}");
                let kept_as = (path == primary).then(|| set_aside(&primary)).flatten();
                let safe = crate::safe_mode::settings();
                if kept_as.is_some() {
                    // Take the file's place at once, or the next start would carry the same
                    // unreadable file over from the install folder again.
                    if let Ok(json) = serde_json::to_string_pretty(&safe) {
                        let _ = write_replacing(&primary, &json);
                    }
                }
                (safe, Some(crate::safe_mode::Reason::Settings { kept_as }))
            }
        }
    }
}

/// Where the user's settings live: `%APPDATA%\WristRig`, so they survive unpacking a new
/// version into a different folder. `WRISTRIG_DATA_DIR` overrides it. Development builds keep
/// using the install folder, so they never touch the settings of an installed copy.
pub fn user_data_dir() -> std::path::PathBuf {
    if let Some(dir) = std::env::var_os("WRISTRIG_DATA_DIR").filter(|d| !d.is_empty()) {
        return dir.into();
    }
    if cfg!(debug_assertions) {
        return resolve_app_root();
    }
    match std::env::var_os("APPDATA").filter(|d| !d.is_empty()) {
        Some(base) => std::path::PathBuf::from(base).join("WristRig"),
        None => resolve_app_root(),
    }
}

/// First start after the settings moved out of the install folder: copy the old file across.
/// The old file stays where it is, so an older version in that folder keeps working.
fn adopt_install_folder_settings(primary: &Path, old: &Path) {
    if primary == old || primary.exists() || !old.is_file() {
        return;
    }
    if let Some(dir) = primary.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Err(err) = fs::copy(old, primary) {
        eprintln!("could not carry the settings over from {}: {err}", old.display());
    }
}

/// Write a file by writing a neighbour and renaming it over the target, so a crash or power
/// loss in the middle leaves the old file rather than half of the new one.
fn write_replacing(path: &Path, contents: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, contents)?;
    fs::rename(&tmp, path).or_else(|_| {
        // Renaming over an existing file can be refused (e.g. it is open elsewhere).
        let direct = fs::write(path, contents);
        let _ = fs::remove_file(&tmp);
        direct
    })
}

/// Move an unreadable settings file out of the way; returns the new file name.
fn set_aside(path: &Path) -> Option<String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = format!("wristrig.broken-{stamp}.json");
    fs::rename(path, path.with_file_name(&name)).ok().map(|_| name)
}

#[cfg(test)]
mod safe_mode_tests {
    #[test]
    fn an_older_settings_file_is_brought_up_to_the_current_version() {
        let dir = std::env::temp_dir().join(format!("wristrig-ver-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("wristrig.json"), r#"{ "language": "ja" }"#).unwrap();
        let (cfg, reason) = super::AppConfig::load_or_safe_mode_at(&dir, &dir);
        assert!(reason.is_none());
        assert_eq!((cfg.language.as_str(), cfg.settings_version), ("ja", super::SETTINGS_VERSION));

        // A file saved by 0.1.13 or 0.1.14 names only the app catalog and gains the themes one,
        // keeping any catalog the user added; a current file is left exactly as it is.
        let old = r#"{ "settings_version": 1, "updates": { "catalog_urls": ["https://raw.githubusercontent.com/citrand/wristrig/main/registry.json", "https://example.com/mine.json"] } }"#;
        std::fs::write(dir.join("wristrig.json"), old).unwrap();
        let urls = super::AppConfig::load_or_safe_mode_at(&dir, &dir).0.updates.catalog_urls;
        assert_eq!(urls.len(), 3, "{urls:?}");
        assert!(urls.iter().any(|u| u.contains("wristrig-themes")) && urls.iter().any(|u| u.contains("example.com")));
        let current = r#"{ "settings_version": 2, "updates": { "catalog_urls": ["https://example.com/only.json"] } }"#;
        std::fs::write(dir.join("wristrig.json"), current).unwrap();
        assert_eq!(super::AppConfig::load_or_safe_mode_at(&dir, &dir).0.updates.catalog_urls, ["https://example.com/only.json"]);
        std::fs::write(dir.join("wristrig.json"), r#"{ "settings_version": 99 }"#).unwrap();
        assert_eq!(super::AppConfig::load_or_safe_mode_at(&dir, &dir).0.settings_version, 99);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;
    use crate::safe_mode::{Reason, THEME_ID};

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("wristrig-cfg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn readable_settings_load_normally_and_old_files_gain_new_defaults() {
        let dir = scratch("ok");
        fs::write(dir.join("wristrig.json"), r#"{ "language": "ja", "theme": { "active": "mine" } }"#).unwrap();
        let (cfg, reason) = AppConfig::load_or_safe_mode_at(&dir, &dir);
        assert_eq!(reason, None);
        assert_eq!((cfg.language.as_str(), cfg.skin.active.as_str()), ("ja", "mine"));
        assert!(cfg.theme_date_format, "a field the old file does not have takes its default");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_settings_start_safe_mode_and_are_kept_aside() {
        let dir = scratch("broken");
        fs::write(dir.join("wristrig.json"), "{ \"language\": \"ja\", ").unwrap();
        let (cfg, reason) = AppConfig::load_or_safe_mode_at(&dir, &dir);
        assert_eq!(cfg.skin.active, THEME_ID);
        let Some(Reason::Settings { kept_as: Some(name) }) = reason else { panic!("{reason:?}") };
        // Readable settings take its place, so the next start does not trip over it again.
        let (again, reason) = AppConfig::load_or_safe_mode_at(&dir, &dir);
        assert_eq!((again.skin.active.as_str(), reason), (THEME_ID, None));
        assert_eq!(fs::read_to_string(dir.join(&name)).unwrap(), "{ \"language\": \"ja\", ");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_in_the_install_folder_are_carried_over_once() {
        let dir = scratch("adopt");
        let (data, root) = (dir.join("data").join("WristRig"), dir.join("install"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("wristrig.json"), r#"{ "language": "ja", "apps": { "settings": { "media": { "step": 5 } } } }"#).unwrap();

        let (cfg, reason) = AppConfig::load_or_safe_mode_at(&data, &root);
        assert_eq!(reason, None);
        assert_eq!(cfg.language, "ja");
        assert_eq!(cfg.widgets.settings["media"]["step"], 5, "app settings travel with the file");
        assert!(root.join("wristrig.json").exists(), "the old file is left for older versions");

        // From now on the user data folder wins; a stale file in another install changes nothing.
        fs::write(data.join("wristrig.json"), r#"{ "language": "en" }"#).unwrap();
        let other = dir.join("other-install");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("wristrig.json"), r#"{ "language": "ja" }"#).unwrap();
        assert_eq!(AppConfig::load_or_safe_mode_at(&data, &other).0.language, "en");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_install_without_user_settings_uses_the_shipped_example() {
        let dir = scratch("example");
        let (data, root) = (dir.join("data"), dir.join("install"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("wristrig.example.json"), r#"{ "language": "ja" }"#).unwrap();
        let (cfg, reason) = AppConfig::load_or_safe_mode_at(&data, &root);
        assert_eq!((cfg.language.as_str(), reason), ("ja", None));
        assert!(!data.join("wristrig.json").exists(), "nothing is written until the user changes something");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_settings_file_is_a_first_start_not_safe_mode() {
        let dir = scratch("none");
        let (cfg, reason) = AppConfig::load_or_safe_mode_at(&dir, &dir);
        assert_eq!(reason, None);
        assert_ne!(cfg.skin.active, THEME_ID);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_replaces_the_file_whole_and_leaves_no_temporary() {
        let dir = scratch("save");
        let path = dir.join("wristrig.json");
        fs::write(&path, "old").unwrap();
        write_replacing(&path, "new").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        assert!(!dir.join("wristrig.json.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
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
    "riot".to_string()
}

fn default_theme_name() -> String {
    "acid".to_string()
}

fn default_skin_state() -> String {
    "face".to_string()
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
    vec![
        "https://raw.githubusercontent.com/citrand/wristrig/main/registry.json".to_string(),
        "https://raw.githubusercontent.com/citrand/wristrig-themes/main/registry.json".to_string(),
    ]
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
