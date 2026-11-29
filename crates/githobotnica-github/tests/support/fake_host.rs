use crate::api::{Client, PullPage, RepoRef};
use crate::auth::{SecretToken, TokenSource};
use crate::bare_remote_tests::git;
use crate::files::FilesView;
use crate::github::{Account, github};
use crate::remotes::GitHubRemote;
use crate::{GitHubExtension, extension_id, router, search_list};
use gitcomet_core::domain::{Remote, RepoSpec};
use gitcomet_extension_api::fake_host::{FakeWindowHost, HostRequest};
use gitcomet_extension_api::{
    CloseDecision, CloseRequest, CloseScope, CommandContext, ContributionId, Extension, Registry,
    RepositoryViewContext, SettingsPageContext, ShellEvent, ViewTarget,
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
        [id("pulls"), id("issues")]
    );
    for command in [
        "show-pulls",
        "show-issues",
        "open-branch-pull",
        "go-to-pull",
        "refresh-pulls",
        "refresh-issues",
        "create-pull",
        "open-on-github",
    ] {
        assert!(registry.command(&id(command)).unwrap().requires_repository);
    }
    assert_eq!(registry.commands().len(), 8);
    assert_eq!(
        registry
            .key_bindings()
            .iter()
            .map(|binding| (binding.keystrokes.as_ref(), binding.command.clone()))
            .collect::<Vec<_>>(),
        [
            ("secondary-alt-p", id("show-pulls")),
            ("secondary-alt-i", id("show-issues"))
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

#[gpui::test]
fn pending_comment_requires_confirmation_until_the_files_view_closes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    const ISOLATED: &str = "GITHOBOTNICA_TEST_ISOLATED_ACCOUNT";
    if std::env::var_os(ISOLATED).is_none() {
        // Account discovery uses process-wide settings. Isolate it from real credentials.
        let config = dir.path().join("empty-gitconfig");
        std::fs::write(&config, "").unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                concat!(
                    module_path!(),
                    "::pending_comment_requires_confirmation_until_the_files_view_closes"
                )
                .split_once("::")
                .unwrap()
                .1,
            ])
            .env(ISOLATED, "1")
            .env("GH_CONFIG_DIR", dir.path())
            .env("GIT_CONFIG_GLOBAL", config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("GIT_CONFIG_COUNT")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GH_HOST")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .output()
            .unwrap();
        let transcript = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && transcript.contains("1 passed"),
            "{transcript}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    cx.executor().allow_parking();
    git(dir.path(), &["init", "--initial-branch=main"]);
    git(dir.path(), &["commit", "--allow-empty", "-m", "base"]);
    let base = git(dir.path(), &["rev-parse", "HEAD"]);
    git(dir.path(), &["commit", "--allow-empty", "-m", "head"]);
    let head = git(dir.path(), &["rev-parse", "HEAD"]);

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
    let repository = fake.open_repository(dir.path());
    let other = fake.open_repository("/fixture/other");
    let context = RepositoryViewContext {
        window: host.clone(),
        repository: repository.clone(),
    };
    let registry = registry();
    let guard = &registry.close_guards()[0].1;
    let check = |scope, repository| CloseRequest {
        scope,
        window: host.clone(),
        repository,
    };
    let request = check(CloseScope::Repository, Some(repository));
    let client = Client::new(SecretToken::new("fixture-token".into()));
    let account = cx.update(github);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if cx.update(|cx| matches!(account.read(cx).account, Account::SignedOut(_))) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "isolated credential lookup did not finish"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let files = cx.update(|cx| {
        account.update(cx, |github, _| github.account = Account::SignedIn {
            client, login: "fixture".into(), source: TokenSource::Environment("GH_TOKEN"),
        });
        host.set_workspace_state(&extension_id(), json!({
            "pendingReviews": {
                "github.com/fixture/project#123": {
                    "head": head,
                    "comments": [{ "path": "src/history.rs", "left": false, "line": 17, "body": "Pending" }]
                }
            }
        }), cx).unwrap().unwrap();
        assert_eq!(guard(&request, cx), CloseDecision::Allow);
        cx.new(|cx| FilesView::new(context, GitHubRemote {
            remote: "origin".into(), repo: RepoRef::new("fixture", "project"), default_branch: None,
        }, &pull, WeakEntity::new_invalid(), cx))
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        if cx.update(|cx| files.read(cx).pending_count() == 1) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "local pull did not restore its saved comment"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    cx.update(|cx| {
        let confirm = CloseDecision::Confirm {
            reason: "1 review comment is not submitted yet.".into(),
        };
        assert_eq!(guard(&request, cx), confirm);
        assert_eq!(guard(&check(CloseScope::Window, None), cx), confirm);
        assert_eq!(
            guard(&check(CloseScope::Repository, Some(other)), cx),
            CloseDecision::Allow
        );
    });
    drop(files);
    cx.update(|cx| assert_eq!(guard(&request, cx), CloseDecision::Allow));
}
