//! OpenVR IVRInput 4-action-set manager with independent per-hand hysteresis priority capture
//! to support dual-hand interaction on 3D floating windows while preventing input bleed into VR games.

use std::ffi::CString;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use tracing::{info, warn};

use crate::vr::openvr_ffi::{
    InputAnalogActionData_t, InputDigitalActionData_t, K_N_ACTION_SET_OVERLAY_GLOBAL_PRIORITY_MIN,
    VRActionHandle_t, VRActionSetHandle_t, VRActiveActionSet_t, VRInputValueHandle_t,
    VR_IVRInput_FnTable,
};

const TRIGGER_CAPTURE_START: f32 = 0.05;
const TRIGGER_CAPTURE_END: f32 = 0.02;
const STICK_CAPTURE_START: f32 = 0.12;
const STICK_CAPTURE_END: f32 = 0.06;
const GRIP_CAPTURE_START: f32 = 0.15;
const GRIP_CAPTURE_END: f32 = 0.05;
const CLICK_PRESS_THRESHOLD: f32 = 0.50;
const CLICK_RELEASE_THRESHOLD: f32 = 0.25;
const GRIP_PRESS_THRESHOLD: f32 = 0.60;
const GRIP_RELEASE_THRESHOLD: f32 = 0.35;
const CLICK_DEBOUNCE: Duration = Duration::from_millis(45);
const REPEAT_INITIAL_DELAY: Duration = Duration::from_millis(380);
const REPEAT_INTERVAL: Duration = Duration::from_millis(75);
/// Holding the keyboard button this long hides or shows the main panel instead.
const PANEL_TOGGLE_HOLD: Duration = Duration::from_millis(600);

/// Output of a single IVRInput polling tick for one hand.
#[derive(Debug, Clone, Copy, Default)]
pub struct PointerInputFrame {
    pub clicked_down: bool,
    pub clicked_up: bool,
    pub trigger_repeat: bool,
    pub right_clicked_down: bool,
    pub middle_clicked_down: bool,
    /// The keyboard button was released after a short press that began over a panel.
    pub toggle_keyboard_down: bool,
    /// The keyboard button was held (anywhere), or the dedicated action was pressed.
    pub toggle_panel_down: bool,
    /// The dedicated "hide / show everything" action was pressed. Unbound by default.
    pub toggle_all_down: bool,
    pub stick_y: f32,
    pub grip_pressed: bool,
    pub grip_just_pressed: bool,
    pub grip_just_released: bool,
}

#[derive(Default)]
struct HandInputState {
    capturing_trigger: bool,
    capturing_stick: bool,
    capturing_grip: bool,
    trigger_pressed: bool,
    grip_pressed: bool,
    right_pressed: bool,
    middle_pressed: bool,
    kb_pressed: bool,
    /// The held keyboard button began over a panel, so it is captured from the game.
    kb_capturing: bool,
    kb_held_since: Option<Instant>,
    kb_long_fired: bool,
    panel_action_pressed: bool,
    all_action_pressed: bool,
    last_click_at: Option<Instant>,
    trigger_held_since: Option<Instant>,
    last_repeat_at: Option<Instant>,
}

impl HandInputState {
    /// Advance the keyboard button by one frame. It does two things: a short press that began
    /// over a panel toggles the keyboard when it is released; holding it, wherever the hand
    /// points, toggles the main panel. Only a press that began over a panel is captured from
    /// the game. Returns `(toggle_keyboard, toggle_panel)`.
    fn step_keyboard_button(&mut self, down: bool, hovering_panel: bool, now: Instant) -> (bool, bool) {
        let mut toggle_keyboard = false;
        let mut toggle_panel = false;
        if !self.kb_pressed && down {
            self.kb_pressed = true;
            self.kb_capturing = hovering_panel;
            self.kb_held_since = Some(now);
            self.kb_long_fired = false;
        } else if self.kb_pressed && down {
            let held_long = self
                .kb_held_since
                .is_some_and(|since| now.duration_since(since) >= PANEL_TOGGLE_HOLD);
            if held_long && !self.kb_long_fired {
                self.kb_long_fired = true;
                toggle_panel = true;
            }
        } else if self.kb_pressed {
            toggle_keyboard = self.kb_capturing && !self.kb_long_fired;
            self.kb_pressed = false;
            self.kb_capturing = false;
            self.kb_held_since = None;
        }
        (toggle_keyboard, toggle_panel)
    }
}

/// Manages `main`, `trigger`, `stick`, `grip`, and `buttons` action sets for both hands independently.
pub struct VrInputManager {
    input: *const VR_IVRInput_FnTable,
    set_main: VRActionSetHandle_t,
    set_trigger: VRActionSetHandle_t,
    set_stick: VRActionSetHandle_t,
    set_grip: VRActionSetHandle_t,
    set_buttons: VRActionSetHandle_t,
    act_trigger_pull: VRActionHandle_t,
    act_trigger_capture: VRActionHandle_t,
    act_stick_scroll: VRActionHandle_t,
    act_stick_capture: VRActionHandle_t,
    act_grip_pull: VRActionHandle_t,
    act_grip_capture: VRActionHandle_t,
    act_right_click: VRActionHandle_t,
    act_right_click_capture: VRActionHandle_t,
    act_middle_click: VRActionHandle_t,
    act_middle_click_capture: VRActionHandle_t,
    act_toggle_keyboard: VRActionHandle_t,
    act_toggle_keyboard_capture: VRActionHandle_t,
    act_toggle_panel: VRActionHandle_t,
    act_toggle_all: VRActionHandle_t,
    hand_left: VRInputValueHandle_t,
    hand_right: VRInputValueHandle_t,
    left: HandInputState,
    right: HandInputState,
}

impl VrInputManager {
    pub fn init(input: *const VR_IVRInput_FnTable, manifest_path: &Path) -> Result<Self> {
        let canonical = manifest_path
            .canonicalize()
            .with_context(|| format!("action manifest not found: {}", manifest_path.display()))?;
        let raw_path = canonical.to_string_lossy();
        let clean_path = raw_path.strip_prefix(r"\\?\").unwrap_or(&raw_path);
        let c_manifest = CString::new(clean_path).context("invalid manifest path")?;

        unsafe {
            let fn_tbl = &*input;
            let err = (fn_tbl.SetActionManifestPath)(c_manifest.as_ptr());
            if err != 0 {
                bail!("IVRInput::SetActionManifestPath failed (code {err}) for {clean_path}");
            }

            let set_main = get_action_set(fn_tbl, "/actions/main")?;
            let set_trigger = get_action_set(fn_tbl, "/actions/trigger")?;
            let set_stick = get_action_set(fn_tbl, "/actions/stick")?;
            let set_grip = get_action_set(fn_tbl, "/actions/grip")?;
            let set_buttons = get_action_set(fn_tbl, "/actions/buttons").unwrap_or(0);

            let act_trigger_pull = get_action(fn_tbl, "/actions/main/in/trigger_pull")?;
            let act_trigger_capture = get_action(fn_tbl, "/actions/trigger/in/trigger_capture")?;
            let act_stick_scroll = get_action(fn_tbl, "/actions/main/in/stick_scroll")?;
            let act_stick_capture = get_action(fn_tbl, "/actions/stick/in/stick_capture")?;
            let act_grip_pull = get_action(fn_tbl, "/actions/main/in/grip_pull")?;
            let act_grip_capture = get_action(fn_tbl, "/actions/grip/in/grip_capture")?;
            let act_right_click = get_action(fn_tbl, "/actions/main/in/right_click").unwrap_or(0);
            let act_right_click_capture =
                get_action(fn_tbl, "/actions/buttons/in/right_click_capture").unwrap_or(0);
            let act_middle_click = get_action(fn_tbl, "/actions/main/in/middle_click").unwrap_or(0);
            let act_middle_click_capture =
                get_action(fn_tbl, "/actions/buttons/in/middle_click_capture").unwrap_or(0);
            let act_toggle_keyboard =
                get_action(fn_tbl, "/actions/main/in/toggle_keyboard").unwrap_or(0);
            let act_toggle_keyboard_capture =
                get_action(fn_tbl, "/actions/buttons/in/toggle_keyboard_capture").unwrap_or(0);
            let act_toggle_panel =
                get_action(fn_tbl, "/actions/main/in/toggle_panel").unwrap_or(0);
            let act_toggle_all = get_action(fn_tbl, "/actions/main/in/toggle_all").unwrap_or(0);

            let hand_left = get_input_source(fn_tbl, "/user/hand/left")?;
            let hand_right = get_input_source(fn_tbl, "/user/hand/right")?;

            info!(manifest = %clean_path, "IVRInput action manifest registered");

            Ok(Self {
                input,
                set_main,
                set_trigger,
                set_stick,
                set_grip,
                set_buttons,
                act_trigger_pull,
                act_trigger_capture,
                act_stick_scroll,
                act_stick_capture,
                act_grip_pull,
                act_grip_capture,
                act_right_click,
                act_right_click_capture,
                act_middle_click,
                act_middle_click_capture,
                act_toggle_keyboard,
                act_toggle_keyboard_capture,
                act_toggle_panel,
                act_toggle_all,
                hand_left,
                hand_right,
                left: HandInputState::default(),
                right: HandInputState::default(),
            })
        }
    }

    /// Poll both left and right hands in a single `UpdateActionState` call, capturing
    /// trigger/stick/grip at global overlay priority only for the hand(s) hovering a panel.
    pub fn poll_both(
        &mut self,
        left_hovering: bool,
        right_hovering: bool,
    ) -> (PointerInputFrame, PointerInputFrame) {
        let mut active_sets = Vec::with_capacity(9);
        active_sets.push(VRActiveActionSet_t {
            ulActionSet: self.set_main,
            ulRestrictedToDevice: 0,
            ulSecondaryActionSet: 0,
            unPadding: 0,
            nPriority: 0,
        });

        let push_hand_sets = |sets: &mut Vec<VRActiveActionSet_t>,
                              st: &HandInputState,
                              hovering: bool,
                              dev: VRInputValueHandle_t,
                              set_t: VRActionSetHandle_t,
                              set_s: VRActionSetHandle_t,
                              set_g: VRActionSetHandle_t,
                              set_b: VRActionSetHandle_t| {
            if hovering || st.capturing_trigger {
                sets.push(VRActiveActionSet_t {
                    ulActionSet: set_t,
                    ulRestrictedToDevice: dev,
                    ulSecondaryActionSet: 0,
                    unPadding: 0,
                    nPriority: K_N_ACTION_SET_OVERLAY_GLOBAL_PRIORITY_MIN,
                });
            }
            if hovering || st.capturing_stick {
                sets.push(VRActiveActionSet_t {
                    ulActionSet: set_s,
                    ulRestrictedToDevice: dev,
                    ulSecondaryActionSet: 0,
                    unPadding: 0,
                    nPriority: K_N_ACTION_SET_OVERLAY_GLOBAL_PRIORITY_MIN,
                });
            }
            if hovering || st.capturing_grip {
                sets.push(VRActiveActionSet_t {
                    ulActionSet: set_g,
                    ulRestrictedToDevice: dev,
                    ulSecondaryActionSet: 0,
                    unPadding: 0,
                    nPriority: K_N_ACTION_SET_OVERLAY_GLOBAL_PRIORITY_MIN,
                });
            }
            if set_b != 0 && (hovering || st.right_pressed || st.middle_pressed || st.kb_capturing) {
                sets.push(VRActiveActionSet_t {
                    ulActionSet: set_b,
                    ulRestrictedToDevice: dev,
                    ulSecondaryActionSet: 0,
                    unPadding: 0,
                    nPriority: K_N_ACTION_SET_OVERLAY_GLOBAL_PRIORITY_MIN,
                });
            }
        };

        push_hand_sets(
            &mut active_sets,
            &self.left,
            left_hovering,
            self.hand_left,
            self.set_trigger,
            self.set_stick,
            self.set_grip,
            self.set_buttons,
        );
        push_hand_sets(
            &mut active_sets,
            &self.right,
            right_hovering,
            self.hand_right,
            self.set_trigger,
            self.set_stick,
            self.set_grip,
            self.set_buttons,
        );

        unsafe {
            let fn_tbl = &*self.input;
            let err = (fn_tbl.UpdateActionState)(
                active_sets.as_mut_ptr(),
                std::mem::size_of::<VRActiveActionSet_t>() as u32,
                active_sets.len() as u32,
            );
            if err != 0 {
                warn!(code = err, "IVRInput::UpdateActionState failed");
                return (PointerInputFrame::default(), PointerInputFrame::default());
            }

            let left_frame = self.poll_one_hand(fn_tbl, self.hand_left, left_hovering, true);
            let right_frame = self.poll_one_hand(fn_tbl, self.hand_right, right_hovering, false);
            (left_frame, right_frame)
        }
    }

    unsafe fn poll_one_hand(
        &mut self,
        fn_tbl: &VR_IVRInput_FnTable,
        restrict_device: VRInputValueHandle_t,
        hovering_panel: bool,
        is_left: bool,
    ) -> PointerInputFrame {
        let st = if is_left { &mut self.left } else { &mut self.right };

        let pull = unsafe {
            read_analog_1d(
                fn_tbl,
                self.act_trigger_pull,
                self.act_trigger_capture,
                hovering_panel || st.capturing_trigger,
                restrict_device,
            )
        };
        let (stick_x, stick_y) = unsafe {
            read_analog_2d(
                fn_tbl,
                self.act_stick_scroll,
                self.act_stick_capture,
                hovering_panel || st.capturing_stick,
                restrict_device,
            )
        };
        let stick_mag = (stick_x * stick_x + stick_y * stick_y).sqrt();
        let grip = unsafe {
            read_analog_1d(
                fn_tbl,
                self.act_grip_pull,
                self.act_grip_capture,
                hovering_panel || st.capturing_grip,
                restrict_device,
            )
        };

        if !st.capturing_trigger {
            if hovering_panel && pull > TRIGGER_CAPTURE_START {
                st.capturing_trigger = true;
            }
        } else if pull < TRIGGER_CAPTURE_END {
            st.capturing_trigger = false;
        }

        if !st.capturing_stick {
            if hovering_panel && stick_mag > STICK_CAPTURE_START {
                st.capturing_stick = true;
            }
        } else if stick_mag < STICK_CAPTURE_END {
            st.capturing_stick = false;
        }

        if !st.capturing_grip {
            if hovering_panel && grip > GRIP_CAPTURE_START {
                st.capturing_grip = true;
            }
        } else if grip < GRIP_CAPTURE_END {
            st.capturing_grip = false;
        }

        let now = Instant::now();
        let mut clicked_down = false;
        let mut clicked_up = false;
        let mut trigger_repeat = false;
        if !st.trigger_pressed && hovering_panel && pull >= CLICK_PRESS_THRESHOLD {
            st.trigger_pressed = true;
            st.trigger_held_since = Some(now);
            st.last_repeat_at = None;
            let debounced = st
                .last_click_at
                .map(|t| now.duration_since(t) < CLICK_DEBOUNCE)
                .unwrap_or(false);
            if !debounced {
                st.last_click_at = Some(now);
                clicked_down = true;
            }
        } else if st.trigger_pressed && pull <= CLICK_RELEASE_THRESHOLD {
            st.trigger_pressed = false;
            st.trigger_held_since = None;
            st.last_repeat_at = None;
            clicked_up = true;
        } else if st.trigger_pressed && hovering_panel {
            if let Some(held_since) = st.trigger_held_since {
                if now.duration_since(held_since) >= REPEAT_INITIAL_DELAY {
                    let ready = st
                        .last_repeat_at
                        .map(|t| now.duration_since(t) >= REPEAT_INTERVAL)
                        .unwrap_or(true);
                    if ready {
                        st.last_repeat_at = Some(now);
                        trigger_repeat = true;
                    }
                }
            }
        }

        let mut grip_just_pressed = false;
        let mut grip_just_released = false;
        if !st.grip_pressed && hovering_panel && grip >= GRIP_PRESS_THRESHOLD {
            st.grip_pressed = true;
            grip_just_pressed = true;
        } else if st.grip_pressed && grip <= GRIP_RELEASE_THRESHOLD {
            st.grip_pressed = false;
            grip_just_released = true;
        }

        let right_down_raw = unsafe {
            read_digital(
                fn_tbl,
                self.act_right_click,
                self.act_right_click_capture,
                hovering_panel || st.right_pressed,
                restrict_device,
            )
        };
        let middle_down_raw = unsafe {
            read_digital(
                fn_tbl,
                self.act_middle_click,
                self.act_middle_click_capture,
                hovering_panel || st.middle_pressed,
                restrict_device,
            )
        };

        let kb_down_raw = unsafe {
            read_digital(
                fn_tbl,
                self.act_toggle_keyboard,
                self.act_toggle_keyboard_capture,
                hovering_panel || st.kb_capturing,
                restrict_device,
            )
        };
        let panel_action_raw =
            unsafe { read_digital(fn_tbl, self.act_toggle_panel, 0, false, restrict_device) };
        let all_action_raw =
            unsafe { read_digital(fn_tbl, self.act_toggle_all, 0, false, restrict_device) };

        let mut right_clicked_down = false;
        if !st.right_pressed && hovering_panel && right_down_raw {
            st.right_pressed = true;
            right_clicked_down = true;
        } else if st.right_pressed && !right_down_raw {
            st.right_pressed = false;
        }

        let mut middle_clicked_down = false;
        if !st.middle_pressed && hovering_panel && middle_down_raw {
            st.middle_pressed = true;
            middle_clicked_down = true;
        } else if st.middle_pressed && !middle_down_raw {
            st.middle_pressed = false;
        }

        let (toggle_keyboard_down, mut toggle_panel_down) =
            st.step_keyboard_button(kb_down_raw, hovering_panel, Instant::now());

        if panel_action_raw && !st.panel_action_pressed {
            toggle_panel_down = true;
        }
        st.panel_action_pressed = panel_action_raw;
        let toggle_all_down = all_action_raw && !st.all_action_pressed;
        st.all_action_pressed = all_action_raw;

        PointerInputFrame {
            clicked_down,
            clicked_up,
            trigger_repeat,
            right_clicked_down,
            middle_clicked_down,
            toggle_keyboard_down,
            toggle_panel_down,
            toggle_all_down,
            stick_y,
            grip_pressed: st.grip_pressed,
            grip_just_pressed,
            grip_just_released,
        }
    }
}

unsafe fn read_digital(
    fn_tbl: &VR_IVRInput_FnTable,
    main_act: VRActionHandle_t,
    cap_act: VRActionHandle_t,
    capturing: bool,
    restrict_device: VRInputValueHandle_t,
) -> bool {
    if capturing && cap_act != 0 {
        let mut cap = InputDigitalActionData_t::default();
        let _ = unsafe {
            (fn_tbl.GetDigitalActionData)(
                cap_act,
                &mut cap,
                std::mem::size_of::<InputDigitalActionData_t>() as u32,
                restrict_device,
            )
        };
        if cap.bActive {
            return cap.bState;
        }
    }
    if main_act == 0 {
        return false;
    }
    let mut main = InputDigitalActionData_t::default();
    let _ = unsafe {
        (fn_tbl.GetDigitalActionData)(
            main_act,
            &mut main,
            std::mem::size_of::<InputDigitalActionData_t>() as u32,
            restrict_device,
        )
    };
    main.bActive && main.bState
}

unsafe fn read_analog_1d(
    fn_tbl: &VR_IVRInput_FnTable,
    main_act: VRActionHandle_t,
    cap_act: VRActionHandle_t,
    capturing: bool,
    restrict_device: VRInputValueHandle_t,
) -> f32 {
    if capturing {
        let mut cap = InputAnalogActionData_t::default();
        let _ = unsafe {
            (fn_tbl.GetAnalogActionData)(
                cap_act,
                &mut cap,
                std::mem::size_of::<InputAnalogActionData_t>() as u32,
                restrict_device,
            )
        };
        if cap.bActive {
            return cap.x;
        }
    }
    let mut main = InputAnalogActionData_t::default();
    let _ = unsafe {
        (fn_tbl.GetAnalogActionData)(
            main_act,
            &mut main,
            std::mem::size_of::<InputAnalogActionData_t>() as u32,
            restrict_device,
        )
    };
    if main.bActive { main.x } else { 0.0 }
}

unsafe fn read_analog_2d(
    fn_tbl: &VR_IVRInput_FnTable,
    main_act: VRActionHandle_t,
    cap_act: VRActionHandle_t,
    capturing: bool,
    restrict_device: VRInputValueHandle_t,
) -> (f32, f32) {
    if capturing {
        let mut cap = InputAnalogActionData_t::default();
        let _ = unsafe {
            (fn_tbl.GetAnalogActionData)(
                cap_act,
                &mut cap,
                std::mem::size_of::<InputAnalogActionData_t>() as u32,
                restrict_device,
            )
        };
        if cap.bActive {
            return (cap.x, cap.y);
        }
    }
    let mut main = InputAnalogActionData_t::default();
    let _ = unsafe {
        (fn_tbl.GetAnalogActionData)(
            main_act,
            &mut main,
            std::mem::size_of::<InputAnalogActionData_t>() as u32,
            restrict_device,
        )
    };
    if main.bActive {
        (main.x, main.y)
    } else {
        (0.0, 0.0)
    }
}

unsafe fn get_action_set(
    fn_tbl: &VR_IVRInput_FnTable,
    path: &str,
) -> Result<VRActionSetHandle_t> {
    let c = CString::new(path).expect("static CString");
    let mut handle = 0u64;
    let err = unsafe { (fn_tbl.GetActionSetHandle)(c.as_ptr(), &mut handle) };
    if err != 0 {
        bail!("GetActionSetHandle({path}) failed (code {err})");
    }
    Ok(handle)
}

unsafe fn get_action(fn_tbl: &VR_IVRInput_FnTable, path: &str) -> Result<VRActionHandle_t> {
    let c = CString::new(path).expect("static CString");
    let mut handle = 0u64;
    let err = unsafe { (fn_tbl.GetActionHandle)(c.as_ptr(), &mut handle) };
    if err != 0 {
        bail!("GetActionHandle({path}) failed (code {err})");
    }
    Ok(handle)
}

unsafe fn get_input_source(
    fn_tbl: &VR_IVRInput_FnTable,
    path: &str,
) -> Result<VRInputValueHandle_t> {
    let c = CString::new(path).expect("static CString");
    let mut handle = 0u64;
    let err = unsafe { (fn_tbl.GetInputSourceHandle)(c.as_ptr(), &mut handle) };
    if err != 0 {
        bail!("GetInputSourceHandle({path}) failed (code {err})");
    }
    Ok(handle)
}

#[cfg(test)]
mod keyboard_button_tests {
    use super::*;

    fn at(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn short_press_over_a_panel_toggles_the_keyboard_on_release() {
        let mut st = HandInputState::default();
        let t0 = Instant::now();
        assert_eq!(st.step_keyboard_button(true, true, t0), (false, false));
        assert!(st.kb_capturing);
        assert_eq!(st.step_keyboard_button(true, true, at(t0, 200)), (false, false));
        assert_eq!(st.step_keyboard_button(false, false, at(t0, 250)), (true, false));
        assert!(!st.kb_capturing);
    }

    #[test]
    fn holding_toggles_the_panel_once_and_not_the_keyboard() {
        let mut st = HandInputState::default();
        let t0 = Instant::now();
        st.step_keyboard_button(true, true, t0);
        assert_eq!(st.step_keyboard_button(true, true, at(t0, 599)), (false, false));
        assert_eq!(st.step_keyboard_button(true, true, at(t0, 600)), (false, true));
        assert_eq!(st.step_keyboard_button(true, true, at(t0, 900)), (false, false));
        assert_eq!(st.step_keyboard_button(false, true, at(t0, 950)), (false, false));
    }

    /// With the panel hidden there is nothing to point at: the hold must still work, and a
    /// short press away from any panel must do nothing and stay with the game.
    #[test]
    fn away_from_panels_only_the_hold_does_something() {
        let mut st = HandInputState::default();
        let t0 = Instant::now();
        st.step_keyboard_button(true, false, t0);
        assert!(!st.kb_capturing);
        assert_eq!(st.step_keyboard_button(false, false, at(t0, 100)), (false, false));

        st.step_keyboard_button(true, false, at(t0, 1000));
        assert_eq!(st.step_keyboard_button(true, false, at(t0, 1700)), (false, true));
        assert_eq!(st.step_keyboard_button(false, false, at(t0, 1800)), (false, false));
    }
}