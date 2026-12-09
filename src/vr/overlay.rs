//! SteamVR / OpenVR overlay backend with:
//! - Flicker-free persistent Direct3D 11 texture updates (`SetOverlayTexture`)
//! - Dynamic vertical bounds cropping (`SetOverlayTextureBounds`) for shade/watch/expanded states
//! - Custom raycast pointer (`VROverlayInputMethod_None` to avoid triggering AFK in VRChat)
//! - Selective `IVRInput` priority capture to prevent click/scroll bleed-through into VR games

use std::collections::HashMap;
use std::ffi::CString;
use std::path::Path;

use anyhow::{Result, bail};
use tracing::{debug, info, warn};

use crate::config::{WristConfig, WristHand, WristPreset};
use crate::events::DeviceBattery;
use crate::skin::SkinAnchor;
use crate::skin::d2d::UiDrawCmd;
use crate::skin::transition;
use crate::vr::gaze::{GazeHysteresis, GazeState};
use crate::vr::input::VrInputManager;
use crate::vr::openvr_ffi::{
    COLOR_SPACE_AUTO, HmdMatrix34_t, K_UN_MAX_TRACKED_DEVICE_COUNT,
    K_UN_TRACKED_DEVICE_INDEX_HMD, K_UN_TRACKED_DEVICE_INDEX_INVALID, OpenVrClient,
    PROP_DEVICE_BATTERY_PERCENTAGE_FLOAT, PROP_DEVICE_IS_CHARGING_BOOL, TEXTURE_TYPE_DIRECTX,
    TRACKED_CONTROLLER_ROLE_LEFT_HAND, TRACKED_CONTROLLER_ROLE_RIGHT_HAND,
    TRACKING_UNIVERSE_STANDING, Texture_t, TrackedDevicePose_t, VR_EVENT_QUIT,
    VR_OVERLAY_FLAG_IS_PREMULTIPLIED, VR_OVERLAY_INPUT_METHOD_NONE, VREvent_t, VROverlayHandle_t,
    VRTextureBounds_t, matrix34_axis_x, matrix34_axis_y, matrix34_axis_z, matrix34_forward_neg_z,
    matrix34_from_euler_translation, matrix34_inverse_rigid, matrix34_mul,
    matrix34_to_euler_translation, matrix34_transform_dir, matrix34_translation,
};

/// Pointer input event emitted by WristRig's custom raycast + IVRInput pipeline.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub enum VrPointerEvent {
    Move { hand: u8, x: f32, y: f32 },
    Leave { hand: u8 },
    ButtonDown { x: f32, y: f32, button: u32 },
    ButtonRepeat { x: f32, y: f32 },
    ButtonUp { x: f32, y: f32, button: u32 },
    Scroll { x: f32, y: f32, dy: f32 },
}

/// Identifies whether a pointer event hit the wrist overlay, a 3D floating window,
/// or a zero-copy GPU video overlay attached to a floating window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VrPointerTarget {
    Main,
    Floating(String),
    FloatingResizeHandle(String),
    FloatingVideo {
        win_id: String,
        widget_id: String,
        target: String,
    },
}

/// Pointer event paired with its target overlay.
#[derive(Debug, Clone)]
pub struct TargetedPointerEvent {
    pub target: VrPointerTarget,
    pub event: VrPointerEvent,
}

/// Per-frame VR tracking, battery, gaze, and pointer output.
#[derive(Debug, Clone)]
pub struct VrTickOutput {
    pub gaze: GazeState,
    pub hmd_battery: DeviceBattery,
    pub left_battery: DeviceBattery,
    pub right_battery: DeviceBattery,
    pub pointer_events: Vec<TargetedPointerEvent>,
    pub grabbed_wrist_config: Option<WristConfig>,
    pub toggle_keyboard_requested: bool,
    pub quit_requested: bool,
}

#[derive(Clone)]
struct ActiveGrab {
    hand_idx: usize,
    target: VrPointerTarget,
    /// Panel transform relative to the grabbing controller at the moment grip was pressed.
    rel_to_pointer: HmdMatrix34_t,
}

#[derive(Clone)]
struct ActiveResize {
    hand_idx: usize,
    win_id: String,
    start_width_m: f32,
    start_dist: f32,
    plane_mat: HmdMatrix34_t,
}

/// A floating window that was closed and is playing its close animation before it is destroyed.
struct ClosingOverlay {
    id: String,
    slot: FloatingOverlaySlot,
    progress: f32,
    start_opacity: f32,
}

/// Easing curve a window open style uses.
fn open_anim_easing(style: &str) -> &'static str {
    match style {
        "pop" => "back",
        "drop" => "bounce",
        _ => "out",
    }
}

/// Pose of a floating window at `p` of its open animation (0 = start pose, 1 = at rest; curves
/// that overshoot go past 1): `(width factor, metres along the window's right axis, metres up)`.
fn open_anim_pose(style: &str, start_scale: f32, p: f32) -> (f32, f32, f32) {
    let s0 = start_scale.clamp(0.5, 1.0);
    let away = 1.0 - p;
    match style {
        "scale_fade" | "pop" => ((s0 + (1.0 - s0) * p).max(0.05), 0.0, 0.0),
        "zoom_out" => ((1.0 + (1.0 - s0) * away).max(0.05), 0.0, 0.0),
        "slide_up" => (1.0, 0.0, -0.045 * away),
        "slide_down" => (1.0, 0.0, 0.045 * away),
        "drop" => (1.0, 0.0, 0.09 * away),
        "slide_left" => (1.0, 0.06 * away, 0.0),
        "slide_right" => (1.0, -0.06 * away, 0.0),
        _ => (1.0, 0.0, 0.0),
    }
}

impl FloatingOverlaySlot {
    /// Hand the open-animation pose at `p` to SteamVR.
    unsafe fn apply_open_anim_pose(&self, ov: &crate::vr::openvr_ffi::VR_IVROverlay_FnTable, p: f32) {
        let (width_factor, right, up) = open_anim_pose(&self.open_anim_style, self.open_anim_scale, p);
        unsafe {
            if matches!(self.open_anim_style.as_str(), "scale_fade" | "pop" | "zoom_out") {
                let w = self.width_meters * width_factor;
                let _ = (ov.SetOverlayWidthInMeters)(self.handle, w);
                if let Some(vh) = self.video_handle {
                    let _ = (ov.SetOverlayWidthInMeters)(vh, w);
                }
            } else if matches!(
                self.open_anim_style.as_str(),
                "slide_up" | "slide_down" | "drop" | "slide_left" | "slide_right"
            ) {
                let mut m = self.world_transform;
                for row in 0..3 {
                    m.m[row][3] += m.m[row][0] * right;
                }
                m.m[1][3] += up;
                let _ = (ov.SetOverlayTransformAbsolute)(self.handle, TRACKING_UNIVERSE_STANDING, &m);
            }
        }
    }
}

/// The main panel and every floating window share one sort order, so SteamVR draws them
/// back to front by distance. With different orders the higher one is painted over the other
/// wherever they overlap, even when it is the farther of the two: a menu behind the wrist then
/// smears its translucent background across the panel in front of it.
const WINDOW_SORT_ORDER: u32 = 10;

struct FloatingOverlaySlot {
    handle: VROverlayHandle_t,
    world_transform: HmdMatrix34_t,
    width_meters: f32,
    open_anim: f32,
    open_anim_style: String,
    open_anim_ms: u32,
    open_anim_scale: f32,
    /// `"none"`, `"fade"` or `"reverse"` (the open animation backwards).
    close_anim_style: String,
    close_anim_ms: u32,
    curvature: f32,
    locked: bool,
    canvas_width: u32,
    canvas_height: u32,
    active_content_height: u32,
    opacity: f32,
    toolbar_alpha: f32,
    toolbar_visible: bool,
    toolbar_hover_until: Option<std::time::Instant>,
    hidden: bool,
    video_handle: Option<VROverlayHandle_t>,
    video_world_transform: HmdMatrix34_t,
    video_aspect: f32,
    video_shared_handle: u64,
    video_failed_handle: u64,
    /// The video overlay was hidden because its picture went away; show it with the next one.
    video_blanked: bool,
    video_widget_id: Option<String>,
    video_target: Option<String>,
    #[cfg(target_os = "windows")]
    video_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    #[cfg(target_os = "windows")]
    video_local_tex: Option<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>,
    #[cfg(target_os = "windows")]
    video_d3d11: Option<d3d11_tex::D3d11TextureUploader>,
    #[cfg(target_os = "windows")]
    d3d11: Option<d3d11_tex::D3d11TextureUploader>,
}

/// Real SteamVR overlay backend powered by `openvr_api.dll` + D3D11 + custom raycast + IVRInput.
pub struct OpenVrOverlayBackend {
    client: OpenVrClient,
    handle: VROverlayHandle_t,
    dot_handles: [Option<VROverlayHandle_t>; 2],
    dot_visible: [bool; 2],
    laser_handles: [Option<VROverlayHandle_t>; 2],
    laser_visible: [bool; 2],
    resize_handle: Option<VROverlayHandle_t>,
    resize_handle_visible: bool,
    input_mgr: Option<VrInputManager>,
    config: WristConfig,
    canvas_width: u32,
    canvas_height: u32,
    active_content_height: u32,
    anchor: SkinAnchor,
    anchor_base_height_m: Option<f32>,
    base_relative_transform: HmdMatrix34_t,
    relative_transform: HmdMatrix34_t,
    attached_device: u32,
    /// The absolute pose of a world-mounted panel has been handed to SteamVR.
    world_applied: bool,
    /// The user hid the main panel (long press); it stays hidden until toggled again.
    main_hidden: bool,
    /// 1 = main panel shown, 0 = hidden; eases towards `main_hidden` so the panel fades.
    main_hide_fade: f32,
    /// Floating windows that "hide everything" hid, to bring back on the next toggle.
    all_hidden_restore: Option<Vec<String>>,
    is_visible: bool,
    last_hover_targets: [Option<VrPointerTarget>; 2],
    smoothed_pointer: [Option<(VrPointerTarget, f32, f32)>; 2],
    pressed_targets: [Option<(VrPointerTarget, f32, f32)>; 2],
    active_grab: Option<ActiveGrab>,
    active_resize: Option<ActiveResize>,
    last_hmd_mat: Option<HmdMatrix34_t>,
    floating: HashMap<String, FloatingOverlaySlot>,
    /// Closed windows still fading out.
    closing: Vec<ClosingOverlay>,
    hud_notif_handle: Option<VROverlayHandle_t>,
    hud_notif_visible: bool,
    hud_notif_alpha: f32,
    hud_notif_position: String,
    #[cfg(target_os = "windows")]
    hud_notif_d3d11: Option<d3d11_tex::D3d11TextureUploader>,
    gaze: GazeHysteresis,
    #[cfg(target_os = "windows")]
    d3d11: Option<d3d11_tex::D3d11TextureUploader>,
    /// Recycled D3D11 UI & video devices so we NEVER destroy an `ID3D11Device` while SteamVR/AMD
    /// driver (`amdxx64.dll`) may still hold compositor references to previously bound textures.
    #[cfg(target_os = "windows")]
    recycled_d3d11: Vec<d3d11_tex::D3d11TextureUploader>,
    #[cfg(target_os = "windows")]
    recycled_video_d3d11: Vec<d3d11_tex::D3d11TextureUploader>,
}

impl OpenVrOverlayBackend {
    pub fn connect(
        config: WristConfig,
        canvas_width: u32,
        canvas_height: u32,
        actions_manifest_path: &Path,
    ) -> Result<Self> {
        let client = OpenVrClient::init_overlay()?;
        let key = CString::new("wristrig.overlay.main").expect("valid CString");
        let name = CString::new("WristRig").expect("valid CString");

        let mut handle: VROverlayHandle_t = 0;
        let err = unsafe { ((*client.overlay).CreateOverlay)(key.as_ptr(), name.as_ptr(), &mut handle) };
        if err != 0 {
            bail!(
                "OpenVR CreateOverlay failed: {}",
                client.overlay_error_name(err)
            );
        }

        let dot_handles = [
            create_pointer_dot_overlay(&client, "left", [255, 255, 255]),
            create_pointer_dot_overlay(&client, "right", [255, 255, 255]),
        ];
        let laser_handles = [
            create_laser_overlay(&client, "left", [255, 255, 255]),
            create_laser_overlay(&client, "right", [255, 255, 255]),
        ];
        let resize_handle = create_resize_handle_overlay(&client);

        let input_mgr = client.input.and_then(|input_ptr| {
            match VrInputManager::init(input_ptr, actions_manifest_path) {
                Ok(mgr) => Some(mgr),
                Err(err) => {
                    warn!(error = %err, "IVRInput unavailable; custom pointer click/scroll disabled");
                    None
                }
            }
        });

        let relative_transform = compute_wrist_transform(&config);
        let gaze = GazeHysteresis::new(config.show_angle_deg, config.hide_angle_deg);

        #[cfg(target_os = "windows")]
        let d3d11 = match d3d11_tex::D3d11TextureUploader::new() {
            Ok(up) => Some(up),
            Err(err) => {
                warn!(error = %err, "D3D11 texture uploader unavailable, falling back to SetOverlayRaw");
                None
            }
        };

        let mut backend = Self {
            client,
            handle,
            dot_handles,
            dot_visible: [false, false],
            laser_handles,
            laser_visible: [false, false],
            resize_handle,
            resize_handle_visible: false,
            input_mgr,
            config,
            canvas_width,
            canvas_height,
            active_content_height: canvas_height,
            anchor: SkinAnchor::Top,
            anchor_base_height_m: None,
            base_relative_transform: relative_transform,
            relative_transform,
            attached_device: K_UN_TRACKED_DEVICE_INDEX_INVALID,
            world_applied: false,
            main_hidden: false,
            main_hide_fade: 1.0,
            all_hidden_restore: None,
            is_visible: false,
            last_hover_targets: [None, None],
            smoothed_pointer: [None, None],
            pressed_targets: [None, None],
            active_grab: None,
            active_resize: None,
            last_hmd_mat: None,
            floating: HashMap::new(),
            closing: Vec::new(),
            hud_notif_handle: None,
            hud_notif_visible: false,
            hud_notif_alpha: 0.0,
            hud_notif_position: "bottom".to_string(),
            #[cfg(target_os = "windows")]
            hud_notif_d3d11: None,
            gaze,
            #[cfg(target_os = "windows")]
            d3d11,
            #[cfg(target_os = "windows")]
            recycled_d3d11: Vec::new(),
            #[cfg(target_os = "windows")]
            recycled_video_d3d11: Vec::new(),
        };

        backend.configure_overlay()?;
        info!(
            handle = backend.handle,
            canvas_width,
            canvas_height,
            hand = ?backend.config.hand,
            preset = ?backend.config.preset,
            "connected to SteamVR overlay (InputMethod_None + custom raycast)"
        );
        Ok(backend)
    }

    fn configure_overlay(&mut self) -> Result<()> {
        unsafe {
            let ov = &*self.client.overlay;
            let _ = (ov.SetOverlayWidthInMeters)(self.handle, self.config.mount_width());
            let _ = (ov.SetOverlayCurvature)(self.handle, self.config.curvature.clamp(0.0, 1.0));
            let _ = (ov.SetOverlaySortOrder)(self.handle, WINDOW_SORT_ORDER);
            // Keep InputMethod = None so SteamVR's built-in laser never triggers AFK in VRChat.
            let _ = (ov.SetOverlayInputMethod)(self.handle, VR_OVERLAY_INPUT_METHOD_NONE);
            // tiny-skia outputs premultiplied RGBA8, so mark premultiplied to prevent dark fringes.
            let _ = (ov.SetOverlayFlag)(self.handle, VR_OVERLAY_FLAG_IS_PREMULTIPLIED, true);
            let _ = (ov.SetOverlayAlpha)(self.handle, 0.0);
            let _ = (ov.HideOverlay)(self.handle);
        }
        self.apply_texture_bounds();
        Ok(())
    }

    /// Update the anchor edge (`top`, `bottom`, `center`) and canvas dimensions on skin switch.
    pub fn set_skin_metrics(&mut self, canvas_width: u32, canvas_height: u32, anchor: SkinAnchor) {
        self.canvas_width = canvas_width.max(1);
        self.canvas_height = canvas_height.max(1);
        self.anchor = anchor;
        self.anchor_base_height_m = None;
    }

    pub fn is_steamvr_autolaunch(&self) -> bool {
        self.client.is_steamvr_autolaunch()
    }

    pub fn set_steamvr_autolaunch(&self, enabled: bool) -> Result<bool> {
        self.client.set_steamvr_autolaunch(enabled)
    }

    fn current_anchor_delta_y(&self) -> f32 {
        let width_m = self.config.mount_width();
        let height_m = width_m * (self.active_content_height as f32 / self.canvas_width.max(1) as f32);
        let base_h = self.anchor_base_height_m.unwrap_or(height_m);
        match self.anchor {
            SkinAnchor::Top => -(height_m - base_h) * 0.5,
            SkinAnchor::Bottom => (height_m - base_h) * 0.5,
            SkinAnchor::Center => 0.0,
        }
    }

    /// Dynamically crop the overlay texture vertically and compensate Y so the anchor edge stays fixed.
    pub fn set_content_height(&mut self, height: u32) {
        let clamped = height.clamp(48, self.canvas_height);
        if clamped != self.active_content_height || self.anchor_base_height_m.is_none() {
            self.active_content_height = clamped;
            self.apply_texture_bounds();

            let width_m = self.config.mount_width();
            let height_m = width_m * (clamped as f32 / self.canvas_width.max(1) as f32);
            let base_h = *self.anchor_base_height_m.get_or_insert(height_m);

            let delta_y = match self.anchor {
                SkinAnchor::Top => -(height_m - base_h) * 0.5,
                SkinAnchor::Bottom => (height_m - base_h) * 0.5,
                SkinAnchor::Center => 0.0,
            };

            let shift = matrix34_from_euler_translation([0.0, 0.0, 0.0], [0.0, delta_y, 0.0]);
            self.relative_transform = matrix34_mul(&self.base_relative_transform, &shift);
            self.push_main_transform();
            debug!(active_content_height = clamped, delta_y, "updated anchor-locked overlay bounds");
        }
    }

    /// Hand the main panel's current transform to SteamVR: an absolute pose when it is mounted
    /// in the play space, otherwise relative to the device it is attached to.
    fn push_main_transform(&self) {
        unsafe {
            let ov = &*self.client.overlay;
            if self.config.hand == WristHand::World {
                if self.world_applied {
                    let _ = (ov.SetOverlayTransformAbsolute)(
                        self.handle,
                        TRACKING_UNIVERSE_STANDING,
                        &self.relative_transform,
                    );
                }
            } else if self.attached_device != K_UN_TRACKED_DEVICE_INDEX_INVALID {
                let _ = (ov.SetOverlayTransformTrackedDeviceRelative)(
                    self.handle,
                    self.attached_device,
                    &self.relative_transform,
                );
            }
        }
    }

    /// How solid panel backgrounds should be drawn (the user's opacity setting).
    pub fn backdrop_opacity(&self) -> f32 {
        self.config.opacity.clamp(0.0, 1.0)
    }

    /// Hide or show the main panel. Floating windows are left as they are.
    pub fn toggle_main_hidden(&mut self) -> bool {
        self.main_hidden = !self.main_hidden;
        info!(hidden = self.main_hidden, "toggled main panel visibility");
        self.main_hidden
    }

    /// Hide the main panel and every open floating window, or bring back what this hid.
    pub fn toggle_all_hidden(&mut self) {
        if let Some(ids) = self.all_hidden_restore.take() {
            for id in ids {
                self.set_floating_hidden(&id, false);
            }
            self.main_hidden = false;
            info!("showed everything again");
        } else {
            let ids: Vec<String> = self
                .floating
                .iter()
                .filter(|(_, slot)| !slot.hidden)
                .map(|(id, _)| id.clone())
                .collect();
            for id in &ids {
                self.set_floating_hidden(id, true);
            }
            self.main_hidden = true;
            info!(windows = ids.len(), "hid the main panel and all floating windows");
            self.all_hidden_restore = Some(ids);
        }
    }

    /// Hot-reload wrist transform, width, curvature, and gaze thresholds without restarting.
    pub fn apply_wrist_config(&mut self, new_config: WristConfig) {
        self.config = new_config;
        self.base_relative_transform = compute_wrist_transform(&self.config);
        self.relative_transform = self.base_relative_transform;
        self.anchor_base_height_m = None;
        self.gaze = GazeHysteresis::new(self.config.show_angle_deg, self.config.hide_angle_deg);
        self.attached_device = K_UN_TRACKED_DEVICE_INDEX_INVALID;
        self.world_applied = false;

        unsafe {
            let ov = &*self.client.overlay;
            let _ = (ov.SetOverlayWidthInMeters)(self.handle, self.config.mount_width());
            let _ = (ov.SetOverlayCurvature)(self.handle, self.config.curvature.clamp(0.0, 1.0));
        }
        info!(
            hand = ?self.config.hand,
            preset = ?self.config.preset,
            width_meters = self.config.mount_width(),
            pos = ?self.config.position_offset,
            rot = ?self.config.rotation_offset,
            "hot-reloaded wrist overlay transform"
        );
    }

    fn apply_texture_bounds(&self) {
        let v_max = (self.active_content_height as f32 / self.canvas_height.max(1) as f32)
            .clamp(0.08, 1.0);
        // D3D11 textures have v=0 at top, v=1 at bottom; crop bottom unused region cleanly.
        let bounds = VRTextureBounds_t {
            uMin: 0.0,
            vMin: 0.0,
            uMax: 1.0,
            vMax: v_max,
        };
        unsafe {
            let _ = ((*self.client.overlay).SetOverlayTextureBounds)(self.handle, &bounds);
        }
    }

    /// Open an independent world-locked 3D floating overlay directly in front of the user's HMD.
    pub fn open_floating_window(
        &mut self,
        id: &str,
        width_meters: f32,
        distance_meters: f32,
        curvature: f32,
        canvas_width: u32,
        canvas_height: u32,
        open_anim_style: &str,
        open_anim_ms: u32,
        open_anim_scale: f32,
    ) -> Result<()> {
        // The overlay key is reused, so the previous window must be gone before creating it.
        self.close_floating_window_now(id);

        let key = CString::new(format!("wristrig.overlay.float.{id}")).expect("valid CString");
        let name = CString::new(format!("WristRig {id}")).expect("valid CString");
        let mut handle: VROverlayHandle_t = 0;
        let err = unsafe { ((*self.client.overlay).CreateOverlay)(key.as_ptr(), name.as_ptr(), &mut handle) };
        if err != 0 {
            bail!(
                "CreateOverlay for floating window '{id}' failed: {}",
                self.client.overlay_error_name(err)
            );
        }

        let world_transform = compute_floating_world_transform(
            self.last_hmd_mat.as_ref(),
            distance_meters.clamp(0.3, 2.0),
        );

        unsafe {
            let ov = &*self.client.overlay;
            let _ = (ov.SetOverlayWidthInMeters)(handle, width_meters.clamp(0.12, 1.2));
            let _ = (ov.SetOverlayCurvature)(handle, curvature.clamp(0.0, 1.0));
            let _ = (ov.SetOverlaySortOrder)(handle, WINDOW_SORT_ORDER);
            let _ = (ov.SetOverlayInputMethod)(handle, VR_OVERLAY_INPUT_METHOD_NONE);
            let _ = (ov.SetOverlayFlag)(handle, VR_OVERLAY_FLAG_IS_PREMULTIPLIED, true);
            let _ = (ov.SetOverlayTransformAbsolute)(
                handle,
                TRACKING_UNIVERSE_STANDING,
                &world_transform,
            );
            let _ = (ov.SetOverlayAlpha)(handle, 0.0);
            let _ = (ov.ShowOverlay)(handle);
        }

        #[cfg(target_os = "windows")]
        let d3d11 = self
            .recycled_d3d11
            .pop()
            .or_else(|| d3d11_tex::D3d11TextureUploader::new().ok());

        self.floating.insert(
            id.to_string(),
            FloatingOverlaySlot {
                handle,
                world_transform,
                width_meters: width_meters.clamp(0.12, 1.2),
                open_anim: if open_anim_style == "none" || open_anim_ms == 0 { 1.0 } else { 0.0 },
                open_anim_style: open_anim_style.to_string(),
                open_anim_ms,
                open_anim_scale: open_anim_scale.clamp(0.5, 1.0),
                close_anim_style: "fade".to_string(),
                close_anim_ms: 140,
                curvature: curvature.clamp(0.0, 1.0),
                locked: false,
                canvas_width: canvas_width.max(1),
                canvas_height: canvas_height.max(1),
                active_content_height: canvas_height.max(1),
                opacity: 0.0,
                toolbar_alpha: 1.0,
                toolbar_visible: true,
                toolbar_hover_until: Some(std::time::Instant::now() + std::time::Duration::from_secs(2)),
                hidden: false,
                video_handle: None,
                video_world_transform: world_transform,
                video_aspect: 9.0 / 16.0,
                video_shared_handle: 0,
                video_failed_handle: 0,
                video_blanked: false,
                video_widget_id: None,
                video_target: None,
                #[cfg(target_os = "windows")]
                video_tex: None,
                #[cfg(target_os = "windows")]
                video_local_tex: None,
                #[cfg(target_os = "windows")]
                video_d3d11: None,
                #[cfg(target_os = "windows")]
                d3d11,
            },
        );
        info!(window = %id, width_meters, distance_meters, "opened 3D floating overlay window");
        Ok(())
    }

    /// Destroy a window's overlays and keep its GPU devices for reuse.
    fn destroy_floating_slot(&mut self, mut slot: FloatingOverlaySlot) {
        unsafe {
            let ov = &*self.client.overlay;
            if let Some(vh) = slot.video_handle {
                let _ = (ov.ClearOverlayTexture)(vh);
                let _ = (ov.DestroyOverlay)(vh);
            }
            let _ = (ov.ClearOverlayTexture)(slot.handle);
            let _ = (ov.DestroyOverlay)(slot.handle);
        }
        #[cfg(target_os = "windows")]
        {
            slot.video_tex = None;
            slot.video_local_tex = None;
            if let Some(d) = slot.d3d11.take() {
                if !d.is_device_removed() {
                    self.recycled_d3d11.push(d);
                }
            }
            if let Some(vd) = slot.video_d3d11.take() {
                if !vd.is_device_removed() {
                    self.recycled_video_d3d11.push(vd);
                }
            }
        }
    }

    /// Close a window at once, skipping its close animation (also ends one that is playing).
    pub fn close_floating_window_now(&mut self, id: &str) {
        self.close_floating_window(id);
        let mut i = 0;
        while i < self.closing.len() {
            if self.closing[i].id == id {
                let done = self.closing.swap_remove(i);
                self.destroy_floating_slot(done.slot);
            } else {
                i += 1;
            }
        }
    }

    /// Destroy every window that is still playing its close animation.
    fn finish_closing_windows(&mut self) {
        for done in std::mem::take(&mut self.closing) {
            self.destroy_floating_slot(done.slot);
        }
    }

    /// Set how a window leaves when it is closed: `"none"`, `"fade"` or `"reverse"`.
    pub fn set_floating_close_anim(&mut self, id: &str, style: &str, ms: u32) {
        if let Some(slot) = self.floating.get_mut(id) {
            slot.close_anim_style = style.to_string();
            slot.close_anim_ms = ms;
        }
    }

    /// Close a window. It stops reacting at once; its overlay fades out first when the theme
    /// asks for a close animation.
    pub fn close_floating_window(&mut self, id: &str) {
        if let Some(slot) = self.floating.remove(id) {
            let animate = !slot.hidden
                && slot.opacity > 0.02
                && slot.close_anim_ms > 0
                && slot.close_anim_style != "none";
            if animate {
                // An older copy of the same window may still be fading; it must not outlive this one.
                let mut i = 0;
                while i < self.closing.len() {
                    if self.closing[i].id == id {
                        let done = self.closing.swap_remove(i);
                        self.destroy_floating_slot(done.slot);
                    } else {
                        i += 1;
                    }
                }
                let start_opacity = slot.opacity;
                self.closing.push(ClosingOverlay {
                    id: id.to_string(),
                    slot,
                    progress: 0.0,
                    start_opacity,
                });
            } else {
                self.destroy_floating_slot(slot);
            }
            for slot_hover in &mut self.last_hover_targets {
                let matches_closed = match slot_hover.as_ref() {
                    Some(VrPointerTarget::Floating(w)) => w == id,
                    Some(VrPointerTarget::FloatingVideo { win_id, .. }) => win_id == id,
                    _ => false,
                };
                if matches_closed {
                    *slot_hover = None;
                }
            }
            info!(window = %id, "closed 3D floating overlay window");
        }
    }

    pub fn close_all_floating_windows(&mut self) {
        let ids: Vec<String> = self.floating.keys().cloned().collect();
        for id in ids {
            self.close_floating_window(&id);
        }
    }

    pub fn has_floating_windows(&self) -> bool {
        // A window that is still fading out needs full-rate ticks too.
        self.floating.values().any(|s| !s.hidden) || !self.closing.is_empty()
    }

    /// Hide or show an existing floating window (and its GPU video overlay) without losing
    /// its world transform or size. Hidden windows are skipped from raycasts and rendering.
    pub fn set_floating_hidden(&mut self, id: &str, hidden: bool) {
        let Some(slot) = self.floating.get_mut(id) else {
            return;
        };
        if slot.hidden == hidden {
            return;
        }
        slot.hidden = hidden;
        unsafe {
            let ov = &*self.client.overlay;
            if hidden {
                let _ = (ov.HideOverlay)(slot.handle);
                if let Some(vh) = slot.video_handle {
                    let _ = (ov.HideOverlay)(vh);
                }
            } else {
                let instant = slot.open_anim_style == "none" || slot.open_anim_ms == 0;
                slot.opacity = if instant { 1.0 } else { 0.0 };
                slot.open_anim = if instant { 1.0 } else { 0.0 };
                let _ = (ov.SetOverlayAlpha)(slot.handle, slot.opacity);
                let _ = (ov.ShowOverlay)(slot.handle);
                if let Some(vh) = slot.video_handle {
                    let _ = (ov.SetOverlayAlpha)(vh, 0.0);
                    let _ = (ov.ShowOverlay)(vh);
                }
            }
        }
        if hidden {
            for slot_hover in &mut self.last_hover_targets {
                let matches = match slot_hover.as_ref() {
                    Some(VrPointerTarget::Floating(w)) => w == id,
                    Some(VrPointerTarget::FloatingVideo { win_id, .. }) => win_id == id,
                    _ => false,
                };
                if matches {
                    *slot_hover = None;
                }
            }
        }
        info!(window = %id, hidden, "toggled floating overlay visibility");
    }

    pub fn set_floating_size(
        &mut self,
        id: &str,
        width_meters: f32,
        canvas_width: u32,
        canvas_height: u32,
    ) {
        if let Some(slot) = self.floating.get_mut(id) {
            slot.width_meters = width_meters.clamp(0.12, 1.4);
            slot.canvas_width = canvas_width.max(1);
            slot.canvas_height = canvas_height.max(1);
            slot.active_content_height = canvas_height.max(1);
            unsafe {
                let ov = &*self.client.overlay;
                let _ = (ov.SetOverlayWidthInMeters)(slot.handle, slot.width_meters);
                let bounds = VRTextureBounds_t {
                    uMin: 0.0,
                    vMin: 0.0,
                    uMax: 1.0,
                    vMax: 1.0,
                };
                let _ = (ov.SetOverlayTextureBounds)(slot.handle, &bounds);
            }
            info!(window = %id, width_meters = slot.width_meters, canvas_width, canvas_height, "resized floating overlay");
        }
    }

    pub fn toggle_floating_lock(&mut self, id: &str) -> Option<bool> {
        let slot = self.floating.get_mut(id)?;
        slot.locked = !slot.locked;
        info!(window = %id, locked = slot.locked, "toggled floating overlay move lock");
        Some(slot.locked)
    }

    pub fn cycle_floating_curvature(&mut self, id: &str) -> Option<f32> {
        let slot = self.floating.get_mut(id)?;
        let steps = [0.0_f32, 0.12, 0.24, 0.38];
        let next = steps
            .iter()
            .copied()
            .find(|&s| s > slot.curvature + 0.02)
            .unwrap_or(0.0);
        slot.curvature = next;
        unsafe {
            let ov = &*self.client.overlay;
            let _ = (ov.SetOverlayCurvature)(slot.handle, next);
            if let Some(vh) = slot.video_handle {
                let _ = (ov.SetOverlayCurvature)(vh, next);
            }
        }
        info!(window = %id, curvature = next, "updated floating overlay curvature");
        Some(next)
    }

    pub fn set_floating_content_height(&mut self, id: &str, height: u32) {
        if let Some(slot) = self.floating.get_mut(id) {
            let clamped = height.clamp(48, slot.canvas_height);
            if clamped != slot.active_content_height {
                slot.active_content_height = clamped;
                // Keep OpenVR TextureBounds at full [0..1] so OpenVR never stretches the quad vertically;
                // the unused bottom pixels are already transparent RGBA(0,0,0,0).
                unsafe {
                    let ov = &*self.client.overlay;
                    sync_floating_video_transform(slot, ov);
                }
            }
        }
    }

    /// Release any bound zero-copy GPU video texture when a widget pauses or stops capture.
    pub fn clear_floating_gpu_video(&mut self, win_id: &str) {
        let Some(slot) = self.floating.get_mut(win_id) else {
            return;
        };
        if slot.video_shared_handle != 0 || slot.video_failed_handle != 0 {
            if let Some(vh) = slot.video_handle {
                unsafe {
                    let ov = &*self.client.overlay;
                    let _ = (ov.HideOverlay)(vh);
                    let _ = (ov.ClearOverlayTexture)(vh);
                }
                slot.video_blanked = true;
            }
            slot.video_shared_handle = 0;
            slot.video_failed_handle = 0;
            #[cfg(target_os = "windows")]
            {
                slot.video_tex = None;
                slot.video_local_tex = None;
            }
        }
    }

    /// Bind or refresh a zero-copy GPU shared texture (`D3D11 OpenSharedResource`) directly
    /// onto a dedicated video overlay placed seamlessly beneath a floating window's toolbar.
    pub fn sync_floating_gpu_video(
        &mut self,
        win_id: &str,
        shared_handle: u64,
        tex_w: u32,
        tex_h: u32,
        widget_id: &str,
        target: &str,
    ) {
        if shared_handle == 0 || tex_w == 0 || tex_h == 0 {
            self.clear_floating_gpu_video(win_id);
            return;
        }
        let Some(slot) = self.floating.get_mut(win_id) else {
            return;
        };

        slot.video_widget_id = Some(widget_id.to_string());
        slot.video_target = Some(target.to_string());
        let new_aspect = (tex_h as f32 / tex_w.max(1) as f32).clamp(0.2, 3.0);
        let aspect_changed = (slot.video_aspect - new_aspect).abs() > 0.002;
        slot.video_aspect = new_aspect;

        unsafe {
            let ov = &*self.client.overlay;
            // Lazily create the dedicated GPU video overlay.
            if slot.video_handle.is_none() {
                let key = CString::new(format!("wristrig.overlay.video.{win_id}")).expect("CString");
                let name = CString::new(format!("WristRig Video {win_id}")).expect("CString");
                let mut vh: VROverlayHandle_t = 0;
                if (ov.CreateOverlay)(key.as_ptr(), name.as_ptr(), &mut vh) == 0 {
                    let _ = (ov.SetOverlayInputMethod)(vh, VR_OVERLAY_INPUT_METHOD_NONE);
                    let _ = (ov.SetOverlayCurvature)(vh, slot.curvature);
                    let _ = (ov.SetOverlayAlpha)(vh, slot.opacity.max(0.95));
                    let _ = (ov.ShowOverlay)(vh);
                    slot.video_handle = Some(vh);
                    sync_floating_video_transform(slot, ov);
                }
            } else if aspect_changed {
                sync_floating_video_transform(slot, ov);
            }
        }

        #[cfg(target_os = "windows")]
        if let Some(vh) = slot.video_handle {
            if slot.video_d3d11.is_none() {
                slot.video_d3d11 = self
                    .recycled_video_d3d11
                    .pop()
                    .or_else(|| d3d11_tex::D3d11TextureUploader::new_d3d11_only().ok());
            }
            if slot.video_shared_handle != shared_handle || slot.video_tex.is_none() {
                if slot.video_failed_handle == shared_handle {
                    return;
                }
                let mut opened = slot
                    .video_d3d11
                    .as_ref()
                    .ok_or_else(|| anyhow::anyhow!("video D3D11 device unavailable"))
                    .and_then(|u| u.open_shared_texture(shared_handle));
                if opened.is_err()
                    && slot
                        .video_d3d11
                        .as_ref()
                        .map(|u| u.is_device_removed())
                        .unwrap_or(true)
                {
                    warn!(window = %win_id, "video D3D11 device lost; recreating");
                    unsafe {
                        let _ = ((*self.client.overlay).ClearOverlayTexture)(vh);
                    }
                    slot.video_tex = None;
                    slot.video_local_tex = None;
                    slot.video_d3d11 = d3d11_tex::D3d11TextureUploader::new_d3d11_only().ok();
                    if let Some(u) = slot.video_d3d11.as_ref() {
                        opened = u.open_shared_texture(shared_handle);
                    }
                }
                match opened {
                    Ok(tex) => {
                        let (actual_w, actual_h, actual_fmt) = d3d11_tex::texture_desc_info(&tex);
                        let w = actual_w.max(1);
                        let h = actual_h.max(1);
                        let local = slot
                            .video_d3d11
                            .as_ref()
                            .and_then(|u| u.create_local_texture(w, h, actual_fmt).ok());
                        // Unbind previous texture from OpenVR before dropping it (prevents AMD driver UAF).
                        unsafe {
                            let _ = ((*self.client.overlay).ClearOverlayTexture)(vh);
                        }
                        slot.video_tex = Some(tex);
                        slot.video_local_tex = local;
                        slot.video_shared_handle = shared_handle;
                        slot.video_failed_handle = 0;
                        info!(window = %win_id, width = w, height = h, "opened zero-copy GPU shared texture");
                    }
                    Err(err) => {
                        slot.video_failed_handle = shared_handle;
                        warn!(window = %win_id, error = %err, "failed to open GPU shared texture");
                        return;
                    }
                }
            }
            if let (Some(uploader), Some(shared_tex)) =
                (slot.video_d3d11.as_ref(), slot.video_tex.as_ref())
            {
                use windows::core::Interface;
                let present_ptr = if let Some(local_tex) = slot.video_local_tex.as_ref() {
                    uploader.copy_gpu_texture(local_tex, shared_tex);
                    local_tex.as_raw()
                } else {
                    shared_tex.as_raw()
                };
                let vr_tex = Texture_t {
                    handle: present_ptr,
                    eType: TEXTURE_TYPE_DIRECTX,
                    eColorSpace: COLOR_SPACE_AUTO,
                };
                unsafe {
                    let ov = &*self.client.overlay;
                    let _ = (ov.SetOverlayTexture)(vh, &vr_tex);
                    // An app may withdraw its picture and offer it again (a window closed and
                    // reopened at once): the overlay hidden for the gap has to come back.
                    if slot.video_blanked {
                        slot.video_blanked = false;
                        if !slot.hidden {
                            let _ = (ov.ShowOverlay)(vh);
                        }
                    }
                }
            }
        }
    }

    /// Return true when Direct2D/DirectWrite GPU UI rendering is available.
    pub fn supports_gpu_ui(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.d3d11.as_ref().map(|u| u.has_d2d()).unwrap_or(false)
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    /// Render UI commands directly on the GPU via Direct2D/DirectWrite and present to the wrist overlay.
    pub fn submit_gpu_ui_commands(
        &mut self,
        width: u32,
        height: u32,
        cmds: &[UiDrawCmd],
    ) -> Result<()> {
        #[cfg(target_os = "windows")]
        if let Some(uploader) = self.d3d11.as_mut() {
            let tex_ptr = uploader.render_d2d(width, height, cmds)?;
            let tex = Texture_t {
                handle: tex_ptr,
                eType: TEXTURE_TYPE_DIRECTX,
                eColorSpace: COLOR_SPACE_AUTO,
            };
            let err = unsafe { ((*self.client.overlay).SetOverlayTexture)(self.handle, &tex) };
            if err != 0 {
                bail!(
                    "OpenVR SetOverlayTexture (D2D) failed: {}",
                    self.client.overlay_error_name(err)
                );
            }
            return Ok(());
        }
        bail!("GPU UI rendering unavailable")
    }

    /// Lazily create the HMD-attached HUD notification toast overlay.
    fn ensure_hud_notif_overlay(&mut self, position: &str) -> Result<VROverlayHandle_t> {
        if let Some(h) = self.hud_notif_handle {
            if !self.hud_notif_position.eq_ignore_ascii_case(position) {
                self.set_hud_notification_position(position);
            }
            return Ok(h);
        }

        let key = CString::new("wristrig.overlay.hud_notif").expect("valid CString");
        let name = CString::new("WristRig Notifications").expect("valid CString");
        let mut handle: VROverlayHandle_t = 0;
        let err = unsafe {
            ((*self.client.overlay).CreateOverlay)(key.as_ptr(), name.as_ptr(), &mut handle)
        };
        if err != 0 {
            bail!(
                "OpenVR CreateOverlay (hud_notif) failed: {}",
                self.client.overlay_error_name(err)
            );
        }

        unsafe {
            let ov = &*self.client.overlay;
            let _ = (ov.SetOverlayWidthInMeters)(handle, 0.38);
            let _ = (ov.SetOverlayCurvature)(handle, 0.08);
            let _ = (ov.SetOverlaySortOrder)(handle, 30);
            let _ = (ov.SetOverlayInputMethod)(handle, VR_OVERLAY_INPUT_METHOD_NONE);
            let _ = (ov.SetOverlayFlag)(handle, VR_OVERLAY_FLAG_IS_PREMULTIPLIED, true);
            let _ = (ov.SetOverlayAlpha)(handle, 0.0);
            let _ = (ov.HideOverlay)(handle);
        }

        #[cfg(target_os = "windows")]
        if self.hud_notif_d3d11.is_none() {
            if let Ok(up) = d3d11_tex::D3d11TextureUploader::new() {
                self.hud_notif_d3d11 = Some(up);
            }
        }

        self.hud_notif_handle = Some(handle);
        self.hud_notif_visible = false;
        self.hud_notif_alpha = 0.0;
        self.hud_notif_position.clear();
        self.set_hud_notification_position(position);
        Ok(handle)
    }

    /// Position the HMD-attached HUD notification overlay at `"bottom"` or `"top"` of FOV.
    pub fn set_hud_notification_position(&mut self, position: &str) {
        let pos = if position.eq_ignore_ascii_case("top") {
            "top"
        } else {
            "bottom"
        };
        if self.hud_notif_position == pos {
            return;
        }
        self.hud_notif_position = pos.to_string();
        let Some(handle) = self.hud_notif_handle else {
            return;
        };
        let mat = if pos == "top" {
            matrix34_from_euler_translation([-12.0, 0.0, 0.0], [0.0, 0.21, -0.82])
        } else {
            matrix34_from_euler_translation([12.0, 0.0, 0.0], [0.0, -0.21, -0.82])
        };
        unsafe {
            let _ = ((*self.client.overlay).SetOverlayTransformTrackedDeviceRelative)(
                handle,
                K_UN_TRACKED_DEVICE_INDEX_HMD,
                &mat,
            );
        }
    }

    /// Render HUD notification toast draw commands directly on the GPU and bind to the HMD overlay.
    pub fn submit_hud_notification_frame(
        &mut self,
        width: u32,
        height: u32,
        cmds: &[UiDrawCmd],
        position: &str,
    ) -> Result<()> {
        let handle = self.ensure_hud_notif_overlay(position)?;
        #[cfg(target_os = "windows")]
        if let Some(uploader) = self.hud_notif_d3d11.as_mut() {
            let tex_ptr = uploader.render_d2d(width, height, cmds)?;
            let tex = Texture_t {
                handle: tex_ptr,
                eType: TEXTURE_TYPE_DIRECTX,
                eColorSpace: COLOR_SPACE_AUTO,
            };
            let err = unsafe { ((*self.client.overlay).SetOverlayTexture)(handle, &tex) };
            if err != 0 {
                bail!(
                    "OpenVR SetOverlayTexture (hud_notif D2D) failed: {}",
                    self.client.overlay_error_name(err)
                );
            }
            return Ok(());
        }
        Ok(())
    }

    /// Smoothly update HUD notification overlay alpha (and show/hide without re-rendering).
    pub fn set_hud_notification_alpha(&mut self, alpha: f32) {
        let Some(handle) = self.hud_notif_handle else {
            return;
        };
        let clamped = alpha.clamp(0.0, 1.0);
        let should_show = clamped > 0.01;
        unsafe {
            let ov = &*self.client.overlay;
            if should_show {
                if !self.hud_notif_visible {
                    let _ = (ov.ShowOverlay)(handle);
                    self.hud_notif_visible = true;
                }
                if (self.hud_notif_alpha - clamped).abs() > 0.005 {
                    let _ = (ov.SetOverlayAlpha)(handle, clamped);
                    self.hud_notif_alpha = clamped;
                }
            } else if self.hud_notif_visible {
                let _ = (ov.SetOverlayAlpha)(handle, 0.0);
                let _ = (ov.HideOverlay)(handle);
                self.hud_notif_visible = false;
                self.hud_notif_alpha = 0.0;
            }
        }
    }

    /// Render UI commands directly on the GPU via Direct2D/DirectWrite for a 3D floating window.
    pub fn submit_floating_gpu_ui_commands(
        &mut self,
        id: &str,
        width: u32,
        height: u32,
        cmds: &[UiDrawCmd],
    ) -> Result<()> {
        let Some(slot) = self.floating.get_mut(id) else {
            return Ok(());
        };
        if slot.canvas_width != width || slot.canvas_height != height {
            slot.canvas_width = width.max(1);
            slot.canvas_height = height.max(1);
            slot.active_content_height = slot.active_content_height.clamp(48, slot.canvas_height);
            let v_max = (slot.active_content_height as f32 / slot.canvas_height as f32).clamp(0.08, 1.0);
            let bounds = VRTextureBounds_t {
                uMin: 0.0,
                vMin: 0.0,
                uMax: 1.0,
                vMax: v_max,
            };
            unsafe {
                let _ = ((*self.client.overlay).SetOverlayTextureBounds)(slot.handle, &bounds);
            }
        }
        #[cfg(target_os = "windows")]
        if slot.d3d11.is_some() {
            let render_res = slot
                .d3d11
                .as_mut()
                .expect("checked Some")
                .render_d2d(width, height, cmds);
            let tex_ptr = match render_res {
                Ok(ptr) => ptr,
                Err(first_err) => {
                    warn!(window = %id, error = %first_err, "floating D2D render failed; recreating D3D11/D2D surface");
                    slot.d3d11 = d3d11_tex::D3d11TextureUploader::new().ok();
                    match slot.d3d11.as_mut() {
                        Some(fresh) => fresh.render_d2d(width, height, cmds)?,
                        None => return Err(first_err),
                    }
                }
            };
            let tex = Texture_t {
                handle: tex_ptr,
                eType: TEXTURE_TYPE_DIRECTX,
                eColorSpace: COLOR_SPACE_AUTO,
            };
            let err = unsafe { ((*self.client.overlay).SetOverlayTexture)(slot.handle, &tex) };
            if err != 0 {
                bail!(
                    "OpenVR SetOverlayTexture (floating D2D) failed: {}",
                    self.client.overlay_error_name(err)
                );
            }
            return Ok(());
        }
        bail!("floating GPU UI rendering unavailable")
    }

    pub fn submit_floating_rgba(
        &mut self,
        id: &str,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<()> {
        let Some(slot) = self.floating.get_mut(id) else {
            return Ok(());
        };
        if slot.canvas_width != width || slot.canvas_height != height {
            slot.canvas_width = width.max(1);
            slot.canvas_height = height.max(1);
            slot.active_content_height = slot.active_content_height.clamp(48, slot.canvas_height);
            let v_max = (slot.active_content_height as f32 / slot.canvas_height as f32).clamp(0.08, 1.0);
            let bounds = VRTextureBounds_t {
                uMin: 0.0,
                vMin: 0.0,
                uMax: 1.0,
                vMax: v_max,
            };
            unsafe {
                let _ = ((*self.client.overlay).SetOverlayTextureBounds)(slot.handle, &bounds);
            }
        }
        let expected = (width as usize) * (height as usize) * 4;
        if rgba.len() < expected {
            bail!("floating RGBA buffer too small");
        }
        #[cfg(target_os = "windows")]
        if let Some(uploader) = slot.d3d11.as_mut() {
            let tex_ptr = uploader.upload_rgba(width, height, &rgba[..expected])?;
            let tex = Texture_t {
                handle: tex_ptr,
                eType: TEXTURE_TYPE_DIRECTX,
                eColorSpace: COLOR_SPACE_AUTO,
            };
            let err = unsafe { ((*self.client.overlay).SetOverlayTexture)(slot.handle, &tex) };
            if err != 0 {
                bail!(
                    "SetOverlayTexture failed for floating window '{id}': {}",
                    self.client.overlay_error_name(err)
                );
            }
            return Ok(());
        }
        Ok(())
    }

    /// Block until the next SteamVR compositor frame (exact 90Hz/120Hz cadence, no sleep jitter).
    pub fn wait_frame_sync(&self, timeout_ms: u32) {
        unsafe {
            let _ = ((*self.client.overlay).WaitFrameSync)(timeout_ms);
        }
    }

    /// Update controller attachment, evaluate gaze hysteresis, perform custom raycast, and poll IVRInput.
    pub fn tick(&mut self, dt_secs: f32) -> VrTickOutput {
        let mut poses = [TrackedDevicePose_t::default(); K_UN_MAX_TRACKED_DEVICE_COUNT];
        unsafe {
            ((*self.client.system).GetDeviceToAbsoluteTrackingPose)(
                TRACKING_UNIVERSE_STANDING,
                0.011,
                poses.as_mut_ptr(),
                poses.len() as u32,
            );
        }

        let left_idx = self.controller_index(TRACKED_CONTROLLER_ROLE_LEFT_HAND);
        let right_idx = self.controller_index(TRACKED_CONTROLLER_ROLE_RIGHT_HAND);
        let target_idx = match self.config.hand {
            WristHand::Left => left_idx,
            WristHand::Right => right_idx,
            WristHand::Head => K_UN_TRACKED_DEVICE_INDEX_HMD,
            // Not attached to a device: placed in the play space below.
            WristHand::World => K_UN_TRACKED_DEVICE_INDEX_INVALID,
        };

        if target_idx != K_UN_TRACKED_DEVICE_INDEX_INVALID && target_idx != self.attached_device {
            let err = unsafe {
                ((*self.client.overlay).SetOverlayTransformTrackedDeviceRelative)(
                    self.handle,
                    target_idx,
                    &self.relative_transform,
                )
            };
            if err == 0 {
                self.attached_device = target_idx;
                info!(device_index = target_idx, hand = ?self.config.hand, "attached wrist overlay to controller");
            } else {
                warn!(
                    error = %self.client.overlay_error_name(err),
                    "failed to attach overlay to controller"
                );
            }
        }

        if poses[K_UN_TRACKED_DEVICE_INDEX_HMD as usize].bPoseIsValid {
            self.last_hmd_mat =
                Some(poses[K_UN_TRACKED_DEVICE_INDEX_HMD as usize].mDeviceToAbsoluteTracking);
        }

        // A world-mounted panel that was never placed starts in front of the wearer; that spot
        // is reported back like a finished grab so it is saved.
        let mut placed_world_config: Option<WristConfig> = None;
        if self.config.hand == WristHand::World {
            if self.config.world_position.is_none() && self.last_hmd_mat.is_some() {
                let spot = compute_floating_world_transform(self.last_hmd_mat.as_ref(), 0.5);
                let (rot_deg, pos) = matrix34_to_euler_translation(&spot);
                self.config.world_rotation = rot_deg;
                self.config.world_position = Some(pos);
                self.base_relative_transform = compute_wrist_transform(&self.config);
                self.relative_transform = self.base_relative_transform;
                self.anchor_base_height_m = None;
                placed_world_config = Some(self.config.clone());
                info!(pos = ?pos, "placed the world-mounted panel in front of the wearer");
            }
            if !self.world_applied && self.config.world_position.is_some() {
                self.world_applied = true;
                self.push_main_transform();
            }
        }

        // Smoothly fade in and track global opacity for all visible 3D floating windows.
        // For video-backed floating windows (Desktop / PWA), auto-hide the toolbar unless
        // the user is hovering or grabbing that window.
        // Closed windows fade out (optionally playing their open animation backwards), then go.
        if !self.closing.is_empty() {
            let mut i = 0;
            while i < self.closing.len() {
                let c = &mut self.closing[i];
                let dur_secs = (c.slot.close_anim_ms as f32 / 1000.0).max(0.02);
                c.progress = (c.progress + dt_secs / dur_secs).min(1.0);
                let gone = transition::ease("out", c.progress);
                let alpha = (c.start_opacity * (1.0 - gone)).clamp(0.0, 1.0);
                unsafe {
                    let ov = &*self.client.overlay;
                    if c.slot.close_anim_style == "reverse" {
                        c.slot.apply_open_anim_pose(ov, 1.0 - gone);
                    }
                    let _ = (ov.SetOverlayAlpha)(c.slot.handle, alpha);
                    if let Some(vh) = c.slot.video_handle {
                        let _ = (ov.SetOverlayAlpha)(vh, alpha);
                    }
                }
                if c.progress >= 1.0 {
                    let done = self.closing.swap_remove(i);
                    self.destroy_floating_slot(done.slot);
                } else {
                    i += 1;
                }
            }
        }

        let now_inst = std::time::Instant::now();
        // The opacity setting thins panel backgrounds inside the renderer; overlays stay solid.
        let target_opacity = 1.0f32;
        for slot in self.floating.values_mut() {
            if slot.hidden {
                continue;
            }
            if slot.open_anim < 1.0 {
                let dur_secs = (slot.open_anim_ms as f32 / 1000.0).max(0.02);
                slot.open_anim = (slot.open_anim + dt_secs / dur_secs).min(1.0);
                let t = slot.open_anim;
                // Opacity always eases in plainly; the pose follows the style's own curve.
                let anim_alpha = (target_opacity * transition::ease("out", t)).clamp(0.0, 1.0);
                slot.opacity = anim_alpha;
                let pose_p = transition::ease(open_anim_easing(&slot.open_anim_style), t);
                unsafe {
                    let ov = &*self.client.overlay;
                    slot.apply_open_anim_pose(ov, pose_p);
                    if let Some(vh) = slot.video_handle {
                        let _ = (ov.SetOverlayAlpha)(vh, anim_alpha);
                    } else {
                        let _ = (ov.SetOverlayAlpha)(slot.handle, anim_alpha);
                    }
                }
            } else if (slot.opacity - target_opacity).abs() > 0.005 {
                if slot.opacity < target_opacity {
                    slot.opacity = (slot.opacity + dt_secs * 6.0).min(target_opacity);
                } else {
                    slot.opacity = target_opacity;
                }
                unsafe {
                    let ov = &*self.client.overlay;
                    if let Some(vh) = slot.video_handle {
                        let _ = (ov.SetOverlayAlpha)(vh, slot.opacity);
                    } else {
                        let _ = (ov.SetOverlayAlpha)(slot.handle, slot.opacity);
                    }
                }
            }
            if slot.video_handle.is_some() {
                let want_bar = slot
                    .toolbar_hover_until
                    .map(|until| now_inst < until)
                    .unwrap_or(false);
                let target_bar = if want_bar { slot.opacity } else { 0.0 };
                if (slot.toolbar_alpha - target_bar).abs() > 0.01 {
                    let speed = if want_bar { 8.0 } else { 4.5 };
                    if slot.toolbar_alpha < target_bar {
                        slot.toolbar_alpha = (slot.toolbar_alpha + dt_secs * speed).min(target_bar);
                    } else {
                        slot.toolbar_alpha = (slot.toolbar_alpha - dt_secs * speed).max(target_bar);
                    }
                    unsafe {
                        let ov = &*self.client.overlay;
                        if slot.toolbar_alpha > 0.02 {
                            if !slot.toolbar_visible {
                                let _ = (ov.ShowOverlay)(slot.handle);
                                slot.toolbar_visible = true;
                            }
                            let _ = (ov.SetOverlayAlpha)(slot.handle, slot.toolbar_alpha);
                        } else if slot.toolbar_visible {
                            let _ = (ov.SetOverlayAlpha)(slot.handle, 0.0);
                            let _ = (ov.HideOverlay)(slot.handle);
                            slot.toolbar_visible = false;
                        }
                    }
                }
            }
        }

        // Compute overlay world transform and gaze-to-wrist hysteresis.
        let mut overlay_world_opt = None;
        let mount_world: Option<HmdMatrix34_t> = if self.config.hand == WristHand::World {
            self.world_applied.then_some(self.relative_transform)
        } else if target_idx != K_UN_TRACKED_DEVICE_INDEX_INVALID
            && (target_idx as usize) < poses.len()
            && poses[target_idx as usize].bPoseIsValid
        {
            Some(matrix34_mul(
                &poses[target_idx as usize].mDeviceToAbsoluteTracking,
                &self.relative_transform,
            ))
        } else {
            None
        };
        let gaze = if let (Some(overlay_world), true) = (
            mount_world,
            poses[K_UN_TRACKED_DEVICE_INDEX_HMD as usize].bPoseIsValid,
        ) {
            let hmd_mat = &poses[K_UN_TRACKED_DEVICE_INDEX_HMD as usize].mDeviceToAbsoluteTracking;
            overlay_world_opt = Some(overlay_world);

            let hmd_pos = matrix34_translation(hmd_mat);
            let hmd_fwd = matrix34_forward_neg_z(hmd_mat);
            let overlay_pos = matrix34_translation(&overlay_world);
            let overlay_normal = matrix34_axis_z(&overlay_world);

            let to_overlay = [
                overlay_pos[0] - hmd_pos[0],
                overlay_pos[1] - hmd_pos[1],
                overlay_pos[2] - hmd_pos[2],
            ];
            self.gaze
                .update_spatial(hmd_fwd, to_overlay, overlay_normal, dt_secs)
        } else {
            self.gaze.update([0.0, 0.0, -1.0], [0.0, 0.0, -1.0], dt_secs)
        };

        let grabbing_main = matches!(
            self.active_grab,
            Some(ActiveGrab {
                target: VrPointerTarget::Main,
                ..
            })
        );
        // On the head or in the play space there is no wrist to raise: the panel stays shown.
        let always_shown = !self.config.hand.is_controller() && overlay_world_opt.is_some();
        // Hiding and showing the panel by hand fades over 0.2 s instead of blinking.
        let hide_target = if self.main_hidden { 0.0 } else { 1.0 };
        if self.main_hide_fade != hide_target {
            let step = dt_secs / 0.2;
            self.main_hide_fade = if hide_target > self.main_hide_fade {
                (self.main_hide_fade + step).min(1.0)
            } else {
                (self.main_hide_fade - step).max(0.0)
            };
        }
        let base_vis = if grabbing_main || always_shown {
            1.0
        } else {
            gaze.opacity
        } * transition::ease("in_out", self.main_hide_fade);
        self.apply_visibility(base_vis);

        // Dual-hand raycast: opposite hand can hit both wrist + floating windows;
        // wrist hand can also hit all 3D floating windows (enables two-handed typing on keyboards).
        let mut pointer_events: Vec<TargetedPointerEvent> = Vec::new();
        let mut grabbed_wrist_config: Option<WristConfig> = placed_world_config;

        let hand_devices = [left_idx, right_idx];
        let hand_valid = [
            left_idx != K_UN_TRACKED_DEVICE_INDEX_INVALID
                && (left_idx as usize) < poses.len()
                && poses[left_idx as usize].bPoseIsValid,
            right_idx != K_UN_TRACKED_DEVICE_INDEX_INVALID
                && (right_idx as usize) < poses.len()
                && poses[right_idx as usize].bPoseIsValid,
        ];
        // The hand that wears the panel cannot point at it; any other mount takes both hands.
        let allow_main = [
            self.config.hand != WristHand::Left,
            self.config.hand != WristHand::Right,
        ];

        let mut hits: [Option<(f32, VrPointerTarget, f32, f32, [f32; 3], [f32; 3])>; 2] =
            [None, None];
        for h in 0..2 {
            let is_grabbing_this = self
                .active_grab
                .as_ref()
                .map(|g| g.hand_idx == h)
                .unwrap_or(false);
            if hand_valid[h] && !is_grabbing_this {
                let ptr_mat = &poses[hand_devices[h] as usize].mDeviceToAbsoluteTracking;
                hits[h] = self.raycast_hand(ptr_mat, allow_main[h], overlay_world_opt);
            }
        }

        let left_hover_or_grab = hits[0].is_some()
            || self.active_grab.as_ref().map(|g| g.hand_idx == 0).unwrap_or(false);
        let right_hover_or_grab = hits[1].is_some()
            || self.active_grab.as_ref().map(|g| g.hand_idx == 1).unwrap_or(false);

        let (left_in, right_in) = if let Some(mgr) = self.input_mgr.as_mut() {
            mgr.poll_both(left_hover_or_grab, right_hover_or_grab)
        } else {
            (Default::default(), Default::default())
        };
        let hand_inputs = [left_in, right_in];

        // Start a 6DoF grip grab on whichever hand pressed grip over a panel.
        if self.active_grab.is_none() {
            for h in 0..2 {
                if hand_inputs[h].grip_just_pressed && hand_valid[h] {
                    if let Some((_, ref target, ..)) = hits[h] {
                        let ptr_mat = &poses[hand_devices[h] as usize].mDeviceToAbsoluteTracking;
                        let inv_ptr = matrix34_inverse_rigid(ptr_mat);
                        match target {
                            VrPointerTarget::Main => {
                                if let Some(overlay_world) = overlay_world_opt {
                                    self.active_grab = Some(ActiveGrab {
                                        hand_idx: h,
                                        target: VrPointerTarget::Main,
                                        rel_to_pointer: matrix34_mul(&inv_ptr, &overlay_world),
                                    });
                                    info!(hand = h, "started grip-grab on wrist overlay");
                                    break;
                                }
                            }
                            VrPointerTarget::Floating(win_id)
                            | VrPointerTarget::FloatingResizeHandle(win_id)
                            | VrPointerTarget::FloatingVideo { win_id, .. } => {
                                if let Some(slot) = self.floating.get(win_id) {
                                    if slot.locked {
                                        break;
                                    }
                                    self.active_grab = Some(ActiveGrab {
                                        hand_idx: h,
                                        target: VrPointerTarget::Floating(win_id.clone()),
                                        rel_to_pointer: matrix34_mul(&inv_ptr, &slot.world_transform),
                                    });
                                    info!(hand = h, window = %win_id, "started grip-grab on floating window");
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Update active grip grab every frame, or finalize & persist offsets on release.
        if let Some(grab) = self.active_grab.clone() {
            let h = grab.hand_idx;
            self.update_pointer_dot(h, None);
            self.update_laser_beam(h, None);
            if hand_valid[h] && hand_inputs[h].grip_pressed {
                let ptr_mat = &poses[hand_devices[h] as usize].mDeviceToAbsoluteTracking;
                let target_world = matrix34_mul(ptr_mat, &grab.rel_to_pointer);
                match &grab.target {
                    VrPointerTarget::Main => {
                        if self.config.hand == WristHand::World {
                            self.relative_transform = target_world;
                            self.push_main_transform();
                        } else if target_idx != K_UN_TRACKED_DEVICE_INDEX_INVALID
                            && (target_idx as usize) < poses.len()
                            && poses[target_idx as usize].bPoseIsValid
                        {
                            let wrist_mat = &poses[target_idx as usize].mDeviceToAbsoluteTracking;
                            let inv_wrist = matrix34_inverse_rigid(wrist_mat);
                            self.relative_transform = matrix34_mul(&inv_wrist, &target_world);
                            self.push_main_transform();
                        }
                        if hand_inputs[h].stick_y.abs() > 0.12 {
                            // Resize relative to the current size so a large panel in the room
                            // changes as quickly as a small one on the wrist.
                            let width = self.config.mount_width();
                            self.config
                                .set_mount_width(width * (1.0 + hand_inputs[h].stick_y * dt_secs * 0.9));
                            unsafe {
                                let _ = ((*self.client.overlay).SetOverlayWidthInMeters)(
                                    self.handle,
                                    self.config.mount_width(),
                                );
                            }
                        }
                    }
                    VrPointerTarget::Floating(win_id)
                    | VrPointerTarget::FloatingVideo { win_id, .. } => {
                        if let Some(slot) = self.floating.get_mut(win_id) {
                            slot.toolbar_hover_until =
                                Some(std::time::Instant::now() + std::time::Duration::from_millis(800));
                            slot.world_transform = target_world;
                            unsafe {
                                let ov = &*self.client.overlay;
                                let _ = (ov.SetOverlayTransformAbsolute)(
                                    slot.handle,
                                    TRACKING_UNIVERSE_STANDING,
                                    &slot.world_transform,
                                );
                                if hand_inputs[h].stick_y.abs() > 0.12 {
                                    slot.width_meters =
                                        (slot.width_meters + hand_inputs[h].stick_y * dt_secs * 0.45)
                                            .clamp(0.20, 1.50);
                                    let _ = (ov.SetOverlayWidthInMeters)(
                                        slot.handle,
                                        slot.width_meters,
                                    );
                                }
                                sync_floating_video_transform(slot, ov);
                            }
                        }
                    }
                    VrPointerTarget::FloatingResizeHandle(_) => {}
                }
            }
            if hand_inputs[h].grip_just_released || !hand_inputs[h].grip_pressed {
                if let Some(finished) = self.active_grab.take() {
                    if finished.target == VrPointerTarget::Main {
                        let delta_y = self.current_anchor_delta_y();
                        let unshift =
                            matrix34_from_euler_translation([0.0, 0.0, 0.0], [0.0, -delta_y, 0.0]);
                        let base_local = matrix34_mul(&self.relative_transform, &unshift);
                        let mount_mat = compute_mount_base_mat(&self.config);
                        let user_offset =
                            matrix34_mul(&matrix34_inverse_rigid(&mount_mat), &base_local);
                        let (rot_deg, pos) = matrix34_to_euler_translation(&user_offset);
                        set_mount_offset(&mut self.config, rot_deg, pos);
                        self.base_relative_transform = compute_wrist_transform(&self.config);
                        grabbed_wrist_config = Some(self.config.clone());
                        info!(
                            pos = ?self.config.position_offset,
                            rot = ?self.config.rotation_offset,
                            "finished grip-grab on wrist overlay and updated offsets"
                        );
                    } else if let VrPointerTarget::Floating(win_id) = finished.target {
                        info!(window = %win_id, "finished grip-grab on floating window");
                    }
                }
            }
        }

        // Dispatch hover, click, and scroll for each non-grabbing hand independently.
        let hmd_pos = self
            .last_hmd_mat
            .as_ref()
            .map(matrix34_translation)
            .unwrap_or([0.0, 1.5, 0.0]);
        let mut toggle_keyboard_requested = false;
        for h in 0..2 {
            // Reported on release, when the hand may already have left the panel.
            if hand_inputs[h].toggle_keyboard_down {
                self.trigger_haptic(hand_devices[h], 1800);
                toggle_keyboard_requested = true;
            }
            if hand_inputs[h].toggle_panel_down {
                self.trigger_haptic(hand_devices[h], 3000);
                // After "hide everything", the same hold brings everything back.
                if self.all_hidden_restore.is_some() {
                    self.toggle_all_hidden();
                } else {
                    self.toggle_main_hidden();
                }
            }
            if hand_inputs[h].toggle_all_down {
                self.trigger_haptic(hand_devices[h], 3000);
                self.toggle_all_hidden();
            }
        }
        let mut resize_badge: Option<([f32; 3], [f32; 3])> = None;

        // Handle active corner-drag resize on a floating window.
        if let Some(rz) = self.active_resize.clone() {
            let h = rz.hand_idx;
            if hand_valid[h] && !hand_inputs[h].clicked_up {
                let ptr_mat = &poses[hand_devices[h] as usize].mDeviceToAbsoluteTracking;
                if let Some((hit_t, hit_world, normal, cur_dist)) =
                    raycast_unbounded_plane_dist(ptr_mat, &rz.plane_mat)
                {
                    let ratio = (cur_dist / rz.start_dist.max(0.05)).clamp(0.25, 4.0);
                    let new_w = (rz.start_width_m * ratio).clamp(0.20, 1.80);
                    if let Some(slot) = self.floating.get_mut(&rz.win_id) {
                        slot.width_meters = new_w;
                        unsafe {
                            let ov = &*self.client.overlay;
                            let _ = (ov.SetOverlayWidthInMeters)(slot.handle, new_w);
                            sync_floating_video_transform(slot, ov);
                        }
                        resize_badge = floating_corner_world(slot);
                    }
                    self.update_pointer_dot(h, Some((hit_world, normal)));
                    let origin = matrix34_translation(ptr_mat);
                    let dir = normalize3(matrix34_transform_dir(ptr_mat, [0.0, -0.61, -0.79]));
                    self.update_laser_beam(h, Some((origin, dir, hit_t, hmd_pos, 0.95)));
                }
            } else {
                self.active_resize = None;
            }
        }

        for h in 0..2 {
            let grabbing_this = self
                .active_grab
                .as_ref()
                .map(|g| g.hand_idx == h)
                .unwrap_or(false)
                || self
                    .active_resize
                    .as_ref()
                    .map(|r| r.hand_idx == h)
                    .unwrap_or(false);
            if grabbing_this {
                continue;
            }
            if let Some((hit_t, target, raw_px, raw_py, hit_world, normal)) = hits[h].clone() {
                // Adaptive anti-jitter smoothing: stabilizes micro-tremor when aiming at buttons,
                // while passing fast intentional hand movement through at 100% speed.
                let (px, py) = match &self.smoothed_pointer[h] {
                    Some((prev_t, sx, sy)) if prev_t == &target => {
                        let dist = (raw_px - sx).hypot(raw_py - sy);
                        let is_uv = matches!(target, VrPointerTarget::FloatingVideo { .. });
                        let (lo, hi) = if is_uv { (0.004, 0.020) } else { (3.5, 18.0) };
                        let alpha = if dist <= lo {
                            0.22
                        } else if dist >= hi {
                            1.0
                        } else {
                            0.22 + 0.78 * ((dist - lo) / (hi - lo))
                        };
                        let nx = sx + (raw_px - sx) * alpha;
                        let ny = sy + (raw_py - sy) * alpha;
                        self.smoothed_pointer[h] = Some((target.clone(), nx, ny));
                        (nx, ny)
                    }
                    _ => {
                        self.smoothed_pointer[h] = Some((target.clone(), raw_px, raw_py));
                        (raw_px, raw_py)
                    }
                };
                match &target {
                    VrPointerTarget::Floating(win_id)
                    | VrPointerTarget::FloatingVideo { win_id, .. } => {
                        if let Some(slot) = self.floating.get_mut(win_id) {
                            slot.toolbar_hover_until = Some(
                                std::time::Instant::now() + std::time::Duration::from_millis(700),
                            );
                        }
                    }
                    _ => {}
                }
                if let Some(prev) = &self.last_hover_targets[h] {
                    if prev != &target {
                        pointer_events.push(TargetedPointerEvent {
                            target: prev.clone(),
                            event: VrPointerEvent::Leave { hand: h as u8 },
                        });
                    }
                }
                self.last_hover_targets[h] = Some(target.clone());
                self.update_pointer_dot(h, Some((hit_world, normal)));
                if hand_valid[h] {
                    let ptr_mat = &poses[hand_devices[h] as usize].mDeviceToAbsoluteTracking;
                    let origin = matrix34_translation(ptr_mat);
                    let dir = normalize3(matrix34_transform_dir(ptr_mat, [0.0, -0.61, -0.79]));
                    self.update_laser_beam(h, Some((origin, dir, hit_t, hmd_pos, 0.85)));
                }
                pointer_events.push(TargetedPointerEvent {
                    target: target.clone(),
                    event: VrPointerEvent::Move {
                        hand: h as u8,
                        x: px,
                        y: py,
                    },
                });

                if let Some((ref pt, ref mut lx, ref mut ly)) = self.pressed_targets[h] {
                    if pt == &target {
                        *lx = px;
                        *ly = py;
                    }
                }

                // Show the outside bottom-right resize icon when hovering near the bottom-right edge,
                // OR when directly aiming at the outside `FloatingResizeHandle`.
                // Clicking INSIDE the window/desktop is NEVER intercepted — only dragging on the outside handle resizes!
                match &target {
                    VrPointerTarget::FloatingResizeHandle(win_id) => {
                        if let Some(s) = self.floating.get(win_id).filter(|s| !s.locked) {
                            if let Some(rz_badge) = floating_corner_world(s) {
                                resize_badge = Some(rz_badge);
                                if hand_inputs[h].clicked_down && hand_valid[h] {
                                    let rz_plane = if s.video_handle.is_some() {
                                        s.video_world_transform
                                    } else {
                                        s.world_transform
                                    };
                                    let ptr_mat = &poses[hand_devices[h] as usize].mDeviceToAbsoluteTracking;
                                    if let Some((_, _, _, start_dist)) =
                                        raycast_unbounded_plane_dist(ptr_mat, &rz_plane)
                                    {
                                        self.trigger_haptic(hand_devices[h], 2200);
                                        self.active_resize = Some(ActiveResize {
                                            hand_idx: h,
                                            win_id: win_id.clone(),
                                            start_width_m: s.width_meters,
                                            start_dist: start_dist.max(0.05),
                                            plane_mat: rz_plane,
                                        });
                                        continue;
                                    }
                                }
                            }
                        }
                        continue;
                    }
                    VrPointerTarget::FloatingVideo { win_id, .. } => {
                        if px >= 0.84 && py >= 0.78 {
                            if let Some(s) = self.floating.get(win_id).filter(|s| !s.locked) {
                                resize_badge = floating_corner_world(s);
                            }
                        }
                    }
                    VrPointerTarget::Floating(win_id) => {
                        if let Some(s) = self.floating.get(win_id).filter(|s| !s.locked && s.video_handle.is_none()) {
                            let cw = s.canvas_width as f32;
                            let ch = s.active_content_height as f32;
                            if px >= (cw - 80.0).max(cw * 0.80) && py >= (ch - 80.0).max(ch * 0.75) {
                                resize_badge = floating_corner_world(s);
                            }
                        }
                    }
                    _ => {}
                }

                if hand_inputs[h].clicked_down {
                    self.trigger_haptic(hand_devices[h], 1800);
                    self.pressed_targets[h] = Some((target.clone(), px, py));
                    pointer_events.push(TargetedPointerEvent {
                        target: target.clone(),
                        event: VrPointerEvent::ButtonDown {
                            x: px,
                            y: py,
                            button: 1,
                        },
                    });
                } else if hand_inputs[h].trigger_repeat {
                    if matches!(&target, VrPointerTarget::Floating(w) if w == "widget_keyboard") {
                        pointer_events.push(TargetedPointerEvent {
                            target: target.clone(),
                            event: VrPointerEvent::ButtonRepeat { x: px, y: py },
                        });
                    }
                }
                if hand_inputs[h].clicked_up {
                    let (up_target, up_x, up_y) = if let Some((pt, lx, ly)) = self.pressed_targets[h].take() {
                        if pt == target {
                            (target.clone(), px, py)
                        } else {
                            (pt, lx, ly)
                        }
                    } else {
                        (target.clone(), px, py)
                    };
                    pointer_events.push(TargetedPointerEvent {
                        target: up_target,
                        event: VrPointerEvent::ButtonUp {
                            x: up_x,
                            y: up_y,
                            button: 1,
                        },
                    });
                }
                if hand_inputs[h].right_clicked_down {
                    self.trigger_haptic(hand_devices[h], 1800);
                    pointer_events.push(TargetedPointerEvent {
                        target: target.clone(),
                        event: VrPointerEvent::ButtonDown {
                            x: px,
                            y: py,
                            button: 2,
                        },
                    });
                }
                if hand_inputs[h].middle_clicked_down {
                    self.trigger_haptic(hand_devices[h], 1800);
                    pointer_events.push(TargetedPointerEvent {
                        target: target.clone(),
                        event: VrPointerEvent::ButtonDown {
                            x: px,
                            y: py,
                            button: 3,
                        },
                    });
                }
                if hand_inputs[h].stick_y.abs() > 0.15 {
                    pointer_events.push(TargetedPointerEvent {
                        target,
                        event: VrPointerEvent::Scroll {
                            x: px,
                            y: py,
                            dy: hand_inputs[h].stick_y,
                        },
                    });
                }
            } else {
                self.smoothed_pointer[h] = None;
                self.update_pointer_dot(h, None);
                self.update_laser_beam(h, None);
                if hand_inputs[h].clicked_up {
                    if let Some((pt, lx, ly)) = self.pressed_targets[h].take() {
                        pointer_events.push(TargetedPointerEvent {
                            target: pt,
                            event: VrPointerEvent::ButtonUp {
                                x: lx,
                                y: ly,
                                button: 1,
                            },
                        });
                    }
                }
                if let Some(prev) = self.last_hover_targets[h].take() {
                    pointer_events.push(TargetedPointerEvent {
                        target: prev,
                        event: VrPointerEvent::Leave { hand: h as u8 },
                    });
                }
            }
        }

        self.update_resize_handle(resize_badge);

        let quit_requested = self.poll_system_quit();

        VrTickOutput {
            gaze,
            hmd_battery: self.read_battery(K_UN_TRACKED_DEVICE_INDEX_HMD),
            left_battery: self.read_battery(left_idx),
            right_battery: self.read_battery(right_idx),
            pointer_events,
            grabbed_wrist_config,
            toggle_keyboard_requested,
            quit_requested,
        }
    }

    /// Upload an RGBA8 frame to SteamVR using a persistent D3D11 texture (zero flicker, no 200-block limit).
    pub fn submit_rgba_frame(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<()> {
        let expected = (width as usize) * (height as usize) * 4;
        if rgba.len() < expected {
            bail!(
                "RGBA buffer too small: got {} bytes, expected {}",
                rgba.len(),
                expected
            );
        }

        #[cfg(target_os = "windows")]
        if let Some(uploader) = self.d3d11.as_mut() {
            let tex_ptr = uploader.upload_rgba(width, height, &rgba[..expected])?;
            let tex = Texture_t {
                handle: tex_ptr,
                eType: TEXTURE_TYPE_DIRECTX,
                eColorSpace: COLOR_SPACE_AUTO,
            };
            let err = unsafe { ((*self.client.overlay).SetOverlayTexture)(self.handle, &tex) };
            if err != 0 {
                bail!(
                    "OpenVR SetOverlayTexture failed: {}",
                    self.client.overlay_error_name(err)
                );
            }
            return Ok(());
        }

        let err = unsafe {
            ((*self.client.overlay).SetOverlayRaw)(
                self.handle,
                rgba.as_ptr().cast(),
                width,
                height,
                4,
            )
        };
        if err != 0 {
            bail!(
                "OpenVR SetOverlayRaw failed: {}",
                self.client.overlay_error_name(err)
            );
        }
        Ok(())
    }

    fn raycast_hand(
        &self,
        ptr_mat: &HmdMatrix34_t,
        include_main: bool,
        overlay_world_opt: Option<HmdMatrix34_t>,
    ) -> Option<(f32, VrPointerTarget, f32, f32, [f32; 3], [f32; 3])> {
        let mut best_hit: Option<(f32, VrPointerTarget, f32, f32, [f32; 3], [f32; 3])> = None;

        if include_main && self.is_visible {
            if let Some(overlay_world) = overlay_world_opt {
                let width_m = self.config.mount_width();
                // The main panel is cropped with texture bounds, and SteamVR sizes the quad from the
                // cropped area: its height follows the content, not the whole canvas. (The anchor
                // compensation in `set_content_height` relies on the same fact.) Using the canvas
                // height here squeezed the pointer towards the centre whenever a theme's content
                // was shorter than its canvas.
                let height_m = width_m
                    * (self.active_content_height as f32 / self.canvas_width.max(1) as f32);
                if let Some((t, u, v, hit_world, normal)) = raycast_overlay_plane(
                    ptr_mat,
                    &overlay_world,
                    width_m,
                    height_m,
                    self.config.curvature,
                ) {
                    let px = (u * self.canvas_width as f32).clamp(0.0, self.canvas_width as f32);
                    let py = (v * self.active_content_height as f32)
                        .clamp(0.0, self.active_content_height as f32);
                    best_hit = Some((t, VrPointerTarget::Main, px, py, hit_world, normal));
                }
            }
        }

        for (win_id, slot) in &self.floating {
            if slot.hidden {
                continue;
            }
            let height_m = slot.width_meters
                * (slot.canvas_height as f32 / slot.canvas_width.max(1) as f32);
            if let Some((t, u, v, hit_world, normal)) = raycast_overlay_plane(
                ptr_mat,
                &slot.world_transform,
                slot.width_meters,
                height_m,
                slot.curvature,
            ) {
                let px = (u * slot.canvas_width as f32).clamp(0.0, slot.canvas_width as f32);
                let py = (v * slot.canvas_height as f32).clamp(0.0, slot.canvas_height as f32);
                // Ignore the transparent empty region below `active_content_height` so it never
                // steals clicks from the top of an attached Desktop/PWA video overlay!
                if py <= slot.active_content_height as f32 + 2.0 {
                    let is_closer = best_hit.as_ref().map(|b| t < b.0).unwrap_or(true);
                    if is_closer {
                        best_hit = Some((
                            t,
                            VrPointerTarget::Floating(win_id.clone()),
                            px,
                            py,
                            hit_world,
                            normal,
                        ));
                    }
                }
            }

            if slot.video_handle.is_some() {
                let vid_h = slot.width_meters * slot.video_aspect;
                if let Some((t, u, v, hit_world, normal)) = raycast_overlay_plane(
                    ptr_mat,
                    &slot.video_world_transform,
                    slot.width_meters,
                    vid_h,
                    slot.curvature,
                ) {
                    let is_closer = best_hit.as_ref().map(|b| t < b.0).unwrap_or(true);
                    if is_closer {
                        if let (Some(wid), Some(tgt)) =
                            (slot.video_widget_id.clone(), slot.video_target.clone())
                        {
                            best_hit = Some((
                                t,
                                VrPointerTarget::FloatingVideo {
                                    win_id: win_id.clone(),
                                    widget_id: wid,
                                    target: tgt,
                                },
                                u.clamp(0.0, 1.0),
                                v.clamp(0.0, 1.0),
                                hit_world,
                                normal,
                            ));
                        }
                    }
                }
            }

            // Dedicated outside bottom-right resize handle hit target (never blocks clicks inside the window).
            if !slot.locked {
                if let Some((c_pos, c_norm)) = floating_corner_world(slot) {
                    let handle_mat = basis_from_normal(c_norm, c_pos);
                    if let Some((t, u, v, hit_world, normal)) =
                        raycast_overlay_plane(ptr_mat, &handle_mat, 0.056, 0.056, 0.0)
                    {
                        let is_closer = best_hit.as_ref().map(|b| t < b.0).unwrap_or(true);
                        if is_closer {
                            best_hit = Some((
                                t,
                                VrPointerTarget::FloatingResizeHandle(win_id.clone()),
                                u,
                                v,
                                hit_world,
                                normal,
                            ));
                        }
                    }
                }
            }
        }

        best_hit
    }

    fn apply_visibility(&mut self, opacity: f32) {
        let clamped = opacity.clamp(0.0, 1.0);
        unsafe {
            let ov = &*self.client.overlay;
            let _ = (ov.SetOverlayAlpha)(self.handle, clamped);
            if clamped > 0.01 && !self.is_visible {
                let _ = (ov.ShowOverlay)(self.handle);
                self.is_visible = true;
                debug!("wrist overlay shown");
            } else if clamped <= 0.01 && self.is_visible {
                let _ = (ov.HideOverlay)(self.handle);
                self.is_visible = false;
                debug!("wrist overlay hidden (low-power mode)");
            }
        }
    }

    fn update_pointer_dot(&mut self, hand_idx: usize, target: Option<([f32; 3], [f32; 3])>) {
        let Some(dot) = self.dot_handles[hand_idx] else {
            return;
        };
        unsafe {
            let ov = &*self.client.overlay;
            if let Some((pos, normal)) = target {
                // Place dot 8mm in front of the overlay surface (SortOrder=100) so it never gets occluded.
                let offset_pos = [
                    pos[0] + normal[0] * 0.008,
                    pos[1] + normal[1] * 0.008,
                    pos[2] + normal[2] * 0.008,
                ];
                let mat = basis_from_normal(normal, offset_pos);
                let _ = (ov.SetOverlayTransformAbsolute)(dot, TRACKING_UNIVERSE_STANDING, &mat);
                if !self.dot_visible[hand_idx] {
                    let _ = (ov.ShowOverlay)(dot);
                    self.dot_visible[hand_idx] = true;
                }
            } else if self.dot_visible[hand_idx] {
                let _ = (ov.HideOverlay)(dot);
                self.dot_visible[hand_idx] = false;
            }
        }
    }

    fn update_resize_handle(&mut self, badge: Option<([f32; 3], [f32; 3])>) {
        let Some(handle) = self.resize_handle else {
            return;
        };
        unsafe {
            let ov = &*self.client.overlay;
            if let Some((pos, normal)) = badge {
                let offset_pos = [
                    pos[0] + normal[0] * 0.014,
                    pos[1] + normal[1] * 0.014,
                    pos[2] + normal[2] * 0.014,
                ];
                let mat = basis_from_normal(normal, offset_pos);
                let _ = (ov.SetOverlayTransformAbsolute)(handle, TRACKING_UNIVERSE_STANDING, &mat);
                if !self.resize_handle_visible {
                    let _ = (ov.ShowOverlay)(handle);
                    self.resize_handle_visible = true;
                }
            } else if self.resize_handle_visible {
                let _ = (ov.HideOverlay)(handle);
                self.resize_handle_visible = false;
            }
        }
    }

    fn update_laser_beam(
        &mut self,
        hand_idx: usize,
        beam: Option<([f32; 3], [f32; 3], f32, [f32; 3], f32)>,
    ) {
        let Some(laser) = self.laser_handles[hand_idx] else {
            return;
        };
        unsafe {
            let ov = &*self.client.overlay;
            if let Some((origin, dir, len_m, hmd_pos, alpha)) = beam {
                // Keep beam as a short, clean ~22cm fading stub so the user's eye naturally
                // extrapolates to the topmost pointer dot without visual clutter.
                let len = len_m.clamp(0.03, 0.22);
                let start_offset = 0.025;
                let actual_len = (len - start_offset).max(0.02);
                let mid = [
                    origin[0] + dir[0] * (start_offset + actual_len * 0.5),
                    origin[1] + dir[1] * (start_offset + actual_len * 0.5),
                    origin[2] + dir[2] * (start_offset + actual_len * 0.5),
                ];
                let to_hmd = normalize3(sub3(hmd_pos, mid));
                let y_axis = normalize3(dir);
                let x_axis = normalize3(cross3(y_axis, to_hmd));
                let z_axis = normalize3(cross3(x_axis, y_axis));
                let mat = HmdMatrix34_t {
                    m: [
                        [x_axis[0], y_axis[0], z_axis[0], mid[0]],
                        [x_axis[1], y_axis[1], z_axis[1], mid[1]],
                        [x_axis[2], y_axis[2], z_axis[2], mid[2]],
                    ],
                };
                // Texture is 4x512 (aspect 1:128), so height = width * 128 => width = actual_len / 128.
                let width_m = (actual_len / 128.0).clamp(0.0018, 0.024);
                let _ = (ov.SetOverlayWidthInMeters)(laser, width_m);
                let _ = (ov.SetOverlayAlpha)(laser, alpha);
                let _ = (ov.SetOverlayTransformAbsolute)(laser, TRACKING_UNIVERSE_STANDING, &mat);
                if !self.laser_visible[hand_idx] {
                    let _ = (ov.ShowOverlay)(laser);
                    self.laser_visible[hand_idx] = true;
                }
            } else if self.laser_visible[hand_idx] {
                let _ = (ov.HideOverlay)(laser);
                self.laser_visible[hand_idx] = false;
            }
        }
    }

    fn trigger_haptic(&self, device_index: u32, duration_us: u16) {
        if device_index == K_UN_TRACKED_DEVICE_INDEX_INVALID {
            return;
        }
        unsafe {
            ((*self.client.system).TriggerHapticPulse)(device_index, 0, duration_us);
        }
    }

    fn controller_index(&self, role: i32) -> u32 {
        unsafe { ((*self.client.system).GetTrackedDeviceIndexForControllerRole)(role) }
    }

    fn read_battery(&self, device_index: u32) -> DeviceBattery {
        if device_index == K_UN_TRACKED_DEVICE_INDEX_INVALID {
            return DeviceBattery::default();
        }
        unsafe {
            let sys = &*self.client.system;
            if !(sys.IsTrackedDeviceConnected)(device_index) {
                return DeviceBattery::default();
            }
            let mut err_pct = 0;
            let pct_f = (sys.GetFloatTrackedDeviceProperty)(
                device_index,
                PROP_DEVICE_BATTERY_PERCENTAGE_FLOAT,
                &mut err_pct,
            );
            let mut err_chg = 0;
            let charging = (sys.GetBoolTrackedDeviceProperty)(
                device_index,
                PROP_DEVICE_IS_CHARGING_BOOL,
                &mut err_chg,
            );
            let percent = if err_pct == 0 && (0.0..=1.0).contains(&pct_f) {
                Some((pct_f * 100.0).round() as u8)
            } else {
                None
            };
            DeviceBattery {
                percent,
                charging: err_chg == 0 && charging,
            }
        }
    }

    fn poll_system_quit(&self) -> bool {
        let mut raw = VREvent_t::default();
        let size = std::mem::size_of::<VREvent_t>() as u32;
        let mut quit = false;
        unsafe {
            let sys = &*self.client.system;
            while (sys.PollNextEvent)(&mut raw, size) {
                if raw.eventType == VR_EVENT_QUIT {
                    quit = true;
                }
            }
        }
        quit
    }
}

impl Drop for OpenVrOverlayBackend {
    fn drop(&mut self) {
        self.close_all_floating_windows();
        self.finish_closing_windows();
        unsafe {
            for dot in self.dot_handles.into_iter().flatten() {
                let _ = ((*self.client.overlay).DestroyOverlay)(dot);
            }
            for laser in self.laser_handles.into_iter().flatten() {
                let _ = ((*self.client.overlay).DestroyOverlay)(laser);
            }
            if let Some(hud) = self.hud_notif_handle.take() {
                let _ = ((*self.client.overlay).DestroyOverlay)(hud);
            }
            let _ = ((*self.client.overlay).DestroyOverlay)(self.handle);
        }
    }
}

/// Keep a floating window's dedicated GPU video overlay positioned seamlessly beneath its toolbar.
unsafe fn sync_floating_video_transform(
    slot: &mut FloatingOverlaySlot,
    ov: &crate::vr::openvr_ffi::VR_IVROverlay_FnTable,
) {
    let Some(vh) = slot.video_handle else {
        return;
    };
    let full_h = slot.width_meters
        * (slot.canvas_height as f32 / slot.canvas_width.max(1) as f32);
    let bar_h = slot.width_meters
        * (slot.active_content_height as f32 / slot.canvas_width.max(1) as f32);
    let vid_h = slot.width_meters * slot.video_aspect;
    let content_bottom = full_h * 0.5 - bar_h;
    let offset_y = content_bottom - 0.008 - vid_h * 0.5;
    let shift = matrix34_from_euler_translation([0.0, 0.0, 0.0], [0.0, offset_y, 0.0]);
    slot.video_world_transform = matrix34_mul(&slot.world_transform, &shift);
    unsafe {
        let _ = (ov.SetOverlayWidthInMeters)(vh, slot.width_meters);
        let _ = (ov.SetOverlayTransformAbsolute)(
            vh,
            TRACKING_UNIVERSE_STANDING,
            &slot.video_world_transform,
        );
    }
}

/// Place a floating 3D window directly in front of the HMD at `distance_m`, upright and facing the user.
fn compute_floating_world_transform(
    hmd_mat: Option<&HmdMatrix34_t>,
    distance_m: f32,
) -> HmdMatrix34_t {
    let (hmd_pos, hmd_fwd) = match hmd_mat {
        Some(m) => (matrix34_translation(m), normalize3(matrix34_forward_neg_z(m))),
        None => ([0.0, 1.5, 0.0], [0.0, 0.0, -1.0]),
    };

    let center = [
        hmd_pos[0] + hmd_fwd[0] * distance_m,
        hmd_pos[1] + hmd_fwd[1] * distance_m - 0.04,
        hmd_pos[2] + hmd_fwd[2] * distance_m,
    ];
    // Overlay +Z normal points back toward the HMD (`-hmd_fwd`).
    let normal = [-hmd_fwd[0], -hmd_fwd[1], -hmd_fwd[2]];
    basis_from_normal(normal, center)
}

/// Create a tiny static dot overlay (single one-time `SetOverlayRaw` upload at startup).
fn create_pointer_dot_overlay(
    client: &OpenVrClient,
    suffix: &str,
    rgb: [u8; 3],
) -> Option<VROverlayHandle_t> {
    let key = CString::new(format!("wristrig.overlay.pointer_dot.{suffix}")).ok()?;
    let name = CString::new(format!("WristRig Pointer ({suffix})")).ok()?;
    let mut handle: VROverlayHandle_t = 0;

    unsafe {
        let ov = &*client.overlay;
        if (ov.CreateOverlay)(key.as_ptr(), name.as_ptr(), &mut handle) != 0 {
            return None;
        }
        let _ = (ov.SetOverlayWidthInMeters)(handle, 0.014);
        let _ = (ov.SetOverlaySortOrder)(handle, 100);
        let _ = (ov.SetOverlayInputMethod)(handle, VR_OVERLAY_INPUT_METHOD_NONE);

        // Generate a 32x32 high-contrast white dot with a subtle dark outer ring
        // so it stays clearly visible over both dark VR themes and bright white Desktop windows.
        let mut rgba = vec![0u8; 32 * 32 * 4];
        for y in 0..32 {
            for x in 0..32 {
                let dx = (x as f32 - 15.5) / 15.5;
                let dy = (y as f32 - 15.5) / 15.5;
                let r = (dx * dx + dy * dy).sqrt();
                let idx = (y * 32 + x) * 4;
                if r <= 0.96 {
                    if r > 0.72 {
                        rgba[idx] = 8;
                        rgba[idx + 1] = 12;
                        rgba[idx + 2] = 20;
                        rgba[idx + 3] = 225;
                    } else {
                        rgba[idx] = rgb[0];
                        rgba[idx + 1] = rgb[1];
                        rgba[idx + 2] = rgb[2];
                        rgba[idx + 3] = 252;
                    }
                }
            }
        }
        let _ = (ov.SetOverlayRaw)(handle, rgba.as_ptr().cast(), 32, 32, 4);
        let _ = (ov.HideOverlay)(handle);
    }
    Some(handle)
}

/// Create a crisp 48x48 bottom-right corner resize handle icon overlay (one-time upload).
fn create_resize_handle_overlay(client: &OpenVrClient) -> Option<VROverlayHandle_t> {
    let key = CString::new("wristrig.overlay.resize_handle").ok()?;
    let name = CString::new("WristRig Resize Handle").ok()?;
    let mut handle: VROverlayHandle_t = 0;

    unsafe {
        let ov = &*client.overlay;
        if (ov.CreateOverlay)(key.as_ptr(), name.as_ptr(), &mut handle) != 0 {
            return None;
        }
        let _ = (ov.SetOverlayWidthInMeters)(handle, 0.034);
        let _ = (ov.SetOverlaySortOrder)(handle, 95);
        let _ = (ov.SetOverlayInputMethod)(handle, VR_OVERLAY_INPUT_METHOD_NONE);

        let sz = 48usize;
        let mut rgba = vec![0u8; sz * sz * 4];
        let set_px = |buf: &mut [u8], x: i32, y: i32, r: u8, g: u8, b: u8, a: u8| {
            if x >= 0 && x < sz as i32 && y >= 0 && y < sz as i32 {
                let i = (y as usize * sz + x as usize) * 4;
                buf[i] = r;
                buf[i + 1] = g;
                buf[i + 2] = b;
                buf[i + 3] = a;
            }
        };
        for y in 0..sz as i32 {
            for x in 0..sz as i32 {
                let dx = x as f32 - 23.5;
                let dy = y as f32 - 23.5;
                let d = dx.hypot(dy);
                if d <= 21.5 {
                    if d >= 18.5 {
                        set_px(&mut rgba, x, y, 56, 189, 248, 245);
                    } else {
                        set_px(&mut rgba, x, y, 15, 23, 42, 215);
                    }
                }
            }
        }
        for t in 13..=34i32 {
            for w in -1..=1i32 {
                set_px(&mut rgba, t + w, t, 255, 255, 255, 250);
                set_px(&mut rgba, t, t + w, 255, 255, 255, 250);
            }
        }
        for k in 0..=8i32 {
            for w in 0..=2i32 {
                set_px(&mut rgba, 13 + k, 13 + w, 255, 255, 255, 250);
                set_px(&mut rgba, 13 + w, 13 + k, 255, 255, 255, 250);
                set_px(&mut rgba, 34 - k, 34 - w, 255, 255, 255, 250);
                set_px(&mut rgba, 34 - w, 34 - k, 255, 255, 255, 250);
            }
        }
        let _ = (ov.SetOverlayRaw)(handle, rgba.as_ptr().cast(), sz as u32, sz as u32, 4);
        let _ = (ov.HideOverlay)(handle);
    }
    Some(handle)
}

/// Compute the world position & normal of a floating window's bottom-right corner for the resize badge.
fn floating_corner_world(slot: &FloatingOverlaySlot) -> Option<([f32; 3], [f32; 3])> {
    let (mat, w_m, y_bottom_local) = if slot.video_handle.is_some() {
        let vh = slot.width_meters * slot.video_aspect;
        (&slot.video_world_transform, slot.width_meters, -vh * 0.5)
    } else {
        let full_h = slot.width_meters * (slot.canvas_height as f32 / slot.canvas_width.max(1) as f32);
        let content_h = slot.width_meters * (slot.active_content_height as f32 / slot.canvas_width.max(1) as f32);
        (&slot.world_transform, slot.width_meters, full_h * 0.5 - content_h)
    };
    let center = matrix34_translation(mat);
    let ax = normalize3(matrix34_axis_x(mat));
    let ay = normalize3(matrix34_axis_y(mat));
    let az = normalize3(matrix34_axis_z(mat));
    let curv = slot.curvature.clamp(0.0, 1.0);
    let (lx, lz, face_norm) = if curv > 0.005 {
        let theta = curv * std::f32::consts::TAU;
        let r = w_m / theta;
        let half_ang = theta * 0.5 + (0.022 / r);
        let cx = r * half_ang.sin();
        let cz = r * (1.0 - half_ang.cos());
        let nx_l = -half_ang.sin();
        let nz_l = half_ang.cos();
        let wn = normalize3([
            ax[0] * nx_l + az[0] * nz_l,
            ax[1] * nx_l + az[1] * nz_l,
            ax[2] * nx_l + az[2] * nz_l,
        ]);
        (cx, cz, wn)
    } else {
        (w_m * 0.5 + 0.022, 0.0, az)
    };
    let ly = y_bottom_local - 0.022;
    let pos = [
        center[0] + ax[0] * lx + ay[0] * ly + az[0] * lz,
        center[1] + ax[1] * lx + ay[1] * ly + az[1] * lz,
        center[2] + ax[2] * lx + ay[2] * ly + az[2] * lz,
    ];
    Some((pos, face_norm))
}

/// Raycast onto an unbounded plane and return `(t, hit_world, normal, dist_from_center)`.
fn raycast_unbounded_plane_dist(
    controller_mat: &HmdMatrix34_t,
    plane_mat: &HmdMatrix34_t,
) -> Option<(f32, [f32; 3], [f32; 3], f32)> {
    let ray_origin = matrix34_translation(controller_mat);
    let ray_dir = normalize3(matrix34_transform_dir(controller_mat, [0.0, -0.61, -0.79]));
    let center = matrix34_translation(plane_mat);
    let ax = normalize3(matrix34_axis_x(plane_mat));
    let ay = normalize3(matrix34_axis_y(plane_mat));
    let normal = normalize3(matrix34_axis_z(plane_mat));
    let denom = dot3(ray_dir, normal);
    if denom.abs() < 1e-4 {
        return None;
    }
    let t = dot3(sub3(center, ray_origin), normal) / denom;
    if !(0.02..=4.0).contains(&t) {
        return None;
    }
    let hit = [
        ray_origin[0] + ray_dir[0] * t,
        ray_origin[1] + ray_dir[1] * t,
        ray_origin[2] + ray_dir[2] * t,
    ];
    let local = sub3(hit, center);
    let lx = dot3(local, ax);
    let ly = dot3(local, ay);
    Some((t, hit, normal, lx.hypot(ly)))
}

/// Create a thin 4x512 glowing laser beam overlay (one-time `SetOverlayRaw` upload at startup).
fn create_laser_overlay(
    client: &OpenVrClient,
    suffix: &str,
    rgb: [u8; 3],
) -> Option<VROverlayHandle_t> {
    let key = CString::new(format!("wristrig.overlay.laser.{suffix}")).ok()?;
    let name = CString::new(format!("WristRig Laser ({suffix})")).ok()?;
    let mut handle: VROverlayHandle_t = 0;

    unsafe {
        let ov = &*client.overlay;
        if (ov.CreateOverlay)(key.as_ptr(), name.as_ptr(), &mut handle) != 0 {
            return None;
        }
        let _ = (ov.SetOverlayWidthInMeters)(handle, 0.003);
        let _ = (ov.SetOverlaySortOrder)(handle, 19);
        let _ = (ov.SetOverlayInputMethod)(handle, VR_OVERLAY_INPUT_METHOD_NONE);

        let w = 4usize;
        let h = 512usize;
        let mut rgba = vec![0u8; w * h * 4];
        for y in 0..h {
            // Soft fade at both controller end (bottom, v=1) and beam tip (top, v=0) for a clean short stub.
            let v = y as f32 / (h - 1) as f32;
            let base_fade = if v > 0.85 {
                ((1.0 - v) / 0.15).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let tip_fade = (v / 0.55).clamp(0.0, 1.0);
            let len_fade = base_fade * tip_fade;
            for x in 0..w {
                let edge_fade = if x == 0 || x == w - 1 { 0.45 } else { 1.0 };
                let alpha = (230.0 * len_fade * edge_fade).round() as u8;
                let idx = (y * w + x) * 4;
                rgba[idx] = rgb[0];
                rgba[idx + 1] = rgb[1];
                rgba[idx + 2] = rgb[2];
                rgba[idx + 3] = alpha;
            }
        }
        let _ = (ov.SetOverlayRaw)(handle, rgba.as_ptr().cast(), w as u32, h as u32, 4);
        let _ = (ov.HideOverlay)(handle);
    }
    Some(handle)
}

/// Raycast from the pointer controller (38° downward Touch laser direction `(0, -0.61, -0.79)`)
/// onto a flat or OpenVR-curved overlay surface. Returns `(distance_t, u, v, hit_world_pos, surface_normal)`.
fn raycast_overlay_plane(
    controller_mat: &HmdMatrix34_t,
    overlay_mat: &HmdMatrix34_t,
    width_m: f32,
    height_m: f32,
    curvature: f32,
) -> Option<(f32, f32, f32, [f32; 3], [f32; 3])> {
    let ray_origin = matrix34_translation(controller_mat);
    let ray_dir = normalize3(matrix34_transform_dir(controller_mat, [0.0, -0.61, -0.79]));

    let plane_center = matrix34_translation(overlay_mat);
    let axis_x = normalize3(matrix34_axis_x(overlay_mat));
    let axis_y = normalize3(matrix34_axis_y(overlay_mat));
    let normal = normalize3(matrix34_axis_z(overlay_mat));

    let half_h = height_m * 0.5;
    let curv = curvature.clamp(0.0, 1.0);

    if curv > 0.005 {
        // OpenVR `SetOverlayCurvature` maps curvature = 1.0 to a full 360° cylinder (TAU = 2*PI),
        // tangent at local (0,0,0) and curving toward the user (+Z).
        let theta = curv * std::f32::consts::TAU;
        let r = width_m / theta;
        let rel_o = sub3(ray_origin, plane_center);
        let ox = dot3(rel_o, axis_x);
        let oy = dot3(rel_o, axis_y);
        let oz = dot3(rel_o, normal);
        let dx = dot3(ray_dir, axis_x);
        let dy = dot3(ray_dir, axis_y);
        let dz = dot3(ray_dir, normal);

        // Cylinder: x^2 + (z - r)^2 = r^2
        let oz_r = oz - r;
        let a = dx * dx + dz * dz;
        if a > 1e-8 {
            let b = 2.0 * (ox * dx + oz_r * dz);
            let c = ox * ox + oz_r * oz_r - r * r;
            let disc = b * b - 4.0 * a * c;
            if disc >= 0.0 {
                let sqrt_d = disc.sqrt();
                let t1 = (-b - sqrt_d) / (2.0 * a);
                let t2 = (-b + sqrt_d) / (2.0 * a);
                // Concave (inner, user-facing) hit: dot(ray_dir_local, inward_normal) < 0.
                for t in [t2, t1] {
                    if !(0.005..=3.0).contains(&t) {
                        continue;
                    }
                    let lx = ox + dx * t;
                    let ly = oy + dy * t;
                    let lz = oz + dz * t;
                    if ly.abs() > half_h {
                        continue;
                    }
                    let angle = lx.atan2(r - lz);
                    if angle.abs() > theta * 0.5 {
                        continue;
                    }
                    let nx_l = -lx / r;
                    let nz_l = (r - lz) / r;
                    if dx * nx_l + dz * nz_l >= -1e-4 {
                        continue;
                    }
                    let u = 0.5 + angle / theta;
                    let v = 0.5 - (ly / height_m);
                    let hit = [
                        ray_origin[0] + ray_dir[0] * t,
                        ray_origin[1] + ray_dir[1] * t,
                        ray_origin[2] + ray_dir[2] * t,
                    ];
                    let world_norm = normalize3([
                        axis_x[0] * nx_l + normal[0] * nz_l,
                        axis_x[1] * nx_l + normal[1] * nz_l,
                        axis_x[2] * nx_l + normal[2] * nz_l,
                    ]);
                    return Some((t, u, v, hit, world_norm));
                }
            }
        }
        return None;
    }

    let denom = dot3(ray_dir, normal);
    if denom >= -1e-4 {
        return None;
    }

    let diff = sub3(plane_center, ray_origin);
    let t = dot3(diff, normal) / denom;
    if !(0.005..=3.0).contains(&t) {
        return None;
    }

    let hit = [
        ray_origin[0] + ray_dir[0] * t,
        ray_origin[1] + ray_dir[1] * t,
        ray_origin[2] + ray_dir[2] * t,
    ];
    let local = sub3(hit, plane_center);
    let lx = dot3(local, axis_x);
    let ly = dot3(local, axis_y);

    let half_w = width_m * 0.5;
    if lx.abs() > half_w || ly.abs() > half_h {
        return None;
    }

    let u = (lx / width_m) + 0.5;
    let v = 0.5 - (ly / height_m);
    Some((t, u, v, hit, normal))
}

fn basis_from_normal(normal: [f32; 3], pos: [f32; 3]) -> HmdMatrix34_t {
    let z = normalize3(normal);
    let up_ref = if z[1].abs() < 0.95 {
        [0.0, 1.0, 0.0]
    } else {
        [1.0, 0.0, 0.0]
    };
    let x = normalize3(cross3(up_ref, z));
    let y = cross3(z, x);
    HmdMatrix34_t {
        m: [
            [x[0], y[0], z[0], pos[0]],
            [x[1], y[1], z[1], pos[1]],
            [x[2], y[2], z[2], pos[2]],
        ],
    }
}

fn dot3(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn sub3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn cross3(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

fn normalize3(v: [f32; 3]) -> [f32; 3] {
    let len = (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt();
    if len < 1e-6 {
        [0.0, 0.0, 1.0]
    } else {
        [v[0] / len, v[1] / len, v[2] / len]
    }
}

/// Combine ergonomic wrist preset (`back_of_wrist` / `inner_wrist`) with user offsets.
/// For `back_of_wrist` on the left hand (classic watch-glance pose):
///   - Overlay +X (right)  = -Z (toward fingertips)
///   - Overlay +Y (up)     = -Y (toward pinky side)
///   - Overlay +Z (normal) = -X (outward from back of hand)
fn compute_wrist_preset_mat(hand: WristHand, preset: WristPreset) -> HmdMatrix34_t {
    match (hand, preset) {
        (WristHand::Left, WristPreset::BackOfWrist) => HmdMatrix34_t {
            m: [
                [0.0, 0.0, -1.0, -0.035],
                [0.0, -1.0, 0.0, -0.010],
                [-1.0, 0.0, 0.0, 0.115],
            ],
        },
        (WristHand::Right, WristPreset::BackOfWrist) => HmdMatrix34_t {
            m: [
                [0.0, 0.0, 1.0, 0.035],
                [0.0, -1.0, 0.0, -0.010],
                [1.0, 0.0, 0.0, 0.115],
            ],
        },
        (WristHand::Left, WristPreset::InnerWrist) => HmdMatrix34_t {
            m: [
                [0.0, 0.0, 1.0, 0.035],
                [0.0, 1.0, 0.0, -0.010],
                [-1.0, 0.0, 0.0, 0.115],
            ],
        },
        (WristHand::Right, WristPreset::InnerWrist) => HmdMatrix34_t {
            m: [
                [0.0, 0.0, -1.0, -0.035],
                [0.0, 1.0, 0.0, -0.010],
                [1.0, 0.0, 0.0, 0.115],
            ],
        },
        // Not on a wrist: see `compute_mount_base_mat`.
        (WristHand::Head | WristHand::World, _) => matrix34_from_euler_translation([0.0; 3], [0.0; 3]),
    }
}

/// Where the panel sits before the user's own offset, relative to what it is mounted on.
fn compute_mount_base_mat(config: &WristConfig) -> HmdMatrix34_t {
    match config.hand {
        WristHand::Left | WristHand::Right => compute_wrist_preset_mat(config.hand, config.preset),
        // In front of the face and a little below the line of sight, facing the wearer.
        WristHand::Head => matrix34_from_euler_translation([0.0; 3], HEAD_MOUNT_POSITION),
        // The offset is the pose in the play space itself.
        WristHand::World => matrix34_from_euler_translation([0.0; 3], [0.0; 3]),
    }
}

/// Default spot of a head-mounted panel in headset space (metres; -Z is forward).
const HEAD_MOUNT_POSITION: [f32; 3] = [0.0, -0.10, -0.45];
/// Where a world-mounted panel is assumed to be until it has been placed.
const WORLD_MOUNT_FALLBACK_POSITION: [f32; 3] = [0.0, 1.2, -0.5];

/// The user's own offset (rotation in degrees, position) for the current mount.
fn mount_offset(config: &WristConfig) -> ([f32; 3], [f32; 3]) {
    match config.hand {
        WristHand::Left | WristHand::Right => (config.rotation_offset, config.position_offset),
        WristHand::Head => (config.head_rotation_offset, config.head_position_offset),
        WristHand::World => (
            config.world_rotation,
            config.world_position.unwrap_or(WORLD_MOUNT_FALLBACK_POSITION),
        ),
    }
}

/// Store an offset for the current mount only, so each mount keeps its own placement.
fn set_mount_offset(config: &mut WristConfig, rot_deg: [f32; 3], pos: [f32; 3]) {
    match config.hand {
        WristHand::Left | WristHand::Right => {
            config.rotation_offset = rot_deg;
            config.position_offset = pos;
        }
        WristHand::Head => {
            config.head_rotation_offset = rot_deg;
            config.head_position_offset = pos;
        }
        WristHand::World => {
            config.world_rotation = rot_deg;
            config.world_position = Some(pos);
        }
    }
}

fn compute_wrist_transform(config: &WristConfig) -> HmdMatrix34_t {
    let (rot_deg, pos) = mount_offset(config);
    matrix34_mul(
        &compute_mount_base_mat(config),
        &matrix34_from_euler_translation(rot_deg, pos),
    )
}

#[cfg(target_os = "windows")]
mod d3d11_tex {
    use std::ffi::c_void;

    use anyhow::{Context, Result};
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device,
        ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::core::Interface;

    pub struct D3d11TextureUploader {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        texture: Option<ID3D11Texture2D>,
        d2d: Option<crate::skin::d2d::D2dGpuSurface>,
        width: u32,
        height: u32,
    }

    impl D3d11TextureUploader {
        pub fn new() -> Result<Self> {
            let feature_levels = [D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("D3D11CreateDevice failed")?;
            }

            let device = device.context("D3D11 device missing")?;
            let context = context.context("D3D11 context missing")?;
            // Elevate GPU scheduling priority so tiny overlay UI updates aren't starved behind 99% VR games.
            if let Ok(dxgi_dev) = device.cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice>() {
                unsafe {
                    let _ = dxgi_dev.SetGPUThreadPriority(5);
                }
            }
            let d2d = crate::skin::d2d::D2dGpuSurface::new(device.clone(), context.clone()).ok();

            Ok(Self {
                device,
                context,
                texture: None,
                d2d,
                width: 0,
                height: 0,
            })
        }

        pub fn new_d3d11_only() -> Result<Self> {
            let feature_levels = [D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    Default::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
                .context("D3D11CreateDevice (video) failed")?;
            }
            let device = device.context("D3D11 device missing")?;
            let context = context.context("D3D11 context missing")?;
            if let Ok(dxgi_dev) = device.cast::<windows::Win32::Graphics::Dxgi::IDXGIDevice>() {
                unsafe {
                    let _ = dxgi_dev.SetGPUThreadPriority(5);
                }
            }
            Ok(Self {
                device,
                context,
                texture: None,
                d2d: None,
                width: 0,
                height: 0,
            })
        }

        pub fn is_device_removed(&self) -> bool {
            unsafe { self.device.GetDeviceRemovedReason().is_err() }
        }

        pub fn has_d2d(&self) -> bool {
            self.d2d.is_some()
        }

        pub fn render_d2d(
            &mut self,
            width: u32,
            height: u32,
            cmds: &[crate::skin::d2d::UiDrawCmd],
        ) -> Result<*mut c_void> {
            let d2d = self.d2d.as_mut().context("Direct2D GPU surface unavailable")?;
            d2d.render_commands(width, height, cmds)
        }

        pub fn open_shared_texture(&self, shared_handle: u64) -> Result<ID3D11Texture2D> {
            use windows::Win32::Foundation::HANDLE;
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .OpenSharedResource(HANDLE(shared_handle as usize as *mut _), &mut tex)
                    .context("D3D11 OpenSharedResource failed")?;
            }
            tex.context("D3D11 OpenSharedResource returned null texture")
        }

        pub fn create_local_texture(
            &self,
            width: u32,
            height: u32,
            format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
        ) -> Result<ID3D11Texture2D> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("D3D11 CreateTexture2D (local video) failed")?;
            }
            tex.context("D3D11 CreateTexture2D (local video) returned null")
        }

        pub fn copy_gpu_texture(&self, dst: &ID3D11Texture2D, src: &ID3D11Texture2D) {
            if self.is_device_removed() {
                return;
            }
            let (dw, dh, df) = texture_desc_info(dst);
            let (sw, sh, sf) = texture_desc_info(src);
            if dw != sw || dh != sh || df != sf {
                return;
            }
            unsafe {
                self.context.CopyResource(dst, src);
                self.context.Flush();
            }
        }

        pub fn upload_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) -> Result<*mut c_void> {
            if self.texture.is_none() || self.width != width || self.height != height {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: DXGI_FORMAT_R8G8B8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let mut tex = None;
                unsafe {
                    self.device
                        .CreateTexture2D(&desc, None, Some(&mut tex))
                        .context("D3D11 CreateTexture2D failed")?;
                }
                self.texture = tex;
                self.width = width;
                self.height = height;
            }

            let tex = self.texture.as_ref().context("D3D11 texture missing")?;
            unsafe {
                self.context.UpdateSubresource(
                    tex,
                    0,
                    None,
                    rgba.as_ptr().cast(),
                    width * 4,
                    width * height * 4,
                );
                self.context.Flush();
            }

            Ok(tex.as_raw())
        }
    }

    pub fn texture_desc_info(
        tex: &ID3D11Texture2D,
    ) -> (u32, u32, windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT) {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            tex.GetDesc(&mut desc);
        }
        (desc.Width, desc.Height, desc.Format)
    }
}

#[cfg(test)]
mod mount_tests {
    use super::*;

    fn close(a: [f32; 3], b: [f32; 3]) -> bool {
        a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() < 1e-4)
    }

    #[test]
    fn head_mount_sits_in_front_of_the_face_facing_the_wearer() {
        let config = WristConfig { hand: WristHand::Head, ..WristConfig::default() };
        let mat = compute_wrist_transform(&config);
        assert!(close(matrix34_translation(&mat), HEAD_MOUNT_POSITION));
        // Headset space looks down -Z, so a panel in front must face +Z to be read.
        assert!(close(matrix34_axis_z(&mat), [0.0, 0.0, 1.0]));
    }

    #[test]
    fn world_mount_uses_the_stored_pose_as_is() {
        let config = WristConfig {
            hand: WristHand::World,
            world_position: Some([0.4, 1.3, -0.8]),
            world_rotation: [0.0, 30.0, 0.0],
            ..WristConfig::default()
        };
        let mat = compute_wrist_transform(&config);
        assert!(close(matrix34_translation(&mat), [0.4, 1.3, -0.8]));
        let (rot, pos) = matrix34_to_euler_translation(&mat);
        assert!(close(pos, [0.4, 1.3, -0.8]));
        assert!(close(rot, [0.0, 30.0, 0.0]));
    }

    /// Moving the panel on one mount must not disturb where it sits on the others.
    #[test]
    fn each_mount_keeps_its_own_placement() {
        let mut config = WristConfig::default();
        let wrist_before = compute_wrist_transform(&config);

        config.hand = WristHand::Head;
        set_mount_offset(&mut config, [0.0, 10.0, 0.0], [0.05, 0.0, 0.0]);
        config.hand = WristHand::World;
        set_mount_offset(&mut config, [0.0, 90.0, 0.0], [1.0, 1.0, 1.0]);

        assert_eq!(config.world_position, Some([1.0, 1.0, 1.0]));
        assert_eq!(config.head_position_offset, [0.05, 0.0, 0.0]);
        config.hand = WristHand::Left;
        let wrist_after = compute_wrist_transform(&config);
        assert!(close(matrix34_translation(&wrist_before), matrix34_translation(&wrist_after)));
        assert_eq!(config.position_offset, WristConfig::default().position_offset);
    }

    /// A config saved before these mounts existed still loads, and the new mounts round-trip.
    #[test]
    fn wrist_config_reads_old_files_and_round_trips_new_mounts() {
        let old: WristConfig = serde_json::from_str(r#"{"hand":"right","preset":"back_of_wrist"}"#).unwrap();
        assert_eq!(old.hand, WristHand::Right);
        assert_eq!(old.world_position, None);

        let mut config = WristConfig { hand: WristHand::World, ..WristConfig::default() };
        let unplaced = serde_json::to_value(&config).unwrap();
        assert_eq!(unplaced["hand"], "world");
        assert!(unplaced.get("world_position").is_none());
        config.world_position = Some([0.0, 1.2, -0.5]);
        let back: WristConfig = serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
        assert_eq!(back.world_position, Some([0.0, 1.2, -0.5]));
    }
}