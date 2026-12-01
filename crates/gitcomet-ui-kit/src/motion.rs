//! Centralized 240Hz-ready motion preferences, easing curves, and spring presets.
//!
//! Motion is strictly event-driven and settles to zero idle frames once
//! transitions complete. In deterministic test runtimes or when reduced motion
//! is active, [`is_enabled`] returns `false` so surfaces snap immediately.

use gpui::{App, Motion, SpringConfig};
use std::time::Duration;

/// Hover/press color and border interpolation.
pub const MICRO_DURATION: Duration = Duration::from_millis(90);
/// Focus ring, input border, and control-state interpolation.
pub const CONTROL_DURATION: Duration = Duration::from_millis(140);
/// Side-pane collapse and expand duration.
pub const PANE_DURATION: Duration = Duration::from_millis(140);
/// Modal, popover, and toast entrance duration.
pub const OVERLAY_ENTER_DURATION: Duration = Duration::from_millis(150);
/// Modal, popover, and toast exit duration.
pub const OVERLAY_EXIT_DURATION: Duration = Duration::from_millis(110);

/// User preference governing UI animations and transitions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MotionMode {
    /// Follow the host/platform reduced-motion preference.
    #[default]
    System,
    /// Enable animations regardless of platform reduced-motion flags.
    Full,
    /// Disable non-essential animations and transitions; snap immediately.
    Reduced,
}

impl MotionMode {
    pub const ALL: [Self; 3] = [Self::System, Self::Full, Self::Reduced];

    pub const fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Full => "full",
            Self::Reduced => "reduced",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|mode| key.trim().eq_ignore_ascii_case(mode.key()))
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Full => "Full",
            Self::Reduced => "Reduced",
        }
    }
}

/// Application-wide motion preference global.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AppMotionPreferences {
    pub mode: MotionMode,
    system_reduce_motion: bool,
}

impl gpui::Global for AppMotionPreferences {}

#[derive(Default)]
struct MotionInitialized(bool);

impl gpui::Global for MotionInitialized {}

fn apply_reduce_motion(mode: MotionMode, system_reduce_motion: bool, cx: &mut App) {
    cx.set_reduce_motion(match mode {
        MotionMode::System => system_reduce_motion,
        MotionMode::Full => false,
        MotionMode::Reduced => true,
    });
}

/// Applies the stored motion preference once per app; later calls keep what is live.
pub fn initialize(stored_mode: Option<&str>, cx: &mut App) {
    if cx
        .try_global::<MotionInitialized>()
        .is_some_and(|initialized| initialized.0)
    {
        return;
    }
    let mode = stored_mode
        .and_then(MotionMode::from_key)
        .unwrap_or_default();
    let system_reduce_motion = cx.reduce_motion();
    apply_reduce_motion(mode, system_reduce_motion, cx);
    cx.set_global(AppMotionPreferences {
        mode,
        system_reduce_motion,
    });
    cx.set_global(MotionInitialized(true));
}

/// Current application motion mode.
pub fn motion_mode(cx: &App) -> MotionMode {
    cx.try_global::<AppMotionPreferences>()
        .map(|prefs| prefs.mode)
        .unwrap_or_default()
}

/// Updates the application motion mode and redraws open windows when it changes.
pub fn set_motion_mode(mode: MotionMode, cx: &mut App) {
    let existing = cx.try_global::<AppMotionPreferences>().copied();
    let system_reduce_motion = existing
        .map(|prefs| prefs.system_reduce_motion)
        .unwrap_or_else(|| cx.reduce_motion());
    apply_reduce_motion(mode, system_reduce_motion, cx);
    if existing.is_some_and(|prefs| prefs.mode == mode) {
        return;
    }
    cx.set_global(AppMotionPreferences {
        mode,
        system_reduce_motion,
    });
    cx.set_global(MotionInitialized(true));
    cx.refresh_windows();
}

/// Whether animations should run in `cx`.
///
/// Always `false` in deterministic test runtimes so layout and paint settle in
/// a single frame.
pub fn is_enabled(cx: &App) -> bool {
    crate::ui_runtime::current().uses_pane_animations() && !cx.reduce_motion()
}

/// Whether native style transitions should be attached by style builders that
/// run without `&App` (such as [`crate::interaction::InteractionStyle::apply`]).
///
/// GPUI's `StyleTransitions` checks `cx.reduce_motion()` at prepaint time and
/// snaps immediately whenever reduced motion is active via [`MotionMode`].
pub fn transitions_enabled() -> bool {
    crate::ui_runtime::current().uses_pane_animations()
}

/// Cubic ease-out: $1 - (1 - t)^3$.
pub fn ease_out_cubic(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// Quartic ease-out: $1 - (1 - t)^4$.
pub fn ease_out_quart(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(4)
}

/// Quintic ease-out: $1 - (1 - t)^5$.
pub fn ease_out_quint(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(5)
}

/// Evaluates a unit CSS `cubic-bezier(x1, y1, x2, y2)` curve at progress `t`.
pub fn cubic_bezier(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    if t <= 0.0 {
        return 0.0;
    }
    if t >= 1.0 {
        return 1.0;
    }

    let bezier = |c1: f32, c2: f32, s: f32| {
        let inv = 1.0 - s;
        3.0 * inv * inv * s * c1 + 3.0 * inv * s * s * c2 + s * s * s
    };
    let bezier_prime = |c1: f32, c2: f32, s: f32| {
        let inv = 1.0 - s;
        3.0 * inv * inv * c1 + 6.0 * inv * s * (c2 - c1) + 3.0 * s * s * (1.0 - c2)
    };

    let mut s = t;
    for _ in 0..8 {
        let x = bezier(x1, x2, s) - t;
        if x.abs() < 1e-4 {
            break;
        }
        let dx = bezier_prime(x1, x2, s);
        if dx.abs() < 1e-6 {
            break;
        }
        s = (s - x / dx).clamp(0.0, 1.0);
    }

    bezier(y1, y2, s)
}

/// Fast-out, smooth-settle cubic bezier `(0.16, 1.0, 0.3, 1.0)` for side-pane transitions.
pub fn pane_ease(t: f32) -> f32 {
    cubic_bezier(0.16, 1.0, 0.3, 1.0, t)
}

/// Micro hover/press motion (`90ms`, `ease_out_cubic`).
pub fn micro_motion() -> Motion {
    Motion::new(MICRO_DURATION).with_easing(ease_out_cubic)
}

/// Control state / focus motion (`140ms`, `ease_out_quart`).
pub fn control_motion() -> Motion {
    Motion::new(CONTROL_DURATION).with_easing(ease_out_quart)
}

/// Snappy critically-damped spring for sliding pills, tabs, and toggles.
pub const fn spring_snappy() -> SpringConfig {
    SpringConfig::new(520.0, 36.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_runtime::{self, UiRuntime};

    #[test]
    fn motion_mode_keys_round_trip_and_tolerate_case() {
        for mode in MotionMode::ALL {
            assert_eq!(MotionMode::from_key(mode.key()), Some(mode));
            assert!(!mode.label().is_empty());
        }
        assert_eq!(MotionMode::from_key(" Reduced "), Some(MotionMode::Reduced));
        assert_eq!(MotionMode::from_key("FULL"), Some(MotionMode::Full));
        assert_eq!(MotionMode::from_key("unknown"), None);
        assert_eq!(MotionMode::default(), MotionMode::System);
    }

    #[test]
    fn easing_curves_are_monotonic_clamped_and_fast_out() {
        for curve in [ease_out_cubic, ease_out_quart, ease_out_quint, pane_ease] {
            assert_eq!(curve(-0.5), 0.0);
            assert_eq!(curve(0.0), 0.0);
            assert_eq!(curve(1.0), 1.0);
            assert_eq!(curve(1.5), 1.0);
            assert!(
                curve(0.5) > 0.5,
                "ease-out curves must be past halfway at t=0.5"
            );

            let mut prev = 0.0;
            for step in 1..=100 {
                let t = step as f32 / 100.0;
                let y = curve(t);
                assert!(
                    y >= prev - 1e-4 && y <= 1.0 + 1e-4,
                    "curve not monotonic at t={t}: {y} < {prev}"
                );
                prev = y;
            }
        }
        assert_eq!(spring_snappy(), SpringConfig::new(520.0, 36.0, 1.0));
    }

    #[gpui::test]
    fn motion_is_enabled_respects_runtime_policy_and_mode(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            // Deterministic tests disable motion regardless of mode.
            assert!(!is_enabled(cx));
            assert!(!transitions_enabled());

            ui_runtime::with_override(UiRuntime::live(), || {
                assert_eq!(motion_mode(cx), MotionMode::System);
                assert!(!cx.reduce_motion());
                assert!(is_enabled(cx));
                assert!(transitions_enabled());

                // Simulate OS reduced-motion active before first initialize/override.
                cx.set_reduce_motion(true);
                assert!(!is_enabled(cx), "System mode respects cx.reduce_motion()");

                set_motion_mode(MotionMode::Full, cx);
                assert!(
                    !cx.reduce_motion(),
                    "Full mode sets cx.reduce_motion() == false even when system was true"
                );
                assert!(is_enabled(cx), "Full mode overrides system reduce_motion");
                assert!(transitions_enabled());

                set_motion_mode(MotionMode::Reduced, cx);
                assert!(
                    cx.reduce_motion(),
                    "Reduced mode sets cx.reduce_motion() == true"
                );
                assert!(!is_enabled(cx), "Reduced mode disables motion");
                assert!(transitions_enabled());

                set_motion_mode(MotionMode::System, cx);
                assert!(
                    cx.reduce_motion(),
                    "System mode restores captured system_reduce_motion (true)"
                );
                assert!(!is_enabled(cx));
            });
        });
    }

    #[gpui::test]
    fn initialize_captures_system_reduce_motion_and_syncs_cx(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            // Start with OS reduced motion = false, initialize into Reduced.
            assert!(!cx.reduce_motion());
            initialize(Some("reduced"), cx);
            assert_eq!(motion_mode(cx), MotionMode::Reduced);
            assert!(
                cx.reduce_motion(),
                "initialize(reduced) must sync cx.reduce_motion() == true"
            );

            // Switching to System restores the captured false OS value.
            set_motion_mode(MotionMode::System, cx);
            assert_eq!(motion_mode(cx), MotionMode::System);
            assert!(
                !cx.reduce_motion(),
                "System mode must restore captured system_reduce_motion == false"
            );
        });
    }

    #[gpui::test]
    fn initialize_full_overrides_system_reduce_motion_and_system_restores_it(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.set_reduce_motion(true);
            initialize(Some("full"), cx);
            assert_eq!(motion_mode(cx), MotionMode::Full);
            assert!(
                !cx.reduce_motion(),
                "initialize(full) must set cx.reduce_motion() == false"
            );

            set_motion_mode(MotionMode::System, cx);
            assert_eq!(motion_mode(cx), MotionMode::System);
            assert!(
                cx.reduce_motion(),
                "System mode must restore captured system_reduce_motion == true"
            );
        });
    }
}
