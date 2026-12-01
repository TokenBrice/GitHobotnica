//! Accessible checkbox control with keyboard activation (`Space`/`Enter`),
//! focus ring, and smooth fill transitions.

use super::{ControlActivation, ControlInteractionExt, InteractionState, InteractionStyle};
use crate::icons::svg_icon;
use crate::theme::AppTheme;
use crate::ui_scale::UiScale;
use gpui::prelude::*;
use gpui::{Div, ElementId, FocusHandle, SharedString, Stateful, Window, div};

const BOX_SIZE_PX: f32 = 15.0;
const CHECK_ICON_PX: f32 = 11.0;

pub struct Checkbox {
    id: SharedString,
    checked: bool,
    label: Option<SharedString>,
    disabled: bool,
    focus_handle: Option<FocusHandle>,
}

impl Checkbox {
    pub fn new(id: impl Into<SharedString>, checked: bool) -> Self {
        Self {
            id: id.into(),
            checked,
            label: None,
            disabled: false,
            focus_handle: None,
        }
    }

    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    pub fn focus_handle(mut self, focus_handle: FocusHandle) -> Self {
        self.focus_handle = Some(focus_handle);
        self
    }

    pub fn render(self, theme: AppTheme, scale: impl Into<UiScale>) -> Stateful<Div> {
        let scale = scale.into().with_appearance(theme.metrics);
        let Self {
            id,
            checked,
            label,
            disabled,
            focus_handle,
        } = self;

        let interaction = InteractionStyle::new(theme).dim_when_disabled(true);
        let state = InteractionState::default().disabled(disabled);
        let color = |c| interaction.color(c, state);

        let box_bg = color(if checked {
            theme.colors.accent.solid
        } else {
            theme.colors.surface.input
        });
        let box_border = color(if checked {
            theme.colors.accent.solid
        } else {
            theme.colors.stroke.control
        });
        let check_color = color(theme.colors.accent.on_solid);
        let label_color = color(theme.colors.foreground.primary);

        let selector = id.to_string();
        let box_selector = format!("{id}_box");
        let check_box = div()
            .id((ElementId::Name(id.clone()), "box"))
            .debug_selector(move || box_selector)
            .flex_none()
            .size(scale.px(BOX_SIZE_PX))
            .flex()
            .items_center()
            .justify_center()
            .rounded(scale.px(4.0))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(box_border)
            .bg(box_bg)
            .when(crate::motion::transitions_enabled(), |el| {
                el.transitions(|t| {
                    t.bg(crate::motion::control_motion())
                        .border_color(crate::motion::control_motion())
                })
            })
            .when(checked, |el| {
                el.child(svg_icon(
                    "icons/check.svg",
                    check_color,
                    scale.px(CHECK_ICON_PX),
                ))
            });

        let mut root = div()
            .id(id)
            .debug_selector(move || selector)
            .flex()
            .items_center()
            .gap(scale.px(6.0))
            .px(scale.px(4.0))
            .py(scale.px(2.0))
            .rounded(scale.px(theme.radii.row))
            .rounded_smoothing_ios();
        if let Some(focus_handle) = focus_handle {
            let focus_handle = focus_handle.tab_stop(!disabled);
            root = root.track_focus(&focus_handle);
        } else {
            root = root.tab_index(0).tab_stop(!disabled);
        }
        root.control_interaction(interaction, state)
            .child(check_box)
            .when_some(label, |el, label| {
                el.child(
                    div()
                        .text_size(scale.ui_text(13.0))
                        .text_color(label_color)
                        .child(label),
                )
            })
    }

    pub fn on_toggle<V: 'static>(
        self,
        theme: AppTheme,
        cx: &mut gpui::Context<V>,
        f: impl Fn(&mut V, bool, &mut Window, &mut gpui::Context<V>) + 'static,
    ) -> Stateful<Div> {
        let scale = UiScale::current(cx);
        let listener = cx.listener(move |view, next: &bool, window, cx| f(view, *next, window, cx));
        self.on_toggle_handler(theme, scale, move |next, window, cx| {
            listener(&next, window, cx);
        })
    }

    pub fn on_toggle_handler(
        self,
        theme: AppTheme,
        scale: impl Into<UiScale>,
        f: impl Fn(bool, &mut Window, &mut gpui::App) + 'static,
    ) -> Stateful<Div> {
        let disabled = self.disabled;
        let next = !self.checked;
        self.render(theme, scale).on_activate(
            disabled,
            ControlActivation::ManagedFocus,
            move |_, window, cx| {
                f(next, window, cx);
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{assert_color_close, painted_control_quads, redraw, solid_color};
    use gpui::{Context, Modifiers, Render, TestAppContext};

    struct CheckboxFixture {
        theme: AppTheme,
        checked: bool,
        disabled: bool,
        toggles: usize,
    }

    impl Render for CheckboxFixture {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div().p(gpui::px(8.0)).child(
                Checkbox::new("agree", self.checked)
                    .label("Amend commit")
                    .disabled(self.disabled)
                    .on_toggle(self.theme, cx, |this, next, _, cx| {
                        this.checked = next;
                        this.toggles += 1;
                        cx.notify();
                    }),
            )
        }
    }

    #[gpui::test]
    fn checkbox_toggles_on_click_and_keyboard_activation(cx: &mut TestAppContext) {
        let theme = AppTheme::gitcomet_dark();
        let (view, cx) = cx.add_window_view(|_, _| CheckboxFixture {
            theme,
            checked: false,
            disabled: false,
            toggles: 0,
        });
        redraw(cx);

        let bounds = cx.debug_bounds("agree").expect("checkbox drawn");
        cx.simulate_click(bounds.center(), Modifiers::default());
        redraw(cx);
        cx.update(|_, app| {
            assert!(view.read(app).checked);
            assert_eq!(view.read(app).toggles, 1);
        });

        let box_fill = painted_control_quads(cx, "agree_box")
            .first()
            .and_then(|(fill, _)| solid_color(fill));
        assert_color_close(box_fill, Some(theme.colors.accent.solid));

        let press_key = |cx: &mut gpui::VisualTestContext, key: &str| {
            cx.simulate_keystrokes(key);
            cx.update(|window, app| {
                window.dispatch_event(
                    gpui::PlatformInput::KeyUp(gpui::KeyUpEvent {
                        keystroke: gpui::Keystroke::parse(key).unwrap(),
                    }),
                    app,
                );
            });
            redraw(cx);
        };

        // Space toggles while focused.
        press_key(cx, "space");
        cx.update(|_, app| {
            assert!(!view.read(app).checked);
            assert_eq!(view.read(app).toggles, 2);
        });

        // Enter also toggles while focused.
        press_key(cx, "enter");
        cx.update(|_, app| {
            assert!(view.read(app).checked);
            assert_eq!(view.read(app).toggles, 3);
        });
    }

    #[gpui::test]
    fn disabled_checkbox_ignores_clicks_and_dims_without_element_opacity(cx: &mut TestAppContext) {
        let theme = AppTheme::gitcomet_dark();
        let (view, cx) = cx.add_window_view(|_, _| CheckboxFixture {
            theme,
            checked: true,
            disabled: true,
            toggles: 0,
        });
        redraw(cx);

        let bounds = cx.debug_bounds("agree").expect("checkbox drawn");
        cx.simulate_click(bounds.center(), Modifiers::default());
        redraw(cx);
        cx.update(|_, app| {
            assert!(view.read(app).checked);
            assert_eq!(view.read(app).toggles, 0);
        });

        let mut disabled_el = Checkbox::new("c", true)
            .label("Disabled")
            .disabled(true)
            .render(theme, UiScale::from_percent(100));
        assert_eq!(disabled_el.style().opacity, None);
    }
}
