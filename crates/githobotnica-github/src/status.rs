//! Shared pull request and check status for branches shown in the status bar.

use crate::api::{BranchPull, BranchPulls, CheckOutcome, Client, RepoRef};
use crate::github::{CancellableTask, GitHub, github, spawn_work_cancellable};
use crate::remotes::{GitHubRemote, github_remotes};
use crate::router::{self, Open};
use crate::ui;
use gitcomet_extension_api::{RepositoryHandle, StateSubscription, WindowHost};
use gitcomet_state::model::{AppState, RepoId};
use gitcomet_ui_kit::components::{Button, ButtonStyle};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    App, Context, Entity, Global, SharedString, Subscription, Task, Window, WindowId, div,
};
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use lru::LruCache;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
struct BranchKey {
    repo_id: RepoId,
    branch: String,
    head_repo: Option<RepoRef>,
    remotes: Vec<GitHubRemote>,
}

fn branch_key(state: &AppState) -> Option<BranchKey> {
    let repo_id = state.active_repo?;
    let repo = state.repos.iter().find(|repo| repo.id == repo_id)?;
    let branch = repo.head_branch.ready()?.clone();
    let remotes = github_remotes(state, repo_id);
    if branch.is_empty()
        || matches!(branch.as_str(), "HEAD" | "main" | "master" | "dev")
        || remotes.is_empty()
        || remotes
            .iter()
            .any(|remote| remote.default_branch.as_deref() == Some(&branch))
    {
        return None;
    }
    let upstream = repo
        .branches
        .ready()
        .and_then(|branches| branches.iter().find(|candidate| candidate.name == branch))
        .and_then(|branch| branch.upstream.as_ref());
    let tracked = upstream.and_then(|upstream| {
        remotes
            .iter()
            .find(|remote| remote.remote == upstream.remote)
    });
    let branch = upstream
        .filter(|_| tracked.is_some())
        .map_or(branch, |upstream| upstream.branch.clone());
    if matches!(branch.as_str(), "main" | "master" | "dev")
        || remotes
            .iter()
            .any(|remote| remote.default_branch.as_deref() == Some(&branch))
    {
        return None;
    }
    let head_repo = tracked
        .or_else(|| remotes.iter().find(|remote| remote.remote == "origin"))
        .map(|remote| remote.repo.clone());
    Some(BranchKey {
        repo_id,
        branch,
        head_repo,
        remotes,
    })
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct RemoteBranch {
    repo: RepoRef,
    owner: String,
    branch: String,
}

#[derive(Clone, Default)]
struct BranchResult {
    etag: Option<String>,
    pull: Option<BranchPull>,
    checks: Option<CheckOutcome>,
}

impl BranchResult {
    fn apply_pulls(&mut self, pulls: BranchPulls) {
        if let BranchPulls::Updated { pull, etag } = pulls {
            if self.pull.as_ref().map(BranchPull::head_sha)
                != pull.as_ref().map(BranchPull::head_sha)
            {
                self.checks = None;
            }
            self.pull = pull;
            self.etag = etag;
        }
    }

    fn poll(mut self, client: &Client, key: &RemoteBranch) -> crate::api::Result<Self> {
        self.apply_pulls(client.pulls_for_branch(
            &key.repo,
            &key.owner,
            &key.branch,
            self.etag.as_deref(),
        )?);
        // Updating checks does not change the pull list's ETag.
        if let Some(pull) = &self.pull
            && !client.background_paused()
            && let Ok(rollup) = client.pull_check_rollup(&key.repo, pull.number, pull.head_sha())
        {
            self.checks = rollup.map(|rollup| CheckOutcome::of_rollup(&rollup.state));
        }
        Ok(self)
    }
}

struct Entry {
    result: BranchResult,
    due: Instant,
    task: Option<CancellableTask>,
}

struct BranchCache {
    session: u64,
    entries: LruCache<RemoteBranch, Entry>,
    active: HashMap<WindowId, Vec<RemoteBranch>>,
}

struct SharedBranches(Entity<BranchCache>);

impl Global for SharedBranches {}

fn shared_branches(cx: &mut App) -> Entity<BranchCache> {
    if let Some(shared) = cx.try_global::<SharedBranches>() {
        return shared.0.clone();
    }
    let cache = cx.new(|_| BranchCache {
        session: 0,
        entries: LruCache::new(NonZeroUsize::new(128).unwrap()),
        active: HashMap::new(),
    });
    cx.set_global(SharedBranches(cache.clone()));
    cache
}

pub(crate) fn close_window(window: WindowId, cx: &mut App) {
    if let Some(cache) = cx
        .try_global::<SharedBranches>()
        .map(|cache| cache.0.clone())
    {
        cache.update(cx, |cache, _| cache.watch(window, Vec::new()));
    }
}

impl BranchCache {
    fn watch(&mut self, window: WindowId, keys: Vec<RemoteBranch>) {
        if self
            .active
            .get(&window)
            .map(Vec::as_slice)
            .unwrap_or_default()
            == keys
        {
            return;
        }
        if keys.is_empty() {
            self.active.remove(&window);
        } else {
            self.active.insert(window, keys);
        }
        for (key, entry) in self.entries.iter_mut() {
            if entry.task.is_some() && !self.active.values().any(|branches| branches.contains(key))
            {
                entry.task = None;
            }
        }
    }

    fn get(
        &mut self,
        client: &Client,
        key: RemoteBranch,
        active: bool,
        cx: &mut Context<Self>,
    ) -> BranchResult {
        if self.session != client.session() {
            self.session = client.session();
            self.entries.clear();
        }
        let entry = self.entries.get_or_insert_mut(key.clone(), || Entry {
            result: BranchResult::default(),
            due: Instant::now(),
            task: None,
        });
        if active
            && !client.background_paused()
            && entry.task.is_none()
            && entry.due <= Instant::now()
        {
            let client = client.clone();
            let request = key.clone();
            let previous = entry.result.clone();
            entry.task = Some(spawn_work_cancellable(
                cx,
                move |cancel| previous.poll(&client.with_cancel(cancel), &request),
                move |cache, result, cx| {
                    let Some(entry) = cache.entries.peek_mut(&key) else {
                        return;
                    };
                    let interval = match result {
                        Ok(result) => {
                            let interval = match result.checks {
                                Some(CheckOutcome::Pending) => 20,
                                _ => 100,
                            };
                            entry.result = result;
                            interval
                        }
                        Err(_) => 20,
                    };
                    entry.due = Instant::now() + Duration::from_secs(interval);
                    entry.task = None;
                    cx.notify();
                },
            ));
        }
        entry.result.clone()
    }
}

type Found = (RepositoryHandle, String, BranchPull, Option<CheckOutcome>);

pub struct BranchStatus {
    window: WindowHost,
    github: Entity<GitHub>,
    cache: Entity<BranchCache>,
    key: Option<BranchKey>,
    found: Option<Found>,
    active: bool,
    _github: Subscription,
    _cache: Subscription,
    _activation: Subscription,
    _state: Option<StateSubscription>,
    _poll: Task<()>,
}

impl BranchStatus {
    pub fn new(host: WindowHost, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let github = github(cx);
        let cache = shared_branches(cx);
        let observe = cx.observe(&github, |this, _, cx| {
            this.found = None;
            this.refresh(cx);
            cx.notify();
        });
        let cache_observer = cx.observe(&cache, |this, _, cx| this.refresh(cx));
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            this.active = window.is_window_active();
            this.refresh(cx);
        });
        let view = cx.weak_entity();
        let state = host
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
        let poll = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                if this
                    .update(cx, |this, cx| {
                        if this.active {
                            this.refresh(cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        });
        let key = host.state(cx).ok().and_then(|state| branch_key(&state));
        let mut this = Self {
            window: host,
            github,
            cache,
            key,
            found: None,
            active: window.is_window_active(),
            _github: observe,
            _cache: cache_observer,
            _activation: activation,
            _state: state,
            _poll: poll,
        };
        this.refresh(cx);
        this
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let client = self.github.read(cx).client();
        let repository = self.window.active_repository(cx).ok().flatten();
        let window = self.window.id();
        let (Some(client), Some(key), Some(repository)) = (client, self.key.as_ref(), repository)
        else {
            self.cache
                .update(cx, |cache, _| cache.watch(window, Vec::new()));
            if self.found.take().is_some() {
                cx.notify();
            }
            return;
        };
        if repository.repo_id() != key.repo_id {
            self.cache
                .update(cx, |cache, _| cache.watch(window, Vec::new()));
            return;
        }
        let candidates: Vec<_> = key
            .remotes
            .iter()
            .filter(|remote| client.supports(&remote.repo))
            .map(|remote| {
                let remote_key = RemoteBranch {
                    repo: remote.repo.clone(),
                    owner: key
                        .head_repo
                        .as_ref()
                        .filter(|head| head.host == remote.repo.host)
                        .map_or(&remote.repo.owner, |head| &head.owner)
                        .clone(),
                    branch: key.branch.clone(),
                };
                (remote, remote_key)
            })
            .collect();
        let active = self.active;
        let found = self.cache.update(cx, |cache, cx| {
            let keys = if active {
                candidates.iter().map(|(_, key)| key.clone()).collect()
            } else {
                Vec::new()
            };
            cache.watch(window, keys);
            candidates.into_iter().find_map(|(remote, key)| {
                let result = cache.get(&client, key, active, cx);
                Some((
                    repository.clone(),
                    remote.remote.clone(),
                    result.pull?,
                    result.checks,
                ))
            })
        });
        if active
            && let (
                Some((old_repo, old_remote, old, Some(CheckOutcome::Pending))),
                Some((repo, remote, pull, Some(checks))),
            ) = (&self.found, &found)
            && old_repo == repo
            && old_remote == remote
            && old.number == pull.number
            && old.head_sha() == pull.head_sha()
        {
            let outcome = match checks {
                CheckOutcome::Passed => Some("passed"),
                CheckOutcome::Failed => Some("failed"),
                _ => None,
            };
            if let Some(outcome) = outcome {
                let _ = self.window.notify(
                    format!("Checks {outcome} for pull request #{}", pull.number),
                    cx,
                );
            }
        }
        if self.found != found {
            self.found = found;
            cx.notify();
        }
    }
}

/// What the status item's tooltip says about a pull request.
fn describe(pull: &BranchPull, branch: Option<&str>, checks: Option<CheckOutcome>) -> String {
    let mut lines = vec![format!("#{} {}", pull.number, pull.title)];
    if let Some(branch) = branch {
        lines.push(format!("Branch: {branch}"));
    }
    if pull.draft {
        lines.push("Draft".to_string());
    }
    lines.push(
        match checks {
            Some(CheckOutcome::Passed) => "Checks passed",
            Some(CheckOutcome::Failed) => "Checks failed",
            Some(CheckOutcome::Pending) => "Checks running",
            Some(CheckOutcome::Skipped) => "Checks skipped",
            None => "No checks reported",
        }
        .to_string(),
    );
    lines.join("\n")
}

impl Render for BranchStatus {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let Some((_, _, pull, checks)) = &self.found else {
            // No pull request: leave no gap in the status bar.
            return div().id("gh-branch-pull").hidden();
        };
        let scale = UiScale::current(cx);
        let (icon, color, _) = ui::pull_state(theme, "OPEN", pull.draft);
        let tooltip = describe(
            pull,
            self.key.as_ref().map(|key| key.branch.as_str()),
            *checks,
        );
        let button = Button::new(
            "gh-branch-pull",
            SharedString::from(format!("#{} {}", pull.number, pull.title)),
        )
        .style(ButtonStyle::Subtle)
        .borderless()
        .truncate_label()
        .start_slot(ui::icon(icon, color, scale.scale_f32(12.0)));
        let button = match checks {
            Some(outcome) => {
                button.end_slot(ui::checks_icon(theme, *outcome, scale.scale_f32(12.0)))
            }
            None => button,
        };
        button
            .on_click(theme, cx, |this, _, _, cx| {
                if let Some((repository, remote, pull, _)) = this.found.clone() {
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
            })
            .min_w_0()
            .max_w(scale.px(320.0))
            .gitcomet_tooltip(theme, tooltip.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn not_modified_keeps_etag_and_checks_and_a_new_head_clears_checks() {
        let pull = |sha| {
            serde_json::from_value(serde_json::json!({
                "number": 34, "title": "Test pull", "draft": false, "head": { "sha": sha },
            }))
            .unwrap()
        };
        let mut result = BranchResult {
            etag: Some("cached".into()),
            pull: Some(pull("old")),
            checks: Some(CheckOutcome::Pending),
        };
        result.apply_pulls(BranchPulls::Unchanged);
        assert_eq!(result.etag.as_deref(), Some("cached"));
        assert_eq!(result.checks, Some(CheckOutcome::Pending));
        result.apply_pulls(BranchPulls::Updated {
            pull: Some(pull("new")),
            etag: Some("latest".into()),
        });
        assert_eq!(result.etag.as_deref(), Some("latest"));
        assert_eq!(result.checks, None);
    }

    #[test]
    fn the_tooltip_names_the_title_branch_and_checks() {
        let pull: BranchPull = serde_json::from_value(serde_json::json!({
            "number": 34, "title": "A rather long pull request title", "draft": true, "head": { "sha": "abc" },
        }))
        .unwrap();
        assert_eq!(
            describe(&pull, Some("feature/x"), Some(CheckOutcome::Failed)),
            "#34 A rather long pull request title\nBranch: feature/x\nDraft\nChecks failed"
        );
    }
}
