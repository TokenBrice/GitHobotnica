use gpui::{
    Animation, AnimationExt, AnyElement, App, Bounds, Element, ElementId, GlobalElementId,
    InspectorElementId, IntoElement, LayoutId, Pixels, Styled, Transformation, Window,
};

pub const STASH_ICON_PATH: &str = "icons/stash.svg";
pub const GIT_MERGE_ICON_PATH: &str = "icons/git_merge.svg";
/// Graph-node variant of [`STASH_ICON_PATH`]: same artwork with a heavier stroke
/// so it stays legible inside a 16px node. The retained-mode icon keeps
/// its own weight for the sidebar and action bar.
pub const GIT_STASH_NODE_ICON_PATH: &str = "icons/git_stash.svg";
/// Marks the "Uncommitted changes" nodes. Lucide `code` — two chevrons, which
/// stay legible inside a 16px node.
/// Node-only, hence the heavier stroke than the retained-mode icons.
pub const UNCOMMITTED_NODE_ICON_PATH: &str = "icons/code.svg";

pub fn svg_icon(path: impl Into<gpui::SharedString>, color: gpui::Rgba, size: Pixels) -> gpui::Svg {
    gpui::svg()
        .path(path)
        .w(size)
        .h(size)
        .text_color(color)
        .flex_shrink_0()
}

/// Spinner frame rate cap (120 Hz for high-refresh displays; continuous
/// animations pause automatically in reduced motion or inactive windows).
const SPINNER_MAX_FPS: f32 = 120.0;

struct SvgSpinner {
    id: Option<ElementId>,
    color: gpui::Rgba,
    size: Pixels,
}

impl Element for SvgSpinner {
    type RequestLayoutState = AnyElement;
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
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
        let spinner = svg_icon("icons/spinner.svg", self.color, self.size);
        let mut child = if crate::ui_runtime::current().uses_spinner_animation()
            && crate::motion::is_enabled(cx)
            && window.is_window_active()
            && let Some(id) = self.id.take()
        {
            spinner
                .with_animation(
                    id,
                    Animation::new(std::time::Duration::from_millis(850))
                        .repeat()
                        .with_max_fps(SPINNER_MAX_FPS),
                    |svg, delta| {
                        svg.with_transformation(Transformation::rotate(gpui::radians(
                            delta * std::f32::consts::TAU,
                        )))
                    },
                )
                .into_any_element()
        } else {
            spinner.into_any_element()
        };
        let layout_id = child.request_layout(window, cx);
        (layout_id, child)
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        child.paint(window, cx);
    }
}

impl IntoElement for SvgSpinner {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

pub fn svg_spinner(id: impl Into<ElementId>, color: gpui::Rgba, size: Pixels) -> impl IntoElement {
    SvgSpinner {
        id: Some(id.into()),
        color,
        size,
    }
}

/// Window-aware spinner alias; [`svg_spinner`] already pauses animation when
/// motion is disabled or the window is inactive.
pub fn svg_spinner_in_window(
    id: impl Into<ElementId>,
    color: gpui::Rgba,
    size: Pixels,
    _window: &gpui::Window,
    _cx: &gpui::App,
) -> impl IntoElement {
    svg_spinner(id, color, size)
}

#[cfg(test)]
mod tests {
    use super::svg_spinner;
    use crate::test_support::source_guards::{icon_size_args, unscaled_icon_sizes};
    use crate::ui_runtime::{UiRuntime, with_override};
    use gpui::{Context, IntoElement, Render, Window, px, rgba};
    use std::time::Duration;

    struct SpinnerView {
        renders: usize,
    }

    impl Render for SpinnerView {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.renders += 1;
            svg_spinner("spinner", rgba(0xffffffff), px(16.0))
        }
    }

    fn spinner_renders_during_one_second(cx: &mut gpui::TestAppContext, activate: bool) -> usize {
        let (view, cx) = cx.add_window_view(|_window, _cx| SpinnerView { renders: 0 });
        if activate {
            cx.update(|window, _| window.activate());
            cx.run_until_parked();
            assert!(cx.update(|window, _| window.is_window_active()));
        } else {
            assert!(!cx.update(|window, _| window.is_window_active()));
        }
        crate::test_support::redraw(cx);
        let before = cx.update(|_window, app| view.read(app).renders);
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.update(|_window, app| view.read(app).renders) - before
    }

    #[gpui::test]
    fn deterministic_spinner_does_not_redraw_as_the_clock_advances(cx: &mut gpui::TestAppContext) {
        assert_eq!(spinner_renders_during_one_second(cx, true), 0);
    }

    #[gpui::test]
    fn live_spinner_redraws_as_the_clock_advances(cx: &mut gpui::TestAppContext) {
        let renders = with_override(UiRuntime::live(), || {
            cx.update(|cx| crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx));
            spinner_renders_during_one_second(cx, true)
        });
        assert!(
            renders >= 10,
            "a live spinner animates in an active window; got {renders} renders"
        );
    }

    #[gpui::test]
    fn live_spinner_is_static_when_window_is_inactive(cx: &mut gpui::TestAppContext) {
        let renders = with_override(UiRuntime::live(), || {
            cx.update(|cx| crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx));
            spinner_renders_during_one_second(cx, false)
        });
        assert_eq!(
            renders, 0,
            "an inactive window must render svg_spinner statically without redraws"
        );
    }

    #[gpui::test]
    fn live_spinner_is_static_under_reduced_motion(cx: &mut gpui::TestAppContext) {
        let renders = with_override(UiRuntime::live(), || {
            cx.update(|cx| crate::motion::set_motion_mode(crate::motion::MotionMode::Reduced, cx));
            spinner_renders_during_one_second(cx, true)
        });
        assert_eq!(
            renders, 0,
            "reduced motion must render svg_spinner statically even in an active window"
        );
    }

    #[gpui::test]
    fn window_aware_spinner_pauses_when_window_is_inactive(cx: &mut gpui::TestAppContext) {
        struct WindowSpinnerView {
            renders: usize,
        }
        impl Render for WindowSpinnerView {
            fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                self.renders += 1;
                super::svg_spinner_in_window("w_spinner", rgba(0xffffffff), px(16.0), window, cx)
            }
        }
        let renders = with_override(UiRuntime::live(), || {
            cx.update(|cx| crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx));
            let (view, cx) = cx.add_window_view(|_, _| WindowSpinnerView { renders: 0 });
            assert!(!cx.update(|window, _| window.is_window_active()));
            crate::test_support::redraw(cx);
            let before = cx.update(|_, app| view.read(app).renders);
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            cx.update(|_, app| view.read(app).renders) - before
        });
        assert_eq!(renders, 0);
    }

    #[test]
    fn icon_size_args_finds_the_last_argument() {
        let source = "svg_icon(p, c, px(12.0))\nsvg_spinner(id, c,\n    scaled_px(f(1, 2)),\n)";
        let sizes: Vec<_> = icon_size_args(source)
            .into_iter()
            .map(|(_, arg)| arg)
            .collect();
        assert_eq!(sizes, ["px(12.0)", "scaled_px(f(1, 2))"]);
    }

    /// A raw `px()` icon keeps its 100% size while the UI around it zooms.
    #[test]
    fn icon_sizes_follow_the_ui_scale() {
        let src_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let unscaled = unscaled_icon_sizes(&src_dir, &[]);
        assert!(
            unscaled.is_empty(),
            "icon sizes must go through the UI scale (`scaled_px`, `ui_scale.px`): {unscaled:#?}"
        );
    }

    /// Graph-node icons intentionally keep a heavier `stroke-width="2.75"` so
    /// they stay legible inside 16px commit-graph circles.
    const GRAPH_NODE_HEAVY_STROKE_ICONS: &[&str] = &["code.svg", "git_merge.svg", "git_stash.svg"];

    /// Fill-based brand glyphs do not use stroke geometry.
    const FILLED_BRAND_ICONS: &[&str] = &["discord.svg"];

    #[test]
    fn bundled_ui_icons_use_canonical_24px_viewbox_and_2px_stroke() {
        let icons_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons");
        let mut entries: Vec<_> = std::fs::read_dir(&icons_dir)
            .expect("assets/icons directory should exist")
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("svg"))
            .collect();
        entries.sort();
        assert!(!entries.is_empty(), "expected bundled SVG icons");

        let mut violations = Vec::new();
        for path in entries {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            let content = std::fs::read_to_string(&path).expect("read SVG icon");

            if !content.contains(r#"viewBox="0 0 24 24""#) {
                violations.push(format!("{name}: missing canonical viewBox=\"0 0 24 24\""));
                continue;
            }
            if FILLED_BRAND_ICONS.contains(&name.as_str()) {
                if !content.contains(r#"fill="currentColor""#) {
                    violations.push(format!(
                        "{name}: filled brand icon missing fill=\"currentColor\""
                    ));
                }
                continue;
            }
            let stroke_widths: Vec<&str> = content
                .match_indices(r#"stroke-width=""#)
                .filter_map(|(idx, prefix)| {
                    let rest = &content[idx + prefix.len()..];
                    rest.find('"').map(|end| &rest[..end])
                })
                .collect();

            if GRAPH_NODE_HEAVY_STROKE_ICONS.contains(&name.as_str()) {
                if stroke_widths.is_empty() || stroke_widths.iter().any(|&w| w != "2.75") {
                    violations.push(format!(
                        "{name}: exempt graph-node icon expected only stroke-width=\"2.75\", found {stroke_widths:?}"
                    ));
                }
                continue;
            }

            if !content.contains(r#"stroke="currentColor""#) {
                violations.push(format!("{name}: missing stroke=\"currentColor\""));
            }
            if stroke_widths.is_empty() {
                violations.push(format!("{name}: missing canonical stroke-width=\"2\""));
            } else if let Some(bad) = stroke_widths.iter().find(|&&w| w != "2") {
                violations.push(format!(
                    "{name}: every stroke-width must equal \"2\", found \"{bad}\""
                ));
            }
            if !content.contains(r#"stroke-linecap="round""#) {
                violations.push(format!("{name}: missing stroke-linecap=\"round\""));
            }
            if !content.contains(r#"stroke-linejoin="round""#) {
                violations.push(format!("{name}: missing stroke-linejoin=\"round\""));
            }
        }

        assert!(
            violations.is_empty(),
            "non-canonical UI icons detected:\n{}",
            violations.join("\n")
        );
    }
}
