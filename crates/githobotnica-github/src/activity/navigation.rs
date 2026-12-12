//! Selecting a tab is asynchronous. Wait for the host's lifetime-checked
//! activation event before asking its panes to reveal the destination.
use super::{Windows, remote};
use crate::{api::RepoRef, remotes::github_remotes, router, util};
use gitcomet_core::domain::CommitId;
use gitcomet_extension_api::{RepositoryHandle, WindowHost};
use gitcomet_state::msg::Msg;
use gitcomet_ui_kit::gpui::App;

pub(super) enum Destination {
    History(CommitId),
    Pull(remote::Pull),
    Actions(RepoRef, String),
}

impl Destination {
    pub(super) fn visit(self, host: &WindowHost, handle: &RepositoryHandle, cx: &mut App) {
        if host.check(handle, cx).is_err() {
            return;
        }
        if host.active_repository(cx).ok().flatten().as_ref() == Some(handle) {
            self.reveal(host, handle, cx);
        } else {
            let repo_id = handle.repo_id();
            if host.dispatch(Msg::SetActiveRepo { repo_id }, cx).is_ok() {
                cx.default_global::<Windows>()
                    .0
                    .entry(host.id())
                    .or_default()
                    .pending = Some((handle.clone(), self));
            }
        }
    }

    fn reveal(self, host: &WindowHost, handle: &RepositoryHandle, cx: &mut App) {
        let remote_for = |repo: &RepoRef| {
            let state = host.state(cx).ok()?;
            github_remotes(&state, handle.repo_id())
                .into_iter()
                .find(|r| {
                    r.repo.host == repo.host && r.repo.slug().eq_ignore_ascii_case(&repo.slug())
                })
                .map(|r| r.remote)
        };
        match self {
            Self::History(id) => {
                // A newly activated pane can still have the old tab's list
                // plan. Select an already loaded full ID directly, as the
                // History pane does. Reveal handles scrolling and other scopes.
                if host.state(cx).is_ok_and(|state| {
                    state.repos.iter().any(|repo| {
                        repo.id == handle.repo_id()
                            && repo.history_state.log.ready().is_some_and(|page| {
                                page.commits.iter().any(|commit| commit.id == id)
                            })
                    })
                }) {
                    let _ = host.dispatch(
                        Msg::SelectCommit {
                            repo_id: handle.repo_id(),
                            request_id: None,
                            commit_id: id.clone(),
                        },
                        cx,
                    );
                }
                let _ = host.reveal_commit(handle, &id, cx);
            }
            Self::Pull(pull) => {
                if let Some(remote) = remote_for(&pull.repo) {
                    router::show_pull(
                        host,
                        handle,
                        router::Open {
                            remote: Some(remote),
                            number: pull.number,
                        },
                        cx,
                    );
                } else {
                    util::open_https_url(host, &pull.url, cx);
                }
            }
            Self::Actions(repo, oid) => {
                if let Some(remote) = remote_for(&repo) {
                    router::show_commit_actions(host, handle, Some(remote), oid, cx);
                } else {
                    let _ = host.report_error(
                        "GitHub remote changed. Refresh Activity and try again.",
                        Vec::new(),
                        cx,
                    );
                }
            }
        }
    }
}

pub(super) fn activated(host: &WindowHost, active: Option<&RepositoryHandle>, cx: &mut App) {
    if let Some((handle, destination)) = cx
        .default_global::<Windows>()
        .0
        .get_mut(&host.id())
        .and_then(|state| state.pending.take())
        && Some(&handle) == active
        && host.active_repository(cx).ok().flatten().as_ref() == Some(&handle)
    {
        // Restored and parked tabs can be active while their backend and
        // initial history are still being loaded. An earlier reveal can be
        // discarded when the host installs the initial selection.
        if host.state(cx).is_ok_and(|state| {
            state.repos.iter().any(|repo| {
                use gitcomet_state::model::Loadable;
                repo.id == handle.repo_id()
                    && (repo.is_backend_parked()
                        || matches!(repo.open, Loadable::Loading | Loadable::NotLoaded)
                        || (matches!(destination, Destination::History(_))
                            && matches!(
                                repo.history_state.log,
                                Loadable::Loading | Loadable::NotLoaded
                            )))
            })
        }) {
            cx.default_global::<Windows>()
                .0
                .entry(host.id())
                .or_default()
                .pending = Some((handle, destination));
        } else {
            destination.reveal(host, &handle, cx);
        }
    }
}

pub(super) fn resume(host: &WindowHost, cx: &mut App) {
    let waiting = cx
        .try_global::<Windows>()
        .and_then(|all| all.0.get(&host.id()))
        .and_then(|state| state.pending.as_ref());
    if let Some((handle, _)) = waiting
        && let Ok(Some(active)) = host.active_repository(cx)
        && *handle == active
    {
        activated(host, Some(&active), cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcomet_extension_api::fake_host::{FakeWindowHost, HostRequest};

    #[gpui::test]
    fn only_reveal_once_the_exact_repository_is_active(cx: &mut gpui::TestAppContext) {
        let fake = FakeWindowHost::new(gpui::WindowId::from(2));
        let a = fake.open_repository("/fixture/a");
        let b = fake.open_repository("/fixture/b");
        let host = fake.host();
        let id = CommitId("abc".into());
        cx.update(|cx| {
            Destination::History(id.clone()).visit(&host, &a, cx);
            assert!(fake.requests().is_empty());
            assert!(matches!(
                fake.take_dispatched().as_slice(),
                [Msg::SetActiveRepo { repo_id }] if *repo_id == a.repo_id()
            ));
            let mut state = gitcomet_state::model::AppState::default();
            state
                .repos
                .push(gitcomet_state::model::RepoState::new_opening(
                    a.repo_id(),
                    gitcomet_core::domain::RepoSpec {
                        workdir: a.workdir().to_owned(),
                    },
                ));
            fake.set_state(std::sync::Arc::new(state), cx);
            fake.select_repository(&a);
            activated(&host, Some(&a), cx);
            assert!(fake.requests().is_empty());
            fake.set_state(std::sync::Arc::default(), cx);
            resume(&host, cx);
            activated(&host, Some(&a), cx);
            assert!(matches!(
                fake.requests().as_slice(),
                [HostRequest::RevealCommit { .. }]
            ));
            Destination::History(id.clone()).visit(&host, &b, cx);
            activated(&host, Some(&a), cx);
            fake.select_repository(&b);
            activated(&host, Some(&b), cx);
            assert_eq!(fake.requests().len(), 1);
        });
    }
}
