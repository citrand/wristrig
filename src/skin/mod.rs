//! Declarative Flexbox JSON skin schema (v3), anchor/animation config, and manifest loader.

pub mod d2d;
mod fonts;
pub mod renderer;
pub mod surface;
pub mod transition;

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Anchor edge kept fixed in 3D space when the overlay height changes between states.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkinAnchor {
    Top,
    Bottom,
    Center,
}

impl Default for SkinAnchor {
    fn default() -> Self {
        Self::Top
    }
}

/// Smooth 90Hz animation timings controlled by `skin.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkinAnimationConfig {
    /// Duration (ms) for state fade-in & height transition. `0` disables transition animation.
    #[serde(default = "default_transition_ms")]
    pub transition_ms: u32,
    /// Duration (ms) for button hover glow fade-in/out. `0` makes hover instant.
    #[serde(default = "default_hover_ms")]
    pub hover_ms: u32,
    /// Floating window open animation style: `"none"`, `"fade"` (default), `"scale_fade"`, `"pop"`,
    /// `"zoom_out"`, `"slide_up"`, `"slide_down"`, `"slide_left"`, `"slide_right"` or `"drop"`.
    #[serde(default = "default_window_open_anim")]
    pub window_open: String,
    /// Duration (ms) for floating window open animation.
    #[serde(default = "default_window_open_ms")]
    pub window_open_ms: u32,
    /// Starting scale factor (0.5..1.0) when `window_open` is `"scale_fade"`.
    #[serde(default = "default_window_open_scale")]
    pub window_open_scale: f32,
    /// Swipe/state transition style: `"none"`, `"fade"` (default), `"slide"`, or `"slide_fade"`.
    #[serde(default = "default_swipe_transition")]
    pub swipe_transition: String,
    /// Slide travel distance in pixels for `"slide"` / `"slide_fade"` swipe transitions.
    #[serde(default = "default_swipe_distance_px")]
    pub swipe_distance_px: f32,
    /// Whether holding and dragging a swipe applies live rubber-band visual offset.
    #[serde(default)]
    pub swipe_rubber_band: bool,
    /// Effect played when a button switches the screen (`set_state`). See
    /// `transition::EFFECTS`; the default `"fade"` is the classic fade-in.
    #[serde(default = "default_state_transition")]
    pub state_transition: String,
    /// Effect per target screen, overriding `state_transition` (e.g. `{ "settings": "zoom_in" }`).
    #[serde(default)]
    pub state_transitions: HashMap<String, String>,
    /// Time (ms) the old screen takes to leave before the new one appears. `0` (default) swaps
    /// the content at once and only animates the new screen.
    #[serde(default)]
    pub state_out_ms: u32,
    /// Easing curve for screen and modal effects: `"out"`, `"linear"`, `"in"`, `"in_out"`,
    /// `"back"`, `"bounce"` or `"elastic"`. Unset uses each effect's own curve.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub easing: Option<String>,
    /// Effect played when an in-panel modal opens (same names as `state_transition`).
    #[serde(default = "default_state_transition")]
    pub modal_open: String,
    /// Floating window close animation: `"none"`, `"fade"` (default) or `"reverse"` (the open
    /// animation played backwards).
    #[serde(default = "default_window_close_anim")]
    pub window_close: String,
    /// Duration (ms) for the floating window close animation.
    #[serde(default = "default_window_close_ms")]
    pub window_close_ms: u32,
}

impl Default for SkinAnimationConfig {
    fn default() -> Self {
        Self {
            transition_ms: default_transition_ms(),
            hover_ms: default_hover_ms(),
            window_open: default_window_open_anim(),
            window_open_ms: default_window_open_ms(),
            window_open_scale: default_window_open_scale(),
            swipe_transition: default_swipe_transition(),
            swipe_distance_px: default_swipe_distance_px(),
            swipe_rubber_band: false,
            state_transition: default_state_transition(),
            state_transitions: HashMap::new(),
            state_out_ms: 0,
            easing: None,
            modal_open: default_state_transition(),
            window_close: default_window_close_anim(),
            window_close_ms: default_window_close_ms(),
        }
    }
}

fn default_window_open_anim() -> String {
    "fade".to_string()
}

fn default_window_open_ms() -> u32 {
    200
}

fn default_window_open_scale() -> f32 {
    0.88
}

fn default_swipe_transition() -> String {
    "fade".to_string()
}

fn default_state_transition() -> String {
    "fade".to_string()
}

fn default_window_close_anim() -> String {
    "fade".to_string()
}

fn default_window_close_ms() -> u32 {
    140
}

fn default_swipe_distance_px() -> f32 {
    110.0
}

/// Default visual style applied to auto-generated floating windows for Widget plugins.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FloatingFrameStyle {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub palette: HashMap<String, String>,
    #[serde(default = "default_frame_card")]
    pub card: String,
    #[serde(default)]
    pub border: Option<String>,
    #[serde(default)]
    pub radius: Option<f32>,
    #[serde(default = "default_frame_padding")]
    pub padding: f32,
    #[serde(default = "default_frame_gap")]
    pub gap: f32,
    #[serde(default = "default_frame_title_size")]
    pub title_size: f32,
    #[serde(default = "default_frame_close_w")]
    pub close_button_w: f32,
    #[serde(default = "default_frame_close_h")]
    pub close_button_h: f32,
    #[serde(default)]
    pub shadow: bool,
    #[serde(default = "default_close_btn_shape")]
    pub close_button_shape: String,
    /// Optional theme-defined label/symbol for the floating header Lock button (default `"Lock"`).
    #[serde(default = "default_frame_lock_label")]
    pub lock_label: String,
    /// Optional theme-defined label/symbol for the floating header Close button (default `"×"`).
    #[serde(default = "default_frame_close_label")]
    pub close_label: String,
    #[serde(default = "default_float_width_meters")]
    pub default_width_meters: f32,
    #[serde(default = "default_float_distance_meters")]
    pub default_distance_meters: f32,
    #[serde(default = "default_float_curvature")]
    pub default_curvature: f32,
}

impl Default for FloatingFrameStyle {
    fn default() -> Self {
        Self {
            palette: HashMap::new(),
            card: default_frame_card(),
            border: None,
            radius: Some(14.0),
            padding: default_frame_padding(),
            gap: default_frame_gap(),
            title_size: default_frame_title_size(),
            close_button_w: default_frame_close_w(),
            close_button_h: default_frame_close_h(),
            shadow: false,
            close_button_shape: default_close_btn_shape(),
            lock_label: default_frame_lock_label(),
            close_label: default_frame_close_label(),
            default_width_meters: default_float_width_meters(),
            default_distance_meters: default_float_distance_meters(),
            default_curvature: default_float_curvature(),
        }
    }
}

/// Optional GPU shared-texture video surface attached directly below a floating window's toolbar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GpuVideoSource {
    pub handle_key: String,
    pub width_key: String,
    pub height_key: String,
    pub widget_id: String,
    pub target: String,
}

/// Optional 4-way swipe configuration (smartwatch / tablet launcher style).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SwipeConfig {
    /// Ordered list of state names cycled by left/right swipe (e.g. `["home", "apps", "settings"]`).
    #[serde(default)]
    pub order: Vec<String>,
    /// Optional explicit command or state name on swipe left (overrides `order`).
    #[serde(default)]
    pub left: Option<String>,
    /// Optional explicit command or state name on swipe right (overrides `order`).
    #[serde(default)]
    pub right: Option<String>,
    /// Optional command or state name on swipe up (e.g. `"open_window:tablet"` or `"set_state:apps"`).
    #[serde(default)]
    pub up: Option<String>,
    /// Optional command or state name on swipe down (e.g. `"set_state:notif"` or `"close_window:tablet"`).
    #[serde(default)]
    pub down: Option<String>,
    /// Wrap around when swiping past the first or last state (default `true`).
    #[serde(default = "default_true")]
    pub wrap: bool,
    /// Drag distance in canvas pixels required to trigger a swipe (default `56.0`).
    #[serde(default = "default_swipe_threshold")]
    pub threshold_px: f32,
}

/// Optional per-state physical & canvas size override for floating windows (e.g., TKL vs Flick keyboard).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StateWindowSize {
    #[serde(default)]
    pub width_meters: Option<f32>,
    #[serde(default)]
    pub canvas_width: Option<u32>,
    #[serde(default)]
    pub canvas_height: Option<u32>,
}

/// Independent 3D floating window declared in `skin.json` under `windows.<id>`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FloatingWindowDef {
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub palette: HashMap<String, String>,
    #[serde(default = "default_float_width_meters")]
    pub width_meters: f32,
    #[serde(default = "default_float_distance_meters")]
    pub distance_meters: f32,
    #[serde(default = "default_float_curvature")]
    pub curvature: f32,
    #[serde(default)]
    pub canvas: SkinCanvasConfig,
    pub root: SkinNode,
    #[serde(default)]
    pub default_state: Option<String>,
    #[serde(default)]
    pub states: HashMap<String, SkinNode>,
    #[serde(default)]
    pub state_sizes: HashMap<String, StateWindowSize>,
    #[serde(default)]
    pub swipe: Option<SwipeConfig>,
    #[serde(default)]
    pub video_source: Option<GpuVideoSource>,
    /// Optional host widget ID that receives `slot_shown` / `slot_closed` for zero-process apps (e.g. PWAs).
    #[serde(default)]
    pub host_widget: Option<String>,
    /// Optional payload forwarded with lifecycle events to `host_widget`.
    #[serde(default)]
    pub host_payload: Option<serde_json::Value>,
}

/// Parsed `skin.json` manifest (Flexbox v3).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkinManifest {
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub license: String,
    #[serde(default)]
    pub description: String,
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
    #[serde(default)]
    pub anchor: SkinAnchor,
    #[serde(default)]
    pub animation: SkinAnimationConfig,
    #[serde(default)]
    pub canvas: SkinCanvasConfig,
    #[serde(default)]
    pub style: SkinStyleConfig,
    /// Default frame style used when Widgets open with `"presentation": "floating"`.
    #[serde(default)]
    pub floating_frame: FloatingFrameStyle,
    /// Date format this theme is designed around: a `datefmt` id (`en`, `dmy`, `ja`, `ja_short`,
    /// `iso`) or a `strftime` pattern. It wins over the user's choice unless they turn
    /// "Theme Date Style" off. Unset: `time.date` simply follows the user's setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_format: Option<String>,
    #[serde(default = "default_state_name")]
    pub default_state: String,
    #[serde(default = "default_theme_key", rename = "default_color", alias = "default_theme")]
    pub default_theme: String,
    #[serde(default, rename = "colors", alias = "themes")]
    pub themes: HashMap<String, SkinThemePreset>,
    /// Root Flexbox tree shared across all states (use `state_switch` inside for dynamic content).
    pub root: SkinNode,
    /// State-specific subtrees substituted wherever `state_switch` appears in `root`.
    #[serde(default)]
    pub states: HashMap<String, SkinNode>,
    #[serde(default)]
    pub state_sizes: HashMap<String, StateWindowSize>,
    #[serde(default)]
    pub swipe: Option<SwipeConfig>,
    /// Theme-owned icon overrides: maps app/icon ID (e.g. `"keyboard"`, `"desktop"`, `"obs"`)
    /// to a theme-relative PNG path (e.g. `"icons/keyboard.png"`) or custom text glyph.
    #[serde(default)]
    pub icons: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub fonts: HashMap<String, FontSpec>,
    /// Optional theme-level icon tint color (`"accent"`, `"text"`, `"muted"`, or `#RRGGBB`).
    #[serde(default)]
    pub icon_color: Option<String>,
    /// Optional theme-level icon badge style (`"none"`, `"soft"`, `"circle"`, `"squircle"`).
    #[serde(default)]
    pub icon_style: Option<String>,
    /// Independent 3D spatial floating windows opened via `open_window:<id>` / `toggle_window:<id>`.
    #[serde(default)]
    pub windows: HashMap<String, FloatingWindowDef>,
    /// In-panel floating popups/modals opened via `open_modal:<id>` / `toggle_modal:<id>`.
    #[serde(default)]
    pub modals: HashMap<String, SkinNode>,
}

/// Transparent RGBA canvas maximum dimensions declared by a skin.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkinCanvasConfig {
    #[serde(default = "default_canvas_width")]
    pub width: u32,
    #[serde(default = "default_canvas_height")]
    pub height: u32,
    #[serde(default = "default_true")]
    pub transparent: bool,
}

impl Default for SkinCanvasConfig {
    fn default() -> Self {
        Self {
            width: default_canvas_width(),
            height: default_canvas_height(),
            transparent: true,
        }
    }
}

/// Base visual styling parameters controlled purely by `skin.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkinStyleConfig {
    #[serde(default = "default_corner_radius")]
    pub corner_radius: f32,
    #[serde(default = "default_button_radius")]
    pub button_radius: f32,
    #[serde(default)]
    pub glass_sheen: bool,
    #[serde(default = "default_toggle_style")]
    pub toggle_style: String,
    #[serde(default = "default_bg_color")]
    pub bg_color: String,
    #[serde(default = "default_surface_color")]
    pub surface_color: String,
    #[serde(default)]
    pub border_color: Option<String>,
    #[serde(default = "default_button_bg")]
    pub button_bg: String,
    #[serde(default = "default_button_hover_bg")]
    pub button_hover_bg: String,
    #[serde(default = "default_text_color")]
    pub text_color: String,
    #[serde(default = "default_muted_color")]
    pub muted_color: String,
    #[serde(default = "default_success_color")]
    pub success_color: String,
    #[serde(default = "default_danger_color")]
    pub danger_color: String,
}

impl Default for SkinStyleConfig {
    fn default() -> Self {
        Self {
            corner_radius: default_corner_radius(),
            button_radius: default_button_radius(),
            glass_sheen: false,
            toggle_style: default_toggle_style(),
            bg_color: default_bg_color(),
            surface_color: default_surface_color(),
            border_color: None,
            button_bg: default_button_bg(),
            button_hover_bg: default_button_hover_bg(),
            text_color: default_text_color(),
            muted_color: default_muted_color(),
            success_color: default_success_color(),
            danger_color: default_danger_color(),
        }
    }
}

/// Theme accent preset inside `skin.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkinThemePreset {
    pub label: String,
    #[serde(default)]
    pub accent: String,
    #[serde(default)]
    pub accent_secondary: Option<String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub palette: HashMap<String, String>,
}

/// Shared Flexbox sizing hints available on any `SkinNode`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BoxProps {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blend: Option<String>,
    #[serde(default)]
    pub w: Option<f32>,
    #[serde(default)]
    pub h: Option<f32>,
    #[serde(default)]
    pub flex: Option<f32>,
    /// Free placement: horizontal offset in canvas pixels from the parent's left edge.
    /// Setting `x` and/or `y` takes the node out of the parent's Flexbox flow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f32>,
    /// Free placement: vertical offset in canvas pixels from the parent's top edge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f32>,
    /// Optional conditional visibility key (`"widget.flag"` or `"!widget.flag"`).
    #[serde(default)]
    pub visible_if: Option<String>,
}

/// Single tab entry inside a `SkinNode::Tabs` segmented tab bar.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TabItem {
    pub label: String,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub on_click: Option<String>,
}

/// Declarative Flexbox UI node rendered by `taffy` + `tiny-skia`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SkinNode {
    Row {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        gap: f32,
        #[serde(default)]
        padding: f32,
        #[serde(default)]
        align: Option<String>,
        #[serde(default)]
        justify: Option<String>,
        #[serde(default)]
        card: Option<String>,
        #[serde(default)]
        border: Option<String>,
        #[serde(default)]
        radius: Option<f32>,
        #[serde(default)]
        chamfer: Option<f32>,
        #[serde(default)]
        shadow: bool,
        /// Keep this card solid: the user's background opacity setting does not thin it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        solid: bool,
        #[serde(default)]
        children: Vec<SkinNode>,
    },
    #[serde(alias = "column")]
    Col {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        gap: f32,
        #[serde(default)]
        padding: f32,
        #[serde(default)]
        align: Option<String>,
        #[serde(default)]
        justify: Option<String>,
        #[serde(default)]
        card: Option<String>,
        #[serde(default)]
        border: Option<String>,
        #[serde(default)]
        radius: Option<f32>,
        #[serde(default)]
        chamfer: Option<f32>,
        #[serde(default)]
        shadow: bool,
        /// Keep this card solid: the user's background opacity setting does not thin it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        solid: bool,
        #[serde(default)]
        children: Vec<SkinNode>,
    },
    /// Inserts the subtree from `states.<active_state>` with smooth fade-in transition.
    StateSwitch {
        #[serde(flatten)]
        box_props: BoxProps,
    },
    Spacer {
        #[serde(default = "default_flex_one")]
        flex: f32,
    },
    Text {
        #[serde(flatten)]
        box_props: BoxProps,
        text: String,
        #[serde(default = "default_text_size")]
        size: f32,
        #[serde(default)]
        font: Option<String>,
        #[serde(default)]
        letter_spacing: f32,
        /// Weight from 100 to 900 (400 regular, 700 bold). A face that lacks it is thickened
        /// by the renderer; a variable font is better given its weight in `fonts`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        weight: Option<u16>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        italic: bool,
        /// `"upper"` or `"lower"`: change the letters' case after `{keys}` are filled in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        case: Option<String>,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        align: Option<String>,
        /// Colour of a line drawn around the letters (for text with nothing behind it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outline: Option<String>,
        /// Outline thickness in pixels (default 1.5).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outline_width: Option<f32>,
        /// Colour of a soft light spreading out from the letters.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        glow: Option<String>,
        /// How far the glow reaches, in pixels (default: a third of the text size).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        glow_radius: Option<f32>,
        /// Colour of a copy drawn behind the letters, shifted by `shadow_offset`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shadow: Option<String>,
        /// `[x, y]` shift of the shadow in pixels (default `[0, size / 14]`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shadow_offset: Option<[f32; 2]>,
    },
    Bar {
        #[serde(flatten)]
        box_props: BoxProps,
        value_key: String,
        #[serde(default)]
        color: Option<String>,
    },
    Button {
        #[serde(flatten)]
        box_props: BoxProps,
        label: String,
        #[serde(default)]
        sublabel: Option<String>,
        #[serde(default)]
        badge: Option<String>,
        #[serde(default)]
        status_key: Option<String>,
        #[serde(default)]
        shape: Option<String>,
        #[serde(default)]
        borderless: bool,
        /// Automatically highlight this button when `active_state == current skin state`.
        #[serde(default)]
        active_state: Option<String>,
        #[serde(default)]
        font_size: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        font: Option<String>,
        /// Label colour (default `text`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_color: Option<String>,
        /// `"center"` centres the label on any shape; `"left"` keeps it at the left edge.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text_align: Option<String>,
        on_click: String,
    },
    List {
        #[serde(flatten)]
        box_props: BoxProps,
        items_key: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        empty_text: Option<String>,
        #[serde(default)]
        row_height: Option<f32>,
        #[serde(default)]
        font_size: Option<f32>,
        #[serde(default)]
        padding: Option<f32>,
        /// Optional click command template per row (supports `{index}`, `{id}`, `{title}`).
        #[serde(default)]
        on_item_click: Option<String>,
        /// Optional state to transition to immediately after clicking a row (e.g. closing a dropdown).
        #[serde(default)]
        after_click_state: Option<String>,
    },
    WidgetGrid {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default = "default_grid_columns")]
        columns: usize,
        /// Optional rows per page (enables automatic pagination + bottom dot indicators).
        #[serde(default)]
        rows: Option<usize>,
        #[serde(default)]
        gap: Option<f32>,
        #[serde(default)]
        padding: Option<f32>,
        #[serde(default)]
        card_height: Option<f32>,
        #[serde(default)]
        font_size: Option<f32>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        empty_text: Option<String>,
    },
    /// Android-style Favorites Dock displaying pinned widgets (`widgets.favorites`).
    FavoritesBar {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default = "default_favorites_max")]
        max_items: usize,
        #[serde(default)]
        shape: Option<String>,
        #[serde(default = "default_favorites_gap")]
        gap: f32,
        #[serde(default)]
        empty_text: Option<String>,
    },
    /// Android-style Home Screen embedded Widget card (renders a widget's declared `embed` / `embeds.<variant>` tree inline).
    WidgetEmbed {
        #[serde(default = "default_true")]
        card: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        solid: Option<bool>,
        #[serde(flatten)]
        box_props: BoxProps,
        /// Explicit app/widget ID to embed (or omit to auto-pick the first enabled app with an embed).
        #[serde(default)]
        widget_id: Option<String>,
        /// Optional named embed variant (e.g. `"gallery"`, `"slideshow"`, `"default"`).
        #[serde(default)]
        variant: Option<String>,
        #[serde(default)]
        empty_text: Option<String>,
    },
    /// Customizable Home Screen grid supporting VR Drag & Drop of App shortcuts & Widget embeds.
    HomeBoard {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default = "default_board_cols")]
        columns: usize,
        #[serde(default = "default_board_rows")]
        rows: usize,
        #[serde(default)]
        gap: f32,
        #[serde(default)]
        padding: Option<f32>,
        #[serde(default)]
        header_height: Option<f32>,
        #[serde(default)]
        title_size: Option<f32>,
        #[serde(default)]
        edit_button_w: Option<f32>,
        #[serde(default)]
        edit_button_h: Option<f32>,
        #[serde(default)]
        show_edit_button: Option<bool>,
    },
    /// Direct Fluent UI icon primitive.
    Icon {
        #[serde(flatten)]
        box_props: BoxProps,
        name: String,
        #[serde(default = "default_icon_size")]
        size: f32,
        #[serde(default)]
        color: Option<String>,
    },
    /// Picture (`src` resolved under the active theme folder): a PNG or JPEG file, or a folder
    /// of them to show one at random and change it every `interval_secs`.
    Image {
        #[serde(flatten)]
        box_props: BoxProps,
        src: String,
        /// `"stretch"` (default), `"cover"` (fill and crop) or `"contain"` (fit inside).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fit: Option<String>,
        /// For a folder `src`: seconds between pictures (default 60). `0` keeps the first pick.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        interval_secs: Option<f32>,
        /// Paint the picture's shape in this colour, keeping only its transparency: a white or
        /// black pattern then follows the theme colour.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tint: Option<String>,
        /// Round the picture's corners by this many pixels (half the box makes a circle).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        radius: Option<f32>,
        #[serde(default = "default_image_opacity")]
        opacity: f32,
        /// The picture is part of the panel background: the user's background opacity setting
        /// thins it together with the cards. Off by default (pictures are content).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        backdrop: bool,
    },
    /// Circular progress arc / ring gauge (0..100 from `value_key`), ideal for round watch themes.
    Ring {
        #[serde(flatten)]
        box_props: BoxProps,
        value_key: String,
        #[serde(default = "default_ring_thickness")]
        thickness: f32,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        track_color: Option<String>,
        #[serde(default)]
        label: Option<String>,
    },
    WidgetToggleList {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        empty_text: Option<String>,
    },
    /// Unified Settings panel rendering `_registry.settings` (General + Widgets + per-widget modules).
    SettingsPanel {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        title: Option<String>,
        /// `"top"` (default), `"left"` (sidebar), or `"bottom"`.
        #[serde(default)]
        tab_position: Option<String>,
        /// `"list"` (default, 1 column) or `"grid"` (2 columns).
        #[serde(default)]
        layout: Option<String>,
        /// `"pill"` (default), `"rect"`, or `"underline"`.
        #[serde(default)]
        tab_style: Option<String>,
        #[serde(default)]
        row_height: Option<f32>,
        #[serde(default)]
        tab_bg: Option<String>,
        #[serde(default)]
        tab_active_bg: Option<String>,
        #[serde(default)]
        row_bg: Option<String>,
    },
    /// Generic external RGBA8 shared-memory video/window surface with normalized (u, v) pointer forwarding.
    Surface {
        #[serde(flatten)]
        box_props: BoxProps,
        /// Shared memory suffix (`Local\WristRigSurface_<shm_name>`).
        shm_name: String,
        /// Widget ID to receive `surface_click` / `surface_scroll` UI events.
        #[serde(default)]
        widget_id: Option<String>,
        /// Target identifier sent inside `ui_event.target`.
        #[serde(default)]
        target: Option<String>,
        #[serde(default)]
        empty_text: Option<String>,
    },
    /// Compact Web-style status pill / chip with optional glowing indicator dot.
    Badge {
        #[serde(flatten)]
        box_props: BoxProps,
        text: String,
        #[serde(default)]
        color: Option<String>,
        #[serde(default)]
        dot: bool,
    },
    /// Clean horizontal or vertical hairline separator with optional label.
    Divider {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        orientation: Option<String>,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        color: Option<String>,
    },
    /// A straight line across its box: `dir` is `"h"` (default, through the middle), `"v"`,
    /// `"down"` (top-left to bottom-right) or `"up"` (bottom-left to top-right).
    Line {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        dir: Option<String>,
        #[serde(default)]
        color: Option<String>,
        #[serde(default = "default_line_thickness")]
        thickness: f32,
        /// Colour of a soft light around the line.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        glow: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        glow_radius: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cap: Option<String>,
    },
    /// Part of a circle fitted in its box. `start` is in degrees clockwise from the top,
    /// `sweep` how many degrees it covers (default 360, a full circle).
    Arc {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        start: f32,
        #[serde(default = "default_arc_sweep")]
        sweep: f32,
        #[serde(default)]
        color: Option<String>,
        #[serde(default = "default_line_thickness")]
        thickness: f32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        glow: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        glow_radius: Option<f32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cap: Option<String>,
    },
    /// Modern toggle switch (track + thumb) bound to a boolean `value_key`.
    Switch {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        label: Option<String>,
        value_key: String,
        on_click: String,
    },
    /// Declarative segmented tab bar (`pill` or `underline`) linked to states or commands.
    Tabs {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        items: Vec<TabItem>,
        #[serde(default)]
        style: Option<String>,
    },
    /// Interactive horizontal slider (click or drag) emitting `on_change` with `{value}`.
    Slider {
        #[serde(flatten)]
        box_props: BoxProps,
        value_key: String,
        #[serde(default)]
        min: f32,
        #[serde(default = "default_slider_max")]
        max: f32,
        #[serde(default)]
        label: Option<String>,
        #[serde(default)]
        color: Option<String>,
        on_change: String,
    },
    /// Standalone declarative dropdown selector usable in any app or theme.
    Dropdown {
        #[serde(flatten)]
        box_props: BoxProps,
        #[serde(default)]
        label: Option<String>,
        value_key: String,
        #[serde(default)]
        options: Vec<String>,
        #[serde(default)]
        items_key: Option<String>,
        on_select: String,
    },
}

fn default_slider_max() -> f32 {
    100.0
}

/// Parse `#RRGGBB` or `#RRGGBBAA` hex colors into `[r, g, b, a]`.
pub fn parse_hex_rgba(hex: &str, fallback: [u8; 4]) -> [u8; 4] {
    let s = hex.trim().trim_start_matches('#');
    if !s.is_ascii() { return fallback; }
    match s.len() {
        6 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok();
            let g = u8::from_str_radix(&s[2..4], 16).ok();
            let b = u8::from_str_radix(&s[4..6], 16).ok();
            match (r, g, b) {
                (Some(r), Some(g), Some(b)) => [r, g, b, 255],
                _ => fallback,
            }
        }
        8 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok();
            let g = u8::from_str_radix(&s[2..4], 16).ok();
            let b = u8::from_str_radix(&s[4..6], 16).ok();
            let a = u8::from_str_radix(&s[6..8], 16).ok();
            match (r, g, b, a) {
                (Some(r), Some(g), Some(b), Some(a)) => [r, g, b, a],
                _ => fallback,
            }
        }
        _ => fallback,
    }
}

/// Manages theme discovery (`themes/<name>/theme.json`) and manifest loading.
#[derive(Debug, Clone)]
pub struct SkinManager {
    skins_root: PathBuf,
}

impl SkinManager {
    pub fn new(skins_root: impl Into<PathBuf>) -> Self {
        Self {
            skins_root: skins_root.into(),
        }
    }

    pub fn resolve_skin_path(&self, skin_name: &str) -> PathBuf {
        let dir = self.skins_root.join(skin_name);
        if dir.is_dir() {
            return dir;
        }
        let archive = self.skins_root.join(format!("{skin_name}.wrtheme"));
        if archive.is_file() {
            return archive;
        }
        let legacy_archive = self.skins_root.join(format!("{skin_name}.wrskin"));
        if legacy_archive.is_file() {
            return legacy_archive;
        }
        dir
    }

    pub fn resolve_manifest_path(&self, skin_name: &str) -> PathBuf {
        let dir = self.resolve_skin_path(skin_name);
        let primary = dir.join("theme.json");
        if primary.is_file() {
            return primary;
        }
        let legacy = dir.join("skin.json");
        if legacy.is_file() {
            return legacy;
        }
        primary
    }

    pub fn load_manifest(&self, skin_name: &str) -> Result<SkinManifest> {
        // The built-in theme never comes from disk, even if a folder of that name exists.
        if skin_name == crate::safe_mode::THEME_ID {
            return Ok(crate::safe_mode::theme());
        }
        let resolved = self.resolve_skin_path(skin_name);
        if matches!(
            resolved.extension().and_then(|e| e.to_str()),
            Some("wrtheme") | Some("wrskin")
        ) {
            bail!(
                "theme archive extraction is not yet implemented for {}",
                resolved.display()
            );
        }

        let manifest_path = self.resolve_manifest_path(skin_name);
        let raw = fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read theme manifest: {}", manifest_path.display()))?;
        let manifest: SkinManifest = serde_json::from_str(&raw)
            .with_context(|| format!("failed to parse theme manifest: {}", manifest_path.display()))?;
        Ok(manifest)
    }

    pub fn list_skins(&self) -> Vec<String> {
        let mut names = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.skins_root) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && (p.join("theme.json").is_file() || p.join("skin.json").is_file()) {
                    if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                        names.push(name.to_string());
                    }
                }
            }
        }
        names.sort();
        names
    }
}

fn default_state_name() -> String {
    "compact".to_string()
}

fn default_theme_key() -> String {
    "cyan".to_string()
}

fn default_canvas_width() -> u32 {
    760
}

fn default_canvas_height() -> u32 {
    560
}

fn default_float_width_meters() -> f32 {
    0.42
}

fn default_float_distance_meters() -> f32 {
    0.65
}

fn default_float_curvature() -> f32 {
    0.06
}

fn default_frame_card() -> String {
    "bg".to_string()
}

fn default_frame_padding() -> f32 {
    8.0
}

fn default_frame_gap() -> f32 {
    6.0
}

fn default_frame_title_size() -> f32 {
    13.0
}

fn default_frame_close_w() -> f32 {
    56.0
}

fn default_frame_close_h() -> f32 {
    36.0
}

fn default_close_btn_shape() -> String {
    "pill".to_string()
}

fn default_frame_lock_label() -> String {
    "Lock".to_string()
}

fn default_frame_close_label() -> String {
    "×".to_string()
}

fn default_swipe_threshold() -> f32 {
    56.0
}

fn default_true() -> bool {
    true
}

fn default_corner_radius() -> f32 {
    16.0
}

fn default_button_radius() -> f32 {
    12.0
}

fn default_toggle_style() -> String {
    "badge".to_string()
}

fn default_transition_ms() -> u32 {
    180
}

fn default_hover_ms() -> u32 {
    110
}

fn default_flex_one() -> f32 {
    1.0
}

fn default_text_size() -> f32 {
    14.0
}

fn default_grid_columns() -> usize {
    3
}

fn default_board_cols() -> usize {
    4
}

fn default_board_rows() -> usize {
    3
}

fn default_favorites_max() -> usize {
    5
}

fn default_favorites_gap() -> f32 {
    10.0
}

/// A font a theme ships: just its file, or the file with adjustments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FontSpec {
    File(String),
    Detailed {
        file: String,
        /// For a variable font: the weight to use, 1 to 1000 (its `wght` axis).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        weight: Option<u16>,
        /// Move the text down (positive) or up, as a fraction of its size, for faces that sit
        /// higher or lower in their line than the built-in ones.
        #[serde(default)]
        shift_y: f32,
    },
}

impl FontSpec {
    pub fn file(&self) -> &str {
        match self {
            Self::File(file) | Self::Detailed { file, .. } => file,
        }
    }

    pub fn weight(&self) -> Option<u16> {
        match self {
            Self::File(_) => None,
            Self::Detailed { weight, .. } => weight.map(|w| w.clamp(1, 1000)),
        }
    }

    pub fn shift_y(&self) -> f32 {
        match self {
            Self::File(_) => 0.0,
            Self::Detailed { shift_y, .. } => shift_y.clamp(-1.0, 1.0),
        }
    }
}

fn default_line_thickness() -> f32 {
    2.0
}

fn default_arc_sweep() -> f32 {
    360.0
}

fn default_icon_size() -> f32 {
    24.0
}

fn default_image_opacity() -> f32 {
    1.0
}

fn default_ring_thickness() -> f32 {
    8.0
}

fn default_bg_color() -> String {
    "#090e18dc".to_string()
}

fn default_surface_color() -> String {
    "#0f172ad4".to_string()
}

fn default_button_bg() -> String {
    "#0f172ab9".to_string()
}

fn default_button_hover_bg() -> String {
    "#22d3ee30".to_string()
}

fn default_text_color() -> String {
    "#ecfeffff".to_string()
}

fn default_muted_color() -> String {
    "#94a3b8ff".to_string()
}

fn default_success_color() -> String {
    "#34d399ff".to_string()
}

fn default_danger_color() -> String {
    "#f87171ff".to_string()
}
