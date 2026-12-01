//! Multi-layer physical elevation shadows and specular top highlights.
//!
//! Surfaces sit on a 4-tier depth scale (`Control` → `Floating` → `Popover` →
//! `Modal` / `WindowCsd`). Every elevated interior surface combines contact and
//! ambient drop shadows with a 1px inset top specular edge (`stroke.highlight`)
//! so raised surfaces read cleanly in both dark and light themes.

use crate::theme::{AppTheme, with_alpha};
use gpui::{BoxShadow, point, px};

/// Semantic elevation tiers for raised and floating surfaces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElevationLevel {
    /// Compact raised controls: solid/accent buttons, active pills, active tabs, keycaps.
    Control,
    /// Lightweight floating chrome: toasts, tooltips, floating search bars, inline cards.
    Floating,
    /// Anchored menus, popovers, pickers, and collapsed sidebar overlays.
    Popover,
    /// Scrim-backed modal dialogs, command palette, and interstitial cards.
    Modal,
    /// Floating client-side decorated window frames (omits top inset highlight so
    /// it does not compete with the title bar).
    WindowCsd,
}

/// Crisp 1px inset top specular rim painted using the theme's `stroke.highlight`
/// token, shifted downward by `border_px` so a surrounding border does not
/// occlude it (`gpui` paints inset shadows before borders).
pub fn specular_top_highlight_inset(theme: AppTheme, border_px: f32) -> BoxShadow {
    BoxShadow {
        color: theme.colors.stroke.highlight.into(),
        offset: point(px(0.0), px(border_px + 1.0)),
        blur_radius: px(0.0),
        spread_radius: px(0.0),
        inset: true,
    }
}

/// Crisp 1px inset top specular rim for borderless surfaces (`border_px = 0.0`).
pub fn specular_top_highlight(theme: AppTheme) -> BoxShadow {
    specular_top_highlight_inset(theme, 0.0)
}

/// Shadow stack for `level` tuned to `theme`'s appearance and `colors.shadow`.
pub fn elevation_shadows(theme: AppTheme, level: ElevationLevel) -> Vec<BoxShadow> {
    let shadow = |offset_y: f32, blur: f32, spread: f32, dark_alpha: f32, light_alpha: f32| {
        let alpha = if theme.is_dark {
            dark_alpha
        } else {
            light_alpha
        };
        BoxShadow {
            color: with_alpha(theme.colors.shadow, alpha).into(),
            offset: point(px(0.0), px(offset_y)),
            blur_radius: px(blur),
            spread_radius: px(spread),
            inset: false,
        }
    };

    match level {
        ElevationLevel::Control => vec![
            shadow(1.0, 2.0, 0.0, 0.28, 0.10),
            specular_top_highlight(theme),
        ],
        ElevationLevel::Floating => vec![
            shadow(2.0, 6.0, -1.0, 0.32, 0.10),
            shadow(8.0, 20.0, -4.0, 0.38, 0.12),
            specular_top_highlight_inset(theme, 1.0),
        ],
        ElevationLevel::Popover => vec![
            shadow(4.0, 10.0, -2.0, 0.38, 0.12),
            shadow(14.0, 32.0, -6.0, 0.48, 0.16),
            specular_top_highlight_inset(theme, 1.0),
        ],
        ElevationLevel::Modal => vec![
            shadow(8.0, 20.0, -4.0, 0.45, 0.14),
            shadow(24.0, 56.0, -12.0, 0.62, 0.22),
            specular_top_highlight_inset(theme, 1.0),
        ],
        // Sized to decay cleanly inside `CLIENT_SIDE_DECORATION_INSET_PX` (10px)
        // on all four edges under GPUI's 3-sigma Gaussian shadow cutoff.
        ElevationLevel::WindowCsd => vec![
            shadow(1.5, 2.5, 0.0, 0.38, 0.14),
            shadow(2.0, 3.0, -1.0, 0.42, 0.16),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elevation_tiers_build_expected_layers_and_specular_rim() {
        for theme in [AppTheme::gitcomet_dark(), AppTheme::gitcomet_light()] {
            let rim = specular_top_highlight(theme);
            assert!(rim.inset);
            assert_eq!(rim.offset, point(px(0.0), px(1.0)));
            assert_eq!(rim.blur_radius, px(0.0));
            assert_eq!(rim.spread_radius, px(0.0));
            assert_eq!(rim.color, theme.colors.stroke.highlight.into());

            let bordered_rim = specular_top_highlight_inset(theme, 1.0);
            assert!(bordered_rim.inset);
            assert_eq!(bordered_rim.offset, point(px(0.0), px(2.0)));
            assert_eq!(bordered_rim.blur_radius, px(0.0));
            assert_eq!(bordered_rim.spread_radius, px(0.0));
            assert_eq!(bordered_rim.color, theme.colors.stroke.highlight.into());

            let control = elevation_shadows(theme, ElevationLevel::Control);
            assert_eq!(control.len(), 2);
            assert!(!control[0].inset);
            assert!(control[1].inset);
            assert_eq!(control[1].offset, point(px(0.0), px(1.0)));

            for level in [
                ElevationLevel::Floating,
                ElevationLevel::Popover,
                ElevationLevel::Modal,
            ] {
                let stack = elevation_shadows(theme, level);
                assert_eq!(stack.len(), 3, "{level:?}");
                assert!(!stack[0].inset && !stack[1].inset);
                assert!(stack[2].inset);
                assert_eq!(
                    stack[2].offset,
                    point(px(0.0), px(2.0)),
                    "{level:?} must shift specular rim inside its 1px border"
                );
            }

            let window_csd = elevation_shadows(theme, ElevationLevel::WindowCsd);
            assert_eq!(window_csd.len(), 2);
            assert!(window_csd.iter().all(|layer| !layer.inset));
        }
    }

    #[test]
    fn window_csd_shadows_stay_compact_inside_csd_inset() {
        let inset = crate::window_chrome::CLIENT_SIDE_DECORATION_INSET_PX;
        for theme in [AppTheme::gitcomet_dark(), AppTheme::gitcomet_light()] {
            let modal = elevation_shadows(theme, ElevationLevel::Modal);
            let window_csd = elevation_shadows(theme, ElevationLevel::WindowCsd);
            assert_eq!(window_csd.len(), 2);

            assert_eq!(window_csd[0].offset, point(px(0.0), px(1.5)));
            assert_eq!(window_csd[0].blur_radius, px(2.5));
            assert_eq!(window_csd[0].spread_radius, px(0.0));

            assert_eq!(window_csd[1].offset, point(px(0.0), px(2.0)));
            assert_eq!(window_csd[1].blur_radius, px(3.0));
            assert_eq!(window_csd[1].spread_radius, px(-1.0));

            for layer in &window_csd {
                let offset_x: f32 = layer.offset.x.into();
                let offset_y: f32 = layer.offset.y.into();
                let blur: f32 = layer.blur_radius.into();
                let spread: f32 = layer.spread_radius.into();
                let modal_ambient_blur: f32 = modal[1].blur_radius.into();
                assert!(
                    blur < modal_ambient_blur,
                    "WindowCsd blur {blur} must not reuse Modal's {modal_ambient_blur}px blur"
                );
                let horizontal_reach = offset_x.abs() + spread + 3.0 * blur;
                let vertical_reach = offset_y.abs() + spread + 3.0 * blur;
                assert!(
                    horizontal_reach <= inset,
                    "WindowCsd 3-sigma horizontal reach ({horizontal_reach}) exceeds {inset}px CSD inset"
                );
                assert!(
                    vertical_reach <= inset,
                    "WindowCsd 3-sigma vertical reach ({vertical_reach}) exceeds {inset}px CSD inset"
                );
            }
        }
    }

    #[test]
    fn dark_theme_shadows_have_stronger_alpha_than_light_theme() {
        let dark = AppTheme::gitcomet_dark();
        let light = AppTheme::gitcomet_light();
        for level in [
            ElevationLevel::Control,
            ElevationLevel::Floating,
            ElevationLevel::Popover,
            ElevationLevel::Modal,
            ElevationLevel::WindowCsd,
        ] {
            let dark_drop =
                crate::test_support::solid_color(&elevation_shadows(dark, level)[0].color)
                    .expect("solid shadow color");
            let light_drop =
                crate::test_support::solid_color(&elevation_shadows(light, level)[0].color)
                    .expect("solid shadow color");
            assert!(
                dark_drop.alpha > light_drop.alpha,
                "{level:?}: dark alpha {} should exceed light alpha {}",
                dark_drop.alpha,
                light_drop.alpha
            );
        }
    }
}
