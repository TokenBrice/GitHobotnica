//! Spring-animated active indicator shared by [`SegmentedControl`](super::SegmentedControl)
//! and [`BarTabStrip`](super::BarTabStrip).
//!
//! Tracks the selected child's bounds in track-relative coordinates so scrolling
//! or resizing never causes spurious motion, while selection changes slide
//! smoothly on [`crate::motion::spring_snappy`] and stop requesting animation
//! frames as soon as they settle.

use gpui::{
    AnyElement, App, AvailableSpace, Bounds, Display, Element, ElementId, FlexDirection,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, SpringState, Style, Window,
    point, px, relative, size,
};
use std::time::Instant;

/// Positional settle tolerance in logical pixels.
const SETTLE_EPSILON_PX: f32 = 0.25;
/// Cap single-frame integration steps so a stalled frame does not overshoot.
const MAX_STEP_SECS: f32 = 0.05;

type IndicatorBuilder = Box<dyn FnOnce(Bounds<Pixels>) -> AnyElement>;

struct SlidingIndicatorState {
    selected: Option<usize>,
    x: SpringState,
    width: SpringState,
    animating: bool,
    last_sample: Instant,
}

impl SlidingIndicatorState {
    fn settled(selected: Option<usize>, x: f32, width: f32, now: Instant) -> Self {
        Self {
            selected,
            x: SpringState {
                position: x,
                velocity: 0.0,
            },
            width: SpringState {
                position: width,
                velocity: 0.0,
            },
            animating: false,
            last_sample: now,
        }
    }

    fn update(
        &mut self,
        selected: Option<usize>,
        target_x: f32,
        target_width: f32,
        now: Instant,
        animate: bool,
    ) -> (f32, f32, bool) {
        if !animate {
            *self = Self::settled(selected, target_x, target_width, now);
            return (target_x, target_width, false);
        }

        if self.selected != selected {
            self.selected = selected;
            self.animating = true;
            // Start integrating from this frame rather than absorbing idle time
            // elapsed since the previous settled paint.
            self.last_sample = now;
        }

        if !self.animating {
            self.x = SpringState {
                position: target_x,
                velocity: 0.0,
            };
            self.width = SpringState {
                position: target_width,
                velocity: 0.0,
            };
            self.last_sample = now;
            return (target_x, target_width, false);
        }

        let dt = now
            .saturating_duration_since(self.last_sample)
            .as_secs_f32()
            .clamp(0.0, MAX_STEP_SECS);
        self.last_sample = now;

        let spring = crate::motion::spring_snappy();
        if dt > 0.0 {
            self.x = spring.step(self.x, target_x, dt);
            self.width = spring.step(self.width, target_width, dt);
        }

        if spring.is_settled(self.x, target_x, SETTLE_EPSILON_PX)
            && spring.is_settled(self.width, target_width, SETTLE_EPSILON_PX)
        {
            *self = Self::settled(selected, target_x, target_width, now);
            (target_x, target_width, false)
        } else {
            (self.x.position, self.width.position.max(0.0), true)
        }
    }
}

pub(super) struct SlidingIndicatorRow {
    id: ElementId,
    items: Vec<AnyElement>,
    selected: Option<usize>,
    gap: Pixels,
    paint_behind: bool,
    build_indicator: Option<IndicatorBuilder>,
}

impl SlidingIndicatorRow {
    pub(super) fn new(
        id: impl Into<ElementId>,
        items: Vec<AnyElement>,
        selected: Option<usize>,
        gap: Pixels,
        paint_behind: bool,
        build_indicator: impl FnOnce(Bounds<Pixels>) -> AnyElement + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            items,
            selected,
            gap,
            paint_behind,
            build_indicator: Some(Box::new(build_indicator)),
        }
    }
}

impl Element for SlidingIndicatorRow {
    type RequestLayoutState = Vec<(LayoutId, AnyElement)>;
    type PrepaintState = Option<AnyElement>;

    fn id(&self) -> Option<ElementId> {
        Some(self.id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut laid_out = Vec::with_capacity(self.items.len());
        let mut child_ids = Vec::with_capacity(self.items.len());
        for mut item in std::mem::take(&mut self.items) {
            let layout_id = item.request_layout(window, cx);
            child_ids.push(layout_id);
            laid_out.push((layout_id, item));
        }

        let mut style = Style {
            display: Display::Flex,
            flex_direction: FlexDirection::Row,
            align_items: Some(gpui::AlignItems::Center),
            ..Default::default()
        };
        style.size.height = relative(1.0).into();
        style.min_size.width = px(0.0).into();
        style.gap.width = self.gap.into();

        let layout_id = window.request_layout(style, child_ids, cx);
        (layout_id, laid_out)
    }

    fn prepaint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        items: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let mut selected_bounds = None;
        for (index, (layout_id, item)) in items.iter_mut().enumerate() {
            item.prepaint(window, cx);
            if self.selected == Some(index) {
                selected_bounds = Some(window.layout_bounds(*layout_id));
            }
        }

        let target = selected_bounds?;
        let build_indicator = self.build_indicator.take()?;

        let target_x = f32::from(target.origin.x - bounds.origin.x);
        let target_w = f32::from(target.size.width);
        let now = cx.background_executor().now();
        let animate = crate::motion::is_enabled(cx);

        let (x, width) = if let Some(global_id) = global_id {
            window.with_element_state(global_id, |state: Option<SlidingIndicatorState>, window| {
                let mut state = state.unwrap_or_else(|| {
                    SlidingIndicatorState::settled(self.selected, target_x, target_w, now)
                });
                let (x, width, keep_going) =
                    state.update(self.selected, target_x, target_w, now, animate);
                if keep_going {
                    window.request_animation_frame();
                }
                ((x, width), state)
            })
        } else {
            (target_x, target_w)
        };

        let indicator_bounds = Bounds::new(
            point(bounds.origin.x + px(x), target.origin.y),
            size(px(width), target.size.height),
        );
        let mut indicator = build_indicator(indicator_bounds);
        indicator.prepaint_as_root(
            indicator_bounds.origin,
            size(
                AvailableSpace::Definite(indicator_bounds.size.width),
                AvailableSpace::Definite(indicator_bounds.size.height),
            ),
            window,
            cx,
        );
        Some(indicator)
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        items: &mut Self::RequestLayoutState,
        indicator: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.paint_behind {
            if let Some(indicator) = indicator.as_mut() {
                indicator.paint(window, cx);
            }
            for (_, item) in items.iter_mut() {
                item.paint(window, cx);
            }
        } else {
            for (_, item) in items.iter_mut() {
                item.paint(window, cx);
            }
            if let Some(indicator) = indicator.as_mut() {
                indicator.paint(window, cx);
            }
        }
    }
}

impl IntoElement for SlidingIndicatorRow {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn sliding_indicator_steps_smoothly_and_settles_to_zero_frames() {
        let t0 = Instant::now();
        let mut state = SlidingIndicatorState::settled(Some(0), 0.0, 80.0, t0);

        // No selection change: stays settled with zero frames requested.
        let (x, w, keep_going) =
            state.update(Some(0), 0.0, 80.0, t0 + Duration::from_millis(16), true);
        assert_eq!((x, w, keep_going), (0.0, 80.0, false));

        // Selection change arms animation on the change frame (dt = 0).
        let t1 = t0 + Duration::from_millis(32);
        let (x, w, keep_going) = state.update(Some(1), 120.0, 100.0, t1, true);
        assert_eq!((x, w), (0.0, 80.0));
        assert!(keep_going);

        // Stepping a 16ms frame advances monotonically toward the target.
        let t2 = t1 + Duration::from_millis(16);
        let (x1, w1, keep_going) = state.update(Some(1), 120.0, 100.0, t2, true);
        assert!(keep_going);
        assert!(x1 > 0.0 && x1 < 120.0, "expected mid-flight x, got {x1}");
        assert!(
            w1 > 80.0 && w1 < 100.0,
            "expected mid-flight width, got {w1}"
        );
        assert!(state.x.velocity > 0.0);

        // Continue stepping at 16ms until settled within <= 0.25px + velocity settled.
        let mut t = t2;
        let mut settled = false;
        for _ in 0..120 {
            t += Duration::from_millis(16);
            let (x, w, keep_going) = state.update(Some(1), 120.0, 100.0, t, true);
            if !keep_going {
                assert_eq!((x, w), (120.0, 100.0));
                assert!(!state.animating);
                assert_eq!(state.x.velocity, 0.0);
                assert_eq!(state.width.velocity, 0.0);
                settled = true;
                break;
            }
        }
        assert!(settled, "spring indicator should settle cleanly within 2s");

        // Subsequent updates after settling keep requesting zero frames.
        let (x, w, keep_going) =
            state.update(Some(1), 120.0, 100.0, t + Duration::from_millis(16), true);
        assert_eq!((x, w, keep_going), (120.0, 100.0, false));
    }

    #[test]
    fn sliding_indicator_does_not_settle_while_velocity_is_still_high() {
        let t0 = Instant::now();
        let mut state = SlidingIndicatorState {
            selected: Some(1),
            x: SpringState {
                position: 119.9,
                velocity: 400.0,
            },
            width: SpringState {
                position: 100.0,
                velocity: 0.0,
            },
            animating: true,
            last_sample: t0,
        };
        let (_, _, keep_going) = state.update(Some(1), 120.0, 100.0, t0, true);
        assert!(
            keep_going,
            "position within 0.25px must not settle while velocity is still high"
        );
    }

    #[test]
    fn sliding_indicator_clamps_dt_to_max_step_secs_after_long_pause() {
        let t0 = Instant::now();
        let mut state_50ms = SlidingIndicatorState::settled(Some(0), 0.0, 80.0, t0);
        let mut state_5s = SlidingIndicatorState::settled(Some(0), 0.0, 80.0, t0);

        state_50ms.update(Some(1), 120.0, 100.0, t0, true);
        state_5s.update(Some(1), 120.0, 100.0, t0, true);

        let max_step = Duration::from_secs_f32(MAX_STEP_SECS);
        let res_50ms = state_50ms.update(Some(1), 120.0, 100.0, t0 + max_step, true);
        let res_5s = state_5s.update(Some(1), 120.0, 100.0, t0 + Duration::from_secs(5), true);

        assert_eq!(res_50ms, res_5s);
        assert_eq!(state_50ms.x, state_5s.x);
        assert_eq!(state_50ms.width, state_5s.width);
        assert!(
            res_5s.2,
            "clamped 50ms step should remain in-flight, not snap"
        );
    }

    #[test]
    fn sliding_indicator_retargets_smoothly_mid_flight() {
        let t0 = Instant::now();
        let mut state = SlidingIndicatorState::settled(Some(0), 0.0, 80.0, t0);

        // Start moving from 0 -> 120.
        state.update(Some(1), 120.0, 100.0, t0, true);
        let t1 = t0 + Duration::from_millis(32);
        let (mid_x, mid_w, keep_going) = state.update(Some(1), 120.0, 100.0, t1, true);
        assert!(keep_going);
        assert!(mid_x > 0.0 && mid_x < 120.0);

        // Mid-flight retarget to segment 2 (x = 240, w = 60): preserves position without teleporting.
        let (retarget_x, retarget_w, keep_going) = state.update(Some(2), 240.0, 60.0, t1, true);
        assert!(keep_going);
        assert_eq!((retarget_x, retarget_w), (mid_x, mid_w));

        let mut t = t1;
        let mut settled = false;
        for _ in 0..120 {
            t += Duration::from_millis(16);
            let (x, w, keep_going) = state.update(Some(2), 240.0, 60.0, t, true);
            if !keep_going {
                assert_eq!((x, w), (240.0, 60.0));
                settled = true;
                break;
            }
        }
        assert!(settled, "retargeted indicator should settle at new target");
    }

    #[test]
    fn sliding_indicator_snaps_instantly_under_reduced_motion() {
        let t0 = Instant::now();
        let mut state = SlidingIndicatorState::settled(Some(0), 0.0, 80.0, t0);

        // Even from mid-flight, reduced motion snaps immediately with zero velocity and zero frames.
        state.update(Some(1), 120.0, 100.0, t0, true);
        let t1 = t0 + Duration::from_millis(16);
        let (_, _, keep_going) = state.update(Some(1), 120.0, 100.0, t1, true);
        assert!(keep_going);

        let (x, w, keep_going) =
            state.update(Some(2), 240.0, 64.0, t1 + Duration::from_millis(16), false);
        assert_eq!((x, w, keep_going), (240.0, 64.0, false));
        assert!(!state.animating);
        assert_eq!(
            state.x,
            SpringState {
                position: 240.0,
                velocity: 0.0
            }
        );
        assert_eq!(
            state.width,
            SpringState {
                position: 64.0,
                velocity: 0.0
            }
        );
    }
}
