//! Opt-in critically-damped smooth wheel scroll inertia.
//!
//! Strictly intercepts discrete mouse-wheel [`ScrollDelta::Lines`] events while
//! passing trackpad [`ScrollDelta::Pixels`] gestures through 1:1 untouched.
//!
//! Drives interpolation via `window.on_next_frame` + `window.request_animation_frame`
//! using `cx.background_executor().now()`, clamping `dt <= 0.05s` and stopping
//! frame scheduling immediately (`0` idle frames) once `|target - current| <= 0.25px`
//! or whenever a scrollbar drag, `scroll_to_item`, or external offset jump occurs.

use gpui::{
    AnyElement, App, Bounds, DispatchPhase, Element, ElementId, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, IntoElement, LayoutId, Pixels, Point, ScrollDelta,
    ScrollHandle, ScrollWheelEvent, UniformListScrollHandle, Window, point, px,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

/// Target/current distance (in logical pixels) at which smooth scrolling snaps
/// cleanly to the target and stops requesting animation frames.
pub const SETTLE_EPSILON_PX: f32 = 0.25;

/// Maximum per-frame time step used in exponential decay so pauses or hitches
/// never cause violent jumps.
pub const MAX_DT_SECS: f32 = 0.05;

/// Exponential decay constant ($s^{-1}$) for critically-damped target tracking.
pub const DEFAULT_DECAY_RATE: f32 = 18.0;

/// Minimum divergence from our last applied offset that signals an external
/// jump (scrollbar drag, `scroll_to_item`, keyboard scroll, or programmatic jump).
const EXTERNAL_JUMP_THRESHOLD_PX: f32 = 0.5;

/// Application-wide preference governing smooth mouse-wheel scrolling.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AppSmoothWheelPreference {
    pub enabled: bool,
}

impl gpui::Global for AppSmoothWheelPreference {}

#[derive(Default)]
struct SmoothWheelInitialized(bool);

impl gpui::Global for SmoothWheelInitialized {}

/// Applies the stored smooth-wheel preference once per app (defaults to `false`).
pub fn initialize(stored_enabled: Option<bool>, cx: &mut App) {
    if cx
        .try_global::<SmoothWheelInitialized>()
        .is_some_and(|initialized| initialized.0)
    {
        return;
    }
    let enabled = stored_enabled.unwrap_or(false);
    cx.set_global(AppSmoothWheelPreference { enabled });
    cx.set_global(SmoothWheelInitialized(true));
}

/// Whether the user has enabled smooth mouse-wheel scrolling (defaults to `false`).
pub fn smooth_wheel_scrolling_enabled(cx: &App) -> bool {
    cx.try_global::<AppSmoothWheelPreference>()
        .map(|prefs| prefs.enabled)
        .unwrap_or(false)
}

/// Updates the smooth-wheel preference and refreshes windows when it changes.
pub fn set_smooth_wheel_scrolling(enabled: bool, cx: &mut App) {
    let existing = cx.try_global::<AppSmoothWheelPreference>().copied();
    if existing.is_some_and(|prefs| prefs.enabled == enabled) {
        return;
    }
    cx.set_global(AppSmoothWheelPreference { enabled });
    cx.set_global(SmoothWheelInitialized(true));
    cx.refresh_windows();
}

/// Whether smooth wheel inertia should actively interpolate in `cx`.
///
/// Automatically bypassed when reduced motion is active, the user disabled the
/// setting, or the deterministic test runtime is active.
pub fn is_active(cx: &App) -> bool {
    crate::motion::is_enabled(cx) && smooth_wheel_scrolling_enabled(cx)
}

/// Axis or axes interpolated by a [`SmoothScrollController`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SmoothScrollAxis {
    Vertical,
    Horizontal,
    Both,
}

/// Output of a single [`SmoothScrollController::step_at`] tick.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SmoothScrollStep {
    pub offset: Point<Pixels>,
    pub needs_frame: bool,
    pub cancelled_external: bool,
}

#[derive(Debug)]
struct SmoothScrollInner {
    axis: SmoothScrollAxis,
    decay_rate: f32,
    target: Option<Point<Pixels>>,
    last_applied: Option<Point<Pixels>>,
    last_tick: Option<Instant>,
    frame_scheduled: bool,
}

impl SmoothScrollInner {
    fn cancel_locked(&mut self) {
        self.target = None;
        self.last_applied = None;
        self.last_tick = None;
    }

    fn map_delta(&self, pixel_delta: Point<Pixels>) -> Point<Pixels> {
        map_axis_delta(self.axis, pixel_delta)
    }

    fn has_external_jump(&self, current: Point<Pixels>) -> bool {
        let Some(last) = self.last_applied else {
            return false;
        };
        let dx = f32::from(current.x - last.x).abs();
        let dy = f32::from(current.y - last.y).abs();
        match self.axis {
            SmoothScrollAxis::Vertical => dy > EXTERNAL_JUMP_THRESHOLD_PX,
            SmoothScrollAxis::Horizontal => dx > EXTERNAL_JUMP_THRESHOLD_PX,
            SmoothScrollAxis::Both => {
                dx > EXTERNAL_JUMP_THRESHOLD_PX || dy > EXTERNAL_JUMP_THRESHOLD_PX
            }
        }
    }
}

fn clamp_offset(offset: Point<Pixels>, max_offset: Point<Pixels>) -> Point<Pixels> {
    let min_x = -max_offset.x.max(px(0.0));
    let min_y = -max_offset.y.max(px(0.0));
    point(
        offset.x.clamp(min_x, px(0.0)),
        offset.y.clamp(min_y, px(0.0)),
    )
}

/// Critically-damped exponential target interpolator for discrete mouse-wheel
/// scrolling (`ScrollDelta::Lines`).
///
/// Cloning shares the same underlying controller state with zero per-frame
/// allocations.
#[derive(Clone, Debug)]
pub struct SmoothScrollController {
    inner: Rc<RefCell<SmoothScrollInner>>,
}

impl SmoothScrollController {
    pub fn new(axis: SmoothScrollAxis) -> Self {
        Self {
            inner: Rc::new(RefCell::new(SmoothScrollInner {
                axis,
                decay_rate: DEFAULT_DECAY_RATE,
                target: None,
                last_applied: None,
                last_tick: None,
                frame_scheduled: false,
            })),
        }
    }

    pub fn vertical() -> Self {
        Self::new(SmoothScrollAxis::Vertical)
    }

    pub fn horizontal() -> Self {
        Self::new(SmoothScrollAxis::Horizontal)
    }

    pub fn both() -> Self {
        Self::new(SmoothScrollAxis::Both)
    }

    pub fn with_decay_rate(self, decay_rate: f32) -> Self {
        if decay_rate.is_finite() && decay_rate > 0.0 {
            self.inner.borrow_mut().decay_rate = decay_rate;
        }
        self
    }

    /// Immediately cancels any active wheel target (e.g. on scrollbar drag or
    /// programmatic `scroll_to_item`).
    pub fn cancel(&self) {
        self.inner.borrow_mut().cancel_locked();
    }

    /// Updates the active scroll axis (e.g. when word wrap toggles between
    /// [`SmoothScrollAxis::Vertical`] and [`SmoothScrollAxis::Both`]).
    ///
    /// Cancels any active wheel target when the axis changes so stale targets
    /// on a newly disabled axis cannot linger.
    pub fn set_axis(&self, axis: SmoothScrollAxis) {
        let mut inner = self.inner.borrow_mut();
        if inner.axis != axis {
            inner.axis = axis;
            inner.cancel_locked();
        }
    }

    /// Whether a smooth wheel interpolation is currently active.
    pub fn is_animating(&self) -> bool {
        self.inner.borrow().target.is_some()
    }

    /// Current target scroll offset, if an interpolation is active.
    pub fn target(&self) -> Option<Point<Pixels>> {
        self.inner.borrow().target
    }

    /// Queues a discrete pixel delta (converted from `ScrollDelta::Lines`) on
    /// top of the active target or current offset.
    ///
    /// Returns `true` when the target actually moved away from `current`, or
    /// `false` when already clamped at the scroll boundary.
    pub fn queue_line_delta(
        &self,
        pixel_delta: Point<Pixels>,
        current: Point<Pixels>,
        max_offset: Point<Pixels>,
        now: Instant,
    ) -> bool {
        let mut inner = self.inner.borrow_mut();
        let axis_delta = inner.map_delta(pixel_delta);
        if !f32::from(axis_delta.x).is_finite()
            || !f32::from(axis_delta.y).is_finite()
            || !f32::from(current.x).is_finite()
            || !f32::from(current.y).is_finite()
            || !f32::from(max_offset.x).is_finite()
            || !f32::from(max_offset.y).is_finite()
        {
            return false;
        }
        if axis_delta.x == px(0.0) && axis_delta.y == px(0.0) {
            return false;
        }

        if inner.has_external_jump(current) {
            inner.cancel_locked();
        }

        let base = inner.target.unwrap_or(current);
        let raw_target = match inner.axis {
            SmoothScrollAxis::Vertical => point(current.x, base.y + axis_delta.y),
            SmoothScrollAxis::Horizontal => point(base.x + axis_delta.x, current.y),
            SmoothScrollAxis::Both => point(base.x + axis_delta.x, base.y + axis_delta.y),
        };
        let desired = clamp_offset(raw_target, max_offset);

        let moved_x = f32::from(desired.x - current.x).abs();
        let moved_y = f32::from(desired.y - current.y).abs();
        if moved_x <= SETTLE_EPSILON_PX && moved_y <= SETTLE_EPSILON_PX {
            inner.cancel_locked();
            return false;
        }

        inner.target = Some(desired);
        inner.last_applied = Some(current);
        if inner.last_tick.is_none() {
            inner.last_tick = Some(now);
        }
        true
    }

    /// Advances the exponential interpolation to `now`.
    ///
    /// Returns `None` when idle. Otherwise returns the next offset to apply and
    /// whether another animation frame should be scheduled.
    pub fn step_at(
        &self,
        current: Point<Pixels>,
        max_offset: Point<Pixels>,
        now: Instant,
        enabled: bool,
    ) -> Option<SmoothScrollStep> {
        let mut inner = self.inner.borrow_mut();
        let raw_target = inner.target?;

        if inner.has_external_jump(current) {
            inner.cancel_locked();
            return Some(SmoothScrollStep {
                offset: current,
                needs_frame: false,
                cancelled_external: true,
            });
        }

        let target = clamp_offset(
            match inner.axis {
                SmoothScrollAxis::Vertical => point(current.x, raw_target.y),
                SmoothScrollAxis::Horizontal => point(raw_target.x, current.y),
                SmoothScrollAxis::Both => raw_target,
            },
            max_offset,
        );

        if !enabled {
            inner.cancel_locked();
            return Some(SmoothScrollStep {
                offset: target,
                needs_frame: false,
                cancelled_external: false,
            });
        }

        let dt = inner
            .last_tick
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(1.0 / 60.0)
            .clamp(0.0, MAX_DT_SECS);
        inner.last_tick = Some(now);

        let alpha = if dt <= 0.0 {
            0.0
        } else {
            1.0 - (-inner.decay_rate * dt).exp()
        };

        let next_x = match inner.axis {
            SmoothScrollAxis::Vertical => current.x,
            SmoothScrollAxis::Horizontal | SmoothScrollAxis::Both => {
                current.x + (target.x - current.x) * alpha
            }
        };
        let next_y = match inner.axis {
            SmoothScrollAxis::Horizontal => current.y,
            SmoothScrollAxis::Vertical | SmoothScrollAxis::Both => {
                current.y + (target.y - current.y) * alpha
            }
        };

        let rem_x = f32::from(target.x - next_x).abs();
        let rem_y = f32::from(target.y - next_y).abs();
        if rem_x <= SETTLE_EPSILON_PX && rem_y <= SETTLE_EPSILON_PX {
            inner.cancel_locked();
            return Some(SmoothScrollStep {
                offset: target,
                needs_frame: false,
                cancelled_external: false,
            });
        }

        let next = point(next_x, next_y);
        inner.target = Some(target);
        inner.last_applied = Some(next);
        Some(SmoothScrollStep {
            offset: next,
            needs_frame: true,
            cancelled_external: false,
        })
    }

    /// Processes a GPUI [`ScrollWheelEvent`] for `handle`.
    ///
    /// Returns `true` when this controller intercepted a discrete
    /// [`ScrollDelta::Lines`] event (caller should call `cx.stop_propagation()`).
    /// Always returns `false` for [`ScrollDelta::Pixels`] (trackpad passthrough),
    /// zoom-modified wheels, disabled preferences/reduced motion, or boundary hits.
    pub fn handle_wheel(
        &self,
        event: &ScrollWheelEvent,
        handle: &ScrollHandle,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if crate::zoom_wheel::is_zoom_wheel(&event.modifiers) {
            return false;
        }
        match event.delta {
            ScrollDelta::Pixels(_) => {
                // Trackpad and smooth-pixel gestures pass through 1:1 untouched.
                self.cancel();
                return false;
            }
            ScrollDelta::Lines(_) => {}
        }

        if !is_active(cx) {
            self.cancel();
            return false;
        }

        let pixel_delta = event.delta.pixel_delta(window.line_height());
        let current = handle.offset();
        let max_offset = handle.max_offset();
        let now = cx.background_executor().now();

        if !self.queue_line_delta(pixel_delta, current, max_offset, now) {
            return false;
        }

        self.ensure_frame_scheduled(handle.clone(), window);
        true
    }

    fn ensure_frame_scheduled(&self, handle: ScrollHandle, window: &mut Window) {
        let should_schedule = {
            let mut inner = self.inner.borrow_mut();
            if inner.frame_scheduled {
                false
            } else {
                inner.frame_scheduled = true;
                true
            }
        };
        if !should_schedule {
            return;
        }

        let controller = self.clone();
        window.on_next_frame(move |window, cx| {
            controller.tick_frame(&handle, window, cx);
        });
        window.refresh();
    }

    fn tick_frame(&self, handle: &ScrollHandle, window: &mut Window, cx: &mut App) {
        self.inner.borrow_mut().frame_scheduled = false;

        let current = handle.offset();
        let max_offset = handle.max_offset();
        let now = cx.background_executor().now();
        let enabled = is_active(cx);

        let Some(step) = self.step_at(current, max_offset, now, enabled) else {
            return;
        };

        if !step.cancelled_external && step.offset != current {
            handle.set_offset(step.offset);
            window.refresh();
        }
        if step.needs_frame {
            self.ensure_frame_scheduled(handle.clone(), window);
        }
    }
}

#[derive(Clone)]
struct NestedScrollSurface {
    hitbox: Hitbox,
    handle: ScrollHandle,
    axis: SmoothScrollAxis,
}

#[derive(Default)]
struct ActiveWrapScrollTracker {
    stack: Vec<Vec<NestedScrollSurface>>,
}

impl gpui::Global for ActiveWrapScrollTracker {}

fn map_axis_delta(axis: SmoothScrollAxis, pixel_delta: Point<Pixels>) -> Point<Pixels> {
    match axis {
        SmoothScrollAxis::Vertical => point(px(0.0), pixel_delta.y),
        SmoothScrollAxis::Horizontal => {
            let dx = if pixel_delta.x != px(0.0) {
                pixel_delta.x
            } else {
                pixel_delta.y
            };
            point(dx, px(0.0))
        }
        SmoothScrollAxis::Both => pixel_delta,
    }
}

fn nested_surface_can_scroll(
    surface: &NestedScrollSurface,
    event: &ScrollWheelEvent,
    window: &Window,
) -> bool {
    if !surface.hitbox.should_handle_scroll(window) {
        return false;
    }
    if crate::zoom_wheel::is_zoom_wheel(&event.modifiers) {
        return false;
    }
    let pixel_delta = match event.delta {
        ScrollDelta::Lines(_) => event.delta.pixel_delta(window.line_height()),
        ScrollDelta::Pixels(pixels) => pixels,
    };
    let axis_delta = map_axis_delta(surface.axis, pixel_delta);
    let current = surface.handle.offset();
    let max_offset = surface.handle.max_offset();
    if !f32::from(axis_delta.x).is_finite()
        || !f32::from(axis_delta.y).is_finite()
        || !f32::from(current.x).is_finite()
        || !f32::from(current.y).is_finite()
        || !f32::from(max_offset.x).is_finite()
        || !f32::from(max_offset.y).is_finite()
    {
        return false;
    }
    if axis_delta.x == px(0.0) && axis_delta.y == px(0.0) {
        return false;
    }
    let desired = clamp_offset(
        point(current.x + axis_delta.x, current.y + axis_delta.y),
        max_offset,
    );
    f32::from(desired.x - current.x).abs() > SETTLE_EPSILON_PX
        || f32::from(desired.y - current.y).abs() > SETTLE_EPSILON_PX
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SmoothScrollPlacement {
    /// Placed as a child inside a scrollable `Div`.
    ///
    /// Inserts its hitbox from `window.content_mask().bounds` so it covers the
    /// full clipped viewport (including any scrollbar gutter) and registers its
    /// Bubble listener BEFORE painting `child` so nested scrollable children
    /// run first while still intercepting ahead of the enclosing `Div`'s
    /// built-in `paint_scroll_listener`.
    InsideScrollDiv,
    /// Wraps a scrollable surface (`UniformList` or a direct-child scroll
    /// `Div` such as `TabBar`).
    ///
    /// Inserts its hitbox from `bounds` before `child.prepaint` (clipped by
    /// the current content mask and occluded by any later `.occlude()` overlay)
    /// and registers its Bubble listener AFTER `child.paint` so it runs ahead
    /// of the wrapped surface's built-in `paint_scroll_listener`. Any nested
    /// [`SmoothScrollElement`] descendants prepainted inside `child` are
    /// recorded and given precedence when hovered and able to scroll.
    WrapLeafScrollSurface,
}

type WheelInterceptCallback = Box<dyn Fn(&ScrollWheelEvent, &mut Window, &mut App) + 'static>;

/// Lightweight element wrapper that gives any scroll surface persistent
/// [`SmoothScrollController`] state via `window.with_element_state` without
/// requiring callers to store an extra field.
pub struct SmoothScrollElement {
    id: ElementId,
    axis: SmoothScrollAxis,
    handle: ScrollHandle,
    controller: Option<SmoothScrollController>,
    placement: SmoothScrollPlacement,
    on_intercept: Option<WheelInterceptCallback>,
    child: Option<AnyElement>,
}

impl SmoothScrollElement {
    /// Wraps the content inside an enclosing scrollable `Div`
    /// (`.overflow_y_scroll().track_scroll(&handle)`).
    ///
    /// Safe when `child` contains nested scrollable containers: nested
    /// scrollables receive Bubble-phase wheel events first.
    pub fn new(
        id: impl Into<ElementId>,
        axis: SmoothScrollAxis,
        handle: ScrollHandle,
        child: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            axis,
            handle,
            controller: None,
            placement: SmoothScrollPlacement::InsideScrollDiv,
            on_intercept: None,
            child: Some(child.into_any_element()),
        }
    }

    /// Wraps a scrollable surface (such as a `UniformList` or a direct-child
    /// horizontal strip like `TabBar`). Nested [`SmoothScrollElement`]
    /// descendants (such as scrollable `TextInput`s or `ScrollContainer`s)
    /// automatically take precedence over this wrapper when able to scroll.
    pub fn wrap(
        id: impl Into<ElementId>,
        axis: SmoothScrollAxis,
        handle: ScrollHandle,
        child: impl IntoElement,
    ) -> Self {
        Self {
            id: id.into(),
            axis,
            handle,
            controller: None,
            placement: SmoothScrollPlacement::WrapLeafScrollSurface,
            on_intercept: None,
            child: Some(child.into_any_element()),
        }
    }

    /// Wraps a `UniformList` bound to `handle`.
    pub fn wrap_uniform_list(
        id: impl Into<ElementId>,
        axis: SmoothScrollAxis,
        handle: &UniformListScrollHandle,
        child: impl IntoElement,
    ) -> Self {
        let base_handle = handle.0.borrow().base_handle.clone();
        Self::wrap(id, axis, base_handle, child)
    }

    /// Wraps a `UniformList` using a caller-owned [`SmoothScrollController`]
    /// while updating its [`SmoothScrollAxis`] on every render (e.g. split-diff
    /// panes that coordinate peer cancellation and toggle word wrap dynamically).
    pub fn wrap_uniform_list_with_controller(
        id: impl Into<ElementId>,
        axis: SmoothScrollAxis,
        handle: &UniformListScrollHandle,
        controller: SmoothScrollController,
        child: impl IntoElement,
    ) -> Self {
        let base_handle = handle.0.borrow().base_handle.clone();
        controller.set_axis(axis);
        Self {
            id: id.into(),
            axis,
            handle: base_handle,
            controller: Some(controller),
            placement: SmoothScrollPlacement::WrapLeafScrollSurface,
            on_intercept: None,
            child: Some(child.into_any_element()),
        }
    }

    /// Wraps a scrollable surface using a caller-owned
    /// [`SmoothScrollController`] (so programmatic scroll methods can call
    /// [`SmoothScrollController::cancel`]).
    pub fn wrap_with_controller(
        id: impl Into<ElementId>,
        handle: ScrollHandle,
        controller: SmoothScrollController,
        child: impl IntoElement,
    ) -> Self {
        let axis = controller.inner.borrow().axis;
        Self {
            id: id.into(),
            axis,
            handle,
            controller: Some(controller),
            placement: SmoothScrollPlacement::WrapLeafScrollSurface,
            on_intercept: None,
            child: Some(child.into_any_element()),
        }
    }

    /// Runs `callback` right before stopping propagation whenever this element
    /// intercepts a discrete mouse-wheel event.
    pub fn on_intercept(
        mut self,
        callback: impl Fn(&ScrollWheelEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_intercept = Some(Box::new(callback));
        self
    }
}

impl IntoElement for SmoothScrollElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

/// Opaque prepaint state for [`SmoothScrollElement`].
pub struct SmoothScrollPrepaintState {
    hitbox: Hitbox,
    nested_scrollables: Vec<NestedScrollSurface>,
}

impl Element for SmoothScrollElement {
    type RequestLayoutState = AnyElement;
    type PrepaintState = SmoothScrollPrepaintState;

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
        let mut child = self.child.take().expect("smooth scroll element child");
        (child.request_layout(window, cx), child)
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let hitbox_bounds = match self.placement {
            SmoothScrollPlacement::InsideScrollDiv => window.content_mask().bounds,
            SmoothScrollPlacement::WrapLeafScrollSurface => bounds,
        };
        let hitbox = window.insert_hitbox(hitbox_bounds, HitboxBehavior::Normal);

        if cx.has_global::<ActiveWrapScrollTracker>()
            && let Some(parent_nested) = cx.global_mut::<ActiveWrapScrollTracker>().stack.last_mut()
        {
            parent_nested.push(NestedScrollSurface {
                hitbox: hitbox.clone(),
                handle: self.handle.clone(),
                axis: self.axis,
            });
        }

        let nested_scrollables = match self.placement {
            SmoothScrollPlacement::InsideScrollDiv => {
                child.prepaint(window, cx);
                Vec::new()
            }
            SmoothScrollPlacement::WrapLeafScrollSurface => {
                cx.default_global::<ActiveWrapScrollTracker>()
                    .stack
                    .push(Vec::new());
                child.prepaint(window, cx);
                let tracker = cx.global_mut::<ActiveWrapScrollTracker>();
                let nested = tracker.stack.pop().unwrap_or_default();
                if !nested.is_empty()
                    && let Some(parent_nested) = tracker.stack.last_mut()
                {
                    parent_nested.extend(nested.iter().cloned());
                }
                nested
            }
        };

        SmoothScrollPrepaintState {
            hitbox,
            nested_scrollables,
        }
    }

    fn paint(
        &mut self,
        global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        child: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let axis = self.axis;
        let controller = if let Some(controller) = self.controller.clone() {
            controller.set_axis(axis);
            controller
        } else {
            global_id
                .map(|global_id| {
                    window.with_element_state(
                        global_id,
                        |state: Option<SmoothScrollController>, _| {
                            let controller = match state {
                                Some(controller) => {
                                    controller.set_axis(axis);
                                    controller
                                }
                                None => SmoothScrollController::new(axis),
                            };
                            (controller.clone(), controller)
                        },
                    )
                })
                .unwrap_or_else(|| SmoothScrollController::new(axis))
        };

        let handle = self.handle.clone();
        let hitbox = prepaint.hitbox.clone();
        let nested_scrollables = std::mem::take(&mut prepaint.nested_scrollables);
        let on_intercept = self.on_intercept.take();
        let register_listener = move |window: &mut Window| {
            window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if !hitbox.should_handle_scroll(window) {
                    return;
                }
                if nested_scrollables
                    .iter()
                    .any(|surface| nested_surface_can_scroll(surface, event, window))
                {
                    return;
                }
                if controller.handle_wheel(event, &handle, window, cx) {
                    if let Some(callback) = &on_intercept {
                        callback(event, window, cx);
                    }
                    cx.stop_propagation();
                }
            });
        };

        match self.placement {
            SmoothScrollPlacement::InsideScrollDiv => {
                register_listener(window);
                child.paint(window, cx);
            }
            SmoothScrollPlacement::WrapLeafScrollSurface => {
                child.paint(window, cx);
                register_listener(window);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_runtime::{self, UiRuntime};
    use gpui::{Context, Modifiers, Render, TouchPhase, div, prelude::*};
    use std::time::Duration;

    fn wheel_event(delta: ScrollDelta) -> ScrollWheelEvent {
        ScrollWheelEvent {
            position: point(px(20.0), px(20.0)),
            delta,
            modifiers: Modifiers::default(),
            touch_phase: TouchPhase::Moved,
        }
    }

    #[test]
    fn exponential_convergence_settles_within_quarter_pixel_with_zero_trailing_frames() {
        let controller = SmoothScrollController::vertical();
        let start = Instant::now();
        let max = point(px(0.0), px(1000.0));
        let mut current = point(px(0.0), px(0.0));

        assert!(controller.queue_line_delta(point(px(0.0), px(-120.0)), current, max, start));
        assert_eq!(controller.target(), Some(point(px(0.0), px(-120.0))));

        let mut t = start;
        let mut frames = 0;
        loop {
            t += Duration::from_micros(4_167); // 240Hz frame step
            let Some(step) = controller.step_at(current, max, t, true) else {
                panic!("expected active step before settling");
            };
            assert!(!step.cancelled_external);
            assert!(
                step.offset.y <= current.y && step.offset.y >= px(-120.0),
                "interpolation must move monotonically toward target: {:?} -> {:?}",
                current.y,
                step.offset.y
            );
            current = step.offset;
            frames += 1;
            if !step.needs_frame {
                break;
            }
            assert!(frames < 240, "should settle well within 1 second");
        }

        assert_eq!(current.y, px(-120.0));
        assert!(!controller.is_animating());
        assert!(
            controller
                .step_at(current, max, t + Duration::from_millis(16), true)
                .is_none(),
            "settled controller must schedule zero trailing frames"
        );
    }

    #[test]
    fn dt_is_clamped_after_long_pause() {
        let controller = SmoothScrollController::vertical();
        let start = Instant::now();
        let max = point(px(0.0), px(1000.0));
        let current = point(px(0.0), px(0.0));

        assert!(controller.queue_line_delta(point(px(0.0), px(-200.0)), current, max, start));

        // Simulate a 2-second pause (e.g. debugger or background stall).
        let after_pause = start + Duration::from_secs(2);
        let step = controller
            .step_at(current, max, after_pause, true)
            .expect("step after pause");
        let expected_alpha = 1.0 - (-DEFAULT_DECAY_RATE * MAX_DT_SECS).exp();
        let expected_y = -200.0 * expected_alpha;
        assert!(
            (f32::from(step.offset.y) - expected_y).abs() < 0.01,
            "dt must clamp to {MAX_DT_SECS}s: got {:?}, expected {expected_y}",
            step.offset.y
        );
        assert!(step.needs_frame);
    }

    #[test]
    fn external_jump_or_scrollbar_drag_cancels_active_target_immediately() {
        let controller = SmoothScrollController::vertical();
        let start = Instant::now();
        let max = point(px(0.0), px(1000.0));

        assert!(controller.queue_line_delta(
            point(px(0.0), px(-180.0)),
            point(px(0.0), px(0.0)),
            max,
            start
        ));
        let step1 = controller
            .step_at(
                point(px(0.0), px(0.0)),
                max,
                start + Duration::from_millis(8),
                true,
            )
            .expect("first step");
        assert!(step1.needs_frame);

        // Simulate a scrollbar drag or `scroll_to_item` jumping to -600px.
        let jumped = point(px(0.0), px(-600.0));
        let step2 = controller
            .step_at(jumped, max, start + Duration::from_millis(16), true)
            .expect("cancel step");
        assert!(step2.cancelled_external);
        assert!(!step2.needs_frame);
        assert_eq!(step2.offset, jumped);
        assert!(!controller.is_animating());
    }

    #[test]
    fn disabled_or_reduced_motion_snaps_instantly_with_zero_frames() {
        let controller = SmoothScrollController::vertical();
        let start = Instant::now();
        let max = point(px(0.0), px(1000.0));

        assert!(controller.queue_line_delta(
            point(px(0.0), px(-96.0)),
            point(px(0.0), px(0.0)),
            max,
            start
        ));
        let step = controller
            .step_at(
                point(px(0.0), px(0.0)),
                max,
                start + Duration::from_millis(4),
                false,
            )
            .expect("snap step");
        assert_eq!(step.offset.y, px(-96.0));
        assert!(!step.needs_frame);
        assert!(!controller.is_animating());
    }

    #[test]
    fn horizontal_controller_maps_vertical_mouse_wheel_to_x_axis() {
        let controller = SmoothScrollController::horizontal();
        let start = Instant::now();
        let max = point(px(400.0), px(0.0));
        assert!(controller.queue_line_delta(
            point(px(0.0), px(-72.0)),
            point(px(0.0), px(0.0)),
            max,
            start
        ));
        assert_eq!(controller.target(), Some(point(px(-72.0), px(0.0))));
    }

    #[test]
    fn non_finite_deltas_are_ignored() {
        let controller = SmoothScrollController::vertical();
        let start = Instant::now();
        let max = point(px(0.0), px(1000.0));
        let current = point(px(0.0), px(0.0));

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(!controller.queue_line_delta(point(px(0.0), px(bad)), current, max, start));
            assert!(!controller.is_animating());
            assert_eq!(controller.target(), None);
        }

        let horizontal = SmoothScrollController::horizontal();
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(!horizontal.queue_line_delta(point(px(bad), px(0.0)), current, max, start));
            assert!(!horizontal.is_animating());
        }
    }

    struct ScrollHarness {
        handle: ScrollHandle,
        controller: SmoothScrollController,
    }

    impl Render for ScrollHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let handle = self.handle.clone();
            let controller = self.controller.clone();
            div()
                .id("smooth_scroll_harness")
                .size(px(200.0))
                .overflow_y_scroll()
                .track_scroll(&self.handle)
                .on_scroll_wheel(move |event, window, cx| {
                    if controller.handle_wheel(event, &handle, window, cx) {
                        cx.stop_propagation();
                    }
                })
                .child(div().w_full().h(px(1200.0)))
        }
    }

    fn settle_frames(cx: &mut gpui::VisualTestContext) {
        let mut ran_any = false;
        for _ in 0..80 {
            cx.background_executor
                .advance_clock(Duration::from_millis(16));
            let ran = cx.update(|window, app| {
                let ran = window.simulate_next_frame(app);
                let _ = window.draw(app);
                ran
            });
            if ran > 0 {
                ran_any = true;
            } else if ran_any {
                break;
            }
        }
        // Once settled, no trailing frame callbacks remain queued.
        let trailing = cx.update(|window, app| window.simulate_next_frame(app));
        assert_eq!(
            trailing, 0,
            "settled smooth scroll must leave 0 trailing frame callbacks"
        );
    }

    #[gpui::test]
    fn pixels_delta_passes_through_untouched_and_cancels_wheel_glide(
        cx: &mut gpui::TestAppContext,
    ) {
        ui_runtime::with_override(UiRuntime::live(), || {
            cx.update(|cx| {
                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                set_smooth_wheel_scrolling(true, cx);
            });
            let handle = ScrollHandle::new();
            let controller = SmoothScrollController::vertical();
            let (_view, cx) = cx.add_window_view({
                let handle = handle.clone();
                let controller = controller.clone();
                move |_, _| ScrollHarness { handle, controller }
            });
            crate::test_support::redraw(cx);

            // Discrete mouse wheel lines start smooth inertia.
            let handled_lines = cx.update(|window, app| {
                controller.handle_wheel(
                    &wheel_event(ScrollDelta::Lines(point(0.0, -3.0))),
                    &handle,
                    window,
                    app,
                )
            });
            assert!(handled_lines);
            assert!(controller.is_animating());

            // Trackpad pixel delta is NEVER intercepted and cancels active glide.
            let handled_pixels = cx.update(|window, app| {
                controller.handle_wheel(
                    &wheel_event(ScrollDelta::Pixels(point(px(0.0), px(-40.0)))),
                    &handle,
                    window,
                    app,
                )
            });
            assert!(!handled_pixels);
            assert!(!controller.is_animating());
        });
    }

    #[gpui::test]
    fn preference_and_motion_mode_gate_is_active(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            // Opt-in default is disabled before any explicit preference is set.
            assert!(!AppSmoothWheelPreference::default().enabled);
            assert!(!smooth_wheel_scrolling_enabled(cx));
            assert!(!is_active(cx));

            initialize(None, cx);
            assert!(!smooth_wheel_scrolling_enabled(cx));

            ui_runtime::with_override(UiRuntime::live(), || {
                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                assert!(!is_active(cx));

                set_smooth_wheel_scrolling(true, cx);
                assert!(smooth_wheel_scrolling_enabled(cx));
                assert!(is_active(cx));

                crate::motion::set_motion_mode(crate::motion::MotionMode::Reduced, cx);
                assert!(!is_active(cx));

                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                assert!(is_active(cx));

                set_smooth_wheel_scrolling(false, cx);
                assert!(!smooth_wheel_scrolling_enabled(cx));
                assert!(!is_active(cx));
            });
        });
    }

    #[gpui::test]
    fn initialize_honors_stored_opt_in_true(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            initialize(Some(true), cx);
            assert!(smooth_wheel_scrolling_enabled(cx));
            // Subsequent initialize calls are ignored once initialized.
            initialize(Some(false), cx);
            assert!(smooth_wheel_scrolling_enabled(cx));
        });
    }

    struct TabBarSmoothHarness {
        scroll: crate::components::TabBarScroll,
        occluded: bool,
    }

    impl Render for TabBarSmoothHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let mut bar =
                crate::components::TabBar::new("test_tab_bar").scroll(self.scroll.clone());
            for i in 0usize..10 {
                bar = bar.tab(div().id(("tab", i)).w(px(80.0)).h(px(32.0)).flex_none());
            }
            div()
                .relative()
                .w(px(240.0))
                .h(px(32.0))
                .child(bar.render())
                .when(self.occluded, |this| {
                    this.child(div().id("tab_bar_modal").absolute().inset_0().occlude())
                })
        }
    }

    #[gpui::test]
    fn tab_bar_smooth_wheel_travels_once_without_jump_and_passes_pixels_through(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::components::TabBarScroll;
        ui_runtime::with_override(UiRuntime::live(), || {
            cx.update(|cx| {
                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                set_smooth_wheel_scrolling(true, cx);
            });
            let scroll = TabBarScroll::new();
            let (view, cx) = cx.add_window_view({
                let scroll = scroll.clone();
                move |_, _| TabBarSmoothHarness {
                    scroll,
                    occluded: false,
                }
            });
            crate::test_support::redraw(cx);
            assert!(scroll.max_scroll() > px(200.0));

            let line_height = cx.update(|window, _| window.line_height());
            let expected_1x = line_height * 3.0;
            let wheel_pos = point(px(60.0), px(16.0));

            // 1. Smooth wheel enabled + discrete Lines: 0px synchronous jump, 1x settled travel.
            cx.simulate_event(ScrollWheelEvent {
                position: wheel_pos,
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            assert_eq!(
                scroll.scrolled(),
                px(0.0),
                "smooth wheel must not jump synchronously on the wheel tick"
            );
            settle_frames(cx);
            assert!(
                (f32::from(scroll.scrolled()) - f32::from(expected_1x)).abs() < 0.5,
                "expected 1x travel ({expected_1x:?}), got {:?}",
                scroll.scrolled()
            );

            // 2. Trackpad Pixels passthrough moves immediately by 1x.
            let before_pixels = scroll.scrolled();
            cx.simulate_event(ScrollWheelEvent {
                position: wheel_pos,
                delta: ScrollDelta::Pixels(point(px(-25.0), px(0.0))),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            assert!(
                (f32::from(scroll.scrolled() - before_pixels) - 25.0).abs() < 0.5,
                "trackpad pixel delta must scroll immediately by 1x"
            );

            // 3. Smooth wheel disabled + Lines moves immediately by 1x.
            cx.update(|_, app| set_smooth_wheel_scrolling(false, app));
            crate::test_support::redraw(cx);
            let before_disabled = scroll.scrolled();
            cx.simulate_event(ScrollWheelEvent {
                position: wheel_pos,
                delta: ScrollDelta::Lines(point(0.0, -2.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            let expected_disabled = line_height * 2.0;
            assert!(
                (f32::from(scroll.scrolled() - before_disabled) - f32::from(expected_disabled))
                    .abs()
                    < 0.5,
                "disabled smooth wheel must move immediately by 1x"
            );

            // 4. Occluded overlay blocks wheel scrolling completely.
            cx.update(|_, app| set_smooth_wheel_scrolling(true, app));
            view.update(cx, |this, cx| {
                this.occluded = true;
                cx.notify();
            });
            crate::test_support::redraw(cx);
            let before_occluded = scroll.scrolled();
            cx.simulate_event(ScrollWheelEvent {
                position: wheel_pos,
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            settle_frames(cx);
            assert_eq!(scroll.scrolled(), before_occluded);
        });
    }

    struct ScrollContainerHarness {
        outer: ScrollHandle,
        inner: Option<ScrollHandle>,
        occluded: bool,
    }

    impl Render for ScrollContainerHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let theme = crate::theme::AppTheme::gitcomet_dark();
            let content: AnyElement = if let Some(inner) = self.inner.clone() {
                div()
                    .w_full()
                    .h(px(1000.0))
                    .child(
                        crate::components::ScrollContainer::vertical(
                            "inner_scroll",
                            "inner_scrollbar",
                            inner,
                            px(120.0),
                        )
                        .render(theme, div().w_full().h(px(600.0))),
                    )
                    .into_any_element()
            } else {
                div().w_full().h(px(1200.0)).into_any_element()
            };

            div()
                .relative()
                .w(px(260.0))
                .h(px(240.0))
                .child(
                    crate::components::ScrollContainer::vertical(
                        "outer_scroll",
                        "outer_scrollbar",
                        self.outer.clone(),
                        px(240.0),
                    )
                    .render(theme, content),
                )
                .when(self.occluded, |this| {
                    this.child(div().id("modal_occluder").absolute().inset_0().occlude())
                })
        }
    }

    #[gpui::test]
    fn scroll_container_respects_occlude_and_travels_once(cx: &mut gpui::TestAppContext) {
        ui_runtime::with_override(UiRuntime::live(), || {
            cx.update(|cx| {
                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                set_smooth_wheel_scrolling(true, cx);
            });
            let outer = ScrollHandle::new();
            let (view, cx) = cx.add_window_view({
                let outer = outer.clone();
                move |_, _| ScrollContainerHarness {
                    outer,
                    inner: None,
                    occluded: true,
                }
            });
            crate::test_support::redraw(cx);
            let line_height = cx.update(|window, _| window.line_height());

            // 1. Occluded by modal -> 0px scroll.
            cx.simulate_event(ScrollWheelEvent {
                position: point(px(100.0), px(100.0)),
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            settle_frames(cx);
            assert_eq!(
                outer.offset().y,
                px(0.0),
                "occluded ScrollContainer must not scroll"
            );

            // 2. Unoccluded -> 0px immediate jump and 1x settled travel.
            view.update(cx, |this, cx| {
                this.occluded = false;
                cx.notify();
            });
            crate::test_support::redraw(cx);
            cx.simulate_event(ScrollWheelEvent {
                position: point(px(100.0), px(100.0)),
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            assert_eq!(
                outer.offset().y,
                px(0.0),
                "smooth wheel must not jump synchronously"
            );
            settle_frames(cx);
            let expected = -(line_height * 3.0);
            assert!(
                (f32::from(outer.offset().y) - f32::from(expected)).abs() < 0.5,
                "expected 1x travel ({expected:?}), got {:?}",
                outer.offset().y
            );
        });
    }

    #[gpui::test]
    fn nested_scroll_container_scrolls_inner_without_scrolling_outer(
        cx: &mut gpui::TestAppContext,
    ) {
        ui_runtime::with_override(UiRuntime::live(), || {
            cx.update(|cx| {
                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                set_smooth_wheel_scrolling(true, cx);
            });
            let outer = ScrollHandle::new();
            let inner = ScrollHandle::new();
            let (_view, cx) = cx.add_window_view({
                let outer = outer.clone();
                let inner = inner.clone();
                move |_, _| ScrollContainerHarness {
                    outer,
                    inner: Some(inner),
                    occluded: false,
                }
            });
            crate::test_support::redraw(cx);
            let line_height = cx.update(|window, _| window.line_height());

            // Scroll over the inner container (top 120px of outer).
            cx.simulate_event(ScrollWheelEvent {
                position: point(px(80.0), px(60.0)),
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            assert_eq!(inner.offset().y, px(0.0));
            assert_eq!(outer.offset().y, px(0.0));

            settle_frames(cx);
            let expected = -(line_height * 3.0);
            assert!(
                (f32::from(inner.offset().y) - f32::from(expected)).abs() < 0.5,
                "inner container must scroll by 1x ({expected:?}), got {:?}",
                inner.offset().y
            );
            assert_eq!(
                outer.offset().y,
                px(0.0),
                "outer container must not scroll while inner container handles wheel"
            );
        });
    }

    struct UniformListSmoothHarness {
        scroll: UniformListScrollHandle,
        occluded: bool,
    }

    impl Render for UniformListSmoothHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let list = gpui::uniform_list("smooth_uniform_list", 60, |range, _window, _cx| {
                range
                    .map(|ix| div().id(("row", ix)).h(px(24.0)).w_full())
                    .collect()
            })
            .size_full()
            .track_scroll(&self.scroll);
            div()
                .relative()
                .w(px(240.0))
                .h(px(200.0))
                .child(SmoothScrollElement::wrap_uniform_list(
                    "smooth_uniform_list_wrap",
                    SmoothScrollAxis::Vertical,
                    &self.scroll,
                    list,
                ))
                .when(self.occluded, |this| {
                    this.child(div().id("list_modal").absolute().inset_0().occlude())
                })
        }
    }

    #[gpui::test]
    fn uniform_list_smooth_wheel_travels_once_and_respects_occlude(cx: &mut gpui::TestAppContext) {
        ui_runtime::with_override(UiRuntime::live(), || {
            cx.update(|cx| {
                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                set_smooth_wheel_scrolling(true, cx);
            });
            let scroll = UniformListScrollHandle::new();
            let (view, cx) = cx.add_window_view({
                let scroll = scroll.clone();
                move |_, _| UniformListSmoothHarness {
                    scroll,
                    occluded: true,
                }
            });
            crate::test_support::redraw(cx);
            let line_height = cx.update(|window, _| window.line_height());
            let offset_y = || scroll.0.borrow().base_handle.offset().y;

            // Occluded: 0px scroll.
            cx.simulate_event(ScrollWheelEvent {
                position: point(px(80.0), px(80.0)),
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            settle_frames(cx);
            assert_eq!(offset_y(), px(0.0));

            // Unoccluded: 0px immediate jump, 1x settled travel.
            view.update(cx, |this, cx| {
                this.occluded = false;
                cx.notify();
            });
            crate::test_support::redraw(cx);
            cx.simulate_event(ScrollWheelEvent {
                position: point(px(80.0), px(80.0)),
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            assert_eq!(
                offset_y(),
                px(0.0),
                "UniformList smooth wheel must not jump synchronously"
            );
            settle_frames(cx);
            let expected = -(line_height * 3.0);
            assert!(
                (f32::from(offset_y()) - f32::from(expected)).abs() < 0.5,
                "UniformList expected 1x travel ({expected:?}), got {:?}",
                offset_y()
            );
        });
    }

    struct DynamicAxisHarness {
        scroll: ScrollHandle,
        axis: SmoothScrollAxis,
    }

    impl Render for DynamicAxisHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let content = div()
                .id("dynamic_axis_scroll")
                .w(px(200.0))
                .h(px(200.0))
                .overflow_scroll()
                .track_scroll(&self.scroll)
                .child(div().w(px(1200.0)).h(px(1200.0)));
            SmoothScrollElement::wrap(
                "dynamic_axis_constant_id",
                self.axis,
                self.scroll.clone(),
                content,
            )
        }
    }

    #[gpui::test]
    fn dynamic_axis_toggle_updates_cached_element_state_controller(cx: &mut gpui::TestAppContext) {
        ui_runtime::with_override(UiRuntime::live(), || {
            cx.update(|cx| {
                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                set_smooth_wheel_scrolling(true, cx);
            });
            let scroll = ScrollHandle::new();
            let (view, cx) = cx.add_window_view({
                let scroll = scroll.clone();
                move |_, _| DynamicAxisHarness {
                    scroll,
                    axis: SmoothScrollAxis::Vertical,
                }
            });
            crate::test_support::redraw(cx);
            let line_height = cx.update(|window, _| window.line_height());

            // While axis is Vertical, switch dynamically to Both on the SAME ElementId
            // (mirrors toggling Word Wrap OFF on diff / log views).
            view.update(cx, |this, cx| {
                this.axis = SmoothScrollAxis::Both;
                cx.notify();
            });
            crate::test_support::redraw(cx);

            cx.simulate_event(ScrollWheelEvent {
                position: point(px(80.0), px(80.0)),
                delta: ScrollDelta::Lines(point(-3.0, 0.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            assert_eq!(
                scroll.offset().x,
                px(0.0),
                "horizontal smooth wheel after switching Vertical -> Both must not jump synchronously"
            );
            settle_frames(cx);
            let expected = -(line_height * 3.0);
            assert!(
                (f32::from(scroll.offset().x) - f32::from(expected)).abs() < 0.5,
                "expected 1x horizontal travel ({expected:?}) after Vertical -> Both switch, got {:?}",
                scroll.offset().x
            );

            // Start a second horizontal glide, then immediately switch back to Vertical
            // (Word Wrap ON): stale horizontal target must be cancelled before settling.
            let x_before = scroll.offset().x;
            cx.simulate_event(ScrollWheelEvent {
                position: point(px(80.0), px(80.0)),
                delta: ScrollDelta::Lines(point(-4.0, 0.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            view.update(cx, |this, cx| {
                this.axis = SmoothScrollAxis::Vertical;
                cx.notify();
            });
            crate::test_support::redraw(cx);
            settle_frames(cx);
            assert_eq!(
                scroll.offset().x,
                x_before,
                "switching Both -> Vertical must cancel any pending horizontal target"
            );
        });
    }

    struct NestedScrollRowChild {
        inner: ScrollHandle,
    }

    impl Render for NestedScrollRowChild {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .id("nested_row_text_input_scroll")
                .w(px(200.0))
                .h(px(100.0))
                .overflow_hidden()
                .overflow_y_scroll()
                .track_scroll(&self.inner)
                .child(SmoothScrollElement::new(
                    "nested_row_text_input_smooth",
                    SmoothScrollAxis::Vertical,
                    self.inner.clone(),
                    div().w_full().h(px(400.0)),
                ))
        }
    }

    struct UniformListWithNestedScrollHarness {
        outer: UniformListScrollHandle,
        nested_view: gpui::Entity<NestedScrollRowChild>,
    }

    impl Render for UniformListWithNestedScrollHarness {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            let nested_view = self.nested_view.clone();
            let list = gpui::uniform_list("outer_diff_list", 30, move |range, _window, _cx| {
                range
                    .map(|ix| {
                        if ix == 0 {
                            div()
                                .id(("row", ix))
                                .h(px(100.0))
                                .w_full()
                                .child(nested_view.clone())
                                .into_any_element()
                        } else {
                            div()
                                .id(("row", ix))
                                .h(px(100.0))
                                .w_full()
                                .into_any_element()
                        }
                    })
                    .collect()
            })
            .size_full()
            .track_scroll(&self.outer);

            div()
                .w(px(260.0))
                .h(px(240.0))
                .child(SmoothScrollElement::wrap_uniform_list(
                    "outer_diff_list_smooth",
                    SmoothScrollAxis::Vertical,
                    &self.outer,
                    list,
                ))
        }
    }

    #[gpui::test]
    fn wrapped_uniform_list_yields_to_nested_scrollable_descendant_and_chains_at_boundary(
        cx: &mut gpui::TestAppContext,
    ) {
        ui_runtime::with_override(UiRuntime::live(), || {
            cx.update(|cx| {
                crate::motion::set_motion_mode(crate::motion::MotionMode::Full, cx);
                set_smooth_wheel_scrolling(true, cx);
            });
            let outer = UniformListScrollHandle::new();
            let inner = ScrollHandle::new();
            let (_view, cx) = cx.add_window_view({
                let outer = outer.clone();
                let inner = inner.clone();
                move |_, cx| {
                    let nested_view = cx.new(|_| NestedScrollRowChild {
                        inner: inner.clone(),
                    });
                    UniformListWithNestedScrollHarness { outer, nested_view }
                }
            });
            crate::test_support::redraw(cx);
            let line_height = cx.update(|window, _| window.line_height());
            let outer_y = || outer.0.borrow().base_handle.offset().y;

            // Discrete wheel over the nested scrollable row child must scroll
            // the nested child smoothly while leaving the outer UniformList at 0px.
            cx.simulate_event(ScrollWheelEvent {
                position: point(px(60.0), px(40.0)),
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            assert_eq!(inner.offset().y, px(0.0));
            assert_eq!(outer_y(), px(0.0));

            settle_frames(cx);
            let expected = -(line_height * 3.0);
            assert!(
                (f32::from(inner.offset().y) - f32::from(expected)).abs() < 0.5,
                "nested scrollable descendant must scroll by 1x ({expected:?}), got {:?}",
                inner.offset().y
            );
            assert_eq!(
                outer_y(),
                px(0.0),
                "outer wrapped UniformList must not steal wheel events from scrollable descendant"
            );

            // Once the nested child is at its bottom boundary, scrolling down
            // chains smoothly to the outer UniformList.
            let inner_max = inner.max_offset().y;
            assert!(inner_max > px(0.0));
            inner.set_offset(point(px(0.0), -inner_max));
            crate::test_support::redraw(cx);

            cx.simulate_event(ScrollWheelEvent {
                position: point(px(60.0), px(40.0)),
                delta: ScrollDelta::Lines(point(0.0, -3.0)),
                modifiers: Modifiers::default(),
                touch_phase: TouchPhase::Moved,
            });
            settle_frames(cx);
            assert!(
                (f32::from(outer_y()) - f32::from(expected)).abs() < 0.5,
                "boundary wheel must chain smoothly to outer UniformList ({expected:?}), got {:?}",
                outer_y()
            );
        });
    }
}
