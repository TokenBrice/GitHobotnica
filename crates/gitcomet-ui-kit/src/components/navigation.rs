//! Tabs inside a bar (the repository views in the action bar) and read-only
//! selectable fields. A side panel's tabs are a
//! [`PanelHeader`](super::PanelHeader).

use super::{ControlInteractionExt, InteractionState, InteractionStyle};
use crate::theme::AppTheme;
use crate::ui_scale::UiScale;
use gpui::prelude::*;
use gpui::{AnyElement, Div, FontWeight, Rgba, SharedString, Stateful, StyleRefinement, div, px};

/// A labelled read-only value; pair it with a selectable text input
/// ([`crate::TextInputOptions::selectable`]) so the value can be copied.
pub fn selectable_field(theme: AppTheme, label: impl Into<SharedString>, value: AnyElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(theme.ui_text(14.0))
                .text_color(theme.colors.foreground.secondary)
                .child(label.into()),
        )
        .child(
            div()
                .w_full()
                .min_w(px(0.0))
                .text_size(theme.ui_text(14.0))
                .child(value),
        )
}

/// A tab in a bar of mutually exclusive views, such as the repository views
/// in the action bar: an icon and a label on the bar itself, without a fill,
/// the selected tab underlined with the accent along the bar's bottom edge.
/// As tall as the bar holding it. Attach activation with the interaction
/// kit's `on_activate` after rendering.
const BAR_TAB_INDICATOR_INSET_PX: f32 = 6.0;
const BAR_TAB_INDICATOR_HEIGHT_PX: f32 = 2.0;

pub struct BarTab {
    id: SharedString,
    label: Option<SharedString>,
    icon: Option<SharedString>,
    end_icon: Option<SharedString>,
    selected: bool,
    open: bool,
    show_underline: bool,
}

impl BarTab {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: None,
            icon: None,
            end_icon: None,
            selected: false,
            open: false,
            show_underline: true,
        }
    }

    /// Left out where the bar shows icons only; the caller names the tab in
    /// a tooltip then.
    pub fn label(mut self, label: impl Into<SharedString>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn icon(mut self, icon: impl Into<SharedString>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    /// A trailing icon, such as the chevron of a tab that opens a menu.
    pub fn end_icon(mut self, icon: impl Into<SharedString>) -> Self {
        self.end_icon = Some(icon.into());
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// The tab's menu is showing.
    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    /// Suppress the tab's own bottom indicator when hosted inside a
    /// [`BarTabStrip`], which draws the single sliding indicator instead.
    pub fn without_underline(mut self) -> Self {
        self.show_underline = false;
        self
    }

    /// The selected tab's label is primary and its icon takes the accent;
    /// the others are secondary until hovered.
    fn colors(&self, theme: AppTheme) -> (Rgba, Rgba) {
        if self.selected {
            (
                theme.colors.foreground.primary,
                theme.colors.accent.foreground,
            )
        } else {
            (
                theme.colors.foreground.secondary,
                theme.colors.foreground.secondary,
            )
        }
    }

    /// Debug selectors `{id}_icon`, `{id}_label` and `{id}_underline` name
    /// the parts.
    pub fn render(self, theme: AppTheme, scale: UiScale) -> Stateful<Div> {
        let (text, icon_color) = self.colors(theme);
        let primary = theme.colors.foreground.primary;
        let id = self.id.clone();
        let selector = id.to_string();
        let icon = |path: SharedString, part: &str| {
            let selector = format!("{id}_{part}");
            gpui::svg()
                .path(path)
                .size(scale.px(14.0))
                .flex_none()
                .text_color(icon_color)
                .debug_selector(move || selector)
        };
        let mut tab = div()
            .id(self.id.clone())
            .debug_selector(move || selector)
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .h_full()
            .gap(scale.px(6.0))
            .px(scale.px(theme.metrics.ramp(9.0, 13.0)))
            .text_size(theme.ui_text(12.0))
            .text_color(text)
            .when(self.selected, |tab| tab.font_weight(FontWeight::MEDIUM))
            .control_interaction(
                InteractionStyle::new(theme)
                    .selection_outline(false)
                    .hover(StyleRefinement::default().text_color(primary))
                    .pressed(StyleRefinement::default().text_color(primary)),
                InteractionState::default().open(self.open),
            );
        if let Some(path) = self.icon {
            tab = tab.child(icon(path, "icon"));
        }
        if let Some(label) = self.label {
            let selector = format!("{id}_label");
            tab = tab.child(
                div()
                    .debug_selector(move || selector)
                    .whitespace_nowrap()
                    .child(label),
            );
        }
        if let Some(path) = self.end_icon {
            tab = tab.child(icon(path, "end_icon"));
        }
        if self.selected && self.show_underline {
            let selector = format!("{id}_underline");
            let inset = scale.px(BAR_TAB_INDICATOR_INSET_PX);
            tab = tab.child(
                div()
                    .debug_selector(move || selector)
                    .absolute()
                    .left(inset)
                    .right(inset)
                    .bottom_0()
                    .h(scale.px(BAR_TAB_INDICATOR_HEIGHT_PX))
                    .rounded_t(px(2.0))
                    .bg(theme.colors.accent.foreground),
            );
        }
        tab
    }
}

/// Horizontal strip of [`BarTab`]s sharing a single spring-sliding bottom
/// accent indicator (`motion::spring_snappy`). Snaps instantaneously when
/// motion is disabled.
pub struct BarTabStrip {
    id: SharedString,
    tabs: Vec<(bool, AnyElement)>,
    gap: gpui::Pixels,
}

impl BarTabStrip {
    pub fn new(id: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            tabs: Vec::new(),
            gap: px(0.0),
        }
    }

    pub fn gap(mut self, gap: gpui::Pixels) -> Self {
        self.gap = gap;
        self
    }

    pub fn tab(mut self, selected: bool, tab: impl IntoElement) -> Self {
        self.tabs.push((selected, tab.into_any_element()));
        self
    }

    pub fn render(self, theme: AppTheme, scale: UiScale) -> Div {
        let selected_index = self.tabs.iter().position(|(selected, _)| *selected);
        let items = self.tabs.into_iter().map(|(_, tab)| tab).collect();
        let indicator_selector = format!("{}_indicator", self.id);
        let strip_selector = self.id.clone();
        let row_id = SharedString::from(format!("{}_tabs", self.id));
        let inset_max = scale.px(BAR_TAB_INDICATOR_INSET_PX);
        let indicator_height = scale.px(BAR_TAB_INDICATOR_HEIGHT_PX);
        let accent = theme.colors.accent.foreground;

        div()
            .debug_selector(move || strip_selector.to_string())
            .flex()
            .items_center()
            .h_full()
            .child(super::sliding_indicator::SlidingIndicatorRow::new(
                row_id,
                items,
                selected_index,
                self.gap,
                false,
                move |bounds| {
                    let inset = (bounds.size.width * 0.25).min(inset_max);
                    let width = (bounds.size.width - inset * 2.0).max(px(0.0));
                    div()
                        .w(bounds.size.width)
                        .h(bounds.size.height)
                        .relative()
                        .child(
                            div()
                                .debug_selector(move || indicator_selector)
                                .absolute()
                                .left(inset)
                                .bottom_0()
                                .w(width)
                                .h(indicator_height)
                                .rounded_t(px(2.0))
                                .bg(accent),
                        )
                        .into_any_element()
                },
            ))
    }
}

#[cfg(test)]
mod bar_tab_tests {
    use super::*;

    struct Bar {
        theme: AppTheme,
    }

    impl gpui::Render for Bar {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let scale = UiScale::from_percent(100);
            div()
                .flex()
                .items_center()
                .h(px(40.0))
                .child(
                    BarTab::new("bar_on")
                        .icon("icons/history.svg")
                        .label("History")
                        .selected(true)
                        .render(self.theme, scale),
                )
                .child(
                    BarTab::new("bar_off")
                        .icon("icons/history.svg")
                        .render(self.theme, scale),
                )
                .child(
                    BarTab::new("bar_menu")
                        .label("More")
                        .end_icon("icons/chevron_down.svg")
                        .render(self.theme, scale),
                )
        }
    }

    /// Bar tabs fill their bar's height; the selected one alone carries the
    /// underline, along the bottom edge, and a tab without a label shows its
    /// icon only.
    #[gpui::test]
    fn bar_tabs_fill_the_bar_and_underline_the_selected_tab(cx: &mut gpui::TestAppContext) {
        let theme = AppTheme::gitcomet_dark();
        let (_view, cx) = cx.add_window_view(|_, _| Bar { theme });
        crate::test_support::redraw(cx);
        let on = cx.debug_bounds("bar_on").expect("drawn");
        assert_eq!(on.size.height, px(40.0), "as tall as the bar");
        let underline = cx.debug_bounds("bar_on_underline").expect("underlined");
        assert_eq!(underline.bottom(), on.bottom());
        assert_eq!(underline.left(), on.left() + px(BAR_TAB_INDICATOR_INSET_PX));
        assert_eq!(
            underline.right(),
            on.right() - px(BAR_TAB_INDICATOR_INSET_PX)
        );
        assert!(cx.debug_bounds("bar_off_underline").is_none());
        assert!(cx.debug_bounds("bar_on_label").is_some());
        assert!(cx.debug_bounds("bar_off_icon").is_some());
        assert!(cx.debug_bounds("bar_off_label").is_none());
        assert!(cx.debug_bounds("bar_menu_end_icon").is_some());
        assert!(cx.debug_bounds("bar_menu_icon").is_none());
    }

    struct Strip {
        theme: AppTheme,
        selected: usize,
    }

    impl gpui::Render for Strip {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            let scale = UiScale::from_percent(100);
            div().flex().items_center().h(px(40.0)).child(
                BarTabStrip::new("strip")
                    .tab(
                        self.selected == 0,
                        BarTab::new("strip_0")
                            .label("Conversation")
                            .selected(self.selected == 0)
                            .without_underline()
                            .render(self.theme, scale),
                    )
                    .tab(
                        self.selected == 1,
                        BarTab::new("strip_1")
                            .label("Files")
                            .selected(self.selected == 1)
                            .without_underline()
                            .render(self.theme, scale),
                    )
                    .render(self.theme, scale),
            )
        }
    }

    #[gpui::test]
    fn bar_tab_strip_tracks_the_selected_tab_with_an_inset_indicator(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| Strip {
            theme: AppTheme::gitcomet_dark(),
            selected: 0,
        });
        crate::test_support::redraw(cx);

        let first = cx.debug_bounds("strip_0").expect("first tab");
        let indicator = cx.debug_bounds("strip_indicator").expect("indicator");
        assert_eq!(indicator.bottom(), first.bottom());
        assert_eq!(
            indicator.left(),
            first.left() + px(BAR_TAB_INDICATOR_INSET_PX)
        );
        assert_eq!(
            indicator.right(),
            first.right() - px(BAR_TAB_INDICATOR_INSET_PX)
        );

        cx.update(|_, app| {
            view.update(app, |view, cx| {
                view.selected = 1;
                cx.notify();
            });
        });
        crate::test_support::redraw(cx);

        let second = cx.debug_bounds("strip_1").expect("second tab");
        let indicator = cx.debug_bounds("strip_indicator").expect("indicator");
        assert_eq!(
            indicator.left(),
            second.left() + px(BAR_TAB_INDICATOR_INSET_PX)
        );
        assert_eq!(
            indicator.right(),
            second.right() - px(BAR_TAB_INDICATOR_INSET_PX)
        );
    }

    #[test]
    fn a_selected_bar_tab_is_primary_with_an_accent_icon() {
        let theme = AppTheme::gitcomet_light();
        let tab = BarTab::new("tab").label("Review");
        assert_eq!(
            tab.colors(theme),
            (
                theme.colors.foreground.secondary,
                theme.colors.foreground.secondary
            )
        );
        assert_eq!(
            tab.selected(true).colors(theme),
            (
                theme.colors.foreground.primary,
                theme.colors.accent.foreground
            )
        );
    }
}
