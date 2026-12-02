//! Pieces every GitHub view draws the same way.

use crate::api::{Actor, CheckOutcome, login};
use gitcomet_extension_api::{MarkdownTextStyle, MarkdownView, WindowHost};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Badge, BadgeTone, Button, ButtonStyle, MonoChip, TextInput, TextInputOptions,
    author_avatar_with_image, secondary_shortcut, shortcut_keys_compact,
};
use gitcomet_ui_kit::font_preferences::ui_tabular_font_features;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, ClickEvent, Div, ElementId, Entity, FontWeight, Pixels, Rgba, ScrollHandle,
    SharedString, Svg, Window, div, px, rgb, svg,
};
use gitcomet_ui_kit::smooth_scroll::{SmoothScrollAxis, SmoothScrollElement};
use gitcomet_ui_kit::theme::{AppTheme, WCAG_AA_TEXT, composite_over, readable_on, with_alpha};
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::{Scrollbar, ScrollbarAxis, restrict_scroll_to_vertical_axis};
use std::cell::RefCell;
use std::collections::HashMap;

pub use crate::actions::style::ICON_ACTIONS;

macro_rules! icon_path {
    ($name:literal) => {
        concat!("extensions/dev.githobotnica.github/icons/", $name, ".svg")
    };
}

pub const ICON_PULL: &str = icon_path!("pull");
pub const ICON_PULL_CLOSED: &str = icon_path!("pull_closed");
pub const ICON_PULL_DRAFT: &str = icon_path!("pull_draft");
pub const ICON_ISSUE: &str = icon_path!("issue");
pub const ICON_ISSUE_CLOSED: &str = icon_path!("issue_closed");
pub const ICON_COMMENT: &str = icon_path!("comment");
/// Still served for other views; checks have glyphs of their own now.
#[allow(dead_code)]
pub const ICON_DOT: &str = icon_path!("dot");
pub const ICON_MERGED: &str = icon_path!("pull_merged");
pub const ICON_CHECK_SKIPPED: &str = icon_path!("check_skipped");
/// The host's spinner glyph: running checks, still or turning.
pub const ICON_SPINNER: &str = "icons/spinner.svg";
pub const ICON_SEARCH: &str = "icons/zoom.svg";
const ICON_ALERT: &str = "icons/circle_alert.svg";

/// The extension's icons, as the registrar serves them.
pub const ASSETS: [(&str, &[u8]); 10] = [
    ("icons/pull.svg", include_bytes!("../assets/icons/pull.svg")),
    (
        "icons/pull_closed.svg",
        include_bytes!("../assets/icons/pull_closed.svg"),
    ),
    (
        "icons/pull_draft.svg",
        include_bytes!("../assets/icons/pull_draft.svg"),
    ),
    (
        "icons/pull_merged.svg",
        include_bytes!("../assets/icons/pull_merged.svg"),
    ),
    (
        "icons/issue.svg",
        include_bytes!("../assets/icons/issue.svg"),
    ),
    (
        "icons/issue_closed.svg",
        include_bytes!("../assets/icons/issue_closed.svg"),
    ),
    (
        "icons/comment.svg",
        include_bytes!("../assets/icons/comment.svg"),
    ),
    (
        "icons/check_skipped.svg",
        include_bytes!("../assets/icons/check_skipped.svg"),
    ),
    ("icons/dot.svg", include_bytes!("../assets/icons/dot.svg")),
    (
        "icons/actions.svg",
        include_bytes!("../assets/icons/actions.svg"),
    ),
];

/// Tallest a multiline field grows before it scrolls inside its border, so
/// a long body never pushes a dialog's buttons off screen.
const MULTILINE_MAX_HEIGHT: f32 = 180.0;

/// GitHub's dark-theme merged purple; themes have no colour for it. Prefer
/// [`merged_color_for`], which also reads on light themes.
pub fn merged_color() -> Rgba {
    rgb(0xa371f7)
}

/// GitHub's merged purple for `theme`, lifted to WCAG AA on its surfaces.
pub fn merged_color_for(theme: AppTheme) -> Rgba {
    let base = if theme.is_dark {
        merged_color()
    } else {
        rgb(0x8250df)
    };
    readable_text(theme, base, with_alpha(base, 0.0))
}

/// Data a view loads in the background.
pub enum Load<T> {
    Idle,
    Loading,
    Ready(T),
    Failed(SharedString),
}

impl<T> Load<T> {
    pub fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(value) => Some(value),
            _ => None,
        }
    }
}

pub fn icon(path: impl Into<SharedString>, color: Rgba, size: f32) -> Svg {
    svg()
        .path(path)
        .size(px(size))
        .flex_none()
        .text_color(color)
}

/// A pull request's icon, colour and word for its state.
pub fn pull_state(theme: AppTheme, state: &str, draft: bool) -> (&'static str, Rgba, &'static str) {
    match (state, draft) {
        ("MERGED", _) => (ICON_MERGED, merged_color_for(theme), "Merged"),
        ("CLOSED", _) => (
            ICON_PULL_CLOSED,
            theme.colors.status.danger.foreground,
            "Closed",
        ),
        (_, true) => (ICON_PULL_DRAFT, theme.colors.foreground.secondary, "Draft"),
        _ => (ICON_PULL, theme.colors.status.success.foreground, "Open"),
    }
}

pub fn issue_state(theme: AppTheme, state: &str) -> (&'static str, Rgba, &'static str) {
    if state == "OPEN" {
        (ICON_ISSUE, theme.colors.status.success.foreground, "Open")
    } else {
        (ICON_ISSUE_CLOSED, merged_color_for(theme), "Closed")
    }
}

/// Each outcome has its own glyph, so running and skipped checks differ
/// without colour.
pub fn check_look(theme: AppTheme, outcome: CheckOutcome) -> (&'static str, Rgba, &'static str) {
    let status = theme.colors.status;
    match outcome {
        CheckOutcome::Passed => (
            "icons/circle_check.svg",
            status.success.foreground,
            "Checks passed",
        ),
        CheckOutcome::Failed => (ICON_ALERT, status.danger.foreground, "Checks failed"),
        CheckOutcome::Pending => (ICON_SPINNER, status.warning.foreground, "Checks running"),
        CheckOutcome::Skipped => (
            ICON_CHECK_SKIPPED,
            theme.colors.foreground.secondary,
            "Skipped",
        ),
    }
}

pub fn checks_icon(theme: AppTheme, outcome: CheckOutcome, size: f32) -> Svg {
    let (path, color, _) = check_look(theme, outcome);
    icon(path, color, size)
}

/// [`checks_icon`], turning while checks run; `id` keys the animation.
pub fn checks_indicator(
    id: impl Into<ElementId>,
    theme: AppTheme,
    outcome: CheckOutcome,
    size: f32,
) -> AnyElement {
    match outcome {
        CheckOutcome::Pending => {
            let (_, color, _) = check_look(theme, outcome);
            div()
                .flex_none()
                .child(gitcomet_ui_kit::icons::svg_spinner(id, color, px(size)))
                .into_any_element()
        }
        _ => checks_icon(theme, outcome, size).into_any_element(),
    }
}

/// A review decision as a small coloured word.
#[allow(dead_code)]
pub fn review_decision(theme: AppTheme, decision: &str) -> Option<AnyElement> {
    let (label, color) = decision_look(theme, decision)?;
    Some(div().text_color(color).child(label).into_any_element())
}

/// A review decision as a compact tinted badge, for dense rows.
pub fn review_badge(theme: AppTheme, scale: UiScale, decision: &str) -> Option<Div> {
    let (label, color) = decision_look(theme, decision)?;
    let short = match label {
        "Changes requested" => "Changes",
        "Review required" => "Review",
        other => other,
    };
    Some(
        Badge::new(short)
            .tone(BadgeTone::Custom(color))
            .render(theme, scale),
    )
}

fn decision_look(theme: AppTheme, decision: &str) -> Option<(&'static str, Rgba)> {
    let status = theme.colors.status;
    Some(match decision {
        "APPROVED" => ("Approved", status.success.foreground),
        "CHANGES_REQUESTED" => ("Changes requested", status.danger.foreground),
        "REVIEW_REQUIRED" => ("Review required", status.warning.foreground),
        _ => return None,
    })
}

/// A tinted pill powered by the shared `Badge` component with cached WCAG AA
/// contrast lifting.
pub fn pill(theme: AppTheme, scale: UiScale, label: impl Into<SharedString>, color: Rgba) -> Div {
    Badge::new(label)
        .tone(BadgeTone::Custom(color))
        .render(theme, scale)
}

/// A label in its own colour, as GitHub draws it: legible for any colour,
/// from `#000000` on a dark theme to `#fef2c0` on a light one.
pub fn label_pill(theme: AppTheme, scale: UiScale, name: &str, hex: &str) -> Div {
    let color = crate::util::hex_color(hex).map_or(theme.colors.foreground.secondary, rgb);
    Badge::new(name.to_string())
        .tone(BadgeTone::Custom(color))
        .render(theme, scale)
}

/// Circular author avatar backed by `WindowHost::avatar_image` with seamless
/// fallback to deterministic initials.
pub fn actor_avatar(
    window: &WindowHost,
    theme: AppTheme,
    diameter: Pixels,
    actor: &Option<Actor>,
    cx: &App,
) -> Div {
    avatar_for_login(
        window,
        theme,
        diameter,
        login(actor),
        actor.as_ref().and_then(|actor| actor.avatar_url.as_deref()),
        cx,
    )
}

/// Circular avatar for an explicit `name` and optional `avatar_url`.
pub fn avatar_for_login(
    window: &WindowHost,
    theme: AppTheme,
    diameter: Pixels,
    name: &str,
    avatar_url: Option<&str>,
    cx: &App,
) -> Div {
    let image = avatar_url
        .filter(|url| !url.is_empty())
        .and_then(|url| window.avatar_image(url, cx));
    author_avatar_with_image(theme, diameter, name, image)
}

/// Platform-native compact keycap hint for Secondary+Enter (`Cmd+Enter` on macOS,
/// `Ctrl+Enter` on Linux/Windows).
pub fn secondary_enter_hint(theme: AppTheme, scale: UiScale) -> Div {
    shortcut_keys_compact(
        &secondary_shortcut("Enter"),
        theme.colors.foreground.secondary,
        scale,
    )
}

/// A `div` configured with OpenType tabular numerals (`tnum`).
pub fn tabular_div() -> Div {
    div().font_features(ui_tabular_font_features())
}

/// Dedicated subtle card header band composited opaquely over `surface.raised`
/// so translucent overlays never bleed through.
pub fn card_header_band(theme: AppTheme) -> Div {
    let bg = composite_over(
        theme.colors.surface.raised,
        with_alpha(theme.colors.surface.panel, 0.5),
    );
    div()
        .bg(bg)
        .border_b_1()
        .border_color(theme.colors.stroke.hairline)
}

/// Fill and border alphas of a tinted pill.
#[cfg(test)]
fn tint_alphas(theme: AppTheme) -> (f32, f32) {
    if theme.is_dark {
        (0.16, 0.45)
    } else {
        (0.12, 0.35)
    }
}

thread_local! {
    /// `readable_on` bisects in OKLCH; rows repaint at display rate.
    static READABLE: RefCell<HashMap<[u32; 5], Rgba>> = RefCell::new(HashMap::new());
}

fn pack(color: Rgba) -> u32 {
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u32;
    channel(color.red) << 24
        | channel(color.green) << 16
        | channel(color.blue) << 8
        | channel(color.alpha)
}

/// `color` as text on `fill`, reaching WCAG AA over each surface a pill or
/// icon is drawn on: the canvas, raised cards, and a selected row.
fn readable_text(theme: AppTheme, color: Rgba, fill: Rgba) -> Rgba {
    let canvas = theme.colors.surface.canvas;
    let surfaces = [
        canvas,
        theme.colors.surface.raised,
        composite_over(canvas, theme.colors.interaction.selected_background),
    ];
    let key = [
        pack(color),
        pack(fill),
        pack(surfaces[0]),
        pack(surfaces[1]),
        pack(surfaces[2]),
    ];
    if let Some(found) = READABLE.with(|cache| cache.borrow().get(&key).copied()) {
        return found;
    }
    // Every surface of a theme sits on the same side of mid-grey, so each
    // pass only moves the text further from all of them.
    let readable = surfaces.iter().fold(color, |text, surface| {
        readable_on(text, composite_over(*surface, fill), WCAG_AA_TEXT)
    });
    READABLE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() > 512 {
            cache.clear();
        }
        cache.insert(key, readable);
    });
    readable
}

pub fn card(theme: AppTheme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(px(theme.radii.panel))
        .rounded_smoothing_ios()
        .border_1()
        .border_color(theme.colors.stroke.hairline)
        .bg(theme.colors.surface.raised)
}

pub fn muted(theme: AppTheme, text: impl Into<SharedString>) -> Div {
    div()
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .text_color(theme.colors.foreground.secondary)
        .child(text.into())
}

pub fn error_text(theme: AppTheme, text: impl Into<SharedString>) -> Div {
    div()
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .text_color(theme.colors.status.danger.foreground)
        .child(text.into())
}

/// A message centred in an empty area.
pub fn empty(theme: AppTheme, text: impl Into<SharedString>) -> Div {
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .text_color(theme.colors.foreground.secondary)
        .child(text.into())
}

/// A vertically scrolling area filling its parent, with the kit's scrollbar
/// and a gutter so content never runs under the thumb.
pub fn scrollable(
    id: impl Into<SharedString>,
    scroll: &ScrollHandle,
    theme: AppTheme,
    content: impl IntoElement,
) -> Div {
    let id: SharedString = id.into();
    let smooth_content = SmoothScrollElement::new(
        ElementId::from(SharedString::from(format!("{id}-smooth"))),
        SmoothScrollAxis::Vertical,
        scroll.clone(),
        content,
    );
    let surface = div()
        .id(ElementId::from(id.clone()))
        .size_full()
        .min_w(px(0.0))
        .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
        .overflow_y_scroll()
        .track_scroll(scroll)
        .child(smooth_content);
    div()
        .relative()
        .size_full()
        .min_h(px(0.0))
        .child(restrict_scroll_to_vertical_axis(surface))
        .child(
            Scrollbar::new(
                ElementId::from(SharedString::from(format!("{id}-scrollbar"))),
                scroll.clone(),
            )
            .render(theme),
        )
}

/// What a view shows while no GitHub account is signed in.
pub fn signed_out_card(
    theme: AppTheme,
    scale: UiScale,
    on_check: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_settings: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    let secondary = theme.colors.foreground.secondary;
    card(theme)
        .max_w(scale.px(440.0))
        .gap_3()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(icon(ICON_PULL, secondary, scale.scale_f32(16.0)))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_size(theme.ui_text(TypeScale::TITLE))
                        .child("Sign in to GitHub"),
                ),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .text_size(theme.ui_text(TypeScale::BODY_SM))
                .text_color(secondary)
                .child("Run")
                .child(MonoChip::new("gh auth login").render(theme, scale))
                .child("in a terminal, or set GH_TOKEN, then check again."),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .child(
                    Button::new("gh-signed-out-check", "Check again")
                        .style(ButtonStyle::Accent)
                        .on_click_handler(theme, scale, on_check),
                )
                .child(
                    Button::new("gh-signed-out-settings", "Open GitHub Settings").on_click_handler(
                        theme,
                        scale,
                        on_settings,
                    ),
                ),
        )
}

/// A failed load, centred, with a way to try again.
pub fn error_state(
    theme: AppTheme,
    scale: UiScale,
    message: impl Into<SharedString>,
    on_retry: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Div {
    div()
        .size_full()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2()
        .p_4()
        .child(icon(
            ICON_ALERT,
            theme.colors.status.danger.foreground,
            scale.scale_f32(20.0),
        ))
        .child(
            error_text(theme, message)
                .max_w(scale.px(440.0))
                .text_center(),
        )
        .child(Button::new("gh-error-retry", "Retry").on_click_handler(theme, scale, on_retry))
}

/// A read-only markdown view of `source` in the interface's text size.
pub fn markdown(window: &WindowHost, source: &str, cx: &mut App) -> Option<MarkdownView> {
    let view = window.create_markdown_view(cx).ok()?;
    view.set_text_style(MarkdownTextStyle::Interface, cx);
    let source = if source.trim().is_empty() {
        "*No description provided.*".to_string()
    } else {
        source.to_string()
    };
    view.set_source(source, cx);
    Some(view)
}

/// A form field. A multiline one scrolls past [`MULTILINE_MAX_HEIGHT`] and
/// submits its form on Ctrl+Enter (Cmd+Enter on macOS).
pub fn text_input(placeholder: &str, multiline: bool, cx: &mut App) -> Entity<TextInput> {
    let options = TextInputOptions {
        placeholder: placeholder.to_string().into(),
        multiline,
        soft_wrap: multiline,
        min_lines: if multiline { 4 } else { 1 },
        ..TextInputOptions::default()
    };
    cx.new(|cx| {
        let mut input = TextInput::new_inert(options, cx);
        if multiline {
            input.set_scrollable(ScrollHandle::new(), MULTILINE_MAX_HEIGHT, cx);
            input.set_submit_on_secondary_enter(true, cx);
        }
        input
    })
}

pub fn input_text(input: &Entity<TextInput>, cx: &App) -> String {
    input.read(cx).text().trim().to_string()
}

pub fn set_input(input: &Entity<TextInput>, text: impl Into<SharedString>, cx: &mut App) {
    let text = text.into();
    input.update(cx, |input, cx| input.set_text(text, cx));
}

/// A labelled form field.
pub fn field(theme: AppTheme, label: &'static str, input: &Entity<TextInput>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(theme.colors.foreground.secondary)
                .child(label),
        )
        .child(input.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcomet_ui_kit::theme::contrast_ratio;

    fn themes() -> [AppTheme; 2] {
        [
            AppTheme::from_key(gitcomet_ui_kit::theme::DEFAULT_DARK_THEME_KEY)
                .expect("the dark theme is embedded"),
            AppTheme::gitcomet_light(),
        ]
    }

    #[test]
    fn label_text_reads_at_aa_for_extreme_colours() {
        for theme in themes() {
            let (fill, _) = tint_alphas(theme);
            for hex in [0x000000, 0xfef2c0, 0xededed, 0xffffff, 0x0e8a16, 0xd73a4a] {
                let color = rgb(hex);
                let background = with_alpha(color, fill);
                let text = readable_text(theme, color, background);
                for surface in [theme.colors.surface.canvas, theme.colors.surface.raised] {
                    let ratio = contrast_ratio(text, composite_over(surface, background));
                    assert!(
                        ratio >= WCAG_AA_TEXT - 0.01,
                        "#{hex:06x} on dark={} reads at {ratio}",
                        theme.is_dark
                    );
                }
            }
        }
    }

    #[test]
    fn merged_purple_reads_on_both_themes() {
        for theme in themes() {
            let color = merged_color_for(theme);
            let ratio = contrast_ratio(color, theme.colors.surface.canvas);
            assert!(
                ratio >= WCAG_AA_TEXT - 0.01,
                "dark={} {ratio}",
                theme.is_dark
            );
        }
    }

    #[test]
    fn running_and_skipped_checks_have_their_own_glyphs() {
        let theme = themes()[0];
        let glyph = |outcome| check_look(theme, outcome).0;
        let glyphs = [
            glyph(CheckOutcome::Passed),
            glyph(CheckOutcome::Failed),
            glyph(CheckOutcome::Pending),
            glyph(CheckOutcome::Skipped),
        ];
        for (index, path) in glyphs.iter().enumerate() {
            assert!(!glyphs[index + 1..].contains(path), "{path} is shared");
        }
    }

    #[test]
    fn every_extension_icon_is_served() {
        for path in [
            ICON_PULL,
            ICON_PULL_CLOSED,
            ICON_PULL_DRAFT,
            ICON_MERGED,
            ICON_ISSUE,
            ICON_ISSUE_CLOSED,
            ICON_COMMENT,
            ICON_DOT,
            ICON_CHECK_SKIPPED,
            ICON_ACTIONS,
        ] {
            let local = path
                .strip_prefix(&format!("extensions/{}/", crate::EXTENSION_ID))
                .expect("extension icons live under the extension id");
            assert!(ASSETS.iter().any(|(asset, _)| *asset == local), "{path}");
        }
    }
}
