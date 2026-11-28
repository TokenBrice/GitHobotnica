//! A status bar item for the current branch's pull request: its number,
//! state and checks, opening it on click.

use crate::api::{CheckOutcome, PullSummary};
use crate::github::{GitHub, github, spawn_work};
use crate::remotes::{GitHubRemote, github_remotes};
use crate::router::{self, Open};
use crate::ui;
use gitcomet_extension_api::{RepositoryHandle, StateSubscription, WindowHost};
use gitcomet_state::model::{AppState, RepoId};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{Context, Entity, SharedString, Subscription, Task, Window, div};
use std::time::Duration;

/// What the item looks up: the active repository's branch, where it is
/// pushed, and the repository's GitHub remotes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct BranchKey {
    repo_id: RepoId,
    branch: String,
    upstream_remote: Option<String>,
    remotes: Vec<GitHubRemote>,
}

fn branch_key(state: &AppState) -> Option<BranchKey> {
    let repo_id = state.active_repo?;
    let repo = state.repos.iter().find(|repo| repo.id == repo_id)?;
    let branch = repo.head_branch.ready()?.clone();
    if branch.is_empty() || branch == "HEAD" {
        return None;
    }
    let upstream_remote = repo
        .branches
        .ready()
        .and_then(|branches| branches.iter().find(|candidate| candidate.name == branch))
        .and_then(|branch| branch.upstream.as_ref())
        .map(|upstream| upstream.remote.clone());
    let remotes = github_remotes(state, repo_id);
    (!remotes.is_empty()).then_some(BranchKey {
        repo_id,
        branch,
        upstream_remote,
        remotes,
    })
}

pub struct BranchStatus {
    window: WindowHost,
    github: Entity<GitHub>,
    key: Option<BranchKey>,
    found: Option<(RepositoryHandle, String, PullSummary)>,
    request: u64,
    _github: Subscription,
    _state: Option<StateSubscription>,
    _poll: Task<()>,
}

impl BranchStatus {
    pub fn new(window: WindowHost, cx: &mut Context<Self>) -> Self {
        let github = github(cx);
        let observe = cx.observe(&github, |this, _, cx| this.refresh(cx));
        let view = cx.weak_entity();
        let state = window
            .observe_selected(
                branch_key,
                move |_, key, cx| {
                    let key = key.clone();
                    let _ = view.update(cx, |this, cx| {
                        this.key = key;
                        this.found = None;
                        this.refresh(cx);
                    });
                },
                cx,
            )
            .ok();
        // Checks change without anything local changing: look again now and then.
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_secs(90))
                    .await;
                if this.update(cx, |this, cx| this.refresh(cx)).is_err() {
                    break;
                }
            }
        });
        let key = window.state(cx).ok().and_then(|state| branch_key(&state));
        let mut this = Self {
            window,
            github,
            key,
            found: None,
            request: 0,
            _github: observe,
            _state: state,
            _poll: poll,
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let client = self.github.read(cx).client();
        let repository = self.window.active_repository(cx).ok().flatten();
        let (Some(client), Some(key), Some(repository)) = (client, self.key.clone(), repository)
        else {
            self.found = None;
            cx.notify();
            return;
        };
        if repository.repo_id() != key.repo_id {
            return;
        }
        self.request += 1;
        let request = self.request;
        // The owner the branch is pushed to, to tell its pull request from a
        // fork's with the same branch name.
        let owner = key
            .upstream_remote
            .as_ref()
            .and_then(|name| key.remotes.iter().find(|remote| &remote.remote == name))
            .map(|remote| remote.repo.owner.clone());
        spawn_work(
            cx,
            move || {
                let mut searched = Vec::new();
                for remote in &key.remotes {
                    if searched.contains(&remote.repo) {
                        continue;
                    }
                    searched.push(remote.repo.clone());
                    let Ok(pulls) = client.pulls_for_branch(&remote.repo, &key.branch) else {
                        continue;
                    };
                    let found = pulls.into_iter().find(|pull| {
                        owner.as_ref().is_none_or(|owner| {
                            pull.head_repository_owner
                                .as_ref()
                                .is_some_and(|head| &head.login == owner)
                        })
                    });
                    if let Some(pull) = found {
                        return Some((remote.remote.clone(), pull));
                    }
                }
                None
            },
            move |this, found, cx| {
                if this.request == request {
                    this.found = found.map(|(remote, pull)| (repository, remote, pull));
                    cx.notify();
                }
            },
        );
    }
}

impl Render for BranchStatus {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let Some((_, _, pull)) = &self.found else {
            return div().id("gh-branch-pull");
        };
        let (icon, color, _) = ui::pull_state(theme, &pull.state, pull.is_draft);
        let checks = pull.checks().map(CheckOutcome::of_rollup);
        let title = match pull.title.char_indices().nth(40) {
            Some((cut, _)) => format!("{}…", &pull.title[..cut]),
            None => pull.title.clone(),
        };
        div()
            .id("gh-branch-pull")
            .flex()
            .items_center()
            .gap_1()
            .px_1()
            .cursor_pointer()
            .text_size(theme.ui_text(11.0))
            .text_color(theme.colors.foreground.secondary)
            .hover_style(move |style| style.text_color(theme.colors.foreground.primary))
            .on_click(cx.listener(|this, _, _, cx| {
                if let Some((repository, remote, pull)) = this.found.clone() {
                    router::show_pull(
                        &this.window,
                        &repository,
                        Open {
                            remote: Some(remote),
                            number: pull.number,
                        },
                        cx,
                    );
                }
            }))
            .child(ui::icon(icon, color, 12.0))
            .child(SharedString::from(format!("#{} {title}", pull.number)))
            .children(checks.map(|outcome| ui::checks_icon(theme, outcome, 12.0)))
    }
}
