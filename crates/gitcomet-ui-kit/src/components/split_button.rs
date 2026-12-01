use crate::theme::AppTheme;
use crate::ui_scale::UiScale;
use gpui::prelude::*;
use gpui::{AnyElement, Div, IntoElement, div, px};

use super::{control_height, split_button_divider_height};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplitButtonStyle {
    Filled,
    /// Primary solid accent CTA split button. Both halves should use
    /// `ButtonStyle::Accent` so enabled, hover, pressed, and disabled fills
    /// stay cohesive across the seam.
    Accent,
    /// No fill and no outline at rest — the pair reads as two plain toolbar
    /// buttons, held together only by the divider between them, and lights up
    /// with the standard hover overlay.
    Borderless,
}

/// The neutral frame shared by Commit and single primary actions.
pub fn filled_action_frame(theme: AppTheme, scale: UiScale) -> Div {
    div()
        .flex()
        .items_center()
        .h(control_height(scale))
        .rounded(scale.px(theme.radii.control))
        .rounded_smoothing_ios()
        .bg(gpui::rgba(0x00000000))
        .border_1()
        .border_color(filled_action_frame_border(theme))
}

pub(super) fn filled_action_frame_border(theme: AppTheme) -> gpui::Rgba {
    with_alpha(
        theme.colors.foreground.secondary,
        if theme.is_dark { 0.34 } else { 0.26 },
    )
}

pub struct SplitButton {
    left: AnyElement,
    right: AnyElement,
    style: SplitButtonStyle,
    disabled: bool,
}

impl SplitButton {
    /// Construct both segments through Button's shared interaction and callback
    /// handling. Only the menu segment needs anchor bounds.
    pub fn action_menu<V: 'static>(
        main: super::Button,
        menu: super::Button,
        theme: AppTheme,
        cx: &mut gpui::Context<V>,
        action: impl Fn(&mut V, &gpui::ClickEvent, &mut gpui::Window, &mut gpui::Context<V>) + 'static,
        open_menu: impl Fn(
            &mut V,
            &gpui::ClickEvent,
            gpui::Bounds<gpui::Pixels>,
            &mut gpui::Window,
            &mut gpui::Context<V>,
        ) + 'static,
    ) -> Self {
        Self::from_buttons(
            main,
            menu,
            cx,
            |button, cx| button.on_click(theme, cx, action),
            |button, cx| button.on_click_with_bounds(theme, cx, open_menu),
        )
    }

    /// Keep segment geometry shared when callers add per-segment tooltips or
    /// other content around their Button handlers.
    pub fn from_buttons<V: 'static, A: IntoElement, M: IntoElement>(
        main: super::Button,
        menu: super::Button,
        cx: &mut gpui::Context<V>,
        render_main: impl FnOnce(super::Button, &mut gpui::Context<V>) -> A,
        render_menu: impl FnOnce(super::Button, &mut gpui::Context<V>) -> M,
    ) -> Self {
        Self::new(
            render_main(main.rounded_left().no_hover_border().no_shadow(), cx),
            render_menu(menu.rounded_right().no_hover_border().no_shadow(), cx),
        )
    }

    pub fn new(left: impl IntoElement, right: impl IntoElement) -> Self {
        Self {
            left: left.into_any_element(),
            right: right.into_any_element(),
            style: SplitButtonStyle::Filled,
            disabled: false,
        }
    }

    pub fn style(mut self, style: SplitButtonStyle) -> Self {
        self.style = style;
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn render(self, theme: AppTheme, ui_scale: impl Into<UiScale>) -> Div {
        let ui_scale = ui_scale.into().with_appearance(theme.metrics);
        let borderless = self.style == SplitButtonStyle::Borderless;
        let accent = self.style == SplitButtonStyle::Accent;
        let bg = match self.style {
            SplitButtonStyle::Filled => theme.colors.surface.raised,
            SplitButtonStyle::Accent | SplitButtonStyle::Borderless => gpui::rgba(0x00000000),
        };
        // Without a frame around it the divider is the only thing left holding
        // the pair together, so it stays — just quieter than a real border.
        let divider_color = if borderless {
            with_alpha(
                theme.colors.foreground.secondary,
                if theme.is_dark { 0.24 } else { 0.18 },
            )
        } else {
            filled_action_frame_border(theme)
        };
        // Composite the accent seam over `accent.solid` (and dim uniformly when
        // disabled) so it never blends translucent `on_solid` over transparent
        // `0x00000000` into a dark slit.
        let accent_seam_color = {
            let base = crate::theme::composite_over(
                theme.colors.accent.solid,
                with_alpha(theme.colors.accent.on_solid, 0.24),
            );
            if self.disabled {
                let interaction = super::InteractionStyle::accent(theme).dim_when_disabled(true);
                interaction.color(base, super::InteractionState::default().disabled(true))
            } else {
                base
            }
        };

        let control_radius = ui_scale.px(theme.radii.control);
        let inner = div()
            .flex()
            .items_center()
            .h_full()
            .w_full()
            .rounded(control_radius)
            .rounded_smoothing_ios()
            .bg(bg)
            .overflow_hidden()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .flex()
                    .items_center()
                    .child(self.left),
            )
            // A short centered tick separating the two halves cleanly without
            // stacking a full-height rule against the outer frame. For Accent,
            // paint a subtle seam border on the right half so enabled and
            // disabled fills stay continuous with zero transparent gap.
            .when(!accent, |el| {
                el.child(
                    div()
                        .h(split_button_divider_height(ui_scale))
                        .w(px(1.0))
                        .bg(divider_color),
                )
            })
            .child(
                div()
                    .h_full()
                    .flex()
                    .items_center()
                    .when(accent, |el| el.border_l_1().border_color(accent_seam_color))
                    .child(self.right),
            );

        let outer = div()
            .flex()
            .items_center()
            .h(control_height(ui_scale))
            .rounded(control_radius)
            .rounded_smoothing_ios()
            .bg(gpui::rgba(0x00000000));
        if borderless {
            // The inner buttons carry their own hover states; a hover fill out
            // here would light the whole pair up when only one half is under
            // the cursor.
            outer.child(inner)
        } else if accent {
            outer
                .when(!self.disabled, |el| {
                    el.shadow(crate::elevation::elevation_shadows(
                        theme,
                        crate::elevation::ElevationLevel::Control,
                    ))
                })
                .child(inner)
        } else {
            // Single outer frame; the inner halves suppress hover borders so
            // hovering a half never produces double-nested borders.
            filled_action_frame(theme, ui_scale).child(inner)
        }
    }
}

use crate::theme::with_alpha;
