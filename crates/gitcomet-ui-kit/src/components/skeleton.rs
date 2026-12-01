use crate::theme::{AppTheme, with_alpha};
use gpui::prelude::*;
use gpui::{Animation, AnimationExt, AnyElement, App, Div, ElementId, Window, div, px};
use std::time::Duration;

const SHIMMER_DURATION: Duration = Duration::from_millis(1400);
const SHIMMER_MAX_FPS: f32 = 60.0;

fn skeleton_base_alpha(theme: AppTheme) -> f32 {
    if theme.is_dark { 0.06 } else { 0.07 }
}

/// A stand-in for content that has not arrived yet.
///
/// Renders a borderless soft tonal fill with squircle smoothing. Deliberately
/// static; use [`skeleton_shimmer`] for bounded detail loading surfaces when
/// animated shimmer is desired.
pub fn skeleton(theme: AppTheme) -> Div {
    div()
        .rounded(px(theme.radii.row))
        .rounded_smoothing_ios()
        .bg(with_alpha(
            theme.colors.foreground.primary,
            skeleton_base_alpha(theme),
        ))
}

/// Synced shimmer placeholder that sweeps a soft angled gradient in lockstep
/// across sibling skeletons (`repeat_synced`, 60fps max).
///
/// Automatically falls back to the static [`skeleton`] fill when motion is
/// disabled or the window is inactive so background windows burn zero CPU.
pub fn skeleton_shimmer(
    id: impl Into<ElementId>,
    theme: AppTheme,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let base = skeleton(theme).size_full();
    if !crate::motion::is_enabled(cx) || !window.is_window_active() {
        return base.into_any_element();
    }

    let base_alpha = skeleton_base_alpha(theme);
    let peak_boost = if theme.is_dark { 0.07 } else { 0.06 };
    let base_fill = with_alpha(theme.colors.foreground.primary, base_alpha);

    base.with_animation(
        id,
        Animation::new(SHIMMER_DURATION)
            .repeat_synced()
            .with_max_fps(SHIMMER_MAX_FPS),
        move |el, delta| {
            // Smooth sine envelope avoids any abrupt snap at the repeat boundary.
            let wave = (delta * std::f32::consts::PI).sin();
            let peak_fill = with_alpha(
                theme.colors.foreground.primary,
                base_alpha + peak_boost * wave,
            );
            let start = (delta * 0.65).clamp(0.0, 0.65);
            let end = (start + 0.35).clamp(0.0, 1.0);
            el.bg(gpui::linear_gradient(
                105.0,
                gpui::linear_color_stop(base_fill, start),
                gpui::linear_color_stop(peak_fill, end),
            ))
        },
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_runtime::{UiRuntime, with_override};
    use gpui::{Context, Render, TestAppContext};

    struct ShimmerView {
        theme: AppTheme,
        renders: usize,
    }

    impl Render for ShimmerView {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            div()
                .w(px(160.0))
                .h(px(16.0))
                .debug_selector(|| "shimmer_container".to_string())
                .child(skeleton_shimmer("shimmer_bar", self.theme, window, cx))
        }
    }

    fn assert_shimmer_fills_container(cx: &mut gpui::VisualTestContext) {
        let container = cx
            .debug_bounds("shimmer_container")
            .expect("shimmer container must be drawn");
        assert!(
            container.size.width > px(0.0) && container.size.height > px(0.0),
            "container should have non-zero bounds: {container:?}"
        );
        let quads = crate::test_support::painted_control_quads(cx, "shimmer_container");
        assert!(
            !quads.is_empty(),
            "skeleton_shimmer must paint a non-zero quad filling its {container:?} container"
        );
    }

    fn shimmer_renders_during_one_second(cx: &mut TestAppContext) -> usize {
        let (view, cx) = cx.add_window_view(|_, _| ShimmerView {
            theme: AppTheme::gitcomet_dark(),
            renders: 0,
        });
        crate::test_support::redraw(cx);
        assert_shimmer_fills_container(cx);
        let before = cx.update(|_, app| view.read(app).renders);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|_, app| view.read(app).renders) - before
    }

    #[gpui::test]
    fn skeleton_shimmer_is_static_in_deterministic_and_reduced_motion_modes(
        cx: &mut TestAppContext,
    ) {
        assert_eq!(shimmer_renders_during_one_second(cx), 0);

        let reduced_renders = with_override(UiRuntime::live(), || {
            cx.update(|cx| crate::motion::set_motion_mode(crate::motion::MotionMode::Reduced, cx));
            shimmer_renders_during_one_second(cx)
        });
        assert_eq!(reduced_renders, 0);
    }

    #[gpui::test]
    fn skeleton_shimmer_is_static_when_window_is_inactive(cx: &mut TestAppContext) {
        let renders = with_override(UiRuntime::live(), || {
            cx.update(|cx| crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx));
            let (view, cx) = cx.add_window_view(|_, _| ShimmerView {
                theme: AppTheme::gitcomet_dark(),
                renders: 0,
            });
            // Headless test windows start inactive unless activated; verify zero
            // background shimmer renders while inactive.
            let is_active = cx.update(|window, _| window.is_window_active());
            assert!(!is_active, "test window should start inactive");
            crate::test_support::redraw(cx);
            assert_shimmer_fills_container(cx);
            let before = cx.update(|_, app| view.read(app).renders);
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            cx.update(|_, app| view.read(app).renders) - before
        });
        assert_eq!(renders, 0);
    }

    #[gpui::test]
    fn active_live_skeleton_shimmer_fills_its_container_bounds(cx: &mut TestAppContext) {
        with_override(UiRuntime::live(), || {
            cx.update(|cx| crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx));
            let (_view, cx) = cx.add_window_view(|_, _| ShimmerView {
                theme: AppTheme::gitcomet_dark(),
                renders: 0,
            });
            cx.update(|window, _| window.activate());
            cx.run_until_parked();
            assert!(cx.update(|window, _| window.is_window_active()));
            crate::test_support::redraw(cx);
            assert_shimmer_fills_container(cx);
        });
    }
}
