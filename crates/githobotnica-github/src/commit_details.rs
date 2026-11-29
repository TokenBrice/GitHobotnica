//! Background commit messages and GitHub author avatars for History.

use crate::api::{Client, RepoRef};
use crate::git::is_oid;
use crate::github::IoPool;
use crate::remotes::github_remotes;
use gitcomet_core::domain::{Commit, Remote};
use gitcomet_extension_api::{
    HistoryAnnotator, HistoryRowAnnotation, HostNotifier, RepositoryViewContext, Slot, SlotSignal,
};
use gitcomet_ui_kit::gpui::{App, BackgroundExecutor, SharedString, WindowId};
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
const DETAIL_RETRY: Duration = Duration::from_secs(5 * 60);
const MISSING_AVATAR_TTL: Duration = Duration::from_secs(24 * 60 * 60);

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

struct Repos {
    remotes: Arc<Vec<Remote>>,
    candidates: Arc<Vec<RepoRef>>,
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
        let commits: Vec<_> = self
            .commits
            .iter()
            .filter(|((path, _), _)| path == workdir)
            .map(|(key, _)| key.clone())
            .collect();
        for key in commits {
            self.commits.pop(&key);
        }
        let pending: Vec<_> = self
            .pending
            .iter()
            .filter(|((path, _), _)| path == workdir)
            .map(|(key, _)| key.clone())
            .collect();
        for key in pending {
            self.pending.pop(&key);
        }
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

#[derive(Clone)]
pub struct CommitDetails {
    state: Arc<Mutex<State>>,
    client: Arc<RwLock<Option<Client>>>,
    signal: SlotSignal,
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
            let has_authors = !state.lookups.is_empty() || !state.avatars.is_empty();
            state.avatars.clear();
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
            .get_or_init(|| Self {
                state: Arc::default(),
                client: Arc::default(),
                signal: SlotSignal::default(),
            })
            .clone()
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
        HistoryAnnotator::new(self.signal.clone(), move |context, commit, cx| {
            details.annotate(context, commit, cx)
        })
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
                let mut candidates = Vec::new();
                for remote in github_remotes(&app, repo_id) {
                    if !candidates.contains(&remote.repo) {
                        candidates.push(remote.repo);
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
        let mut row = HistoryRowAnnotation::default();
        match state.commits.get(&key).cloned() {
            Some(DetailState::Ready { email, body }) => {
                if let Some(avatar) = state.avatar(&email, &key, now) {
                    row = row.with_avatar(avatar);
                }
                if let Some(body) = body {
                    row = row.with_detail(body);
                }
            }
            Some(detail) if !detail.retry_due(now) => {}
            _ => {
                state.pending.put(key, ());
            }
        }
        let has_work = !state.pending.is_empty()
            || (!state.lookups.is_empty() && self.latest_client().is_some());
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

    fn redraw(&self) {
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
                let has_api = !state.lookups.is_empty() && client.is_some();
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
                changed |= IoPool::Api.run(executor, move || details.look_up()).await;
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
            for repo in repos.iter().filter(|repo| client.supports(repo)) {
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
}

/// A body as one quiet line: its lines joined, cut to a readable length.
fn detail_line(body: &str) -> Option<SharedString> {
    let joined = body
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("  ");
    if joined.is_empty() {
        return None;
    }
    let cut: String = joined.chars().take(MAX_DETAIL_CHARS).collect();
    Some(cut.into())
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
        let details = CommitDetails {
            state: Arc::default(),
            client: Arc::default(),
            signal: SlotSignal::default(),
        };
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
        assert!(!state.notifiers.contains_key(&second));
    }

    #[test]
    fn bodies_read_as_one_line() {
        assert_eq!(detail_line("\n  \n"), None);
        assert_eq!(
            detail_line("First line.\n\nCo-authored-by: A <a@b.c>\n").as_deref(),
            Some("First line.  Co-authored-by: A <a@b.c>")
        );
        assert_eq!(
            detail_line(&"x".repeat(500)).map(|line| line.len()),
            Some(MAX_DETAIL_CHARS)
        );
    }
}
