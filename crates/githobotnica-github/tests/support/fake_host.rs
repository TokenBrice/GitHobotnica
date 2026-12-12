use crate::api::{Client, DraftComment, PullPage, RepoRef};
use crate::auth::{SecretToken, TokenSource};
use crate::bare_remote_tests::git;
use crate::files::FilesView;
use crate::git::PullCommits;
use crate::github::{Account, GitHub, spawn_git_then_api};
use crate::remotes::GitHubRemote;
use crate::review_drafts::{self, ReviewKey};
use crate::{GitHubExtension, extension_id, router, search_list};
use gitcomet_core::domain::{Remote, RepoSpec};
use gitcomet_extension_api::fake_host::{FakeWindowHost, HostRequest};
use gitcomet_extension_api::{
    CloseDecision, CloseRequest, CloseScope, CommandContext, ContributionId, Extension,
    NotificationKind, Registry, RepositoryViewContext, SettingsPageContext, ShellEvent, ViewTarget,
};
use gitcomet_state::model::{AppState, Loadable, RepoState};
use gpui::{AppContext as _, TestAppContext, WeakEntity};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn id(local: &'static str) -> ContributionId {
    extension_id().contribution(local).unwrap()
}

fn registry() -> Registry {
    Registry::build(vec![Box::new(GitHubExtension)]).expect("GitHub registration should validate")
}

#[gpui::test]
fn github_contributions_register_and_build_on_a_fake_host(cx: &mut TestAppContext) {
    let registry = registry();
    assert_eq!(registry.extensions(), &[extension_id()]);
    assert_eq!(
        registry
            .repository_views()
            .iter()
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>(),
        [id("pulls"), id("issues"), id("actions"), id("activity")]
    );
    for command in [
        "show-pulls",
        "show-issues",
        "show-actions",
        "show-activity",
        "open-branch-pull",
        "go-to-pull",
        "refresh-pulls",
        "refresh-issues",
        "refresh-actions",
        "dispatch-workflow",
        "create-pull",
        "open-on-github",
    ] {
        assert!(registry.command(&id(command)).unwrap().requires_repository);
    }
    assert_eq!(registry.commands().len(), 12);
    assert_eq!(
        registry
            .key_bindings()
            .iter()
            .map(|binding| (binding.keystrokes.as_ref(), binding.command.clone()))
            .collect::<Vec<_>>(),
        [
            ("secondary-alt-p", id("show-pulls")),
            ("secondary-alt-i", id("show-issues")),
            ("secondary-alt-a", id("show-actions")),
        ]
    );
    let [(guard_id, guard)] = registry.close_guards() else {
        panic!("expected one close guard")
    };
    assert_eq!(*guard_id, id("unsent-review"));
    let [(annotator, _)] = registry.history_annotators() else {
        panic!("expected one annotator")
    };
    assert_eq!(*annotator, id("commit-details"));
    let [(settings, settings_page)] = registry.settings_pages() else {
        panic!("expected one settings page")
    };
    assert_eq!(*settings, id("account"));
    let [(status, status_item)] = registry.status_items() else {
        panic!("expected one status item")
    };
    assert_eq!(*status, id("branch-pull"));

    let window = cx.add_window(|_, _| gpui::Empty);
    cx.update_window(window.into(), |_, window, cx| {
        let fake = FakeWindowHost::new(window.window_handle().window_id());
        let host = fake.host();
        let repository = fake.open_repository("/fixture/project");
        let context = RepositoryViewContext {
            window: host.clone(),
            repository: repository.clone(),
        };
        for (_, descriptor) in registry.repository_views() {
            let view = (descriptor.build)(context.clone(), window, cx);
            assert!((descriptor.focus.as_ref().unwrap())(&view, cx).is_some());
            (descriptor.action_bar.as_ref().unwrap())(context.clone(), window, cx);
        }
        (status_item.build)(host.clone(), window, cx);
        (settings_page.build)(
            SettingsPageContext::new(host.clone(), host.theme(cx)),
            window,
            cx,
        );
        assert_eq!(
            guard(
                &CloseRequest {
                    scope: CloseScope::Window,
                    window: host.clone(),
                    repository: None
                },
                cx
            ),
            CloseDecision::Allow
        );
        (registry.command(&id("show-pulls")).unwrap().run)(
            CommandContext {
                window: host,
                repository: Some(repository.clone()),
            },
            window,
            cx,
        );
        assert_eq!(
            fake.requests(),
            [HostRequest::Navigate {
                repository,
                target: ViewTarget::Extension(id("pulls")),
            }]
        );
    })
    .unwrap();
}

#[gpui::test]
fn router_delivers_pending_open_then_prunes_closed_scopes(cx: &mut TestAppContext) {
    let registry = registry();
    let window = cx.add_window(|_, _| gpui::Empty);
    cx.update_window(window.into(), |_, window, cx| {
        let fake = FakeWindowHost::new(window.window_handle().window_id());
        let host = fake.host();
        let repository = fake.open_repository("/fixture/project");
        let pending = fake.open_repository("/fixture/queued");
        let unrelated_host = FakeWindowHost::new(gpui::WindowId::from(99));
        let unrelated = unrelated_host.open_repository("/fixture/other-window");
        let context = RepositoryViewContext {
            window: host.clone(),
            repository: repository.clone(),
        };
        let mut snapshot = AppState::default();
        for repository in [&repository, &pending, &unrelated] {
            let mut state = RepoState::new_opening(
                repository.repo_id(),
                RepoSpec {
                    workdir: repository.workdir().to_owned(),
                },
            );
            state.remotes = Loadable::Ready(Arc::new(vec![Remote {
                name: "origin".into(),
                url: Some("https://github.com/fixture/project.git".into()),
                default_branch: None,
            }]));
            snapshot.repos.push(state);
        }
        let snapshot = Arc::new(snapshot);
        fake.set_state(snapshot.clone(), cx);
        unrelated_host.set_state(snapshot, cx);

        let mut lifecycle = GitHubExtension
            .window_opened(host.clone(), window, cx)
            .unwrap();
        let pulls = &registry
            .repository_views()
            .iter()
            .find(|(view, _)| *view == id("pulls"))
            .unwrap()
            .1;
        let open = |number| router::Open {
            remote: Some("origin".into()),
            number,
        };
        router::show_pull(&host, &repository, open(122), cx);
        router::show_pull(&host, &repository, open(123), cx);
        assert!(router::pulls_view(&repository, cx).is_none());
        let _view = (pulls.build)(context.clone(), window, cx);
        assert_eq!(
            search_list::saved(&context, "pulls", cx).selected,
            Some(123)
        );

        router::show_pull(&host, &repository, open(124), cx);
        assert_eq!(
            search_list::saved(&context, "pulls", cx).selected,
            Some(124)
        );
        let navigation = pulls.navigation.as_ref().unwrap();
        assert!((navigation.can_back)(&context, cx));
        (navigation.back)(context.clone(), cx);
        assert_eq!(
            search_list::saved(&context, "pulls", cx).selected,
            Some(123)
        );
        let requests = fake.requests();
        (registry.command(&id("refresh-pulls")).unwrap().run)(
            CommandContext {
                window: host.clone(),
                repository: Some(repository.clone()),
            },
            window,
            cx,
        );
        assert_eq!(fake.requests(), requests, "refresh reuses the open view");

        router::show_issue(&host, &pending, open(91), cx);
        router::show_pulls_search(&host, &pending, cx);
        router::show_pulls_search(&unrelated_host.host(), &unrelated, cx);
        fake.close_repository(&pending, cx);
        lifecycle.on_event(&ShellEvent::RepositoryClosed(pending.clone()), &host, cx);
        assert!(!router::take_pending_search(&pending, cx));
        assert!(router::pulls_view(&repository, cx).is_some());

        assert!(router::register_issues(&pending, WeakEntity::new_invalid(), cx).is_none());

        lifecycle.on_event(&ShellEvent::WindowClosed, &host, cx);
        assert!(router::pulls_view(&repository, cx).is_none());
        assert!(router::issues_view(&pending, cx).is_none());
        assert!(router::take_pending_search(&unrelated, cx));
    })
    .unwrap();
}

fn signed_in(login: &str) -> Account {
    Account::SignedIn {
        client: Client::new(SecretToken::new("fixture-token".into())),
        login: login.into(),
        avatar_url: None,
        source: TokenSource::Environment("GH_TOKEN"),
    }
}

fn wait_for(cx: &mut TestAppContext, ready: impl Fn(&mut TestAppContext) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        cx.run_until_parked();
        if ready(cx) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "test background work did not finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[gpui::test]
fn dialog_completion_can_read_the_account_and_report_success_or_failure(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let fake = FakeWindowHost::new(gpui::WindowId::from(7));
    cx.update(|cx| {
        let account = GitHub::seed_account(signed_in("fixture"), cx);
        let host = fake.host();
        let completion = move |result: Result<(), &'static str>, cx: &mut gpui::App| {
            assert!(matches!(account.read(cx).account, Account::SignedIn { .. }));
            let (kind, message) = match result {
                Ok(()) => (NotificationKind::Success, "Dialog mutation completed"),
                Err(error) => (NotificationKind::Error, error),
            };
            host.toast(kind, message, Vec::new(), cx).unwrap();
        };
        for result in [Ok(()), Err("Dialog mutation failed")] {
            crate::dialogs::spawn_detached(cx, move || result, completion.clone());
            spawn_git_then_api(cx, || Ok(()), move |()| result, completion.clone());
        }
    });
    wait_for(cx, |_| fake.requests().len() == 4);
    let requests = fake.requests();
    let successes = requests
        .iter()
        .filter(|request| {
            matches!(
                request,
                HostRequest::Toast {
                    kind: NotificationKind::Success,
                    ..
                }
            )
        })
        .count();
    assert_eq!(successes, 2);
    assert_eq!(
        requests
            .iter()
            .filter(|request| matches!(
                request,
                HostRequest::Toast {
                    kind: NotificationKind::Error,
                    ..
                }
            ))
            .count(),
        2
    );
}

#[gpui::test]
fn pending_comments_are_shared_between_worktrees_until_acknowledged(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first");
    let second = dir.path().join("second");
    git(
        dir.path(),
        &["init", "--initial-branch=main", first.to_str().unwrap()],
    );
    git(&first, &["commit", "--allow-empty", "-m", "base"]);
    let base = git(&first, &["rev-parse", "HEAD"]);
    git(&first, &["commit", "--allow-empty", "-m", "head"]);
    let head = git(&first, &["rev-parse", "HEAD"]);
    git(
        &first,
        &[
            "worktree",
            "add",
            "--detach",
            second.to_str().unwrap(),
            &head,
        ],
    );
    let commits = PullCommits {
        merge_base: base.clone(),
        head: head.clone(),
    };
    let response: serde_json::Value =
        serde_json::from_str(include_str!("../fixtures/pull_detail.json")).unwrap();
    let mut pull = serde_json::from_value::<PullPage>(response["data"]["repository"].clone())
        .unwrap()
        .pull_request
        .unwrap();
    pull.base_ref_oid = base;
    pull.head_ref_oid = head.clone();

    let fake = FakeWindowHost::new(gpui::WindowId::from(7));
    let host = fake.host();
    let repository = fake.open_repository(first);
    let linked = fake.open_repository(second);
    let registry = registry();
    let guard = &registry.close_guards()[0].1;
    let check = |repository| CloseRequest {
        scope: CloseScope::Repository,
        window: host.clone(),
        repository: Some(repository),
    };
    let request = check(repository.clone());
    let linked_request = check(linked.clone());
    let remote = GitHubRemote {
        remote: "origin".into(),
        repo: RepoRef::new("fixture", "project"),
        default_branch: None,
    };
    let draft = |body: &str| DraftComment {
        path: "src/history.rs".into(),
        left: false,
        line: 17,
        start_line: None,
        body: body.into(),
    };
    let (files, linked_files, key, first_id) = cx.update(|cx| {
        let account = GitHub::seed_account(signed_in("fixture"), cx);
        let key = ReviewKey::new(account.read(cx), &remote.repo, pull.number).unwrap();
        host.set_workspace_state(&extension_id(), json!({
            "filesListWidth": 300,
            "pendingReviews": {
                "github.com/fixture/project#123": {
                    "head": head,
                    "comments": [{ "path": "src/history.rs", "left": false, "line": 17, "body": "Legacy" }]
                }
            }
        }), cx).unwrap().unwrap();
        key.add(&host, &commits, draft("First"), cx).unwrap();
        assert!(key.recover(&host, Some(&commits), cx).contains("Legacy"));
        let (first, second) = (repository, linked);
        let mut make_view = |repository| cx.new(|cx| FilesView::new(
            RepositoryViewContext { window: host.clone(), repository },
            remote.clone(), &pull, WeakEntity::new_invalid(), cx
        ));
        let files = make_view(first);
        let linked_files = make_view(second);
        let first_id = key.current(&host, &commits, cx)[0].id;
        (files, linked_files, key, first_id)
    });
    wait_for(cx, |cx| {
        cx.update(|cx| {
            files.read(cx).pending_count() == 1 && linked_files.read(cx).pending_count() == 1
        })
    });
    cx.update(|cx| {
        let confirm = CloseDecision::Confirm {
            reason: "1 review comment is not submitted yet.".into(),
        };
        assert_eq!(guard(&request, cx), confirm);
        assert_eq!(guard(&linked_request, cx), confirm);

        let retargeted = PullCommits {
            merge_base: "new base".into(),
            head: commits.head.clone(),
        };
        assert!(key.current(&host, &retargeted, cx).is_empty());
        assert!(key.recover(&host, Some(&retargeted), cx).contains("First"));
        let account = crate::github::github(cx);
        let previous = account.read(cx).account.clone();
        account.update(cx, |account, _| account.account = signed_in("another"));
        let other_key = ReviewKey::new(account.read(cx), &remote.repo, pull.number).unwrap();
        assert!(other_key.current(&host, &commits, cx).is_empty());
        assert!(
            !other_key
                .recover(&host, Some(&commits), cx)
                .contains("First")
        );
        account.update(cx, |account, _| account.account = previous);

        key.set_submitting(true, cx);
        let changes = review_drafts::changes(cx);
        assert!(key.submitting(changes.read(cx)));
        key.add(&host, &commits, draft("Second"), cx).unwrap();
    });
    cx.update(|cx| assert_eq!(linked_files.read(cx).pending_count(), 2));
    drop(files);
    cx.update(|cx| {
        key.remove(&host, &commits, &[first_id], cx).unwrap();
        key.set_submitting(false, cx);
        let remaining = key.current(&host, &commits, cx);
        assert_ne!(remaining[0].id, first_id);
        assert_eq!(remaining[0].comment.body, "Second");
        assert_eq!(
            fake.saved_workspace_state(&extension_id()).unwrap()["filesListWidth"],
            300
        );
        assert_eq!(guard(&request, cx), CloseDecision::Allow);
    });
    cx.update(|cx| assert_eq!(linked_files.read(cx).pending_count(), 1));
}
