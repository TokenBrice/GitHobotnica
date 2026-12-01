use crate::theme::AppTheme;
use crate::ui_scale::UiScale;
use gpui::prelude::*;
use gpui::{AnimationExt, AnyElement, AnyView, App, Div, ElementId, SharedString, Window, div, px};
use std::time::Duration;

const TOOLTIP_CURSOR_OFFSET_X_PX: f32 = 11.0;
const TOOLTIP_CURSOR_OFFSET_Y_PX: f32 = 17.0;
const TOOLTIP_ENTRANCE_DURATION: Duration = Duration::from_millis(100);
const TOOLTIP_ENTRANCE_RISE_PX: f32 = 2.0;

/// Unified floating tooltip surface shared by [`TooltipBubbleView`] and
/// [`crate::TooltipHost`].
pub fn tooltip_surface(theme: AppTheme, scale: UiScale) -> Div {
    div()
        .px_2()
        .py_1()
        .bg(theme.colors.tooltip.background)
        .border_1()
        .border_color(theme.colors.stroke.hairline)
        .rounded(scale.px(theme.radii.control))
        .rounded_smoothing_ios()
        .shadow(crate::elevation::elevation_shadows(
            theme,
            crate::elevation::ElevationLevel::Floating,
        ))
        .text_size(theme.ui_text(12.0))
        .text_color(theme.colors.tooltip.foreground)
}

/// Applies the `100ms` fade + `2px` upward rise entrance when motion is enabled.
/// Uses colour alpha rather than element opacity so kit source guards stay clean.
pub(crate) fn with_tooltip_entrance(
    surface: Div,
    id: impl Into<ElementId>,
    theme: AppTheme,
    scale: UiScale,
    cx: &App,
) -> AnyElement {
    if !crate::motion::is_enabled(cx) {
        return surface.into_any_element();
    }
    surface
        .with_animation(
            id,
            gpui::Animation::new(TOOLTIP_ENTRANCE_DURATION)
                .with_easing(crate::motion::ease_out_cubic),
            move |surface, delta| {
                let alpha = delta.clamp(0.0, 1.0);
                let mut shadows = crate::elevation::elevation_shadows(
                    theme,
                    crate::elevation::ElevationLevel::Floating,
                );
                for shadow in &mut shadows {
                    if let Some(mut solid) = shadow.color.as_solid() {
                        solid.alpha *= alpha;
                        shadow.color = solid.into();
                    }
                }
                surface
                    .mt(scale.px(TOOLTIP_ENTRANCE_RISE_PX * (1.0 - alpha)))
                    .bg(crate::theme::with_alpha(
                        theme.colors.tooltip.background,
                        theme.colors.tooltip.background.alpha * alpha,
                    ))
                    .border_color(crate::theme::with_alpha(
                        theme.colors.stroke.hairline,
                        theme.colors.stroke.hairline.alpha * alpha,
                    ))
                    .text_color(crate::theme::with_alpha(
                        theme.colors.tooltip.foreground,
                        theme.colors.tooltip.foreground.alpha * alpha,
                    ))
                    .shadow(shadows)
            },
        )
        .into_any_element()
}
#[cfg(any(test, feature = "test-support"))]
use std::cell::RefCell;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static VISIBLE_TOOLTIP_TEXT_FOR_TEST: RefCell<Option<SharedString>> = const { RefCell::new(None) };
}

/// Bumped on every mouse-down (see [`dismiss_tooltips_on_mouse_down`]); a
/// visible tooltip bubble compares against the epoch it was built at and
/// renders empty once the epoch moves on, so clicks always hide tooltips.
#[derive(Default)]
pub struct TooltipDismissEpoch(u64);

impl gpui::Global for TooltipDismissEpoch {}

/// True while a popover / context menu is open. The overlay's anchor stays
/// hovered after the opening click, so its tooltip would re-show painted on
/// top of the open surface; bubbles render empty while this is set.
#[derive(Default)]
pub struct TooltipOverlaySuppression(bool);

impl gpui::Global for TooltipOverlaySuppression {}

pub fn set_tooltips_suppressed_by_overlay(open: bool, cx: &mut App) {
    if tooltips_suppressed_by_overlay(cx) != open {
        cx.set_global(TooltipOverlaySuppression(open));
    }
}

pub fn tooltips_suppressed_by_overlay(cx: &App) -> bool {
    cx.try_global::<TooltipOverlaySuppression>()
        .is_some_and(|state| state.0)
}

pub fn current_tooltip_dismiss_epoch(cx: &App) -> u64 {
    cx.try_global::<TooltipDismissEpoch>()
        .map(|epoch| epoch.0)
        .unwrap_or(0)
}

/// Hides every visible gpui-managed tooltip bubble. Registered on window
/// roots via `capture_any_mouse_down` so it runs for clicks anywhere.
pub fn dismiss_tooltips_on_mouse_down(cx: &mut App) {
    dismiss_tooltips(cx);
}

/// Retracts existing bubbles when a keyboard action opens an overlay too.
pub fn dismiss_tooltips(cx: &mut App) {
    let next = current_tooltip_dismiss_epoch(cx).wrapping_add(1);
    cx.set_global(TooltipDismissEpoch(next));
}

pub trait GitCometTooltipExt: gpui::StatefulInteractiveElement + Sized {
    fn gitcomet_tooltip(self, theme: AppTheme, text: SharedString) -> Self {
        self.gitcomet_tooltip_keyed(theme, text, Vec::new())
    }

    /// A tooltip naming the control and its keyboard shortcuts, each drawn
    /// as keycaps after the label; alternatives (`["F2", "Shift+F7"]`) are
    /// separated by a slash. Keys within one shortcut are joined by `+`.
    fn gitcomet_tooltip_keyed(
        self,
        theme: AppTheme,
        text: SharedString,
        shortcuts: Vec<SharedString>,
    ) -> Self {
        let shortcuts: std::rc::Rc<[SharedString]> = shortcuts.into();
        self.tooltip(move |_window, cx| {
            let epoch = current_tooltip_dismiss_epoch(cx);
            AnyView::from(cx.new(|cx| {
                let epoch_observer = cx.observe_global::<TooltipDismissEpoch>(|_, cx| cx.notify());
                let overlay_observer =
                    cx.observe_global::<TooltipOverlaySuppression>(|_, cx| cx.notify());
                TooltipBubbleView {
                    theme,
                    text: text.clone(),
                    shortcuts: shortcuts.clone(),
                    epoch,
                    _epoch_observer: epoch_observer,
                    _overlay_observer: overlay_observer,
                }
            }))
        })
    }
}

impl<T: gpui::StatefulInteractiveElement> GitCometTooltipExt for T {}

struct TooltipBubbleView {
    theme: AppTheme,
    text: SharedString,
    shortcuts: std::rc::Rc<[SharedString]>,
    /// Dismiss epoch at build time; a later epoch means a click happened
    /// while this bubble was up, so it must disappear.
    epoch: u64,
    _epoch_observer: gpui::Subscription,
    _overlay_observer: gpui::Subscription,
}

impl Render for TooltipBubbleView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        if current_tooltip_dismiss_epoch(cx) != self.epoch {
            return div();
        }
        if tooltips_suppressed_by_overlay(cx) {
            return div();
        }

        // Tests read a keyed tooltip as "Label (A / B)".
        #[cfg(any(test, feature = "test-support"))]
        VISIBLE_TOOLTIP_TEXT_FOR_TEST.with(|value| {
            let text = if self.shortcuts.is_empty() {
                self.text.clone()
            } else {
                format!("{} ({})", self.text, self.shortcuts.join(" / ")).into()
            };
            value.replace(Some(text));
        });

        // Offset from the cursor hotspot, scaled so the bubble clears a
        // larger pointer.
        let scale = UiScale::current(cx);
        let max_width =
            (window.viewport_size().width - scale.px(TOOLTIP_CURSOR_OFFSET_X_PX)).max(px(0.0));
        let bubble = tooltip_surface(self.theme, scale)
            .debug_selector(|| "tooltip_bubble".to_owned())
            .max_w(max_width)
            .flex()
            .flex_wrap()
            .items_center()
            .gap(scale.px(6.0))
            .child(div().min_w_0().child(self.text.clone()))
            .children(
                self.shortcuts
                    .iter()
                    .enumerate()
                    .flat_map(|(ix, shortcut)| {
                        let fg = self.theme.colors.tooltip.foreground;
                        let separator = (ix > 0).then(|| {
                            div()
                                .text_color(crate::theme::with_alpha(fg, 0.6))
                                .child("/")
                                .into_any_element()
                        });
                        separator.into_iter().chain(std::iter::once(
                            crate::components::shortcut_keys_compact(shortcut, fg, scale)
                                .into_any_element(),
                        ))
                    }),
            );
        div()
            .max_w(window.viewport_size().width)
            .pl(scale.px(TOOLTIP_CURSOR_OFFSET_X_PX))
            .pt(scale.px(TOOLTIP_CURSOR_OFFSET_Y_PX))
            .child(with_tooltip_entrance(
                bubble,
                ("tooltip_bubble_enter", self.epoch),
                self.theme,
                scale,
                cx,
            ))
    }
}

#[cfg(any(test, feature = "test-support"))]
pub fn clear_visible_tooltip_text_for_test() {
    VISIBLE_TOOLTIP_TEXT_FOR_TEST.with(|value| {
        value.replace(None);
    });
}

#[cfg(any(test, feature = "test-support"))]
pub fn tooltip_text_for_test() -> Option<SharedString> {
    VISIBLE_TOOLTIP_TEXT_FOR_TEST.with(|value| value.borrow().clone())
}
