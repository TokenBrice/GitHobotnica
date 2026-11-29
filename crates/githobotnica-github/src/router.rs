//! Finding the GitHub views of a repository, to show a pull request or an
//! issue from elsewhere (the status bar, a dialog, a command).

use crate::issues::IssuesView;
use crate::pulls::PullsView;
use gitcomet_extension_api::{ContributionId, RepositoryHandle, ViewTarget, WindowHost};
use gitcomet_ui_kit::gpui::{App, Global, WeakEntity, WindowId};
use std::collections::HashMap;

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
    pending_pulls: HashMap<RepositoryHandle, Open>,
    pending_issues: HashMap<RepositoryHandle, Open>,
}

impl Global for Router {}

pub fn show_pulls(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let _ = window.navigate(repository, ViewTarget::Extension(pulls_id()), cx);
}

pub fn show_issues(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let _ = window.navigate(repository, ViewTarget::Extension(issues_id()), cx);
}

/// Shows the Pull requests view with pull request `open` picked.
pub fn show_pull(window: &WindowHost, repository: &RepositoryHandle, open: Open, cx: &mut App) {
    let router = cx.default_global::<Router>();
    let live = router
        .pulls
        .iter()
        .find(|(handle, view)| handle == repository && view.upgrade().is_some())
        .map(|(_, view)| view.clone());
    match live {
        Some(view) => {
            let _ = view.update(cx, |view, cx| view.open(open, cx));
        }
        None => {
            router.pending_pulls.insert(repository.clone(), open);
        }
    }
    show_pulls(window, repository, cx);
}

/// Shows the Issues view with issue `open` picked.
pub fn show_issue(window: &WindowHost, repository: &RepositoryHandle, open: Open, cx: &mut App) {
    let router = cx.default_global::<Router>();
    let live = router
        .issues
        .iter()
        .find(|(handle, view)| handle == repository && view.upgrade().is_some())
        .map(|(_, view)| view.clone());
    match live {
        Some(view) => {
            let _ = view.update(cx, |view, cx| view.open(open, cx));
        }
        None => {
            router.pending_issues.insert(repository.clone(), open);
        }
    }
    show_issues(window, repository, cx);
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
    router.pending_pulls.retain(|handle, _| !closed(handle));
    router.pending_issues.retain(|handle, _| !closed(handle));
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
    for view in pulls {
        view.update(cx, |view, cx| view.suspend_reads(cx));
    }
    for view in issues {
        view.update(cx, |view, cx| view.suspend_reads(cx));
    }
}
