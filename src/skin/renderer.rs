//! Flexbox (`taffy`) + `tiny-skia` + `ab_glyph` native skin renderer with 90Hz animations:
//! - Smooth ease-out height transitions & content fade-in on state switches
//! - Per-button smooth hover glow interpolation
//! - Zero hardcoded coordinates or visual styles (100% driven by `skin.json`)

use std::collections::HashMap;
use std::path::Path;

use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use anyhow::{Context, Result};
use serde_json::Value;
use taffy::prelude::*;
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, PathBuilder, Pixmap, Point, SpreadMode,
    Stroke, Transform,
};
use tracing::{info, warn};

use crate::config::SkinConfig;
use crate::config::WristConfig;
use crate::skin::d2d::{scale_about, ImageFit, UiDrawCmd};
use crate::skin::fonts::{self, TextLayout, TextStyle, ThemeFont};
use crate::skin::transition::{self, TransitionFrame};
use crate::skin::surface::SurfaceReaderCache;
use crate::skin::{BoxProps, FloatingWindowDef, SkinAnchor, SkinManifest, SkinNode, parse_hex_rgba};
use crate::vr::overlay::VrPointerEvent;
use crate::widgets::manager::{APP_SECTION_PREFIX, NumericSettingRange, SettingSlider};
use crate::widgets::store::WidgetStateStore;

/// Command emitted by the declarative skin engine when a button is clicked in VR.
#[derive(Debug, Clone)]
pub enum SkinUiCommand {
    TriggerAction(String),
    WidgetEvent {
        widget_id: String,
        event: String,
        target: String,
        value: Option<Value>,
    },
    SystemCommand(String),
    OpenWindow(String),
    CloseWindow(String),
    ToggleWindow(String),
    WindowCurve(String),
    WindowLock(String),
    ToggleWidgetFloat(String),
    OpenWidgetFloatNew(String),
    StateChanged(String),
    ThemeChanged(String),
    WristGrabbed(WristConfig),
}

#[derive(Debug, Clone)]
struct HitRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    command: String,
}

#[derive(Debug, Clone)]
struct SurfaceHitRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    widget_id: String,
    target: String,
}

#[derive(Debug, Clone)]
struct SliderHitRect {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    range: SliderRange,
    /// Command sent for each new value during a settings drag (see `SettingSlider`).
    preview_cmd: Option<String>,
    on_change: String,
}

const SLIDER_KNOB_RADIUS: f32 = 10.0;

#[derive(Debug, Clone, Copy)]
enum SliderRange {
    Continuous { min: f32, max: f32 },
    Setting(NumericSettingRange),
}

impl SliderHitRect {
    fn contains(&self, x: f32, y: f32) -> bool {
        let pad = match self.range {
            SliderRange::Continuous { .. } => 0.0,
            SliderRange::Setting(_) => SLIDER_KNOB_RADIUS,
        };
        x >= self.x - pad && x <= self.x + self.w + pad && y >= self.y && y <= self.y + self.h
    }

    fn setting_value_at(&self, x: f32) -> Option<f64> {
        let SliderRange::Setting(range) = self.range else {
            return None;
        };
        let t = f64::from(((x - self.x) / self.w).clamp(0.0, 1.0));
        range.snap(range.min + (range.max - range.min) * t)
    }

    fn continuous_command_at(&self, x: f32) -> Option<String> {
        let SliderRange::Continuous { min, max } = self.range else {
            return None;
        };
        let t = ((x - self.x) / self.w.max(1.0)).clamp(0.0, 1.0);
        let val = min + (max - min) * t;
        Some(self.on_change.replace("{value}", &format!("{val:.1}")))
    }
}

struct ActiveSlider {
    hit: SliderHitRect,
    preview: Option<f64>,
}

/// Pure-Rust Flexbox skin renderer with 90Hz fade/height/hover animations.
pub struct NativeSkinRenderer {
    manifest: SkinManifest,
    active_state: String,
    active_modal: Option<String>,
    modal_fade: f32,
    theme_order: Vec<String>,
    active_theme: String,
    window_palette: HashMap<String, String>,
    active_settings_category: String,
    settings_dropdown: Option<(String, String, Vec<String>, String)>,
    settings_dropdown_candidates: Vec<(String, String, Vec<String>, String)>,
    /// App whose own settings page is open inside the APPS tab.
    settings_app: Option<String>,
    /// Command of the `confirm` setting that was tapped once and waits for the second tap.
    settings_confirm: Option<String>,
    list_scroll: usize,
    grid_page: usize,
    widget_embeds: HashMap<(String, String), SkinNode>,
    theme_dir: Option<std::path::PathBuf>,
    hovered_commands: [Option<String>; 2],
    hover_progress: HashMap<String, f32>,
    pending_flick: Option<(String, f32, f32, f32, f32)>,
    pending_swipe: Option<(f32, f32, f32, f32, std::time::Instant, bool, Option<String>)>,
    state_slide: (f32, f32),
    board_edit_mode: bool,
    board_pick_cell: Option<(usize, usize)>,
    board_geom: Option<(f32, f32, f32, f32, usize, usize, f32)>,
    board_dragging: Option<(usize, f32, f32, f32, f32, std::time::Instant, bool)>,
    slider_rects: Vec<SliderHitRect>,
    active_slider: Option<ActiveSlider>,
    node_dropdown: Option<(f32, f32, f32, String, String, Vec<String>, String)>,
    node_dropdown_candidates: Vec<(f32, f32, f32, String, String, Vec<String>, String)>,
    state_fade: f32,
    /// Effect of the screen switch that is playing.
    trans_effect: String,
    /// The switch goes to a later screen (decides which side `"slide"` comes from).
    trans_forward: bool,
    /// Screen that is still leaving, with its progress (0..1).
    outgoing: Option<(String, f32)>,
    /// Screen root (plan index) whose children appear one after another this frame, with the
    /// progress of the whole transition.
    cascade: Option<(usize, f32)>,
    /// How solid card backgrounds are (the user's setting). Text and controls ignore it.
    backdrop_opacity: f32,
    /// Picture folders shown by `image` nodes, keyed by folder.
    slideshows: HashMap<std::path::PathBuf, Slideshow>,
    /// App grids with more than one page, as `(x, y, w, h, page, pages)`: a sideways swipe that
    /// starts inside one turns its page.
    paged_grids: Vec<(f32, f32, f32, f32, usize, usize)>,
    animated_height: f32,
    target_height: f32,
    hit_rects: Vec<HitRect>,
    surface_rects: Vec<SurfaceHitRect>,
    surface_names: Vec<String>,
    surfaces: SurfaceReaderCache,
    pixmap: Pixmap,
    last_store_version: u64,
    watched_namespaces: Vec<String>,
    last_surface_render: std::time::Instant,
    gpu_mode: bool,
    draw_cmds: Vec<UiDrawCmd>,
    dirty: bool,
    theme_fonts: HashMap<String, ThemeFont>,
    font_ui: FontVec,
    font_mono: FontVec,
}

impl NativeSkinRenderer {
    pub fn new(manifest: SkinManifest, skin_config: &SkinConfig) -> Result<Self> {
        warn_unknown_effects(&manifest);
        let width = manifest.canvas.width.max(128);
        let height = manifest.canvas.height.max(128);
        let pixmap = Pixmap::new(width, height).context("failed to allocate skin pixmap")?;
        let (font_ui, font_mono) = load_system_fonts()?;

        let mut theme_order: Vec<String> = manifest.themes.keys().cloned().collect();
        theme_order.sort();
        if theme_order.is_empty() {
            theme_order.push("cyan".to_string());
        }

        let active_theme = if manifest.themes.contains_key(&skin_config.theme) {
            skin_config.theme.clone()
        } else if manifest.themes.contains_key(&manifest.default_theme) {
            manifest.default_theme.clone()
        } else {
            theme_order[0].clone()
        };

        let active_state = if manifest.states.contains_key(&skin_config.default_state) {
            skin_config.default_state.clone()
        } else if manifest.states.contains_key(&manifest.default_state) {
            manifest.default_state.clone()
        } else {
            manifest
                .states
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| "compact".to_string())
        };

        let watched_namespaces = collect_manifest_namespaces(&manifest);
        Ok(Self {
            manifest,
            active_state,
            active_modal: None,
            modal_fade: 0.0,
            theme_order,
            active_theme,
            window_palette: HashMap::new(),
            active_settings_category: "DISPLAY".to_string(),
            settings_dropdown: None,
            settings_dropdown_candidates: Vec::new(),
            settings_app: None,
            settings_confirm: None,
            list_scroll: 0,
            grid_page: 0,
            widget_embeds: HashMap::new(),
            theme_dir: None,
            hovered_commands: [None, None],
            hover_progress: HashMap::new(),
            pending_flick: None,
            pending_swipe: None,
            state_slide: (0.0, 0.0),
            board_edit_mode: false,
            board_pick_cell: None,
            board_geom: None,
            board_dragging: None,
            slider_rects: Vec::new(),
            active_slider: None,
            node_dropdown: None,
            node_dropdown_candidates: Vec::new(),
            state_fade: 1.0,
            trans_effect: "fade".to_string(),
            trans_forward: true,
            outgoing: None,
            cascade: None,
            backdrop_opacity: 1.0,
            slideshows: HashMap::new(),
            paged_grids: Vec::new(),
            animated_height: 0.0,
            target_height: 0.0,
            hit_rects: Vec::new(),
            surface_rects: Vec::new(),
            surface_names: Vec::new(),
            surfaces: SurfaceReaderCache::default(),
            pixmap,
            last_store_version: u64::MAX,
            watched_namespaces,
            last_surface_render: std::time::Instant::now() - std::time::Duration::from_secs(1),
            gpu_mode: false,
            draw_cmds: Vec::new(),
            dirty: true,
            theme_fonts: HashMap::new(),
            font_ui,
            font_mono,
        })
    }

    /// Create a renderer for an independent 3D floating window declared under `manifest.windows.<id>`.
    pub fn for_floating_window(
        parent_manifest: &SkinManifest,
        win_def: &FloatingWindowDef,
        active_theme: &str,
    ) -> Result<Self> {
        let mut sub_manifest = parent_manifest.clone();
        sub_manifest.canvas = win_def.canvas.clone();
        sub_manifest.root = win_def.root.clone();
        sub_manifest.swipe = win_def.swipe.clone();
        sub_manifest.state_sizes = win_def.state_sizes.clone();
        if !win_def.states.is_empty() {
            sub_manifest.states = win_def.states.clone();
            if let Some(ds) = &win_def.default_state {
                sub_manifest.default_state = ds.clone();
            } else if let Some(first) = win_def.states.keys().next() {
                sub_manifest.default_state = first.clone();
            }
        }
        let cfg = SkinConfig {
            active: sub_manifest.id.clone(),
            theme: active_theme.to_string(),
            default_state: sub_manifest.default_state.clone(),
            hot_reload: false,
        };
        let mut r = Self::new(sub_manifest, &cfg)?;
        r.window_palette = win_def.palette.clone();
        r.state_fade = 0.0;
        Ok(r)
    }

    pub fn manifest(&self) -> &SkinManifest {
        &self.manifest
    }

    /// Resize the renderer's offscreen canvas (used when switching between states with different `state_sizes`).
    pub fn resize_canvas(&mut self, w: u32, h: u32) {
        let nw = w.max(64);
        let nh = h.max(64);
        if self.pixmap.width() == nw && self.pixmap.height() == nh {
            return;
        }
        if let Some(new_pm) = Pixmap::new(nw, nh) {
            self.pixmap = new_pm;
            self.manifest.canvas.width = nw;
            self.manifest.canvas.height = nh;
            self.animated_height = nh as f32;
            self.target_height = nh as f32;
            self.dirty = true;
        }
    }

    pub fn active_theme(&self) -> &str {
        &self.active_theme
    }

    pub fn set_theme(&mut self, theme: &str) {
        if self.manifest.themes.contains_key(theme) && self.active_theme != theme {
            self.active_theme = theme.to_string();
            self.dirty = true;
        }
    }

    pub fn anchor(&self) -> SkinAnchor {
        self.manifest.anchor
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    pub fn set_widget_embeds(&mut self, embeds: HashMap<(String, String), SkinNode>) {
        self.widget_embeds = embeds;
        self.dirty = true;
    }

    /// The `(page, pages)` of the paged app grid under a point, if any.
    fn paged_grid_at(&self, px: f32, py: f32) -> Option<(usize, usize)> {
        self.paged_grids
            .iter()
            .find(|(x, y, w, h, _, _)| px >= *x && px <= x + w && py >= *y && py <= y + h)
            .map(|(_, _, _, _, page, pages)| (*page, *pages))
    }

    /// Date format the active theme fixes for itself, if any.
    pub fn theme_date_format(&self) -> Option<&str> {
        self.manifest.date_format.as_deref()
    }

    pub fn widget_embeds(&self) -> &HashMap<(String, String), SkinNode> {
        &self.widget_embeds
    }

    pub fn set_theme_dir(&mut self, dir: std::path::PathBuf) {
        self.theme_fonts.clear();
        for (name, path) in &self.manifest.fonts.clone() {
            if matches!(name.as_str(), "ui" | "mono") { continue; }
            match fonts::load(&dir, path) {
                Ok(font) => { self.theme_fonts.insert(name.clone(), font); }
                Err(_) => {
                    // A face and its floating windows may load the same missing alias.
                    use std::sync::{Mutex, OnceLock};
                    static WARNED: OnceLock<Mutex<std::collections::HashSet<(std::path::PathBuf, String)>>> = OnceLock::new();
                    if WARNED.get_or_init(Default::default).lock().unwrap().insert((dir.clone(), name.clone())) {
                        warn!(font = %name, "theme font unavailable, using ui");
                    }
                }
            }
        }
        self.theme_dir = Some(dir);
        self.dirty = true;
    }

    /// Set how solid the panel background is (0 = cards invisible, 1 = as the theme draws them).
    /// Cards (including opt-in embed placeholders) and backdrop pictures follow it.
    pub fn set_backdrop_opacity(&mut self, opacity: f32) {
        let opacity = opacity.clamp(0.0, 1.0);
        if (self.backdrop_opacity - opacity).abs() > 0.001 {
            self.backdrop_opacity = opacity;
            self.dirty = true;
        }
    }

    pub fn theme_dir(&self) -> Option<&std::path::PathBuf> {
        self.theme_dir.as_ref()
    }

    pub fn reload_manifest(&mut self, manifest: SkinManifest, theme_dir: std::path::PathBuf) {
        let mut theme_order: Vec<String> = manifest.themes.keys().cloned().collect();
        theme_order.sort();
        if !theme_order.is_empty() {
            self.theme_order = theme_order;
            if !manifest.themes.contains_key(&self.active_theme) {
                self.active_theme = self.theme_order[0].clone();
            }
        }
        if !manifest.states.contains_key(&self.active_state) {
            self.active_state = manifest.default_state.clone();
        }
        let w = manifest.canvas.width.max(128);
        let h = manifest.canvas.height.max(128);
        if w != self.pixmap.width() || h != self.pixmap.height() {
            if let Some(pm) = Pixmap::new(w, h) {
                self.pixmap = pm;
            }
        }
        self.manifest = manifest;
        self.set_theme_dir(theme_dir);
        self.state_fade = 0.0;
        self.trans_effect = "fade".to_string();
        self.outgoing = None;
        self.slideshows.clear();
        self.dirty = true;
        warn_unknown_effects(&self.manifest);
        info!(skin = %self.manifest.id, "hot-reloaded Flexbox skin.json");
    }

    /// Switch to `target` and start the theme's effect for it.
    fn begin_state_transition(&mut self, target: &str) {
        let anim = &self.manifest.animation;
        let effect = anim
            .state_transitions
            .get(target)
            .cloned()
            .unwrap_or_else(|| anim.state_transition.clone());
        let order = self.manifest.swipe.as_ref().map(|s| s.order.as_slice()).unwrap_or(&[]);
        let index_of = |name: &str| order.iter().position(|n| n == name);
        self.trans_forward = match (index_of(&self.active_state), index_of(target)) {
            (Some(from), Some(to)) => to >= from,
            // Without a declared order, going back to the first screen reads as "back".
            _ => target != self.manifest.default_state,
        };
        let plays_exit = anim.state_out_ms > 0 && anim.transition_ms > 0 && effect != "none";
        self.outgoing = plays_exit.then(|| (self.active_state.clone(), 0.0));
        self.trans_effect = effect;
        self.active_state = target.to_string();
        self.state_fade = 0.0;
    }

    /// A swipe gesture moves the screen itself (`animation.swipe_transition`), so the button
    /// effect must not play on top of it.
    fn use_swipe_transition(&mut self) {
        self.outgoing = None;
        self.trans_effect = "fade".to_string();
    }

    /// Placement of the switching screen for this frame, and the progress to cascade its
    /// children with when the effect is `"cascade"`.
    fn state_transition_frame(&self) -> (TransitionFrame, Option<f32>) {
        let anim = &self.manifest.animation;
        let distance = anim.swipe_distance_px.max(0.0);
        let easing = anim.easing.as_deref();
        let effect = self.trans_effect.as_str();
        let (frame, shown) = match &self.outgoing {
            Some((_, p)) => (
                transition::exit_frame(effect, easing, *p, self.trans_forward, distance),
                1.0 - *p,
            ),
            None => (
                transition::enter_frame(effect, easing, self.state_fade, self.trans_forward, distance),
                self.state_fade,
            ),
        };
        let cascade = (effect == "cascade" && self.outgoing.is_none() && shown < 1.0).then_some(shown);
        (self.drawable_frame(frame, shown), cascade)
    }

    /// The CPU renderer cannot scale or clip; such effects fall back to a plain fade there.
    fn drawable_frame(&self, frame: TransitionFrame, shown: f32) -> TransitionFrame {
        if !self.gpu_mode && frame.needs_gpu() {
            TransitionFrame {
                opacity: transition::ease("out", shown),
                ..TransitionFrame::REST
            }
        } else {
            frame
        }
    }

    /// Emit the GPU clip / scale of `frame` for content occupying `(x, y, w, h)`.
    /// Returns what was pushed, for `pop_transition_fx`.
    fn push_transition_fx(&mut self, frame: &TransitionFrame, x: f32, y: f32, w: f32, h: f32) -> (bool, bool) {
        if !self.gpu_mode {
            return (false, false);
        }
        let mut pushed = (false, false);
        if let Some([l, t, r, b]) = frame.clip {
            self.draw_cmds.push(UiDrawCmd::PushClip {
                x: x + w * l,
                y: y + h * t,
                w: w * (r - l),
                h: h * (b - t),
            });
            pushed.0 = true;
        }
        if frame.needs_gpu() && frame.clip.is_none() {
            self.draw_cmds.push(UiDrawCmd::PushTransform {
                m: scale_about(frame.sx, frame.sy, x + w * 0.5, y + h * 0.5),
            });
            pushed.1 = true;
        }
        pushed
    }

    fn pop_transition_fx(&mut self, pushed: (bool, bool)) {
        if pushed.1 {
            self.draw_cmds.push(UiDrawCmd::PopTransform);
        }
        if pushed.0 {
            self.draw_cmds.push(UiDrawCmd::PopClip);
        }
    }

    /// Advance 90Hz fade-in, height easing, and per-button hover animations.
    pub fn tick_animations(&mut self, dt_secs: f32) {
        let trans_secs = (self.manifest.animation.transition_ms as f32 / 1000.0).max(0.0);
        let out_secs = self.manifest.animation.state_out_ms as f32 / 1000.0;
        if let Some((_, progress)) = self.outgoing.as_mut() {
            // The old screen leaves first; the new one starts once it is gone.
            if out_secs <= 0.001 || trans_secs <= 0.001 {
                *progress = 1.0;
            } else {
                *progress += dt_secs / out_secs;
            }
            if *progress >= 1.0 {
                self.outgoing = None;
            }
            self.dirty = true;
        } else if self.state_fade < 1.0 {
            if trans_secs <= 0.001 {
                self.state_fade = 1.0;
            } else {
                self.state_fade = (self.state_fade + dt_secs / trans_secs).min(1.0);
            }
            self.dirty = true;
        }
        if self.state_slide.0.abs() > 0.5 || self.state_slide.1.abs() > 0.5 {
            if trans_secs <= 0.001 {
                self.state_slide = (0.0, 0.0);
            } else {
                let k = (1.0 - (-dt_secs * 16.0).exp()).clamp(0.0, 1.0);
                self.state_slide.0 *= 1.0 - k;
                self.state_slide.1 *= 1.0 - k;
                if self.state_slide.0.abs() <= 0.6 {
                    self.state_slide.0 = 0.0;
                }
                if self.state_slide.1.abs() <= 0.6 {
                    self.state_slide.1 = 0.0;
                }
            }
            self.dirty = true;
        }

        if self.active_modal.is_some() && self.modal_fade < 1.0 {
            if trans_secs <= 0.001 {
                self.modal_fade = 1.0;
            } else {
                self.modal_fade = (self.modal_fade + dt_secs / trans_secs).min(1.0);
            }
            self.dirty = true;
        }

        if self.target_height > 0.0 && (self.animated_height - self.target_height).abs() > 0.5 {
            if self.animated_height <= 1.0 || trans_secs <= 0.001 {
                self.animated_height = self.target_height;
            } else {
                let alpha = (dt_secs / (trans_secs * 0.45)).clamp(0.0, 1.0);
                self.animated_height += (self.target_height - self.animated_height) * alpha;
                if (self.animated_height - self.target_height).abs() <= 0.8 {
                    self.animated_height = self.target_height;
                }
            }
            self.dirty = true;
        }

        // Picture folders: cross-fade to the next picture when its time is up.
        let now = std::time::Instant::now();
        for (dir, show) in self.slideshows.iter_mut() {
            if show.fade < 1.0 {
                show.fade = (show.fade + dt_secs / SLIDESHOW_FADE_SECS).min(1.0);
                if show.fade >= 1.0 {
                    show.previous = None;
                }
                self.dirty = true;
            }
            if show.interval_secs > 0.0 && now >= show.next_at {
                show.next_at = now + std::time::Duration::from_secs_f32(show.interval_secs);
                // Listing the folder again picks up pictures the user dropped in meanwhile.
                let next = pick_picture(dir, show.current.as_deref());
                if next.is_some() && next != show.current {
                    show.previous = show.current.take();
                    show.current = next;
                    show.fade = 0.0;
                    self.dirty = true;
                }
            }
        }

        let hover_secs = (self.manifest.animation.hover_ms as f32 / 1000.0).max(0.0);
        let hovered_keys = self.hovered_commands.clone();
        for hk in hovered_keys.iter().flatten() {
            self.hover_progress.entry(hk.clone()).or_insert(0.0);
        }

        let mut any_hover_moving = false;
        self.hover_progress.retain(|k, v| {
            let is_hovered = hovered_keys
                .iter()
                .any(|hk| hk.as_deref() == Some(k.as_str()));
            let target = if is_hovered { 1.0 } else { 0.0 };
            if (*v - target).abs() > 0.005 {
                if hover_secs <= 0.001 {
                    *v = target;
                } else {
                    let step = dt_secs / hover_secs;
                    if target > *v {
                        *v = (*v + step).min(1.0);
                    } else {
                        *v = (*v - step).max(0.0);
                    }
                }
                any_hover_moving = true;
            }
            *v > 0.001 || target > 0.0
        });

        if any_hover_moving {
            self.dirty = true;
        }
    }

    pub fn handle_pointer(&mut self, ev: VrPointerEvent) -> Option<SkinUiCommand> {
        match ev {
            VrPointerEvent::Move { hand, x, y } => {
                if let Some(sl) = &mut self.active_slider {
                    if let Some(value) = sl.hit.setting_value_at(x) {
                        if sl.preview != Some(value) {
                            sl.preview = Some(value);
                            self.dirty = true;
                            if let Some(cmd) = sl.hit.preview_cmd.as_ref().map(|c| c.replace("{value}", &value.to_string())) {
                                return self.execute_command(&cmd);
                            }
                        }
                    } else if let Some(cmd) = sl.hit.continuous_command_at(x) {
                        self.dirty = true;
                        return self.execute_command(&cmd);
                    }
                    return None;
                }
                if let Some((idx, sx, sy, _, _, pressed_at, active)) = self.board_dragging {
                    let dist = (x - sx).hypot(y - sy);
                    let held_ms = pressed_at.elapsed().as_millis();
                    let now_active = active || (held_ms >= 180 && dist >= 18.0) || dist >= 32.0;
                    self.board_dragging = Some((idx, sx, sy, x, y, pressed_at, now_active));
                    if now_active {
                        self.dirty = true;
                    }
                }
                if let Some((_, _, _, ref mut cx, ref mut cy)) = self.pending_flick {
                    *cx = x;
                    *cy = y;
                    self.dirty = true;
                }
                if let Some((sx, sy, ref mut cx, ref mut cy, pressed_at, ref mut dragging, _)) =
                    self.pending_swipe
                {
                    *cx = x;
                    *cy = y;
                    let dist = (x - sx).hypot(y - sy);
                    let held_ms = pressed_at.elapsed().as_millis();
                    let thresh = self
                        .manifest
                        .swipe
                        .as_ref()
                        .map(|s| s.threshold_px.max(24.0))
                        .unwrap_or(56.0);
                    if !*dragging && ((held_ms >= 150 && dist >= 28.0) || dist >= thresh) {
                        *dragging = true;
                    }
                    if *dragging {
                        self.dirty = true;
                    }
                }
                let h = (hand as usize).min(1);
                let next_hover = self.hit_test(x, y).map(|r| r.command.clone());
                if next_hover != self.hovered_commands[h] {
                    self.hovered_commands[h] = next_hover.clone();
                    self.dirty = true;
                    if let Some(cmd) = next_hover {
                        if let Some(tgt) = cmd
                            .strip_prefix("widget:keyboard:")
                            .or_else(|| cmd.strip_prefix("flick:keyboard:"))
                        {
                            return Some(SkinUiCommand::WidgetEvent {
                                widget_id: "keyboard".to_string(),
                                event: "hover".to_string(),
                                target: tgt.to_string(),
                                value: None,
                            });
                        }
                    }
                }
                None
            }
            VrPointerEvent::Leave { hand } => {
                let h = (hand as usize).min(1);
                if self.hovered_commands[h].take().is_some() {
                    self.dirty = true;
                }
                None
            }
            VrPointerEvent::ButtonDown { x, y, button } => {
                if self.active_slider.as_ref().is_some_and(|sl| sl.preview.is_some()) {
                    return None;
                }
                if let Some(sr) = self
                    .surface_rects
                    .iter()
                    .rev()
                    .find(|r| x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h)
                {
                    let u = ((x - sr.x) / sr.w.max(1.0)).clamp(0.0, 1.0);
                    let v = ((y - sr.y) / sr.h.max(1.0)).clamp(0.0, 1.0);
                    return Some(SkinUiCommand::WidgetEvent {
                        widget_id: sr.widget_id.clone(),
                        event: "surface_click".to_string(),
                        target: sr.target.clone(),
                        value: Some(serde_json::json!({ "u": u, "v": v })),
                    });
                }
                if let Some(hit) = self
                    .slider_rects
                    .iter()
                    .rev()
                    .find(|r| r.contains(x, y))
                    .cloned()
                {
                    if matches!(hit.range, SliderRange::Setting(_)) && button != 1 {
                        return None;
                    }
                    let preview = hit.setting_value_at(x);
                    let cmd = hit.continuous_command_at(x);
                    self.active_slider = Some(ActiveSlider { hit, preview });
                    self.dirty = true;
                    return cmd.and_then(|cmd| self.execute_command(&cmd));
                }
                let hit_cmd = self.hit_test(x, y).map(|r| r.command.clone());
                if let Some(ref cmd_str) = hit_cmd {
                    if let Some(idx_str) = cmd_str.strip_prefix("board_drag:") {
                        if let Ok(idx) = idx_str.parse::<usize>() {
                            self.board_dragging = Some((idx, x, y, x, y, std::time::Instant::now(), false));
                            return None;
                        }
                    }
                    if cmd_str.starts_with("flick:") {
                        self.pending_flick = Some((cmd_str.clone(), x, y, x, y));
                        self.dirty = true;
                        return None;
                    }
                }
                let swipe_active = !self.board_edit_mode
                    && self.node_dropdown.is_none()
                    && self
                        .manifest
                        .swipe
                        .as_ref()
                        .map(|s| {
                            s.order.len() > 1
                                || s.left.is_some()
                                || s.right.is_some()
                                || s.up.is_some()
                                || s.down.is_some()
                        })
                        .unwrap_or(false)
                    || (!self.board_edit_mode
                        && self.node_dropdown.is_none()
                        && self.paged_grid_at(x, y).is_some());
                if swipe_active {
                    self.pending_swipe = Some((x, y, x, y, std::time::Instant::now(), false, hit_cmd));
                    return None;
                }
                let cmd_str = hit_cmd?;
                self.execute_command(&cmd_str)
            }
            VrPointerEvent::ButtonRepeat { x, y } => {
                // Never repeat while a flick gesture, slider drag, or board drag is active!
                if self.pending_flick.is_some()
                    || self.board_dragging.is_some()
                    || self.active_slider.is_some()
                {
                    return None;
                }
                let cmd_str = self.hit_test(x, y)?.command.clone();
                if cmd_str.starts_with("flick:")
                    || cmd_str.starts_with("set_state:")
                    || cmd_str.starts_with("close_window:")
                    || cmd_str.starts_with("toggle_")
                {
                    return None;
                }
                self.execute_command(&cmd_str)
            }
            VrPointerEvent::ButtonUp { x, y, .. } => {
                if let Some(sl) = self.active_slider.take() {
                    self.dirty = true;
                    // Settings drags preview locally and dispatch once on release.
                    let value = sl.hit.setting_value_at(x).or(sl.preview)?;
                    let cmd = sl.hit.on_change.replace("{value}", &value.to_string());
                    return self.execute_command(&cmd);
                }
                if let Some((idx, _, _, _, _, _, active)) = self.board_dragging.take() {
                    self.dirty = true;
                    if active {
                        if let Some((gx, gy, cw, ch, cols, rows, gap)) = self.board_geom {
                            let c = (((x - gx) / (cw + gap)).floor() as isize)
                                .clamp(0, cols.saturating_sub(1) as isize) as usize;
                            let r = (((y - gy) / (ch + gap)).floor() as isize)
                                .clamp(0, rows.saturating_sub(1) as isize) as usize;
                            return Some(SkinUiCommand::SystemCommand(format!(
                                "board_move:{idx}:{c}:{r}"
                            )));
                        }
                    }
                    return None;
                }
                if let Some((cmd_str, sx, sy, _, _)) = self.pending_flick.take() {
                    self.dirty = true;
                    let rest = cmd_str.strip_prefix("flick:")?;
                    let mut parts = rest.splitn(2, ':');
                    let (widget_id, target) = (parts.next()?, parts.next()?);
                    let dir = flick_direction(x - sx, y - sy);
                    return Some(SkinUiCommand::WidgetEvent {
                        widget_id: widget_id.to_string(),
                        event: "flick".to_string(),
                        target: target.to_string(),
                        value: Some(serde_json::json!({ "dir": dir })),
                    });
                }
                if let Some((sx, sy, _, _, _, dragging, deferred_cmd)) = self.pending_swipe.take() {
                    self.dirty = true;
                    let dx = x - sx;
                    let dy = y - sy;
                    if dragging {
                        // A sideways swipe that began inside a paged app grid turns its page
                        // instead of changing the screen.
                        if dx.abs() >= 24.0 && dx.abs() > dy.abs() * 1.1 {
                            if let Some((page, pages)) = self.paged_grid_at(sx, sy) {
                                let next = if dx < 0.0 { (page + 1) % pages } else { (page + pages - 1) % pages };
                                return self.execute_command(&format!("set_grid_page:{next}"));
                            }
                        }
                        if let Some(sw) = self.manifest.swipe.clone() {
                        let thresh = sw.threshold_px.max(24.0);
                        let sw_style = self.manifest.animation.swipe_transition.as_str();
                        let use_slide = sw_style == "slide" || sw_style == "slide_fade";
                        let use_fade = sw_style == "fade" || sw_style == "slide_fade";
                        let slide_dist = self.manifest.animation.swipe_distance_px.max(0.0);
                        // Vertical swipe (Up / Down)
                        if dy.abs() >= thresh && dy.abs() > dx.abs() * 1.1 {
                            let target_opt = if dy < 0.0 { sw.up } else { sw.down };
                            if let Some(target_cmd) = target_opt {
                                if use_slide {
                                    let vy = (slide_dist * 0.65).max(32.0);
                                    self.state_slide = if dy < 0.0 { (0.0, vy) } else { (0.0, -vy) };
                                }
                                if self.manifest.states.contains_key(&target_cmd) {
                                    let res = self.execute_command(&format!("set_state:{target_cmd}"));
                                    self.use_swipe_transition();
                                    if !use_fade {
                                        self.state_fade = 1.0;
                                    }
                                    return res;
                                }
                                return self.execute_command(&target_cmd);
                            }
                        }
                        // Horizontal swipe (Left / Right)
                        if dx.abs() >= thresh && dx.abs() > dy.abs() * 1.1 {
                            let explicit = if dx < 0.0 { sw.left } else { sw.right };
                            if let Some(target_cmd) = explicit {
                                if use_slide {
                                    self.state_slide = if dx < 0.0 { (slide_dist, 0.0) } else { (-slide_dist, 0.0) };
                                }
                                if self.manifest.states.contains_key(&target_cmd) {
                                    let res = self.execute_command(&format!("set_state:{target_cmd}"));
                                    self.use_swipe_transition();
                                    if !use_fade {
                                        self.state_fade = 1.0;
                                    }
                                    return res;
                                }
                                return self.execute_command(&target_cmd);
                            }
                            if sw.order.len() > 1 {
                                let cur_idx = sw
                                    .order
                                    .iter()
                                    .position(|s| s == &self.active_state)
                                    .unwrap_or(0);
                                let next_idx = if dx < 0.0 {
                                    if cur_idx + 1 < sw.order.len() {
                                        Some(cur_idx + 1)
                                    } else if sw.wrap {
                                        Some(0)
                                    } else {
                                        None
                                    }
                                } else if cur_idx > 0 {
                                    Some(cur_idx - 1)
                                } else if sw.wrap {
                                    Some(sw.order.len() - 1)
                                } else {
                                    None
                                };
                                if let Some(ni) = next_idx {
                                    let target_state = sw.order[ni].clone();
                                    if self.manifest.states.contains_key(&target_state)
                                        && self.active_state != target_state
                                    {
                                        self.active_state = target_state;
                                        self.use_swipe_transition();
                                        self.state_fade = if use_fade { 0.0 } else { 1.0 };
                                        self.state_slide = if use_slide {
                                            if dx < 0.0 { (slide_dist, 0.0) } else { (-slide_dist, 0.0) }
                                        } else {
                                            (0.0, 0.0)
                                        };
                                        self.list_scroll = 0;
                                        self.hovered_commands = [None, None];
                                        self.dirty = true;
                                        return Some(SkinUiCommand::StateChanged(
                                            self.active_state.clone(),
                                        ));
                                    }
                                }
                            }
                            return None;
                        }
                    }
                    }
                    if let Some(cmd_str) = deferred_cmd {
                        return self.execute_command(&cmd_str);
                    }
                }
                None
            }
            VrPointerEvent::Scroll { x, y, dy } => {
                if let Some(sr) = self
                    .surface_rects
                    .iter()
                    .rev()
                    .find(|r| x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h)
                {
                    let u = ((x - sr.x) / sr.w.max(1.0)).clamp(0.0, 1.0);
                    let v = ((y - sr.y) / sr.h.max(1.0)).clamp(0.0, 1.0);
                    return Some(SkinUiCommand::WidgetEvent {
                        widget_id: sr.widget_id.clone(),
                        event: "surface_scroll".to_string(),
                        target: sr.target.clone(),
                        value: Some(serde_json::json!({ "u": u, "v": v, "dy": dy })),
                    });
                }
                if dy < -0.15 {
                    self.list_scroll = self.list_scroll.saturating_add(1);
                    self.dirty = true;
                } else if dy > 0.15 && self.list_scroll > 0 {
                    self.list_scroll -= 1;
                    self.dirty = true;
                }
                None
            }
        }
    }

    fn execute_command(&mut self, cmd: &str) -> Option<SkinUiCommand> {
        if cmd == "cycle_theme" {
            let idx = self
                .theme_order
                .iter()
                .position(|t| t == &self.active_theme)
                .unwrap_or(0);
            self.active_theme = self.theme_order[(idx + 1) % self.theme_order.len()].clone();
            self.dirty = true;
            return Some(SkinUiCommand::ThemeChanged(self.active_theme.clone()));
        }

        if cmd == "list_scroll:up" {
            self.list_scroll = self.list_scroll.saturating_sub(3);
            self.dirty = true;
            return None;
        }
        if cmd == "list_scroll:down" {
            self.list_scroll = self.list_scroll.saturating_add(3);
            self.dirty = true;
            return None;
        }

        // Support optional `;set_state:<name>` suffix (e.g. dropdown item click that also closes picker).
        let (cmd, post_state) = match cmd.split_once(";set_state:") {
            Some((main_cmd, st)) => (main_cmd, Some(st)),
            None => (cmd, None),
        };
        if let Some(target_state) = post_state {
            if self.manifest.states.contains_key(target_state) && self.active_state != target_state {
                self.begin_state_transition(target_state);
                self.list_scroll = 0;
                self.hovered_commands = [None, None];
                self.dirty = true;
            }
        }

        if let Some(target_state) = cmd.strip_prefix("set_state:") {
            if self.manifest.states.contains_key(target_state) && self.active_state != target_state {
                self.begin_state_transition(target_state);
                self.hovered_commands = [None, None];
                self.dirty = true;
                return Some(SkinUiCommand::StateChanged(self.active_state.clone()));
            }
            return None;
        }

        if let Some(action_id) = cmd.strip_prefix("action:") {
            self.dirty = true;
            return Some(SkinUiCommand::TriggerAction(action_id.to_string()));
        }

        if let Some(rest) = cmd.strip_prefix("widget:") {
            let mut parts = rest.splitn(3, ':');
            if let (Some(widget_id), Some(target)) = (parts.next(), parts.next()) {
                let event = parts.next().unwrap_or("click");
                return Some(SkinUiCommand::WidgetEvent {
                    widget_id: widget_id.to_string(),
                    event: event.to_string(),
                    target: target.to_string(),
                    value: None,
                });
            }
        }

        if let Some(win_id) = cmd.strip_prefix("open_window:") {
            return Some(SkinUiCommand::OpenWindow(win_id.to_string()));
        }
        if let Some(win_id) = cmd.strip_prefix("close_window:") {
            return Some(SkinUiCommand::CloseWindow(win_id.to_string()));
        }
        if let Some(win_id) = cmd.strip_prefix("window_curve:") {
            return Some(SkinUiCommand::WindowCurve(win_id.to_string()));
        }
        if let Some(win_id) = cmd.strip_prefix("window_lock:") {
            return Some(SkinUiCommand::WindowLock(win_id.to_string()));
        }
        if let Some(win_id) = cmd.strip_prefix("toggle_window:") {
            return Some(SkinUiCommand::ToggleWindow(win_id.to_string()));
        }
        if let Some(rest) = cmd.strip_prefix("text_input:") {
            return text_input_command(rest);
        }
        if let Some(widget_id) = cmd.strip_prefix("toggle_widget_float:") {
            return Some(SkinUiCommand::ToggleWidgetFloat(widget_id.to_string()));
        }
        if let Some(widget_id) = cmd.strip_prefix("open_widget_float_new:") {
            return Some(SkinUiCommand::OpenWidgetFloatNew(widget_id.to_string()));
        }

        if cmd == "close_modal" {
            if self.active_modal.take().is_some() {
                self.modal_fade = 0.0;
                self.hovered_commands = [None, None];
                self.dirty = true;
            }
            return None;
        }
        if let Some(modal_id) = cmd.strip_prefix("open_modal:") {
            if self.manifest.modals.contains_key(modal_id) {
                self.active_modal = Some(modal_id.to_string());
                self.modal_fade = 0.0;
                self.hovered_commands = [None, None];
                self.dirty = true;
            }
            return None;
        }
        if let Some(modal_id) = cmd.strip_prefix("toggle_modal:") {
            if self.active_modal.as_deref() == Some(modal_id) {
                self.active_modal = None;
                self.modal_fade = 0.0;
            } else if self.manifest.modals.contains_key(modal_id) {
                self.active_modal = Some(modal_id.to_string());
                self.modal_fade = 0.0;
            }
            self.hovered_commands = [None, None];
            self.dirty = true;
            return None;
        }

        if cmd == "node_dropdown_close" {
            self.node_dropdown = None;
            self.dirty = true;
            return None;
        }
        if let Some(idx_s) = cmd.strip_prefix("node_dropdown_open:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(entry) = self.node_dropdown_candidates.get(idx).cloned() {
                    self.node_dropdown = Some(entry);
                    self.dirty = true;
                }
            }
            return None;
        }
        if let Some(idx_s) = cmd.strip_prefix("node_dropdown_pick:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some((_, _, _, _, _, opts, on_select)) = self.node_dropdown.take() {
                    self.dirty = true;
                    if let Some(opt) = opts.get(idx) {
                        let resolved = on_select
                            .replace("{value}", opt)
                            .replace("{index}", &idx.to_string());
                        return self.execute_command(&resolved);
                    }
                }
            }
            return None;
        }
        if let Some(cat) = cmd.strip_prefix("set_settings_cat:") {
            // GENERAL was split into DISPLAY and ALERTS in 0.1.10; older themes may still name it.
            let cat = if cat == "GENERAL" { "DISPLAY" } else { cat };
            self.active_settings_category = cat.to_string();
            self.settings_dropdown = None;
            self.settings_app = None;
            self.settings_confirm = None;
            self.list_scroll = 0;
            self.dirty = true;
            return None;
        }
        if let Some(app_id) = cmd.strip_prefix("settings_app_open:") {
            self.settings_app = Some(app_id.to_string());
            self.settings_dropdown = None;
            self.list_scroll = 0;
            self.dirty = true;
            return None;
        }
        if cmd == "settings_app_close" {
            self.settings_app = None;
            self.settings_dropdown = None;
            self.list_scroll = 0;
            self.dirty = true;
            return None;
        }
        if let Some(target) = cmd.strip_prefix("settings_confirm_ask:") {
            self.settings_confirm = Some(target.to_string());
            self.dirty = true;
            return None;
        }
        if cmd == "settings_confirm_cancel" {
            self.settings_confirm = None;
            self.dirty = true;
            return None;
        }
        if let Some(idx_s) = cmd.strip_prefix("settings_dropdown_open:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some(entry) = self.settings_dropdown_candidates.get(idx).cloned() {
                    self.settings_dropdown = Some(entry);
                    self.list_scroll = 0;
                    self.dirty = true;
                }
            }
            return None;
        }
        if cmd == "settings_dropdown_close" {
            self.settings_dropdown = None;
            self.list_scroll = 0;
            self.dirty = true;
            return None;
        }
        if let Some(idx_s) = cmd.strip_prefix("settings_dropdown_pick:") {
            if let Ok(idx) = idx_s.parse::<usize>() {
                if let Some((_, _, opts, prefix)) = self.settings_dropdown.take() {
                    self.list_scroll = 0;
                    self.dirty = true;
                    if let Some(opt) = opts.get(idx) {
                        let full_cmd = format!("{prefix}{opt}");
                        if let Some(sys) = full_cmd.strip_prefix("sys:") {
                            return Some(SkinUiCommand::SystemCommand(sys.to_string()));
                        }
                    }
                }
            }
            return None;
        }
        if cmd == "toggle_board_edit" {
            self.board_edit_mode = !self.board_edit_mode;
            self.board_dragging = None;
            self.board_pick_cell = None;
            self.dirty = true;
            return None;
        }
        if cmd == "board_pick_cancel" {
            self.board_pick_cell = None;
            self.dirty = true;
            return None;
        }
        if let Some(rest) = cmd.strip_prefix("board_pick:") {
            if let Some((c_s, r_s)) = rest.split_once(':') {
                if let (Ok(c), Ok(r)) = (c_s.parse::<usize>(), r_s.parse::<usize>()) {
                    self.board_pick_cell = Some((c, r));
                    self.dirty = true;
                }
            }
            return None;
        }
        if let Some(rest) = cmd.strip_prefix("board_choose:") {
            self.board_pick_cell = None;
            self.dirty = true;
            return Some(SkinUiCommand::SystemCommand(format!("board_place:{rest}")));
        }
        if let Some(page_str) = cmd.strip_prefix("set_grid_page:") {
            if let Ok(p) = page_str.parse::<usize>() {
                self.grid_page = p;
                self.dirty = true;
            }
            return None;
        }

        if let Some(sys_cmd) = cmd.strip_prefix("sys:") {
            self.dirty = true;
            return Some(SkinUiCommand::SystemCommand(sys_cmd.to_string()));
        }

        None
    }

    pub fn needs_render(&mut self, store: &WidgetStateStore) -> bool {
        if self.dirty
            || store.version_for_namespaces(&self.watched_namespaces) != self.last_store_version
        {
            return true;
        }
        if !self.surface_names.is_empty()
            && self.last_surface_render.elapsed() >= std::time::Duration::from_millis(33)
            && self.surfaces.has_updates(&self.surface_names)
        {
            self.last_surface_render = std::time::Instant::now();
            return true;
        }
        false
    }

    /// Compute Flexbox layout via `taffy` and emit lightweight GPU drawing commands (`UiDrawCmd`)
    /// without touching the CPU pixmap (0-byte CPU rasterization).
    pub fn render_gpu_commands(
        &mut self,
        store: &WidgetStateStore,
    ) -> (u32, u32, &[UiDrawCmd], u32) {
        self.gpu_mode = true;
        self.draw_cmds.clear();
        let (w, h, _, out_h) = self.render(store);
        self.gpu_mode = false;
        (w, h, &self.draw_cmds, out_h)
    }

    /// Compute Flexbox layout via `taffy`, render into premultiplied RGBA8, and return
    /// `(canvas_width, canvas_height, pixels, animated_content_height)`.
    pub fn render(&mut self, store: &WidgetStateStore) -> (u32, u32, &[u8], u32) {
        self.dirty = false;
        self.last_store_version = store.version_for_namespaces(&self.watched_namespaces);
        self.hit_rects.clear();
        self.paged_grids.clear();
        self.surface_rects.clear();
        self.surface_names.clear();
        self.slider_rects.clear();
        self.node_dropdown_candidates.clear();

        // Dynamically resize canvas & surface height to match live external surface resolution 1:1
        // (capped at 1920x1080 so 90Hz pointer tracking stays completely lag-free).
        if let Some(shm) = find_first_surface_shm(&self.manifest.root) {
            if let Some((fw, fh)) = self.surfaces.peek_dimensions(&shm) {
                let target_w = (fw + 56).clamp(640, 1976);
                let target_h = (fh + 180).clamp(480, 1260);
                if self.pixmap.width() != target_w || self.pixmap.height() != target_h {
                    if let Some(new_pm) = Pixmap::new(target_w, target_h) {
                        self.pixmap = new_pm;
                        self.manifest.canvas.width = target_w;
                        self.manifest.canvas.height = target_h;
                        set_surface_height(&mut self.manifest.root, &shm, (fh + 8) as f32);
                        self.animated_height = target_h as f32;
                    }
                }
            }
        }

        if !self.gpu_mode {
            self.pixmap.fill(Color::TRANSPARENT);
        }

        let canvas_w = self.pixmap.width() as f32;
        let canvas_h = self.pixmap.height() as f32;
        let palette = self.resolve_palette();
        let root_node = self.manifest.root.clone();

        // 1. Build taffy Flexbox tree.
        let mut taffy: TaffyTree<()> = TaffyTree::new();
        let mut plan: Vec<BuiltNode> = Vec::new();
        let root_idx = self.build_taffy_node(&mut taffy, &mut plan, &root_node, store, false);

        if let Some(root_taffy_id) = root_idx {
            if let Ok(mut root_style) = taffy.style(root_taffy_id).cloned() {
                root_style.size.width = length(canvas_w);
                let _ = taffy.set_style(root_taffy_id, root_style);
            }
            let _ = taffy.compute_layout(
                root_taffy_id,
                Size {
                    width: AvailableSpace::Definite(canvas_w),
                    height: AvailableSpace::MaxContent,
                },
            );

            // 2. Render resolved Flexbox tree recursively.
            // The screen's own opacity is applied once, where the `state_switch` node is drawn.
            let state_opacity = 1.0;
            let mut max_bottom: f32 = 48.0;
            self.render_built_node(
                &taffy,
                &plan,
                0,
                0.0,
                0.0,
                1.0,
                state_opacity,
                &palette,
                store,
                &mut max_bottom,
            );

            let desired_h = (max_bottom + 10.0).clamp(48.0, canvas_h);
            self.target_height = desired_h;
            if self.animated_height <= 1.0 || self.manifest.animation.transition_ms == 0 {
                self.animated_height = desired_h;
            }

            // 3. Render in-panel floating modal overlay on top if active.
            if let Some(modal_id) = self.active_modal.clone() {
                if let Some(modal_node) = self.manifest.modals.get(&modal_id).cloned() {
                    let modal_op = ease_out_cubic(self.modal_fade);
                    let visible_h = self.animated_height.max(desired_h).min(canvas_h);

                    // Dimmed backdrop covering the active panel; clicking outside closes the modal.
                    self.draw_rounded_card(
                        0.0,
                        0.0,
                        canvas_w,
                        visible_h,
                        self.manifest.style.corner_radius,
                        scale_alpha([6, 10, 18, 128], modal_op),
                        [0, 0, 0, 0],
                        0.0,
                    );
                    self.hit_rects.clear();
        self.paged_grids.clear();
                    self.hit_rects.push(HitRect {
                        x: 0.0,
                        y: 0.0,
                        w: canvas_w,
                        h: visible_h,
                        command: "close_modal".to_string(),
                    });

                    let mut m_taffy: TaffyTree<()> = TaffyTree::new();
                    let mut m_plan: Vec<BuiltNode> = Vec::new();
                    if let Some(m_root) =
                        self.build_taffy_node(&mut m_taffy, &mut m_plan, &modal_node, store, false)
                    {
                        let _ = m_taffy.compute_layout(
                            m_root,
                            Size {
                                width: AvailableSpace::MaxContent,
                                height: AvailableSpace::MaxContent,
                            },
                        );
                        if let Ok(ml) = m_taffy.layout(m_root) {
                            let mx = ((canvas_w - ml.size.width) * 0.5).max(16.0);
                            let my = ((visible_h - ml.size.height) * 0.5).max(12.0);
                            let mut m_bottom = visible_h;
                            let anim = &self.manifest.animation;
                            let m_frame = self.drawable_frame(
                                transition::enter_frame(
                                    &anim.modal_open,
                                    anim.easing.as_deref(),
                                    self.modal_fade,
                                    true,
                                    36.0,
                                ),
                                self.modal_fade,
                            );
                            let pushed = self.push_transition_fx(
                                &m_frame,
                                mx,
                                my,
                                ml.size.width,
                                ml.size.height,
                            );
                            self.render_built_node(
                                &m_taffy,
                                &m_plan,
                                0,
                                mx + m_frame.dx,
                                my + m_frame.dy,
                                m_frame.opacity,
                                1.0,
                                &palette,
                                store,
                                &mut m_bottom,
                            );
                            self.pop_transition_fx(pushed);
                        }
                    }
                }
            }
        }

        // Draw active standalone `Dropdown` menu popup on top of the canvas.
        if let Some((dd_x, dd_y, dd_w, dd_label, dd_current, dd_options, _on_select)) =
            self.node_dropdown.clone()
        {
            let vis_h = self.animated_height.max(240.0).min(canvas_h);
            // Clicking outside closes the dropdown.
            self.hit_rects.clear();
        self.paged_grids.clear();
            self.hit_rects.push(HitRect {
                x: 0.0,
                y: 0.0,
                w: canvas_w,
                h: vis_h,
                command: "node_dropdown_close".to_string(),
            });
            let opt_h = 38.0;
            let opt_gap = 4.0;
            let max_vis = dd_options.len().min(6);
            let menu_w = dd_w.max(200.0).min(canvas_w - 24.0);
            let menu_h = 36.0 + (max_vis as f32) * (opt_h + opt_gap) + 12.0;
            let mx = dd_x.clamp(12.0, (canvas_w - menu_w - 12.0).max(12.0));
            let my = if dd_y + menu_h + 12.0 <= vis_h {
                dd_y + 4.0
            } else {
                (vis_h - menu_h - 12.0).max(12.0)
            };
            self.draw_rounded_card(
                mx,
                my,
                menu_w,
                menu_h,
                14.0,
                with_alpha(palette.bg, 246),
                palette.accent,
                1.5,
            );
            self.draw_text(
                false,
                &truncate_str(&dd_label, 22),
                mx + 14.0,
                my + 10.0,
                13.5,
                palette.muted,
            );
            for (oi, opt) in dd_options.iter().take(max_vis).enumerate() {
                let oy = my + 34.0 + (oi as f32) * (opt_h + opt_gap);
                let pick_cmd = format!("node_dropdown_pick:{oi}");
                let ht = self.hover_progress.get(&pick_cmd).copied().unwrap_or(0.0);
                let is_sel = opt.eq_ignore_ascii_case(&dd_current);
                let fill = if is_sel {
                    with_alpha(palette.accent, 80)
                } else {
                    lerp_rgba(palette.surface, palette.button_hover_bg, ht)
                };
                self.draw_rounded_card(
                    mx + 8.0,
                    oy,
                    menu_w - 16.0,
                    opt_h,
                    10.0,
                    fill,
                    if is_sel { palette.accent } else { lerp_rgba(palette.border, palette.accent, ht) },
                    if is_sel { 1.4 } else { 1.0 + 0.3 * ht },
                );
                let prefix = if is_sel { "✓ " } else { "  " };
                self.draw_text(
                    false,
                    &truncate_str(&format!("{prefix}{opt}"), 26),
                    mx + 18.0,
                    oy + 10.0,
                    14.0,
                    palette.text,
                );
                self.hit_rects.push(HitRect {
                    x: mx + 8.0,
                    y: oy,
                    w: menu_w - 16.0,
                    h: opt_h,
                    command: pick_cmd,
                });
            }
        }

        // Draw live 5-direction Flick Popover HUD while holding/dragging a `flick:` key.
        if let Some((cmd_str, sx, sy, cx, cy)) = self.pending_flick.clone() {
            let target = cmd_str
                .strip_prefix("flick:")
                .and_then(|r| r.split_once(':'))
                .map(|(_, t)| t)
                .unwrap_or("");
            if let Some(labels) = flick_labels_for_target(target) {
                let active_dir = flick_direction(cx - sx, cy - sy);
                let cell_w = 54.0;
                let cell_h = 44.0;
                let gap = 6.0;
                let step_x = cell_w + gap;
                let step_y = cell_h + gap;
                let vis_h = self.animated_height.max(step_y * 2.0 + cell_h + 16.0);
                let center_x = sx.clamp(step_x + cell_w * 0.5 + 8.0, (canvas_w - step_x - cell_w * 0.5 - 8.0).max(step_x + cell_w * 0.5 + 8.0));
                let center_y = sy.clamp(step_y + cell_h * 0.5 + 8.0, vis_h - step_y - cell_h * 0.5 - 8.0);
                let offsets: [(&str, f32, f32, usize); 5] = [
                    ("center", 0.0, 0.0, 0),
                    ("left", -step_x, 0.0, 1),
                    ("up", 0.0, -step_y, 2),
                    ("right", step_x, 0.0, 3),
                    ("down", 0.0, step_y, 4),
                ];
                for (dir_name, ox, oy, li) in offsets {
                    let is_sel = active_dir == dir_name;
                    let bx = center_x + ox - cell_w * 0.5;
                    let by = center_y + oy - cell_h * 0.5;
                    let fill = if is_sel {
                        with_alpha(palette.accent, 240)
                    } else {
                        with_alpha(palette.bg, 232)
                    };
                    let brd = if is_sel { palette.text } else { palette.accent };
                    self.draw_rounded_card(
                        bx,
                        by,
                        cell_w,
                        cell_h,
                        12.0,
                        fill,
                        brd,
                        if is_sel { 2.2 } else { 1.1 },
                    );
                    let ch_str = labels[li];
                    let sz = if is_sel { 22.0 } else { 17.0 };
                    let tw = measure_text_width(&self.font_ui, ch_str, sz);
                    self.draw_text(
                        false,
                        ch_str,
                        bx + (cell_w - tw) * 0.5,
                        by + (cell_h - sz) * 0.44,
                        sz,
                        if is_sel { palette.text } else { palette.muted },
                    );
                }
            }
        }

        let out_h = (self.animated_height.round() as u32).clamp(48, self.pixmap.height());
        (self.pixmap.width(), self.pixmap.height(), self.pixmap.data(), out_h)
    }

    fn build_taffy_node(
        &self,
        taffy: &mut TaffyTree<()>,
        plan: &mut Vec<BuiltNode>,
        node: &SkinNode,
        store: &WidgetStateStore,
        in_state_switch: bool,
    ) -> Option<NodeId> {
        if let Some(cond) = node_visible_if(node) {
            if !eval_visible_if(cond, store) {
                return None;
            }
        }
        let my_idx = plan.len();
        plan.push(BuiltNode {
            measured_text: None,
            taffy_id: NodeId::from(0u64),
            node: node.clone(),
            children_indices: Vec::new(),
            in_state_switch,
        });

        let mut child_taffy_ids = Vec::new();
        let mut child_plan_indices = Vec::new();

        match node {
            SkinNode::Row { children, .. } | SkinNode::Col { children, .. } => {
                for ch in children {
                    let c_idx = plan.len();
                    if let Some(cid) = self.build_taffy_node(taffy, plan, ch, store, in_state_switch) {
                        child_taffy_ids.push(cid);
                        child_plan_indices.push(c_idx);
                    }
                }
            }
            SkinNode::StateSwitch { .. } => {
                // While the old screen is still leaving, it is the one laid out and drawn.
                let shown_state = self
                    .outgoing
                    .as_ref()
                    .map(|(name, _)| name.as_str())
                    .unwrap_or(self.active_state.as_str());
                if let Some(sub) = self.manifest.states.get(shown_state).cloned() {
                    let c_idx = plan.len();
                    if let Some(cid) = self.build_taffy_node(taffy, plan, &sub, store, true) {
                        child_taffy_ids.push(cid);
                        child_plan_indices.push(c_idx);
                    }
                }
            }
            SkinNode::WidgetEmbed {
                widget_id, variant, card, solid, ..
            } => {
                let embed_node = match (widget_id.as_deref(), variant.as_deref()) {
                    (Some(wid), Some(var)) => self
                        .widget_embeds
                        .get(&(wid.to_string(), var.to_string()))
                        .cloned(),
                    (Some(wid), None) => self
                        .widget_embeds
                        .get(&(wid.to_string(), "default".to_string()))
                        .cloned()
                        .or_else(|| {
                            let mut matching: Vec<&(String, String)> = self
                                .widget_embeds
                                .keys()
                                .filter(|(w, _)| w == wid)
                                .collect();
                            matching.sort();
                            matching
                                .first()
                                .and_then(|k| self.widget_embeds.get(*k))
                                .cloned()
                        }),
                    (None, Some(var)) => {
                        let mut matching: Vec<&(String, String)> = self
                            .widget_embeds
                            .keys()
                            .filter(|(_, v)| v == var)
                            .collect();
                        matching.sort();
                        matching
                            .first()
                            .and_then(|k| self.widget_embeds.get(*k))
                            .cloned()
                    }
                    (None, None) => {
                        let mut keys: Vec<&(String, String)> = self.widget_embeds.keys().collect();
                        keys.sort();
                        keys.first().and_then(|k| self.widget_embeds.get(*k)).cloned()
                    }
                };
                if let Some(mut sub) = embed_node {
                    // The populated embed owns its outer card. Override only that root.
                    if let SkinNode::Row { card: fill, solid: fixed, .. }
                        | SkinNode::Col { card: fill, solid: fixed, .. } = &mut sub {
                        if !card { *fill = None; }
                        if let Some(solid) = solid { *fixed = *solid; }
                    }
                    let c_idx = plan.len();
                    if let Some(cid) =
                        self.build_taffy_node(taffy, plan, &sub, store, in_state_switch)
                    {
                        child_taffy_ids.push(cid);
                        child_plan_indices.push(c_idx);
                    }
                }
            }
            _ => {}
        }

        let (style, text) = self.node_to_taffy_style(node, store);
        plan[my_idx].measured_text = text;
        let taffy_id = taffy.new_with_children(style, &child_taffy_ids).ok()?;
        plan[my_idx].taffy_id = taffy_id;
        plan[my_idx].children_indices = child_plan_indices;
        Some(taffy_id)
    }

    fn node_to_taffy_style(&self, node: &SkinNode, store: &WidgetStateStore) -> (Style, Option<MeasuredText>) {
        let mut s = Style::default();
        let mut measured = None;
        match node {
            SkinNode::Row {
                box_props,
                gap,
                padding,
                align,
                justify,
                ..
            } => {
                s.display = Display::Flex;
                s.flex_direction = FlexDirection::Row;
                s.gap = Size {
                    width: length(*gap),
                    height: length(*gap),
                };
                s.padding = Rect::length(*padding);
                apply_box_props(&mut s, box_props);
                apply_align_justify(&mut s, align.as_deref(), justify.as_deref());
            }
            SkinNode::Col {
                box_props,
                gap,
                padding,
                align,
                justify,
                ..
            } => {
                s.display = Display::Flex;
                s.flex_direction = FlexDirection::Column;
                s.gap = Size {
                    width: length(*gap),
                    height: length(*gap),
                };
                s.padding = Rect::length(*padding);
                apply_box_props(&mut s, box_props);
                apply_align_justify(&mut s, align.as_deref(), justify.as_deref());
            }
            SkinNode::StateSwitch { box_props } => {
                s.display = Display::Flex;
                s.flex_direction = FlexDirection::Column;
                apply_box_props(&mut s, box_props);
            }
            SkinNode::Spacer { flex } => {
                s.flex_grow = *flex;
            }
            SkinNode::Text {
                box_props,
                text,
                size,
                font,
                letter_spacing,
                weight,
                italic,
                case,
                ..
            } => {
                let expanded = apply_case(store.render_template(text), case.as_deref());
                let style = TextStyle { spacing: *letter_spacing, weight: *weight, italic: *italic };
                let (width, layout) = self.measure_theme_text(font.as_deref(), &expanded, *size, style);
                measured = Some(MeasuredText { expanded, width, layout });
                let tw = width.ceil() + 2.0;
                let th = (*size * 1.25).ceil();
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or_else(|| length(tw)),
                    height: box_props.h.map(length).unwrap_or_else(|| length(th)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Bar { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(8.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Button { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(56.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Icon {
                box_props, size, ..
            } => {
                s.size = Size {
                    width: length(box_props.w.unwrap_or(*size)),
                    height: length(box_props.h.unwrap_or(*size)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Line { box_props, dir, thickness, .. } => {
                let across = (*thickness).max(1.0) + 2.0;
                let vertical = dir.as_deref() == Some("v");
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(if vertical { length(across) } else { Dimension::Auto }),
                    height: box_props.h.map(length).unwrap_or(if vertical { Dimension::Auto } else { length(across) }),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Arc { box_props, .. } => {
                s.size = Size {
                    width: length(box_props.w.unwrap_or(64.0)),
                    height: length(box_props.h.unwrap_or(64.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Image { box_props, .. } => {
                s.size = Size {
                    width: length(box_props.w.unwrap_or(64.0)),
                    height: length(box_props.h.unwrap_or(64.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Ring { box_props, .. } => {
                s.size = Size {
                    width: length(box_props.w.unwrap_or(96.0)),
                    height: length(box_props.h.unwrap_or(96.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::FavoritesBar { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(64.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::WidgetEmbed { box_props, .. } => {
                s.display = Display::Flex;
                s.flex_direction = FlexDirection::Column;
                apply_box_props(&mut s, box_props);
            }
            SkinNode::HomeBoard { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(320.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::List { box_props, .. }
            | SkinNode::WidgetGrid { box_props, .. }
            | SkinNode::WidgetToggleList { box_props, .. }
            | SkinNode::SettingsPanel { box_props, .. }
            | SkinNode::Surface { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(130.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Badge {
                box_props,
                text,
                dot,
                ..
            } => {
                let expanded = store.render_template(text);
                let tw = measure_text_width(&self.font_ui, &expanded, 12.0).ceil();
                let extra = if *dot { 32.0 } else { 20.0 };
                s.size = Size {
                    width: length(box_props.w.unwrap_or((tw + extra).max(44.0))),
                    height: length(box_props.h.unwrap_or(26.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Divider {
                box_props,
                orientation,
                label,
                ..
            } => {
                let is_vert = orientation.as_deref() == Some("vertical");
                s.size = if is_vert {
                    Size {
                        width: length(box_props.w.unwrap_or(10.0)),
                        height: box_props.h.map(length).unwrap_or(Dimension::Auto),
                    }
                } else {
                    Size {
                        width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                        height: length(box_props.h.unwrap_or(if label.is_some() { 20.0 } else { 8.0 })),
                    }
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Switch { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(38.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Tabs { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(40.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Slider { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(38.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
            SkinNode::Dropdown { box_props, .. } => {
                s.size = Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(38.0)),
                };
                if let Some(fl) = box_props.flex {
                    s.flex_grow = fl;
                    s.flex_basis = length(0.0_f32);
                }
            }
        }
        apply_free_position(&mut s, node);
        (s, measured)
    }

    #[allow(clippy::too_many_arguments)]
    fn render_built_node(
        &mut self,
        taffy: &TaffyTree<()>,
        plan: &[BuiltNode],
        idx: usize,
        parent_x: f32,
        parent_y: f32,
        parent_opacity: f32,
        state_opacity: f32,
        palette: &Palette,
        store: &WidgetStateStore,
        max_bottom: &mut f32,
    ) {
        let item = &plan[idx];
        let Ok(layout) = taffy.layout(item.taffy_id) else {
            return;
        };

        let x = parent_x + layout.location.x;
        let y = parent_y + layout.location.y;
        let w = layout.size.width;
        let h = layout.size.height;
        let opacity = if item.in_state_switch {
            parent_opacity * state_opacity
        } else {
            parent_opacity
        };
        let default_radius = self.manifest.style.corner_radius;

        if w > 0.0 && h > 0.0 {
            *max_bottom = max_bottom.max(y + h);
        }

        let additive = self.gpu_mode && match &item.node {
            SkinNode::Row { box_props, card: Some(_), .. } | SkinNode::Col { box_props, card: Some(_), .. }
            | SkinNode::Text { box_props, .. } | SkinNode::Image { box_props, .. }
            | SkinNode::Line { box_props, .. } | SkinNode::Arc { box_props, .. } => box_props.blend.as_deref() == Some("add"),
            _ => false,
        };
        if additive { self.draw_cmds.push(UiDrawCmd::SetAdditive(true)); }
        match &item.node {
            SkinNode::Row {
                card,
                border,
                radius,
                chamfer,
                shadow,
                solid,
                ..
            }
            | SkinNode::Col {
                card,
                border,
                radius,
                chamfer,
                shadow,
                solid,
                ..
            } => {
                if let Some(card_token) = card {
                    let r = radius.unwrap_or(default_radius);
                    // The card is background: the user's setting thins it, not what sits on it.
                    let card_opacity = if *solid { opacity } else { opacity * self.backdrop_opacity };
                    let fill = scale_alpha(resolve_color(card_token, palette), card_opacity);
                    let border_c = scale_alpha(
                        resolve_color(border.as_deref().unwrap_or("border"), palette),
                        card_opacity,
                    );
                    if let Some(cut) = chamfer {
                        if self.gpu_mode && *cut > 0.5 {
                            self.draw_cmds.push(UiDrawCmd::ChamferCard {
                                x,
                                y,
                                w,
                                h,
                                cut: *cut,
                                fill_rgba: fill,
                                stroke_rgba: border_c,
                                stroke_width: 1.4,
                            });
                        } else {
                            self.draw_rounded_card(x, y, w, h, r, fill, border_c, 1.2);
                        }
                    } else {
                        if *shadow {
                            self.draw_soft_shadow(x, y, w, h, r, card_opacity);
                        }
                        self.draw_rounded_card(x, y, w, h, r, fill, border_c, 1.2);
                    }
                }
                if additive { self.draw_cmds.push(UiDrawCmd::SetAdditive(false)); }
                // `"cascade"`: the children of the screen root rise in one after another.
                let cascade_t = match self.cascade {
                    Some((root, t)) if root == idx => {
                        self.cascade = None;
                        Some(t)
                    }
                    _ => None,
                };
                let cascade_dist = self.manifest.animation.swipe_distance_px.max(0.0);
                let count = item.children_indices.len();
                for (n, &c_idx) in item.children_indices.iter().enumerate() {
                    let (rise, item_op) = match cascade_t {
                        Some(t) => transition::cascade_item(t, n, count, cascade_dist),
                        None => (0.0, 1.0),
                    };
                    self.render_built_node(
                        taffy,
                        plan,
                        c_idx,
                        x,
                        y + rise,
                        opacity * item_op,
                        state_opacity,
                        palette,
                        store,
                        max_bottom,
                    );
                }
            }
            SkinNode::StateSwitch { .. } => {
                let (frame, cascade_t) = self.state_transition_frame();
                let (mut sx, mut sy) = self.state_slide;
                sx += frame.dx;
                sy += frame.dy;
                let pushed = self.push_transition_fx(&frame, x, y, w, h);
                // Subtle live rubber-band swipe feedback while dragging (controlled by theme `animation.swipe_rubber_band`).
                if self.manifest.animation.swipe_rubber_band {
                    if let Some((psx, psy, pcx, pcy, _, true, _)) = self.pending_swipe {
                        let dx = pcx - psx;
                        let dy = pcy - psy;
                        if dx.abs() >= dy.abs() {
                            sx += (dx * 0.28).clamp(-42.0, 42.0);
                        } else {
                            sy += (dy * 0.22).clamp(-28.0, 28.0);
                        }
                    }
                }
                for &c_idx in &item.children_indices {
                    let mut screen_op = opacity * frame.opacity;
                    if let Some(t) = cascade_t {
                        let is_container =
                            matches!(plan[c_idx].node, SkinNode::Row { .. } | SkinNode::Col { .. });
                        if is_container {
                            // The root's own card fades in quickly; its children follow in turn.
                            self.cascade = Some((c_idx, t));
                            screen_op *= transition::ease("out", t * 3.0);
                        } else {
                            screen_op *= transition::ease("out", t);
                        }
                    }
                    self.render_built_node(
                        taffy,
                        plan,
                        c_idx,
                        x + sx,
                        y + sy,
                        screen_op,
                        state_opacity,
                        palette,
                        store,
                        max_bottom,
                    );
                }
                self.cascade = None;
                self.pop_transition_fx(pushed);
            }
            SkinNode::Spacer { .. } => {}
            SkinNode::Text {
                size,
                font,
                letter_spacing,
                color,
                align,
                outline,
                outline_width,
                glow,
                glow_radius,
                shadow,
                shadow_offset,
                ..
            } => {
                let measured = item.measured_text.as_ref().expect("text node measured during layout");
                let expanded = &measured.expanded;
                let layout = &measured.layout;
                let width = measured.width;
                let c = scale_alpha(resolve_color(color.as_deref().unwrap_or("text"), palette), opacity);
                let draw_x = match align.as_deref() {
                    Some("center") => x + (w - width) * 0.5,
                    Some("right") => x + w - width,
                    _ => x,
                };
                let mono = font.as_deref() == Some("mono");
                if let Some(token) = glow {
                    let rgba = scale_alpha(resolve_color(token, palette), opacity);
                    if self.gpu_mode && rgba[3] > 0 {
                        // The light follows the letters when the font is shifted in its line.
                        let lit_y = y + font.as_deref().and_then(|n| self.theme_fonts.get(n)).map_or(0.0, |f| f.shift_y * *size);
                        let source = UiDrawCmd::Text { text: expanded.clone(), x: draw_x, y: lit_y, size: *size, mono, layout: layout.clone(), rgba };
                        self.push_glow(source, glow_radius.unwrap_or(size / 3.0), lit_y + size * 1.25, max_bottom);
                    }
                }
                let behind = text_fx_layers(
                    *size,
                    shadow.as_deref().map(|sh| (scale_alpha(resolve_color(sh, palette), opacity), *shadow_offset)),
                    outline.as_deref().map(|o| (scale_alpha(resolve_color(o, palette), opacity), *outline_width)),
                );
                for (dx, dy, rgba) in behind {
                    self.draw_theme_text(font.as_deref(), expanded, draw_x + dx, y + dy, *size, rgba, *letter_spacing, layout.clone());
                }
                self.draw_theme_text(font.as_deref(), expanded, draw_x, y, *size, c, *letter_spacing, layout.clone());
            }
            SkinNode::Bar {
                value_key, color, ..
            } => {
                let r = (h * 0.5).min(6.0);
                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    r,
                    scale_alpha([148, 163, 184, 52], opacity),
                    [0, 0, 0, 0],
                    0.0,
                );
                let frac = (store.get_f32(value_key).unwrap_or(0.0) / 100.0).clamp(0.0, 1.0);
                if frac > 0.01 {
                    let c = scale_alpha(resolve_color(color.as_deref().unwrap_or("accent"), palette), opacity);
                    self.draw_rounded_card(x, y, (w * frac).max(h), h, r, c, [0, 0, 0, 0], 0.0);
                }
            }
            SkinNode::Button {
                label,
                sublabel,
                badge,
                status_key,
                shape,
                borderless,
                active_state,
                font_size,
                font,
                text_color,
                text_align,
                on_click,
                ..
            } => {
                let hover_t = self.hover_progress.get(on_click).copied().unwrap_or(0.0);
                let status_val = status_key
                    .as_deref()
                    .and_then(|k| store.get_string(k))
                    .unwrap_or_default();
                let status_upper = status_val.to_ascii_uppercase();

                let is_error = status_upper.contains("ERROR")
                    || status_upper.contains("FAIL")
                    || status_upper.contains("TIMEOUT");
                let is_active = active_state.as_deref() == Some(self.active_state.as_str())
                    || status_upper == "ON"
                    || status_upper == "TRUE"
                    || status_upper.contains("ACTIVE")
                    || status_upper.contains("SENT")
                    || status_upper.contains("OK")
                    || status_upper.contains("OPEN");

                let (base_fill, base_border, status_color, stroke_w) = if is_error {
                    (with_alpha(palette.danger, 72), with_alpha(palette.danger, 200), palette.danger, 1.2)
                } else if is_active {
                    (with_alpha(palette.accent, 115), with_alpha(palette.accent, 210), palette.text, if *borderless { 0.0 } else { 1.2 })
                } else if *borderless {
                    let hf = lerp_rgba([0, 0, 0, 0], palette.button_hover_bg, hover_t);
                    let hb = lerp_rgba([0, 0, 0, 0], [255, 255, 255, 95], hover_t);
                    (hf, hb, palette.muted, if hover_t > 0.05 { 0.8 * hover_t } else { 0.0 })
                } else {
                    let hf = lerp_rgba(palette.button_bg, palette.button_hover_bg, hover_t);
                    let hb = lerp_rgba(palette.border, palette.accent, hover_t);
                    (hf, hb, palette.muted, 1.0 + 0.5 * hover_t)
                };

                let btn_radius = match shape.as_deref() {
                    Some("circle") | Some("pill") => w.min(h) * 0.5,
                    _ => self.manifest.style.button_radius.min(h * 0.5),
                };

                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    btn_radius,
                    scale_alpha(base_fill, opacity),
                    scale_alpha(base_border, opacity),
                    stroke_w,
                );

                let lbl_text = store.render_template(label);
                let show_status_sub = status_key.is_some() && h > 48.0;
                let plain = badge.is_none() && sublabel.is_none() && !show_status_sub;
                let is_centered = match text_align.as_deref() {
                    Some("center") => plain,
                    Some("left") => false,
                    _ => {
                        (matches!(shape.as_deref(), Some("circle") | Some("pill"))
                            || (status_key.is_some() && h <= 48.0))
                            && plain
                    }
                };
                let label_rgba = scale_alpha(
                    text_color.as_deref().map(|c| resolve_color(c, palette)).unwrap_or(palette.text),
                    opacity,
                );

                if is_centered {
                    let lbl_size = font_size.unwrap_or(if h <= 56.0 { 14.0 } else { 16.0 });
                    let (tw, layout) = self.measure_theme_text(font.as_deref(), &lbl_text, lbl_size, 0.0);
                    let tx = x + (w - tw) * 0.5;
                    let ty = y + (h - lbl_size) * 0.46;
                    self.draw_theme_text(font.as_deref(),
                        &lbl_text,
                        tx,
                        ty,
                        lbl_size,
                        label_rgba, 0.0, layout,
                    );
                } else {
                    let secondary_font = font.as_deref().or(Some("mono"));
                    let mut draw_label = |name: Option<&str>, label: &str, ty, size, rgba| {
                        let layout = self.shape_theme_text(name, label, size, 0.0);
                        self.draw_theme_text(name, label, x + 14.0, ty, size, rgba, 0.0, layout);
                    };
                    let mut ty = y + 10.0;
                    if let Some(b) = badge {
                        draw_label(secondary_font,
                            &store.render_template(b),
                            ty,
                            11.0,
                            scale_alpha(palette.accent, opacity),
                        );
                        ty += 16.0;
                    }
                    let lbl_size = font_size.unwrap_or(
                        if badge.is_none() && sublabel.is_none() && status_key.is_none() {
                            17.0
                        } else {
                            15.5
                        },
                    );
                    if badge.is_none() && sublabel.is_none() && status_key.is_none() {
                        ty = y + (h - lbl_size) * 0.45;
                    }
                    let label = truncate_str(&lbl_text, 16);
                    draw_label(font.as_deref(), &label, ty, lbl_size, label_rgba);
                    if let Some(sub) = sublabel {
                        let sub_text = store.render_template(sub);
                        draw_label(secondary_font,
                            &truncate_str(&sub_text, 18),
                            ty + 22.0,
                            11.0,
                            scale_alpha(status_color, opacity),
                        );
                    } else if !status_val.is_empty() {
                        draw_label(secondary_font,
                            &truncate_str(&status_val, 18),
                            ty + 22.0,
                            11.0,
                            scale_alpha(status_color, opacity),
                        );
                    }
                }

                self.hit_rects.push(HitRect {
                    x,
                    y,
                    w,
                    h,
                    command: on_click.clone(),
                });
            }
            SkinNode::List {
                items_key,
                title,
                empty_text,
                row_height,
                font_size,
                padding,
                on_item_click,
                after_click_state,
                ..
            } => {
                let row_step = row_height.unwrap_or(44.0).max(28.0);
                let row_card_h = (row_step - 6.0).max(22.0);
                let row_font = font_size.unwrap_or(14.0);
                let pad_x = padding.unwrap_or(10.0);
                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    default_radius,
                    scale_alpha(palette.surface, opacity),
                    scale_alpha(palette.border, opacity),
                    1.2,
                );
                let items = store
                    .get_value(items_key)
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                let max_rows = ((h - 38.0) / row_step).floor().max(1.0) as usize;
                let max_scroll = items.len().saturating_sub(max_rows);
                if self.list_scroll > max_scroll {
                    self.list_scroll = max_scroll;
                }
                let header_text = match title {
                    Some(t) => format!("{} ({})", store.render_template(t), items.len()),
                    None => format!("ITEMS ({})", items.len()),
                };
                self.draw_text(
                    true,
                    &header_text,
                    x + 14.0,
                    y + 10.0,
                    12.0,
                    scale_alpha(palette.accent, opacity),
                );
                if max_scroll > 0 {
                    // Clickable Up / Down scroll buttons in header (in addition to thumbstick scroll)
                    let up_x = x + w - 92.0;
                    let dn_x = x + w - 48.0;
                    let btn_y = y + 5.0;
                    for (bx, lbl, cmd_s) in [
                        (up_x, "▲", "list_scroll:up"),
                        (dn_x, "▼", "list_scroll:down"),
                    ] {
                        let hov = self.hover_progress.get(cmd_s).copied().unwrap_or(0.0);
                        let bg = lerp_rgba(palette.button_bg, palette.button_hover_bg, hov);
                        self.draw_rounded_card(bx, btn_y, 38.0, 22.0, 8.0, scale_alpha(bg, opacity), scale_alpha(palette.border, opacity), 1.0);
                        self.draw_text(false, lbl, bx + 13.0, btn_y + 4.0, 11.0, scale_alpha(palette.text, opacity));
                        self.hit_rects.push(HitRect {
                            x: bx,
                            y: btn_y,
                            w: 38.0,
                            h: 22.0,
                            command: cmd_s.to_string(),
                        });
                    }
                }
                if items.is_empty() {
                    let msg = empty_text.as_deref().unwrap_or("No items yet.");
                    self.draw_text(
                        false,
                        msg,
                        x + 16.0,
                        y + 42.0,
                        13.0,
                        scale_alpha(palette.muted, opacity),
                    );
                } else {
                    for (i, it) in items.iter().skip(self.list_scroll).take(max_rows).enumerate() {
                        let abs_idx = self.list_scroll + i;
                        let iy = y + 32.0 + (i as f32) * row_step;
                        let t = it.get("title").and_then(Value::as_str).unwrap_or("Item");
                        let b = it.get("content").and_then(Value::as_str).unwrap_or("");
                        let s = it.get("source").and_then(Value::as_str).unwrap_or("");
                        let id_str = it.get("id").and_then(Value::as_str).unwrap_or("");
                        let row_cmd = on_item_click.as_ref().map(|tpl| {
                            let mut c = tpl
                                .replace("{index}", &abs_idx.to_string())
                                .replace("{id}", id_str)
                                .replace("{title}", t);
                            if let Some(st) = after_click_state.as_deref() {
                                c.push_str(";set_state:");
                                c.push_str(st);
                            }
                            c
                        });
                        let hov = row_cmd
                            .as_ref()
                            .and_then(|c| self.hover_progress.get(c).copied())
                            .unwrap_or(0.0);
                        let bg = lerp_rgba(palette.button_bg, palette.button_hover_bg, hov);
                        let brd = if hov > 0.05 { palette.accent } else { palette.border };
                        self.draw_rounded_card(
                            x + pad_x,
                            iy,
                            w - pad_x * 2.0,
                            row_card_h,
                            10.0,
                            scale_alpha(bg, opacity),
                            scale_alpha(brd, opacity),
                            if hov > 0.05 { 1.4 } else { 1.0 },
                        );
                        if b.is_empty() {
                            self.draw_text(false, &truncate_str(t, 52), x + pad_x + 10.0, iy + (row_card_h - row_font) * 0.45, row_font, scale_alpha(palette.text, opacity));
                        } else {
                            self.draw_text(false, &truncate_str(t, 46), x + pad_x + 10.0, iy + 5.0, (row_font - 1.0).max(10.0), scale_alpha(palette.text, opacity));
                            self.draw_text(false, &truncate_str(b, 58), x + pad_x + 10.0, iy + 21.0, (row_font - 3.0).max(9.0), scale_alpha(palette.muted, opacity));
                        }
                        if !s.is_empty() {
                            self.draw_text(true, &truncate_str(s, 12), x + w - 108.0, iy + (row_card_h - 11.0) * 0.45, 11.0, scale_alpha(palette.accent, opacity));
                        }
                        if let Some(cmd_str) = row_cmd {
                            self.hit_rects.push(HitRect {
                                x: x + pad_x,
                                y: iy,
                                w: w - pad_x * 2.0,
                                h: row_card_h,
                                command: cmd_str,
                            });
                        }
                    }
                }
            }
            SkinNode::WidgetGrid {
                columns,
                rows,
                gap,
                padding,
                card_height,
                font_size,
                title,
                empty_text,
                ..
            } => {
                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    default_radius,
                    scale_alpha(palette.surface, opacity),
                    scale_alpha(palette.border, opacity),
                    1.2,
                );
                let items = store
                    .get_value("_registry.widget_actions")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                let header_text = match title {
                    Some(t) => format!("{} ({})", store.render_template(t), items.len()),
                    None => format!("APPS ({})", items.len()),
                };
                self.draw_text(
                    true,
                    &header_text,
                    x + 16.0,
                    y + 12.0,
                    12.0,
                    scale_alpha(palette.accent, opacity),
                );
                if items.is_empty() {
                    let msg = empty_text
                        .as_deref()
                        .unwrap_or("No enabled apps. Open Settings to enable.");
                    self.draw_text(
                        false,
                        msg,
                        x + 16.0,
                        y + 44.0,
                        13.0,
                        scale_alpha(palette.muted, opacity),
                    );
                } else {
                    let cols = (*columns).clamp(1, 5);
                    let row_count = rows.unwrap_or_else(|| if h >= 175.0 { 2 } else { 1 }).clamp(1, 3);
                    let per_page = (cols * row_count).max(1);
                    let total_pages = (items.len() + per_page - 1) / per_page;
                    let page = self.grid_page.min(total_pages.saturating_sub(1));
                    let has_pager = total_pages > 1;
                    let pager_h = if has_pager { 22.0 } else { 0.0 };

                    let pad_x = padding.unwrap_or(14.0);
                    let gap = gap.unwrap_or(10.0);
                    let grid_w = (w - pad_x * 2.0).max(60.0);
                    let cell_w = (grid_w - gap * (cols as f32 - 1.0)) / cols as f32;
                    let avail_h = (h - 44.0 - pager_h).max(46.0);
                    let cell_h = card_height.unwrap_or_else(|| {
                        ((avail_h - gap * (row_count as f32 - 1.0)) / row_count as f32)
                            .clamp(46.0, 82.0)
                    });
                    let grid_font_size = font_size.unwrap_or(14.5);
                    let start_y = y + 32.0;

                    for (i, it) in items.iter().skip(page * per_page).take(per_page).enumerate() {
                        let col_i = i % cols;
                        let row_i = i / cols;
                        let cx = x + pad_x + (col_i as f32) * (cell_w + gap);
                        let cy = start_y + (row_i as f32) * (cell_h + gap);
                        let wid = it.get("widget_id").and_then(Value::as_str).unwrap_or("");
                        let wname = it.get("widget_name").and_then(Value::as_str).unwrap_or(wid);
                        let label = it.get("label").and_then(Value::as_str).unwrap_or("Action");
                        let on_click = it.get("on_click").and_then(Value::as_str).unwrap_or("");
                        let state_key = it.get("state_key").and_then(Value::as_str);
                        let icon_name = it.get("icon").and_then(Value::as_str).unwrap_or("app");
                        let icon_path = it.get("icon_path").and_then(Value::as_str);

                        let connected = store
                            .get_value(&format!("{wid}._connected"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let active_toggle = state_key
                            .and_then(|k| store.get_value(k))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let hover_t = self.hover_progress.get(on_click).copied().unwrap_or(0.0);

                        let (fill, border) = if active_toggle {
                            (with_alpha(palette.accent, 96), with_alpha(palette.accent, 220))
                        } else {
                            (
                                lerp_rgba(palette.button_bg, palette.button_hover_bg, hover_t),
                                lerp_rgba(palette.border, palette.accent, hover_t),
                            )
                        };
                        let cell_r = self.manifest.style.button_radius.min(cell_h * 0.5);
                        self.draw_rounded_card(
                            cx,
                            cy,
                            cell_w,
                            cell_h,
                            cell_r,
                            scale_alpha(fill, opacity),
                            scale_alpha(border, opacity),
                            1.0 + 0.5 * hover_t,
                        );

                        let icon_x = cx + 12.0;
                        let icon_y = cy + (cell_h - 26.0) * 0.5;
                        let tint = if active_toggle { palette.text } else { palette.accent };
                        self.draw_themed_icon(wid, icon_name, icon_path, icon_x, icon_y, 26.0, tint, palette, opacity);

                        let dot_color = scale_alpha(
                            if connected { palette.success } else { [100, 116, 139, 180] },
                            opacity,
                        );
                        self.draw_circle(cx + cell_w - 13.0, cy + 13.0, 3.8, dot_color);
                        let text_x = cx + 44.0;
                        self.draw_text(true, &truncate_str(wname, 11), text_x, cy + 7.0, 10.0, scale_alpha(palette.accent, opacity));
                        self.draw_text(false, &truncate_str(label, 11), text_x, cy + 22.0, grid_font_size, scale_alpha(palette.text, opacity));
                        if cell_h >= 60.0 {
                            let sub = if active_toggle { "ON" } else if connected { "ONLINE" } else { "OFFLINE" };
                            self.draw_text(true, sub, text_x, cy + cell_h - 17.0, 10.0, scale_alpha(if active_toggle || connected { palette.success } else { palette.muted }, opacity));
                        }

                        self.hit_rects.push(HitRect {
                            x: cx,
                            y: cy,
                            w: cell_w,
                            h: cell_h,
                            command: on_click.to_string(),
                        });
                    }

                    // Draw clickable page dot indicators (Android launcher style) at bottom.
                    if has_pager {
                        self.paged_grids.push((x, y, w, h, page, total_pages));
                        let dot_spacing = 18.0;
                        let total_dots_w = (total_pages as f32 - 1.0) * dot_spacing;
                        let dots_start_x = x + w * 0.5 - total_dots_w * 0.5;
                        let dots_cy = y + h - 12.0;

                        // Prev / Next arrow buttons flanking the dots
                        let prev_p = if page == 0 { total_pages - 1 } else { page - 1 };
                        let next_p = (page + 1) % total_pages;
                        let prev_x = dots_start_x - 32.0;
                        let next_x = dots_start_x + total_dots_w + 18.0;
                        self.draw_text(true, "<", prev_x, dots_cy - 7.0, 13.0, scale_alpha(palette.muted, opacity));
                        self.hit_rects.push(HitRect {
                            x: prev_x - 8.0,
                            y: dots_cy - 11.0,
                            w: 24.0,
                            h: 22.0,
                            command: format!("set_grid_page:{prev_p}"),
                        });
                        self.draw_text(true, ">", next_x, dots_cy - 7.0, 13.0, scale_alpha(palette.muted, opacity));
                        self.hit_rects.push(HitRect {
                            x: next_x - 8.0,
                            y: dots_cy - 11.0,
                            w: 24.0,
                            h: 22.0,
                            command: format!("set_grid_page:{next_p}"),
                        });

                        for p in 0..total_pages {
                            let dcx = dots_start_x + (p as f32) * dot_spacing;
                            let is_cur = p == page;
                            let r = if is_cur { 5.0 } else { 3.5 };
                            let col = if is_cur {
                                palette.accent
                            } else {
                                with_alpha(palette.muted, 135)
                            };
                            self.draw_circle(dcx, dots_cy, r, scale_alpha(col, opacity));
                            self.hit_rects.push(HitRect {
                                x: dcx - 8.0,
                                y: dots_cy - 10.0,
                                w: 16.0,
                                h: 20.0,
                                command: format!("set_grid_page:{p}"),
                            });
                        }
                    }
                }
            }
            SkinNode::FavoritesBar {
                max_items,
                shape,
                gap,
                empty_text,
                ..
            } => {
                let all_items = store
                    .get_value("_registry.widget_actions")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                let favs: Vec<&Value> = all_items
                    .iter()
                    .filter(|it| it.get("favorite").and_then(Value::as_bool).unwrap_or(false))
                    .collect();
                // Fallback to first N enabled widgets if user hasn't pinned any favorites yet.
                let shown: Vec<&Value> = if favs.is_empty() {
                    all_items.iter().take((*max_items).max(1)).collect()
                } else {
                    favs.into_iter().take((*max_items).max(1)).collect()
                };

                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    default_radius.min(h * 0.5),
                    scale_alpha(palette.surface, opacity),
                    scale_alpha(palette.border, opacity),
                    1.1,
                );

                if shown.is_empty() {
                    let msg = empty_text.as_deref().unwrap_or("Pin favorites in Settings > Apps");
                    self.draw_text(false, msg, x + 16.0, y + (h - 14.0) * 0.5, 12.5, scale_alpha(palette.muted, opacity));
                } else {
                    let count = shown.len();
                    let pad = 10.0;
                    let g = (*gap).max(4.0);
                    let item_h = (h - pad * 2.0).max(32.0);
                    let is_circle = shape.as_deref() == Some("circle");
                    let item_w = if is_circle {
                        item_h
                    } else {
                        ((w - pad * 2.0 - g * (count as f32 - 1.0)) / count as f32).max(44.0)
                    };
                    let total_w = item_w * count as f32 + g * (count as f32 - 1.0);
                    let start_x = x + ((w - total_w) * 0.5).max(pad);
                    let iy = y + (h - item_h) * 0.5;

                    for (i, it) in shown.iter().enumerate() {
                        let ix = start_x + (i as f32) * (item_w + g);
                        let label = it.get("label").and_then(Value::as_str).unwrap_or("App");
                        let on_click = it.get("on_click").and_then(Value::as_str).unwrap_or("");
                        let icon_name = it.get("icon").and_then(Value::as_str).unwrap_or("app");
                        let icon_path = it.get("icon_path").and_then(Value::as_str);
                        let ht = self.hover_progress.get(on_click).copied().unwrap_or(0.0);
                        let rad = match shape.as_deref() {
                            Some("circle") | Some("pill") => item_h * 0.5,
                            _ => self.manifest.style.button_radius.min(item_h * 0.5),
                        };
                        self.draw_rounded_card(
                            ix,
                            iy,
                            item_w,
                            item_h,
                            rad,
                            scale_alpha(lerp_rgba(palette.button_bg, palette.button_hover_bg, ht), opacity),
                            scale_alpha(lerp_rgba(palette.border, palette.accent, ht), opacity),
                            1.0 + 0.5 * ht,
                        );

                        if is_circle || item_w < 88.0 {
                            let ic_sz = 22.0;
                            let ic_x = ix + (item_w - ic_sz) * 0.5;
                            let ic_y = iy + (item_h - ic_sz) * 0.5;
                            let wid_key = it.get("widget_id").and_then(Value::as_str).unwrap_or(icon_name);
                            self.draw_themed_icon(wid_key, icon_name, icon_path, ic_x, ic_y, ic_sz, palette.accent, palette, opacity);
                        } else {
                            let ic_sz = 20.0;
                            let ic_x = ix + 12.0;
                            let ic_y = iy + (item_h - ic_sz) * 0.5;
                            let wid_key = it.get("widget_id").and_then(Value::as_str).unwrap_or(icon_name);
                            self.draw_themed_icon(wid_key, icon_name, icon_path, ic_x, ic_y, ic_sz, palette.accent, palette, opacity);
                            self.draw_text(
                                false,
                                &truncate_str(label, 10),
                                ix + 38.0,
                                iy + (item_h - 15.0) * 0.5,
                                13.5,
                                scale_alpha(palette.text, opacity),
                            );
                        }

                        self.hit_rects.push(HitRect {
                            x: ix,
                            y: iy,
                            w: item_w,
                            h: item_h,
                            command: on_click.to_string(),
                        });
                    }
                }
            }
            SkinNode::WidgetEmbed { empty_text, card, solid, .. } => {
                if item.children_indices.is_empty() {
                    if let Some(msg) = empty_text {
                        if *card {
                            let alpha = if solid.unwrap_or(true) { opacity } else { opacity * self.backdrop_opacity };
                            self.draw_rounded_card(x, y, w, h, default_radius,
                                scale_alpha(palette.surface, alpha), scale_alpha(palette.border, alpha), 1.0);
                        }
                        self.draw_text(false, msg, x + 16.0, y + (h - 14.0) * 0.5, 13.0, scale_alpha(palette.muted, opacity));
                    }
                } else {
                    for &c_idx in &item.children_indices {
                        self.render_built_node(
                            taffy,
                            plan,
                            c_idx,
                            x,
                            y,
                            opacity,
                            state_opacity,
                            palette,
                            store,
                            max_bottom,
                        );
                    }
                }
            }
            SkinNode::HomeBoard {
                columns,
                rows,
                gap,
                padding,
                header_height,
                title_size,
                edit_button_w,
                edit_button_h,
                show_edit_button,
                ..
            } => {
                let cols = (*columns).clamp(2, 6);
                let row_cnt = (*rows).clamp(2, 5);
                let g = if *gap > 0.5 { *gap } else { 10.0 };
                let pad = padding.unwrap_or(12.0);
                let show_eb = show_edit_button.unwrap_or(true);
                let header_h = header_height.unwrap_or(44.0);
                let hdr_title_sz = title_size.unwrap_or(12.5);
                let eb_w = edit_button_w.unwrap_or(108.0);
                let eb_h = edit_button_h.unwrap_or(36.0);

                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    default_radius,
                    scale_alpha(palette.surface, opacity),
                    scale_alpha(
                        if self.board_edit_mode {
                            palette.accent
                        } else {
                            palette.border
                        },
                        opacity,
                    ),
                    if self.board_edit_mode { 1.8 } else { 1.1 },
                );

                // Header bar with comfortable Edit / Done button
                let title_txt = if let Some((pc, pr)) = self.board_pick_cell {
                    format!("ADD TO CELL ({pc}, {pr})  •  Choose App or Widget")
                } else if self.board_edit_mode {
                    "HOME BOARD  •  Drag to move  •  Tap + to add".to_string()
                } else {
                    "HOME BOARD".to_string()
                };
                self.draw_text(
                    true,
                    &title_txt,
                    x + pad,
                    y + (header_h - hdr_title_sz) * 0.45,
                    hdr_title_sz,
                    scale_alpha(palette.accent, opacity),
                );
                if show_eb || self.board_pick_cell.is_some() {
                    let eb_x = x + w - eb_w - pad;
                    let eb_y = y + ((header_h - eb_h) * 0.5).max(4.0);
                    let (eb_cmd, eb_label) = if self.board_pick_cell.is_some() {
                        ("board_pick_cancel", "Cancel")
                    } else if self.board_edit_mode {
                        ("toggle_board_edit", "Done")
                    } else {
                        ("toggle_board_edit", "Edit")
                    };
                    let eb_hov = self.hover_progress.get(eb_cmd).copied().unwrap_or(0.0);
                    let eb_base = if self.board_edit_mode && self.board_pick_cell.is_none() {
                        with_alpha(palette.accent, 210)
                    } else {
                        palette.button_bg
                    };
                    let eb_fill = lerp_rgba(eb_base, palette.button_hover_bg, eb_hov);
                    self.draw_rounded_card(
                        eb_x,
                        eb_y,
                        eb_w,
                        eb_h,
                        eb_h * 0.5,
                        scale_alpha(eb_fill, opacity),
                        scale_alpha(if eb_hov > 0.05 { palette.accent } else { palette.border }, opacity),
                        if eb_hov > 0.05 { 1.5 } else { 1.1 },
                    );
                    self.draw_text(
                        true,
                        eb_label,
                        eb_x + (eb_w * 0.26),
                        eb_y + (eb_h - 14.0) * 0.45,
                        14.0,
                        scale_alpha(palette.text, opacity),
                    );
                    self.hit_rects.push(HitRect {
                        x: eb_x,
                        y: eb_y,
                        w: eb_w,
                        h: eb_h,
                        command: eb_cmd.into(),
                    });
                }

                let gx = x + pad;
                let gy = y + header_h + 6.0;
                let gw = (w - pad * 2.0).max(80.0);
                let gh = (h - header_h - pad - 6.0).max(80.0);
                let cw = (gw - g * (cols as f32 - 1.0)) / cols as f32;
                let ch = (gh - g * (row_cnt as f32 - 1.0)) / row_cnt as f32;
                self.board_geom = Some((gx, gy, cw, ch, cols, row_cnt, g));

                let board_items = store
                    .get_value("_registry.home_board")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                let actions = store
                    .get_value("_registry.widget_actions")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();

                // Interactive App / Widget Picker view when the user tapped `+` on a cell
                if let Some((pc, pr)) = self.board_pick_cell {
                    let mut choices: Vec<(String, String, String, String, String)> = Vec::new();
                    let mut seen_apps = std::collections::HashSet::new();
                    for a in &actions {
                        let wid = a.get("widget_id").and_then(Value::as_str).unwrap_or("");
                        if wid.is_empty() || !seen_apps.insert(wid.to_string()) {
                            continue;
                        }
                        let wname = a.get("widget_name").and_then(Value::as_str).unwrap_or(wid);
                        let lbl = a.get("label").and_then(Value::as_str).unwrap_or(wname);
                        choices.push((
                            lbl.to_string(),
                            "APP".to_string(),
                            "app".to_string(),
                            wid.to_string(),
                            String::new(),
                        ));
                    }
                    let mut embed_keys: Vec<(String, String)> =
                        self.widget_embeds.keys().cloned().collect();
                    embed_keys.sort();
                    for (wid, var) in embed_keys {
                        let nice = if var == "default" {
                            wid.clone()
                        } else {
                            format!("{wid} ({var})")
                        };
                        choices.push((
                            nice,
                            "WIDGET".to_string(),
                            "embed".to_string(),
                            wid,
                            if var == "default" { String::new() } else { var },
                        ));
                    }

                    let p_cols = 3usize;
                    let p_gap = 8.0;
                    let card_w = (gw - p_gap * (p_cols as f32 - 1.0)) / p_cols as f32;
                    let card_h = 54.0;
                    let max_rows = ((gh + p_gap) / (card_h + p_gap)).floor().max(1.0) as usize;
                    for (ci, (title, badge, kind, app_id, variant)) in
                        choices.iter().take(p_cols * max_rows).enumerate()
                    {
                        let cc = ci % p_cols;
                        let rr = ci / p_cols;
                        let cx = gx + cc as f32 * (card_w + p_gap);
                        let cy = gy + rr as f32 * (card_h + p_gap);
                        let cmd = format!("board_choose:{pc}:{pr}:{kind}:{app_id}:{variant}");
                        let hov = self.hover_progress.get(&cmd).copied().unwrap_or(0.0);
                        let fill = lerp_rgba(palette.button_bg, palette.button_hover_bg, hov);
                        let brd = if hov > 0.05 { palette.accent } else { palette.border };
                        self.draw_rounded_card(
                            cx,
                            cy,
                            card_w,
                            card_h,
                            12.0,
                            scale_alpha(fill, opacity),
                            scale_alpha(brd, opacity),
                            if hov > 0.05 { 1.6 } else { 1.0 },
                        );
                        self.draw_text(
                            false,
                            &truncate_str(title, 20),
                            cx + 12.0,
                            cy + 10.0,
                            14.0,
                            scale_alpha(palette.text, opacity),
                        );
                        self.draw_text(
                            true,
                            badge,
                            cx + 12.0,
                            cy + 31.0,
                            10.5,
                            scale_alpha(
                                if kind == "embed" { palette.accent } else { palette.muted },
                                opacity,
                            ),
                        );
                        self.hit_rects.push(HitRect {
                            x: cx,
                            y: cy,
                            w: card_w,
                            h: card_h,
                            command: cmd,
                        });
                    }
                    return;
                }

                // Track occupied cells for edit-mode `+` buttons
                let mut occupied = vec![false; cols * row_cnt];
                for it in &board_items {
                    let c = it.get("col").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let r = it.get("row").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let sx = it.get("span_x").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
                    let sy = it.get("span_y").and_then(Value::as_u64).unwrap_or(1).max(1) as usize;
                    for rr in r..(r + sy).min(row_cnt) {
                        for cc in c..(c + sx).min(cols) {
                            occupied[rr * cols + cc] = true;
                        }
                    }
                }

                // Draw edit-mode empty drop cells (`+` to add app/widget) & live drop highlight
                let drag_target_cell = self
                    .board_dragging
                    .filter(|(_, _, _, _, _, _, active)| *active)
                    .map(|(_, _, _, dx, dy, _, _)| {
                        let tc = (((dx - gx) / (cw + g)).floor() as isize)
                            .clamp(0, cols.saturating_sub(1) as isize) as usize;
                        let tr = (((dy - gy) / (ch + g)).floor() as isize)
                            .clamp(0, row_cnt.saturating_sub(1) as isize) as usize;
                        (tc, tr)
                    });

                if self.board_edit_mode {
                    for rr in 0..row_cnt {
                        for cc in 0..cols {
                            let cx = gx + cc as f32 * (cw + g);
                            let cy = gy + rr as f32 * (ch + g);
                            let is_drop = drag_target_cell == Some((cc, rr));
                            if is_drop || !occupied[rr * cols + cc] {
                                let fill = if is_drop {
                                    with_alpha(palette.accent, 90)
                                } else {
                                    with_alpha(palette.button_bg, 65)
                                };
                                let border = if is_drop {
                                    palette.accent
                                } else {
                                    with_alpha(palette.border, 100)
                                };
                                self.draw_rounded_card(
                                    cx,
                                    cy,
                                    cw,
                                    ch,
                                    14.0,
                                    scale_alpha(fill, opacity),
                                    scale_alpha(border, opacity),
                                    if is_drop { 2.0 } else { 1.0 },
                                );
                                if !occupied[rr * cols + cc] {
                                    self.draw_text(
                                        false,
                                        "+",
                                        cx + cw * 0.5 - 5.0,
                                        cy + ch * 0.5 - 10.0,
                                        20.0,
                                        scale_alpha(palette.muted, opacity),
                                    );
                                    self.hit_rects.push(HitRect {
                                        x: cx,
                                        y: cy,
                                        w: cw,
                                        h: ch,
                                        command: format!("board_pick:{cc}:{rr}"),
                                    });
                                }
                            }
                        }
                    }
                }

                // Draw placed items (App shortcuts & inline Embed cards)
                for (idx, it) in board_items.iter().enumerate() {
                    let c = it.get("col").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let r = it.get("row").and_then(Value::as_u64).unwrap_or(0) as usize;
                    if c >= cols || r >= row_cnt {
                        continue;
                    }
                    let sx = it
                        .get("span_x")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .max(1) as usize;
                    let sy = it
                        .get("span_y")
                        .and_then(Value::as_u64)
                        .unwrap_or(1)
                        .max(1) as usize;
                    let sx = sx.min(cols - c);
                    let sy = sy.min(row_cnt - r);
                    let kind = it.get("kind").and_then(Value::as_str).unwrap_or("app");
                    let app_id = it.get("app_id").and_then(Value::as_str).unwrap_or("");

                    let ix = gx + c as f32 * (cw + g);
                    let iy = gy + r as f32 * (ch + g);
                    let iw = cw * sx as f32 + g * (sx.saturating_sub(1) as f32);
                    let ih = ch * sy as f32 + g * (sy.saturating_sub(1) as f32);

                    let is_being_dragged = self
                        .board_dragging
                        .filter(|(_, _, _, _, _, _, active)| *active)
                        .map(|(di, _, _, _, _, _, _)| di)
                        == Some(idx);
                    let item_op = if is_being_dragged { opacity * 0.4 } else { opacity };

                    let act = actions
                        .iter()
                        .find(|a| a.get("widget_id").and_then(Value::as_str) == Some(app_id));
                    let label = act
                        .and_then(|a| a.get("label").and_then(Value::as_str))
                        .unwrap_or(app_id);
                    let on_click = act
                        .and_then(|a| a.get("on_click").and_then(Value::as_str))
                        .unwrap_or("");
                    let icon_name = act
                        .and_then(|a| a.get("icon").and_then(Value::as_str))
                        .unwrap_or("app");
                    let icon_path = act.and_then(|a| a.get("icon_path").and_then(Value::as_str));

                    let ht = self.hover_progress.get(on_click).copied().unwrap_or(0.0);
                    let fill = lerp_rgba(palette.button_bg, palette.button_hover_bg, ht);
                    let border = if self.board_edit_mode {
                        palette.accent
                    } else {
                        lerp_rgba(palette.border, palette.accent, ht)
                    };
                    self.draw_rounded_card(
                        ix,
                        iy,
                        iw,
                        ih,
                        16.0,
                        scale_alpha(fill, item_op),
                        scale_alpha(border, item_op),
                        1.1 + 0.4 * ht,
                    );

                    if kind == "embed" && app_id == "media" {
                        let title = store
                            .get_value("media.title")
                            .and_then(|v| v.as_str().map(|s| s.to_string()))
                            .unwrap_or_else(|| "Media".to_string());
                        let play_lbl = store
                            .get_value("media.play_label")
                            .and_then(|v| v.as_str().map(|s| s.to_string()))
                            .unwrap_or_else(|| "Play".to_string());
                        self.draw_text(false, &truncate_str(&title, 22), ix + 12.0, iy + 10.0, 13.5, scale_alpha(palette.text, item_op));
                        if !self.board_edit_mode {
                            let by = iy + ih - 38.0;
                            let bw = ((iw - 32.0) / 3.0).max(40.0);
                            for (bi, (bl, bc)) in [
                                ("⏮", "widget:media:prev"),
                                (play_lbl.as_str(), "widget:media:play_pause"),
                                ("⏭", "widget:media:next"),
                            ]
                            .iter()
                            .enumerate()
                            {
                                let bx = ix + 10.0 + bi as f32 * (bw + 6.0);
                                self.draw_rounded_card(bx, by, bw, 30.0, 15.0, scale_alpha(palette.surface, item_op), scale_alpha(palette.border, item_op), 1.0);
                                self.draw_text(false, bl, bx + 12.0, by + 7.0, 12.0, scale_alpha(palette.text, item_op));
                                self.hit_rects.push(HitRect { x: bx, y: by, w: bw, h: 30.0, command: (*bc).to_string() });
                            }
                        }
                    } else if kind == "embed" && app_id == "obs" {
                        let scene = store
                            .get_value("obs.scene")
                            .and_then(|v| v.as_str().map(|s| s.to_string()))
                            .unwrap_or_else(|| "OBS".to_string());
                        let sl = store
                            .get_value("obs.stream_label")
                            .and_then(|v| v.as_str().map(|s| s.to_string()))
                            .unwrap_or_else(|| "Stream".to_string());
                        let rl = store
                            .get_value("obs.record_label")
                            .and_then(|v| v.as_str().map(|s| s.to_string()))
                            .unwrap_or_else(|| "Rec".to_string());
                        self.draw_text(false, &truncate_str(&format!("OBS • {scene}"), 22), ix + 12.0, iy + 10.0, 13.5, scale_alpha(palette.text, item_op));
                        if !self.board_edit_mode {
                            let by = iy + ih - 38.0;
                            let bw = ((iw - 26.0) * 0.5).max(52.0);
                            for (bi, (bl, bc)) in [
                                (sl.as_str(), "widget:obs:toggle_stream"),
                                (rl.as_str(), "widget:obs:toggle_record"),
                            ]
                            .iter()
                            .enumerate()
                            {
                                let bx = ix + 10.0 + bi as f32 * (bw + 6.0);
                                self.draw_rounded_card(bx, by, bw, 30.0, 15.0, scale_alpha(palette.surface, item_op), scale_alpha(palette.border, item_op), 1.0);
                                self.draw_text(false, &truncate_str(bl, 10), bx + 10.0, by + 7.0, 12.0, scale_alpha(palette.text, item_op));
                                self.hit_rects.push(HitRect { x: bx, y: by, w: bw, h: 30.0, command: (*bc).to_string() });
                            }
                        }
                    } else {
                        // App shortcut tile (centered icon + label)
                        let ic_sz = 26.0;
                        let ic_x = ix + (iw - ic_sz) * 0.5;
                        let ic_y = iy + (ih - ic_sz - 18.0) * 0.5;
                        self.draw_themed_icon(app_id, icon_name, icon_path, ic_x, ic_y, ic_sz, palette.accent, palette, item_op);
                        let lbl = truncate_str(label, 11);
                        let lw = measure_text_width(&self.font_ui, &lbl, 13.0);
                        self.draw_text(
                            false,
                            &lbl,
                            ix + ((iw - lw) * 0.5).max(6.0),
                            iy + ih - 24.0,
                            13.0,
                            scale_alpha(palette.text, item_op),
                        );
                    }

                    if self.board_edit_mode {
                        // Small `×` delete button in top-right corner
                        let del_x = ix + iw - 24.0;
                        let del_y = iy + 4.0;
                        self.draw_circle(del_x + 10.0, del_y + 10.0, 10.0, scale_alpha(palette.danger, opacity));
                        self.draw_text(true, "x", del_x + 7.0, del_y + 3.0, 12.0, scale_alpha([255, 255, 255, 255], opacity));
                        self.hit_rects.push(HitRect {
                            x: ix,
                            y: iy,
                            w: iw,
                            h: ih,
                            command: format!("board_drag:{idx}"),
                        });
                        self.hit_rects.push(HitRect {
                            x: del_x - 2.0,
                            y: del_y - 2.0,
                            w: 24.0,
                            h: 24.0,
                            command: format!("sys:board_remove:{idx}"),
                        });
                    } else if kind == "app" && !on_click.is_empty() {
                        self.hit_rects.push(HitRect {
                            x: ix,
                            y: iy,
                            w: iw,
                            h: ih,
                            command: on_click.to_string(),
                        });
                    }
                }

                // Draw floating ghost badge while dragging a tile in VR
                if let Some((didx, _, _, dx, dy, _, true)) = self.board_dragging {
                    if let Some(it) = board_items.get(didx) {
                        let aid = it.get("app_id").and_then(Value::as_str).unwrap_or("App");
                        self.draw_rounded_card(
                            dx - 48.0,
                            dy - 20.0,
                            96.0,
                            40.0,
                            20.0,
                            scale_alpha(with_alpha(palette.accent, 210), opacity),
                            scale_alpha([255, 255, 255, 230], opacity),
                            1.5,
                        );
                        self.draw_text(true, &truncate_str(aid, 10), dx - 34.0, dy - 7.0, 12.5, scale_alpha(palette.text, opacity));
                    }
                }
            }
            SkinNode::Icon {
                name, size, color, ..
            } => {
                if self.gpu_mode {
                    let col = resolve_color(color.as_deref().unwrap_or("accent"), palette);
                    self.draw_cmds.push(UiDrawCmd::Icon {
                        name: name.clone(),
                        x: x + (w - size) * 0.5,
                        y: y + (h - size) * 0.5,
                        size: *size,
                        rgba: scale_alpha(col, opacity),
                    });
                }
            }
            SkinNode::Image {
                src,
                opacity: img_op,
                backdrop,
                fit,
                interval_secs,
                tint,
                radius,
                ..
            } => {
                let opacity = if *backdrop { opacity * self.backdrop_opacity } else { opacity };
                if self.gpu_mode {
                    let p = std::path::Path::new(src);
                    let resolved = if p.is_absolute() {
                        p.to_path_buf()
                    } else if let Some(dir) = &self.theme_dir {
                        dir.join(p)
                    } else {
                        p.to_path_buf()
                    };
                    let fit = ImageFit::parse(fit.as_deref().unwrap_or("stretch"));
                    let alpha = opacity * img_op.clamp(0.0, 1.0);
                    let tint = tint.as_deref().map(|t| resolve_color(t, palette));
                    let radius = radius.unwrap_or(0.0).max(0.0);
                    // (picture, opacity) pairs to draw, back to front.
                    let mut layers: Vec<(std::path::PathBuf, f32)> = Vec::new();
                    if resolved.is_dir() {
                        let interval = interval_secs.unwrap_or(60.0).max(0.0);
                        let show = self.slideshows.entry(resolved.clone()).or_insert_with(|| Slideshow {
                            current: pick_picture(&resolved, None),
                            previous: None,
                            fade: 1.0,
                            interval_secs: interval,
                            next_at: std::time::Instant::now()
                                + std::time::Duration::from_secs_f32(interval.max(1.0)),
                        });
                        show.interval_secs = interval;
                        if let Some(prev) = &show.previous {
                            layers.push((prev.clone(), alpha));
                        }
                        if let Some(cur) = &show.current {
                            let fade = if show.previous.is_some() { transition::ease("in_out", show.fade) } else { 1.0 };
                            layers.push((cur.clone(), alpha * fade));
                        }
                    } else if resolved.is_file() {
                        layers.push((resolved, alpha));
                    }
                    for (path, layer_alpha) in layers {
                        self.draw_cmds.push(UiDrawCmd::Image {
                            path: path.to_string_lossy().to_string(),
                            x,
                            y,
                            w,
                            h,
                            opacity: layer_alpha,
                            fit,
                            tint,
                            radius,
                        });
                    }
                }
            }
            SkinNode::Ring {
                value_key,
                thickness,
                color,
                track_color,
                label,
                ..
            } => {
                let raw = store
                    .get_value(value_key)
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0) as f32;
                let frac = (raw / 100.0).clamp(0.0, 1.0);
                let cx = x + w * 0.5;
                let cy = y + h * 0.5;
                let r = (w.min(h) * 0.5 - thickness * 0.5 - 2.0).max(6.0);
                let fill = resolve_color(color.as_deref().unwrap_or("accent"), palette);
                let track = resolve_color(track_color.as_deref().unwrap_or("button_bg"), palette);
                if self.gpu_mode {
                    self.draw_cmds.push(UiDrawCmd::Ring {
                        cx,
                        cy,
                        r,
                        thickness: *thickness,
                        progress: frac,
                        track_rgba: scale_alpha(track, opacity),
                        fill_rgba: scale_alpha(fill, opacity),
                    });
                }
                if let Some(lbl) = label {
                    let text = store.render_template(lbl);
                    let tw = measure_text_width(&self.font_mono, &text, 12.0);
                    self.draw_text(
                        true,
                        &text,
                        cx - tw * 0.5,
                        cy - 7.0,
                        12.0,
                        scale_alpha(palette.text, opacity),
                    );
                }
            }
            SkinNode::WidgetToggleList {
                title, empty_text, ..
            } => {
                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    default_radius,
                    scale_alpha(palette.surface, opacity),
                    scale_alpha(palette.border, opacity),
                    1.2,
                );
                let items = store
                    .get_value("_registry.widgets")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();
                let header_text = match title {
                    Some(t) => format!("{} ({})", store.render_template(t), items.len()),
                    None => format!("WIDGETS ({})", items.len()),
                };
                self.draw_text(true, &header_text, x + 16.0, y + 12.0, 12.0, scale_alpha(palette.accent, opacity));
                if items.is_empty() {
                    let msg = empty_text
                        .as_deref()
                        .unwrap_or("Place widget.json in widgets/<id>/ to add widgets.");
                    self.draw_text(false, msg, x + 16.0, y + 44.0, 13.0, scale_alpha(palette.muted, opacity));
                } else {
                    let row_h = 46.0;
                    let row_gap = 6.0;
                    let max_rows = ((h - 38.0) / (row_h + row_gap)).floor().max(1.0) as usize;
                    for (i, it) in items.iter().take(max_rows).enumerate() {
                        let ry = y + 34.0 + (i as f32) * (row_h + row_gap);
                        let rx = x + 14.0;
                        let rw = w - 28.0;
                        let id = it.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = it.get("name").and_then(Value::as_str).unwrap_or(id);
                        let kind = it.get("kind").and_then(Value::as_str).unwrap_or("EXTERNAL");
                        let enabled = it.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                        let connected = store
                            .get_value(&format!("{id}._connected"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let cmd = format!("sys:toggle_widget:{id}");
                        let hover_t = self.hover_progress.get(&cmd).copied().unwrap_or(0.0);

                        let fill = lerp_rgba(palette.button_bg, palette.button_hover_bg, hover_t);
                        let border = lerp_rgba(palette.border, palette.accent, hover_t);
                        self.draw_rounded_card(
                            rx,
                            ry,
                            rw,
                            row_h,
                            self.manifest.style.button_radius.min(row_h * 0.5),
                            scale_alpha(fill, opacity),
                            scale_alpha(border, opacity),
                            1.0,
                        );
                        self.draw_text(false, &truncate_str(name, 26), rx + 16.0, ry + 7.0, 15.0, scale_alpha(palette.text, opacity));
                        let meta = format!("{kind}  •  {}", if connected { "Connected" } else { "Offline" });
                        self.draw_text(false, &meta, rx + 16.0, ry + 26.0, 11.5, scale_alpha(if connected { palette.success } else { palette.muted }, opacity));

                        if self.manifest.style.toggle_style == "pill" {
                            let pill_w = 54.0;
                            let pill_h = 30.0;
                            let pill_x = rx + rw - pill_w - 12.0;
                            let pill_y = ry + (row_h - pill_h) * 0.5;
                            let pill_fill = if enabled { palette.success } else { [255, 255, 255, 48] };
                            self.draw_rounded_card(pill_x, pill_y, pill_w, pill_h, pill_h * 0.5, scale_alpha(pill_fill, opacity), scale_alpha(palette.border, opacity), 0.8);
                            let knob_cx = if enabled { pill_x + pill_w - 15.0 } else { pill_x + 15.0 };
                            let kc = scale_alpha([255, 255, 255, 248], opacity);
                            self.draw_circle(knob_cx, pill_y + pill_h * 0.5, 11.5, kc);
                        } else {
                            let pill_w = 72.0;
                            let pill_h = 28.0;
                            let pill_x = rx + rw - pill_w - 10.0;
                            let pill_y = ry + (row_h - pill_h) * 0.5;
                            let pill_fill = if enabled { with_alpha(palette.success, 70) } else { [51, 65, 85, 160] };
                            let pill_border = if enabled { palette.success } else { palette.muted };
                            self.draw_rounded_card(pill_x, pill_y, pill_w, pill_h, 14.0, scale_alpha(pill_fill, opacity), scale_alpha(pill_border, opacity), 1.2);
                            self.draw_text(true, if enabled { "  ON" } else { " OFF" }, pill_x + 14.0, pill_y + 7.0, 13.0, scale_alpha(if enabled { palette.text } else { palette.muted }, opacity));
                        }

                        self.hit_rects.push(HitRect {
                            x: rx,
                            y: ry,
                            w: rw,
                            h: row_h,
                            command: cmd,
                        });
                    }
                }
            }
            SkinNode::SettingsPanel {
                tab_position,
                layout,
                tab_style,
                row_height,
                tab_bg,
                tab_active_bg,
                row_bg,
                ..
            } => {
                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    default_radius,
                    scale_alpha(palette.surface, opacity),
                    scale_alpha(palette.border, opacity),
                    1.2,
                );
                let all_settings = store
                    .get_value("_registry.settings")
                    .and_then(|v| v.as_array().cloned())
                    .unwrap_or_default();

                let ui_labels = store
                    .get_value("_registry.settings_ui")
                    .unwrap_or(Value::Null);
                let ui_label = |key: &str, fallback: &str| -> String {
                    ui_labels
                        .get(key)
                        .and_then(Value::as_str)
                        .unwrap_or(fallback)
                        .to_string()
                };

                // The tabs are fixed. An app's own settings (`app:<id>` sections) open from its
                // row in APPS, so installing apps does not add tabs.
                let mut categories: Vec<String> = ["DISPLAY", "ALERTS", "APPS", "CATALOG", "SYSTEM"]
                    .iter()
                    .map(|c| c.to_string())
                    .collect();
                for it in &all_settings {
                    if let Some(sec) = it.get("section").and_then(Value::as_str) {
                        if !sec.starts_with(APP_SECTION_PREFIX)
                            && !categories.iter().any(|c| c == sec)
                        {
                            categories.push(sec.to_string());
                        }
                    }
                }
                if !categories.iter().any(|c| c == &self.active_settings_category) {
                    self.active_settings_category = "DISPLAY".to_string();
                }

                let tab_pos = tab_position.as_deref().unwrap_or("top");
                let tab_st = tab_style.as_deref().unwrap_or("pill");
                let tab_base_col = tab_bg
                    .as_deref()
                    .map(|h| resolve_color_or(h, palette, palette.button_bg))
                    .unwrap_or(palette.button_bg);
                let tab_act_col = tab_active_bg
                    .as_deref()
                    .map(|h| resolve_color_or(h, palette, with_alpha(palette.accent, 195)))
                    .unwrap_or_else(|| with_alpha(palette.accent, 195));
                let row_base_col = row_bg
                    .as_deref()
                    .map(|h| resolve_color_or(h, palette, palette.button_bg))
                    .unwrap_or(palette.button_bg);

                // Compute content rect & draw category tabs according to `tab_position`.
                let (content_x, content_y, content_w, content_h) = if tab_pos == "left" {
                    let side_w = (w * 0.24).clamp(112.0, 152.0);
                    let tab_h = 36.0;
                    let tab_gap = 6.0;
                    for (i, cat) in categories.iter().enumerate() {
                        let tx = x + 12.0;
                        let ty = y + 12.0 + (i as f32) * (tab_h + tab_gap);
                        if ty + tab_h > y + h - 8.0 {
                            break;
                        }
                        let cmd = format!("set_settings_cat:{cat}");
                        let is_active = cat == &self.active_settings_category;
                        let ht = self.hover_progress.get(&cmd).copied().unwrap_or(0.0);
                        let (tfill, tborder) = if is_active {
                            (tab_act_col, palette.accent)
                        } else {
                            (
                                lerp_rgba(tab_base_col, palette.button_hover_bg, ht),
                                lerp_rgba(palette.border, palette.accent, ht),
                            )
                        };
                        let tr = match tab_st {
                            "rect" => 8.0,
                            "underline" => 6.0,
                            _ => tab_h * 0.5,
                        };
                        self.draw_rounded_card(
                            tx,
                            ty,
                            side_w,
                            tab_h,
                            tr,
                            scale_alpha(tfill, opacity),
                            scale_alpha(tborder, opacity),
                            1.0 + 0.4 * ht,
                        );
                        let label_t = truncate_str(&ui_label(&format!("tab.{cat}"), cat), 11);
                        self.draw_text(
                            true,
                            &label_t,
                            tx + 12.0,
                            ty + 11.0,
                            12.0,
                            scale_alpha(palette.text, opacity),
                        );
                        self.hit_rects.push(HitRect {
                            x: tx,
                            y: ty,
                            w: side_w,
                            h: tab_h,
                            command: cmd,
                        });
                    }
                    let cx = x + 12.0 + side_w + 10.0;
                    (cx, y + 12.0, (x + w - 12.0 - cx).max(120.0), (h - 24.0).max(48.0))
                } else {
                    let tab_h = 36.0;
                    let tab_y = if tab_pos == "bottom" {
                        y + h - tab_h - 10.0
                    } else {
                        y + 12.0
                    };
                    let tab_gap = 6.0;
                    let inner_w = (w - 24.0).max(120.0);
                    let tab_w = ((inner_w - tab_gap * (categories.len().saturating_sub(1) as f32))
                        / categories.len().max(1) as f32)
                        .clamp(52.0, 160.0);

                    for (i, cat) in categories.iter().enumerate() {
                        let tx = x + 12.0 + (i as f32) * (tab_w + tab_gap);
                        if tx + tab_w > x + w - 8.0 {
                            break;
                        }
                        let cmd = format!("set_settings_cat:{cat}");
                        let is_active = cat == &self.active_settings_category;
                        let ht = self.hover_progress.get(&cmd).copied().unwrap_or(0.0);
                        let (tfill, tborder) = if tab_st == "underline" {
                            (
                                lerp_rgba([0, 0, 0, 0], palette.button_hover_bg, ht),
                                if is_active { palette.accent } else { [0, 0, 0, 0] },
                            )
                        } else if is_active {
                            (tab_act_col, palette.accent)
                        } else {
                            (
                                lerp_rgba(tab_base_col, palette.button_hover_bg, ht),
                                lerp_rgba(palette.border, palette.accent, ht),
                            )
                        };
                        let tr = match tab_st {
                            "rect" => 8.0,
                            "underline" => 4.0,
                            _ => tab_h * 0.5,
                        };
                        self.draw_rounded_card(
                            tx,
                            tab_y,
                            tab_w,
                            tab_h,
                            tr,
                            scale_alpha(tfill, opacity),
                            scale_alpha(tborder, opacity),
                            1.0 + 0.4 * ht,
                        );
                        let label_t = truncate_str(&ui_label(&format!("tab.{cat}"), cat), 10);
                        let tw = measure_text_width(&self.font_mono, &label_t, 12.0);
                        self.draw_text(
                            true,
                            &label_t,
                            tx + ((tab_w - tw) * 0.5).max(6.0),
                            tab_y + 11.0,
                            12.0,
                            scale_alpha(if is_active && tab_st == "underline" { palette.accent } else { palette.text }, opacity),
                        );
                        self.hit_rects.push(HitRect {
                            x: tx,
                            y: tab_y,
                            w: tab_w,
                            h: tab_h,
                            command: cmd,
                        });
                    }
                    if tab_pos == "bottom" {
                        (x + 12.0, y + 12.0, inner_w, (tab_y - y - 22.0).max(48.0))
                    } else {
                        let lt = tab_y + tab_h + 10.0;
                        (x + 12.0, lt, inner_w, (y + h - lt - 10.0).max(48.0))
                    }
                };

                let row_h = row_height.unwrap_or(46.0).clamp(36.0, 64.0);
                let row_gap = 6.0;

                if self.active_settings_category == "CATALOG" {
                    // Status line of the catalog and its refresh button. The core updater is in SYSTEM.
                    let cat_status = store
                        .get_value("_registry.catalog_status")
                        .and_then(|v| v.as_str().map(|s| s.to_string()))
                        .unwrap_or_else(|| "Tap Refresh to browse".to_string());

                    let banner_h = 44.0;
                    self.draw_rounded_card(
                        content_x,
                        content_y,
                        content_w,
                        banner_h,
                        self.manifest.style.button_radius.min(18.0),
                        scale_alpha(row_base_col, opacity),
                        scale_alpha(palette.border, opacity),
                        1.2,
                    );
                    self.draw_text(
                        false,
                        &truncate_str(&cat_status, 30),
                        content_x + 12.0,
                        content_y + 14.0,
                        12.5,
                        scale_alpha(palette.muted, opacity),
                    );

                    let ref_lbl = ui_label("refresh", "Refresh");
                    let ref_tw = measure_text_width(&self.font_ui, &ref_lbl, 12.0);
                    let btn_h = 30.0;
                    let btn_y = content_y + 7.0;
                    let ref_w = (ref_tw + 28.0).clamp(78.0, 140.0);
                    let ref_x = content_x + content_w - ref_w - 8.0;
                    let ref_cmd = "sys:refresh_catalog";
                    let ref_ht = self.hover_progress.get(ref_cmd).copied().unwrap_or(0.0);
                    self.draw_rounded_card(
                        ref_x,
                        btn_y,
                        ref_w,
                        btn_h,
                        15.0,
                        scale_alpha(lerp_rgba(palette.button_bg, palette.button_hover_bg, ref_ht), opacity),
                        scale_alpha(lerp_rgba(palette.border, palette.accent, ref_ht), opacity),
                        1.0 + 0.4 * ref_ht,
                    );
                    self.draw_text(
                        false,
                        &ref_lbl,
                        ref_x + ((ref_w - ref_tw) * 0.5).max(6.0),
                        btn_y + 8.0,
                        12.0,
                        scale_alpha(palette.text, opacity),
                    );
                    self.hit_rects.push(HitRect { x: ref_x, y: btn_y, w: ref_w, h: btn_h, command: ref_cmd.into() });

                    // Catalog items list below banner
                    let list_y = content_y + banner_h + 8.0;
                    let rem_h = (content_y + content_h - list_y).max(46.0);
                    let items = store
                        .get_value("_registry.catalog")
                        .and_then(|v| v.as_array().cloned())
                        .unwrap_or_default();
                    let item_h = 52.0;
                    let max_rows = (rem_h / (item_h + row_gap)).floor().max(1.0) as usize;
                    let scroll = self.list_scroll.min(items.len().saturating_sub(max_rows));

                    for (i, it) in items.iter().skip(scroll).take(max_rows).enumerate() {
                        let ry = list_y + (i as f32) * (item_h + row_gap);
                        let kind = it.get("kind").and_then(Value::as_str).unwrap_or("app");
                        let id = it.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = it.get("name").and_then(Value::as_str).unwrap_or(id);
                        let ver = it.get("version").and_then(Value::as_str).unwrap_or("1.0.0");
                        let status = it.get("status").and_then(Value::as_str).unwrap_or("INSTALL");
                        let notes = it
                            .get("release_notes")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .or_else(|| it.get("description").and_then(Value::as_str))
                            .unwrap_or("");

                        self.draw_rounded_card(
                            content_x,
                            ry,
                            content_w,
                            item_h,
                            self.manifest.style.button_radius.min(18.0),
                            scale_alpha(row_base_col, opacity),
                            scale_alpha(palette.border, opacity),
                            1.0,
                        );
                        let header = format!("[{}] {}  v{}", kind.to_uppercase(), name, ver);
                        self.draw_text(false, &truncate_str(&header, 32), content_x + 12.0, ry + 7.0, 14.0, scale_alpha(palette.text, opacity));
                        self.draw_text(false, &truncate_str(notes, 46), content_x + 12.0, ry + 28.0, 11.5, scale_alpha(palette.muted, opacity));

                        let inst_w = 88.0;
                        let inst_h = 30.0;
                        let inst_x = content_x + content_w - inst_w - 10.0;
                        let inst_y = ry + (item_h - inst_h) * 0.5;
                        let inst_fill = match status {
                            "UPDATE" => with_alpha(palette.accent, 210),
                            "INSTALLED" => with_alpha(palette.success, 140),
                            _ => palette.button_bg,
                        };
                        self.draw_rounded_card(inst_x, inst_y, inst_w, inst_h, 15.0, scale_alpha(inst_fill, opacity), scale_alpha(palette.border, opacity), 1.0);
                        let status_lbl = match status {
                            "UPDATE" => ui_label("update", "Update"),
                            "INSTALLED" => ui_label("installed", "Installed"),
                            _ => ui_label("install", "Install"),
                        };
                        let sw = measure_text_width(&self.font_ui, &status_lbl, 11.5);
                        self.draw_text(false, &status_lbl, inst_x + ((inst_w - sw) * 0.5).max(4.0), inst_y + 8.0, 11.5, scale_alpha(palette.text, opacity));
                        // INSTALLED stays tappable: it reinstalls the package, which repairs an install
                        // that an earlier, interrupted update left incomplete.
                        self.hit_rects.push(HitRect {
                            x: inst_x,
                            y: inst_y,
                            w: inst_w,
                            h: inst_h,
                            command: format!("sys:install_catalog:{kind}:{id}"),
                        });
                    }
                } else if self.active_settings_category == "APPS" && self.settings_app.is_none() {
                    let catalog_items = store
                        .get_value("_registry.catalog")
                        .and_then(|v| v.as_array().cloned())
                        .unwrap_or_default();
                    let widgets = store
                        .get_value("_registry.widgets")
                        .and_then(|v| v.as_array().cloned())
                        .unwrap_or_default();
                    let max_rows = (content_h / (row_h + row_gap)).floor().max(1.0) as usize;
                    let max_scroll = widgets.len().saturating_sub(max_rows);
                    let scroll = self.list_scroll.min(max_scroll);

                    for (i, it) in widgets.iter().skip(scroll).take(max_rows).enumerate() {
                        let ry = content_y + (i as f32) * (row_h + row_gap);
                        let rx = content_x;
                        let rw = content_w;
                        let wid = it.get("id").and_then(Value::as_str).unwrap_or("");
                        let wname = it.get("name").and_then(Value::as_str).unwrap_or(wid);
                        let enabled = it.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                        let favorite = it.get("favorite").and_then(Value::as_bool).unwrap_or(false);
                        let connected = store
                            .get_value(&format!("{wid}._connected"))
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let cmd = format!("sys:toggle_widget:{wid}");
                        let fav_cmd = format!("sys:toggle_favorite:{wid}");
                        // The row opens the app's own page (its settings and its update).
                        let open_cmd = format!("settings_app_open:{wid}");
                        let has_update = catalog_has_update(&catalog_items, wid);
                        let ht = self.hover_progress.get(&open_cmd).copied().unwrap_or(0.0);

                        self.draw_rounded_card(
                            rx,
                            ry,
                            rw,
                            row_h,
                            self.manifest.style.button_radius.min(row_h * 0.5),
                            scale_alpha(lerp_rgba(row_base_col, palette.button_hover_bg, ht), opacity),
                            scale_alpha(lerp_rgba(palette.border, palette.accent, ht), opacity),
                            1.0 + 0.4 * ht,
                        );
                        self.draw_text(false, &truncate_str(wname, 20), rx + 14.0, ry + 7.0, 15.0, scale_alpha(palette.text, opacity));
                        let mut status_line = if connected {
                            ui_label("connected", "Connected")
                        } else {
                            ui_label("offline", "Offline")
                        };
                        if has_update {
                            status_line.push_str("  •  ");
                            status_line.push_str(&ui_label("update_available", "Update available"));
                        }
                        let status_col = if has_update {
                            palette.accent
                        } else if connected {
                            palette.success
                        } else {
                            palette.muted
                        };
                        self.draw_text(false, &status_line, rx + 14.0, ry + 26.0, 10.5, scale_alpha(status_col, opacity));

                        // Favorite star pin button (left of ON/OFF toggle)
                        let fav_w = 36.0;
                        let fav_h = 28.0;
                        let pill_w = 54.0;
                        let pill_h = 28.0;
                        let pill_x = rx + rw - pill_w - 12.0;
                        let fav_x = pill_x - fav_w - 8.0;
                        let fav_y = ry + (row_h - fav_h) * 0.5;
                        let fav_ht = self.hover_progress.get(&fav_cmd).copied().unwrap_or(0.0);
                        let fav_fill = if favorite {
                            with_alpha(palette.accent, 140)
                        } else {
                            lerp_rgba(palette.surface, palette.button_hover_bg, fav_ht)
                        };
                        self.draw_rounded_card(
                            fav_x,
                            fav_y,
                            fav_w,
                            fav_h,
                            14.0,
                            scale_alpha(fav_fill, opacity),
                            scale_alpha(if favorite { palette.accent } else { palette.border }, opacity),
                            1.0,
                        );
                        self.draw_text(
                            false,
                            if favorite { "★" } else { "☆" },
                            fav_x + 10.0,
                            fav_y + 5.0,
                            16.0,
                            scale_alpha(if favorite { [255, 224, 102, 255] } else { palette.muted }, opacity),
                        );
                        self.hit_rects.push(HitRect {
                            x: fav_x,
                            y: fav_y,
                            w: fav_w,
                            h: fav_h,
                            command: fav_cmd,
                        });

                        let pill_y = ry + (row_h - pill_h) * 0.5;
                        let track_fill = if enabled { palette.success } else { [120, 128, 142, 130] };
                        self.draw_rounded_card(pill_x, pill_y, pill_w, pill_h, 14.0, scale_alpha(track_fill, opacity), [0, 0, 0, 0], 0.0);
                        let knob_cx = if enabled { pill_x + pill_w - 15.0 } else { pill_x + 15.0 };
                        self.draw_circle(knob_cx, pill_y + pill_h * 0.5, 11.5, scale_alpha([255, 255, 255, 248], opacity));

                        self.hit_rects.push(HitRect {
                            x: pill_x - 4.0,
                            y: ry,
                            w: pill_w + 16.0,
                            h: row_h,
                            command: cmd,
                        });
                        self.draw_text(false, "›", fav_x - 20.0, ry + (row_h - 22.0) * 0.5, 18.0, scale_alpha(palette.muted, opacity));
                        self.hit_rects.push(HitRect {
                            x: rx,
                            y: ry,
                            w: (fav_x - rx - 4.0).max(40.0),
                            h: row_h,
                            command: open_cmd,
                        });
                    }
                } else {
                    self.settings_dropdown_candidates.clear();
                    let app_page = if self.active_settings_category == "APPS" {
                        self.settings_app.clone()
                    } else {
                        None
                    };
                    let list_section = match &app_page {
                        Some(app_id) => format!("{APP_SECTION_PREFIX}{app_id}"),
                        None => self.active_settings_category.clone(),
                    };
                    let registry_widgets = store
                        .get_value("_registry.widgets")
                        .and_then(|v| v.as_array().cloned())
                        .unwrap_or_default();
                    let app_entry = app_page.as_deref().and_then(|app_id| {
                        registry_widgets
                            .iter()
                            .find(|w| w.get("id").and_then(Value::as_str) == Some(app_id))
                    });

                    // Whatever sits above the list: the header of an app's page, or the core updater.
                    let (content_y, content_h) = if let Some(app_id) = app_page.as_deref() {
                        let hdr_h = 38.0;
                        let btn_h = 28.0;
                        let btn_y = content_y + (hdr_h - btn_h) * 0.5;
                        let app_name = app_entry
                            .and_then(|w| w.get("name").and_then(Value::as_str))
                            .unwrap_or(app_id)
                            .to_string();

                        let back_cmd = "settings_app_close";
                        let back_lbl = format!("‹ {}", ui_label("back", "Back"));
                        let back_tw = measure_text_width(&self.font_ui, &back_lbl, 12.5);
                        let back_w = (back_tw + 26.0).max(72.0);
                        let back_ht = self.hover_progress.get(back_cmd).copied().unwrap_or(0.0);
                        self.draw_rounded_card(
                            content_x,
                            btn_y,
                            back_w,
                            btn_h,
                            btn_h * 0.5,
                            scale_alpha(lerp_rgba(palette.surface, palette.button_hover_bg, back_ht), opacity),
                            scale_alpha(lerp_rgba(palette.border, palette.accent, back_ht), opacity),
                            1.0 + 0.4 * back_ht,
                        );
                        self.draw_text(
                            false,
                            &back_lbl,
                            content_x + (back_w - back_tw) * 0.5,
                            btn_y + 7.0,
                            12.5,
                            scale_alpha(palette.text, opacity),
                        );
                        self.hit_rects.push(HitRect {
                            x: content_x,
                            y: btn_y,
                            w: back_w,
                            h: btn_h,
                            command: back_cmd.to_string(),
                        });
                        self.draw_text(
                            false,
                            &truncate_str(&app_name, 18),
                            content_x + back_w + 12.0,
                            content_y + 10.0,
                            15.5,
                            scale_alpha(palette.text, opacity),
                        );

                        let catalog_items = store
                            .get_value("_registry.catalog")
                            .and_then(|v| v.as_array().cloned())
                            .unwrap_or_default();
                        if catalog_has_update(&catalog_items, app_id) {
                            let upd_cmd = format!("sys:install_catalog:app:{app_id}");
                            let upd_lbl = ui_label("update", "Update");
                            let upd_tw = measure_text_width(&self.font_ui, &upd_lbl, 12.5);
                            let upd_w = (upd_tw + 28.0).max(76.0);
                            let upd_x = content_x + content_w - upd_w;
                            let upd_ht = self.hover_progress.get(&upd_cmd).copied().unwrap_or(0.0);
                            self.draw_rounded_card(
                                upd_x,
                                btn_y,
                                upd_w,
                                btn_h,
                                btn_h * 0.5,
                                scale_alpha(with_alpha(palette.accent, 190 + (40.0 * upd_ht) as u8), opacity),
                                scale_alpha(palette.accent, opacity),
                                1.0 + 0.4 * upd_ht,
                            );
                            self.draw_text(
                                false,
                                &upd_lbl,
                                upd_x + (upd_w - upd_tw) * 0.5,
                                btn_y + 7.0,
                                12.5,
                                scale_alpha(palette.text, opacity),
                            );
                            self.hit_rects.push(HitRect {
                                x: upd_x,
                                y: btn_y,
                                w: upd_w,
                                h: btn_h,
                                command: upd_cmd,
                            });
                        }
                        (content_y + hdr_h + 8.0, (content_h - hdr_h - 8.0).max(40.0))
                    } else if list_section == "SYSTEM" && self.settings_dropdown.is_none() {
                        let upd_status = store
                            .get_value("_updater.status")
                            .and_then(|v| v.as_str().map(|s| s.to_string()))
                            .unwrap_or_default();
                        let upd_avail = store
                            .get_value("_updater.available")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let release_notes = store
                            .get_value("_updater.release_notes")
                            .and_then(|v| v.as_str().map(|s| s.to_string()))
                            .unwrap_or_default();
                        let first_notes = release_notes
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .to_string();

                        let banner_h = if first_notes.is_empty() { 46.0 } else { 66.0 };
                        self.draw_rounded_card(
                            content_x,
                            content_y,
                            content_w,
                            banner_h,
                            self.manifest.style.button_radius.min(18.0),
                            scale_alpha(row_base_col, opacity),
                            scale_alpha(if upd_avail { palette.accent } else { palette.border }, opacity),
                            1.2,
                        );
                        self.draw_text(
                            false,
                            &truncate_str(&format!("WristRig  •  {upd_status}"), 36),
                            content_x + 12.0,
                            content_y + 14.0,
                            13.5,
                            scale_alpha(if upd_avail { palette.accent } else { palette.text }, opacity),
                        );
                        if !first_notes.is_empty() {
                            self.draw_text(
                                false,
                                &truncate_str(&first_notes, 54),
                                content_x + 12.0,
                                content_y + 40.0,
                                11.5,
                                scale_alpha(palette.muted, opacity),
                            );
                        }

                        let (chk_cmd, chk_lbl) = if upd_avail {
                            ("sys:apply_core_update", ui_label("update", "Update"))
                        } else {
                            ("sys:check_core_update", ui_label("check", "Check"))
                        };
                        let chk_tw = measure_text_width(&self.font_ui, &chk_lbl, 12.0);
                        let chk_w = (chk_tw + 28.0).max(72.0);
                        let chk_h = 30.0;
                        let chk_x = content_x + content_w - chk_w - 8.0;
                        let chk_y = content_y + 8.0;
                        let chk_ht = self.hover_progress.get(chk_cmd).copied().unwrap_or(0.0);
                        let chk_fill = if upd_avail {
                            with_alpha(palette.accent, 210)
                        } else {
                            lerp_rgba(palette.button_bg, palette.button_hover_bg, chk_ht)
                        };
                        self.draw_rounded_card(
                            chk_x,
                            chk_y,
                            chk_w,
                            chk_h,
                            15.0,
                            scale_alpha(chk_fill, opacity),
                            scale_alpha(palette.accent, opacity),
                            1.0 + 0.4 * chk_ht,
                        );
                        self.draw_text(
                            false,
                            &chk_lbl,
                            chk_x + (chk_w - chk_tw) * 0.5,
                            chk_y + 8.0,
                            12.0,
                            scale_alpha(palette.text, opacity),
                        );
                        self.hit_rects.push(HitRect {
                            x: chk_x,
                            y: chk_y,
                            w: chk_w,
                            h: chk_h,
                            command: chk_cmd.to_string(),
                        });
                        (content_y + banner_h + 8.0, (content_h - banner_h - 8.0).max(46.0))
                    } else {
                        (content_y, content_h)
                    };

                    if let Some((dd_label, dd_current, dd_options, _dd_prefix)) =
                        self.settings_dropdown.clone()
                    {
                        // Dropdown selection view inside SettingsPanel
                        let hdr_h = 38.0;
                        self.draw_rounded_card(
                            content_x,
                            content_y,
                            content_w,
                            hdr_h,
                            10.0,
                            scale_alpha(with_alpha(palette.accent, 42), opacity),
                            scale_alpha(palette.accent, opacity),
                            1.1,
                        );
                        self.draw_text(
                            false,
                            &truncate_str(&dd_label, 24),
                            content_x + 14.0,
                            content_y + 10.0,
                            15.5,
                            scale_alpha(palette.text, opacity),
                        );
                        let close_w = 88.0;
                        let close_h = 28.0;
                        let close_x = content_x + content_w - close_w - 8.0;
                        let close_y = content_y + (hdr_h - close_h) * 0.5;
                        let close_cmd = "settings_dropdown_close";
                        let close_ht = self.hover_progress.get(close_cmd).copied().unwrap_or(0.0);
                        self.draw_rounded_card(
                            close_x,
                            close_y,
                            close_w,
                            close_h,
                            close_h * 0.5,
                            scale_alpha(lerp_rgba(palette.surface, palette.button_hover_bg, close_ht), opacity),
                            scale_alpha(lerp_rgba(palette.border, palette.accent, close_ht), opacity),
                            1.0 + 0.4 * close_ht,
                        );
                        let close_lbl = format!("✕ {}", ui_label("back", "Back"));
                        let back_w = measure_text_width(&self.font_ui, &close_lbl, 12.5);
                        self.draw_text(
                            false,
                            &close_lbl,
                            close_x + (close_w - back_w) * 0.5,
                            close_y + 7.0,
                            12.5,
                            scale_alpha(palette.text, opacity),
                        );
                        self.hit_rects.push(HitRect {
                            x: close_x,
                            y: close_y,
                            w: close_w,
                            h: close_h,
                            command: close_cmd.to_string(),
                        });

                        let list_y = content_y + hdr_h + 8.0;
                        let list_h = (content_h - hdr_h - 8.0).max(40.0);
                        let opt_h = 42.0;
                        let opt_gap = 6.0;
                        let max_opts = (list_h / (opt_h + opt_gap)).floor().max(1.0) as usize;
                        let max_scroll = dd_options.len().saturating_sub(max_opts);
                        let scroll = self.list_scroll.min(max_scroll);

                        for (vi, (orig_idx, opt)) in dd_options
                            .iter()
                            .enumerate()
                            .skip(scroll)
                            .take(max_opts)
                            .enumerate()
                        {
                            let oy = list_y + (vi as f32) * (opt_h + opt_gap);
                            let pick_cmd = format!("settings_dropdown_pick:{orig_idx}");
                            let ht = self.hover_progress.get(&pick_cmd).copied().unwrap_or(0.0);
                            let is_selected = opt.eq_ignore_ascii_case(&dd_current)
                                || dd_current.to_lowercase().starts_with(&opt.to_lowercase());
                            let fill = if is_selected {
                                lerp_rgba(with_alpha(palette.accent, 72), palette.button_hover_bg, ht * 0.5)
                            } else {
                                lerp_rgba(row_base_col, palette.button_hover_bg, ht)
                            };
                            let border = if is_selected {
                                palette.accent
                            } else {
                                lerp_rgba(palette.border, palette.accent, ht)
                            };
                            self.draw_rounded_card(
                                content_x,
                                oy,
                                content_w,
                                opt_h,
                                self.manifest.style.button_radius.min(opt_h * 0.5),
                                scale_alpha(fill, opacity),
                                scale_alpha(border, opacity),
                                if is_selected { 1.5 } else { 1.0 + 0.4 * ht },
                            );
                            let prefix_mark = if is_selected { "✓  " } else { "    " };
                            self.draw_text(
                                false,
                                &truncate_str(&format!("{prefix_mark}{opt}"), 32),
                                content_x + 14.0,
                                oy + (opt_h - 16.0) * 0.5,
                                15.0,
                                scale_alpha(palette.text, opacity),
                            );
                            self.hit_rects.push(HitRect {
                                x: content_x,
                                y: oy,
                                w: content_w,
                                h: opt_h,
                                command: pick_cmd,
                            });
                        }
                    } else {
                        let filtered: Vec<&Value> = all_settings
                            .iter()
                            .filter(|it| {
                                it.get("section").and_then(Value::as_str) == Some(list_section.as_str())
                            })
                            .collect();
                        if filtered.is_empty() && app_page.is_some() {
                            // Settings of an app that is switched off are not published.
                            let app_enabled = app_entry
                                .and_then(|w| w.get("enabled").and_then(Value::as_bool))
                                .unwrap_or(false);
                            let msg = if app_enabled {
                                ui_label("no_settings", "This app has no settings.")
                            } else {
                                ui_label("app_off", "Turn the app on to change its settings.")
                            };
                            self.draw_text(
                                false,
                                &msg,
                                content_x + 12.0,
                                content_y + 14.0,
                                13.0,
                                scale_alpha(palette.muted, opacity),
                            );
                        }
                        let cols = if layout.as_deref() == Some("grid") && content_w >= 420.0 {
                            2usize
                        } else {
                            1usize
                        };
                        let max_rows = (content_h / (row_h + row_gap)).floor().max(1.0) as usize;
                        let per_view = max_rows * cols;
                        let max_scroll = filtered.len().saturating_sub(per_view);
                        let scroll = self.list_scroll.min(max_scroll);
                        let cell_w = if cols == 2 {
                            (content_w - row_gap) * 0.5
                        } else {
                            content_w
                        };

                        for (i, it) in filtered.iter().skip(scroll).take(per_view).enumerate() {
                            let col_i = i % cols;
                            let row_i = i / cols;
                            let ry = content_y + (row_i as f32) * (row_h + row_gap);
                            let rx = content_x + (col_i as f32) * (cell_w + row_gap);
                            let rw = cell_w;

                            let label = it.get("label").and_then(Value::as_str).unwrap_or("");
                            let value = it.get("value").and_then(Value::as_str).unwrap_or("--");
                            let control = it.get("control").and_then(Value::as_str).unwrap_or("cycle");
                            let options: Vec<String> = it
                                .get("options")
                                .and_then(Value::as_array)
                                .map(|arr| {
                                    arr.iter()
                                        .filter_map(Value::as_str)
                                        .map(str::to_string)
                                        .collect()
                                })
                                .unwrap_or_default();
                            let select_prefix = it
                                .get("select_cmd_prefix")
                                .and_then(Value::as_str)
                                .map(str::to_string);

                            self.draw_rounded_card(
                                rx,
                                ry,
                                rw,
                                row_h,
                                self.manifest.style.button_radius.min(row_h * 0.5),
                                scale_alpha(row_base_col, opacity),
                                scale_alpha(palette.border, opacity),
                                1.0,
                            );

                            let label_t = truncate_str(label, if cols == 2 { 13 } else { 22 });
                            let label_x = rx + 12.0;
                            let label_y = ry + (row_h - 16.0) * 0.5;
                            let label_size = if cols == 2 { 13.5 } else { 15.5 };
                            let text_color = scale_alpha(palette.text, opacity);

                            if control == "step" {
                                let btn_w = 42.0_f32.min(rw * 0.25);
                                let btn_h = 32.0;
                                let btn_y = ry + (row_h - btn_h) * 0.5;
                                let inc_x = rx + rw - btn_w - 8.0;
                                let val_w = 74.0_f32.min(rw * 0.22);
                                let val_x = inc_x - val_w - 4.0;
                                let mut dec_x = val_x - btn_w - 4.0;
                                let mut preview_text = None;
                                let slider: Option<SettingSlider> = it.get("slider")
                                    .and_then(|data| serde::Deserialize::deserialize(data).ok());
                                if let Some(slider) = slider.filter(|s| s.range.is_valid()) {
                                    let track_pad = SLIDER_KNOB_RADIUS + 4.0;
                                    let min_track_w = 36.0;
                                    let label_budget = val_x - label_x - btn_w - 6.0
                                        - 2.0 * track_pad - min_track_w;
                                    let label_w = measure_text_width(&self.font_ui, &label_t, label_size)
                                        .min(rw * 0.38);
                                    if label_budget >= label_w.min(52.0) {
                                        dec_x = label_x + label_w.min(label_budget) + 6.0;
                                        let track_x = dec_x + btn_w + track_pad;
                                        let track_w = val_x - track_pad - track_x;
                                        let preview = self.active_slider.as_ref()
                                            .filter(|active| active.hit.on_change == slider.on_change)
                                            .and_then(|active| active.preview);
                                        let current = preview.unwrap_or(slider.current);
                                        let frac = ((current - slider.range.min)
                                            / (slider.range.max - slider.range.min))
                                            .clamp(0.0, 1.0) as f32;
                                        preview_text = preview.map(|v| slider.format_value(v));
                                        self.draw_slider_track(
                                            track_x, ry, track_w, row_h, frac, palette.accent, opacity,
                                        );
                                        self.slider_rects.push(SliderHitRect {
                                            x: track_x,
                                            y: ry,
                                            w: track_w,
                                            h: row_h,
                                            range: SliderRange::Setting(slider.range),
                                            preview_cmd: slider.preview_cmd,
                                            on_change: slider.on_change,
                                        });
                                    }
                                }

                                let label = fit_text_width(
                                    &self.font_ui, &label_t, label_size, dec_x - label_x - 6.0,
                                );
                                self.draw_text(false, &label, label_x, label_y, label_size, text_color);
                                let value = fit_text_width(
                                    &self.font_mono, preview_text.as_deref().unwrap_or(value),
                                    13.5, val_w - 4.0,
                                );
                                let vw = measure_text_width(&self.font_mono, &value, 13.5);
                                self.draw_text(
                                    true,
                                    &value,
                                    val_x + ((val_w - vw) * 0.5).max(0.0),
                                    ry + (row_h - 13.5) * 0.5,
                                    13.5,
                                    text_color,
                                );

                                for (key, symbol, bx) in [("dec_cmd", "-", dec_x), ("inc_cmd", "+", inc_x)] {
                                    let Some(cmd) = it.get(key).and_then(Value::as_str) else { continue };
                                    let ht = self.hover_progress.get(cmd).copied().unwrap_or(0.0);
                                    self.draw_rounded_card(
                                        bx,
                                        btn_y,
                                        btn_w,
                                        btn_h,
                                        btn_h * 0.5,
                                        scale_alpha(lerp_rgba(palette.surface, palette.button_hover_bg, ht), opacity),
                                        scale_alpha(lerp_rgba(palette.border, palette.accent, ht), opacity),
                                        1.0 + 0.4 * ht,
                                    );
                                    let sw = measure_text_width(&self.font_ui, symbol, 18.0);
                                    self.draw_text(false, symbol, bx + (btn_w - sw) * 0.5, btn_y + 6.0, 18.0, text_color);
                                    self.hit_rects.push(HitRect {
                                        x: bx,
                                        y: btn_y,
                                        w: btn_w,
                                        h: btn_h,
                                        command: cmd.to_string(),
                                    });
                                }
                                continue;
                            }

                            self.draw_text(false, &label_t, label_x, label_y, label_size, text_color);
                            if !options.is_empty() && select_prefix.is_some() {
                                let cand_idx = self.settings_dropdown_candidates.len();
                                self.settings_dropdown_candidates.push((
                                    label.to_string(),
                                    value.to_string(),
                                    options,
                                    select_prefix.unwrap_or_default(),
                                ));
                                let open_cmd = format!("settings_dropdown_open:{cand_idx}");
                                let pill_w = 172.0_f32.min((rw * 0.52).max(110.0));
                                let pill_h = 32.0;
                                let pill_x = rx + rw - pill_w - 8.0;
                                let pill_y = ry + (row_h - pill_h) * 0.5;
                                let ht = self.hover_progress.get(&open_cmd).copied().unwrap_or(0.0);
                                self.draw_rounded_card(
                                    pill_x,
                                    pill_y,
                                    pill_w,
                                    pill_h,
                                    10.0,
                                    scale_alpha(lerp_rgba(palette.surface, palette.button_hover_bg, ht), opacity),
                                    scale_alpha(lerp_rgba(palette.border, palette.accent, ht), opacity),
                                    1.1 + 0.4 * ht,
                                );
                                let val_t = truncate_str(value, 14);
                                self.draw_text(
                                    true,
                                    &val_t,
                                    pill_x + 12.0,
                                    pill_y + 9.0,
                                    13.0,
                                    scale_alpha(palette.text, opacity),
                                );
                                self.draw_text(
                                    false,
                                    "▾",
                                    pill_x + pill_w - 20.0,
                                    pill_y + 7.0,
                                    14.0,
                                    scale_alpha(palette.muted, opacity),
                                );
                                self.hit_rects.push(HitRect {
                                    x: pill_x,
                                    y: pill_y,
                                    w: pill_w,
                                    h: pill_h,
                                    command: open_cmd,
                                });
                            } else if control == "confirm" {
                                // Restart / quit: the first tap arms the row, the second one runs it.
                                if let Some(cmd) = it.get("action_cmd").and_then(Value::as_str) {
                                    let pill_h = 32.0;
                                    let pill_y = ry + (row_h - pill_h) * 0.5;
                                    let armed = self.settings_confirm.as_deref() == Some(cmd);
                                    let go_w = if armed { 104.0 } else { 156.0_f32.min(rw * 0.6) };
                                    let go_x = rx + rw - go_w - 8.0;
                                    let go_cmd = if armed {
                                        cmd.to_string()
                                    } else {
                                        format!("settings_confirm_ask:{cmd}")
                                    };
                                    let ht = self.hover_progress.get(&go_cmd).copied().unwrap_or(0.0);
                                    let (go_fill, go_border) = if armed {
                                        (with_alpha(palette.danger, 170 + (60.0 * ht) as u8), palette.danger)
                                    } else {
                                        (
                                            lerp_rgba(palette.surface, palette.button_hover_bg, ht),
                                            lerp_rgba(palette.border, palette.accent, ht),
                                        )
                                    };
                                    self.draw_rounded_card(
                                        go_x,
                                        pill_y,
                                        go_w,
                                        pill_h,
                                        pill_h * 0.5,
                                        scale_alpha(go_fill, opacity),
                                        scale_alpha(go_border, opacity),
                                        1.1 + 0.4 * ht,
                                    );
                                    let go_lbl = if armed {
                                        format!("{}?", truncate_str(value, 10))
                                    } else {
                                        truncate_str(value, 16)
                                    };
                                    let gw = measure_text_width(&self.font_ui, &go_lbl, 13.0);
                                    self.draw_text(
                                        false,
                                        &go_lbl,
                                        go_x + ((go_w - gw) * 0.5).max(8.0),
                                        pill_y + 8.0,
                                        13.0,
                                        scale_alpha(palette.text, opacity),
                                    );
                                    self.hit_rects.push(HitRect {
                                        x: go_x,
                                        y: pill_y,
                                        w: go_w,
                                        h: pill_h,
                                        command: go_cmd,
                                    });

                                    if armed {
                                        // Narrow cells (two-column layouts) only have room for a mark.
                                        let cancel_lbl = if rw < 320.0 {
                                            "✕".to_string()
                                        } else {
                                            ui_label("cancel", "Cancel")
                                        };
                                        let cw = measure_text_width(&self.font_ui, &cancel_lbl, 13.0);
                                        let cancel_w = (cw + 26.0).max(38.0);
                                        let cancel_x = go_x - cancel_w - 6.0;
                                        let cancel_cmd = "settings_confirm_cancel";
                                        let cht = self.hover_progress.get(cancel_cmd).copied().unwrap_or(0.0);
                                        self.draw_rounded_card(
                                            cancel_x,
                                            pill_y,
                                            cancel_w,
                                            pill_h,
                                            pill_h * 0.5,
                                            scale_alpha(lerp_rgba(palette.surface, palette.button_hover_bg, cht), opacity),
                                            scale_alpha(lerp_rgba(palette.border, palette.accent, cht), opacity),
                                            1.1 + 0.4 * cht,
                                        );
                                        self.draw_text(
                                            false,
                                            &cancel_lbl,
                                            cancel_x + (cancel_w - cw) * 0.5,
                                            pill_y + 8.0,
                                            13.0,
                                            scale_alpha(palette.text, opacity),
                                        );
                                        self.hit_rects.push(HitRect {
                                            x: cancel_x,
                                            y: pill_y,
                                            w: cancel_w,
                                            h: pill_h,
                                            command: cancel_cmd.to_string(),
                                        });
                                    }
                                }
                            } else if let Some(cmd) = it.get("action_cmd").and_then(Value::as_str) {
                                let pill_w = 156.0;
                                let pill_h = 32.0;
                                let pill_x = rx + rw - pill_w - 8.0;
                                let pill_y = ry + (row_h - pill_h) * 0.5;
                                let ht = self.hover_progress.get(cmd).copied().unwrap_or(0.0);
                                self.draw_rounded_card(
                                    pill_x,
                                    pill_y,
                                    pill_w,
                                    pill_h,
                                    pill_h * 0.5,
                                    scale_alpha(lerp_rgba(palette.surface, palette.button_hover_bg, ht), opacity),
                                    scale_alpha(lerp_rgba(palette.border, palette.accent, ht), opacity),
                                    1.1 + 0.4 * ht,
                                );
                                let val_t = truncate_str(value, 16);
                                let vw = measure_text_width(&self.font_mono, &val_t, 13.0);
                                self.draw_text(
                                    true,
                                    &val_t,
                                    pill_x + ((pill_w - vw) * 0.5).max(8.0),
                                    pill_y + 9.0,
                                    13.0,
                                    scale_alpha(palette.text, opacity),
                                );
                                self.hit_rects.push(HitRect {
                                    x: pill_x,
                                    y: pill_y,
                                    w: pill_w,
                                    h: pill_h,
                                    command: cmd.to_string(),
                                });
                            }
                        }
                    }
                }
            }
            SkinNode::Surface {
                shm_name,
                widget_id,
                target,
                empty_text,
                ..
            } => {
                self.surface_names.push(shm_name.clone());
                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    14.0,
                    scale_alpha([10, 14, 22, 235], opacity),
                    scale_alpha(palette.border, opacity),
                    1.2,
                );
                let pad = 4.0;
                let inner_x = x + pad;
                let inner_y = y + pad;
                let inner_w = (w - pad * 2.0).max(16.0);
                let inner_h = (h - pad * 2.0).max(16.0);

                let drawn_rect = self.surfaces.with_frame(shm_name, |fw, fh, rgba| {
                    let src_aspect = fw as f32 / fh.max(1) as f32;
                    let dst_aspect = inner_w / inner_h;
                    let (draw_w, draw_h) = if src_aspect > dst_aspect {
                        (inner_w, inner_w / src_aspect)
                    } else {
                        (inner_h * src_aspect, inner_h)
                    };
                    let draw_x = inner_x + (inner_w - draw_w) * 0.5;
                    let draw_y = inner_y + (inner_h - draw_h) * 0.5;

                    blit_rgba_scaled(
                        &mut self.pixmap,
                        rgba,
                        fw,
                        fh,
                        draw_x,
                        draw_y,
                        draw_w,
                        draw_h,
                        opacity,
                    );
                    (draw_x, draw_y, draw_w, draw_h)
                });

                if let Some((draw_x, draw_y, draw_w, draw_h)) = drawn_rect {
                    if let Some(wid) = widget_id {
                        self.surface_rects.push(SurfaceHitRect {
                            x: draw_x,
                            y: draw_y,
                            w: draw_w,
                            h: draw_h,
                            widget_id: wid.clone(),
                            target: target.clone().unwrap_or_else(|| shm_name.clone()),
                        });
                    }
                } else {
                    let msg = empty_text
                        .as_deref()
                        .unwrap_or("Waiting for video/window stream...");
                    let tw = measure_text_width(&self.font_ui, msg, 15.0);
                    self.draw_text(false,
                        msg,
                        x + ((w - tw) * 0.5).max(12.0),
                        y + (h - 18.0) * 0.5,
                        15.0,
                        scale_alpha(palette.muted, opacity),
                    );
                }
            }
            SkinNode::Badge {
                text, color, dot, ..
            } => {
                let expanded = store.render_template(text);
                let col = resolve_color(color.as_deref().unwrap_or("accent"), palette);
                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    h * 0.5,
                    scale_alpha(with_alpha(col, 42), opacity),
                    scale_alpha(with_alpha(col, 170), opacity),
                    1.1,
                );
                let mut tx = x + 10.0;
                if *dot {
                    self.draw_circle(x + 12.0, y + h * 0.5, 4.0, scale_alpha(col, opacity));
                    tx = x + 22.0;
                }
                let tw = measure_text_width(&self.font_ui, &expanded, 12.0);
                let draw_x = if *dot {
                    tx
                } else {
                    x + ((w - tw) * 0.5).max(6.0)
                };
                self.draw_text(
                    false,
                    &expanded,
                    draw_x,
                    y + (h - 13.0) * 0.5,
                    12.0,
                    scale_alpha(palette.text, opacity),
                );
            }
            SkinNode::Line { dir, color, thickness, glow, glow_radius, cap, .. } => {
                if self.gpu_mode {
                    let rgba = scale_alpha(resolve_color(color.as_deref().unwrap_or("accent"), palette), opacity);
                    let (x1, y1, x2, y2) = match dir.as_deref() {
                        Some("v") => (x + w * 0.5, y, x + w * 0.5, y + h),
                        Some("down") => (x, y, x + w, y + h),
                        Some("up") => (x, y + h, x + w, y),
                        _ => (x, y + h * 0.5, x + w, y + h * 0.5),
                    };
                    let line = |rgba| UiDrawCmd::Line {
                        x1, y1, x2, y2, width: *thickness, round: cap.as_deref() == Some("round"), rgba,
                    };
                    if let Some(g) = glow {
                        let ink = scale_alpha(resolve_color(g, palette), opacity);
                        if ink[3] > 0 {
                            let reach = glow_radius.unwrap_or(thickness * 3.0);
                            self.push_glow(line(ink), reach, y1.max(y2) + thickness * 0.5, max_bottom);
                        }
                    }
                    self.draw_cmds.push(line(rgba));
                }
            }
            SkinNode::Arc { start, sweep, color, thickness, glow, glow_radius, cap, .. } => {
                if self.gpu_mode {
                    let rgba = scale_alpha(resolve_color(color.as_deref().unwrap_or("accent"), palette), opacity);
                    let arc = |rgba| UiDrawCmd::Arc {
                        cx: x + w * 0.5, cy: y + h * 0.5,
                        r: (w.min(h) * 0.5 - thickness * 0.5).max(1.0),
                        thickness: *thickness, start_deg: *start, sweep_deg: *sweep,
                        round: cap.as_deref() == Some("round"), rgba,
                    };
                    if let Some(g) = glow {
                        let ink = scale_alpha(resolve_color(g, palette), opacity);
                        if ink[3] > 0 {
                            let reach = glow_radius.unwrap_or(thickness * 3.0);
                            self.push_glow(arc(ink), reach, y + h * 0.5 + w.min(h) * 0.5, max_bottom);
                        }
                    }
                    self.draw_cmds.push(arc(rgba));
                }
            }
            SkinNode::Divider {
                orientation,
                label,
                color,
                ..
            } => {
                let col = scale_alpha(
                    color
                        .as_deref()
                        .map(|c| resolve_color(c, palette))
                        .unwrap_or(palette.border),
                    opacity,
                );
                if orientation.as_deref() == Some("vertical") {
                    self.draw_rounded_card(x + w * 0.5 - 0.5, y + 2.0, 1.2, (h - 4.0).max(2.0), 0.5, col, [0, 0, 0, 0], 0.0);
                } else if let Some(lbl) = label {
                    let expanded = store.render_template(lbl);
                    let tw = measure_text_width(&self.font_ui, &expanded, 11.5);
                    let cy = y + h * 0.5;
                    let side_w = ((w - tw - 18.0) * 0.5).max(4.0);
                    self.draw_rounded_card(x, cy - 0.5, side_w, 1.2, 0.5, col, [0, 0, 0, 0], 0.0);
                    self.draw_text(
                        false,
                        &expanded,
                        x + side_w + 9.0,
                        y + (h - 12.5) * 0.5,
                        11.5,
                        scale_alpha(palette.muted, opacity),
                    );
                    self.draw_rounded_card(x + side_w + tw + 18.0, cy - 0.5, side_w, 1.2, 0.5, col, [0, 0, 0, 0], 0.0);
                } else {
                    self.draw_rounded_card(x, y + h * 0.5 - 0.5, w, 1.2, 0.5, col, [0, 0, 0, 0], 0.0);
                }
            }
            SkinNode::Switch {
                label,
                value_key,
                on_click,
                ..
            } => {
                let on = store
                    .get_value(value_key)
                    .map(value_is_truthy)
                    .unwrap_or(false);
                let ht = self.hover_progress.get(on_click).copied().unwrap_or(0.0);
                let track_w = 50.0;
                let track_h = 26.0;
                let track_x = x + w - track_w - 4.0;
                let track_y = y + (h - track_h) * 0.5;
                if let Some(lbl) = label {
                    let expanded = store.render_template(lbl);
                    self.draw_text(
                        false,
                        &expanded,
                        x + 6.0,
                        y + (h - 15.0) * 0.5,
                        14.5,
                        scale_alpha(palette.text, opacity),
                    );
                }
                let track_fill = if on {
                    palette.accent
                } else {
                    lerp_rgba([120, 130, 148, 135], palette.button_hover_bg, ht)
                };
                self.draw_rounded_card(
                    track_x,
                    track_y,
                    track_w,
                    track_h,
                    track_h * 0.5,
                    scale_alpha(track_fill, opacity),
                    scale_alpha(lerp_rgba(palette.border, palette.accent, ht), opacity),
                    1.0,
                );
                let knob_cx = if on {
                    track_x + track_w - 13.0
                } else {
                    track_x + 13.0
                };
                self.draw_circle(
                    knob_cx,
                    track_y + track_h * 0.5,
                    10.0,
                    scale_alpha([255, 255, 255, 248], opacity),
                );
                self.hit_rects.push(HitRect {
                    x,
                    y,
                    w,
                    h,
                    command: on_click.clone(),
                });
            }
            SkinNode::Tabs { items, style, .. } => {
                if !items.is_empty() {
                    let is_underline = style.as_deref() == Some("underline");
                    let gap = 6.0;
                    let n = items.len() as f32;
                    let pad = if is_underline { 0.0 } else { 4.0 };
                    if !is_underline {
                        self.draw_rounded_card(
                            x,
                            y,
                            w,
                            h,
                            h * 0.5,
                            scale_alpha(palette.surface, opacity),
                            scale_alpha(palette.border, opacity),
                            1.0,
                        );
                    }
                    let inner_w = (w - pad * 2.0 - gap * (n - 1.0)).max(16.0);
                    let tab_w = inner_w / n;
                    let tab_h = (h - pad * 2.0).max(20.0);
                    for (i, tab) in items.iter().enumerate() {
                        let tx = x + pad + (i as f32) * (tab_w + gap);
                        let ty = y + pad;
                        let is_active = tab.state.as_deref() == Some(self.active_state.as_str());
                        let cmd = tab
                            .on_click
                            .clone()
                            .or_else(|| tab.state.as_ref().map(|s| format!("set_state:{s}")))
                            .unwrap_or_default();
                        let ht = self.hover_progress.get(&cmd).copied().unwrap_or(0.0);
                        if is_underline {
                            if is_active {
                                self.draw_rounded_card(
                                    tx + 6.0,
                                    ty + tab_h - 3.0,
                                    (tab_w - 12.0).max(8.0),
                                    3.0,
                                    1.5,
                                    scale_alpha(palette.accent, opacity),
                                    [0, 0, 0, 0],
                                    0.0,
                                );
                            }
                        } else if is_active || ht > 0.01 {
                            let fill = if is_active {
                                with_alpha(palette.accent, 210)
                            } else {
                                with_alpha(palette.button_hover_bg, (ht * 160.0) as u8)
                            };
                            self.draw_rounded_card(
                                tx,
                                ty,
                                tab_w,
                                tab_h,
                                tab_h * 0.5,
                                scale_alpha(fill, opacity),
                                [0, 0, 0, 0],
                                0.0,
                            );
                        }
                        let lbl = store.render_template(&tab.label);
                        let tw = measure_text_width(&self.font_ui, &lbl, 13.5);
                        self.draw_text(
                            false,
                            &lbl,
                            tx + ((tab_w - tw) * 0.5).max(4.0),
                            ty + (tab_h - 14.5) * 0.5,
                            13.5,
                            scale_alpha(if is_active { palette.text } else { palette.muted }, opacity),
                        );
                        if !cmd.is_empty() {
                            self.hit_rects.push(HitRect {
                                x: tx,
                                y: ty,
                                w: tab_w,
                                h: tab_h,
                                command: cmd,
                            });
                        }
                    }
                }
            }
            SkinNode::Slider {
                value_key,
                min,
                max,
                label,
                color,
                on_change,
                ..
            } => {
                let raw = store.get_f32(value_key).unwrap_or(*min);
                let span = (*max - *min).max(0.0001);
                let frac = ((raw - *min) / span).clamp(0.0, 1.0);
                let col = resolve_color(color.as_deref().unwrap_or("accent"), palette);
                let label_w = if let Some(lbl) = label {
                    let expanded = store.render_template(lbl);
                    self.draw_text(
                        false,
                        &expanded,
                        x + 4.0,
                        y + (h - 14.0) * 0.5,
                        13.5,
                        scale_alpha(palette.text, opacity),
                    );
                    (measure_text_width(&self.font_ui, &expanded, 13.5) + 16.0).min(w * 0.42)
                } else {
                    0.0
                };
                let val_txt = format!("{:.0}", raw);
                let val_w = 42.0;
                let track_x = x + label_w + 6.0;
                let track_w = (w - label_w - val_w - 14.0).max(40.0);
                self.draw_slider_track(track_x, y, track_w, h, frac, col, opacity);
                self.draw_text(
                    true,
                    &val_txt,
                    x + w - val_w + 4.0,
                    y + (h - 13.0) * 0.5,
                    12.5,
                    scale_alpha(palette.muted, opacity),
                );
                self.slider_rects.push(SliderHitRect {
                    x: track_x - 8.0,
                    y,
                    w: track_w + 16.0,
                    h,
                    range: SliderRange::Continuous { min: *min, max: *max },
                    preview_cmd: None,
                    on_change: on_change.clone(),
                });
            }
            SkinNode::Dropdown {
                label,
                value_key,
                options,
                items_key,
                on_select,
                ..
            } => {
                let current_val = store
                    .get_value(value_key)
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(|| "--".to_string());
                let resolved_opts: Vec<String> = if !options.is_empty() {
                    options.clone()
                } else if let Some(ik) = items_key {
                    store
                        .get_value(ik)
                        .and_then(|v| v.as_array().cloned())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|it| {
                                    it.as_str()
                                        .map(str::to_string)
                                        .or_else(|| it.get("title").and_then(Value::as_str).map(str::to_string))
                                        .or_else(|| it.get("label").and_then(Value::as_str).map(str::to_string))
                                })
                                .collect()
                        })
                        .unwrap_or_default()
                } else {
                    Vec::new()
                };
                let cand_idx = self.node_dropdown_candidates.len();
                let dd_title = label
                    .as_deref()
                    .map(|l| store.render_template(l))
                    .unwrap_or_else(|| "Select".to_string());
                self.node_dropdown_candidates.push((
                    x,
                    y + h,
                    w,
                    dd_title,
                    current_val.clone(),
                    resolved_opts,
                    on_select.clone(),
                ));
                let open_cmd = format!("node_dropdown_open:{cand_idx}");
                let ht = self.hover_progress.get(&open_cmd).copied().unwrap_or(0.0);
                self.draw_rounded_card(
                    x,
                    y,
                    w,
                    h,
                    10.0,
                    scale_alpha(lerp_rgba(palette.surface, palette.button_hover_bg, ht), opacity),
                    scale_alpha(lerp_rgba(palette.border, palette.accent, ht), opacity),
                    1.1 + 0.4 * ht,
                );
                let disp = truncate_str(&current_val, ((w / 10.0) as usize).max(8));
                self.draw_text(
                    false,
                    &disp,
                    x + 12.0,
                    y + (h - 14.5) * 0.5,
                    14.0,
                    scale_alpha(palette.text, opacity),
                );
                self.draw_text(
                    false,
                    "▾",
                    x + w - 22.0,
                    y + (h - 15.0) * 0.5,
                    14.5,
                    scale_alpha(palette.muted, opacity),
                );
                self.hit_rects.push(HitRect {
                    x,
                    y,
                    w,
                    h,
                    command: open_cmd,
                });
            }
        }
        if additive && !matches!(item.node, SkinNode::Row { .. } | SkinNode::Col { .. }) {
            self.draw_cmds.push(UiDrawCmd::SetAdditive(false));
        }
    }

    fn hit_test(&self, x: f32, y: f32) -> Option<&HitRect> {
        self.hit_rects
            .iter()
            .rev()
            .find(|r| x >= r.x && x <= r.x + r.w && y >= r.y && y <= r.y + r.h)
    }

    /// Draw an app/widget icon with full Theme ownership:
    /// 1. Optional theme badge container (`icon_style`: `"soft"` / `"circle"` / `"squircle"`).
    /// 2. Theme override in `manifest.icons[app_id | icon_name]` (PNG path or custom glyph).
    /// 3. Auto-discovered `themes/<theme>/icons/<app_id>.png`.
    /// 4. App's bundled `icon.png` (`app_icon_path`).
    /// 5. Fallback vector icon tinted with `manifest.icon_color` (or `default_tint`).
    #[allow(clippy::too_many_arguments)]
    fn draw_themed_icon(
        &mut self,
        app_id: &str,
        fallback_name: &str,
        app_icon_path: Option<&str>,
        x: f32,
        y: f32,
        size: f32,
        default_tint: [u8; 4],
        palette: &Palette,
        opacity: f32,
    ) {
        let tint = self
            .manifest
            .icon_color
            .as_deref()
            .map(|c| resolve_color(c, palette))
            .unwrap_or(default_tint);

        let mut pad = 0.0_f32;
        match self.manifest.icon_style.as_deref() {
            Some("soft") | Some("squircle") => {
                pad = 4.0;
                self.draw_rounded_card(
                    x - pad,
                    y - pad,
                    size + pad * 2.0,
                    size + pad * 2.0,
                    (size + pad * 2.0) * 0.28,
                    scale_alpha(with_alpha(tint, 34), opacity),
                    scale_alpha(with_alpha(tint, 90), opacity),
                    1.0,
                );
            }
            Some("circle") => {
                pad = 4.0;
                let r = (size + pad * 2.0) * 0.5;
                self.draw_rounded_card(
                    x - pad,
                    y - pad,
                    size + pad * 2.0,
                    size + pad * 2.0,
                    r,
                    scale_alpha(with_alpha(tint, 34), opacity),
                    scale_alpha(with_alpha(tint, 90), opacity),
                    1.0,
                );
            }
            _ => {}
        }
        let _ = pad;

        // 1. Explicit theme `icons` override map
        if let Some(ov) = self
            .manifest
            .icons
            .get(app_id)
            .or_else(|| self.manifest.icons.get(fallback_name))
            .cloned()
        {
            let lower = ov.to_ascii_lowercase();
            if lower.ends_with(".png") || lower.ends_with(".jpg") || lower.ends_with(".webp") {
                let resolved = self
                    .theme_dir
                    .as_ref()
                    .map(|d| d.join(&ov).to_string_lossy().to_string())
                    .unwrap_or(ov);
                if self.gpu_mode {
                    self.draw_cmds.push(UiDrawCmd::Image {
                        path: resolved,
                        x,
                        y,
                        w: size,
                        h: size,
                        opacity,
                        fit: ImageFit::Stretch,
                    tint: None,
                    radius: 0.0,
                    });
                }
                return;
            } else {
                let fsz = (size * 0.72).clamp(11.0, 22.0);
                let tw = measure_text_width(&self.font_ui, &ov, fsz);
                self.draw_text(
                    false,
                    &ov,
                    x + (size - tw) * 0.5,
                    y + (size - fsz) * 0.45,
                    fsz,
                    scale_alpha(tint, opacity),
                );
                return;
            }
        }

        // 2. Auto-discovered theme icon file: `themes/<theme>/icons/<app_id>.png`
        if let Some(ref tdir) = self.theme_dir {
            let candidate = tdir.join("icons").join(format!("{app_id}.png"));
            if candidate.is_file() {
                if self.gpu_mode {
                    self.draw_cmds.push(UiDrawCmd::Image {
                        path: candidate.to_string_lossy().to_string(),
                        x,
                        y,
                        w: size,
                        h: size,
                        opacity,
                        fit: ImageFit::Stretch,
                    tint: None,
                    radius: 0.0,
                    });
                }
                return;
            }
        }

        // 3. App-bundled icon.png
        if let Some(ipath) = app_icon_path {
            if self.gpu_mode {
                self.draw_cmds.push(UiDrawCmd::Image {
                    path: ipath.to_string(),
                    x,
                    y,
                    w: size,
                    h: size,
                    opacity,
                    fit: ImageFit::Stretch,
                    tint: None,
                    radius: 0.0,
                });
            }
            return;
        }

        // 4. Built-in vector fallback tinted by theme
        if self.gpu_mode {
            self.draw_cmds.push(UiDrawCmd::Icon {
                name: fallback_name.to_string(),
                x,
                y: y + 1.0,
                size: (size - 4.0).max(14.0),
                rgba: scale_alpha(tint, opacity),
            });
        }
    }

    fn resolve_palette(&self) -> Palette {
        Palette::new(&self.manifest.style, self.manifest.themes.get(&self.active_theme), &self.window_palette)
    }

    /// Draw a filled circle via GPU command list or CPU pixmap fallback.
    fn draw_circle(&mut self, cx: f32, cy: f32, r: f32, fill_rgba: [u8; 4]) {
        if self.gpu_mode {
            self.draw_cmds.push(UiDrawCmd::Circle {
                cx,
                cy,
                r,
                fill_rgba,
            });
            return;
        }
        if let Some(path) = PathBuilder::from_circle(cx, cy, r) {
            let mut p = Paint::default();
            p.anti_alias = true;
            p.set_color_rgba8(fill_rgba[0], fill_rgba[1], fill_rgba[2], fill_rgba[3]);
            self.pixmap
                .fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
        }
    }

    /// Draw text via GPU DirectWrite command list or CPU ab_glyph fallback.
    fn draw_slider_track(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        frac: f32,
        color: [u8; 4],
        opacity: f32,
    ) {
        let track_y = y + (h - 8.0) * 0.5;
        self.draw_rounded_card(
            x, track_y, w, 8.0, 4.0,
            scale_alpha([148, 163, 184, 70], opacity), [0, 0, 0, 0], 0.0,
        );
        self.draw_rounded_card(
            x, track_y, (w * frac).max(8.0), 8.0, 4.0,
            scale_alpha(color, opacity), [0, 0, 0, 0], 0.0,
        );
        // A coloured rim keeps the white knob visible on light themes.
        self.draw_circle(x + w * frac, y + h * 0.5, SLIDER_KNOB_RADIUS, scale_alpha(color, opacity));
        self.draw_circle(
            x + w * frac, y + h * 0.5, SLIDER_KNOB_RADIUS - 2.5,
            scale_alpha([255, 255, 255, 248], opacity),
        );
    }

    fn push_glow(&mut self, source: UiDrawCmd, radius: f32, source_bottom: f32, max_bottom: &mut f32) {
        let radius = radius.min(96.0);
        if radius > 0.0 {
            // SteamVR crops the texture to the panel's animated content height.
            *max_bottom = max_bottom.max(source_bottom + radius);
            self.draw_cmds.push(UiDrawCmd::Glow { source: Box::new(source), radius });
        }
    }

    fn shape_theme_text(&self, name: Option<&str>, text: &str, size: f32, style: impl Into<TextStyle>) -> Option<TextLayout> {
        let style = style.into();
        #[cfg(windows)]
        if self.gpu_mode {
            let custom = name.and_then(|n| self.theme_fonts.get(n));
            if custom.is_some() || style.needs_layout() {
                return fonts::layout(custom, name == Some("mono"), text, size, style).ok();
            }
        }
        None
    }

    fn measure_theme_text(&self, name: Option<&str>, text: &str, size: f32, style: impl Into<TextStyle>) -> (f32, Option<TextLayout>) {
        let style = style.into();
        let spacing = style.spacing;
        if let Some(layout) = self.shape_theme_text(name, text, size, style) {
            return (layout.width, Some(layout));
        }
        let custom = name.and_then(|n| self.theme_fonts.get(n));
        let mono = name == Some("mono");
        let font = custom.map(|f| &f.metrics).unwrap_or(if mono { &self.font_mono } else { &self.font_ui });
        let width = measure_text_width(font, text, size) + spacing * text.chars().count().saturating_sub(1) as f32;
        (width.max(0.0), None)
    }

    fn draw_theme_text(&mut self, name: Option<&str>, text: &str, x: f32, y: f32, size: f32,
        rgba: [u8; 4], spacing: f32, layout: Option<TextLayout>) {
        let mono = name == Some("mono");
        // Faces that sit high or low in their line are corrected per font.
        let y = y + name.and_then(|n| self.theme_fonts.get(n)).map_or(0.0, |f| f.shift_y * size);
        if self.gpu_mode {
            self.draw_cmds.push(UiDrawCmd::Text { text: text.to_owned(), x, y, size, mono, layout, rgba });
        } else {
            let custom = name.and_then(|n| self.theme_fonts.get(n));
            let font = custom.map(|f| &f.metrics).unwrap_or(if mono { &self.font_mono } else { &self.font_ui });
            draw_text_on_pixmap(&mut self.pixmap, font, text, x, y, size, rgba, spacing, custom.is_some() || spacing != 0.0);
        }
    }

    fn draw_text(
        &mut self,
        mono: bool,
        text: &str,
        start_x: f32,
        top_y: f32,
        px_size: f32,
        rgba: [u8; 4],
    ) {
        self.draw_theme_text(mono.then_some("mono"), text, start_x, top_y, px_size, rgba, 0.0, None);
    }

    /// Draw a multi-layered soft drop shadow behind floating cards/modals.
    fn draw_soft_shadow(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, opacity: f32) {
        if self.pixmap.width() > 1100 {
            return;
        }
        if self.gpu_mode {
            self.draw_cmds.push(UiDrawCmd::SoftShadow {
                x,
                y,
                w,
                h,
                radius,
                opacity,
            });
            return;
        }
        let layers = [
            (14.0, 10.0, 22u8),
            (8.0, 6.0, 34u8),
            (3.0, 3.0, 48u8),
        ];
        for (spread, offset_y, alpha) in layers {
            let c = scale_alpha([0, 0, 0, alpha], opacity);
            if c[3] == 0 {
                continue;
            }
            if let Some(path) = rounded_rect_path(
                x - spread,
                y - spread * 0.5 + offset_y,
                w + spread * 2.0,
                h + spread * 1.5,
                radius + spread * 0.6,
            ) {
                let mut paint = Paint::default();
                paint.anti_alias = true;
                paint.set_color_rgba8(c[0], c[1], c[2], c[3]);
                self.pixmap
                    .fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_rounded_card(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        fill_rgba: [u8; 4],
        stroke_rgba: [u8; 4],
        stroke_width: f32,
    ) {
        if self.gpu_mode {
            self.draw_cmds.push(UiDrawCmd::RoundedCard {
                x,
                y,
                w,
                h,
                radius,
                fill_rgba,
                stroke_rgba,
                stroke_width,
                sheen: self.manifest.style.glass_sheen,
            });
            return;
        }
        let Some(path) = rounded_rect_path(x, y, w, h, radius) else {
            return;
        };
        let use_sheen = self.manifest.style.glass_sheen;

        if fill_rgba[3] > 0 {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            let bot_c = Color::from_rgba8(fill_rgba[0], fill_rgba[1], fill_rgba[2], fill_rgba[3]);
            if use_sheen {
                let top_c = Color::from_rgba8(
                    fill_rgba[0].saturating_add(20),
                    fill_rgba[1].saturating_add(20),
                    fill_rgba[2].saturating_add(22),
                    fill_rgba[3].saturating_add(10),
                );
                if let Some(grad) = LinearGradient::new(
                    Point::from_xy(x, y),
                    Point::from_xy(x, y + h),
                    vec![GradientStop::new(0.0, top_c), GradientStop::new(1.0, bot_c)],
                    SpreadMode::Pad,
                    Transform::identity(),
                ) {
                    paint.shader = grad;
                } else {
                    paint.set_color(bot_c);
                }
            } else {
                paint.set_color(bot_c);
            }
            self.pixmap
                .fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }

        if stroke_width > 0.0 && stroke_rgba[3] > 0 {
            let mut paint = Paint::default();
            paint.anti_alias = true;
            let solid = Color::from_rgba8(stroke_rgba[0], stroke_rgba[1], stroke_rgba[2], stroke_rgba[3]);
            if use_sheen {
                let rim_top = Color::from_rgba8(
                    stroke_rgba[0],
                    stroke_rgba[1],
                    stroke_rgba[2],
                    stroke_rgba[3].saturating_add(36),
                );
                let rim_bot = Color::from_rgba8(
                    stroke_rgba[0],
                    stroke_rgba[1],
                    stroke_rgba[2],
                    stroke_rgba[3] / 2,
                );
                if let Some(grad) = LinearGradient::new(
                    Point::from_xy(x, y),
                    Point::from_xy(x, y + h),
                    vec![GradientStop::new(0.0, rim_top), GradientStop::new(1.0, rim_bot)],
                    SpreadMode::Pad,
                    Transform::identity(),
                ) {
                    paint.shader = grad;
                } else {
                    paint.set_color(solid);
                }
            } else {
                paint.set_color(solid);
            }
            let stroke = Stroke {
                width: stroke_width,
                ..Stroke::default()
            };
            self.pixmap
                .stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }
}

struct MeasuredText {
    expanded: String,
    width: f32,
    layout: Option<TextLayout>,
}

struct BuiltNode {
    measured_text: Option<MeasuredText>,
    taffy_id: NodeId,
    node: SkinNode,
    children_indices: Vec<usize>,
    in_state_switch: bool,
}

struct Palette {
    named: HashMap<String, [u8; 4]>,
    bg: [u8; 4],
    surface: [u8; 4],
    accent: [u8; 4],
    border: [u8; 4],
    button_bg: [u8; 4],
    button_hover_bg: [u8; 4],
    text: [u8; 4],
    muted: [u8; 4],
    success: [u8; 4],
    danger: [u8; 4],
}

impl Palette {
    fn new(style: &super::SkinStyleConfig, theme: Option<&super::SkinThemePreset>,
        window_palette: &HashMap<String, String>) -> Self {
        let override_color = |key: &str, base| {
            let preset = theme.and_then(|t| t.palette.get(key))
                .map(|hex| palette_literal(hex, base)).unwrap_or(base);
            window_palette.get(key).map(|hex| palette_literal(hex, preset)).unwrap_or(preset)
        };
        let accent = override_color("accent", theme
            .map(|t| parse_hex_rgba(&t.accent, [34, 211, 238, 255]))
            .unwrap_or([34, 211, 238, 255]));
        let border = style.border_color.as_deref()
            .map(|hex| parse_hex_rgba(hex, with_alpha(accent, 115)))
            .unwrap_or_else(|| with_alpha(accent, 115));
        let text = override_color("text", parse_hex_rgba(&style.text_color, [236, 254, 255, 255]));
        let mut named = HashMap::new();
        for (key, hex) in theme.into_iter().flat_map(|t| &t.palette).chain(window_palette) {
            if !matches!(key.as_str(), "bg" | "surface" | "accent" | "border" | "button_bg"
                | "button_hover_bg" | "text" | "muted" | "success" | "danger" | "none" | "transparent") {
                named.insert(key.clone(), palette_literal(hex, text));
            }
        }
        Palette {
            named,
            accent,
            border: override_color("border", border),
            bg: override_color("bg", parse_hex_rgba(&style.bg_color, [9, 14, 24, 220])),
            surface: override_color("surface", parse_hex_rgba(&style.surface_color, [15, 23, 42, 212])),
            button_bg: override_color("button_bg", parse_hex_rgba(&style.button_bg, [15, 23, 42, 185])),
            button_hover_bg: override_color("button_hover_bg", parse_hex_rgba(&style.button_hover_bg, with_alpha(accent, 48))),
            text,
            muted: override_color("muted", parse_hex_rgba(&style.muted_color, [148, 163, 184, 255])),
            success: override_color("success", parse_hex_rgba(&style.success_color, [52, 211, 153, 255])),
            danger: override_color("danger", parse_hex_rgba(&style.danger_color, [248, 113, 113, 255])),
        }
    }
}

/// Keep the widget theme-change payload in sync with colours drawn on the face.
pub(crate) fn preset_color_overrides(style: &super::SkinStyleConfig, preset: &super::SkinThemePreset)
    -> serde_json::Map<String, Value> {
    let palette = Palette::new(style, Some(preset), &HashMap::new());
    preset.palette.keys().map(|name| {
        let [r, g, b, a] = resolve_color(name, &palette);
        (name.clone(), Value::String(format!("#{r:02x}{g:02x}{b:02x}{a:02x}")))
    }).collect()
}

fn apply_box_props(s: &mut Style, p: &BoxProps) {
    if let Some(w) = p.w {
        s.size.width = length(w);
    }
    if let Some(h) = p.h {
        s.size.height = length(h);
    }
    if let Some(fl) = p.flex {
        s.flex_grow = fl;
        s.flex_basis = length(0.0_f32);
    }
}

fn apply_align_justify(s: &mut Style, align: Option<&str>, justify: Option<&str>) {
    s.align_items = match align {
        Some("start") => Some(AlignItems::FlexStart),
        Some("center") => Some(AlignItems::Center),
        Some("end") => Some(AlignItems::FlexEnd),
        Some("stretch") => Some(AlignItems::Stretch),
        _ => None,
    };
    s.justify_content = match justify {
        Some("start") => Some(JustifyContent::FlexStart),
        Some("center") => Some(JustifyContent::Center),
        Some("end") => Some(JustifyContent::FlexEnd),
        Some("between") | Some("space_between") => Some(JustifyContent::SpaceBetween),
        Some("around") | Some("space_around") => Some(JustifyContent::SpaceAround),
        _ => None,
    };
}

/// Seconds one picture of a folder takes to fade into the next.
const SLIDESHOW_FADE_SECS: f32 = 0.8;

/// State of one picture folder shown by an `image` node.
struct Slideshow {
    current: Option<std::path::PathBuf>,
    /// Picture being faded out from under `current`.
    previous: Option<std::path::PathBuf>,
    fade: f32,
    interval_secs: f32,
    next_at: std::time::Instant,
}

/// Pick a picture (`.png`, `.jpg`, `.jpeg`) from `dir` at random, avoiding `avoid` when there
/// is any other choice.
fn pick_picture(dir: &std::path::Path, avoid: Option<&std::path::Path>) -> Option<std::path::PathBuf> {
    let mut pictures: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg"))
        })
        .collect();
    pictures.sort();
    if pictures.len() > 1 {
        if let Some(avoid) = avoid {
            pictures.retain(|path| path != avoid);
        }
    }
    if pictures.is_empty() {
        return None;
    }
    // Nothing here needs real randomness; the clock is varied enough between picks.
    let seed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mixed = (seed ^ (seed >> 17)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    Some(pictures.swap_remove((mixed >> 32) as usize % pictures.len()))
}

/// A misspelt effect name silently plays as a fade; say so once when the theme loads.
fn warn_unknown_effects(manifest: &SkinManifest) {
    let anim = &manifest.animation;
    let named = std::iter::once(("state_transition", &anim.state_transition))
        .chain(std::iter::once(("modal_open", &anim.modal_open)))
        .chain(anim.state_transitions.values().map(|v| ("state_transitions", v)));
    for (field, effect) in named {
        // `slide_fade` is the older spelling of `slide`.
        if effect != "slide_fade" && !transition::EFFECTS.contains(&effect.as_str()) {
            warn!(skin = %manifest.id, field, effect = %effect, "unknown transition effect, using fade");
        }
    }
}

fn ease_out_cubic(t: f32) -> f32 {
    let x = t.clamp(0.0, 1.0);
    1.0 - (1.0 - x).powi(3)
}

fn scale_alpha(c: [u8; 4], opacity: f32) -> [u8; 4] {
    [c[0], c[1], c[2], ((c[3] as f32) * opacity.clamp(0.0, 1.0)).round() as u8]
}

fn lerp_rgba(a: [u8; 4], b: [u8; 4], t: f32) -> [u8; 4] {
    let x = t.clamp(0.0, 1.0);
    let mix = |u: u8, v: u8| -> u8 { (u as f32 + (v as f32 - u as f32) * x).round() as u8 };
    [mix(a[0], b[0]), mix(a[1], b[1]), mix(a[2], b[2]), mix(a[3], b[3])]
}

fn palette_literal(value: &str, fallback: [u8; 4]) -> [u8; 4] {
    if let Some((hex, percent)) = value.rsplit_once('/') {
        if let Ok(percent) = percent.trim().parse::<f32>() {
            return scale_alpha(parse_hex_rgba(hex, fallback), percent / 100.0);
        }
    }
    parse_hex_rgba(value, fallback)
}

/// A colour name or `#hex`, optionally followed by `/<percent>` for its opacity
/// (`"accent/30"`, `"#ffffff/8"`).
fn resolve_color(token: &str, palette: &Palette) -> [u8; 4] {
    resolve_color_or(token, palette, palette.text)
}

fn resolve_color_or(token: &str, palette: &Palette, fallback: [u8; 4]) -> [u8; 4] {
    if let Some((base, percent)) = token.rsplit_once('/') {
        if let Ok(percent) = percent.trim().parse::<f32>() {
            let c = resolve_color_or(base.trim(), palette, fallback);
            let a = (c[3] as f32 * (percent / 100.0).clamp(0.0, 1.0)).round() as u8;
            return [c[0], c[1], c[2], a];
        }
    }
    match token {
        "button_bg" => palette.button_bg,
        "button_hover_bg" => palette.button_hover_bg,
        "bg" => palette.bg,
        "surface" => palette.surface,
        "accent" => palette.accent,
        "border" => palette.border,
        "text" => palette.text,
        "muted" => palette.muted,
        "success" => palette.success,
        "danger" => palette.danger,
        "none" | "transparent" => [0, 0, 0, 0],
        key => palette.named.get(key).copied().unwrap_or_else(|| parse_hex_rgba(key, fallback)),
    }
}

fn with_alpha(c: [u8; 4], a: u8) -> [u8; 4] {
    [c[0], c[1], c[2], a]
}

/// Whether the published catalog lists a newer version of the installed app `app_id`.
fn catalog_has_update(catalog_items: &[Value], app_id: &str) -> bool {
    catalog_items.iter().any(|it| {
        it.get("kind").and_then(Value::as_str) == Some("app")
            && it.get("id").and_then(Value::as_str) == Some(app_id)
            && it.get("status").and_then(Value::as_str) == Some("UPDATE")
    })
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

fn fit_text_width(font: &FontVec, text: &str, size: f32, width: f32) -> String {
    if measure_text_width(font, text, size) <= width {
        return text.to_string();
    }
    let mut text = text.to_string();
    while text.pop().is_some() {
        text.push('…');
        if measure_text_width(font, &text, size) <= width {
            return text;
        }
        text.pop();
    }
    String::new()
}

fn rounded_rect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    let r = r.min(w * 0.5).min(h * 0.5).max(0.0);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish()
}

fn jp_fallback_font() -> Option<&'static FontVec> {
    static JP_FONT: std::sync::OnceLock<Option<FontVec>> = std::sync::OnceLock::new();
    JP_FONT
        .get_or_init(|| {
            let candidates = [
                r"C:\Windows\Fonts\NotoSansJP-VF.ttf",
                r"C:\Windows\Fonts\YuGothM.ttc",
                r"C:\Windows\Fonts\meiryo.ttc",
                r"C:\Windows\Fonts\msgothic.ttc",
            ];
            for path in candidates {
                if Path::new(path).is_file() {
                    if let Ok(bytes) = std::fs::read(path) {
                        if let Ok(font) = FontVec::try_from_vec_and_index(bytes, 0) {
                            return Some(font);
                        }
                    }
                }
            }
            None
        })
        .as_ref()
}

/// Shadow and outline copies behind the text, as `(dx, dy, colour)`. Each argument is the effect's colour and its optional size.
fn text_fx_layers(
    size: f32,
    shadow: Option<([u8; 4], Option<[f32; 2]>)>,
    outline: Option<([u8; 4], Option<f32>)>,
) -> Vec<(f32, f32, [u8; 4])> {
    let mut layers = Vec::new();
    let ring = |layers: &mut Vec<(f32, f32, [u8; 4])>, radius: f32, steps: usize, rgba: [u8; 4]| {
        for i in 0..steps {
            let angle = i as f32 / steps as f32 * std::f32::consts::TAU;
            layers.push((angle.cos() * radius, angle.sin() * radius, rgba));
        }
    };
    if let Some((rgba, offset)) = shadow {
        let [dx, dy] = offset.unwrap_or([0.0, (size / 14.0).max(1.0)]);
        if rgba[3] > 0 {
            layers.push((dx, dy, rgba));
        }
    }
    if let Some((rgba, width)) = outline {
        let width = width.unwrap_or(1.5).clamp(0.5, 8.0);
        if rgba[3] > 0 {
            ring(&mut layers, width, if width > 2.5 { 16 } else { 8 }, rgba);
        }
    }
    layers
}

/// The scale at which `font` has an em of `px_size` pixels. `PxScale` alone means the height
/// from ascender to descender, which is about a third larger than the em for Segoe UI, while
/// Direct2D sizes text by the em: measuring with the bare size made every string come out
/// narrower than it is drawn.
fn em_scale(font: &FontVec, px_size: f32) -> PxScale {
    let em = font.units_per_em().unwrap_or(0.0);
    if em <= 0.0 {
        return PxScale::from(px_size);
    }
    PxScale::from(px_size * font.height_unscaled() / em)
}

fn measure_text_width(font: &FontVec, text: &str, px_size: f32) -> f32 {
    let scaled = font.as_scaled(em_scale(font, px_size));
    let jp_scaled = jp_fallback_font().map(|f| f.as_scaled(em_scale(f, px_size)));
    let mut width = 0.0f32;
    let mut prev_glyph = None;
    for ch in text.chars() {
        let gid = scaled.glyph_id(ch);
        if gid.0 == 0 {
            if let Some(ref js) = jp_scaled {
                let jgid = js.glyph_id(ch);
                width += js.h_advance(jgid);
                prev_glyph = None;
                continue;
            }
        }
        if let Some(prev) = prev_glyph {
            width += scaled.kern(prev, gid);
        }
        prev_glyph = Some(gid);
        width += scaled.h_advance(gid);
    }
    width
}

fn draw_text_on_pixmap(
    pixmap: &mut Pixmap,
    font: &FontVec,
    text: &str,
    start_x: f32,
    top_y: f32,
    px_size: f32,
    rgba: [u8; 4],
    spacing: f32,
    use_em_scale: bool,
) {
    if rgba[3] == 0 {
        return;
    }
    let scaled = font.as_scaled(em_scale(font, px_size));
    let jp_font = jp_fallback_font();
    let jp_scaled = jp_font.map(|f| f.as_scaled(em_scale(f, px_size)));
    let baseline_y = top_y + scaled.ascent();
    let mut pen_x = start_x;
    let mut prev_glyph = None;

    let pm_w = pixmap.width() as i32;
    let pm_h = pixmap.height() as i32;
    let data = pixmap.data_mut();

    for ch in text.chars() {
        let primary_gid = scaled.glyph_id(ch);
        let (use_font, glyph_id, advance) = if primary_gid.0 == 0 {
            if let (Some(jf), Some(js)) = (jp_font, &jp_scaled) {
                let jgid = js.glyph_id(ch);
                prev_glyph = None;
                (jf, jgid, js.h_advance(jgid))
            } else {
                (font, primary_gid, scaled.h_advance(primary_gid))
            }
        } else {
            if let Some(prev) = prev_glyph {
                pen_x += scaled.kern(prev, primary_gid);
            }
            prev_glyph = Some(primary_gid);
            (font, primary_gid, scaled.h_advance(primary_gid))
        };

        let glyph = glyph_id.with_scale_and_position(
            if use_em_scale { em_scale(use_font, px_size) } else { PxScale::from(px_size) },
            ab_glyph::point(pen_x, baseline_y),
        );
        pen_x += advance + spacing;

        if let Some(outlined) = use_font.outline_glyph(glyph) {
            let bounds = outlined.px_bounds();
            let min_x = bounds.min.x as i32;
            let min_y = bounds.min.y as i32;

            outlined.draw(|gx, gy, cov| {
                if cov <= 0.004 {
                    return;
                }
                let px = min_x + gx as i32;
                let py = min_y + gy as i32;
                if px < 0 || py < 0 || px >= pm_w || py >= pm_h {
                    return;
                }
                let sa = (rgba[3] as f32 / 255.0) * cov.clamp(0.0, 1.0);
                let inv_sa = 1.0 - sa;
                let idx = ((py as usize) * (pm_w as usize) + (px as usize)) * 4;

                let sr = (rgba[0] as f32) * sa;
                let sg = (rgba[1] as f32) * sa;
                let sb = (rgba[2] as f32) * sa;

                data[idx] = (sr + data[idx] as f32 * inv_sa).min(255.0) as u8;
                data[idx + 1] = (sg + data[idx + 1] as f32 * inv_sa).min(255.0) as u8;
                data[idx + 2] = (sb + data[idx + 2] as f32 * inv_sa).min(255.0) as u8;
                data[idx + 3] = (sa * 255.0 + data[idx + 3] as f32 * inv_sa).min(255.0) as u8;
            });
        }
    }
}

fn load_system_fonts() -> Result<(FontVec, FontVec)> {
    let ui_candidates = [
        r"C:\Windows\Fonts\segoeuib.ttf",
        r"C:\Windows\Fonts\segoeui.ttf",
        r"C:\Windows\Fonts\arialbd.ttf",
        r"C:\Windows\Fonts\arial.ttf",
    ];
    let mono_candidates = [
        r"C:\Windows\Fonts\consolab.ttf",
        r"C:\Windows\Fonts\consola.ttf",
        r"C:\Windows\Fonts\lucon.ttf",
        r"C:\Windows\Fonts\segoeuib.ttf",
    ];

    let ui = load_first_font(&ui_candidates).context("no system UI font found")?;
    let mono = load_first_font(&mono_candidates).context("no system monospace font found")?;
    Ok((ui, mono))
}

fn collect_manifest_namespaces(manifest: &SkinManifest) -> Vec<String> {
    let mut set = std::collections::HashSet::new();
    let mut has_dynamic_registry = false;
    collect_node_namespaces(&manifest.root, &mut set, &mut has_dynamic_registry);
    for node in manifest.states.values() {
        collect_node_namespaces(node, &mut set, &mut has_dynamic_registry);
    }
    for node in manifest.modals.values() {
        collect_node_namespaces(node, &mut set, &mut has_dynamic_registry);
    }
    if has_dynamic_registry {
        return Vec::new();
    }
    set.into_iter().collect()
}

fn collect_template_namespaces(s: &str, out: &mut std::collections::HashSet<String>) {
    let mut rest = s;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        let key = &after[..close];
        if let Some((ns, _)) = key.split_once('.') {
            if !ns.is_empty() {
                out.insert(ns.to_string());
            }
        }
        rest = &after[close + 1..];
    }
}

fn collect_node_namespaces(
    node: &SkinNode,
    out: &mut std::collections::HashSet<String>,
    has_dynamic_registry: &mut bool,
) {
    match node {
        SkinNode::Row { children, .. } | SkinNode::Col { children, .. } => {
            for ch in children {
                collect_node_namespaces(ch, out, has_dynamic_registry);
            }
        }
        SkinNode::Text { text, .. } => collect_template_namespaces(text, out),
        SkinNode::Bar { value_key, .. } => {
            if let Some((ns, _)) = value_key.split_once('.') {
                out.insert(ns.to_string());
            }
        }
        SkinNode::Button {
            label,
            sublabel,
            badge,
            status_key,
            ..
        } => {
            collect_template_namespaces(label, out);
            if let Some(s) = sublabel {
                collect_template_namespaces(s, out);
            }
            if let Some(b) = badge {
                collect_template_namespaces(b, out);
            }
            if let Some(k) = status_key {
                if let Some((ns, _)) = k.split_once('.') {
                    out.insert(ns.to_string());
                }
            }
        }
        SkinNode::List { items_key, title, .. } => {
            if let Some((ns, _)) = items_key.split_once('.') {
                out.insert(ns.to_string());
            }
            if let Some(t) = title {
                collect_template_namespaces(t, out);
            }
        }
        SkinNode::Ring {
            value_key, label, ..
        } => {
            if let Some((ns, _)) = value_key.split_once('.') {
                out.insert(ns.to_string());
            }
            if let Some(l) = label {
                collect_template_namespaces(l, out);
            }
        }
        SkinNode::Badge { text, .. } => {
            collect_template_namespaces(text, out);
        }
        SkinNode::Divider { label, .. } => {
            if let Some(l) = label {
                collect_template_namespaces(l, out);
            }
        }
        SkinNode::Switch {
            label, value_key, ..
        }
        | SkinNode::Slider {
            label, value_key, ..
        } => {
            if let Some((ns, _)) = value_key.split_once('.') {
                out.insert(ns.to_string());
            }
            if let Some(l) = label {
                collect_template_namespaces(l, out);
            }
        }
        SkinNode::Dropdown {
            label,
            value_key,
            items_key,
            ..
        } => {
            if let Some((ns, _)) = value_key.split_once('.') {
                out.insert(ns.to_string());
            }
            if let Some(ik) = items_key {
                if let Some((ns, _)) = ik.split_once('.') {
                    out.insert(ns.to_string());
                }
            }
            if let Some(l) = label {
                collect_template_namespaces(l, out);
            }
        }
        SkinNode::Tabs { items, .. } => {
            for t in items {
                collect_template_namespaces(&t.label, out);
            }
        }
        SkinNode::WidgetGrid { .. }
        | SkinNode::FavoritesBar { .. }
        | SkinNode::WidgetEmbed { .. }
        | SkinNode::HomeBoard { .. }
        | SkinNode::WidgetToggleList { .. }
        | SkinNode::SettingsPanel { .. } => {
            *has_dynamic_registry = true;
        }
        _ => {}
    }
    if let Some(cond) = node_visible_if(node) {
        let key = cond.trim().trim_start_matches('!');
        if let Some((ns, _)) = key.split_once('.') {
            out.insert(ns.to_string());
        }
    }
}

fn node_visible_if(node: &SkinNode) -> Option<&str> {
    node_box_props(node)?.visible_if.as_deref()
}

/// Fallback width for a free-placed leaf node that declares no `w`: an absolutely positioned
/// box has no flex parent to stretch it, so without this it would collapse to zero width.
const FREE_PLACED_DEFAULT_WIDTH: f32 = 160.0;

/// Free placement: a node carrying `x` and/or `y` leaves its parent's Flexbox flow and is pinned at
/// that offset from the parent's top-left corner. Siblings are drawn in declaration order, so a
/// later sibling overlaps an earlier one. This costs no extra layout work (it is cheaper than flex
/// resolution) and adds nothing to the per-frame render path.
fn apply_free_position(s: &mut Style, node: &SkinNode) {
    let Some(bp) = node_box_props(node) else {
        return;
    };
    if bp.x.is_none() && bp.y.is_none() {
        return;
    }
    s.position = Position::Absolute;
    s.inset = Rect {
        left: length(bp.x.unwrap_or(0.0)),
        top: length(bp.y.unwrap_or(0.0)),
        right: auto(),
        bottom: auto(),
    };
    s.flex_grow = 0.0;
    let is_container = matches!(
        node,
        SkinNode::Row { .. }
            | SkinNode::Col { .. }
            | SkinNode::StateSwitch { .. }
            | SkinNode::WidgetEmbed { .. }
    );
    if !is_container && s.size.width == Dimension::Auto {
        s.size.width = length(FREE_PLACED_DEFAULT_WIDTH);
    }
}

fn node_box_props(node: &SkinNode) -> Option<&BoxProps> {
    let bp = match node {
        SkinNode::Row { box_props, .. }
        | SkinNode::Col { box_props, .. }
        | SkinNode::StateSwitch { box_props }
        | SkinNode::Text { box_props, .. }
        | SkinNode::Bar { box_props, .. }
        | SkinNode::Button { box_props, .. }
        | SkinNode::List { box_props, .. }
        | SkinNode::WidgetGrid { box_props, .. }
        | SkinNode::FavoritesBar { box_props, .. }
        | SkinNode::WidgetEmbed { box_props, .. }
        | SkinNode::HomeBoard { box_props, .. }
        | SkinNode::Icon { box_props, .. }
        | SkinNode::Image { box_props, .. }
        | SkinNode::Ring { box_props, .. }
        | SkinNode::WidgetToggleList { box_props, .. }
        | SkinNode::SettingsPanel { box_props, .. }
        | SkinNode::Surface { box_props, .. }
        | SkinNode::Badge { box_props, .. }
        | SkinNode::Divider { box_props, .. }
        | SkinNode::Line { box_props, .. }
        | SkinNode::Arc { box_props, .. }
        | SkinNode::Switch { box_props, .. }
        | SkinNode::Tabs { box_props, .. }
        | SkinNode::Slider { box_props, .. }
        | SkinNode::Dropdown { box_props, .. } => box_props,
        SkinNode::Spacer { .. } => return None,
    };
    Some(bp)
}

fn value_is_truthy(v: Value) -> bool {
    match v {
        Value::Bool(b) => b,
        Value::Number(n) => n.as_f64().map(|x| x != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty() && !s.eq_ignore_ascii_case("false") && s != "0",
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Null => false,
    }
}

fn eval_visible_if(cond: &str, store: &WidgetStateStore) -> bool {
    let trimmed = cond.trim();
    if let Some(neg) = trimmed.strip_prefix('!') {
        !store.get_value(neg.trim()).map(value_is_truthy).unwrap_or(false)
    } else {
        store.get_value(trimmed).map(value_is_truthy).unwrap_or(false)
    }
}

fn find_first_surface_shm(node: &SkinNode) -> Option<String> {
    match node {
        SkinNode::Surface { shm_name, .. } => Some(shm_name.clone()),
        SkinNode::Row { children, .. } | SkinNode::Col { children, .. } => {
            children.iter().find_map(find_first_surface_shm)
        }
        _ => None,
    }
}

fn set_surface_height(node: &mut SkinNode, target_shm: &str, new_h: f32) {
    match node {
        SkinNode::Surface {
            box_props,
            shm_name,
            ..
        } if shm_name == target_shm => {
            box_props.h = Some(new_h);
        }
        SkinNode::Row { children, .. } | SkinNode::Col { children, .. } => {
            for ch in children {
                set_surface_height(ch, target_shm, new_h);
            }
        }
        _ => {}
    }
}

fn load_first_font(candidates: &[&str]) -> Option<FontVec> {
    for path in candidates {
        if Path::new(path).is_file() {
            if let Ok(bytes) = std::fs::read(path) {
                if let Ok(font) = FontVec::try_from_vec(bytes) {
                    return Some(font);
                }
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
fn blit_rgba_scaled(
    pixmap: &mut Pixmap,
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_x: f32,
    dst_y: f32,
    dst_w: f32,
    dst_h: f32,
    opacity: f32,
) {
    if src_w == 0 || src_h == 0 || dst_w < 1.0 || dst_h < 1.0 || opacity <= 0.001 {
        return;
    }
    let pm_w = pixmap.width() as i32;
    let pm_h = pixmap.height() as i32;
    let x0 = (dst_x.round() as i32).max(0);
    let y0 = (dst_y.round() as i32).max(0);
    let x1 = ((dst_x + dst_w).round() as i32).min(pm_w);
    let y1 = ((dst_y + dst_h).round() as i32).min(pm_h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }

    let sw = src_w as usize;
    let sh = src_h as usize;
    if src.len() < sw * sh * 4 {
        return;
    }
    let data = pixmap.data_mut();
    let alpha_u8 = (opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let dst_w_i = (x1 - x0) as usize;
    let dst_h_i = (y1 - y0) as usize;

    // Fast 1:1 pixel-exact copy when source and destination sizes match (within 2px rounding).
    if alpha_u8 == 255 && dst_w_i.abs_diff(sw) <= 2 && dst_h_i.abs_diff(sh) <= 2 {
        let copy_w = sw.min(dst_w_i).min((pm_w - x0).max(0) as usize);
        let copy_h = sh.min(dst_h_i).min((pm_h - y0).max(0) as usize);
        for row in 0..copy_h {
            let src_off = row * sw * 4;
            let dst_off = ((y0 as usize + row) * (pm_w as usize) + (x0 as usize)) * 4;
            data[dst_off..dst_off + copy_w * 4].copy_from_slice(&src[src_off..src_off + copy_w * 4]);
        }
        return;
    }

    // Fast integer nearest-neighbor with precomputed X lookup table (10x faster than float bilinear).
    let mut sx_lut = Vec::with_capacity(dst_w_i);
    for px in x0..x1 {
        let sx = ((((px as f32 - dst_x) / dst_w).clamp(0.0, 0.9999)) * sw as f32) as usize;
        sx_lut.push(sx * 4);
    }

    for py in y0..y1 {
        let sy = ((((py as f32 - dst_y) / dst_h).clamp(0.0, 0.9999)) * sh as f32) as usize;
        let row_off = sy * sw * 4;
        let dst_row = (py as usize) * (pm_w as usize) * 4;
        if alpha_u8 == 255 {
            for (i, &sx4) in sx_lut.iter().enumerate() {
                let si = row_off + sx4;
                let di = dst_row + (x0 as usize + i) * 4;
                data[di] = src[si];
                data[di + 1] = src[si + 1];
                data[di + 2] = src[si + 2];
                data[di + 3] = 255;
            }
        } else {
            let a = alpha_u8 as u32;
            let inv_a = 255 - a;
            for (i, &sx4) in sx_lut.iter().enumerate() {
                let si = row_off + sx4;
                let di = dst_row + (x0 as usize + i) * 4;
                data[di] = ((src[si] as u32 * a + data[di] as u32 * inv_a) / 255) as u8;
                data[di + 1] = ((src[si + 1] as u32 * a + data[di + 1] as u32 * inv_a) / 255) as u8;
                data[di + 2] = ((src[si + 2] as u32 * a + data[di + 2] as u32 * inv_a) / 255) as u8;
                data[di + 3] = (a + (data[di + 3] as u32 * inv_a) / 255).min(255) as u8;
            }
        }
    }
}

fn flick_direction(dx: f32, dy: f32) -> &'static str {
    if dx.hypot(dy) < 22.0 {
        "center"
    } else if dx.abs() >= dy.abs() {
        if dx < 0.0 { "left" } else { "right" }
    } else if dy < 0.0 {
        "up"
    } else {
        "down"
    }
}

fn flick_labels_for_target(target: &str) -> Option<[&'static str; 5]> {
    Some(match target {
        "f_a" => ["あ", "い", "う", "え", "お"],
        "f_ka" => ["か", "き", "く", "け", "こ"],
        "f_sa" => ["さ", "し", "す", "せ", "そ"],
        "f_ta" => ["た", "ち", "つ", "て", "と"],
        "f_na" => ["な", "に", "ぬ", "ね", "の"],
        "f_ha" => ["は", "ひ", "ふ", "へ", "ほ"],
        "f_ma" => ["ま", "み", "む", "め", "も"],
        "f_ya" => ["や", "「", "ゆ", "」", "よ"],
        "f_ra" => ["ら", "り", "る", "れ", "ろ"],
        "f_wa" => ["わ", "を", "ん", "ー", "～"],
        "f_sym" => ["、", "。", "？", "！", "・"],
        _ => return None,
    })
}

#[cfg(test)]
mod free_placement_tests {
    use super::*;

    fn parse(json: &str) -> SkinNode {
        serde_json::from_str(json).expect("node json")
    }

    #[test]
    fn nodes_without_xy_stay_in_flex_flow() {
        let node = parse(r#"{"type":"button","label":"A","on_click":"noop","w":80,"h":40}"#);
        let mut s = Style::default();
        apply_free_position(&mut s, &node);
        assert_eq!(s.position, Position::Relative);
    }

    #[test]
    fn xy_pins_children_at_parent_offsets_and_allows_overlap() {
        let parent = parse(
            r#"{"type":"col","w":400,"h":300,"padding":20,"children":[
                {"type":"button","label":"A","on_click":"noop","x":30,"y":40,"w":100,"h":50},
                {"type":"button","label":"B","on_click":"noop","x":60,"y":60,"w":100,"h":50},
                {"type":"button","label":"C","on_click":"noop","x":10,"y":200,"h":30}
            ]}"#,
        );
        let SkinNode::Col { children, box_props, .. } = &parent else {
            panic!("expected col");
        };
        let mut taffy: TaffyTree<()> = TaffyTree::new();
        let mut ids = Vec::new();
        for ch in children {
            let SkinNode::Button { box_props, .. } = ch else {
                panic!("expected button");
            };
            let mut s = Style {
                size: Size {
                    width: box_props.w.map(length).unwrap_or(Dimension::Auto),
                    height: length(box_props.h.unwrap_or(56.0)),
                },
                ..Style::default()
            };
            apply_free_position(&mut s, ch);
            ids.push(taffy.new_leaf(s).unwrap());
        }
        let mut ps = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Column,
            padding: Rect::length(20.0_f32),
            ..Style::default()
        };
        apply_box_props(&mut ps, box_props);
        let root = taffy.new_with_children(ps, &ids).unwrap();
        taffy
            .compute_layout(
                root,
                Size {
                    width: AvailableSpace::Definite(400.0),
                    height: AvailableSpace::MaxContent,
                },
            )
            .unwrap();

        // Offsets are measured from the parent's top-left corner, not from its padding.
        let a = taffy.layout(ids[0]).unwrap();
        assert_eq!((a.location.x, a.location.y), (30.0, 40.0));
        assert_eq!((a.size.width, a.size.height), (100.0, 50.0));
        // The second child is not pushed below the first: free-placed nodes may overlap.
        let b = taffy.layout(ids[1]).unwrap();
        assert_eq!((b.location.x, b.location.y), (60.0, 60.0));
        // A leaf without `w` gets the fallback width instead of collapsing to zero.
        let c = taffy.layout(ids[2]).unwrap();
        assert_eq!((c.location.x, c.location.y), (10.0, 200.0));
        assert_eq!(c.size.width, FREE_PLACED_DEFAULT_WIDTH);
    }

    /// End to end through the real renderer: a theme whose root is laid out by hand must draw and
    /// hit-test each part exactly where the theme says, including where two parts overlap.
    #[test]
    fn renderer_draws_and_hit_tests_free_placed_parts() {
        let manifest: SkinManifest = serde_json::from_str(
            r##"{
              "schema_version": 3, "id": "free", "name": "Free", "version": "1.0.0",
              "canvas": { "width": 440, "height": 260 },
              "colors": { "sky": { "label": "Sky", "accent": "#38bdf8" } },
              "root": { "type": "col", "w": 440, "h": 260, "card": "bg", "children": [
                { "type": "text", "x": 28, "y": 22, "text": "{time.hhmm}", "size": 64 },
                { "type": "button", "x": 28, "y": 188, "w": 180, "h": 46, "label": "A", "on_click": "action:first" },
                { "type": "button", "x": 150, "y": 200, "w": 120, "h": 40, "label": "B", "on_click": "action:second" }
              ] },
              "states": {}
            }"##,
        )
        .expect("manifest");
        let mut renderer = NativeSkinRenderer::new(manifest, &SkinConfig::default()).expect("renderer");
        let (w, h, _, out_h) = renderer.render(&WidgetStateStore::new());
        assert_eq!((w, h), (440, 260));
        // The panel keeps its declared height even though no child takes part in the flex flow.
        assert_eq!(out_h, 260);

        let rect = |cmd: &str| {
            let r = renderer.hit_rects.iter().find(|r| r.command == cmd).expect("hit rect");
            (r.x, r.y, r.w, r.h)
        };
        assert_eq!(rect("action:first"), (28.0, 188.0, 180.0, 46.0));
        assert_eq!(rect("action:second"), (150.0, 200.0, 120.0, 40.0));
        // Where the two buttons overlap, the later (upper) one receives the click.
        assert_eq!(renderer.hit_test(160.0, 210.0).map(|r| r.command.as_str()), Some("action:second"));
        assert_eq!(renderer.hit_test(40.0, 195.0).map(|r| r.command.as_str()), Some("action:first"));
    }

    #[test]
    fn xy_round_trips_and_is_omitted_when_unset() {
        let placed = parse(r#"{"type":"text","text":"hi","x":12.5,"y":7}"#);
        let out = serde_json::to_value(&placed).unwrap();
        assert_eq!(out["x"], 12.5);
        assert_eq!(out["y"], 7.0);
        let flowed = parse(r#"{"type":"text","text":"hi"}"#);
        let out = serde_json::to_value(&flowed).unwrap();
        assert!(out.get("x").is_none() && out.get("y").is_none());
    }
}

#[cfg(test)]
mod settings_panel_tests {
    use super::*;

    fn settings_panel_fixture(tab_position: &str, w: u32, h: u32) -> (NativeSkinRenderer, WidgetStateStore) {
        let manifest: SkinManifest = serde_json::from_str(&format!(
            r##"{{
              "schema_version": 3, "id": "set", "name": "Set", "version": "1.0.0",
              "canvas": {{ "width": {w}, "height": {h} }},
              "colors": {{ "sky": {{ "label": "Sky", "accent": "#38bdf8" }} }},
              "root": {{ "type": "col", "w": {w}, "h": {h}, "card": "bg", "children": [
                {{ "type": "settings_panel", "h": {h}, "tab_position": "{tab_position}" }}
              ] }},
              "states": {{}}
            }}"##
        ))
        .expect("manifest");
        let renderer = NativeSkinRenderer::new(manifest, &SkinConfig::default()).expect("renderer");
        let store = WidgetStateStore::new();
        store.set(
            "_registry",
            "settings",
            serde_json::json!([
                { "section": "DISPLAY", "label": "Hand", "value": "LEFT", "control": "cycle", "action_cmd": "sys:toggle_hand" },
                { "section": "ALERTS", "label": "Popup Alerts", "value": "ON", "control": "toggle", "action_cmd": "sys:toggle_hud_notif" },
                { "section": "SYSTEM", "label": "Quit WristRig", "value": "QUIT", "control": "confirm", "action_cmd": "sys:quit_app" },
                { "section": "app:keyboard", "label": "Key Click Sound", "value": "ON", "control": "cycle", "action_cmd": "sys:widget_setting_cycle:keyboard:sound" }
            ]),
        );
        store.set(
            "_registry",
            "widgets",
            serde_json::json!([
                { "id": "keyboard", "name": "Keyboard", "kind": "MANAGED", "enabled": true, "favorite": false },
                { "id": "obs", "name": "OBS", "kind": "MANAGED", "enabled": false, "favorite": false }
            ]),
        );
        store.set(
            "_registry",
            "catalog",
            serde_json::json!([
                { "kind": "app", "id": "keyboard", "name": "Keyboard", "version": "2.3.0", "status": "UPDATE" },
                { "kind": "theme", "id": "halo-watch", "name": "Halo Watch", "version": "1.0.0", "status": "INSTALLED" }
            ]),
        );
        (renderer, store)
    }

    fn has_cmd(renderer: &NativeSkinRenderer, cmd: &str) -> bool {
        renderer.hit_rects.iter().any(|r| r.command == cmd)
    }

    fn numeric_row(store: &WidgetStateStore) {
        store.set("_registry", "settings", serde_json::json!([{
            "section": "DISPLAY", "label": "Background Opacity", "value": "40%", "control": "step",
            "dec_cmd": "sys:wrist_nudge:opacity:-0.1", "inc_cmd": "sys:wrist_nudge:opacity:0.1",
            "slider": {
                "min": 0.0, "max": 100.0, "step": 10.0, "current": 40.0,
                "value_format": "{value}%", "on_change": "sys:set_wrist_opacity_percent:{value}",
                "preview_cmd": "sys:preview_wrist_opacity_percent:{value}"
            }
        }]));
    }

    #[test]
    fn numeric_row_uses_a_slider_between_the_buttons_when_it_fits() {
        for (tab_position, width, fits) in [("bottom", 520, true), ("left", 520, true), ("top", 260, false)] {
            let (mut renderer, store) = settings_panel_fixture(tab_position, width, 420);
            numeric_row(&store);
            renderer.render_gpu_commands(&store);
            let dec = renderer.hit_rects.iter().find(|r| r.command == "sys:wrist_nudge:opacity:-0.1").unwrap();
            let inc = renderer.hit_rects.iter().find(|r| r.command == "sys:wrist_nudge:opacity:0.1").unwrap();
            let text_bounds = |matches: fn(&str) -> bool| {
                renderer.draw_cmds.iter().find_map(|cmd| match cmd {
                    UiDrawCmd::Text { text, x, size, mono, .. } if matches(text) => {
                        let font = if *mono { &renderer.font_mono } else { &renderer.font_ui };
                        Some((*x, x + measure_text_width(font, text, *size)))
                    }
                    _ => None,
                }).unwrap()
            };
            let (_, label_end) = text_bounds(|text| text.starts_with("Backg"));
            let (value_x, value_end) = text_bounds(|text| text == "40%");
            assert!(label_end < dec.x && value_end < inc.x, "{tab_position} {width}");
            assert!(dec.x + dec.w < value_x);
            assert_eq!(renderer.slider_rects.len(), usize::from(fits));
            if fits {
                let slider = &renderer.slider_rects[0];
                let SliderRange::Setting(range) = slider.range else { panic!("expected settings slider") };
                assert_eq!((range.min, range.max, range.step), (0.0, 100.0, 10.0));
                assert!(dec.x + dec.w < slider.x - SLIDER_KNOB_RADIUS);
                assert!(slider.x + slider.w + SLIDER_KNOB_RADIUS < value_x);
            }
        }
    }

    #[test]
    fn settings_slider_previews_snapped_drags_and_dispatches_once_on_release() {
        let (mut renderer, store) = settings_panel_fixture("bottom", 520, 420);
        numeric_row(&store);
        renderer.render_gpu_commands(&store);
        let slider = renderer.slider_rects[0].clone();
        let y = slider.y + slider.h * 0.5;
        let down = |x| VrPointerEvent::ButtonDown { x, y, button: 1 };
        let up = |x| VrPointerEvent::ButtonUp { x, y, button: 1 };
        let move_to = |x| VrPointerEvent::Move { hand: 0, x, y };
        let x = slider.x + slider.w * 0.66;

        assert!(renderer.handle_pointer(down(slider.x + 4.0)).is_none());
        // Each new value is shown at once through the preview command, and only once.
        assert!(matches!(
            renderer.handle_pointer(move_to(x)),
            Some(SkinUiCommand::SystemCommand(cmd)) if cmd == "preview_wrist_opacity_percent:70"
        ));
        assert!(renderer.handle_pointer(move_to(x + 1.0)).is_none());
        let (_, _, cmds, _) = renderer.render_gpu_commands(&store);
        assert!(cmds.iter().any(|cmd| matches!(cmd, UiDrawCmd::Text { text, .. } if text == "70%")));
        assert!(matches!(
            renderer.handle_pointer(up(x)),
            Some(SkinUiCommand::SystemCommand(cmd)) if cmd == "set_wrist_opacity_percent:70"
        ));
        assert!(renderer.handle_pointer(up(x)).is_none());

        for (release_x, expected) in [(x, 70), (slider.x - 100.0, 0), (slider.x + slider.w + 100.0, 100)] {
            assert!(renderer.handle_pointer(down(x)).is_none());
            assert!(matches!(
                renderer.handle_pointer(up(release_x)),
                Some(SkinUiCommand::SystemCommand(cmd))
                    if cmd == format!("set_wrist_opacity_percent:{expected}")
            ));
        }
    }

    /// The tabs are the same five whatever is installed: an app's settings do not add one.
    #[test]
    fn settings_panel_has_five_fixed_tabs() {
        for tab_position in ["left", "top", "bottom"] {
            let (mut renderer, store) = settings_panel_fixture(tab_position, 440, 420);
            renderer.render(&store);
            let tabs: Vec<&str> = renderer
                .hit_rects
                .iter()
                .filter_map(|r| r.command.strip_prefix("set_settings_cat:"))
                .collect();
            assert_eq!(tabs, ["DISPLAY", "ALERTS", "APPS", "CATALOG", "SYSTEM"], "{tab_position}");
            assert!(has_cmd(&renderer, "sys:toggle_hand"));
        }
    }

    /// A theme written for the old tabs still lands on a tab that exists.
    #[test]
    fn settings_panel_maps_the_old_general_tab() {
        let (mut renderer, store) = settings_panel_fixture("left", 520, 420);
        renderer.execute_command("set_settings_cat:ALERTS");
        renderer.execute_command("set_settings_cat:GENERAL");
        renderer.render(&store);
        assert_eq!(renderer.active_settings_category, "DISPLAY");
        assert!(has_cmd(&renderer, "sys:toggle_hand"));
    }

    /// An app's row opens its own page, which holds its settings, its update and the way back.
    #[test]
    fn settings_panel_opens_an_app_page_from_the_apps_tab() {
        let (mut renderer, store) = settings_panel_fixture("left", 520, 420);
        renderer.execute_command("set_settings_cat:APPS");
        renderer.render(&store);
        assert!(has_cmd(&renderer, "sys:toggle_widget:keyboard"));
        assert!(has_cmd(&renderer, "settings_app_open:keyboard"));
        assert!(!has_cmd(&renderer, "sys:widget_setting_cycle:keyboard:sound"));

        renderer.execute_command("settings_app_open:keyboard");
        renderer.render(&store);
        assert!(has_cmd(&renderer, "sys:widget_setting_cycle:keyboard:sound"));
        assert!(has_cmd(&renderer, "sys:install_catalog:app:keyboard"));
        assert!(!has_cmd(&renderer, "sys:toggle_widget:obs"));

        renderer.execute_command("settings_app_close");
        renderer.render(&store);
        assert!(has_cmd(&renderer, "sys:toggle_widget:obs"));

        // An app without a newer version in the catalog gets no update button.
        renderer.execute_command("settings_app_open:obs");
        renderer.render(&store);
        assert!(!has_cmd(&renderer, "sys:install_catalog:app:obs"));
        assert!(has_cmd(&renderer, "settings_app_close"));
    }

    /// Quit and restart need two taps, and the core updater is in SYSTEM, not in CATALOG.
    #[test]
    fn settings_panel_confirms_before_quitting() {
        let (mut renderer, store) = settings_panel_fixture("left", 520, 420);
        renderer.execute_command("set_settings_cat:SYSTEM");
        renderer.render(&store);
        assert!(has_cmd(&renderer, "sys:check_core_update"));
        assert!(has_cmd(&renderer, "settings_confirm_ask:sys:quit_app"));
        assert!(!has_cmd(&renderer, "sys:quit_app"));

        renderer.execute_command("settings_confirm_ask:sys:quit_app");
        renderer.render(&store);
        assert!(has_cmd(&renderer, "sys:quit_app"));
        assert!(has_cmd(&renderer, "settings_confirm_cancel"));

        renderer.execute_command("settings_confirm_cancel");
        renderer.render(&store);
        assert!(!has_cmd(&renderer, "sys:quit_app"));

        renderer.execute_command("set_settings_cat:CATALOG");
        renderer.render(&store);
        assert!(has_cmd(&renderer, "sys:refresh_catalog"));
        assert!(has_cmd(&renderer, "sys:install_catalog:theme:halo-watch"));
        assert!(!has_cmd(&renderer, "sys:check_core_update"));
    }
}

#[cfg(test)]
mod transition_render_tests {
    use super::*;

    /// Two screens (`home`, `apps`) with three text rows each, switched by `set_state`.
    fn fixture(animation: &str) -> (NativeSkinRenderer, WidgetStateStore) {
        let manifest: SkinManifest = serde_json::from_str(&format!(
            r##"{{
              "schema_version": 3, "id": "fx", "name": "Fx", "version": "1.0.0",
              "canvas": {{ "width": 400, "height": 400 }},
              "colors": {{ "sky": {{ "label": "Sky", "accent": "#38bdf8" }} }},
              "default_state": "home",
              "animation": {animation},
              "root": {{ "type": "col", "w": 400, "h": 400, "card": "bg", "children": [
                {{ "type": "state_switch", "w": 400, "h": 300 }}
              ] }},
              "states": {{
                "home": {{ "type": "col", "children": [
                  {{ "type": "text", "text": "HOME-A" }},
                  {{ "type": "text", "text": "HOME-B" }},
                  {{ "type": "text", "text": "HOME-C" }}
                ] }},
                "apps": {{ "type": "col", "children": [
                  {{ "type": "text", "text": "APPS-A" }},
                  {{ "type": "text", "text": "APPS-B" }},
                  {{ "type": "text", "text": "APPS-C" }}
                ] }}
              }}
            }}"##
        ))
        .expect("manifest");
        let mut renderer = NativeSkinRenderer::new(manifest, &SkinConfig::default()).expect("renderer");
        renderer.tick_animations(10.0);
        (renderer, WidgetStateStore::new())
    }

    fn draw(renderer: &mut NativeSkinRenderer, store: &WidgetStateStore) -> Vec<UiDrawCmd> {
        renderer.render_gpu_commands(store).2.to_vec()
    }

    /// `(text, y, alpha)` of every text drawn.
    fn texts(cmds: &[UiDrawCmd]) -> Vec<(String, f32, u8)> {
        cmds.iter()
            .filter_map(|c| match c {
                UiDrawCmd::Text { text, y, rgba, .. } => Some((text.clone(), *y, rgba[3])),
                _ => None,
            })
            .collect()
    }

    fn count(cmds: &[UiDrawCmd], pred: fn(&UiDrawCmd) -> bool) -> usize {
        cmds.iter().filter(|c| pred(c)).count()
    }

    #[test]
    fn scale_effect_wraps_the_screen_in_a_balanced_transform_until_it_settles() {
        let (mut r, store) = fixture(r#"{ "transition_ms": 200, "state_transition": "zoom_in" }"#);
        r.execute_command("set_state:apps");
        r.tick_animations(0.05);
        let mid = draw(&mut r, &store);
        let pushes = count(&mid, |c| matches!(c, UiDrawCmd::PushTransform { .. }));
        let pops = count(&mid, |c| matches!(c, UiDrawCmd::PopTransform));
        assert_eq!((pushes, pops), (1, 1));
        assert!(texts(&mid).iter().any(|(t, _, _)| t == "APPS-A"));

        r.tick_animations(1.0);
        let done = draw(&mut r, &store);
        assert_eq!(count(&done, |c| matches!(c, UiDrawCmd::PushTransform { .. })), 0);
        assert!(texts(&done).iter().all(|(_, _, a)| *a > 200), "settled screen is fully opaque");
    }

    #[test]
    fn wipe_effect_clips_and_the_cpu_renderer_still_draws() {
        let (mut r, store) = fixture(r#"{ "transition_ms": 200, "state_transition": "wipe_right" }"#);
        r.execute_command("set_state:apps");
        r.tick_animations(0.05);
        let mid = draw(&mut r, &store);
        let clip_w = mid.iter().find_map(|c| match c {
            UiDrawCmd::PushClip { w, .. } => Some(*w),
            _ => None,
        });
        assert!(matches!(clip_w, Some(w) if w > 0.0 && w < 400.0), "clip is partly open: {clip_w:?}");
        assert_eq!(count(&mid, |c| matches!(c, UiDrawCmd::PopClip)), 1);
        // No clip commands exist on the CPU path; it must simply render.
        let (w, h, pixels, _) = r.render(&store);
        assert_eq!(pixels.len(), (w * h * 4) as usize);
    }

    #[test]
    fn old_screen_leaves_before_the_new_one_appears_when_an_exit_time_is_set() {
        let (mut r, store) = fixture(
            r#"{ "transition_ms": 200, "state_transition": "slide", "state_out_ms": 100 }"#,
        );
        let result = r.execute_command("set_state:apps");
        assert!(matches!(result, Some(SkinUiCommand::StateChanged(s)) if s == "apps"));
        r.tick_animations(0.04);
        let leaving = texts(&draw(&mut r, &store));
        assert!(leaving.iter().any(|(t, _, _)| t == "HOME-A"), "old screen still drawn");
        assert!(!leaving.iter().any(|(t, _, _)| t == "APPS-A"));

        r.tick_animations(0.08);
        r.tick_animations(0.05);
        let entering = texts(&draw(&mut r, &store));
        assert!(entering.iter().any(|(t, _, _)| t == "APPS-A"), "new screen takes over");
        assert!(!entering.iter().any(|(t, _, _)| t == "HOME-A"));
    }

    #[test]
    fn cascade_brings_rows_in_one_after_another() {
        let (mut r, store) = fixture(r#"{ "transition_ms": 400, "state_transition": "cascade" }"#);
        r.execute_command("set_state:apps");
        r.tick_animations(1.0);
        let rest: Vec<f32> = texts(&draw(&mut r, &store)).iter().map(|(_, y, _)| *y).collect();

        r.execute_command("set_state:home");
        r.execute_command("set_state:apps");
        r.tick_animations(0.12);
        let mid = texts(&draw(&mut r, &store));
        let alphas: Vec<u8> = mid.iter().map(|(_, _, a)| *a).collect();
        assert!(alphas[0] > alphas[1] && alphas[1] > alphas[2], "later rows are fainter: {alphas:?}");
        let lag: Vec<f32> = mid.iter().zip(&rest).map(|((_, y, _), r)| y - r).collect();
        assert!(lag[0] < lag[2] && lag[2] > 0.0, "later rows are still lower: {lag:?}");

        r.tick_animations(1.0);
        let done: Vec<f32> = texts(&draw(&mut r, &store)).iter().map(|(_, y, _)| *y).collect();
        assert_eq!(done, rest, "rows end exactly where the layout puts them");
    }

    #[test]
    fn per_screen_effect_overrides_the_default() {
        let (mut r, store) = fixture(
            r#"{ "transition_ms": 200, "state_transition": "fade",
                 "state_transitions": { "apps": "pop" } }"#,
        );
        r.execute_command("set_state:apps");
        r.tick_animations(0.05);
        let to_apps = draw(&mut r, &store);
        assert_eq!(count(&to_apps, |c| matches!(c, UiDrawCmd::PushTransform { .. })), 1);

        r.tick_animations(1.0);
        r.execute_command("set_state:home");
        r.tick_animations(0.05);
        let to_home = draw(&mut r, &store);
        assert_eq!(count(&to_home, |c| matches!(c, UiDrawCmd::PushTransform { .. })), 0);
    }
}

#[cfg(test)]
mod backdrop_opacity_tests {
    use super::*;

    fn fixture() -> (NativeSkinRenderer, WidgetStateStore) {
        let manifest: SkinManifest = serde_json::from_str(
            r##"{
              "schema_version": 3, "id": "bd", "name": "Bd", "version": "1.0.0",
              "canvas": { "width": 300, "height": 300 },
              "colors": { "sky": { "label": "Sky", "accent": "#38bdf8" } },
              "root": { "type": "col", "w": 300, "h": 300, "card": "bg", "children": [
                { "type": "text", "text": "LABEL" },
                { "type": "row", "w": 100, "h": 40, "card": "accent", "solid": true, "children": [] }
              ] },
              "states": {}
            }"##,
        )
        .expect("manifest");
        let mut renderer = NativeSkinRenderer::new(manifest, &SkinConfig::default()).expect("renderer");
        renderer.tick_animations(10.0);
        (renderer, WidgetStateStore::new())
    }

    /// Alpha of the root card, the `solid` card and the text.
    fn alphas(r: &mut NativeSkinRenderer, store: &WidgetStateStore) -> (u8, u8, u8) {
        let cmds = r.render_gpu_commands(store).2.to_vec();
        let cards: Vec<(f32, u8)> = cmds
            .iter()
            .filter_map(|c| match c {
                UiDrawCmd::RoundedCard { w, fill_rgba, .. } => Some((*w, fill_rgba[3])),
                _ => None,
            })
            .collect();
        let root = cards.iter().find(|(w, _)| *w > 200.0).expect("root card").1;
        let solid = cards.iter().find(|(w, _)| *w < 200.0).expect("solid card").1;
        let text = cmds
            .iter()
            .find_map(|c| match c {
                UiDrawCmd::Text { rgba, .. } => Some(rgba[3]),
                _ => None,
            })
            .expect("text");
        (root, solid, text)
    }

    #[test]
    fn setting_thins_the_background_card_but_not_text_or_solid_cards() {
        let (mut r, store) = fixture();
        let (root_full, solid_full, text_full) = alphas(&mut r, &store);

        r.set_backdrop_opacity(0.4);
        assert!(r.needs_render(&store), "changing the setting redraws the panel");
        let (root, solid, text) = alphas(&mut r, &store);
        let expected = (root_full as f32 * 0.4).round() as i16;
        assert!((root as i16 - expected).abs() <= 1, "root card {root} vs {expected}");
        assert_eq!(solid, solid_full);
        assert_eq!(text, text_full);

        r.set_backdrop_opacity(0.0);
        let (root, _, text) = alphas(&mut r, &store);
        assert_eq!(root, 0, "background can be removed entirely");
        assert_eq!(text, text_full);
    }
}

#[cfg(test)]
mod slideshow_tests {
    use super::*;

    fn picture_dir(names: &[&str]) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wristrig-slides-{}-{}",
            std::process::id(),
            names.len()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("photos")).unwrap();
        for name in names {
            image::RgbImage::from_pixel(8, 8, image::Rgb([10, 20, 30]))
                .save(dir.join("photos").join(name))
                .unwrap();
        }
        std::fs::write(dir.join("photos").join("notes.txt"), "not a picture").unwrap();
        dir
    }

    fn renderer_for(dir: &std::path::Path, interval: f32) -> (NativeSkinRenderer, WidgetStateStore) {
        let manifest: SkinManifest = serde_json::from_str(&format!(
            r##"{{
              "schema_version": 3, "id": "ss", "name": "Ss", "version": "1.0.0",
              "canvas": {{ "width": 200, "height": 200 }},
              "colors": {{ "sky": {{ "label": "Sky", "accent": "#38bdf8" }} }},
              "root": {{ "type": "col", "w": 200, "h": 200, "children": [
                {{ "type": "image", "w": 200, "h": 200, "src": "photos", "fit": "cover", "interval_secs": {interval} }}
              ] }},
              "states": {{}}
            }}"##
        ))
        .expect("manifest");
        let mut r = NativeSkinRenderer::new(manifest, &SkinConfig::default()).expect("renderer");
        r.set_theme_dir(dir.to_path_buf());
        (r, WidgetStateStore::new())
    }

    fn drawn(r: &mut NativeSkinRenderer, store: &WidgetStateStore) -> Vec<(String, f32)> {
        r.render_gpu_commands(store)
            .2
            .iter()
            .filter_map(|c| match c {
                UiDrawCmd::Image { path, opacity, fit, .. } => {
                    assert_eq!(*fit, ImageFit::Cover);
                    Some((path.clone(), *opacity))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn folder_shows_one_picture_and_moves_to_another_when_its_time_is_up() {
        let dir = picture_dir(&["a.png", "b.jpg", "c.JPEG"]);
        let (mut r, store) = renderer_for(&dir, 0.05);
        let first = drawn(&mut r, &store);
        assert_eq!(first.len(), 1, "one picture at a time: {first:?}");
        assert!(!first[0].0.ends_with("notes.txt"));

        std::thread::sleep(std::time::Duration::from_millis(1100));
        r.tick_animations(0.1);
        let fading = drawn(&mut r, &store);
        assert_eq!(fading.len(), 2, "old picture under the new one while fading: {fading:?}");
        assert_eq!(fading[0].0, first[0].0);
        assert_ne!(fading[1].0, first[0].0, "never the same picture twice in a row");
        assert!(fading[1].1 < fading[0].1);

        r.tick_animations(2.0);
        let settled = drawn(&mut r, &store);
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].0, fading[1].0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_or_missing_folder_draws_nothing() {
        let dir = picture_dir(&[]);
        let (mut r, store) = renderer_for(&dir, 60.0);
        assert!(drawn(&mut r, &store).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod grid_swipe_tests {
    use super::*;
    use crate::vr::overlay::VrPointerEvent;

    #[test]
    fn swiping_inside_a_paged_app_grid_turns_its_page() {
        let manifest: SkinManifest = serde_json::from_str(
            r##"{
              "schema_version": 3, "id": "gs", "name": "Gs", "version": "1.0.0",
              "canvas": { "width": 400, "height": 300 },
              "colors": { "sky": { "label": "Sky", "accent": "#38bdf8" } },
              "root": { "type": "col", "w": 400, "h": 300, "children": [
                { "type": "widget_grid", "w": 400, "h": 200, "columns": 2, "rows": 1 }
              ] },
              "states": {}
            }"##,
        )
        .expect("manifest");
        let mut r = NativeSkinRenderer::new(manifest, &SkinConfig::default()).expect("renderer");
        let store = WidgetStateStore::new();
        let apps: Vec<Value> = (0..5)
            .map(|i| {
                serde_json::json!({
                    "widget_id": format!("app{i}"), "widget_name": format!("App {i}"),
                    "action_name": "open", "label": format!("App {i}"),
                    "on_click": format!("noop:{i}"), "favorite": false
                })
            })
            .collect();
        store.set("_registry", "widget_actions", Value::Array(apps));
        r.render_gpu_commands(&store);
        assert_eq!(r.paged_grids.len(), 1, "five apps, two per page");
        assert_eq!(r.paged_grid_at(200.0, 100.0), Some((0, 3)));

        let swipe = |r: &mut NativeSkinRenderer, from: f32, to: f32| {
            r.handle_pointer(VrPointerEvent::ButtonDown { x: from, y: 100.0, button: 0 });
            r.handle_pointer(VrPointerEvent::Move { hand: 0, x: to, y: 102.0 });
            r.handle_pointer(VrPointerEvent::ButtonUp { x: to, y: 102.0, button: 0 });
            r.render_gpu_commands(&store);
        };
        swipe(&mut r, 300.0, 120.0);
        assert_eq!(r.grid_page, 1, "swipe left goes to the next page");
        swipe(&mut r, 120.0, 300.0);
        swipe(&mut r, 120.0, 300.0);
        assert_eq!(r.grid_page, 2, "swipe right from the first page wraps to the last");

        // Outside the grid nothing turns.
        r.handle_pointer(VrPointerEvent::ButtonDown { x: 300.0, y: 260.0, button: 0 });
        r.handle_pointer(VrPointerEvent::Move { hand: 0, x: 120.0, y: 262.0 });
        r.handle_pointer(VrPointerEvent::ButtonUp { x: 120.0, y: 262.0, button: 0 });
        assert_eq!(r.grid_page, 2);
    }
}

#[cfg(test)]
mod design_feature_tests {
    use super::*;

    fn render(root_children: &str) -> Vec<UiDrawCmd> {
        let manifest: SkinManifest = serde_json::from_str(&format!(
            r##"{{
              "schema_version": 3, "id": "df", "name": "Df", "version": "1.0.0",
              "canvas": {{ "width": 400, "height": 300 }},
              "colors": {{ "sky": {{ "label": "Sky", "accent": "#102030" }} }},
              "root": {{ "type": "col", "w": 400, "h": 300, "children": [ {root_children} ] }},
              "states": {{}}
            }}"##
        ))
        .expect("manifest");
        let mut r = NativeSkinRenderer::new(manifest, &SkinConfig::default()).expect("renderer");
        r.render_gpu_commands(&WidgetStateStore::new()).2.to_vec()
    }

    fn texts(cmds: &[UiDrawCmd], wanted: &str) -> Vec<(f32, f32, [u8; 4])> {
        cmds.iter()
            .filter_map(|c| match c {
                UiDrawCmd::Text { text, x, y, rgba, .. } if text == wanted => Some((*x, *y, *rgba)),
                _ => None,
            })
            .collect()
    }

    #[cfg(windows)]
    #[test]
    fn cpu_fallback_draws_tracked_text_with_gpu_effects_requested() {
        let manifest: SkinManifest = serde_json::from_value(serde_json::json!({
            "schema_version":3,"id":"cpu","name":"CPU","version":"1",
            "canvas":{"width":240,"height":128},"root":{"type":"col","children":[
                {"type":"text","x":8,"y":8,"text":"INK","size":28,"letter_spacing":4,"glow":"accent","blend":"add"},
                {"type":"arc","x":8,"y":80,"w":40,"h":40,"cap":"round","glow":"accent"}
            ]}
        })).unwrap();
        let mut renderer = NativeSkinRenderer::new(manifest, &SkinConfig::default()).unwrap();
        let (w, _, pixels, _) = renderer.render(&WidgetStateStore::new());
        assert!(pixels[..(48*w*4) as usize].chunks_exact(4).any(|p| p[3] > 200));
        assert!(pixels[(80*w*4) as usize..].iter().all(|&v| v == 0));
    }

    #[test]
    fn embed_options_control_only_the_outer_card() {
        for populated in [false, true] {
            for (option, alpha) in [(serde_json::json!({}), Some(200)),
                (serde_json::json!({"card":false}), None), (serde_json::json!({"solid":false}), Some(50))] {
                let mut embed = serde_json::json!({"type":"widget_embed","empty_text":"content","w":120,"h":60});
                embed.as_object_mut().unwrap().extend(option.as_object().unwrap().clone());
                let manifest = serde_json::from_value(serde_json::json!({
                    "schema_version":3,"id":"embed","name":"Embed","version":"1",
                    "style":{"surface_color":"#123456c8"},"root":embed
                })).unwrap();
                let mut r = NativeSkinRenderer::new(manifest, &SkinConfig::default()).unwrap();
                if populated {
                    let node = serde_json::from_value(serde_json::json!({"type":"col","card":"surface","solid":true,
                        "children":[{"type":"text","text":"content"}]})).unwrap();
                    r.set_widget_embeds(HashMap::from([(("app".into(),"default".into()),node)]));
                }
                r.set_backdrop_opacity(0.25);
                let cmds = r.render_gpu_commands(&WidgetStateStore::new()).2;
                assert_eq!(cmds.iter().find_map(|c| match c {
                    UiDrawCmd::RoundedCard { fill_rgba, .. } => Some(fill_rgba[3]), _ => None
                }), alpha);
                assert!(texts(cmds, "content")[0].2[3] > 200);
            }
        }
    }

    #[test]
    fn switched_presets_resolve_named_ink_and_inherited_window_colors() {
        let manifest: SkinManifest = serde_json::from_value(serde_json::json!({
            "schema_version":3,"id":"presets","name":"Presets","version":"1",
            "root":{"type":"col"},"windows":{"tools":{"root":{"type":"col"},"palette":{"text":"#ffffff"}}},
            "colors":{"a":{"label":"A","palette":{"ink_edge":"#ff8000","text":"#112233"}},
                "b":{"label":"B","palette":{"ink_edge":"#0080ff80","accent":"#445566","button_hover_bg":"#334455"}}}
        })).unwrap();
        let snapshot = crate::build_theme_snapshot(&manifest, "b");
        assert_eq!(snapshot["colors"]["accent"], "#445566ff");
        assert_eq!(snapshot["colors"]["ink_edge"], "#0080ff80");
        let mut win = NativeSkinRenderer::for_floating_window(&manifest, &manifest.windows["tools"], "a").unwrap();
        assert_eq!(resolve_color("ink_edge/50", &win.resolve_palette()), [255, 128, 0, 128]);
        assert_eq!(win.resolve_palette().text, [255; 4]);
        win.set_theme("b");
        let p = win.resolve_palette();
        assert_eq!(resolve_color("ink_edge/50", &p), [0, 128, 255, 64]);
        assert_eq!(p.accent, [0x44, 0x55, 0x66, 255]);
        assert_eq!(p.button_hover_bg, [0x33, 0x44, 0x55, 255]);
        assert_eq!(resolve_color("missing", &p), p.text);
    }

    #[test]
    fn window_palette_is_local_and_inherits_missing_tokens() {
        let manifest: SkinManifest = serde_json::from_value(serde_json::json!({
            "schema_version":3,"id":"palette","name":"Palette","version":"1",
            "root":{"type":"col"},"style":{"text_color":"#ffffff","muted_color":"#987654"},
            "windows":{"tools":{"root":{"type":"col"},
                "palette":{"text":"#123456","accent":"#ffeedd","button_bg":"#fedcba80"}}}
        })).unwrap();
        let face = NativeSkinRenderer::new(manifest.clone(), &SkinConfig::default()).unwrap();
        let win = NativeSkinRenderer::for_floating_window(&manifest, &manifest.windows["tools"], "cyan").unwrap();
        let p = win.resolve_palette();
        assert_eq!(p.text, [0x12, 0x34, 0x56, 255]);
        assert_eq!(p.border, [255, 0xee, 0xdd, 115]);
        assert_eq!(p.button_bg, [0xfe, 0xdc, 0xba, 128]);
        assert_eq!(p.muted, face.resolve_palette().muted);
        assert_eq!(face.resolve_palette().text, [255; 4]);
    }

    #[test]
    fn private_face_and_signed_tracking_match_drawn_layout() {
        let dir = std::env::temp_dir().join(format!("wristrig-font-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("fonts")).unwrap();
        let font_file = dir.join("fonts/display.ttf");
        std::fs::copy(Path::new(&std::env::var_os("WINDIR").unwrap()).join("Fonts/georgia.ttf"), &font_file).unwrap();
        std::fs::write(dir.join("bad.ttf"), b"invalid").unwrap();
        let manifest = serde_json::from_value(serde_json::json!({
            "schema_version":3,"id":"font","name":"Font","version":"1",
            "fonts":{"display":"fonts/display.ttf","absent":"missing.ttf","invalid":"bad.ttf",
                "escape":"fonts/../fonts/display.ttf","absolute":font_file},
            "root":{"type":"col","children":[
                {"type":"text","text":"0000","font":"display","letter_spacing":-2,"size":40,"w":200,"align":"right"},
                {"type":"button","label":"GO","sublabel":"detail","badge":"tag","font":"display","on_click":"go"}
            ]}
        })).unwrap();
        let mut renderer = NativeSkinRenderer::new(manifest, &SkinConfig::default()).unwrap();
        renderer.set_theme_dir(dir.clone());
        assert_eq!(renderer.theme_fonts.len(), 1);
        let cpu = renderer.measure_theme_text(Some("display"), "0000", 40.0, 0.0).0;
        renderer.gpu_mode = true;
        let width = |spacing| renderer.measure_theme_text(Some("display"), "0000", 40.0, spacing).0;
        let plain = width(0.0);
        assert!((plain - cpu).abs() < 0.1);
        assert!((width(4.0) - plain - 12.0).abs() < 0.1);
        assert!((width(-2.0) - plain + 6.0).abs() < 0.1);
        let (_, _, cmds, _) = renderer.render_gpu_commands(&WidgetStateStore::new());
        assert!(cmds.iter().any(|c| matches!(c, UiDrawCmd::Text { text, layout: Some(l), x, .. }
            if text == "0000" && (*x + l.width - 200.0).abs() < 0.1)));
        assert!(cmds.iter().any(|c| matches!(c, UiDrawCmd::Text { text, layout: Some(_), .. } if text == "GO")));
        for label in ["tag", "detail"] {
            assert!(cmds.iter().any(|c| matches!(c, UiDrawCmd::Text { text, layout: Some(_), .. } if text == label)));
        }
        let mut reload = renderer.manifest().clone();
        reload.fonts.clear();
        renderer.reload_manifest(reload, dir.clone());
        assert!(renderer.theme_fonts.is_empty());
        drop(renderer);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn additive_card_ends_before_its_children() {
        let cmds = render(r#"{"type":"row","card":"surface","blend":"add","children":[
            {"type":"text","text":"normal"},{"type":"line","blend":"add"}]}"#);
        let states: Vec<_> = cmds.iter().filter_map(|c| match c {
            UiDrawCmd::SetAdditive(v) => Some(*v), _ => None,
        }).collect();
        assert_eq!(states, [true, false, true, false]);
        let child = cmds.iter().position(|c| matches!(c, UiDrawCmd::Text { text, .. } if text == "normal")).unwrap();
        assert!(matches!(cmds[child - 1], UiDrawCmd::SetAdditive(false)));
    }

    #[test]
    fn text_is_measured_at_the_size_direct2d_draws_it() {
        // Segoe UI digits are 1104 of 2048 units wide: "00" at 100 px is about 107.8 px.
        let Ok(bytes) = std::fs::read(r"C:\Windows\Fonts\segoeui.ttf") else { return };
        let font = FontVec::try_from_vec(bytes).unwrap();
        let w = measure_text_width(&font, "00", 100.0);
        assert!((w - 107.8).abs() < 1.5, "measured {w}");
    }

    #[test]
    fn colours_take_an_opacity_after_a_slash() {
        let cmds = render(r##"{ "type": "text", "text": "A", "color": "accent/50" },
                              { "type": "text", "text": "B", "color": "#ffffff/10" },
                              { "type": "text", "text": "C", "color": "accent" }"##);
        assert_eq!(texts(&cmds, "A")[0].2, [0x10, 0x20, 0x30, 128]);
        assert_eq!(texts(&cmds, "B")[0].2, [255, 255, 255, 26]);
        assert_eq!(texts(&cmds, "C")[0].2, [0x10, 0x20, 0x30, 255]);
    }

    #[test]
    fn outline_glow_and_shadow_are_drawn_behind_the_letters() {
        let plain = render(r##"{ "type": "text", "text": "T", "size": 30 }"##);
        assert_eq!(texts(&plain, "T").len(), 1);

        let cmds = render(
            r##"{ "type": "text", "text": "T", "size": 30, "color": "#ffffff",
                  "outline": "#000000", "outline_width": 2, "glow": "accent", "shadow": "#000000/50", "shadow_offset": [3, 4] }"##,
        );
        let drawn = texts(&cmds, "T");
        let (x, y, top) = *drawn.last().unwrap();
        assert_eq!(top, [255, 255, 255, 255], "the letters themselves come last");
        assert_eq!(drawn.len(), 1 + 8 + 1, "shadow, outline ring, text");
        assert!(drawn.iter().any(|(sx, sy, c)| (sx - x - 3.0).abs() < 0.01 && (sy - y - 4.0).abs() < 0.01 && c[3] == 128));
        let outline: Vec<_> = drawn.iter().filter(|(_, _, c)| *c == [0, 0, 0, 255]).collect();
        assert_eq!(outline.len(), 8);
        assert!(outline.iter().all(|(ox, oy, _)| ((ox - x).hypot(oy - y) - 2.0).abs() < 0.01));
        assert!(matches!(&cmds[0], UiDrawCmd::Glow { source, radius } if *radius == 10.0 && matches!(**source, UiDrawCmd::Text { rgba: [0x10, 0x20, 0x30, 255], .. })));
    }

    #[test]
    fn lines_and_arcs_are_drawn_with_an_optional_glow() {
        let cmds = render(
            r##"{ "type": "line", "w": 200, "h": 10, "color": "#ff0000", "thickness": 2 },
                { "type": "line", "w": 100, "h": 50, "dir": "down", "glow": "accent" },
                { "type": "arc", "w": 100, "h": 100, "start": 90, "sweep": 180, "thickness": 4, "color": "#00ff00" }"##,
        );
        let lines: Vec<_> = cmds.iter().filter_map(|c| match c {
            UiDrawCmd::Line { x1, y1, x2, y2, width, rgba, .. } => Some((*x1, *y1, *x2, *y2, *width, *rgba)),
            _ => None,
        }).collect();
        assert_eq!(lines.len(), 2, "one core per line");
        assert_eq!((lines[0].1, lines[0].3), (lines[0].1, lines[0].1), "horizontal");
        assert_eq!(lines[0].2 - lines[0].0, 200.0);
        assert_eq!(lines[0].5, [255, 0, 0, 255]);
        assert!(cmds.iter().any(|c| matches!(c, UiDrawCmd::Glow { source, .. } if matches!(**source, UiDrawCmd::Line { .. }))));
        assert!(lines[1].3 > lines[1].1 && lines[1].2 > lines[1].0);

        let arcs: Vec<_> = cmds.iter().filter_map(|c| match c {
            UiDrawCmd::Arc { r, start_deg, sweep_deg, rgba, .. } => Some((*r, *start_deg, *sweep_deg, *rgba)),
            _ => None,
        }).collect();
        assert_eq!(arcs, vec![(48.0, 90.0, 180.0, [0, 255, 0, 255])]);


    }

    #[test]
    fn buttons_can_centre_and_colour_their_label() {
        let cmds = render(
            r##"{ "type": "button", "w": 300, "h": 60, "label": "GO", "on_click": "noop" },
                { "type": "button", "w": 300, "h": 60, "label": "OK", "text_align": "center", "text_color": "#ff00ff", "on_click": "noop" }"##,
        );
        let go = texts(&cmds, "GO")[0];
        let ok = texts(&cmds, "OK")[0];
        assert!(go.0 < 40.0, "plain rectangular buttons keep their label on the left: {go:?}");
        assert!(ok.0 > 120.0 && ok.0 < 160.0, "centred: {ok:?}");
        assert_eq!(ok.2, [255, 0, 255, 255]);
    }

    #[test]
    fn pictures_carry_their_tint_and_corner_radius() {
        let dir = std::env::temp_dir().join(format!("wristrig-tint-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        image::RgbaImage::from_pixel(4, 4, image::Rgba([255, 255, 255, 255])).save(dir.join("p.png")).unwrap();
        let manifest: SkinManifest = serde_json::from_str(
            r##"{
              "schema_version": 3, "id": "ti", "name": "Ti", "version": "1.0.0",
              "canvas": { "width": 200, "height": 200 },
              "colors": { "sky": { "label": "Sky", "accent": "#102030" } },
              "root": { "type": "col", "w": 200, "h": 200, "children": [
                { "type": "image", "w": 50, "h": 50, "src": "p.png", "tint": "accent/50", "radius": 25 }
              ] },
              "states": {}
            }"##,
        )
        .unwrap();
        let mut r = NativeSkinRenderer::new(manifest, &SkinConfig::default()).unwrap();
        r.set_theme_dir(dir.clone());
        let cmds = r.render_gpu_commands(&WidgetStateStore::new()).2.to_vec();
        let found = cmds.iter().any(|c| matches!(c, UiDrawCmd::Image { tint: Some([0x10, 0x20, 0x30, 128]), radius, .. } if *radius == 25.0));
        assert!(found, "{cmds:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, windows))]
#[path = "feature_sheet.rs"]
mod feature_sheet;

/// The app that types into other apps' fields.
pub const TEXT_INPUT_APP: &str = "keyboard";

/// `text_input:<app>:<target>[:<value_key>]`: ask the keyboard app to type into a field of
/// another app. `value_key` (e.g. `desktop.pwa_url`) names the text the field holds now.
fn text_input_command(rest: &str) -> Option<SkinUiCommand> {
    let mut parts = rest.splitn(3, ':');
    let (widget, target) = (parts.next()?, parts.next()?);
    if widget.is_empty() || target.is_empty() {
        return None;
    }
    Some(SkinUiCommand::WidgetEvent {
        widget_id: TEXT_INPUT_APP.to_string(),
        event: "text_target".to_string(),
        target: format!("{widget}:{target}"),
        value: Some(serde_json::json!({
            "widget": widget,
            "target": target,
            "value_key": parts.next().unwrap_or(""),
        })),
    })
}

#[cfg(test)]
mod text_input_tests {
    use super::*;

    #[test]
    fn a_field_press_becomes_a_request_to_the_keyboard_app() {
        let Some(SkinUiCommand::WidgetEvent { widget_id, event, target, value }) =
            text_input_command("desktop:pwa_url:desktop.pwa_url")
        else {
            panic!("expected a widget event")
        };
        assert_eq!((widget_id.as_str(), event.as_str(), target.as_str()), ("keyboard", "text_target", "desktop:pwa_url"));
        let value = value.unwrap();
        assert_eq!(value["widget"], "desktop");
        assert_eq!(value["target"], "pwa_url");
        assert_eq!(value["value_key"], "desktop.pwa_url");

        assert!(text_input_command("desktop:pwa_url").is_some(), "the current text is optional");
        assert!(text_input_command("desktop").is_none());
        assert!(text_input_command(":x").is_none());
    }
}

impl From<f32> for TextStyle {
    fn from(spacing: f32) -> Self {
        Self { spacing, ..Self::default() }
    }
}

/// `"upper"` / `"lower"` change the case of a text; anything else leaves it alone.
fn apply_case(text: String, case: Option<&str>) -> String {
    match case {
        Some("upper") => text.to_uppercase(),
        Some("lower") => text.to_lowercase(),
        _ => text,
    }
}

#[cfg(test)]
mod typography_tests {
    use super::*;

    #[test]
    fn fonts_are_declared_as_a_file_or_with_adjustments() {
        let fonts: HashMap<String, crate::skin::FontSpec> = serde_json::from_str(
            r#"{ "a": "fonts/A.ttf", "b": { "file": "fonts/B.ttf", "weight": 700, "shift_y": -0.08 }, "c": { "file": "fonts/C.ttf" } }"#,
        )
        .unwrap();
        assert_eq!((fonts["a"].file(), fonts["a"].weight(), fonts["a"].shift_y()), ("fonts/A.ttf", None, 0.0));
        assert_eq!((fonts["b"].file(), fonts["b"].weight(), fonts["b"].shift_y()), ("fonts/B.ttf", Some(700), -0.08));
        assert_eq!((fonts["c"].weight(), fonts["c"].shift_y()), (None, 0.0));
    }

    #[cfg(windows)]
    #[test]
    fn a_shifted_font_moves_its_glow_with_its_letters() {
        let Some(windir) = std::env::var_os("WINDIR") else { return };
        let dir = std::env::temp_dir().join(format!("wristrig-shift-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("fonts")).unwrap();
        if std::fs::copy(std::path::Path::new(&windir).join("Fonts/georgia.ttf"), dir.join("fonts/d.ttf")).is_err() {
            return;
        }
        let manifest: SkinManifest = serde_json::from_str(
            r##"{ "schema_version": 3, "id": "sh", "name": "Sh", "version": "1.0.0",
                 "canvas": { "width": 400, "height": 200 }, "colors": { "a": { "label": "A", "accent": "#ffffff" } },
                 "fonts": { "d": { "file": "fonts/d.ttf", "shift_y": 0.5 } },
                 "root": { "type": "col", "children": [
                   { "type": "text", "text": "Lit", "size": 40, "font": "d", "glow": "accent" }
                 ] }, "states": {} }"##,
        )
        .unwrap();
        let mut r = NativeSkinRenderer::new(manifest, &SkinConfig::default()).unwrap();
        r.set_theme_dir(dir.clone());
        let cmds = r.render_gpu_commands(&WidgetStateStore::new()).2.to_vec();
        let letters = cmds.iter().find_map(|c| match c { UiDrawCmd::Text { y, .. } => Some(*y), _ => None }).unwrap();
        let light = cmds.iter().find_map(|c| match c {
            UiDrawCmd::Glow { source, .. } => match source.as_ref() { UiDrawCmd::Text { y, .. } => Some(*y), _ => None },
            _ => None,
        }).unwrap();
        assert_eq!(letters, light);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn case_changes_the_filled_in_text() {
        assert_eq!(apply_case("Wed Dec 09".into(), Some("upper")), "WED DEC 09");
        assert_eq!(apply_case("Wed Dec 09".into(), Some("lower")), "wed dec 09");
        assert_eq!(apply_case("Wed".into(), Some("title")), "Wed");
        assert_eq!(apply_case("Wed".into(), None), "Wed");
    }

    #[cfg(windows)]
    #[test]
    fn weight_and_italic_reach_the_built_in_fonts() {
        let manifest: SkinManifest = serde_json::from_str(
            r##"{ "schema_version": 3, "id": "ty", "name": "Ty", "version": "1.0.0",
                 "canvas": { "width": 600, "height": 200 }, "colors": { "a": { "label": "A", "accent": "#ffffff" } },
                 "root": { "type": "col", "children": [
                   { "type": "text", "text": "wide {x.none}", "size": 40, "case": "upper" },
                   { "type": "text", "text": "Weight", "size": 40, "weight": 300 },
                   { "type": "text", "text": "Weight", "size": 40, "weight": 900 },
                   { "type": "text", "text": "Weight", "size": 40, "italic": true }
                 ] }, "states": {} }"##,
        )
        .unwrap();
        let mut r = NativeSkinRenderer::new(manifest, &SkinConfig::default()).unwrap();
        let cmds = r.render_gpu_commands(&WidgetStateStore::new()).2.to_vec();
        let texts: Vec<(String, Option<f32>)> = cmds.iter().filter_map(|c| match c {
            UiDrawCmd::Text { text, layout, .. } => Some((text.clone(), layout.as_ref().map(|l| l.width))),
            _ => None,
        }).collect();
        assert!(texts[0].0.starts_with("WIDE"), "{texts:?}");
        assert!(texts[0].1.is_none(), "plain text keeps the fast path");
        let (light, black, italic) = (texts[1].1.unwrap(), texts[2].1.unwrap(), texts[3].1.unwrap());
        assert!(black > light + 4.0, "900 is set wider than 300: {light} vs {black}");
        assert!(italic > 0.0);
    }
}
