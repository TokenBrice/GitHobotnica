//! Finding the GitHub views of a repository, to show a pull request or an
//! issue or workflow run from elsewhere, and stepping
//! Back and Forward through what they showed.

use crate::actions::{OpenActions, view::ActionsView};
use crate::api::{PullSummary, RepoRef};
use crate::issues::IssuesView;
use crate::pulls::PullsView;
use crate::remotes::github_remotes;
use crate::ui;
use gitcomet_extension_api::{
    ContributionId, HostedAction, HostedMenuItem, RepositoryHandle, ViewNavigation, ViewTarget,
    WindowHost,
};
use gitcomet_ui_kit::gpui::{App, Entity, Global, WeakEntity, Window, WindowId, point};
use gitcomet_ui_kit::ui_scale::UiScale;
use std::collections::{HashMap, HashSet};

pub fn pulls_id() -> ContributionId {
    crate::extension_id()
        .contribution("pulls")
        .expect("the view id is valid")
}

pub fn issues_id() -> ContributionId {
    crate::extension_id()
        .contribution("issues")
        .expect("the view id is valid")
}

pub fn actions_id() -> ContributionId {
    crate::extension_id()
        .contribution("actions")
        .expect("the view id is valid")
}

/// The GitHub settings page.
pub fn settings_id() -> ContributionId {
    crate::extension_id()
        .contribution("account")
        .expect("the settings page id is valid")
}

/// What to open once a view is built: a pull request on a remote (the
/// view's own when `None`), or an issue.
#[derive(Clone, Debug)]
pub struct Open {
    pub remote: Option<String>,
    pub number: u64,
}

#[derive(Default)]
struct Router {
    pulls: Vec<(RepositoryHandle, WeakEntity<PullsView>)>,
    issues: Vec<(RepositoryHandle, WeakEntity<IssuesView>)>,
    actions: Vec<(RepositoryHandle, WeakEntity<ActionsView>)>,
    pending_pulls: HashMap<RepositoryHandle, Open>,
    pending_issues: HashMap<RepositoryHandle, Open>,
    pending_actions: HashMap<RepositoryHandle, OpenActions>,
    pending_dispatch: HashSet<RepositoryHandle>,
    /// Pull requests views to open with their search field focused.
    pending_search: HashSet<RepositoryHandle>,
    /// Branches whose pull request a Pull requests view finds once built.
    pending_branch: HashMap<RepositoryHandle, BranchPull>,
}

impl Global for Router {}

pub fn show_pulls(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let _ = window.navigate(repository, ViewTarget::Extension(pulls_id()), cx);
}

pub fn show_issues(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let _ = window.navigate(repository, ViewTarget::Extension(issues_id()), cx);
}

pub fn show_actions(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let _ = window.navigate(repository, ViewTarget::Extension(actions_id()), cx);
}

/// The repository's Pull requests view, if built.
pub fn pulls_view(repository: &RepositoryHandle, cx: &App) -> Option<Entity<PullsView>> {
    cx.try_global::<Router>()?
        .pulls
        .iter()
        .filter(|(handle, _)| handle == repository)
        .find_map(|(_, view)| view.upgrade())
}

/// The repository's Issues view, if built.
pub fn issues_view(repository: &RepositoryHandle, cx: &App) -> Option<Entity<IssuesView>> {
    cx.try_global::<Router>()?
        .issues
        .iter()
        .filter(|(handle, _)| handle == repository)
        .find_map(|(_, view)| view.upgrade())
}

pub fn actions_view(repository: &RepositoryHandle, cx: &App) -> Option<Entity<ActionsView>> {
    cx.try_global::<Router>()?
        .actions
        .iter()
        .filter(|(handle, _)| handle == repository)
        .find_map(|(_, view)| view.upgrade())
}

pub fn show_action_run(
    window: &WindowHost,
    repository: &RepositoryHandle,
    target: OpenActions,
    cx: &mut App,
) {
    match actions_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.open(target, cx)),
        None => {
            cx.default_global::<Router>()
                .pending_actions
                .insert(repository.clone(), target);
        }
    }
    show_actions(window, repository, cx);
}

pub fn show_commit_actions(
    window: &WindowHost,
    repository: &RepositoryHandle,
    remote: Option<String>,
    head_sha: String,
    cx: &mut App,
) {
    show_action_run(
        window,
        repository,
        OpenActions::Commit { remote, head_sha },
        cx,
    );
}

pub fn refresh_actions(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    match actions_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.load(cx)),
        None => show_actions(window, repository, cx),
    }
}

pub fn dispatch_workflow(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    match actions_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.open_dispatch(cx)),
        None => {
            cx.default_global::<Router>()
                .pending_dispatch
                .insert(repository.clone());
        }
    }
    show_actions(window, repository, cx);
}

/// Shows the Pull requests view with pull request `open` picked.
pub fn show_pull(window: &WindowHost, repository: &RepositoryHandle, open: Open, cx: &mut App) {
    match pulls_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.open(open, cx)),
        None => {
            cx.default_global::<Router>()
                .pending_pulls
                .insert(repository.clone(), open);
        }
    }
    show_pulls(window, repository, cx);
}

/// Shows the Issues view with issue `open` picked.
pub fn show_issue(window: &WindowHost, repository: &RepositoryHandle, open: Open, cx: &mut App) {
    match issues_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.open(open, cx)),
        None => {
            cx.default_global::<Router>()
                .pending_issues
                .insert(repository.clone(), open);
        }
    }
    show_issues(window, repository, cx);
}

/// Loads the repository's pull requests again, keeping the rows up, or
/// shows the view when it was never built.
pub fn refresh_pulls(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    match pulls_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.load(cx)),
        None => show_pulls(window, repository, cx),
    }
}

/// Loads the repository's issues again, as [`refresh_pulls`] does.
pub fn refresh_issues(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    match issues_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.load(cx)),
        None => show_issues(window, repository, cx),
    }
}

/// Shows the Pull requests view with its search field focused.
pub fn show_pulls_search(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    match pulls_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.request_search_focus(cx)),
        None => {
            cx.default_global::<Router>()
                .pending_search
                .insert(repository.clone());
        }
    }
    show_pulls(window, repository, cx);
}

#[derive(Clone)]
pub(crate) struct BranchPull {
    pub repo: RepoRef,
    pub branch: String,
}

impl BranchPull {
    pub fn matches(&self, pull: &PullSummary) -> bool {
        pull.state == "OPEN"
            && pull.head_ref_name == self.branch
            && pull
                .head_repository
                .as_ref()
                .is_some_and(|head| head.name_with_owner.eq_ignore_ascii_case(&self.repo.slug()))
    }
}

/// Shows the open pull request of the checked-out branch.
pub fn show_branch_pull(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let Some(branch) = pushed_branch(window, repository, cx) else {
        let _ = window.report_error(
            "Check out a branch that tracks a GitHub remote to find its pull request.",
            Vec::new(),
            cx,
        );
        return;
    };
    match pulls_view(repository, cx) {
        Some(view) => view.update(cx, |view, cx| view.find_branch_pull(branch, cx)),
        None => {
            cx.default_global::<Router>()
                .pending_branch
                .insert(repository.clone(), branch);
        }
    }
    show_pulls(window, repository, cx);
}

/// The checked-out branch under its name on its remote, where it tracks one.
fn pushed_branch(
    window: &WindowHost,
    repository: &RepositoryHandle,
    cx: &App,
) -> Option<BranchPull> {
    let state = window.state(cx).ok()?;
    let repo = state
        .repos
        .iter()
        .find(|repo| repo.id == repository.repo_id())?;
    let branch = repo.head_branch.ready()?.clone();
    if branch.is_empty() || branch == "HEAD" {
        return None;
    }
    let upstream = repo
        .branches
        .ready()
        .and_then(|branches| branches.iter().find(|candidate| candidate.name == branch))
        .and_then(|branch| branch.upstream.as_ref())?;
    let remote = github_remotes(&state, repo.id)
        .into_iter()
        .find(|remote| remote.remote == upstream.remote)?;
    Some(BranchPull {
        repo: remote.repo,
        branch: upstream.branch.clone(),
    })
}

/// A quick switcher over the first open pull requests the list holds, or
/// the list's search when it holds none.
pub fn go_to_pull(
    host: &WindowHost,
    window: &mut Window,
    repository: &RepositoryHandle,
    cx: &mut App,
) {
    let pulls = pulls_view(repository, cx)
        .map(|view| view.read(cx).open_pulls(9))
        .unwrap_or_default();
    if pulls.is_empty() {
        show_pulls_search(host, repository, cx);
        return;
    }
    let mut items: Vec<HostedMenuItem> = pulls
        .into_iter()
        .map(|(number, title)| {
            let host = host.clone();
            let repository = repository.clone();
            let title = match title.char_indices().nth(64) {
                Some((cut, _)) => format!("{}…", &title[..cut]),
                None => title,
            };
            HostedMenuItem::action(HostedAction::new(
                format!("#{number}  {title}"),
                move |cx| {
                    show_pull(
                        &host,
                        &repository,
                        Open {
                            remote: None,
                            number,
                        },
                        cx,
                    )
                },
            ))
            .with_icon(ui::ICON_PULL)
        })
        .collect();
    let search_host = host.clone();
    let search_repository = repository.clone();
    items.push(HostedMenuItem::Separator);
    items.push(
        HostedMenuItem::action(HostedAction::new("Search pull requests…", move |cx| {
            show_pulls_search(&search_host, &search_repository, cx)
        }))
        .with_icon(ui::ICON_SEARCH),
    );
    let viewport = window.viewport_size();
    let scale = UiScale::current(cx);
    let left = viewport.width / 2.0 - scale.px(180.0);
    let anchor = point(left.max(scale.px(8.0)), scale.px(72.0));
    let _ = host.open_menu(anchor, items, cx);
}

/// Back and Forward (and the mouse's side buttons) step through the pull
/// requests the view showed.
pub fn pulls_navigation() -> ViewNavigation {
    ViewNavigation::new(
        |context, cx| {
            pulls_view(&context.repository, cx).is_some_and(|view| view.read(cx).can_back())
        },
        |context, cx| {
            pulls_view(&context.repository, cx).is_some_and(|view| view.read(cx).can_forward())
        },
        |context, cx| {
            if let Some(view) = pulls_view(&context.repository, cx) {
                view.update(cx, |view, cx| view.go_back(cx));
            }
        },
        |context, cx| {
            if let Some(view) = pulls_view(&context.repository, cx) {
                view.update(cx, |view, cx| view.go_forward(cx));
            }
        },
    )
}

/// Back and Forward through the issues the view showed.
pub fn issues_navigation() -> ViewNavigation {
    ViewNavigation::new(
        |context, cx| {
            issues_view(&context.repository, cx).is_some_and(|view| view.read(cx).can_back())
        },
        |context, cx| {
            issues_view(&context.repository, cx).is_some_and(|view| view.read(cx).can_forward())
        },
        |context, cx| {
            if let Some(view) = issues_view(&context.repository, cx) {
                view.update(cx, |view, cx| view.go_back(cx));
            }
        },
        |context, cx| {
            if let Some(view) = issues_view(&context.repository, cx) {
                view.update(cx, |view, cx| view.go_forward(cx));
            }
        },
    )
}

pub fn actions_navigation() -> ViewNavigation {
    ViewNavigation::new(
        |context, cx| {
            actions_view(&context.repository, cx).is_some_and(|view| view.read(cx).can_back())
        },
        |context, cx| {
            actions_view(&context.repository, cx).is_some_and(|view| view.read(cx).can_forward())
        },
        |context, cx| {
            if let Some(view) = actions_view(&context.repository, cx) {
                view.update(cx, |view, cx| view.go_back(cx));
            }
        },
        |context, cx| {
            if let Some(view) = actions_view(&context.repository, cx) {
                view.update(cx, |view, cx| view.go_forward(cx));
            }
        },
    )
}

/// Records a new Pull requests view and hands it what it should open.
pub fn register_pulls(
    repository: &RepositoryHandle,
    view: WeakEntity<PullsView>,
    cx: &mut App,
) -> Option<Open> {
    let router = cx.default_global::<Router>();
    router.pulls.retain(|(_, view)| view.upgrade().is_some());
    router.pulls.push((repository.clone(), view));
    router.pending_pulls.remove(repository)
}

pub fn register_issues(
    repository: &RepositoryHandle,
    view: WeakEntity<IssuesView>,
    cx: &mut App,
) -> Option<Open> {
    let router = cx.default_global::<Router>();
    router.issues.retain(|(_, view)| view.upgrade().is_some());
    router.issues.push((repository.clone(), view));
    router.pending_issues.remove(repository)
}

pub fn register_actions(
    repository: &RepositoryHandle,
    view: WeakEntity<ActionsView>,
    cx: &mut App,
) -> (Option<OpenActions>, bool) {
    let router = cx.default_global::<Router>();
    router.actions.retain(|(_, view)| view.upgrade().is_some());
    router.actions.push((repository.clone(), view));
    (
        router.pending_actions.remove(repository),
        router.pending_dispatch.remove(repository),
    )
}

/// Whether a new Pull requests view should focus its search.
pub(crate) fn take_pending_search(repository: &RepositoryHandle, cx: &mut App) -> bool {
    cx.default_global::<Router>()
        .pending_search
        .remove(repository)
}

/// The branch whose pull request a new Pull requests view should find.
pub(crate) fn take_pending_branch(
    repository: &RepositoryHandle,
    cx: &mut App,
) -> Option<BranchPull> {
    cx.default_global::<Router>()
        .pending_branch
        .remove(repository)
}

pub(crate) fn close_repository(repository: &RepositoryHandle, cx: &mut App) {
    prune(cx, |handle| handle == repository);
}

pub(crate) fn close_window(window: WindowId, cx: &mut App) {
    prune(cx, |handle| handle.window() == window);
}

fn prune(cx: &mut App, closed: impl Fn(&RepositoryHandle) -> bool) {
    suspend_matching_reads(&closed, cx);
    if !cx.has_global::<Router>() {
        return;
    }
    let router = cx.global_mut::<Router>();
    router
        .pulls
        .retain(|(handle, view)| !closed(handle) && view.upgrade().is_some());
    router
        .issues
        .retain(|(handle, view)| !closed(handle) && view.upgrade().is_some());
    router
        .actions
        .retain(|(handle, view)| !closed(handle) && view.upgrade().is_some());
    router.pending_pulls.retain(|handle, _| !closed(handle));
    router.pending_issues.retain(|handle, _| !closed(handle));
    router.pending_actions.retain(|handle, _| !closed(handle));
    router.pending_dispatch.retain(|handle| !closed(handle));
    router.pending_search.retain(|handle| !closed(handle));
    router.pending_branch.retain(|handle, _| !closed(handle));
}

pub(crate) fn suspend_reads(window: WindowId, active: Option<&RepositoryHandle>, cx: &mut App) {
    suspend_matching_reads(
        |handle| handle.window() == window && Some(handle) != active,
        cx,
    );
}

fn suspend_matching_reads(hidden: impl Fn(&RepositoryHandle) -> bool, cx: &mut App) {
    let Some(router) = cx.try_global::<Router>() else {
        return;
    };
    let pulls: Vec<_> = router
        .pulls
        .iter()
        .filter(|(handle, _)| hidden(handle))
        .filter_map(|(_, view)| view.upgrade())
        .collect();
    let issues: Vec<_> = router
        .issues
        .iter()
        .filter(|(handle, _)| hidden(handle))
        .filter_map(|(_, view)| view.upgrade())
        .collect();
    let actions: Vec<_> = router
        .actions
        .iter()
        .filter(|(handle, _)| hidden(handle))
        .filter_map(|(_, view)| view.upgrade())
        .collect();
    for view in pulls {
        view.update(cx, |view, cx| view.suspend_reads(cx));
    }
    for view in issues {
        view.update(cx, |view, cx| view.suspend_reads(cx));
    }
    for view in actions {
        view.update(cx, |view, cx| view.suspend_reads(cx));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcomet_extension_api::fake_host::{FakeWindowHost, HostRequest};

    #[gpui::test]
    fn actions_delivers_pending_targets_once_to_the_right_repository(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = FakeWindowHost::new(WindowId::from(7));
        let repository = fake.open_repository("/fixture/project");
        let other = fake.open_repository("/fixture/other");
        let target = OpenActions::Run {
            remote: Some("origin".into()),
            run_id: 42,
            job_id: Some(63),
        };
        cx.update(|cx| {
            let host = fake.host();
            show_action_run(&host, &repository, target.clone(), cx);
            dispatch_workflow(&host, &repository, cx);
            assert_eq!(
                register_actions(&other, WeakEntity::new_invalid(), cx),
                (None, false)
            );
            assert_eq!(
                register_actions(&repository, WeakEntity::new_invalid(), cx),
                (Some(target), true)
            );
            assert_eq!(
                register_actions(&repository, WeakEntity::new_invalid(), cx),
                (None, false)
            );
            show_commit_actions(&host, &other, None, "abc1234".into(), cx);
            close_repository(&other, cx);
            assert_eq!(
                register_actions(&other, WeakEntity::new_invalid(), cx),
                (None, false)
            );
        });
        assert!(fake.requests().iter().any(|request| matches!(
            request,
            HostRequest::Navigate { repository: destination, target: ViewTarget::Extension(id) }
                if destination == &repository && id == &actions_id()
        )));
    }

    #[test]
    fn branch_lookup_matches_the_repository_even_when_the_owner_and_branch_match() {
        let branch = BranchPull {
            repo: RepoRef::new("octo", "project"),
            branch: "feature".into(),
        };
        let pull = |repo: &str, head: &str| {
            serde_json::from_value(serde_json::json!({
                "number": 1, "title": "Change", "url": "https://github.com/base/project/pull/1",
                "state": "OPEN", "isDraft": false, "updatedAt": "", "headRefName": head,
                "baseRefName": "main", "headRepository": { "nameWithOwner": repo },
                "comments": { "totalCount": 0 }, "commits": { "nodes": [] }
            }))
            .unwrap()
        };
        assert!(branch.matches(&pull("Octo/Project", "feature")));
        assert!(!branch.matches(&pull("octo/other", "feature")));
        assert!(!branch.matches(&pull("octo/project", "other")));
    }
}
