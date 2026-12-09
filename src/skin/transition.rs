//! Transition effects: easing curves and the per-frame placement of content that is appearing
//! or leaving (screens of a theme, in-panel modals, floating windows).
//!
//! Everything here is plain arithmetic so the same effect can drive the 2D renderer and the
//! overlay placement in VR.

/// Where and how the transitioning content is drawn for one frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransitionFrame {
    pub opacity: f32,
    /// Offset in canvas pixels.
    pub dx: f32,
    pub dy: f32,
    /// Scale around the centre of the content box.
    pub sx: f32,
    pub sy: f32,
    /// Visible part of the content box as fractions `[left, top, right, bottom]`.
    pub clip: Option<[f32; 4]>,
}

impl TransitionFrame {
    pub const REST: Self = Self {
        opacity: 1.0,
        dx: 0.0,
        dy: 0.0,
        sx: 1.0,
        sy: 1.0,
        clip: None,
    };

    /// Scaling and clipping exist only in the GPU renderer.
    pub fn needs_gpu(&self) -> bool {
        self.clip.is_some() || (self.sx - 1.0).abs() > 0.0005 || (self.sy - 1.0).abs() > 0.0005
    }
}

/// Every effect name a theme can use for `animation.state_transition`.
pub const EFFECTS: &[&str] = &[
    "none",
    "fade",
    "slide",
    "slide_left",
    "slide_right",
    "slide_up",
    "slide_down",
    "zoom_in",
    "zoom_out",
    "pop",
    "drop",
    "flip_x",
    "flip_y",
    "wipe_left",
    "wipe_right",
    "wipe_up",
    "wipe_down",
    "curtain",
    "reveal",
    "flicker",
    "cascade",
];

/// Easing curve by name. Unknown names fall back to `"out"`.
///
/// `"out"` (default), `"linear"`, `"in"`, `"in_out"`, `"back"` (overshoots, then settles),
/// `"bounce"` (lands and bounces), `"elastic"` (springs around the end).
pub fn ease(name: &str, t: f32) -> f32 {
    let x = t.clamp(0.0, 1.0);
    match name {
        "linear" => x,
        "in" => x * x * x,
        "in_out" => {
            if x < 0.5 {
                4.0 * x * x * x
            } else {
                1.0 - (-2.0 * x + 2.0).powi(3) / 2.0
            }
        }
        "back" => {
            let c1 = 1.70158;
            let c3 = c1 + 1.0;
            1.0 + c3 * (x - 1.0).powi(3) + c1 * (x - 1.0).powi(2)
        }
        "bounce" => {
            let n1 = 7.5625;
            let d1 = 2.75;
            if x < 1.0 / d1 {
                n1 * x * x
            } else if x < 2.0 / d1 {
                let x = x - 1.5 / d1;
                n1 * x * x + 0.75
            } else if x < 2.5 / d1 {
                let x = x - 2.25 / d1;
                n1 * x * x + 0.9375
            } else {
                let x = x - 2.625 / d1;
                n1 * x * x + 0.984375
            }
        }
        "elastic" => {
            if x <= 0.0 {
                0.0
            } else if x >= 1.0 {
                1.0
            } else {
                let c4 = std::f32::consts::TAU / 3.0;
                2.0f32.powf(-10.0 * x) * ((x * 10.0 - 0.75) * c4).sin() + 1.0
            }
        }
        _ => 1.0 - (1.0 - x).powi(3),
    }
}

/// The curve an effect uses when the theme does not name one.
fn natural_easing(effect: &str) -> &'static str {
    match effect {
        "pop" => "back",
        "drop" => "bounce",
        _ => "out",
    }
}

/// Placement of content that is *appearing* with `effect` at progress `t` (0 = start, 1 = settled).
///
/// `forward` picks the side `"slide"` comes from (the next screen enters from the right, the
/// previous one from the left). `distance` is the slide travel in pixels.
pub fn enter_frame(
    effect: &str,
    easing: Option<&str>,
    t: f32,
    forward: bool,
    distance: f32,
) -> TransitionFrame {
    let t = t.clamp(0.0, 1.0);
    if t >= 1.0 || effect == "none" || effect == "cascade" {
        return TransitionFrame::REST;
    }
    let e = ease(easing.unwrap_or_else(|| natural_easing(effect)), t);
    // Motion effects fade in over their first half so the content does not pop in displaced.
    let quick = ease("out", t * 2.0);
    // Opacity and clipping cannot overshoot, whatever the curve does.
    let c = e.clamp(0.0, 1.0);
    let rest = TransitionFrame::REST;
    match effect {
        "slide" | "slide_fade" => TransitionFrame {
            opacity: quick,
            dx: if forward { distance } else { -distance } * (1.0 - e),
            ..rest
        },
        "slide_left" => TransitionFrame {
            opacity: quick,
            dx: distance * (1.0 - e),
            ..rest
        },
        "slide_right" => TransitionFrame {
            opacity: quick,
            dx: -distance * (1.0 - e),
            ..rest
        },
        "slide_up" => TransitionFrame {
            opacity: quick,
            dy: distance * (1.0 - e),
            ..rest
        },
        "slide_down" | "drop" => TransitionFrame {
            opacity: quick,
            dy: -distance * (1.0 - e),
            ..rest
        },
        "zoom_in" => TransitionFrame {
            opacity: quick,
            sx: 0.88 + 0.12 * e,
            sy: 0.88 + 0.12 * e,
            ..rest
        },
        "zoom_out" => TransitionFrame {
            opacity: quick,
            sx: 1.12 - 0.12 * e,
            sy: 1.12 - 0.12 * e,
            ..rest
        },
        "pop" => TransitionFrame {
            opacity: quick,
            sx: 0.78 + 0.22 * e,
            sy: 0.78 + 0.22 * e,
            ..rest
        },
        "flip_x" => TransitionFrame {
            opacity: quick,
            sx: e.max(0.02),
            ..rest
        },
        "flip_y" => TransitionFrame {
            opacity: quick,
            sy: e.max(0.02),
            ..rest
        },
        "wipe_right" => TransitionFrame {
            clip: Some([0.0, 0.0, c, 1.0]),
            ..rest
        },
        "wipe_left" => TransitionFrame {
            clip: Some([1.0 - c, 0.0, 1.0, 1.0]),
            ..rest
        },
        "wipe_down" => TransitionFrame {
            clip: Some([0.0, 0.0, 1.0, c]),
            ..rest
        },
        "wipe_up" => TransitionFrame {
            clip: Some([0.0, 1.0 - c, 1.0, 1.0]),
            ..rest
        },
        "curtain" => TransitionFrame {
            clip: Some([0.5 - 0.5 * c, 0.0, 0.5 + 0.5 * c, 1.0]),
            ..rest
        },
        "reveal" => TransitionFrame {
            clip: Some([0.5 - 0.5 * c, 0.5 - 0.5 * c, 0.5 + 0.5 * c, 0.5 + 0.5 * c]),
            ..rest
        },
        "flicker" => {
            // An old tube warming up: a few uneven flashes, then steady.
            const STEPS: [f32; 8] = [0.0, 0.75, 0.1, 0.9, 0.3, 1.0, 0.6, 1.0];
            let i = ((t * STEPS.len() as f32) as usize).min(STEPS.len() - 1);
            TransitionFrame {
                opacity: STEPS[i],
                ..rest
            }
        }
        // "fade" and anything unknown.
        _ => TransitionFrame { opacity: c, ..rest },
    }
}

/// Placement of content that is *leaving* with `effect` at progress `t` (0 = still, 1 = gone).
/// It plays the enter motion backwards and keeps travelling the same way the new content moves.
pub fn exit_frame(
    effect: &str,
    easing: Option<&str>,
    t: f32,
    forward: bool,
    distance: f32,
) -> TransitionFrame {
    // Bouncy curves read as a glitch when played backwards, so leaving content always eases plainly.
    let easing = match easing {
        Some("back") | Some("bounce") | Some("elastic") | None => Some("out"),
        other => other,
    };
    let effect = if effect == "cascade" { "fade" } else { effect };
    let mut f = enter_frame(effect, easing, 1.0 - t.clamp(0.0, 1.0), forward, distance);
    if t >= 1.0 && effect != "none" {
        f.opacity = 0.0;
    }
    f.dx = -f.dx;
    f.dy = -f.dy;
    f
}

/// Progress of item `index` out of `count` when items appear one after another (`"cascade"`).
/// Every item finishes by the time the whole transition does.
pub fn stagger_progress(t: f32, index: usize, count: usize) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if count <= 1 {
        return t;
    }
    // Each item starts a little after the previous one; delays use at most 60% of the time.
    let step = (0.6 / (count - 1) as f32).min(0.14);
    let start = step * index as f32;
    let span = 1.0 - step * (count - 1) as f32;
    ((t - start) / span).clamp(0.0, 1.0)
}

/// Offset and opacity of one cascading item.
pub fn cascade_item(t: f32, index: usize, count: usize, distance: f32) -> (f32, f32) {
    let local = stagger_progress(t, index, count);
    let e = ease("out", local);
    (distance * 0.3 * (1.0 - e), e)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_effect_starts_changed_and_ends_at_rest() {
        for effect in EFFECTS {
            let end = enter_frame(effect, None, 1.0, true, 100.0);
            assert_eq!(end, TransitionFrame::REST, "{effect} must settle at rest");
            if *effect == "none" || *effect == "cascade" {
                continue;
            }
            let start = enter_frame(effect, None, 0.0, true, 100.0);
            assert_ne!(start, TransitionFrame::REST, "{effect} must start away from rest");
        }
    }

    #[test]
    fn frames_stay_drawable_through_the_whole_effect() {
        for effect in EFFECTS {
            for easing in [None, Some("back"), Some("bounce"), Some("elastic")] {
                for i in 0..=40 {
                    let t = i as f32 / 40.0;
                    for f in [
                        enter_frame(effect, easing, t, true, 100.0),
                        exit_frame(effect, easing, t, false, 100.0),
                    ] {
                        assert!((0.0..=1.0).contains(&f.opacity), "{effect} opacity {}", f.opacity);
                        assert!(f.sx > 0.0 && f.sy > 0.0, "{effect} scale must stay positive");
                        assert!(f.dx.is_finite() && f.dy.is_finite());
                    }
                }
            }
        }
    }

    #[test]
    fn easings_run_from_zero_to_one() {
        for name in ["out", "linear", "in", "in_out", "back", "bounce", "elastic", "unknown"] {
            assert!(ease(name, 0.0).abs() < 1e-4, "{name} at 0");
            assert!((ease(name, 1.0) - 1.0).abs() < 1e-4, "{name} at 1");
        }
        // Overshooting curves really overshoot.
        assert!((0..=20).any(|i| ease("back", i as f32 / 20.0) > 1.0));
    }

    #[test]
    fn slide_follows_the_direction_of_travel() {
        let next = enter_frame("slide", None, 0.0, true, 100.0);
        let prev = enter_frame("slide", None, 0.0, false, 100.0);
        assert!(next.dx > 0.0 && prev.dx < 0.0);
        // The old screen leaves towards the side the new one is heading to.
        let leaving = exit_frame("slide", None, 1.0, true, 100.0);
        assert!(leaving.dx < 0.0);
        assert_eq!(leaving.opacity, 0.0);
    }

    #[test]
    fn cascade_items_arrive_in_order_and_all_finish() {
        let n = 6;
        let mid: Vec<f32> = (0..n).map(|i| stagger_progress(0.4, i, n)).collect();
        assert!(mid.windows(2).all(|w| w[0] >= w[1]), "earlier items are further along");
        assert!(mid[0] > mid[n - 1]);
        assert!((0..n).all(|i| stagger_progress(1.0, i, n) == 1.0));
        assert_eq!(stagger_progress(0.5, 0, 1), 0.5);
    }
}
