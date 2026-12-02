// `clippy.toml` bans disk and process calls; tests and benchmark fixtures are exempt.
#![cfg_attr(any(test, feature = "benchmarks"), allow(clippy::disallowed_methods))]

mod app;
mod browser_requests;
pub use browser_requests::{
    BrowserRequestClosed, BrowserRequestReceiver, BrowserRequestSender, browser_request_channel,
};
// Foundations live in the UI kit; these keep the host's `crate::` paths.
pub(crate) use gitcomet_ui_kit as kit;
pub(crate) use gitcomet_ui_kit::{
    appearance, bundled_fonts, clipboard, elevation, font_preferences, linux_gui_env, motion,
    press_gesture, smooth_scroll, text_runs, text_selection, text_selection_owner, ui_probe,
    ui_runtime, ui_scale, window_focus,
};
mod assets;
pub(crate) mod avatar_cache;
mod environment;
mod external_editor;
pub mod http;
mod launch_guard;
mod menu_labels;
#[doc(hidden)]
pub mod perf_alloc;
#[doc(hidden)]
pub mod perf_ram_guard;
mod preference_writer;
#[cfg(test)]
mod render_guards;
pub(crate) mod repo_icon_cache;
mod session_ui;
mod startup_probe;
/// The kit's themes plus live reload of the user's theme folder.
mod theme;
mod view;
#[cfg(test)]
mod window_focus_tests;
#[cfg(any(target_os = "windows", test))]
mod windows_renderer;
mod workspaces;

pub use app::{
    BrowserOpenRequest, BrowserOpenTarget, FocusedMergetoolConfig, UiLaunch, UiRunOutcome,
    run_focused_mergetool,
};
pub use app::{FocusedDiffConfig, FocusedDiffInput, run_focused_diff};
pub use assets::{BRAND_ASSETS, GitCometAssets};
pub use gitcomet_extension_api::RepositoryHandoff;
pub use launch_guard::UiLaunchError;
pub use view::StartupCrashReport;

#[cfg(feature = "benchmarks")]
#[doc(hidden)]
pub mod benchmarks {
    pub use crate::view::ImageInspectionFixture;
    pub use crate::view::MermaidPreviewFixture;
    pub use crate::view::rows::benchmarks::*;

    /// Benchmarks measure the live app: background work, timers, and
    /// animations run as they do after a real launch.
    pub fn install_live_runtime() {
        crate::ui_runtime::install(crate::ui_runtime::UiRuntime::live());
    }
}

#[cfg(test)]
mod smoke_tests;
#[cfg(test)]
mod test_support;
pub use gitcomet_ui_kit::gpui::set_native_panic_observer;
