//! Gaze-to-wrist hysteresis and smooth fade transition logic.

/// Output of a gaze hysteresis evaluation step.
#[derive(Debug, Clone, Copy)]
#[allow(dead_code)]
pub struct GazeState {
    pub visible: bool,
    pub opacity: f32,
    pub angle_deg: f32,
    pub low_power: bool,
}

/// Computes gaze-to-overlay angle with show/hide hysteresis and fade smoothing.
#[derive(Debug, Clone)]
pub struct GazeHysteresis {
    show_angle_deg: f32,
    hide_angle_deg: f32,
    visible: bool,
    opacity: f32,
    fade_speed: f32,
}

impl GazeHysteresis {
    pub fn new(show_angle_deg: f32, hide_angle_deg: f32) -> Self {
        let clamped_hide = hide_angle_deg.max(show_angle_deg);
        Self {
            show_angle_deg,
            hide_angle_deg: clamped_hide,
            visible: false,
            opacity: 0.0,
            fade_speed: 7.0,
        }
    }

    /// Update visibility using HMD forward vector, vector from HMD to overlay, and overlay normal.
    pub fn update_spatial(
        &mut self,
        hmd_forward: [f32; 3],
        hmd_to_overlay: [f32; 3],
        overlay_normal: [f32; 3],
        dt_secs: f32,
    ) -> GazeState {
        let look_at_angle = angle_between_deg(hmd_forward, hmd_to_overlay);
        let neg_to_overlay = [-hmd_to_overlay[0], -hmd_to_overlay[1], -hmd_to_overlay[2]];
        let facing_angle = angle_between_deg(neg_to_overlay, overlay_normal);
        let effective_angle = look_at_angle.max(facing_angle);
        self.apply_angle(effective_angle, dt_secs)
    }

    /// Update visibility and opacity given HMD forward vector and overlay surface normal.
    pub fn update(
        &mut self,
        hmd_forward: [f32; 3],
        overlay_normal: [f32; 3],
        dt_secs: f32,
    ) -> GazeState {
        let neg_fwd = [-hmd_forward[0], -hmd_forward[1], -hmd_forward[2]];
        let angle_deg = angle_between_deg(neg_fwd, overlay_normal);
        self.apply_angle(angle_deg, dt_secs)
    }

    fn apply_angle(&mut self, angle_deg: f32, dt_secs: f32) -> GazeState {
        if !self.visible && angle_deg <= self.show_angle_deg {
            self.visible = true;
        } else if self.visible && angle_deg >= self.hide_angle_deg {
            self.visible = false;
        }

        let target = if self.visible { 1.0 } else { 0.0 };
        let step = (self.fade_speed * dt_secs.max(0.0)).clamp(0.0, 1.0);
        self.opacity += (target - self.opacity) * step;
        if (target - self.opacity).abs() < 0.005 {
            self.opacity = target;
        }

        GazeState {
            visible: self.visible,
            opacity: self.opacity,
            angle_deg,
            low_power: !self.visible && self.opacity <= 0.0,
        }
    }
}

/// Compute angle in degrees between two 3D vectors.
pub fn angle_between_deg(a: [f32; 3], b: [f32; 3]) -> f32 {
    let dot = a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    let mag_a = (a[0] * a[0] + a[1] * a[1] + a[2] * a[2]).sqrt();
    let mag_b = (b[0] * b[0] + b[1] * b[1] + b[2] * b[2]).sqrt();
    if mag_a == 0.0 || mag_b == 0.0 {
        return 180.0;
    }
    let cos_theta = (dot / (mag_a * mag_b)).clamp(-1.0, 1.0);
    cos_theta.acos().to_degrees()
}
