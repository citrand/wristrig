//! Widget manifest loader (`widgets/<id>/widget.json`) for both:
//! - Managed Widgets (`command` present): automatically launched and stopped with WristRig
//! - Declarative External Widgets (`command` omitted): registers actions/keys without spawning a process

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::config::{ActionConfig, ActionTransport, OscArgValue, WidgetHostConfig};
use crate::skin::{
    BoxProps, FloatingFrameStyle, FloatingWindowDef, GpuVideoSource, SkinCanvasConfig, SkinNode,
};
use crate::widgets::poller::OutboundPollSpec;
use crate::widgets::store::{WidgetStateStore, is_valid_widget_id};

/// Optional HTTP transport declaration inside `widget.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetHttpAction {
    #[serde(default = "default_post")]
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub body: Option<serde_json::Value>,
}

/// Optional OSC transport declaration inside `widget.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetOscAction {
    pub target: String,
    pub address: String,
    #[serde(default)]
    pub args: Vec<OscArgValue>,
}

/// Optional WebSocket transport declaration inside `widget.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetWsAction {
    pub url: String,
    pub message: String,
}

/// Optional Launch transport declaration inside `widget.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetLaunchAction {
    pub program: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// How a widget action should be presented when triggered from a skin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WidgetPresentation {
    /// Execute directly without opening a WristRig container (e.g., standalone apps like TrueFrame).
    #[default]
    Inline,
    /// Open inside a 3D floating window styled with the active skin's `floating_frame`.
    Floating,
    /// Open inside an in-panel modal.
    Modal,
}

/// Optional size/distance/layout overrides when `"presentation": "floating"` is used.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct WidgetFloatingOptions {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub width_meters: Option<f32>,
    #[serde(default)]
    pub distance_meters: Option<f32>,
    #[serde(default)]
    pub curvature: Option<f32>,
    #[serde(default)]
    pub canvas_width: Option<u32>,
    #[serde(default)]
    pub canvas_height: Option<u32>,
    /// When true, opening this floating widget spawns independent instances (`1..=4`) instead of toggling one.
    #[serde(default)]
    pub multi_instance: bool,
    /// Optional custom Flexbox body tree rendered inside the skin's floating frame.
    #[serde(default)]
    pub content: Option<SkinNode>,
    /// Optional default state name when `states` + `state_switch` are used inside `content`.
    #[serde(default)]
    pub default_state: Option<String>,
    /// Optional named sub-views switched via `set_state:<name>` inside this floating widget.
    #[serde(default)]
    pub states: HashMap<String, SkinNode>,
    /// Optional per-state physical & canvas size overrides (e.g. compact Flick vs wide TKL).
    #[serde(default)]
    pub state_sizes: HashMap<String, crate::skin::StateWindowSize>,
    /// Optional zero-copy GPU shared-texture video surface attached directly below the toolbar.
    #[serde(default)]
    pub video_source: Option<GpuVideoSource>,
    /// Optional host widget ID to delegate lifecycle events (`slot_shown` / `slot_closed`) to.
    #[serde(default)]
    pub host_widget: Option<String>,
    /// Optional payload forwarded alongside delegated lifecycle events (e.g. PWA URL).
    #[serde(default)]
    pub host_payload: Option<serde_json::Value>,
}

/// Declarative action entry inside `widgets/<id>/widget.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetActionDecl {
    pub label: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub state_key: Option<String>,
    #[serde(default)]
    pub presentation: WidgetPresentation,
    #[serde(default)]
    pub floating: Option<WidgetFloatingOptions>,
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default)]
    pub http: Option<WidgetHttpAction>,
    #[serde(default)]
    pub osc: Option<WidgetOscAction>,
    #[serde(default)]
    pub ws: Option<WidgetWsAction>,
    #[serde(default)]
    pub launch: Option<WidgetLaunchAction>,
}

/// Outbound HTTP polling configuration inside `widget.json` (`state.http`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetStateHttpConfig {
    pub url: String,
    #[serde(default = "default_poll_interval_ms")]
    pub interval_ms: u64,
    #[serde(default = "default_poll_timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "default_retry_interval_ms")]
    pub retry_interval_ms: u64,
}

/// Outbound state reading & field mapping configuration inside `widget.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetStateConfig {
    #[serde(default)]
    pub http: Option<WidgetStateHttpConfig>,
    #[serde(default)]
    pub map: HashMap<String, String>,
    #[serde(default = "default_true")]
    pub apply_action_response: bool,
}

/// Declarative setting item inside `widgets/<id>/widget.json` (`settings` array).
/// Automatically merged into WristRig's unified Settings panel and persisted in `wristrig.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetSettingDecl {
    pub key: String,
    pub label: String,
    /// `"toggle"`, `"select"`, or `"number"`.
    #[serde(default = "default_setting_kind")]
    pub kind: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub default: serde_json::Value,
    #[serde(default)]
    pub min: Option<f64>,
    #[serde(default)]
    pub max: Option<f64>,
    #[serde(default)]
    pub step: Option<f64>,
}

impl WidgetSettingDecl {
    fn slider_range(&self, current: f64) -> Option<NumericSettingRange> {
        let step = self.step.unwrap_or(1.0);
        let default = self.default.as_f64().unwrap_or(0.0);
        // Missing bounds remain optional for the buttons. Give the track a finite
        // window that also includes an existing value beyond its default window.
        let min = self.min.unwrap_or_else(|| {
            (self.max.unwrap_or(default).min(default) - 10.0 * step).min(current)
        });
        let max = self.max.unwrap_or_else(|| {
            (self.min.unwrap_or(default).max(default) + 10.0 * step).max(current)
        });
        let range = NumericSettingRange { min, max, step };
        range.is_valid().then_some(range)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct NumericSettingRange {
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

impl NumericSettingRange {
    pub fn is_valid(self) -> bool {
        let span = self.max - self.min;
        self.min < self.max
            && self.step.is_finite()
            && self.step > 0.0
            && (span / self.step).is_finite()
    }

    pub fn snap(self, value: f64) -> Option<f64> {
        if !value.is_finite() || !self.is_valid() {
            return None;
        }
        let value = value.clamp(self.min, self.max);
        let steps = ((value - self.min) / self.step).round();
        let snapped = steps.mul_add(self.step, self.min).clamp(self.min, self.max);
        // The maximum is reachable even when the last interval is shorter than a step.
        if self.max - value <= (snapped - value).abs() {
            return Some(self.max);
        }
        // Keep decimal steps readable in the value label and in setting_changed.
        let decimal_places = |n: f64| n.to_string().split_once('.').map_or(0, |(_, s)| s.len());
        let places = decimal_places(self.min).max(decimal_places(self.step));
        let rounded = format!("{snapped:.places$}").parse::<f64>().ok()?;
        Some(if rounded == 0.0 { 0.0 } else { rounded.clamp(self.min, self.max) })
    }
}

pub const OPACITY_PERCENT_RANGE: NumericSettingRange =
    NumericSettingRange { min: 0.0, max: 100.0, step: 10.0 };
pub const NOTIFICATION_DURATION_RANGE: NumericSettingRange =
    NumericSettingRange { min: 2.0, max: 12.0, step: 1.0 };

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SettingSlider {
    #[serde(flatten)]
    pub range: NumericSettingRange,
    pub current: f64,
    pub on_change: String,
    /// Sent with each new value while the slider is dragged, for settings that are cheap to
    /// show at once. It must not write anything to disk; `on_change` follows on release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_cmd: Option<String>,
    #[serde(default)]
    pub value_format: Option<String>,
}

impl SettingSlider {
    pub fn format_value(&self, value: f64) -> String {
        let value = value.to_string();
        match &self.value_format {
            Some(format) => format.replace("{value}", &value),
            None => value,
        }
    }
}

/// Fixed strings of the settings panel, translated, published to `_registry.settings_ui`.
pub fn settings_ui_labels(i18n: &crate::i18n::I18n) -> serde_json::Value {
    const LABELS: [(&str, &str); 17] = [
        ("tab.DISPLAY", "Display"),
        ("tab.ALERTS", "Alerts"),
        ("tab.APPS", "Apps"),
        ("tab.CATALOG", "Catalog"),
        ("tab.SYSTEM", "System"),
        ("back", "Back"),
        ("cancel", "Cancel"),
        ("refresh", "Refresh"),
        ("check", "Check"),
        ("update", "Update"),
        ("install", "Install"),
        ("installed", "Installed"),
        ("update_available", "Update available"),
        ("connected", "Connected"),
        ("offline", "Offline"),
        ("no_settings", "This app has no settings."),
        ("app_off", "Turn the app on to change its settings."),
    ];
    let map: serde_json::Map<String, serde_json::Value> = LABELS
        .iter()
        .map(|(key, fallback)| {
            (
                key.to_string(),
                serde_json::Value::String(i18n.t(&format!("ui.{key}"), fallback)),
            )
        })
        .collect();
    serde_json::Value::Object(map)
}

/// Section prefix of an app's own settings (`app:<id>`) in `_registry.settings`.
pub const APP_SECTION_PREFIX: &str = "app:";

/// Flattened entry published to `_registry.settings` for skins' `settings_panel` node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedSettingItem {
    pub section: String,
    pub label: String,
    pub value: String,
    /// `"step"` (uses `dec_cmd`/`inc_cmd` and optional `slider`), `"select"` (dropdown using `options` + `select_cmd_prefix`), `"cycle"`/`"toggle"` (uses `action_cmd`), or `"confirm"` (runs `action_cmd` after a second tap).
    pub control: String,
    #[serde(default)]
    pub action_cmd: Option<String>,
    #[serde(default)]
    pub dec_cmd: Option<String>,
    #[serde(default)]
    pub inc_cmd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slider: Option<SettingSlider>,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub select_cmd_prefix: Option<String>,
}

/// Manifest located at `widgets/<id>/widget.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetManifest {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub min_wristrig_version: Option<String>,
    #[serde(default)]
    pub preview: Option<String>,
    #[serde(default)]
    pub update_url: Option<String>,
    /// Optional per-language localized strings (`"ja" -> { "name": "...", "description": "..." }`).
    #[serde(default)]
    pub i18n: HashMap<String, HashMap<String, String>>,
    /// Optional preset icon name (`"keyboard"`, `"monitor"`, `"image"`, etc.) or relative PNG path (`"icon.png"`).
    #[serde(default)]
    pub icon: Option<String>,
    /// Optional command: omit for Declarative External Widgets (launched independently).
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub state: Option<WidgetStateConfig>,
    #[serde(default)]
    pub actions: HashMap<String, WidgetActionDecl>,
    /// Key type declarations (`"bool"`, `"number"`, `"string"`, `"list"`).
    #[serde(default)]
    pub keys: HashMap<String, String>,
    /// Optional module settings automatically surfaced in WristRig's unified Settings panel.
    #[serde(default)]
    pub settings: Vec<WidgetSettingDecl>,
    /// Optional inline Home Screen card (`widget_embed`) rendered directly inside supporting themes.
    #[serde(default)]
    pub embed: Option<SkinNode>,
    /// Optional named Home Screen widget variants (`"gallery"`, `"slideshow"`, etc.) selectable via `variant`.
    #[serde(default)]
    pub embeds: HashMap<String, SkinNode>,
}

impl WidgetManifest {
    /// The app's name in `language` (its `i18n.<language>.name`), else its plain name, else its id.
    pub fn display_name(&self, language: &str) -> String {
        let lang = language.to_ascii_lowercase();
        let base = lang.split(['-', '_']).next().unwrap_or("");
        [lang.as_str(), base]
            .iter()
            .find_map(|key| self.i18n.get(*key).and_then(|strings| strings.get("name")))
            .filter(|name| !name.trim().is_empty())
            .cloned()
            .unwrap_or_else(|| if self.name.is_empty() { self.id.clone() } else { self.name.clone() })
    }
}

/// Summary of a discovered widget exposed to skins' `widget_toggle_list` settings UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetRegistryItem {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub enabled: bool,
    pub favorite: bool,
}

/// Public summary of a widget action exposed to skins' `widget_grid` slots.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WidgetActionSlotItem {
    pub widget_id: String,
    pub widget_name: String,
    pub action_name: String,
    pub label: String,
    pub icon: Option<String>,
    /// Resolved absolute path if the widget provides a custom PNG icon (`icon.png` or `icon` file).
    pub icon_path: Option<String>,
    pub state_key: Option<String>,
    pub on_click: String,
    pub favorite: bool,
}

/// Discovered declarations collected from `widgets/*/widget.json`.
#[derive(Debug, Default)]
pub struct DiscoveredWidgets {
    pub actions: Vec<ActionConfig>,
    pub poll_specs: Vec<OutboundPollSpec>,
    /// Maps `<widget_id>.<action_name>` -> `(widget_id, response_field_map)` when `apply_action_response` is true.
    pub action_response_maps: HashMap<String, (String, HashMap<String, String>)>,
    /// All widget actions available for automatic rendering inside skin `widget_grid` elements.
    pub slot_items: Vec<WidgetActionSlotItem>,
    /// Parsed manifests keyed by widget ID (used to auto-build floating frames on demand).
    pub manifests: HashMap<String, WidgetManifest>,
}

/// Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` so that
/// managed child apps are automatically terminated by the kernel if WristRig exits unexpectedly.
#[cfg(windows)]
struct ChildJobObject(isize);

#[cfg(windows)]
impl ChildJobObject {
    fn create() -> Option<Self> {
        use windows::Win32::System::JobObjects::{
            CreateJobObjectW, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };
        unsafe {
            let job = CreateJobObjectW(None, windows::core::PCWSTR::null()).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let res = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if res.is_err() {
                let _ = windows::Win32::Foundation::CloseHandle(job);
                return None;
            }
            Some(Self(job.0 as isize))
        }
    }

    fn assign(&self, child: &Child) {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::AssignProcessToJobObject;
        unsafe {
            let job = HANDLE(self.0 as *mut std::ffi::c_void);
            let proc_handle = HANDLE(child.as_raw_handle());
            let _ = AssignProcessToJobObject(job, proc_handle);
        }
    }
}

#[cfg(windows)]
impl Drop for ChildJobObject {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        unsafe {
            let _ = CloseHandle(HANDLE(self.0 as *mut std::ffi::c_void));
        }
    }
}

/// Manages discovery of declarative widgets and lifecycle of managed widget child processes.
pub struct ManagedWidgetSupervisor {
    widgets_root: PathBuf,
    ws_url: String,
    http_url: String,
    manifests: HashMap<String, WidgetManifest>,
    children: HashMap<String, Child>,
    #[cfg(windows)]
    child_job: Option<ChildJobObject>,
}

impl ManagedWidgetSupervisor {
    pub fn new(widgets_root: impl Into<PathBuf>, ws_port: u16, http_port: u16) -> Self {
        Self {
            widgets_root: widgets_root.into(),
            ws_url: format!("ws://127.0.0.1:{ws_port}"),
            http_url: format!("http://127.0.0.1:{http_port}"),
            manifests: HashMap::new(),
            children: HashMap::new(),
            #[cfg(windows)]
            child_job: ChildJobObject::create(),
        }
    }

    /// Scan `widgets/*/widget.json` and return discovered actions, outbound pollers, and response maps.
    pub fn scan_manifests(&mut self) -> DiscoveredWidgets {
        let mut discovered = DiscoveredWidgets::default();
        let Ok(entries) = fs::read_dir(&self.widgets_root) else {
            return discovered;
        };

        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let primary_manifest = dir.join("app.json");
            let legacy_manifest = dir.join("widget.json");
            let manifest_path = if primary_manifest.is_file() {
                primary_manifest
            } else if legacy_manifest.is_file() {
                legacy_manifest
            } else {
                continue;
            };
            match load_widget_manifest(&dir, &manifest_path) {
                Ok(manifest) => {
                    info!(
                        app = %manifest.id,
                        managed = manifest.command.is_some(),
                        actions = manifest.actions.len(),
                        outbound_poll = manifest.state.as_ref().and_then(|s| s.http.as_ref()).is_some(),
                        "discovered app manifest"
                    );

                    if let Some(st) = &manifest.state {
                        if let Some(http) = &st.http {
                            discovered.poll_specs.push(OutboundPollSpec {
                                widget_id: manifest.id.clone(),
                                url: http.url.clone(),
                                interval_ms: http.interval_ms,
                                timeout_ms: http.timeout_ms,
                                retry_interval_ms: http.retry_interval_ms,
                                map: st.map.clone(),
                            });
                        }
                    }

                    let mut sorted_actions: Vec<(&String, &WidgetActionDecl)> =
                        manifest.actions.iter().collect();
                    sorted_actions.sort_by(|a, b| a.0.cmp(b.0));

                    for (act_name, decl) in sorted_actions {
                        let full_id = format!("{}.{act_name}", manifest.id);
                        let on_click = if let Some(transport) = decl_to_transport(decl) {
                            if let Some(st) = &manifest.state {
                                if st.apply_action_response && !st.map.is_empty() && decl.http.is_some() {
                                    discovered.action_response_maps.insert(
                                        full_id.clone(),
                                        (manifest.id.clone(), st.map.clone()),
                                    );
                                }
                            }
                            discovered.actions.push(ActionConfig {
                                id: full_id.clone(),
                                label: decl.label.clone(),
                                timeout_ms: decl.timeout_ms,
                                transport,
                            });
                            format!("action:{full_id}")
                        } else {
                            format!("widget:{}:{act_name}", manifest.id)
                        };

                        let full_state_key = decl
                            .state_key
                            .as_ref()
                            .map(|k| format!("{}.{k}", manifest.id));
                        let icon = decl.icon.clone().or_else(|| manifest.icon.clone());
                        let icon_path = resolve_widget_icon_path(&dir, icon.as_deref());
                        discovered.slot_items.push(WidgetActionSlotItem {
                            widget_id: manifest.id.clone(),
                            widget_name: if manifest.name.is_empty() {
                                manifest.id.clone()
                            } else {
                                manifest.name.clone()
                            },
                            action_name: act_name.clone(),
                            label: decl.label.clone(),
                            icon,
                            icon_path,
                            state_key: full_state_key,
                            on_click,
                            favorite: false,
                        });
                    }
                    discovered
                        .manifests
                        .insert(manifest.id.clone(), manifest.clone());
                    self.manifests.insert(manifest.id.clone(), manifest);
                }
                Err(err) => {
                    warn!(path = %manifest_path.display(), error = %err, "skipping invalid widget.json");
                }
            }
        }
        discovered
    }

    /// Return a map of `id -> version` for all discovered apps (used by Catalog update comparison).
    pub fn installed_versions(&self) -> HashMap<String, String> {
        self.manifests
            .iter()
            .map(|(id, m)| (id.clone(), m.version.clone()))
            .collect()
    }

    /// Build `_registry.widgets` list for skin settings panels (`widget_toggle_list`).
    pub fn registry_widgets(&self, cfg: &WidgetHostConfig, language: &str) -> Vec<WidgetRegistryItem> {
        let mut items: Vec<WidgetRegistryItem> = self
            .manifests
            .values()
            .map(|m| WidgetRegistryItem {
                id: m.id.clone(),
                name: m.display_name(language),
                kind: if m.command.is_some() {
                    "MANAGED".to_string()
                } else {
                    "EXTERNAL".to_string()
                },
                enabled: cfg.is_enabled(&m.id),
                favorite: cfg.is_favorite(&m.id),
            })
            .collect();
        items.sort_by(|a, b| a.id.cmp(&b.id));
        items
    }

    /// Build `_registry.widget_actions` filtered to currently enabled widgets.
    pub fn active_slot_items(&self, cfg: &WidgetHostConfig, language: &str) -> Vec<WidgetActionSlotItem> {
        let mut out = Vec::new();
        let mut sorted_ids: Vec<&String> = self.manifests.keys().collect();
        sorted_ids.sort();
        for id in sorted_ids {
            if !cfg.is_enabled(id) {
                continue;
            }
            if let Some(manifest) = self.manifests.get(id) {
                let mut sorted_actions: Vec<(&String, &WidgetActionDecl)> =
                    manifest.actions.iter().collect();
                sorted_actions.sort_by(|a, b| a.0.cmp(b.0));
                for (act_name, decl) in sorted_actions {
                    let full_id = format!("{}.{act_name}", manifest.id);
                    let on_click = if decl.presentation == WidgetPresentation::Floating {
                        format!("toggle_widget_float:{}", manifest.id)
                    } else if decl_to_transport(decl).is_some() {
                        format!("action:{full_id}")
                    } else {
                        format!("widget:{}:{act_name}", manifest.id)
                    };
                    let icon = decl.icon.clone().or_else(|| manifest.icon.clone());
                    let widget_dir = self.widgets_root.join(&manifest.id);
                    let icon_path = resolve_widget_icon_path(&widget_dir, icon.as_deref());
                    out.push(WidgetActionSlotItem {
                        widget_id: manifest.id.clone(),
                        widget_name: manifest.display_name(language),
                        action_name: act_name.clone(),
                        label: decl.label.clone(),
                        icon,
                        icon_path,
                        state_key: decl.state_key.as_ref().map(|k| format!("{}.{k}", manifest.id)),
                        on_click,
                        favorite: cfg.is_favorite(&manifest.id),
                    });
                }
            }
        }
        out
    }

    /// Whether the supervisor currently owns a running process for this widget.
    pub fn is_running(&self, id: &str) -> bool {
        self.children.contains_key(id)
    }

    /// Start or stop a single widget at runtime when toggled from a skin settings panel.
    pub fn apply_widget_toggle(&mut self, id: &str, enabled: bool, store: &WidgetStateStore) {
        if enabled {
            if !self.children.contains_key(id) {
                match self.start_one(id) {
                    Ok(true) => store.set(id, "_running", serde_json::Value::Bool(true)),
                    Ok(false) => {}
                    Err(err) => {
                        store.set(id, "_running", serde_json::Value::Bool(false));
                        warn!(widget = %id, error = %err, "failed to start toggled widget");
                    }
                }
            }
        } else if let Some(mut child) = self.children.remove(id) {
            let _ = child.kill();
            let _ = child.wait();
            store.set(id, "_running", serde_json::Value::Bool(false));
            store.set(id, "_connected", serde_json::Value::Bool(false));
            info!(widget = %id, "stopped disabled managed widget");
        }
    }

    /// Build the unified settings list combining General settings + all enabled widgets' declared `settings`.
    pub fn unified_settings(
        &self,
        app_cfg: &crate::config::AppConfig,
        i18n: &crate::i18n::I18n,
        available_languages: &[String],
        available_themes: &[String],
        steamvr_autolaunch: bool,
    ) -> Vec<UnifiedSettingItem> {
        let lang_val = if app_cfg.language.eq_ignore_ascii_case("auto") {
            format!("{} ({})", i18n.t("val.auto", "AUTO"), i18n.active_lang.to_uppercase())
        } else {
            app_cfg.language.to_uppercase()
        };
        let opacity = SettingSlider {
            range: OPACITY_PERCENT_RANGE,
            current: f64::from(app_cfg.wrist.opacity.clamp(0.0, 1.0) * 100.0),
            on_change: "sys:set_wrist_opacity_percent:{value}".into(),
            preview_cmd: Some("sys:preview_wrist_opacity_percent:{value}".into()),
            value_format: Some(i18n.t("val.opacity_format", "{value}%")),
        };
        let duration = SettingSlider {
            range: NOTIFICATION_DURATION_RANGE,
            current: f64::from(app_cfg.notifications.duration_sec.clamp(1.5, 15.0)),
            on_change: "sys:set_notif_sec:{value}".into(),
            preview_cmd: None,
            value_format: Some(i18n.t("val.duration_format", "{value}s")),
        };
        let mut items = vec![
            UnifiedSettingItem {
                section: "DISPLAY".into(),
                label: i18n.t("settings.language", "Language"),
                value: lang_val,
                control: if available_languages.len() > 1 { "select".into() } else { "cycle".into() },
                action_cmd: Some("sys:cycle_language".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: available_languages.to_vec(),
                select_cmd_prefix: Some("sys:select_language:".into()),
            },
            UnifiedSettingItem {
                section: "DISPLAY".into(),
                label: i18n.t("settings.theme", "Theme"),
                value: app_cfg.skin.active.clone(),
                control: if available_themes.len() > 1 { "select".into() } else { "cycle".into() },
                action_cmd: Some("sys:cycle_theme".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: available_themes.to_vec(),
                select_cmd_prefix: Some("sys:select_theme:".into()),
            },
            UnifiedSettingItem {
                section: "DISPLAY".into(),
                label: i18n.t("settings.hand", "Mount On"),
                value: match app_cfg.wrist.hand {
                    crate::config::WristHand::Left => i18n.t("val.left", "LEFT"),
                    crate::config::WristHand::Right => i18n.t("val.right", "RIGHT"),
                    crate::config::WristHand::Head => i18n.t("val.head", "HEAD"),
                    crate::config::WristHand::World => i18n.t("val.world", "WORLD"),
                },
                control: "select".into(),
                action_cmd: Some("sys:toggle_hand".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: vec![
                    i18n.t("val.left", "LEFT"),
                    i18n.t("val.right", "RIGHT"),
                    i18n.t("val.head", "HEAD"),
                    i18n.t("val.world", "WORLD"),
                ],
                select_cmd_prefix: Some("sys:select_hand:".into()),
            },
            UnifiedSettingItem {
                section: "DISPLAY".into(),
                label: i18n.t("settings.date_format", "Date Format"),
                value: crate::datefmt::FORMATS
                    .iter()
                    .find(|(id, _)| app_cfg.date_format.eq_ignore_ascii_case(id))
                    .map(|(_, sample)| sample.to_string())
                    .unwrap_or_else(|| i18n.t("val.date_auto", "AUTO (LANGUAGE)")),
                control: "select".into(),
                action_cmd: None,
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: std::iter::once(i18n.t("val.date_auto", "AUTO (LANGUAGE)"))
                    .chain(crate::datefmt::FORMATS.iter().map(|(_, sample)| sample.to_string()))
                    .collect(),
                select_cmd_prefix: Some("sys:select_date_format:".into()),
            },
            UnifiedSettingItem {
                section: "DISPLAY".into(),
                label: i18n.t("settings.theme_date", "Theme Date Style"),
                value: if app_cfg.theme_date_format { i18n.t("val.on", "ON") } else { i18n.t("val.off", "OFF") },
                control: "toggle".into(),
                action_cmd: Some("sys:toggle_theme_date".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "DISPLAY".into(),
                label: i18n.t("settings.opacity", "Background Opacity"),
                value: opacity.format_value(opacity.current.round()),
                control: "step".into(),
                action_cmd: None,
                dec_cmd: Some("sys:wrist_nudge:opacity:-0.1".into()),
                inc_cmd: Some("sys:wrist_nudge:opacity:0.1".into()),
                slider: Some(opacity),
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "ALERTS".into(),
                label: i18n.t("settings.popup_alerts", "Popup Alerts"),
                value: if app_cfg.notifications.enabled {
                    i18n.t("val.on", "ON")
                } else {
                    i18n.t("val.off", "OFF")
                },
                control: "toggle".into(),
                action_cmd: Some("sys:toggle_hud_notif".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "ALERTS".into(),
                label: i18n.t("settings.alert_position", "Alert Position"),
                value: if app_cfg.notifications.position.eq_ignore_ascii_case("top") {
                    i18n.t("val.top", "TOP")
                } else {
                    i18n.t("val.bottom", "BOTTOM")
                },
                control: "select".into(),
                action_cmd: Some("sys:cycle_notif_pos".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: vec!["bottom".into(), "top".into()],
                select_cmd_prefix: Some("sys:select_notif_pos:".into()),
            },
            UnifiedSettingItem {
                section: "ALERTS".into(),
                label: i18n.t("settings.alert_duration", "Alert Duration"),
                value: duration.format_value(duration.current.round_ties_even()),
                control: "step".into(),
                action_cmd: None,
                dec_cmd: Some("sys:step_notif_sec:-1".into()),
                inc_cmd: Some("sys:step_notif_sec:1".into()),
                slider: Some(duration),
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "ALERTS".into(),
                label: i18n.t("settings.xsoverlay_bridge", "XSOverlay Alerts"),
                value: if app_cfg.compat.notification_bridge.websocket_enabled
                    || app_cfg.compat.notification_bridge.udp_enabled
                {
                    i18n.t("val.on", "ON")
                } else {
                    i18n.t("val.off", "OFF")
                },
                control: "toggle".into(),
                action_cmd: Some("sys:toggle_xsoverlay_notif".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "SYSTEM".into(),
                label: i18n.t("settings.update_check", "Check Updates on Start"),
                value: if app_cfg.updates.check_on_startup {
                    i18n.t("val.on", "ON")
                } else {
                    i18n.t("val.off", "OFF")
                },
                control: "toggle".into(),
                action_cmd: Some("sys:toggle_update_check".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "SYSTEM".into(),
                label: i18n.t("settings.steamvr_autolaunch", "SteamVR Auto-Start"),
                value: if steamvr_autolaunch {
                    i18n.t("val.registered", "ON")
                } else {
                    i18n.t("val.unregistered", "OFF")
                },
                control: "toggle".into(),
                action_cmd: Some("sys:toggle_steamvr_autolaunch".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "SYSTEM".into(),
                label: i18n.t("settings.debug_console", "Debug Log Console"),
                value: if app_cfg.debug_console {
                    i18n.t("val.on", "ON")
                } else {
                    i18n.t("val.off", "OFF")
                },
                control: "toggle".into(),
                action_cmd: Some("sys:toggle_debug_console".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "SYSTEM".into(),
                label: i18n.t("settings.restart_app", "Restart WristRig"),
                value: i18n.t("val.restart", "RESTART"),
                control: "confirm".into(),
                action_cmd: Some("sys:restart_app".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: Vec::new(),
                select_cmd_prefix: None,
            },
            UnifiedSettingItem {
                section: "SYSTEM".into(),
                label: i18n.t("settings.quit_app", "Quit WristRig"),
                value: i18n.t("val.quit", "QUIT"),
                control: "confirm".into(),
                action_cmd: Some("sys:quit_app".into()),
                dec_cmd: None,
                inc_cmd: None,
                slider: None,
                options: Vec::new(),
                select_cmd_prefix: None,
            },
        ];

        let mut sorted: Vec<(&String, &WidgetManifest)> = self.manifests.iter().collect();
        sorted.sort_by(|a, b| a.0.cmp(b.0));

        for (id, manifest) in sorted {
            if !app_cfg.widgets.is_enabled(id) || manifest.settings.is_empty() {
                continue;
            }
            // Not a tab of its own: the settings panel opens it from the app's row in APPS.
            let section = format!("{APP_SECTION_PREFIX}{id}");
            let saved_map = app_cfg.widgets.settings.get(id);
            for decl in &manifest.settings {
                let current = saved_map
                    .and_then(|m| m.get(&decl.key))
                    .cloned()
                    .unwrap_or_else(|| decl.default.clone());
                let val_str = match &current {
                    serde_json::Value::Bool(b) => if *b { "ON".into() } else { "OFF".into() },
                    serde_json::Value::String(s) => s.clone(),
                    // Stepped values are stored as f64; show whole numbers as "80", not "80.0".
                    serde_json::Value::Number(n) => match n.as_f64() {
                        Some(f) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{f:.0}"),
                        _ => n.to_string(),
                    },
                    _ => "--".into(),
                };
                if decl.kind == "number" {
                    let current = current.as_f64().or_else(|| decl.default.as_f64()).unwrap_or(0.0);
                    let slider = decl.slider_range(current).map(|range| SettingSlider {
                        range,
                        current,
                        on_change: format!("sys:widget_setting_set:{id}:{}:{{value}}", decl.key),
                        preview_cmd: None,
                        value_format: None,
                    });
                    items.push(UnifiedSettingItem {
                        section: section.clone(),
                        label: decl.label.clone(),
                        value: val_str,
                        control: "step".into(),
                        action_cmd: None,
                        dec_cmd: Some(format!("sys:widget_setting_step:{id}:{}:-1", decl.key)),
                        inc_cmd: Some(format!("sys:widget_setting_step:{id}:{}:1", decl.key)),
                        slider,
                        options: Vec::new(),
                        select_cmd_prefix: None,
                    });
                } else if decl.kind == "select" && !decl.options.is_empty() {
                    items.push(UnifiedSettingItem {
                        section: section.clone(),
                        label: decl.label.clone(),
                        value: val_str,
                        control: "select".into(),
                        action_cmd: Some(format!("sys:widget_setting_cycle:{id}:{}", decl.key)),
                        dec_cmd: None,
                        inc_cmd: None,
                        slider: None,
                        options: decl.options.clone(),
                        select_cmd_prefix: Some(format!("sys:widget_setting_set:{id}:{}:", decl.key)),
                    });
                } else {
                    items.push(UnifiedSettingItem {
                        section: section.clone(),
                        label: decl.label.clone(),
                        value: val_str,
                        control: "cycle".into(),
                        action_cmd: Some(format!("sys:widget_setting_cycle:{id}:{}", decl.key)),
                        dec_cmd: None,
                        inc_cmd: None,
                        slider: None,
                        options: Vec::new(),
                        select_cmd_prefix: None,
                    });
                }
            }
        }

        items
    }

    /// Cycle a `toggle` or `select` setting for a widget and persist it in `widget_cfg.settings`.
    pub fn apply_widget_setting_cycle(
        &self,
        widget_id: &str,
        key: &str,
        widget_cfg: &mut WidgetHostConfig,
    ) -> Option<serde_json::Value> {
        let decl = self
            .manifests
            .get(widget_id)?
            .settings
            .iter()
            .find(|s| s.key == key)?;
        let entry = widget_cfg.settings.entry(widget_id.to_string()).or_default();
        let current = entry
            .get(key)
            .cloned()
            .unwrap_or_else(|| decl.default.clone());

        let next = if decl.kind == "toggle" {
            serde_json::Value::Bool(!current.as_bool().unwrap_or(false))
        } else if !decl.options.is_empty() {
            let cur_str = current.as_str().unwrap_or("");
            let idx = decl.options.iter().position(|o| o == cur_str).unwrap_or(0);
            let next_str = decl.options[(idx + 1) % decl.options.len()].clone();
            serde_json::Value::String(next_str)
        } else {
            return None;
        };

        entry.insert(key.to_string(), next.clone());
        Some(next)
    }

    /// Set a widget setting to an explicit value and store it in `widget_cfg.settings`.
    pub fn apply_widget_setting_set(
        &self,
        widget_id: &str,
        key: &str,
        val_str: &str,
        widget_cfg: &mut WidgetHostConfig,
    ) -> Option<serde_json::Value> {
        let decl = self
            .manifests
            .get(widget_id)?
            .settings
            .iter()
            .find(|s| s.key == key)?;
        let next = if decl.kind == "number" {
            let current = widget_cfg.settings.get(widget_id)
                .and_then(|settings| settings.get(key))
                .and_then(serde_json::Value::as_f64)
                .or_else(|| decl.default.as_f64())
                .unwrap_or(0.0);
            let value = decl.slider_range(current)?.snap(val_str.parse().ok()?)?;
            serde_json::json!(value)
        } else {
            if !decl.options.is_empty() && !decl.options.iter().any(|o| o == val_str) {
                return None;
            }
            serde_json::Value::String(val_str.to_string())
        };
        let entry = widget_cfg.settings.entry(widget_id.to_string()).or_default();
        entry.insert(key.to_string(), next.clone());
        Some(next)
    }

    /// Increment/decrement a `number` setting for a widget and persist it in `widget_cfg.settings`.
    pub fn apply_widget_setting_step(
        &self,
        widget_id: &str,
        key: &str,
        dir: f64,
        widget_cfg: &mut WidgetHostConfig,
    ) -> Option<serde_json::Value> {
        let decl = self
            .manifests
            .get(widget_id)?
            .settings
            .iter()
            .find(|s| s.key == key)?;
        let entry = widget_cfg.settings.entry(widget_id.to_string()).or_default();
        let current = entry
            .get(key)
            .and_then(|v| v.as_f64())
            .or_else(|| decl.default.as_f64())
            .unwrap_or(0.0);
        let step = decl.step.unwrap_or(1.0);
        let mut next = current + dir * step;
        if let Some(min) = decl.min {
            next = next.max(min);
        }
        if let Some(max) = decl.max {
            next = next.min(max);
        }
        let rounded = (next * 100.0).round() / 100.0;
        let val = serde_json::json!(rounded);
        entry.insert(key.to_string(), val.clone());
        Some(val)
    }

    /// Return a snapshot clone of all currently discovered widget manifests.
    pub fn manifests_clone(&self) -> HashMap<String, WidgetManifest> {
        self.manifests.clone()
    }

    /// Launch all enabled Managed Widgets by ID and set `<id>._running = true`.
    pub fn start_enabled(&mut self, enabled_ids: &[String], store: &WidgetStateStore) {
        for id in enabled_ids {
            match self.start_one(id) {
                Ok(true) => store.set(id, "_running", serde_json::Value::Bool(true)),
                Ok(false) => {}
                Err(err) => {
                    store.set(id, "_running", serde_json::Value::Bool(false));
                    warn!(widget = %id, error = %err, "failed to launch managed widget");
                }
            }
        }
    }

    fn start_one(&mut self, id: &str) -> Result<bool> {
        let dir = self.widgets_root.join(id);
        let manifest = match self.manifests.get(id).cloned() {
            Some(m) => m,
            None => load_widget_manifest(&dir, &dir.join("widget.json"))?,
        };

        let Some(command) = manifest.command.as_deref() else {
            info!(widget = %id, "widget has no command; treating as declarative external widget");
            return Ok(false);
        };

        let cmd_path = resolve_sandboxed_command(&dir, command)?;
        let mut cmd = Command::new(&cmd_path);
        cmd.current_dir(&dir)
            .args(&manifest.args)
            .env("WRISTRIG_WIDGET_ID", &manifest.id)
            .env("WRISTRIG_WS_URL", &self.ws_url)
            .env("WRISTRIG_HTTP_URL", &self.http_url);

        for (k, v) in &manifest.env {
            cmd.env(k, v);
        }

        // The core is a GUI process. Without this, every console app it starts gets a console window
        // of its own, and a terminal that keeps the tab of a killed process open collects one per
        // start. With the debug console on, apps still inherit it so their output stays visible.
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows::Win32::System::Console::GetConsoleWindow;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            if unsafe { GetConsoleWindow() }.0.is_null() {
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
        }

        let child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn managed widget command '{}'", cmd_path.display()))?;
        #[cfg(windows)]
        if let Some(job) = &self.child_job {
            job.assign(&child);
        }
        info!(
            widget = %manifest.id,
            command = %cmd_path.display(),
            pid = child.id(),
            "started managed widget process"
        );
        self.children.insert(manifest.id, child);
        Ok(true)
    }

    pub fn stop_all(&mut self, store: Option<&WidgetStateStore>) {
        for (id, mut child) in self.children.drain() {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(st) = store {
                st.set(&id, "_running", serde_json::Value::Bool(false));
            }
            info!(widget = %id, "stopped managed widget process");
        }
    }
}

impl Drop for ManagedWidgetSupervisor {
    fn drop(&mut self) {
        self.stop_all(None);
    }
}

fn load_widget_manifest(dir: &Path, manifest_path: &Path) -> Result<WidgetManifest> {
    let raw = fs::read_to_string(manifest_path)
        .with_context(|| format!("missing widget manifest: {}", manifest_path.display()))?;
    let manifest: WidgetManifest = serde_json::from_str(&raw)
        .with_context(|| format!("invalid widget manifest: {}", manifest_path.display()))?;
    if !is_valid_widget_id(&manifest.id) {
        bail!("invalid widget id '{}'", manifest.id);
    }
    if let Some(folder_name) = dir.file_name().and_then(|n| n.to_str()) {
        if folder_name != manifest.id {
            bail!(
                "widget folder '{}' does not match manifest id '{}'",
                folder_name,
                manifest.id
            );
        }
    }
    Ok(manifest)
}

fn decl_to_transport(decl: &WidgetActionDecl) -> Option<ActionTransport> {
    if let Some(http) = &decl.http {
        return Some(ActionTransport::Http {
            method: http.method.clone(),
            url: http.url.clone(),
            body: http.body.clone(),
        });
    }
    if let Some(osc) = &decl.osc {
        return Some(ActionTransport::Osc {
            target: osc.target.clone(),
            address: osc.address.clone(),
            args: osc.args.clone(),
        });
    }
    if let Some(ws) = &decl.ws {
        return Some(ActionTransport::Ws {
            url: ws.url.clone(),
            message: ws.message.clone(),
        });
    }
    if let Some(launch) = &decl.launch {
        return Some(ActionTransport::Launch {
            program: launch.program.clone(),
            args: launch.args.clone(),
        });
    }
    None
}

/// Resolve `command` strictly inside `widget_dir` (forbids absolute paths, `..`, and PATH lookups).
fn resolve_sandboxed_command(widget_dir: &Path, command: &str) -> Result<PathBuf> {
    let rel = Path::new(command);
    if rel.is_absolute()
        || rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_)))
    {
        bail!("managed widget command '{command}' must be a relative path inside the widget folder");
    }

    let base = widget_dir
        .canonicalize()
        .with_context(|| format!("failed to resolve widget directory {}", widget_dir.display()))?;
    let candidate = widget_dir
        .join(rel)
        .canonicalize()
        .with_context(|| format!("managed widget executable not found inside widget folder: '{command}'"))?;

    if !candidate.starts_with(&base) || !candidate.is_file() {
        bail!("managed widget command '{command}' escapes its widget folder");
    }
    Ok(candidate)
}

/// Auto-build a 3D floating window for a Widget using the active skin's `floating_frame` style.
/// When `instance` is `Some(n)`, `{instance}` placeholders in `content` are expanded to `n`.
pub fn build_widget_floating_window(
    manifest: &WidgetManifest,
    frame: &FloatingFrameStyle,
    instance: Option<u32>,
) -> (String, FloatingWindowDef) {
    let win_key = match instance {
        Some(n) => format!("widget_{}_{n}", manifest.id),
        None => format!("widget_{}", manifest.id),
    };

    // Pick optional floating size overrides from the first floating-declared action, if any.
    let float_opts = manifest
        .actions
        .values()
        .find(|a| a.presentation == WidgetPresentation::Floating)
        .and_then(|a| a.floating.as_ref());

    let base_title = float_opts
        .and_then(|o| o.title.clone())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if manifest.name.is_empty() {
                manifest.id.clone()
            } else {
                manifest.name.clone()
            }
        });
    let title = match instance {
        Some(n) => format!("{base_title} #{n}"),
        None => base_title,
    };
    let width_meters = float_opts
        .and_then(|o| o.width_meters)
        .unwrap_or(frame.default_width_meters);
    let distance_meters = float_opts
        .and_then(|o| o.distance_meters)
        .unwrap_or(frame.default_distance_meters);
    let curvature = float_opts
        .and_then(|o| o.curvature)
        .unwrap_or(frame.default_curvature);
    let canvas_width = float_opts.and_then(|o| o.canvas_width).unwrap_or(680);
    let canvas_height = float_opts.and_then(|o| o.canvas_height).unwrap_or(460);

    let mut children: Vec<SkinNode> = Vec::new();

    // Header row with title, connection status, and skin-styled Close button.
    children.push(SkinNode::Row {
        box_props: BoxProps::default(),
        gap: 10.0,
        padding: 0.0,
        align: Some("center".into()),
        justify: None,
        card: None,
        border: None,
        radius: None,
        chamfer: None,
        shadow: false,
        solid: false,
        children: vec![
            SkinNode::Text {
                box_props: BoxProps::default(),
                text: title,
                size: frame.title_size,
                font: Some("ui".into()),
                letter_spacing: 0.0,
                weight: None,
                italic: false,
                case: None,
                color: Some("muted".into()),
                align: None,
                outline: None,
                outline_width: None,
                glow: None,
                glow_radius: None,
                shadow: None,
                shadow_offset: None,
            },
            SkinNode::Spacer { flex: 1.0 },
            SkinNode::Button {
                box_props: BoxProps {
                    w: Some(66.0),
                    h: Some(frame.close_button_h),
                    flex: None,
                    visible_if: None,
                    ..Default::default()
                },
                label: format!("{{_win.{win_key}.curve_label}}"),
                sublabel: None,
                badge: None,
                status_key: Some(format!("_win.{win_key}.curved")),
                shape: Some(frame.close_button_shape.clone()),
                borderless: false,
                active_state: None,
                font_size: Some(12.0),
                on_click: format!("window_curve:{win_key}"),
                text_color: None,
                font: None,
                text_align: None,
            },
            SkinNode::Button {
                box_props: BoxProps {
                    w: Some(frame.close_button_w.max(54.0)),
                    h: Some(frame.close_button_h),
                    flex: None,
                    visible_if: None,
                    ..Default::default()
                },
                label: frame.lock_label.clone(),
                sublabel: None,
                badge: None,
                status_key: Some(format!("_win.{win_key}.locked")),
                shape: Some(frame.close_button_shape.clone()),
                borderless: false,
                active_state: None,
                font_size: Some(12.0),
                on_click: format!("window_lock:{win_key}"),
                text_color: None,
                font: None,
                text_align: None,
            },
            SkinNode::Button {
                box_props: BoxProps {
                    w: Some(frame.close_button_w),
                    h: Some(frame.close_button_h),
                    flex: None,
                    visible_if: None,
                    ..Default::default()
                },
                label: frame.close_label.clone(),
                sublabel: None,
                badge: None,
                status_key: None,
                shape: Some(frame.close_button_shape.clone()),
                borderless: false,
                active_state: None,
                font_size: None,
                on_click: format!("close_window:{win_key}"),
                text_color: None,
                font: None,
                text_align: None,
            },
        ],
    });

    if let Some(custom_content) = float_opts.and_then(|o| o.content.clone()) {
        let mut node = custom_content;
        if let Some(n) = instance {
            replace_instance_placeholder(&mut node, &n.to_string());
        }
        children.push(node);
    } else {
        // Auto-render declared `keys` by type (`bool` / `number` / `string` / `list`).
        let mut sorted_keys: Vec<(&String, &String)> = manifest.keys.iter().collect();
        sorted_keys.sort_by(|a, b| a.0.cmp(b.0));
        for (key_name, key_type) in sorted_keys {
            let full_key = format!("{}.{key_name}", manifest.id);
            match key_type.as_str() {
                "number" => {
                    children.push(SkinNode::Col {
                        box_props: BoxProps::default(),
                        gap: 4.0,
                        padding: 0.0,
                        align: None,
                        justify: None,
                        card: None,
                        border: None,
                        radius: None,
                        chamfer: None,
                        shadow: false,
                        solid: false,
                        children: vec![
                            SkinNode::Text {
                                box_props: BoxProps::default(),
                                text: format!("{key_name}: {{{full_key}}}"),
                                size: 13.0,
                                font: Some("mono".into()),
                                letter_spacing: 0.0,
                                weight: None,
                                italic: false,
                                case: None,
                                color: Some("text".into()),
                                align: None,
                                outline: None,
                                outline_width: None,
                                glow: None,
                                glow_radius: None,
                                shadow: None,
                                shadow_offset: None,
                            },
                            SkinNode::Bar {
                                box_props: BoxProps {
                                    w: None,
                                    h: Some(9.0),
                                    flex: None,
                                    visible_if: None,
                                    ..Default::default()
                                },
                                value_key: full_key,
                                color: Some("accent".into()),
                            },
                        ],
                    });
                }
                "list" => {
                    children.push(SkinNode::List {
                        box_props: BoxProps {
                            w: None,
                            h: Some(140.0),
                            flex: None,
                            visible_if: None,
                            ..Default::default()
                        },
                        items_key: full_key,
                        title: Some(key_name.to_uppercase()),
                        empty_text: Some("No items.".into()),
                        row_height: None,
                        font_size: None,
                        padding: None,
                        on_item_click: None,
                        after_click_state: None,
                    });
                }
                _ => {
                    children.push(SkinNode::Text {
                        box_props: BoxProps::default(),
                        text: format!("{key_name}: {{{full_key}}}"),
                        size: 15.0,
                        font: Some("ui".into()),
                        letter_spacing: 0.0,
                        weight: None,
                        italic: false,
                        case: None,
                        color: Some("text".into()),
                        align: None,
                        outline: None,
                        outline_width: None,
                        glow: None,
                        glow_radius: None,
                        shadow: None,
                        shadow_offset: None,
                    });
                }
            }
        }

        // Auto-render action buttons row.
        let mut sorted_actions: Vec<(&String, &WidgetActionDecl)> = manifest.actions.iter().collect();
        sorted_actions.sort_by(|a, b| a.0.cmp(b.0));
        if !sorted_actions.is_empty() {
            let mut action_btns = Vec::new();
            for (act_name, decl) in sorted_actions {
                let full_id = format!("{}.{act_name}", manifest.id);
                let on_click = if decl_to_transport(decl).is_some() {
                    format!("action:{full_id}")
                } else {
                    format!("widget:{}:{act_name}", manifest.id)
                };
                action_btns.push(SkinNode::Button {
                    box_props: BoxProps {
                        w: None,
                        h: Some(58.0),
                        flex: Some(1.0),
                        visible_if: None,
                        ..Default::default()
                    },
                    label: decl.label.clone(),
                    sublabel: None,
                    badge: None,
                    status_key: decl.state_key.as_ref().map(|k| format!("{}.{k}", manifest.id)),
                    shape: Some(frame.close_button_shape.clone()),
                    borderless: false,
                    active_state: None,
                    font_size: None,
                    on_click,
                    text_color: None,
                    font: None,
                    text_align: None,
                });
            }
            children.push(SkinNode::Row {
                box_props: BoxProps::default(),
                gap: 10.0,
                padding: 0.0,
                align: None,
                justify: None,
                card: None,
                border: None,
                radius: None,
                chamfer: None,
                shadow: false,
                solid: false,
                children: action_btns,
            });
        }
    }

    let video_source = float_opts.and_then(|o| o.video_source.clone()).map(|mut vs| {
        if let Some(n) = instance {
            let inst = n.to_string();
            vs.handle_key = vs.handle_key.replace("{instance}", &inst);
            vs.width_key = vs.width_key.replace("{instance}", &inst);
            vs.height_key = vs.height_key.replace("{instance}", &inst);
            vs.target = vs.target.replace("{instance}", &inst);
        }
        vs
    });

    let default_state = float_opts.and_then(|o| o.default_state.clone());
    let mut states = float_opts
        .map(|o| o.states.clone())
        .unwrap_or_default();
    if let Some(n) = instance {
        let inst = n.to_string();
        for node in states.values_mut() {
            replace_instance_placeholder(node, &inst);
        }
    }

    let def = FloatingWindowDef {
        palette: frame.palette.clone(),
        width_meters,
        distance_meters,
        curvature,
        canvas: SkinCanvasConfig {
            width: canvas_width,
            height: canvas_height,
            transparent: true,
        },
        root: SkinNode::Col {
            box_props: BoxProps::default(),
            gap: frame.gap,
            padding: frame.padding,
            align: None,
            justify: None,
            card: Some(frame.card.clone()),
            border: frame.border.clone(),
            radius: frame.radius,
            chamfer: None,
            shadow: frame.shadow,
            solid: false,
            children,
        },
        default_state,
        states,
        state_sizes: float_opts.map(|o| o.state_sizes.clone()).unwrap_or_default(),
        swipe: None,
        video_source,
        host_widget: float_opts.and_then(|o| o.host_widget.clone()),
        host_payload: float_opts.and_then(|o| o.host_payload.clone()),
    };
    (win_key, def)
}

pub fn is_multi_instance_floating(manifest: &WidgetManifest) -> bool {
    manifest
        .actions
        .values()
        .any(|a| a.presentation == WidgetPresentation::Floating && a.floating.as_ref().map(|f| f.multi_instance).unwrap_or(false))
}

fn replace_instance_placeholder(node: &mut SkinNode, inst: &str) {
    match node {
        SkinNode::Row { children, .. } | SkinNode::Col { children, .. } => {
            for ch in children {
                replace_instance_placeholder(ch, inst);
            }
        }
        SkinNode::Text { text, .. } => {
            *text = text.replace("{instance}", inst);
        }
        SkinNode::Button {
            label,
            sublabel,
            badge,
            status_key,
            on_click,
            ..
        } => {
            *label = label.replace("{instance}", inst);
            if let Some(s) = sublabel {
                *s = s.replace("{instance}", inst);
            }
            if let Some(b) = badge {
                *b = b.replace("{instance}", inst);
            }
            if let Some(k) = status_key {
                *k = k.replace("{instance}", inst);
            }
            *on_click = on_click.replace("{instance}", inst);
        }
        SkinNode::List {
            items_key,
            title,
            on_item_click,
            ..
        } => {
            *items_key = items_key.replace("{instance}", inst);
            if let Some(t) = title {
                *t = t.replace("{instance}", inst);
            }
            if let Some(c) = on_item_click {
                *c = c.replace("{instance}", inst);
            }
        }
        SkinNode::Surface {
            shm_name,
            target,
            empty_text,
            ..
        } => {
            *shm_name = shm_name.replace("{instance}", inst);
            if let Some(t) = target {
                *t = t.replace("{instance}", inst);
            }
            if let Some(e) = empty_text {
                *e = e.replace("{instance}", inst);
            }
        }
        _ => {}
    }
}

fn resolve_widget_icon_path(widget_dir: &Path, icon_decl: Option<&str>) -> Option<String> {
    if let Some(ic) = icon_decl {
        if ic.ends_with(".png") && !ic.contains("..") && !ic.contains('\\') && !ic.contains('/') {
            let p = widget_dir.join(ic);
            if p.is_file() {
                return Some(p.to_string_lossy().to_string());
            }
        }
    }
    let default_png = widget_dir.join("icon.png");
    if default_png.is_file() {
        return Some(default_png.to_string_lossy().to_string());
    }
    None
}

fn default_post() -> String {
    "POST".to_string()
}

fn default_timeout_ms() -> u64 {
    1500
}

fn default_poll_interval_ms() -> u64 {
    1000
}

fn default_poll_timeout_ms() -> u64 {
    800
}

fn default_retry_interval_ms() -> u64 {
    3000
}

fn default_true() -> bool {
    true
}

fn default_setting_kind() -> String {
    "select".to_string()
}

#[cfg(test)]
mod numeric_settings_tests {
    use super::*;
    use crate::config::AppConfig;

    fn fixture() -> (ManagedWidgetSupervisor, AppConfig) {
        let mut supervisor = ManagedWidgetSupervisor::new("apps", 0, 0);
        let manifest = serde_json::from_str(r#"{
            "id": "sample",
            "settings": [
                {"key": "amount", "label": "Amount", "kind": "number",
                 "default": 0.15, "min": 0.05, "max": 0.52, "step": 0.1},
                {"key": "offset", "label": "Offset", "kind": "number",
                 "default": 2}
            ]
        }"#).unwrap();
        supervisor.manifests.insert("sample".into(), manifest);
        let mut cfg = AppConfig::default();
        cfg.widgets.enabled.push("sample".into());
        (supervisor, cfg)
    }

    #[test]
    fn numeric_rows_publish_core_ranges_and_app_slider_commands() {
        let (supervisor, cfg) = fixture();
        let i18n = crate::i18n::I18n::load(std::path::Path::new("locales"), "en");
        let rows = supervisor.unified_settings(&cfg, &i18n, &[], &[], false);
        let range_for = |label| {
            rows.iter().find(|row| row.label == label).unwrap().slider.as_ref().unwrap().range
        };
        let bounds = |range: NumericSettingRange| (range.min, range.max, range.step);
        assert_eq!(bounds(range_for("Background Opacity")), (0.0, 100.0, 10.0));
        assert_eq!(bounds(range_for("Alert Duration")), (2.0, 12.0, 1.0));
        assert_eq!(bounds(range_for("Amount")), (0.05, 0.52, 0.1));
        assert_eq!(bounds(range_for("Offset")), (-8.0, 12.0, 1.0));

        let amount = rows.iter().find(|row| row.label == "Amount").unwrap();
        assert_eq!(amount.control, "step");
        assert_eq!(amount.dec_cmd.as_deref(), Some("sys:widget_setting_step:sample:amount:-1"));
        let slider = amount.slider.as_ref().unwrap();
        assert_eq!(slider.current, 0.15);
        assert_eq!(slider.on_change, "sys:widget_setting_set:sample:amount:{value}");
    }

    #[test]
    fn setting_a_number_snaps_and_clamps_before_storing_it() {
        let (supervisor, mut cfg) = fixture();
        for (input, expected) in [("0.32", 0.35), ("-9", 0.05), ("99", 0.52)] {
            let value = supervisor
                .apply_widget_setting_set("sample", "amount", input, &mut cfg.widgets)
                .unwrap();
            assert_eq!(value.as_f64(), Some(expected), "{input}");
            assert_eq!(cfg.widgets.settings["sample"]["amount"], value);
        }
        assert!(supervisor
            .apply_widget_setting_set("sample", "amount", "NaN", &mut cfg.widgets)
            .is_none());
        assert_eq!(cfg.widgets.settings["sample"]["amount"].as_f64(), Some(0.52));
    }
}

#[cfg(test)]
mod display_name_tests {
    use super::*;

    #[test]
    fn app_names_follow_the_language_when_the_app_provides_one() {
        let m: WidgetManifest = serde_json::from_str(
            r#"{ "id": "notify", "name": "Desktop Notifications",
                 "i18n": { "ja": { "name": "デスクトップ通知" }, "fr": { "name": " " } } }"#,
        )
        .unwrap();
        assert_eq!(m.display_name("ja"), "デスクトップ通知");
        assert_eq!(m.display_name("ja-JP"), "デスクトップ通知");
        assert_eq!(m.display_name("en"), "Desktop Notifications");
        assert_eq!(m.display_name("fr"), "Desktop Notifications", "blank translation is ignored");
        let bare: WidgetManifest = serde_json::from_str(r#"{ "id": "bare" }"#).unwrap();
        assert_eq!(bare.display_name("ja"), "bare");
    }
}
