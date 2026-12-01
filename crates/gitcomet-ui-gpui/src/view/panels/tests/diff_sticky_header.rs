use super::shortcuts::{app_state_with_active_repo, apply_state};
use super::*;

fn multi_file_unified_diff() -> String {
    let mut out = String::new();
    for (path, prefix) in [("src/alpha.rs", "alpha"), ("src/beta.rs", "beta")] {
        out.push_str(&format!(
            "diff --git a/{path} b/{path}\n\
             --- a/{path}\n\
             +++ b/{path}\n\
             @@ -1,80 +1,80 @@\n"
        ));
        for i in 1..=70 {
            out.push_str(&format!(" {prefix} context line {i}\n"));
        }
        out.push_str(&format!("-{prefix} old line\n+{prefix} new line\n"));
        for i in 71..=80 {
            out.push_str(&format!(" {prefix} tail line {i}\n"));
        }
    }
    out
}

fn multi_file_commit_range_repo(
    repo_id: RepoId,
    workdir: &Path,
) -> gitcomet_state::model::RepoState {
    let target = DiffTarget::commit_range(
        CommitId("1111111111111111111111111111111111111111".into()),
        Some(CommitId("2222222222222222222222222222222222222222".into())),
        None,
    );
    let unified = multi_file_unified_diff();
    let mut repo = opening_repo_state(repo_id, workdir);
    repo.open = Loadable::Ready(());
    repo.repository_mode = Some(gitcomet_core::domain::RepositoryMode::WorkingTree);
    repo.head_branch = Loadable::Ready("main".into());
    repo.diff_state.diff_target = Some(target.clone());
    repo.diff_state.diff_state_rev = 1;
    repo.diff_state.diff_rev = 1;
    repo.diff_state.diff = Loadable::Ready(Arc::new(gitcomet_core::domain::Diff::from_unified(
        target, &unified,
    )));
    repo
}

#[gpui::test]
fn sticky_multi_file_diff_header_tracks_scrolled_file(cx: &mut gpui::TestAppContext) {
    let (store, events) = AppStore::new_test(Arc::new(TestBackend));
    let (view, cx) =
        cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));
    let repo_id = RepoId(91);
    let repo = multi_file_commit_range_repo(repo_id, Path::new("/tmp/sticky-diff-test"));

    apply_state(cx, &view, app_state_with_active_repo(repo));
    cx.update(|window, app| {
        view.update(app, |this, cx| {
            this.diff_renderer.update(cx, |pane, cx| {
                pane.hosted_decor = Some(Default::default());
                pane.set_diff_view_mode(DiffViewMode::Inline, cx);
                pane.rebuild_diff_cache(cx);
                pane.ensure_diff_visible_indices();
                cx.notify();
            });
        });
        let _ = window.draw(app);
    });
    draw_and_drain_test_window(cx);

    // Reset any initial auto-scroll to first change so we verify y = 0 first.
    cx.update(|window, app| {
        let diff_renderer = view.read(app).diff_renderer.clone();
        diff_renderer.update(app, |pane, cx| {
            let mut handle = pane.diff_scroll.0.borrow_mut();
            handle.deferred_scroll_to_item = None;
            handle.base_handle.set_offset(point(px(0.0), px(0.0)));
            cx.notify();
        });
        let _ = window.draw(app);
    });
    draw_and_drain_test_window(cx);

    // At scroll y = 0, the natural first FileHeader is already at the top; no sticky overlay.
    assert!(
        cx.debug_bounds("diff_sticky_file_header_inline").is_none(),
        "sticky file header should not appear before scrolling"
    );

    // Scroll into the first file's hunk body: sticky header should pin `src/alpha.rs`.
    cx.update(|window, app| {
        let diff_renderer = view.read(app).diff_renderer.clone();
        diff_renderer.update(app, |pane, cx| {
            let mut handle = pane.diff_scroll.0.borrow_mut();
            handle.deferred_scroll_to_item = None;
            handle.base_handle.set_offset(point(px(0.0), px(-120.0)));
            cx.notify();
        });
        let _ = window.draw(app);
    });
    draw_and_drain_test_window(cx);

    assert!(
        cx.debug_bounds("diff_sticky_file_header_inline").is_some(),
        "expected sticky file header overlay while scrolled inside first file"
    );
    assert!(
        cx.debug_bounds("diff_sticky_file_header_label_src/alpha.rs")
            .is_some(),
        "expected sticky header to track src/alpha.rs"
    );

    // Scroll past the second file's header: sticky header should switch to `src/beta.rs`.
    cx.update(|window, app| {
        let diff_renderer = view.read(app).diff_renderer.clone();
        diff_renderer.update(app, |pane, cx| {
            let second_header_src = pane.diff_file_header_src_indices[1];
            let second_visible = (0..pane.diff_visible_len())
                .find(|&ix| pane.diff_mapped_ix_for_visible_ix(ix) == Some(second_header_src))
                .expect("second file header should be visible");
            let mut handle = pane.diff_scroll.0.borrow_mut();
            handle.deferred_scroll_to_item = None;
            let item_h = handle
                .last_item_size
                .map(|s| s.item.height)
                .unwrap_or(px(30.0));
            let target_y = -(item_h * (second_visible + 5) as f32);
            handle.base_handle.set_offset(point(px(0.0), target_y));
            cx.notify();
        });
        let _ = window.draw(app);
    });
    draw_and_drain_test_window(cx);

    assert!(
        cx.debug_bounds("diff_sticky_file_header_label_src/beta.rs")
            .is_some(),
        "expected sticky header to switch to src/beta.rs after scrolling into second file"
    );
}

#[test]
fn wave4_sidebar_header_and_subject_counter_meet_wcag_aa_across_all_bundled_themes() {
    for (key, _) in gitcomet_ui_kit::theme::bundled_theme_keys() {
        let theme = AppTheme::from_key(&key).expect("bundled theme loads");
        // Sidebar section header: readable on both surface.panel and surface.chrome.
        let on_panel = crate::theme::readable_on(
            theme.colors.foreground.secondary,
            theme.colors.surface.panel,
            crate::theme::WCAG_AA_TEXT,
        );
        let header_fg = crate::theme::readable_on(
            on_panel,
            theme.colors.surface.chrome,
            crate::theme::WCAG_AA_TEXT,
        );
        assert!(
            crate::theme::contrast_ratio(header_fg, theme.colors.surface.chrome)
                >= crate::theme::WCAG_AA_TEXT,
            "sidebar header contrast below WCAG AA on surface.chrome in theme {key}"
        );
        assert!(
            crate::theme::contrast_ratio(header_fg, theme.colors.surface.panel)
                >= crate::theme::WCAG_AA_TEXT,
            "sidebar header contrast below WCAG AA on surface.panel in theme {key}"
        );

        // Commit subject-length counter colors (normal, warning, danger) on surface.canvas.
        for raw in [
            theme.colors.foreground.secondary,
            theme.colors.status.warning.foreground,
            theme.colors.status.danger.foreground,
        ] {
            let fg = crate::theme::readable_on(
                raw,
                theme.colors.surface.canvas,
                crate::theme::WCAG_AA_TEXT,
            );
            assert!(
                crate::theme::contrast_ratio(fg, theme.colors.surface.canvas)
                    >= crate::theme::WCAG_AA_TEXT,
                "subject counter contrast below WCAG AA in theme {key}"
            );
        }
    }
}

#[gpui::test]
fn inline_hunk_pills_render_and_stage_in_default_changes_only_diff(cx: &mut gpui::TestAppContext) {
    let (store, events) = AppStore::new_test(Arc::new(TestBackend));
    let (view, cx) =
        cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));

    let repo_id = RepoId(92);
    let path = std::path::PathBuf::from("src/lib.rs");
    let target = DiffTarget::working_tree(path.clone(), DiffArea::Unstaged);

    let mut old_text = String::new();
    let mut new_text = String::new();
    for i in 1..=20 {
        old_text.push_str(&format!("context line {i}\n"));
        new_text.push_str(&format!("context line {i}\n"));
    }
    old_text.push_str("old target line\n");
    new_text.push_str("new target line\n");
    for i in 22..=25 {
        old_text.push_str(&format!("tail line {i}\n"));
        new_text.push_str(&format!("tail line {i}\n"));
    }

    let unified = "\
diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -18,7 +18,7 @@
 context line 18
 context line 19
 context line 20
-old target line
+new target line
 tail line 22
 tail line 23
 tail line 24
";

    let workdir = std::env::temp_dir().join(format!(
        "gitcomet_ui_test_{}_hunk_pills_collapsed",
        std::process::id()
    ));
    let _ = std::fs::create_dir_all(&workdir);

    let mut repo = opening_repo_state(repo_id, &workdir);
    repo.open = Loadable::Ready(());
    repo.repository_mode = Some(gitcomet_core::domain::RepositoryMode::WorkingTree);
    repo.head_branch = Loadable::Ready("main".into());
    set_test_file_status(
        &mut repo,
        path.clone(),
        gitcomet_core::domain::FileStatusKind::Modified,
        DiffArea::Unstaged,
    );
    repo.diff_state.diff_target = Some(target.clone());
    repo.diff_state.diff_state_rev = 1;
    repo.diff_state.diff_rev = 1;
    repo.diff_state.diff = Loadable::Ready(Arc::new(gitcomet_core::domain::Diff::from_unified(
        target, unified,
    )));
    repo.diff_state.diff_file_rev = 1;
    repo.diff_state.diff_file = Loadable::Ready(Some(Arc::new(
        gitcomet_core::domain::FileDiffText::new(path, Some(old_text), Some(new_text)),
    )));

    apply_state(cx, &view, app_state_with_active_repo(repo));
    cx.update(|window, app| {
        view.update(app, |this, cx| {
            this.diff_renderer.update(cx, |pane, cx| {
                pane.set_diff_content_mode(DiffContentMode::Collapsed, cx);
                pane.set_diff_view_mode(DiffViewMode::Inline, cx);
                cx.notify();
            });
        });
        let _ = window.draw(app);
    });
    wait_for_main_pane_condition(
        cx,
        &view,
        "collapsed single-file diff to render with hunk header",
        |pane| pane.is_collapsed_diff_projection_active() && pane.diff_visible_len() > 0,
        |pane| {
            format!(
                "collapsed={} visible_len={}",
                pane.is_collapsed_diff_projection_active(),
                pane.diff_visible_len()
            )
        },
    );
    draw_and_drain_test_window(cx);

    let stage_pill_bounds = cx
        .debug_bounds("diff_hunk_stage_pill_0")
        .expect("expected inline Stage Hunk pill in default Changes only diff");
    assert!(
        cx.debug_bounds("diff_hunk_discard_pill_0").is_some(),
        "expected inline Discard Hunk pill in default Changes only unstaged diff"
    );

    // Pin a diff row selection and click Stage Hunk: must dispatch staging
    // without disturbing row selection.
    let selection = cx.update(|_window, app| {
        let diff_renderer = view.read(app).diff_renderer.clone();
        diff_renderer.update(app, |pane, cx| {
            pane.diff_selection_anchor = Some(1);
            pane.diff_selection_range = Some((1, 1));
            cx.notify();
            (1, 1)
        })
    });
    draw_and_drain_test_window(cx);

    let ops_rev_before = crate::view::test_support::repo_ops_rev(&view, cx, repo_id);
    simulate_counted_click(cx, stage_pill_bounds.center(), 1);
    draw_and_drain_test_window(cx);
    assert_eq!(
        cx.update(|_window, app| view.read(app).diff_renderer.read(app).diff_selection_range),
        Some(selection),
        "clicking Stage Hunk pill must not disturb diff row selection"
    );
    crate::view::test_support::drain_store_worker(&view, cx);
    assert!(
        crate::view::test_support::repo_ops_rev(&view, cx, repo_id) > ops_rev_before,
        "clicking Stage Hunk pill in Changes only diff must dispatch hunk staging"
    );

    // Switch to Split view and verify inline hunk pills also render on the right column.
    cx.update(|window, app| {
        view.update(app, |this, cx| {
            this.diff_renderer.update(cx, |pane, cx| {
                pane.set_diff_view_mode(DiffViewMode::Split, cx);
                cx.notify();
            });
        });
        let _ = window.draw(app);
    });
    draw_and_drain_test_window(cx);
    assert!(
        cx.debug_bounds("diff_hunk_stage_pill_0").is_some(),
        "expected Stage Hunk pill in Split Changes only diff"
    );
    assert!(
        cx.debug_bounds("diff_hunk_discard_pill_0").is_some(),
        "expected Discard Hunk pill in Split Changes only diff"
    );

    let _ = std::fs::remove_dir_all(&workdir);
}
