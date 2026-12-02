//! Background commit messages, GitHub author avatars, and the pull request
//! and checks each commit came in by, for History.

use crate::api::{AssociatedPull, CheckOutcome, Client, Nodes, RepoRef, RollupState};
use crate::git::is_oid;
use crate::github::IoPool;
use crate::preferences::{GitHubPreferences, PreferencesStore};
use crate::remotes::github_remotes;
use crate::router::{self, Open};
use crate::{ui, util};
use gitcomet_core::domain::{Commit, CommitId, Remote};
use gitcomet_extension_api::{
    HistoryAnnotator, HistoryRowAnnotation, HostNotifier, HostedAction, HostedMenuItem, MarkTarget,
    RepositoryViewContext, RowGlyph, RowMark, Slot, SlotSignal,
};
use gitcomet_ui_kit::clipboard::{self, CopySource};
use gitcomet_ui_kit::gpui::{App, BackgroundExecutor, SharedString, WindowId, rgb_to_hsla};
use gitcomet_ui_kit::theme::{AppTheme, WCAG_AA_TEXT, composite_over, readable_on, with_alpha};
use lru::LruCache;
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

const MAX_DETAIL_CHARS: usize = 300;
const AVATAR_BATCH: usize = 50;
const COMMIT_BATCH: usize = 200;
const PULL_BATCH: usize = 50;
const DETAIL_RETRY: Duration = Duration::from_secs(5 * 60);
const MISSING_AVATAR_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// How long to wait before refreshing an open pull request or pending checks.
const PULL_TTL: Duration = Duration::from_secs(10 * 60);
/// Trailers Git and its tools add to a message, which say nothing a History
/// row needs; matched without regard to case.
const TRAILERS: [&str; 8] = [
    "co-authored-by:",
    "signed-off-by:",
    "reviewed-by:",
    "acked-by:",
    "tested-by:",
    "reported-by:",
    "change-id:",
    "cherry-picked-from:",
];

type CommitKey = (PathBuf, String);

#[derive(Clone)]
enum DetailState {
    Ready {
        email: String,
        body: Option<SharedString>,
    },
    Unavailable {
        retry_after: Instant,
    },
}

impl DetailState {
    fn retry_due(&self, now: Instant) -> bool {
        matches!(self, Self::Unavailable { retry_after } if now >= *retry_after)
    }
}

enum AvatarState {
    Found(String),
    NotOnGitHub { checked_at: Instant },
    TransientError { retry_after: Instant, failures: u32 },
}

impl AvatarState {
    fn retry_due(&self, now: Instant) -> bool {
        match self {
            Self::Found(_) => false,
            Self::NotOnGitHub { checked_at } => now >= *checked_at + MISSING_AVATAR_TTL,
            Self::TransientError { retry_after, .. } => now >= *retry_after,
        }
    }

    fn transient(previous: Option<&Self>, now: Instant) -> Self {
        let failures = match previous {
            Some(Self::TransientError { failures, .. }) => (failures + 1).min(8),
            _ => 1,
        };
        Self::TransientError {
            retry_after: now + Duration::from_secs(15 * (1 << (failures - 1))),
            failures,
        }
    }
}

/// The pull request a commit came in by, on the GitHub remote it was found
/// on, with the commit's own checks.
#[derive(Clone, Debug, PartialEq)]
struct CommitPull {
    number: u64,
    url: String,
    /// OPEN, CLOSED or MERGED.
    state: String,
    draft: bool,
    remote: String,
    repo: RepoRef,
    checks: Option<CheckOutcome>,
}

impl CommitPull {
    /// Whether asking GitHub again could change it.
    fn settled(&self) -> bool {
        self.state != "OPEN" && self.checks != Some(CheckOutcome::Pending)
    }
}

/// What GitHub last said of a commit's pull request, kept through a failed
/// refresh so its mark does not flicker away.
struct PullLookup {
    pull: Option<CommitPull>,
    /// When to ask again; never for a pull request that cannot change.
    retry_after: Option<Instant>,
    failures: u32,
}

impl PullLookup {
    fn found(pull: Option<CommitPull>, now: Instant) -> Self {
        let retry_after = pull
            .as_ref()
            .filter(|pull| !pull.settled())
            .map(|_| now + PULL_TTL);
        Self {
            pull,
            retry_after,
            failures: 0,
        }
    }

    fn failed(previous: Option<&Self>, now: Instant) -> Self {
        let failures = previous.map_or(0, |previous| previous.failures).min(7) + 1;
        Self {
            pull: previous.and_then(|previous| previous.pull.clone()),
            retry_after: Some(now + Duration::from_secs(15 * (1 << (failures - 1)))),
            failures,
        }
    }

    fn retry_due(&self, now: Instant) -> bool {
        self.retry_after
            .is_some_and(|retry_after| now >= retry_after)
    }
}

struct Repos {
    remotes: Arc<Vec<Remote>>,
    /// Each GitHub repository the remotes name, with the first remote that
    /// names it.
    candidates: Arc<Vec<(String, RepoRef)>>,
}

struct HistoryWindow {
    notifier: HostNotifier,
    workdirs: HashSet<PathBuf>,
}

struct State {
    commits: LruCache<CommitKey, DetailState>,
    avatars: LruCache<String, AvatarState>,
    pending: LruCache<CommitKey, ()>,
    lookups: LruCache<String, CommitKey>,
    pulls: LruCache<CommitKey, PullLookup>,
    pull_queue: LruCache<CommitKey, ()>,
    repos: LruCache<PathBuf, Repos>,
    notifiers: HashMap<WindowId, HistoryWindow>,
    working: bool,
}

impl Default for State {
    fn default() -> Self {
        fn cache<K: std::hash::Hash + Eq, V>(capacity: usize) -> LruCache<K, V> {
            LruCache::new(NonZeroUsize::new(capacity).unwrap())
        }
        Self {
            commits: cache(10_000),
            avatars: cache(5_000),
            pending: cache(10_000),
            lookups: cache(5_000),
            pulls: cache(10_000),
            pull_queue: cache(10_000),
            repos: cache(256),
            notifiers: HashMap::new(),
            working: false,
        }
    }
}

impl State {
    fn avatar(&mut self, email: &str, key: &CommitKey, now: Instant) -> Option<String> {
        match self.avatars.get(email) {
            Some(AvatarState::Found(url)) => return Some(url.clone()),
            Some(avatar) if !avatar.retry_due(now) => return None,
            _ => {}
        }
        if let Some(url) = noreply_avatar(email) {
            self.avatars
                .put(email.to_string(), AvatarState::Found(url.clone()));
            return Some(url);
        }
        if !email.is_empty()
            && self
                .repos
                .peek(&key.0)
                .is_some_and(|repos| !repos.candidates.is_empty())
        {
            self.lookups
                .get_or_insert(email.to_string(), || key.clone());
        }
        None
    }

    fn in_use(&self, workdir: &Path) -> bool {
        self.notifiers
            .values()
            .any(|window| window.workdirs.contains(workdir))
    }

    fn evict(&mut self, workdir: &Path) {
        if self.in_use(workdir) {
            return;
        }
        self.repos.pop(workdir);
        forget_workdir(&mut self.commits, workdir);
        forget_workdir(&mut self.pending, workdir);
        forget_workdir(&mut self.pulls, workdir);
        forget_workdir(&mut self.pull_queue, workdir);
        let lookups: Vec<_> = self
            .lookups
            .iter()
            .filter(|(_, (path, _))| path == workdir)
            .map(|(email, _)| email.clone())
            .collect();
        for email in lookups {
            self.lookups.pop(&email);
        }
    }

    fn forget_missing_avatars(&mut self) {
        let expired: Vec<_> = self
            .avatars
            .iter()
            .filter(|(_, entry)| !matches!(entry, AvatarState::Found(_)))
            .map(|(email, _)| email.clone())
            .collect();
        for email in expired {
            self.avatars.pop(&email);
        }
    }
}

fn forget_workdir<V>(cache: &mut LruCache<CommitKey, V>, workdir: &Path) {
    let keys: Vec<_> = cache
        .iter()
        .filter(|((path, _), _)| path == workdir)
        .map(|(key, _)| key.clone())
        .collect();
    for key in keys {
        cache.pop(&key);
    }
}

#[derive(Clone)]
pub struct CommitDetails {
    state: Arc<Mutex<State>>,
    client: Arc<RwLock<Option<Client>>>,
    signal: SlotSignal,
    preferences: PreferencesStore,
}

static DETAILS: OnceLock<CommitDetails> = OnceLock::new();

pub fn account_changed(client: Option<Client>) {
    if let Some(details) = DETAILS.get() {
        let has_authors = {
            let mut state = details.lock();
            *details
                .client
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = client;
            // Another account may see other pull requests.
            let has_authors = !state.lookups.is_empty()
                || !state.avatars.is_empty()
                || !state.pulls.is_empty()
                || !state.pull_queue.is_empty();
            state.avatars.clear();
            state.pulls.clear();
            has_authors
        };
        if has_authors {
            details.redraw();
        }
    }
}

impl CommitDetails {
    pub fn new() -> Self {
        DETAILS
            .get_or_init(|| Self::with_store(crate::preferences::store()))
            .clone()
    }

    fn with_store(preferences: PreferencesStore) -> Self {
        Self {
            state: Arc::default(),
            client: Arc::default(),
            signal: SlotSignal::default(),
            preferences,
        }
    }

    #[cfg(test)]
    fn with_preferences(preferences: Option<PathBuf>) -> Self {
        Self::with_store(PreferencesStore::load(preferences, None))
    }

    #[cfg(test)]
    fn always_show_avatars(&self) -> bool {
        self.preferences.get().always_show_avatars
    }

    #[cfg(test)]
    fn set_always_show_avatars(&self, enabled: bool) {
        let (_, history_changed) = self.preferences.update(|prefs| {
            prefs.always_show_avatars = enabled;
        });
        if history_changed {
            self.redraw();
        }
    }

    pub(crate) fn close_window(&self, window: WindowId) {
        let mut state = self.lock();
        if let Some(window) = state.notifiers.remove(&window) {
            for workdir in window.workdirs {
                state.evict(&workdir);
            }
        }
    }

    pub(crate) fn close_repository(&self, window: WindowId, workdir: &Path) {
        let mut state = self.lock();
        if let Some(window) = state.notifiers.get_mut(&window) {
            window.workdirs.remove(workdir);
        }
        state.evict(workdir);
    }

    pub fn annotator(&self) -> HistoryAnnotator {
        let details = self.clone();
        let menu = self.clone();
        let click = self.clone();
        HistoryAnnotator::new(self.signal.clone(), move |context, commit, cx| {
            details.annotate(context, commit, cx)
        })
        .with_mark_menu(move |context, commit, target, cx| {
            menu.mark_menu(context, commit, target, cx)
        })
        .with_mark_click(move |context, commit, target, cx| {
            click.mark_click(context, commit, target, cx)
        })
    }

    fn mark_click(
        &self,
        context: &RepositoryViewContext,
        commit: &CommitId,
        target: &MarkTarget,
        cx: &mut App,
    ) {
        let key = (
            context.repository.workdir().to_path_buf(),
            commit.as_ref().to_ascii_lowercase(),
        );
        let pull = self
            .lock()
            .pulls
            .peek(&key)
            .and_then(|lookup| lookup.pull.clone());
        let clicked_checks = target.keys.iter().any(|key| key.starts_with("checks-"));
        if clicked_checks {
            let remote = pull.as_ref().map(|pull| pull.remote.clone()).or_else(|| {
                let state = context.window.state(cx).ok()?;
                github_remotes(&state, context.repository.repo_id())
                    .into_iter()
                    .next()
                    .map(|remote| remote.remote)
            });
            router::show_commit_actions(&context.window, &context.repository, remote, key.1, cx);
            return;
        }
        if let Some(pull) = pull {
            router::show_pull(
                &context.window,
                &context.repository,
                Open {
                    remote: Some(pull.remote),
                    number: pull.number,
                },
                cx,
            );
        }
    }

    fn mark_menu(
        &self,
        context: &RepositoryViewContext,
        commit: &Commit,
        target: &MarkTarget,
        cx: &App,
    ) -> Vec<HostedMenuItem> {
        let key = (
            context.repository.workdir().to_path_buf(),
            commit.id.as_ref().to_ascii_lowercase(),
        );
        let pull = self
            .lock()
            .pulls
            .peek(&key)
            .and_then(|lookup| lookup.pull.clone());
        let remote = pull.as_ref().map(|pull| pull.remote.clone()).or_else(|| {
            let state = context.window.state(cx).ok()?;
            github_remotes(&state, context.repository.repo_id())
                .into_iter()
                .next()
                .map(|remote| remote.remote)
        });
        let pull_items = pull.map_or_else(Vec::new, |pull| pull_menu(context, &pull, &key.1));
        let actions_item = remote.map(|remote| {
            let window = context.window.clone();
            let repository = context.repository.clone();
            let oid = key.1;
            HostedMenuItem::action(HostedAction::new(
                "View Actions runs for commit",
                move |cx| {
                    router::show_commit_actions(
                        &window,
                        &repository,
                        Some(remote.clone()),
                        oid.clone(),
                        cx,
                    );
                },
            ))
            .with_icon(ui::ICON_ACTIONS)
        });
        let clicked_checks = target.keys.iter().any(|key| key.starts_with("checks-"));
        let mut items = Vec::with_capacity(pull_items.len() + usize::from(actions_item.is_some()));
        if clicked_checks {
            if let Some(actions) = actions_item {
                items.push(actions);
            }
            items.extend(pull_items);
        } else {
            items.extend(pull_items);
            if let Some(actions) = actions_item {
                items.push(actions);
            }
        }
        items
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn latest_client(&self) -> Option<Client> {
        self.client
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn annotate(
        &self,
        context: &RepositoryViewContext,
        commit: &Commit,
        cx: &App,
    ) -> HistoryRowAnnotation {
        let workdir = context.repository.workdir();
        let id = commit.id.as_ref();
        let key = (workdir.to_path_buf(), id.to_ascii_lowercase());
        let now = Instant::now();
        let app = context.window.state(cx).ok();
        let repo_id = context.repository.repo_id();
        let mut state = self.lock();
        state
            .notifiers
            .entry(context.window.id())
            .or_insert_with(|| HistoryWindow {
                notifier: context.window.notifier(),
                workdirs: HashSet::new(),
            })
            .workdirs
            .insert(workdir.to_path_buf());
        if let Some(app) = app
            && let Some(remotes) = app
                .repos
                .iter()
                .find(|repo| repo.id == repo_id)
                .and_then(|repo| repo.remotes.ready())
        {
            let cached = state.repos.get(workdir);
            if cached.is_none_or(|cached| !Arc::ptr_eq(&cached.remotes, remotes)) {
                let mut candidates: Vec<(String, RepoRef)> = Vec::new();
                for remote in github_remotes(&app, repo_id) {
                    if !candidates.iter().any(|(_, repo)| *repo == remote.repo) {
                        candidates.push((remote.remote, remote.repo));
                    }
                }
                let candidates = match cached {
                    Some(cached) if *cached.candidates == candidates => cached.candidates.clone(),
                    cached => {
                        if cached.is_some() {
                            state.forget_missing_avatars();
                        }
                        Arc::new(candidates)
                    }
                };
                state.repos.put(
                    key.0.clone(),
                    Repos {
                        remotes: remotes.clone(),
                        candidates,
                    },
                );
            }
        }
        let prefs = self.preferences.get();
        let mut row = HistoryRowAnnotation::default();
        match state.commits.get(&key).cloned() {
            Some(DetailState::Ready { email, body }) => {
                if let Some(avatar) = state.avatar(&email, &key, now) {
                    row = row.with_avatar(avatar);
                }
                if prefs.show_commit_previews
                    && let Some(body) = body
                {
                    row = row.with_detail(body);
                }
            }
            Some(detail) if !detail.retry_due(now) => {}
            _ => {
                state.pending.put(key.clone(), ());
            }
        }
        if prefs.always_show_avatars {
            row = row.with_avatar_on_every_row(true);
        }
        let want_pull_marks = prefs.show_pr_badges || prefs.show_ci_marks;
        let pull = state
            .pulls
            .get(&key)
            .map(|lookup| (lookup.pull.clone(), lookup.retry_due(now)));
        let ask = match pull {
            Some((pull, retry_due)) => {
                if want_pull_marks && let Some(pull) = pull {
                    for mark in pull_marks(&pull, &key.1, prefs, context.window.theme(cx)) {
                        row = row.with_trailing(mark);
                    }
                }
                want_pull_marks && retry_due
            }
            None => {
                want_pull_marks
                    && state
                        .repos
                        .peek(&key.0)
                        .is_some_and(|repos| !repos.candidates.is_empty())
            }
        };
        if ask {
            state.pull_queue.put(key, ());
        }
        let has_api_work = !state.lookups.is_empty() || !state.pull_queue.is_empty();
        let has_work =
            !state.pending.is_empty() || (has_api_work && self.latest_client().is_some());
        if !state.working && has_work {
            state.working = true;
            let details = self.clone();
            let executor = cx.background_executor().clone();
            cx.background_executor()
                .spawn(async move { details.work(&executor).await })
                .detach();
        }
        row
    }

    pub(crate) fn redraw(&self) {
        self.signal.bump();
        let notifiers: Vec<_> = self
            .lock()
            .notifiers
            .values()
            .map(|window| window.notifier.clone())
            .collect();
        for notifier in notifiers {
            notifier.notify(Slot::History);
        }
    }

    async fn work(&self, executor: &BackgroundExecutor) {
        loop {
            let (has_git, has_api, paused) = {
                let mut state = self.lock();
                let has_git = !state.pending.is_empty();
                let client = self.latest_client();
                let has_api =
                    (!state.lookups.is_empty() || !state.pull_queue.is_empty()) && client.is_some();
                if !has_git && !has_api {
                    state.working = false;
                    return;
                }
                (
                    has_git,
                    has_api,
                    client.is_some_and(|client| client.background_paused()),
                )
            };
            let mut changed = false;
            if has_git {
                let details = self.clone();
                changed |= IoPool::Git
                    .run(executor, move || details.read_pending())
                    .await;
            }
            if has_api && !paused {
                let details = self.clone();
                changed |= IoPool::Api
                    .run(executor, move || {
                        details.look_up() | details.look_up_pulls()
                    })
                    .await;
            }
            if changed {
                self.redraw();
            }
            if paused && !has_git {
                executor.timer(Duration::from_secs(10)).await;
            }
        }
    }

    fn read_pending(&self) -> bool {
        let mut pending: HashMap<PathBuf, Vec<String>> = HashMap::new();
        {
            let mut state = self.lock();
            let now = Instant::now();
            while let Some((key, ())) = state.pending.pop_lru() {
                if state
                    .commits
                    .peek(&key)
                    .is_none_or(|detail| detail.retry_due(now))
                {
                    pending.entry(key.0).or_default().push(key.1);
                }
            }
        }
        let changed = !pending.is_empty();
        for (workdir, ids) in pending {
            for chunk in ids.chunks(COMMIT_BATCH) {
                if !self.lock().in_use(&workdir) {
                    break;
                }
                self.read(&workdir, chunk);
            }
        }
        changed
    }

    fn read(&self, workdir: &Path, ids: &[String]) {
        let mut details: HashMap<_, _> = match crate::git::commit_details(workdir, ids) {
            Ok(details) => details
                .into_iter()
                .map(|detail| (detail.id.clone(), detail))
                .collect(),
            Err(error) => {
                log::debug!("Could not read commit details: {error}");
                HashMap::new()
            }
        };
        let now = Instant::now();
        let mut state = self.lock();
        if !state.in_use(workdir) {
            return;
        }
        for id in ids {
            let key = (workdir.to_path_buf(), id.clone());
            let detail = match details.remove(id) {
                Some(detail) => {
                    state.avatar(&detail.email, &key, now);
                    DetailState::Ready {
                        email: detail.email,
                        body: detail_line(&detail.body),
                    }
                }
                None => DetailState::Unavailable {
                    retry_after: now + DETAIL_RETRY,
                },
            };
            state.commits.put(key, detail);
        }
    }

    fn look_up(&self) -> bool {
        let mut by_workdir: HashMap<PathBuf, Vec<(String, String)>> = HashMap::new();
        let client = {
            let mut state = self.lock();
            let Some(client) = self
                .latest_client()
                .filter(|client| !client.background_paused())
            else {
                return false;
            };
            let now = Instant::now();
            while let Some((email, (workdir, id))) = state.lookups.pop_lru() {
                if state
                    .avatars
                    .peek(&email)
                    .is_none_or(|avatar| avatar.retry_due(now))
                {
                    by_workdir.entry(workdir).or_default().push((email, id));
                }
            }
            client
        };
        let mut changed = false;
        for (workdir, requested) in by_workdir {
            let mut left = requested.clone();
            let repos = self
                .lock()
                .repos
                .peek(&workdir)
                .map(|repos| repos.candidates.clone());
            let Some(repos) = repos.filter(|repos| !repos.is_empty()) else {
                continue;
            };
            let mut avatars = HashMap::new();
            let mut errors = HashSet::new();
            for (_, repo) in repos.iter().filter(|(_, repo)| client.supports(repo)) {
                if left.is_empty() {
                    break;
                }
                let mut missing = Vec::new();
                for chunk in left.chunks(AVATAR_BATCH) {
                    if self.latest_client().as_ref().map(Client::session) != Some(client.session())
                        || !self.lock().in_use(&workdir)
                    {
                        missing.extend_from_slice(chunk);
                        continue;
                    }
                    if client.background_paused() {
                        errors.extend(chunk.iter().map(|(email, _)| email.clone()));
                        missing.extend_from_slice(chunk);
                        continue;
                    }
                    match lookup_avatars(&client, repo, chunk) {
                        Ok(mut found) => {
                            for (email, id) in chunk {
                                if let Some(avatar) = found.remove(email) {
                                    avatars.insert(email.clone(), avatar);
                                } else {
                                    missing.push((email.clone(), id.clone()));
                                }
                            }
                        }
                        Err(_) => {
                            errors.extend(chunk.iter().map(|(email, _)| email.clone()));
                            missing.extend_from_slice(chunk);
                        }
                    }
                }
                left = missing;
            }
            let mut state = self.lock();
            if !state.in_use(&workdir) {
                continue;
            }
            if self.latest_client().as_ref().map(Client::session) != Some(client.session())
                || state
                    .repos
                    .peek(&workdir)
                    .is_none_or(|cached| !Arc::ptr_eq(&cached.candidates, &repos))
            {
                let now = Instant::now();
                for (email, id) in requested {
                    state.avatar(&email, &(workdir.clone(), id), now);
                }
                continue;
            }
            let now = Instant::now();
            for (email, _) in left {
                if client.background_paused() {
                    if let Some((_, id)) =
                        requested.iter().find(|(requested, _)| *requested == email)
                    {
                        state.lookups.put(email, (workdir.clone(), id.clone()));
                    }
                } else if errors.contains(&email) {
                    let retry = AvatarState::transient(state.avatars.peek(&email), now);
                    state.avatars.put(email, retry);
                } else {
                    state
                        .avatars
                        .put(email, AvatarState::NotOnGitHub { checked_at: now });
                }
                changed = true;
            }
            for (email, avatar) in avatars {
                state.avatars.put(
                    email,
                    avatar.map_or(
                        AvatarState::NotOnGitHub { checked_at: now },
                        AvatarState::Found,
                    ),
                );
                changed = true;
            }
        }
        changed
    }

    /// Asks GitHub for the pull requests of the queued commits, a batch per
    /// request, trying each GitHub remote in turn for those not found yet.
    fn look_up_pulls(&self) -> bool {
        let mut by_workdir: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let client = {
            let mut state = self.lock();
            let Some(client) = self
                .latest_client()
                .filter(|client| !client.background_paused())
            else {
                return false;
            };
            let now = Instant::now();
            while let Some((key, ())) = state.pull_queue.pop_lru() {
                if state
                    .pulls
                    .peek(&key)
                    .is_none_or(|lookup| lookup.retry_due(now))
                {
                    by_workdir.entry(key.0).or_default().push(key.1);
                }
            }
            client
        };
        let same_session =
            || self.latest_client().as_ref().map(Client::session) == Some(client.session());
        let mut changed = false;
        for (workdir, ids) in by_workdir {
            let remotes = self
                .lock()
                .repos
                .peek(&workdir)
                .map(|repos| repos.candidates.clone());
            let Some(remotes) = remotes else {
                continue;
            };
            let mut left = ids;
            let mut found = HashMap::new();
            let mut errors = HashSet::new();
            for (remote, repo) in remotes.iter().filter(|(_, repo)| client.supports(repo)) {
                if left.is_empty() {
                    break;
                }
                let mut missing = Vec::new();
                for chunk in left.chunks(PULL_BATCH) {
                    if !same_session()
                        || !self.lock().in_use(&workdir)
                        || client.background_paused()
                    {
                        errors.extend(chunk.iter().cloned());
                        missing.extend_from_slice(chunk);
                        continue;
                    }
                    match lookup_pulls(&client, repo, chunk) {
                        Ok(mut pulls) => {
                            for id in chunk {
                                match pulls.remove(id) {
                                    Some((pull, checks)) => {
                                        let pull = CommitPull {
                                            number: pull.number,
                                            url: pull.url,
                                            state: pull.state,
                                            draft: pull.is_draft,
                                            remote: remote.clone(),
                                            repo: repo.clone(),
                                            checks,
                                        };
                                        found.insert(id.clone(), Some(pull));
                                    }
                                    None => missing.push(id.clone()),
                                }
                            }
                        }
                        Err(_) => {
                            errors.extend(chunk.iter().cloned());
                            missing.extend_from_slice(chunk);
                        }
                    }
                }
                left = missing;
            }
            let mut state = self.lock();
            if !state.in_use(&workdir) || !same_session() {
                continue;
            }
            let now = Instant::now();
            let paused = client.background_paused();
            for id in left {
                if !errors.contains(&id) {
                    found.insert(id, None);
                } else if paused {
                    state.pull_queue.put((workdir.clone(), id), ());
                } else {
                    let key = (workdir.clone(), id);
                    let failed = PullLookup::failed(state.pulls.peek(&key), now);
                    state.pulls.put(key, failed);
                }
            }
            for (id, pull) in found {
                let key = (workdir.clone(), id);
                changed |= state
                    .pulls
                    .peek(&key)
                    .is_none_or(|previous| previous.pull != pull);
                state.pulls.put(key, PullLookup::found(pull, now));
            }
        }
        changed
    }
}

/// A body as one quiet line: its lines joined without their trailers, each
/// run of spaces as one, cut to a readable length.
fn detail_line(body: &str) -> Option<SharedString> {
    let joined = body
        .lines()
        .map(str::trim)
        .filter(|line| !is_trailer(line))
        .flat_map(str::split_whitespace)
        .collect::<Vec<_>>()
        .join(" ");
    if joined.is_empty() {
        return None;
    }
    let cut: String = joined.chars().take(MAX_DETAIL_CHARS).collect();
    Some(cut.into())
}

fn is_trailer(line: &str) -> bool {
    TRAILERS.iter().any(|trailer| {
        line.get(..trailer.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(trailer))
    })
}

/// A commit's pull request as History marks: its number in the colour of its
/// state, and its checks outcome (passed, failed, or running) as a borderless
/// icon beside it.
fn lifted_mark_color(
    theme: AppTheme,
    color: gitcomet_ui_kit::gpui::Rgba,
    tint_alpha: f32,
) -> gitcomet_ui_kit::gpui::Rgba {
    let canvas = theme.colors.surface.canvas;
    let selected = composite_over(canvas, theme.colors.interaction.selected_background);
    let mut lifted = color;
    for _ in 0..8 {
        let tint = with_alpha(lifted, tint_alpha);
        let next = readable_on(lifted, composite_over(canvas, tint), WCAG_AA_TEXT);
        let next = readable_on(next, composite_over(selected, tint), WCAG_AA_TEXT);
        if next == lifted {
            break;
        }
        lifted = next;
    }
    lifted
}

fn pull_marks(
    pull: &CommitPull,
    sha: &str,
    prefs: GitHubPreferences,
    theme: AppTheme,
) -> Vec<RowMark> {
    let mut marks = Vec::new();
    if prefs.show_pr_badges {
        let (icon, color, state_label) = ui::pull_state(theme, &pull.state, pull.draft);
        marks.push(
            RowMark::new(rgb_to_hsla(lifted_mark_color(theme, color, 0.14)))
                .with_glyph(RowGlyph::Icon(icon.into()))
                .with_label(format!("#{}", pull.number))
                .with_key(format!("pull-{}", pull.number))
                .with_tooltip(format!("PR #{} · {state_label}", pull.number)),
        );
    }
    if prefs.show_ci_marks
        && let Some(outcome @ (CheckOutcome::Passed | CheckOutcome::Failed | CheckOutcome::Pending)) =
            pull.checks
    {
        let (icon, color, check_label) = ui::check_look(theme, outcome);
        marks.push(
            RowMark::new(rgb_to_hsla(lifted_mark_color(theme, color, 0.0)))
                .with_glyph(RowGlyph::Icon(icon.into()))
                .with_key(format!("checks-{sha}"))
                .with_tooltip(check_label)
                .borderless(),
        );
    }
    marks
}

/// What a right-click on a commit's pull request chip offers.
fn pull_menu(context: &RepositoryViewContext, pull: &CommitPull, oid: &str) -> Vec<HostedMenuItem> {
    let number = pull.number;
    let (window, repository) = (context.window.clone(), context.repository.clone());
    let remote = pull.remote.clone();
    let open_here = HostedAction::new(format!("Open PR #{number} in GitHobotnica"), move |cx| {
        let open = Open {
            remote: Some(remote.clone()),
            number,
        };
        router::show_pull(&window, &repository, open, cx);
    });
    let (window, url) = (context.window.clone(), pull.url.clone());
    let open_on_github = HostedAction::new("Open PR on GitHub", move |cx| {
        util::open_https_url(&window, &url, cx);
    });
    let permalink = format!("{}/commit/{oid}", pull.repo.web_url());
    let copy_permalink = HostedAction::new("Copy GitHub Permalink", move |cx| {
        clipboard::write_text(cx, permalink.clone(), CopySource::Extension);
    });
    vec![
        HostedMenuItem::action(open_here).with_icon(ui::ICON_PULL),
        HostedMenuItem::action(open_on_github),
        HostedMenuItem::action(copy_permalink)
            .with_tooltip("Copies a link to this commit on GitHub"),
    ]
}

/// The avatar of a GitHub noreply address, which names its account.
fn noreply_avatar(email: &str) -> Option<String> {
    let local = email.strip_suffix("@users.noreply.github.com")?;
    let (id, username) = match local.split_once('+') {
        Some((id, login)) if !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()) => {
            (Some(id), login)
        }
        Some(_) => return None,
        None => (None, local),
    };
    if !valid_username(username) {
        return None;
    }
    Some(match id {
        Some(id) => format!("https://avatars.githubusercontent.com/u/{id}?s=48&v=4"),
        None => format!("https://github.com/{username}.png?size=48"),
    })
}

fn valid_username(username: &str) -> bool {
    (1..=39).contains(&username.len())
        && username
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        && !username.starts_with('-')
        && !username.ends_with('-')
        && !username.contains("--")
}

/// An absent entry means this repository does not have the commit. An entry
/// without a URL means GitHub found the commit but did not match its author.
fn lookup_avatars(
    client: &Client,
    repo: &RepoRef,
    commits: &[(String, String)],
) -> crate::api::Result<HashMap<String, Option<String>>> {
    let fields: String = commits
        .iter()
        .enumerate()
        .filter(|(_, (_, id))| is_oid(id))
        .map(|(index, (_, id))| {
            format!(
                "c{index}: object(oid: \"{id}\") {{ ... on Commit {{ author {{ user {{ avatarUrl(size: 48) }} }} }} }} "
            )
        })
        .collect();
    if fields.is_empty() {
        return Ok(HashMap::new());
    }
    let query = format!(
        "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{ {fields}}} }}"
    );
    #[derive(Deserialize)]
    struct Data {
        repository: Option<HashMap<String, Option<CommitAuthor>>>,
    }
    #[derive(Deserialize)]
    struct CommitAuthor {
        author: Option<Author>,
    }
    #[derive(Deserialize)]
    struct Author {
        user: Option<Avatar>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Avatar {
        avatar_url: Option<String>,
    }
    let data: Data = client.query(
        repo,
        &query,
        json!({ "owner": repo.owner, "name": repo.name }),
    )?;
    let mut repository = data
        .repository
        .ok_or_else(|| crate::api::ApiError("GitHub did not return the repository".into()))?;
    Ok(commits
        .iter()
        .enumerate()
        .filter_map(|(index, (email, _))| {
            let commit = repository.remove(&format!("c{index}"))??;
            let avatar = commit.author.and_then(|author| author.user?.avatar_url);
            Some((email.clone(), avatar))
        })
        .collect())
}

/// The pull request each commit came in by on `repo`, with the commit's
/// checks: absent for a commit the repository does not have or that came in
/// by none. A merged pull request is preferred, then an open one.
fn lookup_pulls(
    client: &Client,
    repo: &RepoRef,
    ids: &[String],
) -> crate::api::Result<HashMap<String, (AssociatedPull, Option<CheckOutcome>)>> {
    let fields: String = ids
        .iter()
        .enumerate()
        .filter(|(_, id)| is_oid(id))
        .map(|(index, id)| {
            format!(
                "c{index}: object(oid: \"{id}\") {{ ... on Commit {{ \
                 associatedPullRequests(first: 5) {{ nodes {{ number title url state isDraft }} }} \
                 statusCheckRollup {{ state }} }} }} "
            )
        })
        .collect();
    if fields.is_empty() {
        return Ok(HashMap::new());
    }
    let query = format!(
        "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{ {fields}}} }}"
    );
    #[derive(Deserialize)]
    struct Data {
        repository: Option<HashMap<String, Option<Associations>>>,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Associations {
        associated_pull_requests: Option<Nodes<AssociatedPull>>,
        status_check_rollup: Option<RollupState>,
    }
    let data: Data = client.query(
        repo,
        &query,
        json!({ "owner": repo.owner, "name": repo.name }),
    )?;
    let mut repository = data
        .repository
        .ok_or_else(|| crate::api::ApiError("GitHub did not return the repository".into()))?;
    Ok(ids
        .iter()
        .enumerate()
        .filter_map(|(index, id)| {
            let commit = repository.remove(&format!("c{index}"))??;
            let pull = preferred_pull(commit.associated_pull_requests?)?;
            let checks = commit
                .status_check_rollup
                .map(|rollup| CheckOutcome::of_rollup(&rollup.state));
            Some((id.clone(), (pull, checks)))
        })
        .collect())
}

fn preferred_pull(pulls: Nodes<AssociatedPull>) -> Option<AssociatedPull> {
    pulls
        .nodes
        .into_iter()
        .flatten()
        .min_by_key(|pull| match pull.state.as_str() {
            "MERGED" => 0,
            "OPEN" => 1,
            _ => 2,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noreply_addresses_name_their_account() {
        assert_eq!(
            noreply_avatar("12345+octo@users.noreply.github.com").as_deref(),
            Some("https://avatars.githubusercontent.com/u/12345?s=48&v=4")
        );
        assert_eq!(
            noreply_avatar("octo@users.noreply.github.com").as_deref(),
            Some("https://github.com/octo.png?size=48")
        );
        for account in [
            "",
            "+octo",
            "hi+octo",
            "123+",
            "123+bad--name",
            "-bad",
            "bad-",
            "a/b",
            "a.b",
            "abc_123",
        ] {
            assert!(noreply_avatar(&format!("{account}@users.noreply.github.com")).is_none());
        }
        assert!(valid_username(&"a".repeat(39)));
        assert!(!valid_username(&"a".repeat(40)));
        assert_eq!(noreply_avatar("me@example.com"), None);
    }

    #[test]
    fn retries_respect_commit_tombstones_and_avatar_backoff() {
        let now = Instant::now();
        let unavailable = DetailState::Unavailable {
            retry_after: now + DETAIL_RETRY,
        };
        assert!(!unavailable.retry_due(now));
        assert!(unavailable.retry_due(now + DETAIL_RETRY));
        let missing = AvatarState::NotOnGitHub { checked_at: now };
        assert!(!missing.retry_due(now + DETAIL_RETRY));
        assert!(missing.retry_due(now + MISSING_AVATAR_TTL));
        let first = AvatarState::transient(None, now);
        assert!(!first.retry_due(now));
        assert!(first.retry_due(now + Duration::from_secs(15)));
        let second = AvatarState::transient(Some(&first), now);
        assert!(!second.retry_due(now + Duration::from_secs(15)));
        assert!(second.retry_due(now + Duration::from_secs(30)));
    }

    #[test]
    fn invalid_avatar_ids_do_not_make_a_network_request() {
        let client = Client::new(crate::auth::SecretToken::new("test".into()));
        let repo = RepoRef::new("owner", "repo");
        let commits = [("email".into(), "not an oid".into())];
        assert!(lookup_avatars(&client, &repo, &commits).unwrap().is_empty());
    }

    #[test]
    fn closing_the_last_window_for_a_workdir_evicts_queued_and_cached_history() {
        let details = CommitDetails::with_preferences(None);
        let workdir = PathBuf::from("worktree");
        let key = (workdir.clone(), "commit".to_string());
        let first = WindowId::from(1);
        let second = WindowId::from(2);
        {
            let mut state = details.lock();
            for window in [first, second] {
                state.notifiers.insert(
                    window,
                    HistoryWindow {
                        notifier: HostNotifier::new(|| {}),
                        workdirs: HashSet::from([workdir.clone()]),
                    },
                );
            }
            state.pending.put(key.clone(), ());
            state.lookups.put("email".into(), key.clone());
            state.pull_queue.put(key.clone(), ());
            state
                .pulls
                .put(key.clone(), PullLookup::found(None, Instant::now()));
            state.commits.put(
                key,
                DetailState::Unavailable {
                    retry_after: Instant::now(),
                },
            );
        }
        details.close_repository(first, &workdir);
        assert_eq!(details.lock().commits.len(), 1);
        details.close_window(second);
        let state = details.lock();
        assert!(state.commits.is_empty());
        assert!(state.pending.is_empty());
        assert!(state.lookups.is_empty());
        assert!(state.pulls.is_empty());
        assert!(state.pull_queue.is_empty());
        assert!(!state.notifiers.contains_key(&second));
    }

    #[test]
    fn bodies_read_as_one_line() {
        assert_eq!(detail_line("\n  \n"), None);
        assert_eq!(
            detail_line("First line,\nwrapped   here.\n\n\tSecond  paragraph.\n").as_deref(),
            Some("First line, wrapped here. Second paragraph.")
        );
        assert_eq!(
            detail_line(&"x".repeat(500)).map(|line| line.len()),
            Some(MAX_DETAIL_CHARS)
        );
    }

    #[test]
    fn trailers_are_left_out_of_the_detail() {
        assert_eq!(
            detail_line(
                "Fix the parser.\n\n\
                 Co-authored-by: A <a@b.c>\n\
                 SIGNED-OFF-BY: B <b@c.d>\n\
                 reviewed-by: C <c@d.e>\n\
                 Acked-by: D\n\
                 Tested-by: E\n\
                 Reported-by: F\n\
                 Change-Id: I0123456789\n\
                 Cherry-picked-from: abc123\n"
            )
            .as_deref(),
            Some("Fix the parser.")
        );
        assert_eq!(
            detail_line("Signed-off-by: A <a@b.c>\n  co-authored-by: B <b@c.d>"),
            None,
            "a body of trailers has no detail"
        );
        assert_eq!(
            detail_line("Signed off by the team.\nChange-Ids: are kept").as_deref(),
            Some("Signed off by the team. Change-Ids: are kept"),
            "only the trailer keys themselves are dropped"
        );
        assert_eq!(
            detail_line("Не trailer: ünïcode"),
            Some("Не trailer: ünïcode".into())
        );
    }

    fn pull(state: &str, draft: bool, checks: Option<CheckOutcome>) -> CommitPull {
        CommitPull {
            number: 123,
            url: "https://github.com/owner/repo/pull/123".into(),
            state: state.into(),
            draft,
            remote: "origin".into(),
            repo: RepoRef::new("owner", "repo"),
            checks,
        }
    }

    #[test]
    fn a_pull_request_reads_as_its_number_and_its_checks_with_tooltips_and_preferences() {
        let theme = AppTheme::gitcomet_dark();
        let prefs = GitHubPreferences::default();
        let sha = "abcdef1234567890abcdef1234567890abcdef12";
        let marks = pull_marks(
            &pull("MERGED", false, Some(CheckOutcome::Failed)),
            sha,
            prefs,
            theme,
        );
        assert_eq!(marks.len(), 2);
        assert_eq!(marks[0].label.as_deref(), Some("#123"));
        assert_eq!(marks[0].glyph, Some(RowGlyph::Icon(ui::ICON_MERGED.into())));
        assert_eq!(marks[0].key.as_deref(), Some("pull-123"));
        assert_eq!(marks[0].tooltip.as_deref(), Some("PR #123 · Merged"));
        assert!(!marks[0].borderless);
        assert_eq!(marks[1].label, None);
        assert_eq!(
            marks[1].key.as_deref(),
            Some("checks-abcdef1234567890abcdef1234567890abcdef12")
        );
        assert_eq!(marks[1].tooltip.as_deref(), Some("Checks failed"));
        assert!(marks[1].borderless);
        let assert_readable = |theme: AppTheme,
                               mark: &RowMark,
                               base: gitcomet_ui_kit::gpui::Rgba,
                               tint_alpha: f32| {
            let fg = lifted_mark_color(theme, base, tint_alpha);
            assert_eq!(mark.color, rgb_to_hsla(fg));
            let canvas = theme.colors.surface.canvas;
            let selected = composite_over(canvas, theme.colors.interaction.selected_background);
            let tint = with_alpha(fg, tint_alpha);
            for bg in [composite_over(canvas, tint), composite_over(selected, tint)] {
                let ratio = gitcomet_ui_kit::theme::contrast_ratio(fg, bg);
                assert!(
                    ratio >= WCAG_AA_TEXT - 0.01,
                    "expected WCAG AA contrast >= {WCAG_AA_TEXT}, got {ratio} for {fg:?} on {bg:?}"
                );
            }
        };
        assert_readable(
            theme,
            &marks[0],
            ui::pull_state(theme, "MERGED", false).1,
            0.14,
        );
        assert_readable(
            theme,
            &marks[1],
            ui::check_look(theme, CheckOutcome::Failed).1,
            0.0,
        );
        for check_theme in [AppTheme::gitcomet_dark(), AppTheme::gitcomet_light()] {
            for (state, draft) in [
                ("OPEN", false),
                ("OPEN", true),
                ("MERGED", false),
                ("CLOSED", false),
            ] {
                let themed = pull_marks(
                    &pull(state, draft, Some(CheckOutcome::Failed)),
                    sha,
                    prefs,
                    check_theme,
                );
                assert_readable(
                    check_theme,
                    &themed[0],
                    ui::pull_state(check_theme, state, draft).1,
                    0.14,
                );
                assert_readable(
                    check_theme,
                    &themed[1],
                    ui::check_look(check_theme, CheckOutcome::Failed).1,
                    0.0,
                );
            }
        }
        let open = pull_marks(
            &pull("OPEN", false, Some(CheckOutcome::Pending)),
            sha,
            prefs,
            theme,
        );
        assert_eq!(open.len(), 2, "running checks render as a borderless mark");
        assert!(open[1].borderless);
        assert_eq!(open[1].tooltip.as_deref(), Some("Checks running"));
        assert_ne!(open[0].color, marks[0].color, "open and merged differ");
        let draft = pull_marks(
            &pull("OPEN", true, Some(CheckOutcome::Passed)),
            sha,
            prefs,
            theme,
        );
        assert_eq!(
            draft[0].glyph,
            Some(RowGlyph::Icon(ui::ICON_PULL_DRAFT.into()))
        );
        assert_eq!(draft[0].tooltip.as_deref(), Some("PR #123 · Draft"));
        assert_eq!(draft.len(), 2);
        // Preferences gate PR badges and CI marks independently.
        let pr_only = pull_marks(
            &pull("MERGED", false, Some(CheckOutcome::Passed)),
            sha,
            GitHubPreferences {
                show_ci_marks: false,
                ..prefs
            },
            theme,
        );
        assert_eq!(pr_only.len(), 1);
        assert_eq!(pr_only[0].key.as_deref(), Some("pull-123"));
        let ci_only = pull_marks(
            &pull("MERGED", false, Some(CheckOutcome::Passed)),
            sha,
            GitHubPreferences {
                show_pr_badges: false,
                ..prefs
            },
            theme,
        );
        assert_eq!(ci_only.len(), 1);
        assert!(ci_only[0].borderless);
    }

    #[test]
    fn settled_pull_requests_are_not_asked_again_and_failures_keep_the_last_answer() {
        let now = Instant::now();
        let merged =
            PullLookup::found(Some(pull("MERGED", false, Some(CheckOutcome::Passed))), now);
        assert!(!merged.retry_due(now + PULL_TTL * 10));
        assert!(!PullLookup::found(None, now).retry_due(now + PULL_TTL * 10));
        for lookup in [
            PullLookup::found(Some(pull("OPEN", false, None)), now),
            PullLookup::found(
                Some(pull("MERGED", false, Some(CheckOutcome::Pending))),
                now,
            ),
        ] {
            assert!(!lookup.retry_due(now));
            assert!(lookup.retry_due(now + PULL_TTL));
        }
        let open = PullLookup::found(Some(pull("OPEN", false, None)), now);
        let first = PullLookup::failed(Some(&open), now);
        assert_eq!(first.pull, open.pull);
        assert!(!first.retry_due(now));
        assert!(first.retry_due(now + Duration::from_secs(15)));
        let second = PullLookup::failed(Some(&first), now);
        assert!(!second.retry_due(now + Duration::from_secs(15)));
        assert!(second.retry_due(now + Duration::from_secs(30)));
        let mut last = second;
        for _ in 0..20 {
            last = PullLookup::failed(Some(&last), now);
        }
        assert_eq!(last.failures, 8, "the backoff stops growing");
    }

    #[test]
    fn a_merged_pull_request_is_preferred_then_an_open_one() {
        let nodes = |states: &[&str]| -> Nodes<AssociatedPull> {
            serde_json::from_value(json!({
                "nodes": states.iter().enumerate().map(|(number, state)| json!({
                    "number": number, "title": "t", "url": "u", "state": state, "isDraft": false,
                })).chain([serde_json::Value::Null]).collect::<Vec<_>>()
            }))
            .unwrap()
        };
        let number = |states: &[&str]| preferred_pull(nodes(states)).map(|pull| pull.number);
        assert_eq!(number(&["CLOSED", "OPEN", "MERGED"]), Some(2));
        assert_eq!(number(&["CLOSED", "OPEN", "OPEN"]), Some(1));
        assert_eq!(number(&["CLOSED"]), Some(0));
        assert_eq!(number(&[]), None);
    }

    #[test]
    fn invalid_commit_ids_do_not_ask_for_pull_requests() {
        let client = Client::new(crate::auth::SecretToken::new("test".into()));
        let repo = RepoRef::new("owner", "repo");
        let ids = ["not an oid".to_string()];
        assert!(lookup_pulls(&client, &repo, &ids).unwrap().is_empty());
    }

    #[test]
    fn the_avatar_preference_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extension").join("preferences.json");
        let details = CommitDetails::with_preferences(Some(path.clone()));
        assert!(!details.always_show_avatars());
        let revision = details.signal.revision();
        details.set_always_show_avatars(true);
        assert!(details.always_show_avatars());
        assert_ne!(details.signal.revision(), revision, "History redraws");
        assert!(CommitDetails::with_preferences(Some(path.clone())).always_show_avatars());
        let revision = details.signal.revision();
        details.set_always_show_avatars(true);
        assert_eq!(details.signal.revision(), revision, "no change, no redraw");
        details.set_always_show_avatars(false);
        assert!(!CommitDetails::with_preferences(Some(path.clone())).always_show_avatars());
        std::fs::write(&path, b"not json").unwrap();
        assert!(!CommitDetails::with_preferences(Some(path)).always_show_avatars());
    }
}
