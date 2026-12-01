use crate::theme::AppTheme;
use gpui::prelude::*;
use gpui::{
    Bounds, CursorStyle, DispatchPhase, ElementId, FocusHandle, Hitbox, HitboxBehavior, ListState,
    MouseButton, MouseDownEvent, MouseExitEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels,
    ScrollHandle, UniformListScrollHandle, canvas, div, point, px, size,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const SCROLLBAR_GUTTER_PX: f32 = 16.0;
const SCROLLBAR_THUMB_THICKNESS_PX: f32 = 5.0;
const SCROLLBAR_THUMB_HOVER_THICKNESS_PX: f32 = 8.0;
const SCROLLBAR_FADE_IN_DURATION: Duration = Duration::from_millis(180);
const SCROLLBAR_IDLE_HIDE_DELAY: Duration = Duration::from_millis(800);
const SCROLLBAR_FADE_OUT_DURATION: Duration = Duration::from_millis(320);
const SCROLLBAR_HOVER_EXPAND_DURATION: Duration = Duration::from_millis(120);
const MARKER_RESTING_OPACITY: f32 = 0.38;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollbarMarkerKind {
    Add,
    Remove,
    Modify,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrollbarAxis {
    Vertical,
    Horizontal,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrollbarMarker {
    /// Start of the marker as a fraction of total content height in `[0, 1]`.
    pub start: f32,
    /// End of the marker as a fraction of total content height in `[0, 1]`.
    pub end: f32,
    pub kind: ScrollbarMarkerKind,
}

/// Trait abstracting the scroll model a scrollbar drives.
///
/// Implementations exist for:
/// - GPUI `ScrollHandle`
/// - GPUI `UniformListScrollHandle`
/// - Alacritty terminal scroll model
pub trait ScrollbarDriver: 'static {
    /// Invalidate a custom viewport after an input gesture changes its driver.
    fn interaction_changed(&self, _cx: &mut gpui::App) {}
    /// Logical lists can describe their extent without converting millions of
    /// rows to an imprecise `Pixels` coordinate. Both fractions are in [0, 1].
    fn logical_metrics(&self, _axis: ScrollbarAxis) -> Option<(f64, f64)> {
        None
    }
    /// Maximum scroll extent in pixels for the given axis.
    fn max_offset(&self, axis: ScrollbarAxis) -> Pixels;

    /// Current scroll position as a signed pixel offset.
    /// Sign convention: negative values represent "reversed" scroll direction
    /// (e.g. newer content at higher offsets).
    fn raw_offset(&self, axis: ScrollbarAxis) -> Pixels;

    /// Set the scroll position for the given axis.
    fn set_axis_offset(&self, axis: ScrollbarAxis, offset: Pixels);

    /// Lifecycle: called when a scrollbar drag starts.
    fn drag_started(&self, _axis: ScrollbarAxis) {}

    /// Lifecycle: called when a scrollbar drag ends.
    fn drag_ended(&self, _axis: ScrollbarAxis) {}
}

// ---------------------------------------------------------------------------
// Scrollbar driver implementations for GPUI scroll handles
// ---------------------------------------------------------------------------

impl ScrollbarDriver for ScrollHandle {
    fn max_offset(&self, axis: ScrollbarAxis) -> Pixels {
        match axis {
            ScrollbarAxis::Vertical => self.max_offset().y.max(px(0.0)),
            ScrollbarAxis::Horizontal => self.max_offset().x.max(px(0.0)),
        }
    }

    fn raw_offset(&self, axis: ScrollbarAxis) -> Pixels {
        match axis {
            ScrollbarAxis::Vertical => self.offset().y,
            ScrollbarAxis::Horizontal => self.offset().x,
        }
    }

    fn set_axis_offset(&self, axis: ScrollbarAxis, offset: Pixels) {
        let current = self.offset();
        match axis {
            ScrollbarAxis::Vertical => self.set_offset(point(current.x, offset)),
            ScrollbarAxis::Horizontal => self.set_offset(point(offset, current.y)),
        }
    }

    fn drag_started(&self, _axis: ScrollbarAxis) {}

    fn drag_ended(&self, _axis: ScrollbarAxis) {}
}

impl ScrollbarDriver for UniformListScrollHandle {
    fn max_offset(&self, axis: ScrollbarAxis) -> Pixels {
        match axis {
            ScrollbarAxis::Vertical => self
                .0
                .borrow()
                .last_item_size
                .map(|size| (size.contents.height - size.item.height).max(px(0.0)))
                .unwrap_or_else(|| self.0.borrow().base_handle.max_offset().y),
            ScrollbarAxis::Horizontal => self
                .0
                .borrow()
                .last_item_size
                .map(|size| (size.contents.width - size.item.width).max(px(0.0)))
                .unwrap_or_else(|| self.0.borrow().base_handle.max_offset().x),
        }
    }

    fn raw_offset(&self, axis: ScrollbarAxis) -> Pixels {
        let base = self.0.borrow().base_handle.clone();
        match axis {
            ScrollbarAxis::Vertical => base.offset().y,
            ScrollbarAxis::Horizontal => base.offset().x,
        }
    }

    fn set_axis_offset(&self, axis: ScrollbarAxis, offset: Pixels) {
        let base = self.0.borrow().base_handle.clone();
        let current = base.offset();
        match axis {
            ScrollbarAxis::Vertical => base.set_offset(point(current.x, offset)),
            ScrollbarAxis::Horizontal => base.set_offset(point(offset, current.y)),
        }
    }

    fn drag_started(&self, _axis: ScrollbarAxis) {}

    fn drag_ended(&self, _axis: ScrollbarAxis) {}
}

impl ScrollbarDriver for ListState {
    fn max_offset(&self, axis: ScrollbarAxis) -> Pixels {
        match axis {
            // `list` virtualizes vertically only.
            ScrollbarAxis::Vertical => self.max_offset_for_scrollbar().y.max(px(0.0)),
            ScrollbarAxis::Horizontal => px(0.0),
        }
    }

    fn raw_offset(&self, axis: ScrollbarAxis) -> Pixels {
        match axis {
            // Negative y = scrolled down, matching the driver's sign convention.
            ScrollbarAxis::Vertical => self.scroll_px_offset_for_scrollbar().y,
            ScrollbarAxis::Horizontal => px(0.0),
        }
    }

    fn set_axis_offset(&self, axis: ScrollbarAxis, offset: Pixels) {
        if axis == ScrollbarAxis::Vertical {
            self.set_offset_from_scrollbar(point(px(0.0), offset));
        }
    }

    fn drag_started(&self, _axis: ScrollbarAxis) {
        self.scrollbar_drag_started();
    }

    fn drag_ended(&self, _axis: ScrollbarAxis) {
        self.scrollbar_drag_ended();
    }
}

// ---------------------------------------------------------------------------
// Scrollbar component
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Scrollbar {
    id: ElementId,
    driver: Arc<dyn ScrollbarDriver>,
    axis: ScrollbarAxis,
    markers: Vec<ScrollbarMarker>,
    always_visible: bool,
    max_thumb_length: Option<Pixels>,
    /// Focused by a press on the bar, which consumes the press before the
    /// scrolled content could take focus itself.
    focus_on_press: Option<FocusHandle>,
    #[cfg(any(test, feature = "test-support"))]
    debug_selector: Option<&'static str>,
}

struct ScrollbarInteractionState {
    drag_offset: Option<Pixels>,
    pointer_exited: bool,
    showing: bool,
    hide_task: Option<gpui::Task<()>>,
    last_scroll: Pixels,
    thumb_visible: bool,
    /// Some GPUI scroll surfaces report positive offsets while others report negative offsets.
    /// Track the observed sign so the thumb moves/drag-scrolls in the correct direction.
    offset_sign: i8,
    opacity_initialized: bool,
    opacity: f32,
    opacity_from: f32,
    opacity_target: f32,
    opacity_started: Option<Instant>,
    opacity_duration: Duration,
    hover_progress: f32,
    hover_from: f32,
    hover_target: f32,
    hover_started: Option<Instant>,
}

impl Default for ScrollbarInteractionState {
    fn default() -> Self {
        Self {
            drag_offset: None,
            pointer_exited: false,
            showing: false,
            hide_task: None,
            last_scroll: px(0.0),
            thumb_visible: false,
            offset_sign: -1,
            opacity_initialized: false,
            opacity: 0.0,
            opacity_from: 0.0,
            opacity_target: 0.0,
            opacity_started: None,
            opacity_duration: SCROLLBAR_FADE_IN_DURATION,
            hover_progress: 0.0,
            hover_from: 0.0,
            hover_target: 0.0,
            hover_started: None,
        }
    }
}

impl ScrollbarInteractionState {
    fn step_visuals(
        &mut self,
        target_opacity: f32,
        target_hover: f32,
        now: Instant,
        animate: bool,
    ) -> (f32, f32, bool) {
        if !self.opacity_initialized {
            self.opacity_initialized = true;
            self.opacity = target_opacity;
            self.opacity_from = target_opacity;
            self.opacity_target = target_opacity;
            self.opacity_started = None;
            self.hover_progress = target_hover;
            self.hover_from = target_hover;
            self.hover_target = target_hover;
            self.hover_started = None;
            return (self.opacity, self.hover_progress, false);
        }

        if !animate {
            self.opacity = target_opacity;
            self.opacity_from = target_opacity;
            self.opacity_target = target_opacity;
            self.opacity_started = None;
            self.hover_progress = target_hover;
            self.hover_from = target_hover;
            self.hover_target = target_hover;
            self.hover_started = None;
            return (self.opacity, self.hover_progress, false);
        }

        let mut needs_frame = false;

        if (self.opacity_target - target_opacity).abs() > 1e-4 {
            self.opacity_from = self.opacity;
            self.opacity_target = target_opacity;
            self.opacity_started = Some(now);
            self.opacity_duration = if target_opacity > self.opacity {
                SCROLLBAR_FADE_IN_DURATION
            } else {
                SCROLLBAR_FADE_OUT_DURATION
            };
        }
        if let Some(started) = self.opacity_started {
            let duration = self.opacity_duration.as_secs_f32();
            let t = if duration > 0.0 {
                (now.saturating_duration_since(started).as_secs_f32() / duration).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let eased = crate::motion::ease_out_cubic(t);
            self.opacity = self.opacity_from + (self.opacity_target - self.opacity_from) * eased;
            if t >= 1.0 {
                self.opacity = self.opacity_target;
                self.opacity_started = None;
            } else {
                needs_frame = true;
            }
        }

        if (self.hover_target - target_hover).abs() > 1e-4 {
            self.hover_from = self.hover_progress;
            self.hover_target = target_hover;
            self.hover_started = Some(now);
        }
        if let Some(started) = self.hover_started {
            let duration = SCROLLBAR_HOVER_EXPAND_DURATION.as_secs_f32();
            let t = if duration > 0.0 {
                (now.saturating_duration_since(started).as_secs_f32() / duration).clamp(0.0, 1.0)
            } else {
                1.0
            };
            let eased = crate::motion::ease_out_cubic(t);
            self.hover_progress = self.hover_from + (self.hover_target - self.hover_from) * eased;
            if t >= 1.0 {
                self.hover_progress = self.hover_target;
                self.hover_started = None;
            } else {
                needs_frame = true;
            }
        }

        (self.opacity, self.hover_progress, needs_frame)
    }
}

#[derive(Clone, Debug)]
struct ScrollbarPrepaintState {
    interaction_bounds: Bounds<Pixels>,
    track_bounds: Bounds<Pixels>,
    thumb_bounds: Bounds<Pixels>,
    thumb_hit_bounds: Bounds<Pixels>,
    cursor_hitbox: Hitbox,
    scroll: Pixels,
}

impl Scrollbar {
    pub fn new(id: impl Into<ElementId>, driver: impl ScrollbarDriver) -> Self {
        Self {
            id: id.into(),
            driver: Arc::new(driver),
            axis: ScrollbarAxis::Vertical,
            markers: Vec::new(),
            always_visible: true,
            max_thumb_length: None,
            focus_on_press: None,
            #[cfg(any(test, feature = "test-support"))]
            debug_selector: None,
        }
    }

    pub fn horizontal(id: impl Into<ElementId>, driver: impl ScrollbarDriver) -> Self {
        Self {
            id: id.into(),
            driver: Arc::new(driver),
            axis: ScrollbarAxis::Horizontal,
            markers: Vec::new(),
            always_visible: true,
            max_thumb_length: None,
            focus_on_press: None,
            #[cfg(any(test, feature = "test-support"))]
            debug_selector: None,
        }
    }

    pub fn markers(mut self, markers: Vec<ScrollbarMarker>) -> Self {
        self.markers = markers;
        self
    }

    pub fn always_visible(mut self) -> Self {
        self.always_visible = true;
        self
    }

    /// Cap a provisional thumb without changing the scroll range it controls.
    pub fn max_thumb_length(mut self, length: Pixels) -> Self {
        self.max_thumb_length = Some(length.max(px(24.0)));
        self
    }

    /// Focus `handle` (the list this bar scrolls) when the bar is pressed, as
    /// a press on the list itself would.
    pub fn focus_on_press(mut self, handle: FocusHandle) -> Self {
        self.focus_on_press = Some(handle);
        self
    }

    /// Show the thumb only while scrolling or hovering the track, fading it
    /// out afterwards.
    pub fn auto_hide(mut self) -> Self {
        self.always_visible = false;
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn debug_selector(mut self, selector: &'static str) -> Self {
        self.debug_selector = Some(selector);
        self
    }

    pub fn render(self, theme: AppTheme) -> impl IntoElement {
        let driver = self.driver.clone();
        let axis = self.axis;
        let markers = self.markers;
        let id = self.id.clone();
        let always_visible = self.always_visible;
        let max_thumb_length = self.max_thumb_length;
        let focus_on_press = self.focus_on_press;

        let prepaint_driver = driver.clone();
        let paint = canvas(
            move |bounds, window, _cx| {
                let margin = px(4.0);
                let (viewport_size, max_offset, raw_offset) = match axis {
                    ScrollbarAxis::Vertical => (
                        bounds.size.height,
                        prepaint_driver.max_offset(axis),
                        prepaint_driver.raw_offset(axis),
                    ),
                    ScrollbarAxis::Horizontal => (
                        bounds.size.width,
                        prepaint_driver.max_offset(axis),
                        prepaint_driver.raw_offset(axis),
                    ),
                };
                let scroll = if raw_offset < px(0.0) {
                    (-raw_offset).max(px(0.0)).min(max_offset)
                } else {
                    raw_offset.max(px(0.0)).min(max_offset)
                };
                if max_offset <= px(0.0) {
                    return None;
                }

                let mut metrics =
                    if let Some((position, visible)) = prepaint_driver.logical_metrics(axis) {
                        let track = (viewport_size - margin * 2.0).max(px(0.0));
                        let length = (track * visible.clamp(0.0, 1.0) as f32)
                            .max(px(24.0))
                            .min(track);
                        ThumbMetrics {
                            length,
                            thickness: px(SCROLLBAR_THUMB_THICKNESS_PX),
                            offset: margin + (track - length) * position.clamp(0.0, 1.0) as f32,
                        }
                    } else {
                        thumb_metrics(viewport_size, max_offset, scroll)?
                    };

                if let Some(limit) = max_thumb_length {
                    metrics = capped_thumb_metrics(metrics, viewport_size, margin, limit);
                }

                let (track_bounds, thumb_bounds) = match axis {
                    ScrollbarAxis::Vertical => {
                        let track_h = (viewport_size - margin * 2.0).max(px(0.0));
                        let track_bounds = Bounds::new(
                            point(bounds.left(), bounds.top() + margin),
                            size(bounds.size.width, track_h),
                        );

                        let thumb_x = bounds.right() - margin - metrics.thickness;
                        let thumb_bounds = Bounds::new(
                            point(thumb_x, bounds.top() + metrics.offset),
                            size(metrics.thickness, metrics.length),
                        );
                        (track_bounds, thumb_bounds)
                    }
                    ScrollbarAxis::Horizontal => {
                        let track_w = (viewport_size - margin * 2.0).max(px(0.0));
                        let track_bounds = Bounds::new(
                            point(bounds.left() + margin, bounds.top()),
                            size(track_w, bounds.size.height),
                        );

                        let thumb_y = bounds.bottom() - margin - metrics.thickness;
                        let thumb_bounds = Bounds::new(
                            point(bounds.left() + metrics.offset, thumb_y),
                            size(metrics.length, metrics.thickness),
                        );
                        (track_bounds, thumb_bounds)
                    }
                };

                let interaction_bounds = bounds;
                let thumb_hit_bounds = expanded_thumb_hit_bounds(bounds, thumb_bounds, axis);
                let cursor_hitbox = window
                    .insert_hitbox(interaction_bounds, HitboxBehavior::BlockMouseExceptScroll);

                Some(ScrollbarPrepaintState {
                    interaction_bounds,
                    track_bounds,
                    thumb_bounds,
                    thumb_hit_bounds,
                    cursor_hitbox,
                    scroll,
                })
            },
            move |bounds, prepaint, window, cx| {
                let interaction = window.use_keyed_state(
                    (id.clone(), "scrollbar_interaction"),
                    cx,
                    |_window, _cx| ScrollbarInteractionState::default(),
                );
                let view = window.current_view(); // gestures dirty this view only
                let thumb_visible = prepaint.is_some();
                if interaction.read(cx).thumb_visible != thumb_visible {
                    interaction.update(cx, |interaction, cx| {
                        interaction.thumb_visible = thumb_visible;
                        cx.notify();
                    });
                }

                let Some(prepaint) = prepaint else {
                    return;
                };
                let capture_phase = if interaction.read(cx).drag_offset.is_some() {
                    DispatchPhase::Capture
                } else {
                    DispatchPhase::Bubble
                };

                let margin = px(4.0);
                if axis == ScrollbarAxis::Vertical {
                    let track_h = prepaint.track_bounds.size.height.max(px(0.0));

                    let thumb_x = prepaint.thumb_bounds.origin.x;
                    let marker_w = px(4.0);
                    let marker_x = (thumb_x - margin - marker_w).max(bounds.left());

                    for marker in &markers {
                        let start = marker.start.clamp(0.0, 1.0);
                        let end = marker.end.clamp(0.0, 1.0);
                        if end <= start {
                            continue;
                        }

                        let y0 = prepaint.track_bounds.top() + track_h * start;
                        let y1 = prepaint.track_bounds.top() + track_h * end;
                        let min_h = px(2.0);
                        let h = (y1 - y0).max(min_h);

                        let (left, right) = marker_colors(theme, marker.kind);
                        if let Some(left) = left {
                            window.paint_quad(
                                PaintQuad::new(gpui::Bounds::new(
                                    point(marker_x, y0),
                                    size(marker_w / 2.0, h),
                                ))
                                .background(left),
                            );
                        }
                        if let Some(right) = right {
                            window.paint_quad(
                                PaintQuad::new(gpui::Bounds::new(
                                    point(marker_x + marker_w / 2.0, y0),
                                    size(marker_w / 2.0, h),
                                ))
                                .background(right),
                            );
                        }
                    }
                }

                let hovered = !interaction.read(cx).pointer_exited
                    && prepaint.cursor_hitbox.is_hovered(window);
                let is_dragging = interaction.read(cx).drag_offset.is_some();

                let scroll = prepaint.scroll;
                let has_markers = !markers.is_empty();
                let resting_opacity = if always_visible {
                    1.0
                } else if has_markers {
                    MARKER_RESTING_OPACITY
                } else {
                    0.0
                };
                let target_opacity = if always_visible {
                    1.0
                } else {
                    let scrolled = interaction.read(cx).last_scroll != scroll;
                    if scrolled {
                        interaction.update(cx, |state, _cx| {
                            state.last_scroll = scroll;
                            state.showing = true;
                            state.hide_task.take();
                        });
                    }

                    // Auto-hide: reveal on scroll/hover/drag, then fade after idle delay.
                    let state = interaction.read(cx);
                    let revealed = hovered || is_dragging || state.showing;
                    let should_schedule_hide =
                        !hovered && !is_dragging && state.showing && state.hide_task.is_none();
                    let _ = state;

                    if hovered || is_dragging {
                        interaction.update(cx, |state, _cx| {
                            state.showing = true;
                            state.hide_task.take();
                        });
                    } else if should_schedule_hide {
                        interaction.update(cx, |state, cx| {
                            state.hide_task.take();
                            // App executor, not `smol::Timer`: that one fires on
                            // the async-io thread and aborts gpui tests.
                            let delay = cx.background_executor().timer(SCROLLBAR_IDLE_HIDE_DELAY);
                            let task = cx.spawn(
                                async move |state: gpui::WeakEntity<ScrollbarInteractionState>,
                                            cx: &mut gpui::AsyncApp| {
                                    delay.await;
                                    let _ = state.update(cx, |s, cx| {
                                        if s.drag_offset.is_none() {
                                            s.showing = false;
                                            cx.notify();
                                        }
                                        s.hide_task = None;
                                    });
                                },
                            );
                            state.hide_task = Some(task);
                        });
                    }

                    if revealed { 1.0 } else { resting_opacity }
                };

                let target_hover = if hovered || is_dragging { 1.0 } else { 0.0 };
                let now = cx.background_executor().now();
                let animate = crate::motion::is_enabled(cx);
                let (opacity, hover_progress, needs_frame) = interaction
                    .update(cx, |state, _cx| {
                        state.step_visuals(target_opacity, target_hover, now, animate)
                    });
                if needs_frame {
                    window.request_animation_frame();
                }

                let mut thumb_color = if is_dragging {
                    theme.colors.accent.foreground
                } else if hovered {
                    theme.colors.scrollbar.thumb_hover
                } else {
                    theme.colors.scrollbar.thumb
                };
                thumb_color.alpha *= opacity;

                if opacity > 0.005 {
                    let thickness = px(SCROLLBAR_THUMB_THICKNESS_PX
                        + (SCROLLBAR_THUMB_HOVER_THICKNESS_PX - SCROLLBAR_THUMB_THICKNESS_PX)
                            * hover_progress);
                    let painted_thumb_bounds = match axis {
                        ScrollbarAxis::Vertical => Bounds::new(
                            point(
                                bounds.right() - margin - thickness,
                                prepaint.thumb_bounds.origin.y,
                            ),
                            size(thickness, prepaint.thumb_bounds.size.height),
                        ),
                        ScrollbarAxis::Horizontal => Bounds::new(
                            point(
                                prepaint.thumb_bounds.origin.x,
                                bounds.bottom() - margin - thickness,
                            ),
                            size(prepaint.thumb_bounds.size.width, thickness),
                        ),
                    };
                    window.paint_quad(
                        PaintQuad::new(painted_thumb_bounds)
                            .background(thumb_color)
                            .corner_radii(thickness / 2.0),
                    );
                }

                if interaction.read(cx).drag_offset.is_some() {
                    window.set_window_cursor_style(CursorStyle::Arrow);
                } else {
                    window.set_cursor_style(CursorStyle::Arrow, &prepaint.cursor_hitbox);
                }

                let interaction_bounds = prepaint.interaction_bounds;
                let track_bounds = prepaint.track_bounds;
                let thumb_bounds = prepaint.thumb_bounds;
                let thumb_hit_bounds = prepaint.thumb_hit_bounds;
                let thumb_size = match axis {
                    ScrollbarAxis::Vertical => thumb_bounds.size.height,
                    ScrollbarAxis::Horizontal => thumb_bounds.size.width,
                };

                window.on_mouse_event({
                    let interaction = interaction.clone();
                    let driver = driver.clone();
                    move |event: &MouseDownEvent, phase, window, cx| {
                        if phase != capture_phase || event.button != MouseButton::Left {
                            return;
                        }
                        if !interaction_bounds.contains(&event.position) {
                            return;
                        }

                        let max_offset = driver.max_offset(axis);
                        if max_offset <= px(0.0) {
                            return;
                        }

                        crate::press_gesture::claim_press(cx);
                        crate::text_selection_owner::preserve(cx);
                        if let Some(focus) = focus_on_press.as_ref() {
                            window.focus(focus, cx);
                        }

                        if thumb_hit_bounds.contains(&event.position) {
                            driver.drag_started(axis);
                            let grab = match axis {
                                ScrollbarAxis::Vertical => event.position.y - thumb_bounds.origin.y,
                                ScrollbarAxis::Horizontal => {
                                    event.position.x - thumb_bounds.origin.x
                                }
                            };
                            interaction.update(cx, |state, _cx| {
                                state.drag_offset = Some(grab);
                                if !always_visible {
                                    state.showing = true;
                                    state.hide_task.take();
                                }
                            });
                        } else {
                            interaction.update(cx, |state, _cx| {
                                state.drag_offset = None;
                                if !always_visible {
                                    state.showing = true;
                                    state.hide_task.take();
                                }
                            });
                            let sign = interaction.read(cx).offset_sign;
                            let new_offset = compute_click_offset(
                                axis,
                                clamped_track_axis_position(event.position, track_bounds, axis),
                                track_bounds,
                                thumb_size,
                                thumb_size / 2.0,
                                max_offset,
                                sign,
                            );
                            driver.set_axis_offset(axis, new_offset);
                        }

                        driver.interaction_changed(cx);
                        cx.notify(view);
                        cx.stop_propagation();
                    }
                });

                window.on_mouse_event({
                    let interaction = interaction.clone();
                    let driver = driver.clone();
                    move |event: &MouseMoveEvent, phase, _window, cx| {
                        if phase != capture_phase || !event.dragging() {
                            return;
                        }

                        let Some(grab) = interaction.read(cx).drag_offset else {
                            return;
                        };

                        let max_offset = driver.max_offset(axis);
                        if max_offset <= px(0.0) {
                            return;
                        }

                        let sign = interaction.read(cx).offset_sign;
                        let event_pos = match axis {
                            ScrollbarAxis::Vertical => event.position.y,
                            ScrollbarAxis::Horizontal => event.position.x,
                        };
                        let new_offset = compute_click_offset(
                            axis,
                            event_pos,
                            track_bounds,
                            thumb_size,
                            grab,
                            max_offset,
                            sign,
                        );
                        driver.set_axis_offset(axis, new_offset);
                        if !always_visible {
                            interaction.update(cx, |state, _cx| state.showing = true);
                        }
                        driver.interaction_changed(cx);
                        cx.notify(view);
                        cx.stop_propagation();
                    }
                });

                window.on_mouse_event({
                    let interaction = interaction.clone();
                    let driver = driver.clone();
                    move |event: &MouseUpEvent, phase, _window, cx| {
                        if phase != capture_phase || event.button != MouseButton::Left {
                            return;
                        }
                        if interaction.read(cx).drag_offset.is_none() {
                            return;
                        }
                        driver.drag_ended(axis);
                        interaction.update(cx, |state, _cx| state.drag_offset = None);
                        driver.interaction_changed(cx);
                        cx.notify(view);
                        cx.stop_propagation();
                    }
                });

                let cursor_hitbox = prepaint.cursor_hitbox.clone();
                let hover_move_interaction = interaction.clone();
                window.on_mouse_event(move |_: &MouseMoveEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture
                        || hover_move_interaction.read(cx).drag_offset.is_some()
                    {
                        return;
                    }
                    if hover_move_interaction.read(cx).pointer_exited {
                        hover_move_interaction.update(cx, |state, _| state.pointer_exited = false);
                    }
                    if cursor_hitbox.is_hovered(window) != hovered {
                        cx.notify(view);
                    }
                });

                let hover_exit_interaction = interaction.clone();
                window.on_mouse_event(move |_: &MouseExitEvent, phase, _window, cx| {
                    if phase != DispatchPhase::Capture {
                        return;
                    }
                    if !hover_exit_interaction.read(cx).pointer_exited {
                        hover_exit_interaction.update(cx, |state, _| state.pointer_exited = true);
                    }
                    if hovered {
                        cx.notify(view);
                    }
                });
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        let base = match axis {
            ScrollbarAxis::Vertical => div()
                .id(self.id)
                .absolute()
                .top_0()
                .right_0()
                .bottom_0()
                .w(px(SCROLLBAR_GUTTER_PX))
                .child(paint),
            ScrollbarAxis::Horizontal => div()
                .id(self.id)
                .absolute()
                .left_0()
                .right_0()
                .bottom_0()
                .h(px(SCROLLBAR_GUTTER_PX))
                .child(paint),
        };

        #[cfg(any(test, feature = "test-support"))]
        let base = match self.debug_selector {
            Some(selector) => base.debug_selector(|| selector.to_string()),
            None => base,
        };

        base
    }

    pub fn gutter(_axis: ScrollbarAxis) -> Pixels {
        px(SCROLLBAR_GUTTER_PX)
    }

    pub fn visible_gutter(driver: impl ScrollbarDriver, axis: ScrollbarAxis) -> Pixels {
        if driver.max_offset(axis) > px(0.0) {
            Self::gutter(axis)
        } else {
            px(0.0)
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Scrollbar {
    pub fn thumb_visible_for_test(handle: &ScrollHandle, viewport_h_fallback: Pixels) -> bool {
        let viewport_h = viewport_h_fallback;
        let max_offset = handle.max_offset().y.max(px(0.0));
        let raw_offset_y = handle.offset().y;
        let scroll_y = if raw_offset_y < px(0.0) {
            (-raw_offset_y).max(px(0.0)).min(max_offset)
        } else {
            raw_offset_y.max(px(0.0)).min(max_offset)
        };
        thumb_metrics(viewport_h, max_offset, scroll_y).is_some()
    }
}

// ---------------------------------------------------------------------------
// Thumb metrics
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
pub struct ThumbMetrics {
    pub offset: Pixels,
    pub length: Pixels,
    pub thickness: Pixels,
}

fn capped_thumb_metrics(
    mut metrics: ThumbMetrics,
    viewport: Pixels,
    margin: Pixels,
    limit: Pixels,
) -> ThumbMetrics {
    let track = (viewport - margin * 2.0).max(px(0.0));
    let travel = (track - metrics.length).max(px(0.0));
    let fraction = if travel > px(0.0) {
        ((metrics.offset - margin) / travel).clamp(0.0, 1.0)
    } else {
        0.0
    };
    metrics.length = metrics.length.min(limit.max(px(24.0))).min(track);
    metrics.offset = margin + (track - metrics.length) * fraction;
    metrics
}

// ---------------------------------------------------------------------------
// Render helpers
// ---------------------------------------------------------------------------

fn marker_colors(
    theme: AppTheme,
    kind: ScrollbarMarkerKind,
) -> (Option<gpui::Rgba>, Option<gpui::Rgba>) {
    let mut add = theme.colors.diff.added.foreground;
    let mut rem = theme.colors.diff.removed.foreground;
    let alpha = if theme.is_dark { 0.70 } else { 0.55 };
    add.alpha = alpha;
    rem.alpha = alpha;

    match kind {
        ScrollbarMarkerKind::Add => (Some(add), Some(add)),
        ScrollbarMarkerKind::Remove => (Some(rem), Some(rem)),
        ScrollbarMarkerKind::Modify => (Some(rem), Some(add)),
    }
}

fn expanded_thumb_hit_bounds(
    gutter_bounds: Bounds<Pixels>,
    thumb_bounds: Bounds<Pixels>,
    axis: ScrollbarAxis,
) -> Bounds<Pixels> {
    match axis {
        ScrollbarAxis::Vertical => Bounds::new(
            point(gutter_bounds.left(), thumb_bounds.top()),
            size(gutter_bounds.size.width, thumb_bounds.size.height),
        ),
        ScrollbarAxis::Horizontal => Bounds::new(
            point(thumb_bounds.left(), gutter_bounds.top()),
            size(thumb_bounds.size.width, gutter_bounds.size.height),
        ),
    }
}

fn clamped_track_axis_position(
    position: gpui::Point<Pixels>,
    track_bounds: Bounds<Pixels>,
    axis: ScrollbarAxis,
) -> Pixels {
    match axis {
        ScrollbarAxis::Vertical => position
            .y
            .max(track_bounds.top())
            .min(track_bounds.bottom()),
        ScrollbarAxis::Horizontal => position
            .x
            .max(track_bounds.left())
            .min(track_bounds.right()),
    }
}

/// The scroll offset that puts the thumb under `event_pos` (along `axis`),
/// grabbed `thumb_offset` from its start; `sign` < 0 negates it.
pub fn compute_click_offset(
    axis: ScrollbarAxis,
    event_pos: Pixels,
    track_bounds: Bounds<Pixels>,
    thumb_size: Pixels,
    thumb_offset: Pixels,
    max_offset: Pixels,
    sign: i8,
) -> Pixels {
    let (track_start, track_len) = match axis {
        ScrollbarAxis::Vertical => (track_bounds.origin.y, track_bounds.size.height),
        ScrollbarAxis::Horizontal => (track_bounds.origin.x, track_bounds.size.width),
    };
    let viewport_size = track_len.max(px(0.0));
    if viewport_size <= px(0.0) || max_offset <= px(0.0) {
        return px(0.0);
    }

    let max_thumb_start = (viewport_size - thumb_size).max(px(0.0));
    let thumb_start = (event_pos - track_start - thumb_offset)
        .max(px(0.0))
        .min(max_thumb_start);

    let pct = if max_thumb_start > px(0.0) {
        thumb_start / max_thumb_start
    } else {
        0.0
    };

    let scroll = (max_offset * pct).max(px(0.0)).min(max_offset);
    if sign < 0 { -scroll } else { scroll }
}

/// Thumb length and offset along a track of `viewport` for a scroll position.
pub fn thumb_metrics(viewport: Pixels, max_offset: Pixels, scroll: Pixels) -> Option<ThumbMetrics> {
    if viewport <= px(0.0) || max_offset <= px(0.0) {
        return None;
    }
    let content = viewport + max_offset;
    let margin = px(4.0);
    let track = (viewport - margin * 2.0).max(px(0.0));
    let length = ((viewport * (viewport / content)).max(px(24.0))).min(track);
    let available = (track - length).max(px(0.0));
    Some(ThumbMetrics {
        offset: margin + available * (scroll / max_offset),
        length,
        thickness: px(SCROLLBAR_THUMB_THICKNESS_PX),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_history_thumb_preserves_drag_mapping_and_endpoints() {
        let viewport = px(600.0);
        let max_offset = px(200.0);
        for fraction in [0.0, 0.25, 0.5, 1.0] {
            let uncapped = thumb_metrics(viewport, max_offset, max_offset * fraction).unwrap();
            let capped = capped_thumb_metrics(uncapped, viewport, px(4.0), px(48.0));
            assert_eq!(capped.length, px(48.0));
            let track = Bounds::new(point(px(0.0), px(4.0)), size(px(16.0), px(592.0)));
            let offset = compute_click_offset(
                ScrollbarAxis::Vertical,
                capped.offset + px(17.0),
                track,
                capped.length,
                px(17.0),
                max_offset,
                -1,
            );
            assert!((f32::from(offset) + f32::from(max_offset) * fraction).abs() < 0.001);
        }
        let long = thumb_metrics(viewport, px(1_000_000.0), px(0.0)).unwrap();
        assert_eq!(
            capped_thumb_metrics(long, viewport, px(4.0), px(48.0)).length,
            px(24.0)
        );
        let short_track = thumb_metrics(px(20.0), px(100.0), px(0.0)).unwrap();
        assert_eq!(
            capped_thumb_metrics(short_track, px(20.0), px(4.0), px(48.0)).length,
            px(12.0)
        );
    }

    /// Each axis reads its own track origin and length: a wide, short track
    /// must map along x, never along its 16px height.
    #[test]
    fn click_offset_follows_the_axis_of_the_track() {
        let wide = Bounds::new(point(px(100.0), px(7.0)), size(px(400.0), px(16.0)));
        let tall = Bounds::new(point(px(7.0), px(100.0)), size(px(16.0), px(400.0)));
        for (axis, track) in [
            (ScrollbarAxis::Horizontal, wide),
            (ScrollbarAxis::Vertical, tall),
        ] {
            let offset_at = |pos: f32| {
                compute_click_offset(axis, px(pos), track, px(100.0), px(0.0), px(900.0), 1)
            };
            assert_eq!(offset_at(100.0), px(0.0), "{axis:?} start");
            assert_eq!(offset_at(250.0), px(450.0), "{axis:?} middle");
            assert_eq!(offset_at(400.0), px(900.0), "{axis:?} end");
        }
    }

    #[test]
    fn thumb_metrics_none_without_overflow() {
        assert!(thumb_metrics(px(100.0), px(0.0), px(0.0)).is_none());
    }

    #[test]
    fn scrollbar_thumb_alpha_in_range() {
        for theme in [AppTheme::gitcomet_dark(), AppTheme::gitcomet_light()] {
            for c in [
                theme.colors.scrollbar.thumb,
                theme.colors.scrollbar.thumb_hover,
                theme.colors.scrollbar.thumb_pressed,
            ] {
                assert!(c.alpha >= 0.0 && c.alpha <= 1.0);
            }
        }
    }

    #[test]
    fn vertical_thumb_hit_bounds_cover_full_gutter_width() {
        let gutter_bounds = Bounds::new(point(px(100.0), px(20.0)), size(px(16.0), px(120.0)));
        let thumb_bounds = Bounds::new(
            point(px(106.0), px(40.0)),
            size(px(SCROLLBAR_THUMB_THICKNESS_PX), px(24.0)),
        );

        assert_eq!(
            expanded_thumb_hit_bounds(gutter_bounds, thumb_bounds, ScrollbarAxis::Vertical),
            Bounds::new(point(px(100.0), px(40.0)), size(px(16.0), px(24.0)))
        );
    }

    #[test]
    fn scrollbar_visual_transitions_fade_expand_and_settle_to_zero_frames() {
        let mut state = ScrollbarInteractionState::default();
        let t0 = Instant::now();

        // First paint initializes settled at resting opacity (0.0 for plain auto-hide).
        let (opacity, hover, needs_frame) = state.step_visuals(0.0, 0.0, t0, true);
        assert_eq!((opacity, hover, needs_frame), (0.0, 0.0, false));

        // Revealing + hovering starts smooth transitions and requests frames.
        let (opacity, hover, needs_frame) =
            state.step_visuals(1.0, 1.0, t0 + Duration::from_millis(10), true);
        assert!(needs_frame);
        assert_eq!(opacity, 0.0);
        assert_eq!(hover, 0.0);

        let (mid_opacity, mid_hover, needs_frame) =
            state.step_visuals(1.0, 1.0, t0 + Duration::from_millis(70), true);
        assert!(needs_frame);
        assert!(mid_opacity > 0.0 && mid_opacity < 1.0, "{mid_opacity}");
        assert!(mid_hover > 0.0 && mid_hover < 1.0, "{mid_hover}");

        // Settled once both durations complete: stops requesting frames.
        let (opacity, hover, needs_frame) =
            state.step_visuals(1.0, 1.0, t0 + Duration::from_millis(300), true);
        assert_eq!((opacity, hover, needs_frame), (1.0, 1.0, false));

        // Fading out toward marker resting opacity (0.38) stops at 0.38 with zero frames.
        let (_, _, needs_frame) = state.step_visuals(
            MARKER_RESTING_OPACITY,
            0.0,
            t0 + Duration::from_millis(310),
            true,
        );
        assert!(needs_frame);
        let (opacity, hover, needs_frame) = state.step_visuals(
            MARKER_RESTING_OPACITY,
            0.0,
            t0 + Duration::from_millis(700),
            true,
        );
        assert!((opacity - MARKER_RESTING_OPACITY).abs() < 1e-4);
        assert_eq!((hover, needs_frame), (0.0, false));

        // Reduced motion / deterministic mode snaps immediately with zero frames.
        let (opacity, hover, needs_frame) =
            state.step_visuals(1.0, 1.0, t0 + Duration::from_millis(710), false);
        assert_eq!((opacity, hover, needs_frame), (1.0, 1.0, false));
    }

    struct FixedDriver {
        max_offset: Pixels,
    }

    impl ScrollbarDriver for FixedDriver {
        fn max_offset(&self, axis: ScrollbarAxis) -> Pixels {
            match axis {
                ScrollbarAxis::Vertical => self.max_offset,
                ScrollbarAxis::Horizontal => px(0.0),
            }
        }

        fn raw_offset(&self, _axis: ScrollbarAxis) -> Pixels {
            px(0.0)
        }

        fn set_axis_offset(&self, _axis: ScrollbarAxis, _offset: Pixels) {}
    }

    struct AutoHideScrollbarView {
        theme: AppTheme,
        renders: usize,
    }

    impl gpui::Render for AutoHideScrollbarView {
        fn render(
            &mut self,
            _window: &mut gpui::Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            self.renders += 1;
            div().relative().w(px(200.0)).h(px(200.0)).child(
                Scrollbar::new(
                    "auto_hide_test_bar",
                    FixedDriver {
                        max_offset: px(600.0),
                    },
                )
                .auto_hide()
                .debug_selector("auto_hide_test_bar")
                .render(self.theme),
            )
        }
    }

    fn painted_thumb_widths(cx: &mut gpui::VisualTestContext, selector: &'static str) -> Vec<f32> {
        let bounds = cx.debug_bounds(selector).expect("scrollbar must be drawn");
        cx.update(|window, _| {
            let scale = window.scale_factor();
            window
                .painted_quads()
                .into_iter()
                .filter(|quad| {
                    quad.bounds.origin.x.0 >= f32::from(bounds.origin.x) * scale - 1.0
                        && quad.bounds.origin.x.0
                            <= f32::from(bounds.origin.x + bounds.size.width) * scale + 1.0
                        && quad.bounds.origin.y.0 >= f32::from(bounds.origin.y) * scale - 1.0
                        && quad.bounds.origin.y.0
                            <= f32::from(bounds.origin.y + bounds.size.height) * scale + 1.0
                })
                .map(|quad| quad.bounds.size.width.0 / scale)
                .collect()
        })
    }

    #[gpui::test]
    fn auto_hide_scrollbar_reveals_and_expands_on_hover_then_shrinks_and_fades_on_leave(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| AutoHideScrollbarView {
            theme: AppTheme::gitcomet_dark(),
            renders: 0,
        });
        crate::test_support::redraw(cx);

        let bar_bounds = cx
            .debug_bounds("auto_hide_test_bar")
            .expect("auto-hide scrollbar must have layout bounds");
        // Starts faded out with no painted thumb quad.
        assert!(
            painted_thumb_widths(cx, "auto_hide_test_bar").is_empty(),
            "plain auto-hide scrollbar should start invisible"
        );

        // Hovering onto the faded-out gutter notifies the view, reveals and expands to 8px.
        let renders_before_enter = cx.update(|_, app| view.read(app).renders);
        cx.simulate_mouse_move(bar_bounds.center(), None, gpui::Modifiers::default());
        cx.run_until_parked();
        crate::test_support::redraw(cx);
        let renders_after_enter = cx.update(|_, app| view.read(app).renders);
        assert!(
            renders_after_enter > renders_before_enter,
            "hovering onto auto-hide scrollbar must notify its view"
        );
        let widths = painted_thumb_widths(cx, "auto_hide_test_bar");
        assert_eq!(widths.len(), 1, "expected painted thumb quad: {widths:?}");
        assert!(
            (widths[0] - SCROLLBAR_THUMB_HOVER_THICKNESS_PX).abs() < 0.25,
            "hovered thumb should expand to {SCROLLBAR_THUMB_HOVER_THICKNESS_PX}px, got {}",
            widths[0]
        );

        // Moving off the gutter notifies the view, shrinks back to 5px, and schedules hide_task.
        let renders_before_leave = cx.update(|_, app| view.read(app).renders);
        cx.simulate_mouse_move(point(px(10.0), px(10.0)), None, gpui::Modifiers::default());
        cx.run_until_parked();
        crate::test_support::redraw(cx);
        let renders_after_leave = cx.update(|_, app| view.read(app).renders);
        assert!(
            renders_after_leave > renders_before_leave,
            "leaving auto-hide scrollbar must notify its view"
        );
        let widths = painted_thumb_widths(cx, "auto_hide_test_bar");
        assert_eq!(
            widths.len(),
            1,
            "thumb should remain visible before idle timeout"
        );
        assert!(
            (widths[0] - SCROLLBAR_THUMB_THICKNESS_PX).abs() < 0.25,
            "unhovered thumb should shrink to {SCROLLBAR_THUMB_THICKNESS_PX}px, got {}",
            widths[0]
        );

        // After the idle hide delay elapses, the thumb fades out completely.
        cx.executor()
            .advance_clock(SCROLLBAR_IDLE_HIDE_DELAY + Duration::from_millis(50));
        cx.run_until_parked();
        crate::test_support::redraw(cx);
        assert!(
            painted_thumb_widths(cx, "auto_hide_test_bar").is_empty(),
            "auto-hide scrollbar should fade out after idle hide delay"
        );

        // Hovering again and exiting the window also shrinks and schedules fade-out cleanly.
        cx.simulate_mouse_move(bar_bounds.center(), None, gpui::Modifiers::default());
        cx.run_until_parked();
        crate::test_support::redraw(cx);
        assert_eq!(painted_thumb_widths(cx, "auto_hide_test_bar").len(), 1);

        let renders_before_exit = cx.update(|_, app| view.read(app).renders);
        cx.simulate_event(MouseExitEvent {
            position: bar_bounds.center(),
            pressed_button: None,
            modifiers: gpui::Modifiers::default(),
        });
        cx.run_until_parked();
        crate::test_support::redraw(cx);
        let renders_after_exit = cx.update(|_, app| view.read(app).renders);
        assert!(
            renders_after_exit > renders_before_exit,
            "MouseExitEvent while hovered must notify the scrollbar's view"
        );
        cx.executor()
            .advance_clock(SCROLLBAR_IDLE_HIDE_DELAY + Duration::from_millis(50));
        cx.run_until_parked();
        crate::test_support::redraw(cx);
        assert!(
            painted_thumb_widths(cx, "auto_hide_test_bar").is_empty(),
            "auto-hide scrollbar should fade out after MouseExitEvent"
        );
    }
}
