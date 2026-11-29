//! Background commit messages and GitHub author avatars for History.

use crate::api::{Client, RepoRef};
use crate::git::is_oid;
use crate::remotes::github_remotes;
use gitcomet_core::domain::{Commit, Remote};
use gitcomet_extension_api::{
    HistoryAnnotator, HistoryRowAnnotation, HostNotifier, RepositoryViewContext, Slot, SlotSignal,
};
use gitcomet_ui_kit::gpui::{App, SharedString, WindowId};
use lru::LruCache;
use serde_json::{Value, json};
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

struct State {
    commits: LruCache<CommitKey, DetailState>,
    avatars: LruCache<String, AvatarState>,
    pending: LruCache<CommitKey, ()>,
    lookups: LruCache<String, CommitKey>,
    repos: LruCache<PathBuf, Repos>,
    notifiers: LruCache<WindowId, HostNotifier>,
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
            notifiers: cache(128),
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

    fn has_work(&self, client: Option<&Client>) -> bool {
        !self.pending.is_empty() || (client.is_some() && !self.lookups.is_empty())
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

/// Wakes rows whose authors waited for sign-in.
pub fn account_ready() {
    if let Some(details) = DETAILS.get() {
        let has_authors = {
            let state = details.lock();
            !state.lookups.is_empty() || !state.avatars.is_empty()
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
            .get_or_insert(context.window.id(), || context.window.notifier());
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
        let client = crate::github::client(cx);
        {
            let mut latest = self
                .client
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if client.as_ref().map(Client::session) != latest.as_ref().map(Client::session) {
                *latest = client.clone();
                state.avatars.clear();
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
        if !state.working && state.has_work(client.as_ref()) {
            state.working = true;
            let details = self.clone();
            cx.background_executor()
                .spawn(async move { details.work() })
                .detach();
        }
        row
    }

    fn redraw(&self) {
        self.signal.bump();
        let notifiers: Vec<_> = self
            .lock()
            .notifiers
            .iter()
            .map(|(_, notifier)| notifier.clone())
            .collect();
        for notifier in notifiers {
            notifier.notify(Slot::History);
        }
    }

    fn work(&self) {
        let mut changed = false;
        loop {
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
            for (workdir, ids) in pending {
                for chunk in ids.chunks(COMMIT_BATCH) {
                    self.read(&workdir, chunk);
                    changed = true;
                }
            }
            changed |= self.look_up();
            let mut state = self.lock();
            if !state.has_work(self.latest_client().as_ref()) {
                state.working = false;
                break;
            }
        }
        if changed {
            self.redraw();
        }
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
            let Some(client) = self.latest_client() else {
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
            for repo in repos.iter() {
                if left.is_empty() {
                    break;
                }
                let mut missing = Vec::new();
                for chunk in left.chunks(AVATAR_BATCH) {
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
                if errors.contains(&email) {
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
    let data = client.query(&query, json!({ "owner": repo.owner, "name": repo.name }))?;
    let repository = data
        .get("repository")
        .and_then(Value::as_object)
        .ok_or_else(|| crate::api::ApiError("GitHub did not return the repository".into()))?;
    Ok(commits
        .iter()
        .enumerate()
        .filter_map(|(index, (email, _))| {
            let commit = repository.get(&format!("c{index}"))?.as_object()?;
            let avatar = commit
                .get("author")
                .and_then(|author| author.get("user"))
                .and_then(|user| user.get("avatarUrl"))
                .and_then(Value::as_str)
                .map(str::to_string);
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
