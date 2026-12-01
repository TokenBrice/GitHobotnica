use crate::theme::{AppTheme, with_alpha};
use crate::ui_scale::UiScale;
use gpui::prelude::*;
use gpui::{
    App, Bounds, DispatchPhase, Div, ElementId, MouseButton, MouseDownEvent, MouseExitEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, SharedString, Window, canvas, div, point, px, size,
};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResizeGripAxis {
    /// A vertical divider strip (dragged left/right).
    Vertical,
    /// A horizontal divider strip (dragged up/down).
    Horizontal,
}

/// Length of the tinted middle segment along the divider.
const GRIP_LEN_PX: f32 = 44.0;
/// Starting thickness of the grip during reveal animation.
const GRIP_MIN_THICKNESS_PX: f32 = 2.0;
/// Full thickness of the tinted middle segment across the divider.
const GRIP_THICKNESS_PX: f32 = 4.0;

#[derive(Default)]
struct ResizeGripAnimState {
    initialized: bool,
    pointer_exited: bool,
    progress: f32,
    from: f32,
    target: f32,
    started: Option<Instant>,
}

impl ResizeGripAnimState {
    fn step(&mut self, target: f32, now: Instant, animate: bool) -> (f32, bool) {
        if !self.initialized || !animate {
            self.initialized = true;
            self.progress = target;
            self.from = target;
            self.target = target;
            self.started = None;
            return (target, false);
        }

        if (self.target - target).abs() > 1e-4 {
            self.from = self.progress;
            self.target = target;
            self.started = Some(now);
        }

        if let Some(started) = self.started {
            let duration = crate::motion::MICRO_DURATION.as_secs_f32();
            let t = if duration > 0.0 {
                (now.saturating_duration_since(started).as_secs_f32() / duration).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let eased = crate::motion::ease_out_cubic(t);
            self.progress = self.from + (self.target - self.from) * eased;
            if t >= 1.0 {
                self.progress = self.target;
                self.started = None;
                return (self.progress, false);
            }
            return (self.progress, true);
        }

        (self.progress, false)
    }
}

/// Hovered grip tint: a text-alpha overlay because a surface-level hover tint
/// all but disappears on the elevated chrome band the dividers sit on. Alphas
/// are in scrollbar-thumb territory so a 4px pill still reads against both the
/// canvas and surrounding chrome.
/// The grip's hover and drag colour.
pub fn resize_grip_hover_tint(theme: AppTheme) -> gpui::Rgba {
    with_alpha(
        theme.colors.foreground.primary,
        if theme.is_dark { 0.34 } else { 0.30 },
    )
}

/// Dragged grip tint: the accent color, so an in-flight resize is unmistakable
/// and clearly distinct from mere hover.
fn drag_tint(theme: AppTheme) -> gpui::Rgba {
    theme.colors.accent.foreground
}

fn group_is_hovered(group: &str, window: &Window) -> bool {
    let hit_test = window.mouse_hit_test();
    hit_test.iter_hovered().any(|id| {
        id.is_hovered(window)
            && hit_test
                .entry(id)
                .is_some_and(|entry| entry.tags().iter().any(|tag| tag.as_ref() == group))
    })
}

fn show_grip(group: &str, dragging: bool, pointer_exited: bool, window: &Window, cx: &App) -> bool {
    dragging
        || (!pointer_exited
            && !crate::press_gesture::pointer_is_down(window, cx)
            && !cx.has_active_drag()
            && group_is_hovered(group, window))
}

/// Hover/drag visual for a resize divider: the whole strip stays interactive
/// (cursor, drag, mouse handlers live on the strip), but only this centered
/// segment tints on hover. The strip itself must carry `.group(group)` and no
/// hover/active background of its own. Feedback is resolved during paint so a
/// scrollbar or text-selection drag suppresses even cached grips. Insert as a
/// full-size child of the strip; `idle_line` draws the divider's always-on
/// hairline when the divider separates two visible regions.
pub fn resize_grip(
    theme: AppTheme,
    scale: impl Into<UiScale>,
    group: impl Into<SharedString>,
    axis: ResizeGripAxis,
    dragging: bool,
    idle_line: Option<gpui::Rgba>,
) -> Div {
    let scale = scale.into();
    let group: SharedString = group.into();
    let layer = || {
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
    };

    let hairline = idle_line.map(|color| {
        let line = match axis {
            ResizeGripAxis::Vertical => div().w(px(1.0)).h_full(),
            ResizeGripAxis::Horizontal => div().h(px(1.0)).w_full(),
        };
        layer().child(line.bg(color))
    });

    let anim_key = ElementId::from((
        ElementId::Name(group.clone()),
        match axis {
            ResizeGripAxis::Vertical => "resize_grip_v",
            ResizeGripAxis::Horizontal => "resize_grip_h",
        },
    ));
    let grip = canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let anim = window.use_keyed_state(anim_key.clone(), cx, |_window, _cx| {
                ResizeGripAnimState::default()
            });
            let pointer_exited = anim.read(cx).pointer_exited;
            let shown = show_grip(group.as_ref(), dragging, pointer_exited, window, cx);
            let target = if shown { 1.0 } else { 0.0 };
            let now = cx.background_executor().now();
            let animate = crate::motion::is_enabled(cx);
            let (progress, needs_frame) =
                anim.update(cx, |state, _cx| state.step(target, now, animate));
            if needs_frame {
                window.request_animation_frame();
            }

            if progress > 0.005 {
                let thickness =
                    GRIP_MIN_THICKNESS_PX + (GRIP_THICKNESS_PX - GRIP_MIN_THICKNESS_PX) * progress;
                let extent = match axis {
                    ResizeGripAxis::Vertical => size(
                        scale.px(thickness),
                        scale.px(GRIP_LEN_PX).min(bounds.size.height * 0.8),
                    ),
                    ResizeGripAxis::Horizontal => size(
                        scale.px(GRIP_LEN_PX).min(bounds.size.width * 0.8),
                        scale.px(thickness),
                    ),
                };
                let segment = Bounds::new(
                    point(
                        bounds.center().x - extent.width / 2.0,
                        bounds.center().y - extent.height / 2.0,
                    ),
                    extent,
                );
                // Canvas quads bypass the radius clamping of styled divs. The
                // theme's pill radius can otherwise make this narrow grip invisible.
                let radii =
                    gpui::Corners::all(px(theme.radii.pill)).clamp_radii_for_quad_size(extent);
                let mut tint = if dragging {
                    drag_tint(theme)
                } else {
                    resize_grip_hover_tint(theme)
                };
                tint.alpha *= progress;
                window.paint_quad(PaintQuad::new(segment).background(tint).corner_radii(radii));
            }
            // Dirty only this grip's owning view. A window refresh also throws
            // away unrelated cached history and diff views on every click.
            let view = window.current_view();
            window.on_mouse_event(move |event: &MouseDownEvent, phase, _, cx| {
                if phase == DispatchPhase::Capture
                    && event.button == MouseButton::Left
                    && shown
                    && !dragging
                {
                    cx.notify(view);
                }
            });
            let release_group = group.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    let released = dragging
                        || (!cx.has_active_drag() && group_is_hovered(&release_group, window));
                    if released != shown {
                        cx.notify(view);
                    }
                }
            });
            let group = group.clone();
            let move_anim = anim.clone();
            window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                if move_anim.read(cx).pointer_exited {
                    move_anim.update(cx, |state, _| state.pointer_exited = false);
                }
                if show_grip(group.as_ref(), dragging, false, window, cx) != shown {
                    cx.notify(view);
                }
            });
            let exit_anim = anim.clone();
            window.on_mouse_event(move |_: &MouseExitEvent, phase, _, cx| {
                if phase != DispatchPhase::Capture {
                    return;
                }
                if !exit_anim.read(cx).pointer_exited {
                    exit_anim.update(cx, |state, _| state.pointer_exited = true);
                }
                if shown && !dragging {
                    cx.notify(view);
                }
            });
        },
    )
    .absolute()
    .inset_0();

    div().relative().size_full().children(hairline).child(grip)
}
