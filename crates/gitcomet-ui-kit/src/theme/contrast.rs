//! WCAG 2.x contrast: relative luminance, contrast ratios, and nudging a
//! foreground until it reads on a background.

use gpui::Rgba;
use palette::{IntoColor, LinSrgb, Oklch, Srgb};

/// Normal-size text under WCAG 2.x AA.
pub const WCAG_AA_TEXT: f32 = 4.5;

/// WCAG 2.x relative luminance of an opaque sRGB color (alpha is ignored).
pub fn relative_luminance(color: Rgba) -> f32 {
    fn linear_channel(channel: f32) -> f32 {
        if channel <= 0.04045 {
            channel / 12.92
        } else {
            ((channel + 0.055) / 1.055).powf(2.4)
        }
    }

    0.2126 * linear_channel(color.red)
        + 0.7152 * linear_channel(color.green)
        + 0.0722 * linear_channel(color.blue)
}

/// WCAG 2.x contrast ratio between two opaque colors, from 1 to 21.
pub fn contrast_ratio(a: Rgba, b: Rgba) -> f32 {
    let a = relative_luminance(a);
    let b = relative_luminance(b);
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// `fg`, or the nearest color of its hue and chroma that reaches `min_ratio`
/// against `bg`.
///
/// Only OKLCH lightness moves, away from `bg`'s luminance, so an accent keeps
/// its identity while it brightens on a dark surface or deepens on a light
/// one. A color that cannot get there even at the end of that range (a ratio
/// above what pure white or black would give) comes back as white or black,
/// whichever contrasts more. Alpha is kept as is.
pub fn readable_on(fg: Rgba, bg: Rgba, min_ratio: f32) -> Rgba {
    if contrast_ratio(fg, bg) >= min_ratio {
        return fg;
    }
    let lch: Oklch = Srgb::new(fg.red, fg.green, fg.blue)
        .into_linear::<f32>()
        .into_color();
    let lighten_first = relative_luminance(fg) >= relative_luminance(bg);
    for lighten in [lighten_first, !lighten_first] {
        let end = if lighten { 1.0 } else { 0.0 };
        if contrast_ratio(with_lightness(lch, end, fg.alpha), bg) < min_ratio {
            continue;
        }
        // Contrast grows monotonically as lightness moves away from `bg`, so
        // bisect for the smallest move that is enough.
        let (mut near, mut far) = (lch.l, end);
        for _ in 0..24 {
            let mid = (near + far) * 0.5;
            if contrast_ratio(with_lightness(lch, mid, fg.alpha), bg) >= min_ratio {
                far = mid;
            } else {
                near = mid;
            }
        }
        return with_lightness(lch, far, fg.alpha);
    }

    let white = Rgba::new(1.0, 1.0, 1.0, fg.alpha);
    let black = Rgba::new(0.0, 0.0, 0.0, fg.alpha);
    if contrast_ratio(white, bg) >= contrast_ratio(black, bg) {
        white
    } else {
        black
    }
}

/// `lch` at `lightness`, back in (gamut-clamped) sRGB.
fn with_lightness(lch: Oklch, lightness: f32, alpha: f32) -> Rgba {
    let linear: LinSrgb = Oklch::new(lightness, lch.chroma, lch.hue).into_color();
    let srgb = Srgb::<f32>::from_linear(LinSrgb::new(
        linear.red.clamp(0.0, 1.0),
        linear.green.clamp(0.0, 1.0),
        linear.blue.clamp(0.0, 1.0),
    ));
    Rgba::new(srgb.red, srgb.green, srgb.blue, alpha)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(rgb: u32) -> Rgba {
        gpui::rgb(rgb)
    }

    fn hue_of(color: Rgba) -> f32 {
        let lch: Oklch = Srgb::new(color.red, color.green, color.blue)
            .into_linear::<f32>()
            .into_color();
        lch.hue.into_positive_degrees()
    }

    #[test]
    fn contrast_ratio_spans_one_to_twenty_one() {
        assert!((contrast_ratio(hex(0xffffff), hex(0x000000)) - 21.0).abs() < 0.01);
        assert!((contrast_ratio(hex(0x777777), hex(0x777777)) - 1.0).abs() < 1e-6);
        // Symmetric.
        let (a, b) = (hex(0x38bdf8), hex(0x0c0d10));
        assert_eq!(contrast_ratio(a, b), contrast_ratio(b, a));
    }

    #[test]
    fn readable_colors_come_back_unchanged() {
        let amber = hex(0xf59e0b);
        assert_eq!(readable_on(amber, hex(0x0c0d10), WCAG_AA_TEXT), amber);
    }

    #[test]
    fn black_on_a_dark_surface_lightens_to_aa() {
        let bg = hex(0x12141a);
        let fixed = readable_on(hex(0x000000), bg, WCAG_AA_TEXT);
        assert!(contrast_ratio(fixed, bg) >= WCAG_AA_TEXT);
        assert!(relative_luminance(fixed) > relative_luminance(bg));
    }

    #[test]
    fn a_pastel_on_a_light_surface_deepens_to_aa_and_keeps_its_hue() {
        let (pastel, bg) = (hex(0xfef2c0), hex(0xffffff));
        let fixed = readable_on(pastel, bg, WCAG_AA_TEXT);
        let ratio = contrast_ratio(fixed, bg);
        assert!(ratio >= WCAG_AA_TEXT, "ratio {ratio}");
        // The smallest move: barely past the threshold, not all the way to black.
        assert!(ratio < WCAG_AA_TEXT + 0.1, "ratio {ratio}");
        assert!((hue_of(fixed) - hue_of(pastel)).abs() < 12.0);
    }

    #[test]
    fn purple_reads_on_both_appearances() {
        let purple = hex(0x8957e5);
        for bg in [hex(0x0c0d10), hex(0x181b23), hex(0xffffff), hex(0xf6f4ef)] {
            let fixed = readable_on(purple, bg, WCAG_AA_TEXT);
            let ratio = contrast_ratio(fixed, bg);
            assert!(ratio >= WCAG_AA_TEXT, "{bg:?}: ratio {ratio}");
            assert!((hue_of(fixed) - hue_of(purple)).abs() < 12.0, "{bg:?}");
        }
    }

    #[test]
    fn an_unreachable_ratio_falls_back_to_the_stronger_of_white_and_black() {
        let bg = hex(0x808080);
        let fixed = readable_on(hex(0x8957e5), bg, 21.0);
        assert_eq!(fixed, Rgba::new(0.0, 0.0, 0.0, 1.0));
    }

    #[test]
    fn alpha_survives_the_adjustment() {
        let mut fg = hex(0x222222);
        fg.alpha = 0.5;
        assert_eq!(readable_on(fg, hex(0x0c0d10), WCAG_AA_TEXT).alpha, 0.5);
    }
}
