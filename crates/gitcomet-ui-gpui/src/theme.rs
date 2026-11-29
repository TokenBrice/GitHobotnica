//! The UI kit's themes, plus live reload of the user's theme folder.

pub(crate) use gitcomet_ui_kit::theme::*;

use gpui::{App, Global};
use std::path::PathBuf;
use std::time::Duration;

/// Bumped when a theme file in the user's theme folder is added, edited or
/// removed. Main windows observe it and redraw with the file's new colours.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct UserThemesRevision(u64);

impl Global for UserThemesRevision {}

/// How often the folder is checked: one stat per theme file in it.
///
/// Polled rather than watched: `gitcomet-fs-watch` only wraps FSEvents, and a
/// folder of a few small files costs next to nothing to stat once a second.
const USER_THEMES_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Starts watching the user's theme folder, once per app, so an external
/// edit (a theme generator rewriting its file, say) shows in every open
/// window without a restart. Does nothing in tests, which have no folder.
pub(crate) fn watch_user_themes(cx: &mut App) {
    if cx.has_global::<UserThemesRevision>()
        || !crate::ui_runtime::current().uses_live_store_poller()
    {
        return;
    }
    if let Some(dir) = ensure_user_themes_dir_exists() {
        watch_themes_dir(cx, dir, USER_THEMES_POLL_INTERVAL);
    }
}

fn watch_themes_dir(cx: &mut App, dir: PathBuf, interval: Duration) {
    cx.set_global(UserThemesRevision::default());
    cx.spawn(async move |cx| {
        let executor = cx.background_executor().clone();
        let signature = |dir: PathBuf| executor.spawn(async move { themes_dir_signature(&dir) });
        let mut seen = signature(dir.clone()).await;
        loop {
            cx.background_executor().timer(interval).await;
            let current = signature(dir.clone()).await;
            if current == seen {
                continue;
            }
            seen = current;
            cx.update(user_themes_changed);
        }
    })
    .detach();
}

/// The theme cache revalidates itself against the folder, so all a change
/// needs is for windows to look their theme up again.
fn user_themes_changed(cx: &mut App) {
    let next = UserThemesRevision(cx.global::<UserThemesRevision>().0 + 1);
    cx.set_global(next);
    cx.refresh_windows();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn editing_a_theme_file_bumps_the_revision(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().expect("temp dir");
        let theme = dir.path().join("caelestia.json");
        std::fs::write(&theme, "{}").expect("write theme");
        cx.update(|cx| watch_themes_dir(cx, dir.path().to_path_buf(), Duration::from_secs(1)));
        let revision =
            |cx: &mut gpui::TestAppContext| cx.update(|cx| *cx.global::<UserThemesRevision>());
        cx.run_until_parked();

        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert_eq!(revision(cx), UserThemesRevision(0), "nothing changed");

        std::fs::write(&theme, r#"{"changed": true}"#).expect("rewrite theme");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(revision(cx), UserThemesRevision(1));

        std::fs::remove_file(&theme).expect("remove theme");
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        assert_eq!(revision(cx), UserThemesRevision(2));
    }

    #[gpui::test]
    fn tests_never_watch_the_users_folder(cx: &mut gpui::TestAppContext) {
        let deterministic = crate::ui_runtime::UiRuntime::deterministic();
        cx.update(|cx| {
            crate::ui_runtime::with_override(deterministic, || watch_user_themes(cx));
            assert!(!cx.has_global::<UserThemesRevision>());
        });
    }
}
