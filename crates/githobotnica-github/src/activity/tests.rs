use super::*;
use crate::github::Account;
use gitcomet_extension_api::fake_host::FakeWindowHost;

fn snapshot(sha: &str, checks: CheckOutcome) -> remote::Snapshot {
    remote::Snapshot {
        oid: sha.into(),
        subject: "ship".into(),
        committed_at: "2026-10-10T12:00:00Z".into(),
        author: "octo".into(),
        checks: Some(checks),
        pull: None,
    }
}

fn target() -> Target {
    Target(RepoRef::new("example", "demo"), "main".into())
}

#[test]
fn failure_and_recovery_notifications_require_real_transitions() {
    let pending = snapshot("a", CheckOutcome::Pending);
    let failed = snapshot("a", CheckOutcome::Failed);
    let passed = snapshot("a", CheckOutcome::Passed);
    let next = snapshot("b", CheckOutcome::Passed);
    let change = |old, new| transition(&target(), old, new);
    assert!(change(None, Some(&failed)).is_none());
    assert!(change(Some(&failed), Some(&failed)).is_none());
    assert!(
        change(Some(&pending), Some(&failed))
            .unwrap()
            .contains("failed")
    );
    assert!(
        change(Some(&failed), Some(&passed))
            .unwrap()
            .contains("passed")
    );
    assert!(change(Some(&failed), Some(&next)).is_none());
}

#[test]
fn pending_is_checked_sooner_and_failed_reads_are_not_green() {
    let now = Instant::now();
    let mut data = Reading {
        last: Some(now),
        snapshot: Some(snapshot("a", CheckOutcome::Pending)),
        error: None,
    };
    let later = now + Duration::from_secs(21);
    assert!(data.needed(later, true));
    assert!(!data.needed(later, false));
    data.snapshot = Some(snapshot("a", CheckOutcome::Passed));
    assert!(!data.needed(later, true));
    data.error = Some("offline".into());
    assert!(data.checks().is_none());
    assert!(data.needed(now + Duration::from_secs(121), false));
}

#[test]
fn thread_link_encodes_one_segment_and_rejects_invalid_ids() {
    assert_eq!(
        thread_url("thread-7").as_deref(),
        Some("hobotnica://thread/thread-7")
    );
    assert_eq!(
        thread_url("child/%3A?x#y").as_deref(),
        Some("hobotnica://thread/child%2F%253A%3Fx%23y")
    );
    for id in ["", "..", "  ", "-x", "id\n"] {
        assert!(thread_url(id).is_none());
    }
}

#[gpui::test]
fn one_board_for_all_tabs_changes_and_stale_data(cx: &mut gpui::TestAppContext) {
    let fake = FakeWindowHost::new(WindowId::from(7));
    let first = fake.open_repository("/test/a");
    let second = fake.open_repository("/test/b");
    let window = cx.add_empty_window();
    window.update(|window, cx| {
        GitHub::seed_account(Account::SignedOut("fixture".into()), cx);
        let context = |repository| RepositoryViewContext {
            window: fake.host(),
            repository,
        };
        let board = open(context(first.clone()), window, cx);
        assert_eq!(
            board.entity_id(),
            open(context(second), window, cx).entity_id()
        );
        board.update(cx, |this, cx| {
            this.rows = vec![Row::new(
                first,
                local::Tip {
                    branch: "main".into(),
                    oid: "a".into(),
                    subject: String::new(),
                    author: String::new(),
                    timestamp: 0,
                    checkout: None,
                    remote: Some((
                        crate::remotes::GitHubRemote {
                            remote: "origin".into(),
                            repo: target().0,
                            default_branch: None,
                        },
                        "main".into(),
                    )),
                },
                cx,
            )];
            this.readings.insert(
                target(),
                Reading {
                    last: Some(Instant::now()),
                    snapshot: Some(snapshot("a", CheckOutcome::Passed)),
                    error: None,
                },
            );
            this.finish_update(cx);
            assert!(this.seen.changed.is_empty());
            this.rows[0].tip.oid = "b".into();
            this.finish_update(cx);
            assert!(this.is_new(&this.rows[0]));
            assert!(this.matches(&this.rows[0], Filter::Different));
            this.seen.changed.clear();
            this.readings.get_mut(&target()).unwrap().snapshot =
                Some(snapshot("b", CheckOutcome::Failed));
            this.finish_update(cx);
            assert!(this.is_new(&this.rows[0]));
            assert!(this.matches(&this.rows[0], Filter::Failed));
            assert!(!this.matches(&this.rows[0], Filter::Different));
            this.readings.get_mut(&target()).unwrap().error = Some("offline".into());
            assert!(!this.matches(&this.rows[0], Filter::Failed));
            this.visible = true;
            this.schedule(60, cx);
        });
        event(&fake.host(), &ShellEvent::MainViewChanged, cx);
        assert!(board.read(cx).timer.is_none());
        event(&fake.host(), &ShellEvent::WindowClosed, cx);
        assert!(monitor(fake.host().id(), cx).is_none());
    });
}
