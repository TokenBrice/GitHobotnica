//! GitHobotnica: GitComet with GitHub pull requests, reviews, checks and issues.

// As GitComet does: no console window for packaged Windows builds.
#![cfg_attr(
    all(target_os = "windows", not(debug_assertions), not(test)),
    windows_subsystem = "windows"
)]

use gitcomet_core::identity::{NamedLink, ProductBranding, ProductIdentity, ProductLinks};
use rustfs_mimalloc::MiMalloc;
use std::borrow::Cow;

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const REPOSITORY: &str = "https://github.com/TokenBrice/GitHobotnica";

const BRANDING: ProductBranding = ProductBranding::new()
    .with_tagline("GitComet with GitHub built in")
    .with_default_themes("hobotnica_dark", "hobotnica_light")
    .with_app_icon_png(include_bytes!("../assets/app-icon.png"))
    .with_window_icon_png(include_bytes!("../assets/window-icon.png"))
    .with_logo_svg(include_bytes!("../assets/logo.svg"))
    .with_mark_svg(include_bytes!("../assets/mark.svg"))
    .with_splash_backdrops_png(
        include_bytes!("../assets/backdrop-dark.png"),
        include_bytes!("../assets/backdrop-light.png"),
    );

fn identity() -> ProductIdentity {
    let links = ProductLinks::new()
        .with_repository(REPOSITORY)
        .with_new_issue(concat!(
            "https://github.com/TokenBrice/GitHobotnica",
            "/issues/new"
        ))
        .with_releases(concat!(
            "https://github.com/TokenBrice/GitHobotnica",
            "/releases"
        ))
        .with_documentation(concat!(
            "https://github.com/TokenBrice/GitHobotnica",
            "/blob/githobotnica/docs"
        ))
        .with_license(NamedLink::new(
            Cow::Borrowed("AGPL-3.0"),
            Cow::Borrowed(concat!(
                "https://github.com/TokenBrice/GitHobotnica",
                "/blob/githobotnica/LICENSE-AGPL-3.0"
            )),
        ));
    ProductIdentity::builder("ГитХоботница (GitHobotnica)", "githobotnica")
        .version(env!("CARGO_PKG_VERSION"))
        .macos_bundle_id("io.github.tokenbrice.githobotnica")
        .links(links)
        .branding(BRANDING)
        .build()
        .expect("GitHobotnica's identity is valid")
}

fn main() -> ! {
    gitcomet_app::AppLaunch::new(identity())
        .about("GitComet with GitHub pull requests, reviews, checks and issues. Based on GitComet by AutoExplore Oy.")
        .extension(githobotnica_github::GitHubExtension)
        .run_cli_and_exit()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_selects_hobotnica_default_themes() {
        let branding = identity().branding();
        assert_eq!(branding.default_dark_theme_key, Some("hobotnica_dark"));
        assert_eq!(branding.default_light_theme_key, Some("hobotnica_light"));
    }
}
