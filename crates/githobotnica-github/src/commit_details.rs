//! Authors' GitHub pictures and the rest of each commit's message, for
//! History rows, as GitKraken shows them. Rows ask for what they show; a
//! background task reads those commits with Git, finds the authors' GitHub
//! accounts, and has History draw them again.

use crate::api::{Client, RepoRef};
use crate::remotes::github_remotes;
use gitcomet_core::domain::Commit;
use gitcomet_extension_api::{
    HistoryAnnotator, HistoryRowAnnotation, HostNotifier, RepositoryViewContext, Slot, SlotSignal,
};
use gitcomet_ui_kit::gpui::{App, SharedString, WindowId};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// The longest detail drawn after a summary.
const MAX_DETAIL_CHARS: usize = 300;
/// GitHub GraphQL aliases per avatar lookup.
const AVATAR_BATCH: usize = 50;

#[derive(Clone)]
struct Detail {
    email: String,
    body: Option<SharedString>,
}

#[derive(Default)]
struct State {
    /// Commit details by repository and full commit id.
    commits: HashMap<PathBuf, HashMap<String, Detail>>,
    /// Avatar by author email; `None` when GitHub knows no account for it.
    avatars: HashMap<String, Option<String>>,
    /// Commits a row asked for, not read yet, by repository.
    pending: HashMap<PathBuf, HashSet<String>>,
    /// Emails to ask GitHub about, each with a commit of theirs and its
    /// repository. They wait here until the account is ready.
    lookups: HashMap<String, (PathBuf, String)>,
    /// Each workdir's GitHub repositories, preferred first, to find a commit in.
    repos: HashMap<PathBuf, Vec<RepoRef>>,
    working: bool,
    /// Who to wake when rows can be drawn again, by window.
    notifiers: HashMap<WindowId, HostNotifier>,
}

/// Shared by the annotator and its background task.
#[derive(Clone)]
pub struct CommitDetails {
    state: Arc<Mutex<State>>,
    signal: SlotSignal,
}

/// The one instance, so the account check can wake it.
static DETAILS: OnceLock<CommitDetails> = OnceLock::new();

/// Called when the GitHub account is ready: rows whose authors waited for
/// it are drawn again, which looks them up.
pub fn account_ready() {
    if let Some(details) = DETAILS.get() {
        details.redraw();
    }
}

impl CommitDetails {
    pub fn new() -> Self {
        DETAILS
            .get_or_init(|| Self {
                state: Arc::default(),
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

    fn annotate(
        &self,
        context: &RepositoryViewContext,
        commit: &Commit,
        cx: &App,
    ) -> HistoryRowAnnotation {
        let workdir = context.repository.workdir();
        let id = commit.id.as_ref();
        let mut state = self.lock();
        state
            .notifiers
            .entry(context.window.id())
            .or_insert_with(|| context.window.notifier());
        if !state.repos.contains_key(workdir) {
            let repos = context
                .window
                .state(cx)
                .map(|app| {
                    let mut repos: Vec<RepoRef> = Vec::new();
                    for remote in github_remotes(&app, context.repository.repo_id()) {
                        if !repos.contains(&remote.repo) {
                            repos.push(remote.repo);
                        }
                    }
                    repos
                })
                .unwrap_or_default();
            state.repos.insert(workdir.to_path_buf(), repos);
        }
        let mut row = HistoryRowAnnotation::default();
        let detail = state
            .commits
            .get(workdir)
            .and_then(|commits| commits.get(id))
            .cloned();
        match detail {
            Some(detail) => {
                match state.avatars.get(&detail.email) {
                    Some(Some(avatar)) => row = row.with_avatar(avatar.clone()),
                    Some(None) => {}
                    None => {
                        state
                            .lookups
                            .entry(detail.email.clone())
                            .or_insert_with(|| (workdir.to_path_buf(), id.to_string()));
                    }
                }
                if let Some(body) = detail.body {
                    row = row.with_detail(body);
                }
            }
            None => {
                state
                    .pending
                    .entry(workdir.to_path_buf())
                    .or_default()
                    .insert(id.to_string());
            }
        }
        let client = crate::github::client(cx);
        let work = !state.pending.is_empty() || (!state.lookups.is_empty() && client.is_some());
        if work && !state.working {
            state.working = true;
            let details = self.clone();
            cx.background_executor()
                .spawn(async move { details.work(client) })
                .detach();
        }
        row
    }

    fn redraw(&self) {
        self.signal.bump();
        let notifiers: Vec<HostNotifier> = self.lock().notifiers.values().cloned().collect();
        for notifier in notifiers {
            notifier.notify(Slot::History);
        }
    }

    /// Reads the commits rows asked for, then asks GitHub about their
    /// authors, until nothing is left that it can do.
    fn work(&self, client: Option<Client>) {
        loop {
            let (pending, lookups, repos) = {
                let mut state = self.lock();
                let pending = std::mem::take(&mut state.pending);
                let lookups = if client.is_some() {
                    std::mem::take(&mut state.lookups)
                } else {
                    HashMap::new()
                };
                if pending.is_empty() && lookups.is_empty() {
                    state.working = false;
                    return;
                }
                (pending, lookups, state.repos.clone())
            };
            for (workdir, ids) in pending {
                self.read(&workdir, ids);
            }
            if let Some(client) = &client {
                self.look_up(client, lookups, &repos);
            }
            self.redraw();
        }
    }

    fn read(&self, workdir: &Path, ids: HashSet<String>) {
        let ids: Vec<String> = {
            let state = self.lock();
            let known = state.commits.get(workdir);
            ids.into_iter()
                .filter(|id| known.is_none_or(|known| !known.contains_key(id)))
                .collect()
        };
        if ids.is_empty() {
            return;
        }
        let details = crate::git::commit_details(workdir, &ids).unwrap_or_default();
        let mut state = self.lock();
        for detail in details {
            if !state.avatars.contains_key(&detail.email)
                && let Some(avatar) = noreply_avatar(&detail.email)
            {
                state.avatars.insert(detail.email.clone(), Some(avatar));
            }
            state
                .commits
                .entry(workdir.to_path_buf())
                .or_default()
                .insert(
                    detail.id,
                    Detail {
                        email: detail.email,
                        body: detail_line(&detail.body),
                    },
                );
        }
    }

    /// Asks each workdir's repositories in turn about the authors' commits;
    /// an author none of them has a commit of stays without a picture.
    fn look_up(
        &self,
        client: &Client,
        lookups: HashMap<String, (PathBuf, String)>,
        repos: &HashMap<PathBuf, Vec<RepoRef>>,
    ) {
        let mut by_workdir: HashMap<PathBuf, Vec<(String, String)>> = HashMap::new();
        for (email, (workdir, id)) in lookups {
            by_workdir.entry(workdir).or_default().push((email, id));
        }
        let mut avatars = HashMap::new();
        for (workdir, mut left) in by_workdir {
            for repo in repos.get(&workdir).into_iter().flatten() {
                if left.is_empty() {
                    break;
                }
                let mut missing = Vec::new();
                for chunk in left.chunks(AVATAR_BATCH) {
                    let Ok(found) = lookup_avatars(client, repo, chunk) else {
                        missing.extend_from_slice(chunk);
                        continue;
                    };
                    for (lookup, result) in chunk.iter().zip(found) {
                        match result {
                            Lookup::Found(avatar) => {
                                avatars.insert(lookup.0.clone(), avatar);
                            }
                            Lookup::NotOnGitHub => missing.push(lookup.clone()),
                        }
                    }
                }
                left = missing;
            }
            for (email, _) in left {
                avatars.insert(email, None);
            }
        }
        self.lock().avatars.extend(avatars);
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
    match local.split_once('+') {
        Some((id, _)) if id.bytes().all(|byte| byte.is_ascii_digit()) => Some(format!(
            "https://avatars.githubusercontent.com/u/{id}?s=80&v=4"
        )),
        Some((_, login)) => Some(format!("https://github.com/{login}.png?size=80")),
        None => Some(format!("https://github.com/{local}.png?size=80")),
    }
}

enum Lookup {
    /// The commit's author, as GitHub matched them: their picture, or
    /// `None` when the email belongs to no account.
    Found(Option<String>),
    /// GitHub does not have the commit (not pushed there).
    NotOnGitHub,
}

/// Each commit's author picture, by asking GitHub about the commits.
fn lookup_avatars(
    client: &Client,
    repo: &RepoRef,
    commits: &[(String, String)],
) -> crate::api::Result<Vec<Lookup>> {
    let fields: String = commits
        .iter()
        .enumerate()
        .filter(|(_, (_, id))| id.len() == 40 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|(index, (_, id))| {
            format!(
                "c{index}: object(oid: \"{id}\") {{ ... on Commit {{ author {{ user {{ avatarUrl(size: 80) }} }} }} }} "
            )
        })
        .collect();
    let query = format!(
        "query($owner: String!, $name: String!) {{ repository(owner: $owner, name: $name) {{ {fields}}} }}"
    );
    let data = client.query(&query, json!({ "owner": repo.owner, "name": repo.name }))?;
    let repository = data.get("repository").cloned().unwrap_or(Value::Null);
    Ok((0..commits.len())
        .map(|index| match repository.get(format!("c{index}")) {
            Some(Value::Object(commit)) => Lookup::Found(
                commit
                    .get("author")
                    .and_then(|author| author.get("user"))
                    .and_then(|user| user.get("avatarUrl"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            ),
            _ => Lookup::NotOnGitHub,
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
            Some("https://avatars.githubusercontent.com/u/12345?s=80&v=4")
        );
        assert_eq!(
            noreply_avatar("octo@users.noreply.github.com").as_deref(),
            Some("https://github.com/octo.png?size=80")
        );
        assert_eq!(noreply_avatar("me@example.com"), None);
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
