//! Pieces every GitHub view draws the same way.

use crate::api::CheckOutcome;
use gitcomet_extension_api::{MarkdownTextStyle, MarkdownView, WindowHost};
use gitcomet_ui_kit::components::{TextInput, TextInputOptions};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Div, Entity, Rgba, SharedString, Svg, div, px, rgb, svg,
};
use gitcomet_ui_kit::theme::AppTheme;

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
pub const ICON_DOT: &str = icon_path!("dot");
pub const ICON_MERGED: &str = "icons/git_merge.svg";

/// The extension's icons, as the registrar serves them.
pub const ASSETS: [(&str, &[u8]); 7] = [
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
    ("icons/dot.svg", include_bytes!("../assets/icons/dot.svg")),
];

/// GitHub's merged purple; themes have no colour for it.
pub fn merged_color() -> Rgba {
    rgb(0x8957e5)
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
        ("MERGED", _) => (ICON_MERGED, merged_color(), "Merged"),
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
        (ICON_ISSUE_CLOSED, merged_color(), "Closed")
    }
}

pub fn check_look(theme: AppTheme, outcome: CheckOutcome) -> (&'static str, Rgba, &'static str) {
    let status = theme.colors.status;
    match outcome {
        CheckOutcome::Passed => (
            "icons/circle_check.svg",
            status.success.foreground,
            "Checks passed",
        ),
        CheckOutcome::Failed => (
            "icons/circle_alert.svg",
            status.danger.foreground,
            "Checks failed",
        ),
        CheckOutcome::Pending => (ICON_DOT, status.warning.foreground, "Checks running"),
        CheckOutcome::Skipped => (ICON_DOT, theme.colors.foreground.secondary, "Skipped"),
    }
}

pub fn checks_icon(theme: AppTheme, outcome: CheckOutcome, size: f32) -> Svg {
    let (path, color, _) = check_look(theme, outcome);
    icon(path, color, size)
}

/// A review decision as a small coloured word.
pub fn review_decision(theme: AppTheme, decision: &str) -> Option<AnyElement> {
    let status = theme.colors.status;
    let (label, color) = match decision {
        "APPROVED" => ("Approved", status.success.foreground),
        "CHANGES_REQUESTED" => ("Changes requested", status.danger.foreground),
        "REVIEW_REQUIRED" => ("Review required", status.warning.foreground),
        _ => return None,
    };
    Some(div().text_color(color).child(label).into_any_element())
}

pub fn pill(theme: AppTheme, label: impl Into<SharedString>, color: Rgba) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .px_2()
        .py_0p5()
        .rounded(px(theme.radii.pill))
        .border_1()
        .border_color(color)
        .text_color(color)
        .text_size(theme.ui_text(11.0))
        .child(label.into())
}

/// A label in its own colour, as GitHub draws it.
pub fn label_pill(theme: AppTheme, name: &str, hex: &str) -> Div {
    let color = crate::util::hex_color(hex).map_or(theme.colors.foreground.secondary, rgb);
    pill(theme, name.to_string(), color)
}

pub fn card(theme: AppTheme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(px(theme.radii.panel))
        .border_1()
        .border_color(theme.colors.stroke.subtle)
        .bg(theme.colors.surface.raised)
}

pub fn muted(theme: AppTheme, text: impl Into<SharedString>) -> Div {
    div()
        .text_size(theme.ui_text(11.0))
        .text_color(theme.colors.foreground.secondary)
        .child(text.into())
}

pub fn error_text(theme: AppTheme, text: impl Into<SharedString>) -> Div {
    div()
        .text_size(theme.ui_text(12.0))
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

pub fn text_input(placeholder: &str, multiline: bool, cx: &mut App) -> Entity<TextInput> {
    let options = TextInputOptions {
        placeholder: placeholder.to_string().into(),
        multiline,
        soft_wrap: multiline,
        min_lines: if multiline { 4 } else { 1 },
        ..TextInputOptions::default()
    };
    cx.new(|cx| TextInput::new_inert(options, cx))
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
                .text_size(theme.ui_text(11.0))
                .text_color(theme.colors.foreground.secondary)
                .child(label),
        )
        .child(input.clone())
}
