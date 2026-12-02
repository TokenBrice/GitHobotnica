use super::*;
use gitcomet_extension_api::{
    Extension, ExtensionId, HistoryAnnotator, HistoryRowAnnotation, HostedAction, HostedMenuItem,
    MarkEdge, MarkTarget, Registrar, Registry, RowMark, SlotSignal,
};
use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::view::test_support::redraw;

/// What the annotators were asked: each menu with its commit and edge, and
/// how many annotations.
#[derive(Default)]
struct Asked {
    menus: RefCell<Vec<(String, MarkTarget)>>,
    annotations: Cell<usize>,
}

/// Two annotators. "agents" marks every commit's end and `c01`'s start and
/// offers a menu, empty on `c02`; "other", registered after it, marks
/// `c03`'s end over it and offers none. `c06` ends with three short marks,
/// all of which fit, each with a key; `c07` with six long ones, of which one
/// fits, its label cut to leave room for the "+5".
struct Marks(Rc<Asked>);

impl Extension for Marks {
    fn id(&self) -> ExtensionId {
        ExtensionId::new("com.example.marks").unwrap()
    }

    fn register(&self, r: &mut Registrar) {
        let asked = self.0.clone();
        let menus = self.0.clone();
        r.history_annotator(
            "agents",
            HistoryAnnotator::new(SlotSignal::default(), move |_, commit, _| {
                asked.annotations.set(asked.annotations.get() + 1);
                let mark = RowMark::new(gpui::green()).with_label("Running");
                match commit.id.as_ref() {
                    "c01" => HistoryRowAnnotation::default()
                        .with_trailing(mark.clone())
                        .with_leading(mark),
                    "c06" => ["A", "B", "C"].into_iter().fold(
                        HistoryRowAnnotation::default(),
                        |annotation, label| {
                            annotation.with_trailing(
                                RowMark::new(gpui::green())
                                    .with_label(label)
                                    .with_key(label.to_lowercase()),
                            )
                        },
                    ),
                    "c07" => (0..6).fold(HistoryRowAnnotation::default(), |annotation, _| {
                        annotation.with_trailing(
                            RowMark::new(gpui::green()).with_label("Running for a long while"),
                        )
                    }),
                    _ => HistoryRowAnnotation::default().with_trailing(mark),
                }
            })
            .with_mark_menu(move |_, commit, target, _| {
                menus
                    .menus
                    .borrow_mut()
                    .push((commit.id.as_ref().to_owned(), target.clone()));
                if commit.id.as_ref() == "c02" {
                    return Vec::new();
                }
                vec![
                    HostedMenuItem::Header("Agent".into()),
                    HostedMenuItem::action(HostedAction::new("Bring to front", |_| {})),
                ]
            }),
        );
        r.history_annotator(
            "other",
            HistoryAnnotator::new(SlotSignal::default(), |_, commit, _| {
                if commit.id.as_ref() == "c03" {
                    HistoryRowAnnotation::default()
                        .with_trailing(RowMark::new(gpui::red()).with_label("Other"))
                } else {
                    HistoryRowAnnotation::default()
                }
            }),
        );
    }
}

#[gpui::test]
fn a_right_click_on_a_mark_opens_its_annotators_menu(cx: &mut gpui::TestAppContext) {
    let asked = Rc::new(Asked::default());
    cx.update(|cx| {
        crate::view::extension_host::install(
            Registry::build(vec![Box::new(Marks(asked.clone()))]).unwrap(),
            cx,
        )
    });
    let (store, events) = AppStore::new_test(Arc::new(BlockingBackend));
    let store_for_assert = store.clone();
    let (view, cx) =
        cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));
    let repo_id = RepoId(1);
    let commits = (0..8)
        .map(|ix| commit(&format!("c{ix:02}"), &[], &format!("commit {ix:02}")))
        .collect::<Vec<_>>();
    let page = Arc::new(log_page(commits, None));
    let mut repo = RepoState::new_opening(
        repo_id,
        RepoSpec {
            workdir: PathBuf::from("/tmp/history-mark-menu"),
        },
    );
    repo.open = Loadable::Ready(());
    repo.repository_mode = Some(gitcomet_core::domain::RepositoryMode::WorkingTree);
    repo.history_state.history_scope = LogScope::AllBranches;
    repo.branches = Loadable::Ready(Arc::new(vec![branch("main", "c00")]));
    repo.branches_rev = 1;
    repo.remote_branches = Loadable::Ready(Arc::new(Vec::new()));
    repo.remote_branches_rev = 1;
    repo.tags = Loadable::Ready(Arc::new(Vec::new()));
    repo.tags_rev = 1;
    repo.worktrees = Loadable::Ready(Arc::new(Vec::new()));
    repo.submodules = Loadable::Ready(Arc::new(Vec::new()));
    repo.stashes = Loadable::Ready(Arc::new(Vec::new()));
    repo.history_state.log = Loadable::Ready(Arc::clone(&page));
    repo.history_state.log_rev = 1;
    repo.history_state.log = Loadable::Ready(page);
    repo.history_state.log_rev = 1;
    let state = Arc::new(AppState {
        repos: vec![repo],
        active_repo: Some(repo_id),
        ..AppState::test_default()
    });
    // Selecting dispatches into the store, so it holds the repo the view
    // renders.
    store_for_assert.replace_snapshot_for_test(Arc::clone(&state));
    cx.update(|_window, app| {
        let ui_model = view.read(app).ui_model.clone();
        ui_model.update(app, |model, cx| model.set_state(Arc::clone(&state), cx));
    });
    cx.run_until_parked();
    ensure_history_cache_for_tests(cx, &view, state);
    wait_until(cx, "history rows", |cx| {
        cx.debug_bounds("history_row_7").is_some()
    });

    let message = cx
        .debug_bounds("history_message_header_cell")
        .expect("the message column");
    let at = |cx: &mut gpui::VisualTestContext, row: &'static str, x: Pixels| {
        point(x, cx.debug_bounds(row).expect(row).center().y)
    };
    // The trailing mark ends just inside the message column's right edge; the
    // leading one starts just inside its left.
    let trailing = |cx: &mut gpui::VisualTestContext, row| at(cx, row, message.right() - px(8.0));
    let leading = |cx: &mut gpui::VisualTestContext, row| at(cx, row, message.left() + px(8.0));
    let subject = |cx: &mut gpui::VisualTestContext, row| at(cx, row, message.center().x);
    // Pressed at `press`, released at `release` on the same row.
    let right_drag =
        |cx: &mut gpui::VisualTestContext, press: Point<Pixels>, release: Point<Pixels>| {
            cx.simulate_mouse_move(press, None, gpui::Modifiers::default());
            cx.simulate_mouse_down(press, gpui::MouseButton::Right, gpui::Modifiers::default());
            cx.simulate_mouse_move(
                release,
                Some(gpui::MouseButton::Right),
                gpui::Modifiers::default(),
            );
            cx.simulate_mouse_up(
                release,
                gpui::MouseButton::Right,
                gpui::Modifiers::default(),
            );
            cx.run_until_parked();
            redraw(cx);
        };
    let right_click = |cx: &mut gpui::VisualTestContext, position: Point<Pixels>| {
        right_drag(cx, position, position)
    };
    let selected = || {
        store_for_assert
            .snapshot()
            .repos
            .iter()
            .find(|repo| repo.id == repo_id)
            .and_then(|repo| repo.history_state.selected_commit.clone())
    };
    let opened = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_window, app| {
            (
                crate::view::test_support::popover_kind(view.read(app), app),
                view.read(app)
                    .active_context_menu_invoker
                    .as_ref()
                    .map(|invoker| invoker.to_string()),
            )
        })
    };
    let close = |cx: &mut gpui::VisualTestContext| {
        cx.update(|_window, app| {
            let popover_host = view.read(app).popover_host.clone();
            popover_host.update(app, |host, cx| host.close_popover(cx));
        });
        cx.run_until_parked();
        redraw(cx);
    };
    let commit_menu = |id: &str| {
        Some(PopoverKind::CommitMenu {
            repo_id,
            commit_id: CommitId(id.into()),
            refs: CommitMenuRefs::All,
        })
    };

    // Drawing asks for annotations, never for a menu.
    let annotations = asked.annotations.get();
    for _ in 0..3 {
        redraw(cx);
    }
    assert!(asked.menus.borrow().is_empty());
    assert_eq!(
        asked.annotations.get(),
        annotations,
        "annotations are cached"
    );

    // The end mark: its annotator's menu, the row showing its menu open.
    let position = trailing(cx, "history_row_0");
    right_click(cx, position);
    let (kind, invoker) = opened(cx);
    assert!(
        matches!(kind, Some(PopoverKind::Hosted { menu: true, .. })),
        "{kind:?}"
    );
    let only = |edge| MarkTarget::new(edge, 0..1);
    assert_eq!(
        invoker.as_deref(),
        Some(
            crate::view::rows::history_mark_menu_invoker(
                repo_id,
                &CommitId("c00".into()),
                &only(MarkEdge::Trailing)
            )
            .as_ref()
        )
    );
    assert_eq!(
        *asked.menus.borrow(),
        [("c00".into(), only(MarkEdge::Trailing))]
    );
    assert_eq!(
        asked.annotations.get(),
        annotations,
        "the click asks the mark's owner alone, which drawing already found"
    );
    // The row is selected, as for the commit's own menu.
    wait_until(cx, "c00 selected by the right-click", |_| {
        selected() == Some(CommitId("c00".into()))
    });
    close(cx);

    // Where the press lands decides, not the release.
    let press = trailing(cx, "history_row_5");
    let release = subject(cx, "history_row_5");
    right_drag(cx, press, release);
    assert!(matches!(
        opened(cx).0,
        Some(PopoverKind::Hosted { menu: true, .. })
    ));
    assert_eq!(
        asked.menus.borrow().last(),
        Some(&("c05".into(), only(MarkEdge::Trailing)))
    );
    close(cx);

    // The start mark is asked for as the leading edge.
    let position = leading(cx, "history_row_1");
    right_click(cx, position);
    assert!(matches!(
        opened(cx).0,
        Some(PopoverKind::Hosted { menu: true, .. })
    ));
    assert_eq!(
        asked.menus.borrow().last(),
        Some(&("c01".into(), only(MarkEdge::Leading)))
    );
    close(cx);

    // The rest of the row is the commit's.
    let position = subject(cx, "history_row_0");
    right_click(cx, position);
    assert_eq!(opened(cx).0, commit_menu("c00"));
    close(cx);

    // A menu with nothing to choose is the commit's too.
    let position = trailing(cx, "history_row_2");
    right_click(cx, position);
    assert_eq!(opened(cx).0, commit_menu("c02"));
    assert_eq!(
        asked.menus.borrow().last(),
        Some(&("c02".into(), only(MarkEdge::Trailing))),
        "its menu was asked for"
    );
    close(cx);

    // A mark drawn over another's belongs to the annotator that drew it,
    // which offers no menu: the one under it is not asked.
    let asked_before = asked.menus.borrow().len();
    let position = trailing(cx, "history_row_3");
    right_click(cx, position);
    assert_eq!(opened(cx).0, commit_menu("c03"));
    assert_eq!(asked.menus.borrow().len(), asked_before);
    close(cx);

    // A left click on a mark only selects; nothing opens.
    let position = trailing(cx, "history_row_4");
    cx.simulate_mouse_move(position, None, gpui::Modifiers::default());
    cx.simulate_click(position, gpui::Modifiers::default());
    wait_until(cx, "c04 selected by the click", |_| {
        selected() == Some(CommitId("c04".into()))
    });
    assert_eq!(opened(cx).0, None);
    assert_eq!(asked.menus.borrow().len(), asked_before);

    // Several marks: each chip asks for its own, right to left; those that
    // did not fit are asked for together, from their "+5".
    let along = |cx: &mut gpui::VisualTestContext, row: &'static str| {
        let mut found: Vec<MarkTarget> = Vec::new();
        let mut x = message.right() - px(2.0);
        while x > message.right() - px(110.0) {
            let before = asked.menus.borrow().len();
            let position = at(cx, row, x);
            right_click(cx, position);
            if asked.menus.borrow().len() > before {
                let (_, target) = asked.menus.borrow().last().cloned().unwrap();
                let (_, invoker) = opened(cx);
                let commit = CommitId(row.replace("history_row_", "c0").into());
                assert_eq!(
                    invoker.as_deref(),
                    Some(
                        crate::view::rows::history_mark_menu_invoker(repo_id, &commit, &target)
                            .as_ref()
                    )
                );
                if found.last() != Some(&target) {
                    found.push(target);
                }
            }
            close(cx);
            x -= px(2.0);
        }
        found
    };
    let trailing = |marks| MarkTarget::new(MarkEdge::Trailing, marks);
    let keyed = |marks, key: &str| trailing(marks).with_keys([SharedString::from(key.to_owned())]);
    assert_eq!(
        along(cx, "history_row_6"),
        [keyed(2..3, "c"), keyed(1..2, "b"), keyed(0..1, "a")]
    );
    assert_eq!(along(cx, "history_row_7"), [trailing(1..6), trailing(0..1)]);
}

/// The row whose marks opened a menu shows its menu open, as for its own;
/// a chip knows its menu from the invoker, by its marks' keys where they
/// have them, so it stays open while they move.
#[test]
fn a_mark_menus_invoker_names_its_row_and_chip() {
    use crate::view::rows::{
        history_mark_chip, history_mark_menu_chip, history_mark_menu_invoker,
        history_row_menu_is_open,
    };
    let repo = RepoId(3);
    let commit = CommitId("abc".into());
    let target = MarkTarget::new(MarkEdge::Leading, 1..6);
    let invoker = history_mark_menu_invoker(repo, &commit, &target);
    assert!(invoker.starts_with("history_mark_menu_3_abc_"));
    assert_eq!(
        history_mark_menu_chip(&invoker, repo, "abc"),
        Some(history_mark_chip(&target))
    );
    assert_eq!(history_mark_menu_chip(&invoker, repo, "ab"), None);
    assert_eq!(history_mark_menu_chip(&invoker, RepoId(4), "abc"), None);
    assert!(history_row_menu_is_open(&invoker, repo, "abc"));
    assert!(history_row_menu_is_open(
        "history_commit_menu_3_abc",
        repo,
        "abc"
    ));
    assert!(!history_row_menu_is_open(
        "history_commit_menu_3_abcd",
        repo,
        "abc"
    ));
    assert!(!history_row_menu_is_open(&invoker, repo, "abcd"));

    // Keyed marks are the same chip wherever they moved; unkeyed ones are
    // their places.
    let at = |marks, keys: &[&str]| {
        history_mark_chip(
            &MarkTarget::new(MarkEdge::Trailing, marks)
                .with_keys(keys.iter().map(|key| SharedString::from(key.to_string()))),
        )
    };
    assert_eq!(at(0..1, &["b"]), at(1..2, &["b"]));
    assert_ne!(at(0..1, &["a"]), at(0..1, &["b"]));
    assert_ne!(at(0..1, &[]), at(1..2, &[]));
    assert_ne!(
        history_mark_chip(&MarkTarget::new(MarkEdge::Leading, 0..1)),
        history_mark_chip(&MarkTarget::new(MarkEdge::Trailing, 0..1))
    );
}

#[gpui::test]
fn a_left_click_and_hover_on_marks_trigger_click_handler_and_lazy_tooltip(
    cx: &mut gpui::TestAppContext,
) {
    let clicks: Rc<RefCell<Vec<(String, MarkTarget)>>> = Rc::new(RefCell::new(Vec::new()));
    struct InteractiveMarks(Rc<RefCell<Vec<(String, MarkTarget)>>>);

    impl Extension for InteractiveMarks {
        fn id(&self) -> ExtensionId {
            ExtensionId::new("com.example.interactive_marks").unwrap()
        }

        fn register(&self, r: &mut Registrar) {
            let clicks = self.0.clone();
            r.history_annotator(
                "interactive",
                HistoryAnnotator::new(SlotSignal::default(), |_, commit, _| {
                    if commit.id.as_ref() != "c00" {
                        return HistoryRowAnnotation::default();
                    }
                    HistoryRowAnnotation::default()
                        .with_trailing(
                            RowMark::new(gpui::blue())
                                .with_key("item-42")
                                .with_label("#42")
                                .with_tooltip("Item #42 · Open"),
                        )
                        .with_trailing(
                            RowMark::new(gpui::green())
                                .with_key("status-ok")
                                .with_glyph(gitcomet_extension_api::RowGlyph::Text("✓".into()))
                                .with_tooltip("Status passed")
                                .borderless(),
                        )
                })
                .with_mark_click(move |_, commit_id, target, _| {
                    clicks
                        .borrow_mut()
                        .push((commit_id.as_ref().to_owned(), target.clone()));
                }),
            );
        }
    }

    cx.update(|cx| {
        crate::view::extension_host::install(
            Registry::build(vec![Box::new(InteractiveMarks(clicks.clone()))]).unwrap(),
            cx,
        )
    });
    let (store, events) = AppStore::new_test(Arc::new(BlockingBackend));
    let (view, cx) =
        cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));
    let repo_id = RepoId(1);
    let commits = vec![
        commit("c00", &[], "annotated commit"),
        commit("c01", &[], "plain commit"),
    ];
    let page = Arc::new(log_page(commits, None));
    let mut repo = RepoState::new_opening(
        repo_id,
        RepoSpec {
            workdir: PathBuf::from("/tmp/history-mark-click"),
        },
    );
    repo.open = Loadable::Ready(());
    repo.repository_mode = Some(gitcomet_core::domain::RepositoryMode::WorkingTree);
    repo.history_state.history_scope = LogScope::AllBranches;
    repo.branches = Loadable::Ready(Arc::new(vec![branch("main", "c00")]));
    repo.branches_rev = 1;
    repo.remote_branches = Loadable::Ready(Arc::new(Vec::new()));
    repo.remote_branches_rev = 1;
    repo.tags = Loadable::Ready(Arc::new(Vec::new()));
    repo.tags_rev = 1;
    repo.worktrees = Loadable::Ready(Arc::new(Vec::new()));
    repo.submodules = Loadable::Ready(Arc::new(Vec::new()));
    repo.stashes = Loadable::Ready(Arc::new(Vec::new()));
    repo.history_state.log = Loadable::Ready(page);
    repo.history_state.log_rev = 1;
    let state = Arc::new(AppState {
        repos: vec![repo],
        active_repo: Some(repo_id),
        ..AppState::test_default()
    });
    set_history_view_state_for_tests(cx, &view, state.clone());
    ensure_history_cache_for_tests(cx, &view, state);
    wait_until(cx, "history rows", |cx| {
        cx.debug_bounds("history_row_1").is_some()
    });

    let row0 = cx.debug_bounds("history_row_0").expect("row 0");
    let message = cx
        .debug_bounds("history_message_header_cell")
        .expect("message column");

    // Sweep across the trailing edge of row 0 to find both marks' tooltips.
    let mut found_item_pos = None;
    let mut found_status_pos = None;
    let mut x = message.right() - px(2.0);
    while x > message.right() - px(96.0) {
        let pos = point(x, row0.center().y);
        cx.simulate_mouse_move(pos, None, gpui::Modifiers::default());
        cx.run_until_parked();
        match crate::view::test_support::tooltip_text(cx, &view).as_deref() {
            Some("Status passed") if found_status_pos.is_none() => found_status_pos = Some(pos),
            Some("Item #42 · Open") if found_item_pos.is_none() => found_item_pos = Some(pos),
            _ => {}
        }
        x -= px(2.0);
    }
    let status_pos = found_status_pos.expect("borderless status mark tooltip");
    let item_pos = found_item_pos.expect("item chip tooltip");

    // Left-click both marks and verify the annotator's click callback receives each target.
    for pos in [item_pos, status_pos] {
        cx.simulate_mouse_move(pos, None, gpui::Modifiers::default());
        cx.simulate_mouse_down(pos, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.simulate_mouse_up(pos, gpui::MouseButton::Left, gpui::Modifiers::default());
        cx.run_until_parked();
    }

    let recorded = clicks.borrow();
    assert_eq!(
        recorded.len(),
        2,
        "both marks should fire click: {recorded:?}"
    );
    assert_eq!(recorded[0].0, "c00");
    assert_eq!(recorded[0].1.keys, vec![SharedString::from("item-42")]);
    assert_eq!(recorded[1].0, "c00");
    assert_eq!(recorded[1].1.keys, vec![SharedString::from("status-ok")]);
}

#[gpui::test]
fn left_click_on_mark_rejects_drag_release_outside_and_stale_press(cx: &mut gpui::TestAppContext) {
    let clicks: Rc<RefCell<Vec<(String, MarkTarget)>>> = Rc::new(RefCell::new(Vec::new()));
    struct WideMark(Rc<RefCell<Vec<(String, MarkTarget)>>>);

    impl Extension for WideMark {
        fn id(&self) -> ExtensionId {
            ExtensionId::new("com.example.wide_mark").unwrap()
        }

        fn register(&self, r: &mut Registrar) {
            let clicks = self.0.clone();
            r.history_annotator(
                "wide",
                HistoryAnnotator::new(SlotSignal::default(), |_, commit, _| {
                    if commit.id.as_ref() != "c00" {
                        return HistoryRowAnnotation::default();
                    }
                    HistoryRowAnnotation::default().with_trailing(
                        RowMark::new(gpui::blue())
                            .with_key("pr-12345")
                            .with_label("#12345")
                            .with_tooltip("PR #12345 · Open"),
                    )
                })
                .with_mark_click(move |_, commit_id, target, _| {
                    clicks
                        .borrow_mut()
                        .push((commit_id.as_ref().to_owned(), target.clone()));
                }),
            );
        }
    }

    cx.update(|cx| {
        crate::view::extension_host::install(
            Registry::build(vec![Box::new(WideMark(clicks.clone()))]).unwrap(),
            cx,
        )
    });
    let (store, events) = AppStore::new_test(Arc::new(BlockingBackend));
    let (view, cx) =
        cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));
    let repo_id = RepoId(1);
    let commits = vec![
        commit("c00", &[], "annotated commit"),
        commit("c01", &[], "plain commit"),
    ];
    let page = Arc::new(log_page(commits, None));
    let mut repo = RepoState::new_opening(
        repo_id,
        RepoSpec {
            workdir: PathBuf::from("/tmp/history-mark-drag-cancel"),
        },
    );
    repo.open = Loadable::Ready(());
    repo.repository_mode = Some(gitcomet_core::domain::RepositoryMode::WorkingTree);
    repo.history_state.history_scope = LogScope::AllBranches;
    repo.branches = Loadable::Ready(Arc::new(vec![branch("main", "c00")]));
    repo.branches_rev = 1;
    repo.remote_branches = Loadable::Ready(Arc::new(Vec::new()));
    repo.remote_branches_rev = 1;
    repo.tags = Loadable::Ready(Arc::new(Vec::new()));
    repo.tags_rev = 1;
    repo.worktrees = Loadable::Ready(Arc::new(Vec::new()));
    repo.submodules = Loadable::Ready(Arc::new(Vec::new()));
    repo.stashes = Loadable::Ready(Arc::new(Vec::new()));
    repo.history_state.log = Loadable::Ready(page);
    repo.history_state.log_rev = 1;
    let state = Arc::new(AppState {
        repos: vec![repo],
        active_repo: Some(repo_id),
        ..AppState::test_default()
    });
    set_history_view_state_for_tests(cx, &view, state.clone());
    ensure_history_cache_for_tests(cx, &view, state);
    wait_until(cx, "history rows", |cx| {
        cx.debug_bounds("history_row_1").is_some()
    });

    let row0 = cx.debug_bounds("history_row_0").expect("row 0");
    let message = cx
        .debug_bounds("history_message_header_cell")
        .expect("message column");

    // Locate the full horizontal span of the `#12345` chip via its tooltip.
    let mut chip_xs = Vec::new();
    let mut x = message.right() - px(2.0);
    while x > message.right() - px(120.0) {
        let pos = point(x, row0.center().y);
        cx.simulate_mouse_move(pos, None, gpui::Modifiers::default());
        cx.run_until_parked();
        if crate::view::test_support::tooltip_text(cx, &view).as_deref() == Some("PR #12345 · Open")
        {
            chip_xs.push(x);
        }
        x -= px(2.0);
    }
    assert!(
        chip_xs.len() >= 5,
        "expected chip wide enough for >4px drag test, got {} samples",
        chip_xs.len()
    );
    let chip_right = chip_xs[0];
    let chip_left = *chip_xs.last().unwrap();
    let chip_mid = point((chip_left + chip_right) * 0.5, row0.center().y);
    let outside = point(message.center().x, row0.center().y);

    // 1. Press on chip, release outside chip: must not fire click.
    cx.simulate_mouse_move(chip_mid, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(
        chip_mid,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.simulate_mouse_move(
        outside,
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::default(),
    );
    cx.simulate_mouse_up(outside, gpui::MouseButton::Left, gpui::Modifiers::default());
    cx.run_until_parked();
    assert!(
        clicks.borrow().is_empty(),
        "release outside chip must not click"
    );

    // 2. Stale press reset after release outside: a bare mouse_up back on the chip must not fire.
    cx.simulate_mouse_move(chip_mid, None, gpui::Modifiers::default());
    cx.simulate_mouse_up(
        chip_mid,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.run_until_parked();
    assert!(
        clicks.borrow().is_empty(),
        "stale press must be cleared after mouse_up"
    );

    // 3. Stale press reset when mouse moves with no button pressed (e.g., released outside window).
    cx.simulate_mouse_move(chip_mid, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(
        chip_mid,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.simulate_mouse_move(chip_mid, None, gpui::Modifiers::default());
    cx.simulate_mouse_up(
        chip_mid,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.run_until_parked();
    assert!(
        clicks.borrow().is_empty(),
        "pointer move with no pressed button must clear pending mark press"
    );

    // 4. Drag > 4px inside the same chip: must cancel the click.
    let drag_start = point(chip_left + px(1.0), row0.center().y);
    let drag_end = point(chip_right - px(1.0), row0.center().y);
    assert!(
        (drag_end - drag_start).magnitude() > 4.0,
        "drag test span must exceed 4px"
    );
    cx.simulate_mouse_move(drag_start, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(
        drag_start,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.simulate_mouse_move(
        drag_end,
        Some(gpui::MouseButton::Left),
        gpui::Modifiers::default(),
    );
    cx.simulate_mouse_up(
        drag_end,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.run_until_parked();
    assert!(
        clicks.borrow().is_empty(),
        "drag >4px inside chip must cancel click"
    );

    // 5. A normal single click within 4px still fires cleanly.
    cx.simulate_mouse_move(chip_mid, None, gpui::Modifiers::default());
    cx.simulate_mouse_down(
        chip_mid,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.simulate_mouse_up(
        chip_mid,
        gpui::MouseButton::Left,
        gpui::Modifiers::default(),
    );
    cx.run_until_parked();
    assert_eq!(clicks.borrow().len(), 1);
    assert_eq!(clicks.borrow()[0].0, "c00");
    assert_eq!(
        clicks.borrow()[0].1.keys,
        vec![SharedString::from("pr-12345")]
    );
}
