use gitcomet_extension_api::hobotnica::{configured_state_dir, resolve_path};
use gitcomet_extension_api::{
    HostedAction, HostedMenuItem, NotificationKind, RepositoryHandle, RepositoryHandoff,
    RepositoryViewContext, ReviewContext, WindowHost,
};
use gitcomet_ui_kit::gpui::{App, Global, Pixels, Point, WindowId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::actions::api::{WorkflowJob, WorkflowRun};
use crate::api::RepoRef;
use crate::github::{IoPool, spawn_git_then_api};

pub(crate) const SEND_LABEL: &str = "Send to Hobotnica";
const MAX_BODY: usize = 64 * 1024;
const ENDPOINT: &str = "/api/integrations/githobotnica/draft";

#[derive(Default)]
pub(crate) struct Handoffs(pub HashMap<RepositoryHandle, RepositoryHandoff>);

impl Global for Handoffs {}

fn handoff_for<'a>(repository: &RepositoryHandle, cx: &'a App) -> Option<&'a RepositoryHandoff> {
    cx.try_global::<Handoffs>()?.0.get(repository)
}

pub(crate) fn forget(window: WindowId, repository: Option<&RepositoryHandle>, cx: &mut App) {
    if cx.has_global::<Handoffs>() {
        cx.global_mut::<Handoffs>().0.retain(|handle, _| {
            handle.window() != window || repository.is_some_and(|repository| handle != repository)
        });
    }
}

#[derive(Deserialize)]
struct Runtime {
    version: u32,
    port: u16,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Draft {
    worktree_path: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    thread_id: Option<String>,
    #[serde(skip)]
    hobotnica_state_dir: Option<String>,
    title: String,
    content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(flatten)]
    kind: DraftKind,
    untrusted_external: bool,
}

#[derive(Clone, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum DraftKind {
    DiffHunk {
        file_path: String,
        line_range: String,
    },
    Commit {
        commit_sha: String,
    },
    PrComment {
        pr_number: u64,
        author: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        file_path: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        line_range: Option<String>,
    },
}

impl Draft {
    fn new(
        context: &RepositoryViewContext,
        title: String,
        content: String,
        kind: DraftKind,
        cx: &App,
    ) -> Self {
        let handoff = handoff_for(&context.repository, cx);
        let branch = handoff
            .and_then(|handoff| handoff.branch.clone())
            .or_else(|| {
                let state = context.window.state(cx).ok()?;
                let repo = state
                    .repos
                    .iter()
                    .find(|repo| repo.id == context.repository.repo_id())?;
                repo.head_branch
                    .ready()
                    .filter(|branch| !branch.is_empty() && *branch != "HEAD")
                    .cloned()
            });
        Self {
            worktree_path: context.repository.workdir().to_path_buf(),
            thread_id: handoff.and_then(|handoff| handoff.thread_id.clone()),
            hobotnica_state_dir: handoff.and_then(|handoff| handoff.hobotnica_state_dir.clone()),
            title,
            content,
            branch,
            untrusted_external: matches!(kind, DraftKind::PrComment { .. }),
            kind,
        }
    }

    fn body(mut self) -> Result<Vec<u8>, String> {
        self.title.truncate(self.title.floor_char_boundary(512));
        self.content
            .truncate(self.content.floor_char_boundary(MAX_BODY));
        let mut body =
            serde_json::to_vec(&self).map_err(|_| "Could not encode the draft as JSON.")?;
        if body.len() <= MAX_BODY {
            return Ok(body);
        }
        let content = std::mem::take(&mut self.content);
        body = serde_json::to_vec(&self).map_err(|_| "Could not encode the draft as JSON.")?;
        if body.len() >= MAX_BODY {
            return Err("The draft metadata exceeds 64 KB.".into());
        }
        let mut lo = 0;
        let mut hi = content.len();
        while lo < hi {
            let middle = lo + (hi - lo).div_ceil(2);
            self.content.clear();
            self.content
                .push_str(&content[..content.floor_char_boundary(middle)]);
            let candidate =
                serde_json::to_vec(&self).map_err(|_| "Could not encode the draft as JSON.")?;
            if candidate.len() <= MAX_BODY {
                body = candidate;
                lo = middle;
            } else {
                hi = middle - 1;
            }
        }
        Ok(body)
    }
}

fn state_dir(
    bound: Option<&str>,
    env: impl Fn(&str) -> Option<OsString>,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(path) = bound {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err("The bound Hobotnica state directory needs an absolute path.".into());
        }
        return Ok(path.to_owned());
    }
    if let Some(path) = configured_state_dir(&env)? {
        return Ok(path);
    }
    let data = env("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| home.map(|path| path.join(".local/share")))
        .ok_or("Could not determine the Hobotnica data directory.")?;
    Ok(data.join("hobotnica/userdata"))
}

fn open_file(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use rustix::fs::{Mode, OFlags, open};
        open(
            path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(Into::into)
    }
    #[cfg(not(unix))]
    File::open(path)
}

fn read_small(file: File, limit: usize) -> io::Result<Vec<u8>> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("expected a regular file"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(io::Error::other("file exceeds its size limit"));
    }
    Ok(bytes)
}

fn read_token(path: &Path) -> Result<String, String> {
    fn check(metadata: &fs::Metadata) -> io::Result<()> {
        if !metadata.is_file() {
            return Err(io::Error::other(
                "expected a regular file, without symlinks",
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            if metadata.uid() != rustix::process::getuid().as_raw()
                || metadata.mode() & 0o7777 != 0o600
            {
                return Err(io::Error::other(
                    "expected a file owned by this user with mode 0600",
                ));
            }
        }
        Ok(())
    }
    let read = || -> io::Result<Vec<u8>> {
        check(&fs::symlink_metadata(path)?)?;
        let file = open_file(path)?;
        check(&file.metadata()?)?;
        read_small(file, 4096)
    };
    let bytes =
        read().map_err(|error| format!("Could not read the Hobotnica bridge token: {error}"))?;
    let token = std::str::from_utf8(&bytes)
        .map(str::trim)
        .unwrap_or_default();
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("The Hobotnica bridge token is invalid.".into());
    }
    Ok(token.to_owned())
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Delivery {
    Delivered,
    Ambiguous,
}

fn send_from(state: &Path, home: Option<&Path>, body: &[u8]) -> Result<Delivery, String> {
    let state = resolve_path(state, home)?;
    let runtime_path = resolve_path(&state.join("server-runtime.json"), home)?;
    let bytes = open_file(&runtime_path)
        .and_then(|file| read_small(file, MAX_BODY))
        .map_err(|error| format!("Could not read Hobotnica server-runtime.json: {error}"))?;
    let runtime: Runtime =
        serde_json::from_slice(&bytes).map_err(|_| "Hobotnica server-runtime.json is invalid.")?;
    if runtime.version != 1 || runtime.port == 0 {
        return Err("Hobotnica server-runtime.json has an unsupported version or port.".into());
    }
    let secrets = resolve_path(&state.join("secrets"), home)?;
    let token = read_token(&secrets.join("githobotnica-bridge-token"))?;

    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    let agent = AGENT.get_or_init(|| {
        ureq::Agent::new_with_config(
            ureq::Agent::config_builder()
                .proxy(None)
                .max_redirects(0)
                .http_status_as_error(false)
                .timeout_connect(Some(Duration::from_millis(500)))
                .timeout_recv_response(Some(Duration::from_secs(2)))
                .timeout_recv_body(Some(Duration::from_secs(2)))
                .timeout_global(Some(Duration::from_secs(3)))
                .build(),
        )
    });
    let mut response = agent
        .post(format!("http://127.0.0.1:{}{ENDPOINT}", runtime.port))
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|_| "Could not reach the Hobotnica bridge.")?;
    if response.status() != 200 {
        return Err(format!(
            "Hobotnica returned HTTP {}.",
            response.status().as_u16()
        ));
    }
    #[derive(Deserialize)]
    struct Reply {
        ok: bool,
        status: Delivery,
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(MAX_BODY as u64)
        .read_to_vec()
        .map_err(|_| "Could not read the Hobotnica response.")?;
    let reply: Reply =
        serde_json::from_slice(&body).map_err(|_| "Hobotnica returned an invalid response.")?;
    if reply.ok {
        Ok(reply.status)
    } else {
        Err("Hobotnica rejected the draft.".into())
    }
}

fn send(draft: Draft) -> Result<Delivery, String> {
    send_with_env(
        draft,
        |key| std::env::var_os(key),
        std::env::home_dir().as_deref(),
    )
}

fn send_with_env(
    draft: Draft,
    env: impl Fn(&str) -> Option<OsString>,
    home: Option<&Path>,
) -> Result<Delivery, String> {
    if !draft.worktree_path.is_absolute() {
        return Err("The draft needs an absolute worktree path.".into());
    }
    let state = state_dir(draft.hobotnica_state_dir.as_deref(), env, home)?;
    send_from(&state, home, &draft.body()?)
}

fn feedback(window: &WindowHost, delivery: Result<Delivery, String>, cx: &mut App) {
    let (kind, text) = match delivery {
        Ok(Delivery::Delivered) => (NotificationKind::Success, "Sent draft to Hobotnica".into()),
        Ok(Delivery::Ambiguous) => (
            NotificationKind::Warning,
            "Hobotnica found more than one match for this draft.".into(),
        ),
        Err(error) => (
            NotificationKind::Error,
            format!("Could not send to Hobotnica: {error}"),
        ),
    };
    let _ = window.toast(kind, text, Vec::new(), cx);
}

fn dispatch(window: WindowHost, draft: Draft, cx: &App) {
    cx.spawn(async move |cx| {
        let result = IoPool::Api
            .run(cx.background_executor(), move || send(draft))
            .await;
        cx.update(|cx| feedback(&window, result, cx));
    })
    .detach();
}

pub(crate) fn send_selection(
    context: RepositoryViewContext,
    selection: ReviewContext,
    cx: &mut App,
) {
    match selection {
        ReviewContext::Commit(id) => {
            let reader = context.window.repository_reader();
            let repository = context.repository.clone();
            let mut draft = Draft::new(
                &context,
                String::new(),
                String::new(),
                DraftKind::Commit {
                    commit_sha: id.as_ref().to_owned(),
                },
                cx,
            );
            spawn_git_then_api(
                cx,
                move || {
                    let repo = reader
                        .repository(&repository)
                        .map_err(|_| "The repository is no longer available.")?;
                    let details = repo
                        .commit_details(&id)
                        .map_err(|_| "Could not read the commit message.")?;
                    draft.title = details
                        .message
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .to_owned();
                    if draft.title.trim().is_empty() {
                        draft.title = format!("Commit {}", id.as_ref());
                    }
                    draft.content = details.message;
                    Ok(draft)
                },
                send,
                move |result, cx| feedback(&context.window, result, cx),
            );
        }
        ReviewContext::DiffHunk { target, patch } => {
            let text = String::from_utf8_lossy(patch.as_bytes());
            let Some((path, range)) = target.file_path().zip(hunk_range(&text)) else {
                feedback(
                    &context.window,
                    Err("Could not read the selected diff hunk.".into()),
                    cx,
                );
                return;
            };
            let file_path = path.to_string_lossy().into_owned();
            let mut draft = Draft::new(
                &context,
                format!("Diff hunk in {file_path}"),
                text.into_owned(),
                DraftKind::DiffHunk {
                    file_path,
                    line_range: range,
                },
                cx,
            );
            if let Some(path) = target
                .worktree()
                .filter(|path| *path != draft.worktree_path)
            {
                draft.worktree_path = path.to_owned();
                draft.thread_id = None;
                draft.branch = None;
                if let Ok(state) = context.window.state(cx)
                    && let Some(repo) = state
                        .repos
                        .iter()
                        .find(|repo| repo.id == context.repository.repo_id())
                    && let Some(worktree) = repo.worktrees.ready().and_then(|worktrees| {
                        worktrees.iter().find(|worktree| worktree.path == path)
                    })
                {
                    draft.branch = worktree.branch.clone();
                }
            }
            dispatch(context.window, draft, cx);
        }
        _ => {}
    }
}

fn hunk_range(patch: &str) -> Option<String> {
    let header = patch.lines().find(|line| line.starts_with("@@ "))?;
    let mut parts = header.split_ascii_whitespace().skip(1);
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let (start, count) = new.split_once(',').unwrap_or((new, "1"));
    let (start, count) = if count == "0" {
        old.split_once(',').unwrap_or((old, "1"))
    } else {
        (start, count)
    };
    Some(line_range(
        start.parse().ok()?,
        count.parse::<u32>().ok()?.saturating_sub(1),
    ))
}

fn line_range(start: u32, offset: u32) -> String {
    if offset == 0 {
        start.to_string()
    } else {
        format!("{start}-{}", start.saturating_add(offset))
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn comment_menu(
    context: &RepositoryViewContext,
    anchor: Point<Pixels>,
    noun: &str,
    number: u64,
    branch: Option<&str>,
    (author, body): (&str, &str),
    thread: Option<&crate::api::ReviewThread>,
    cx: &mut App,
) {
    let file_path = thread.map(|thread| thread.path.clone());
    let line_range = thread.and_then(|thread| {
        let end = thread.line.or(thread.original_line)?;
        let start = thread
            .start_line
            .filter(|start| *start <= end)
            .unwrap_or(end);
        Some(line_range(start, end - start))
    });
    let mut draft = Draft::new(
        context,
        format!("{noun} #{number} comment by {author}"),
        body.to_owned(),
        DraftKind::PrComment {
            pr_number: number,
            author: author.to_owned(),
            file_path,
            line_range,
        },
        cx,
    );
    draft.branch = branch.map(str::to_owned);
    let window = context.window.clone();
    let _ = context.window.open_menu(
        anchor,
        vec![HostedMenuItem::action(HostedAction::new(
            SEND_LABEL,
            move |cx| dispatch(window.clone(), draft.clone(), cx),
        ))],
        cx,
    );
}

fn build_log_snippet_draft(
    context: &RepositoryViewContext,
    title: String,
    content: String,
    branch: Option<&str>,
    commit_sha: &str,
    cx: &App,
) -> Draft {
    let mut draft = Draft::new(
        context,
        title,
        content,
        DraftKind::Commit {
            commit_sha: commit_sha.to_owned(),
        },
        cx,
    );
    draft.untrusted_external = true;
    if let Some(branch) = branch {
        // The checkout can change after a thread opens its worktree. Only
        // the original handoff can establish which branch that thread owns.
        let bound = handoff_for(&context.repository, cx).and_then(|h| h.branch.as_deref());
        if bound != Some(branch) {
            draft.thread_id = None;
        }
        draft.branch = Some(branch.to_owned());
    }
    draft
}

pub(crate) fn send_log_snippet(
    context: &RepositoryViewContext,
    title: String,
    content: String,
    branch: Option<&str>,
    commit_sha: &str,
    cx: &mut App,
) {
    let draft = build_log_snippet_draft(context, title, content, branch, commit_sha, cx);
    dispatch(context.window.clone(), draft, cx);
}

pub(crate) struct JobFailure<'a> {
    pub repo: &'a RepoRef,
    pub run: &'a WorkflowRun,
    pub job: &'a WorkflowJob,
    pub attempt: u32,
    pub excerpt: &'a str,
}

impl JobFailure<'_> {
    fn draft(&self, context: &RepositoryViewContext, cx: &App) -> Draft {
        // Keep room for the excerpt even for long matrix job names.
        fn label(text: &str) -> String {
            if text.len() > 256 {
                format!("{}… [truncated]", &text[..text.floor_char_boundary(256)])
            } else {
                text.to_owned()
            }
        }
        let run = self.run;
        let workflow = label(
            run.name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&run.path),
        );
        let job = label(&self.job.name);
        let branch = run.head_branch.as_deref().filter(|s| !s.is_empty());
        let content = format!(
            "Repository: {}\nWorkflow: {workflow} #{} (attempt {})\nJob: {job}\n\
             {}/actions/runs/{}/job/{}\nBranch: {}\nCommit: {}\n\n{}",
            self.repo.slug(),
            run.run_number,
            self.attempt,
            self.repo.web_url(),
            run.id,
            self.job.id,
            branch.unwrap_or("unknown"),
            run.head_sha,
            self.excerpt,
        );
        let mut draft = build_log_snippet_draft(
            context,
            format!("CI failure: {job} (run #{})", run.run_number),
            content,
            branch,
            &run.head_sha,
            cx,
        );
        // A run without a head branch must not inherit the tab's branch.
        if branch.is_none() {
            draft.branch = None;
            draft.thread_id = None;
        }
        draft
    }

    pub(crate) fn send(self, context: &RepositoryViewContext, cx: &App) {
        dispatch(context.window.clone(), self.draft(context, cx), cx);
    }
}

#[cfg(test)]
mod tests;
