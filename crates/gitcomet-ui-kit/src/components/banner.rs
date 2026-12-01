//! Inline status banner with semantic tone, icon, optional action, and optional
//! dismiss control.

use crate::icons::svg_icon;
use crate::theme::{
    AppTheme, StatusColorSet, WCAG_AA_TEXT, composite_over, contrast_ratio, readable_on, with_alpha,
};
use crate::ui_scale::UiScale;
use gpui::prelude::*;
use gpui::{AnyElement, Div, FontWeight, Rgba, SharedString, div, px};

/// Semantic tone for a [`Banner`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BannerTone {
    Info,
    Success,
    Warning,
    Danger,
}

impl BannerTone {
    fn status_colors(self, theme: AppTheme) -> StatusColorSet {
        match self {
            Self::Info => theme.colors.status.info,
            Self::Success => theme.colors.status.success,
            Self::Warning => theme.colors.status.warning,
            Self::Danger => theme.colors.status.danger,
        }
    }

    fn default_icon(self) -> &'static str {
        match self {
            Self::Info => "icons/circle_alert.svg",
            Self::Success => "icons/circle_check.svg",
            Self::Warning => "icons/warning.svg",
            Self::Danger => "icons/shield_alert.svg",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BannerColors {
    pub background: Rgba,
    pub border: Rgba,
    pub accent: Rgba,
    pub text: Rgba,
}

pub(crate) fn resolve_banner_colors(theme: AppTheme, status: StatusColorSet) -> BannerColors {
    let background = with_alpha(status.foreground, if theme.is_dark { 0.14 } else { 0.10 });
    let border = with_alpha(status.foreground, if theme.is_dark { 0.34 } else { 0.28 });

    let surfaces = [
        theme.colors.surface.canvas,
        theme.colors.surface.chrome,
        theme.colors.surface.panel,
        theme.colors.surface.raised,
    ];
    let mut accent = status.foreground;
    let mut text = theme.colors.foreground.primary;
    for surface in surfaces {
        let effective_bg = composite_over(surface, background);
        if contrast_ratio(accent, effective_bg) < WCAG_AA_TEXT {
            accent = readable_on(accent, effective_bg, WCAG_AA_TEXT);
        }
        if contrast_ratio(text, effective_bg) < WCAG_AA_TEXT {
            text = readable_on(text, effective_bg, WCAG_AA_TEXT);
        }
    }

    BannerColors {
        background,
        border,
        accent,
        text,
    }
}

pub(crate) fn resolve_banner_tone_colors(theme: AppTheme, tone: BannerTone) -> BannerColors {
    resolve_banner_colors(theme, tone.status_colors(theme))
}

enum BannerSource {
    Tone(BannerTone),
    Status(StatusColorSet),
}

pub struct Banner {
    source: BannerSource,
    icon: Option<SharedString>,
    title: Option<SharedString>,
    message: SharedString,
    action: Option<AnyElement>,
    dismiss: Option<AnyElement>,
}

impl Banner {
    pub fn new(tone: BannerTone, message: impl Into<SharedString>) -> Self {
        Self {
            source: BannerSource::Tone(tone),
            icon: Some(tone.default_icon().into()),
            title: None,
            message: message.into(),
            action: None,
            dismiss: None,
        }
    }

    pub fn from_status(status: StatusColorSet, message: impl Into<SharedString>) -> Self {
        Self {
            source: BannerSource::Status(status),
            icon: Some("icons/circle_alert.svg".into()),
            title: None,
            message: message.into(),
            action: None,
            dismiss: None,
        }
    }

    pub fn icon(mut self, icon: impl Into<SharedString>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn without_icon(mut self) -> Self {
        self.icon = None;
        self
    }

    pub fn title(mut self, title: impl Into<SharedString>) -> Self {
        self.title = Some(title.into());
        self
    }

    pub fn action(mut self, action: impl IntoElement) -> Self {
        self.action = Some(action.into_any_element());
        self
    }

    pub fn dismiss(mut self, dismiss: impl IntoElement) -> Self {
        self.dismiss = Some(dismiss.into_any_element());
        self
    }

    pub fn render(self, theme: AppTheme, scale: impl Into<UiScale>) -> Div {
        let scale = scale.into().with_appearance(theme.metrics);
        let colors = match self.source {
            BannerSource::Tone(tone) => resolve_banner_tone_colors(theme, tone),
            BannerSource::Status(status) => resolve_banner_colors(theme, status),
        };

        let body = div()
            .flex_1()
            .min_w(px(0.0))
            .flex()
            .flex_col()
            .gap(scale.px(2.0))
            .when_some(self.title, |el, title| {
                el.child(
                    div()
                        .text_size(scale.ui_text(13.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.text)
                        .child(title),
                )
            })
            .child(
                div()
                    .text_size(scale.ui_text(13.0))
                    .text_color(colors.text)
                    .child(self.message),
            );

        div()
            .w_full()
            .flex()
            .items_center()
            .gap(scale.px(8.0))
            .px(scale.px(10.0))
            .py(scale.px(8.0))
            .rounded(scale.px(theme.radii.control))
            .rounded_smoothing_ios()
            .bg(colors.background)
            .border_1()
            .border_color(colors.border)
            .when_some(self.icon, |el, icon| {
                el.child(svg_icon(icon, colors.accent, scale.px(15.0)))
            })
            .child(body)
            .when_some(self.action, |el, action| el.child(action))
            .when_some(self.dismiss, |el, dismiss| el.child(dismiss))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_supports_all_tones_and_optional_slots() {
        let theme = AppTheme::gitcomet_dark();
        let scale = UiScale::from_percent(100);
        for tone in [
            BannerTone::Info,
            BannerTone::Success,
            BannerTone::Warning,
            BannerTone::Danger,
        ] {
            let _ = Banner::new(tone, "Status message")
                .title("Heads up")
                .action(div().child("Retry"))
                .dismiss(div().child("Dismiss"))
                .render(theme, scale);
        }
    }
}
