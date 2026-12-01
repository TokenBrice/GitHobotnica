//! Semantic badges (`Badge`) with OKLCH-lifted WCAG AA text contrast and
//! compact monospace reference chips (`MonoChip`).

use crate::font_preferences::{EDITOR_MONOSPACE_FONT_FAMILY, tabular_numerals_features};
use crate::icons::svg_icon;
use crate::theme::{
    AppTheme, StatusColorSet, WCAG_AA_TEXT, composite_over, contrast_ratio, readable_on, with_alpha,
};
use crate::ui_scale::UiScale;
use gpui::prelude::*;
use gpui::{Div, FontWeight, Rgba, SharedString, div, px};
use rustc_hash::FxHashMap;
use std::cell::RefCell;

const BADGE_COLOR_CACHE_LIMIT: usize = 256;

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct BadgeColorCacheKey {
    is_dark: bool,
    is_neutral: bool,
    tint: [u32; 4],
    base_fg: [u32; 4],
    surfaces: [[u32; 4]; 4],
}

fn rgba_bits(color: Rgba) -> [u32; 4] {
    [
        color.red.to_bits(),
        color.green.to_bits(),
        color.blue.to_bits(),
        color.alpha.to_bits(),
    ]
}

thread_local! {
    static BADGE_COLOR_CACHE: RefCell<FxHashMap<BadgeColorCacheKey, BadgeColors>> =
        RefCell::new(FxHashMap::default());
}

/// Semantic tone for a [`Badge`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum BadgeTone {
    #[default]
    Neutral,
    Accent,
    Info,
    Success,
    Warning,
    Danger,
    Custom(Rgba),
}

/// Resolved resting fill, border, and WCAG-readable foreground for a badge.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct BadgeColors {
    pub background: Rgba,
    pub border: Rgba,
    pub foreground: Rgba,
}

pub(crate) fn resolve_badge_colors(theme: AppTheme, tone: BadgeTone) -> BadgeColors {
    let tint = match tone {
        BadgeTone::Neutral => theme.colors.foreground.secondary,
        BadgeTone::Accent => theme.colors.accent.foreground,
        BadgeTone::Info => theme.colors.status.info.foreground,
        BadgeTone::Success => theme.colors.status.success.foreground,
        BadgeTone::Warning => theme.colors.status.warning.foreground,
        BadgeTone::Danger => theme.colors.status.danger.foreground,
        BadgeTone::Custom(color) => color,
    };

    let is_neutral = matches!(tone, BadgeTone::Neutral);
    let base_fg = if is_neutral {
        theme.colors.foreground.primary
    } else {
        tint
    };
    let surfaces = [
        theme.colors.surface.canvas,
        theme.colors.surface.chrome,
        theme.colors.surface.panel,
        theme.colors.surface.raised,
    ];
    let cache_key = BadgeColorCacheKey {
        is_dark: theme.is_dark,
        is_neutral,
        tint: rgba_bits(tint),
        base_fg: rgba_bits(base_fg),
        surfaces: surfaces.map(rgba_bits),
    };
    if let Some(cached) = BADGE_COLOR_CACHE.with(|cache| cache.borrow().get(&cache_key).copied()) {
        return cached;
    }

    let (bg_alpha, border_alpha) = if is_neutral {
        if theme.is_dark {
            (0.14, 0.24)
        } else {
            (0.10, 0.22)
        }
    } else if theme.is_dark {
        (0.16, 0.34)
    } else {
        (0.12, 0.28)
    };

    let background = with_alpha(tint, bg_alpha);
    let border = with_alpha(tint, border_alpha);

    // Lift text luminance against the worst-case (closest-contrast) host
    // surface so the badge meets WCAG AA on canvas, chrome, panel, and raised cards.
    let mut foreground = base_fg;
    for surface in surfaces {
        let effective_bg = composite_over(surface, background);
        if contrast_ratio(foreground, effective_bg) < WCAG_AA_TEXT {
            foreground = readable_on(foreground, effective_bg, WCAG_AA_TEXT);
        }
    }

    let resolved = BadgeColors {
        background,
        border,
        foreground,
    };
    BADGE_COLOR_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= BADGE_COLOR_CACHE_LIMIT {
            cache.clear();
        }
        cache.insert(cache_key, resolved);
    });
    resolved
}

/// Semantic tinted pill/capsule with guaranteed WCAG AA label contrast.
pub struct Badge {
    label: SharedString,
    tone: BadgeTone,
    icon: Option<SharedString>,
    tabular_nums: bool,
}

impl Badge {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            tone: BadgeTone::Neutral,
            icon: None,
            tabular_nums: false,
        }
    }

    pub fn status(label: impl Into<SharedString>, status: StatusColorSet) -> Self {
        Self::new(label).tone(BadgeTone::Custom(status.foreground))
    }

    pub fn tone(mut self, tone: BadgeTone) -> Self {
        self.tone = tone;
        self
    }

    pub fn icon(mut self, icon: impl Into<SharedString>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn tabular_nums(mut self) -> Self {
        self.tabular_nums = true;
        self
    }

    pub fn render(self, theme: AppTheme, scale: impl Into<UiScale>) -> Div {
        let scale = scale.into().with_appearance(theme.metrics);
        let colors = resolve_badge_colors(theme, self.tone);

        let mut badge = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(scale.px(4.0))
            .h(scale.px(20.0))
            .px(scale.px(7.0))
            .rounded(px(theme.radii.pill))
            .bg(colors.background)
            .border_1()
            .border_color(colors.border)
            .text_size(scale.ui_text(11.0))
            .font_weight(FontWeight::MEDIUM)
            .text_color(colors.foreground)
            .whitespace_nowrap()
            .when_some(self.icon, |el, icon| {
                el.child(svg_icon(icon, colors.foreground, scale.px(12.0)))
            })
            .child(self.label);
        if self.tabular_nums {
            badge.style().text.font_features = Some(tabular_numerals_features(false));
        }
        badge
    }
}

/// Compact monospace chip for Git refs, SHAs, branch names, and inline code.
pub struct MonoChip {
    label: SharedString,
    icon: Option<SharedString>,
    tint: Option<Rgba>,
}

impl MonoChip {
    pub fn new(label: impl Into<SharedString>) -> Self {
        Self {
            label: label.into(),
            icon: None,
            tint: None,
        }
    }

    pub fn icon(mut self, icon: impl Into<SharedString>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn tint(mut self, color: Rgba) -> Self {
        self.tint = Some(color);
        self
    }

    pub fn render(self, theme: AppTheme, scale: impl Into<UiScale>) -> Div {
        let scale = scale.into().with_appearance(theme.metrics);
        let (bg, border, fg) = if let Some(tint) = self.tint {
            let colors = resolve_badge_colors(theme, BadgeTone::Custom(tint));
            (colors.background, colors.border, colors.foreground)
        } else {
            (
                theme.colors.surface.raised,
                theme.colors.stroke.hairline,
                theme.colors.foreground.primary,
            )
        };

        let mut chip = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(scale.px(4.0))
            .h(scale.px(20.0))
            .px(scale.px(6.0))
            .rounded(scale.px(theme.radii.row))
            .rounded_smoothing_ios()
            .bg(bg)
            .border_1()
            .border_color(border)
            .font_family(EDITOR_MONOSPACE_FONT_FAMILY)
            .text_size(scale.ui_text(12.0))
            .text_color(fg)
            .whitespace_nowrap()
            .when_some(self.icon, |el, icon| {
                el.child(svg_icon(icon, fg, scale.px(12.0)))
            })
            .child(self.label);
        chip.style().text.font_features = Some(tabular_numerals_features(false));
        chip
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_and_mono_chip_render_with_expected_styling() {
        let theme = AppTheme::gitcomet_dark();
        let scale = UiScale::from_percent(100);

        let mut badge = Badge::new("Open")
            .tone(BadgeTone::Success)
            .tabular_nums()
            .render(theme, scale);
        assert_eq!(
            badge.style().text.font_features,
            Some(tabular_numerals_features(false))
        );

        let mut chip = MonoChip::new("main")
            .icon("icons/git_branch.svg")
            .render(theme, scale);
        assert_eq!(
            chip.style().text.font_features,
            Some(tabular_numerals_features(false))
        );
    }

    #[test]
    fn resolve_badge_colors_memoizes_and_stays_bounded() {
        let theme = AppTheme::gitcomet_dark();
        BADGE_COLOR_CACHE.with(|cache| cache.borrow_mut().clear());

        let first = resolve_badge_colors(theme, BadgeTone::Info);
        let second = resolve_badge_colors(theme, BadgeTone::Info);
        assert_eq!(first, second);
        let len = BADGE_COLOR_CACHE.with(|cache| cache.borrow().len());
        assert_eq!(len, 1);

        // Exceeding BADGE_COLOR_CACHE_LIMIT clears and stays bounded.
        for i in 0..(BADGE_COLOR_CACHE_LIMIT + 16) {
            let r = ((i * 7) % 256) as u8;
            let g = ((i * 13) % 256) as u8;
            let b = ((i * 29) % 256) as u8;
            let color =
                gpui::rgba(((r as u32) << 24) | ((g as u32) << 16) | ((b as u32) << 8) | 0xff);
            let _ = resolve_badge_colors(theme, BadgeTone::Custom(color));
        }
        let len = BADGE_COLOR_CACHE.with(|cache| cache.borrow().len());
        assert!(
            len <= BADGE_COLOR_CACHE_LIMIT,
            "badge color cache grew to {len} > {BADGE_COLOR_CACHE_LIMIT}"
        );
    }
}
