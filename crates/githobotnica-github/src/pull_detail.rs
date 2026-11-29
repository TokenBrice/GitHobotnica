//! One pull request: its conversation, its changes with review threads in
//! the diff, and its checks.

use crate::actions::OpenActions;
use crate::api::{
    Actor, CheckContext, CheckOutcome, Client, Comment, Label, Nodes, PullDetail, PullPage,
    RepoRef, ReviewThread, login,
};
use crate::files::FilesView;
use crate::git::PullRevision;
use crate::github::{
    CancellableTask, GitHub, IoPool, github, spawn_git_work, spawn_work, spawn_work_cancellable,
};
use crate::pulls::PullsView;
use crate::remotes::GitHubRemote;
use crate::ui::{self, Load};
use crate::util::{ago, auth_session};
use gitcomet_core::services::WorktreeCheckout;
use gitcomet_extension_api::{MarkdownView, NotificationKind, RepositoryViewContext};
use gitcomet_state::msg::Msg;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle, Scrollbar,
    ScrollbarAxis, Segment, SegmentedControl, TextInput, TextInputSecondarySubmit, author_avatar,
    author_avatar_sized, diff_stat,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, FontWeight, KeyDownEvent, Rgba,
    ScrollHandle, SharedString, Subscription, UniformListScrollHandle, WeakEntity, Window,
    container_query, div, uniform_list,
};
use gitcomet_ui_kit::icons::svg_spinner;
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::{TextInputChanged, restrict_scroll_to_vertical_axis};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The metadata rail's width beside the conversation, in design pixels.
const RAIL_WIDTH: f32 = 280.0;
/// The conversation's reading measure.
const PROSE_MAX_WIDTH: f32 = 760.0;
/// From this pane width on, metadata moves into a rail of its own.
const WIDE_LAYOUT_WIDTH: f32 = 1280.0;
const CHECKS_MAX_WIDTH: f32 = 960.0;
const CHECK_ROW_HEIGHT: f32 = 36.0;
/// Timeline entries drawn at first, and added per "Show earlier".
const TIMELINE_PAGE: usize = 50;
/// Lines of an outdated thread's diff hunk shown above its comments.
pub(crate) const HUNK_TAIL_LINES: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Conversation,
    Files,
    Checks,
}

const TABS: [Tab; 3] = [Tab::Conversation, Tab::Files, Tab::Checks];

/// Which checks the Checks tab lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CheckFilter {
    #[default]
    All,
    Failed,
    Running,
}

const CHECK_FILTERS: [CheckFilter; 3] =
    [CheckFilter::All, CheckFilter::Failed, CheckFilter::Running];

impl CheckFilter {
    fn admits(self, outcome: CheckOutcome) -> bool {
        match self {
            Self::All => true,
            Self::Failed => outcome == CheckOutcome::Failed,
            Self::Running => outcome == CheckOutcome::Pending,
        }
    }
}

/// A check as the Checks tab lists it, worked out once per load.
#[derive(Clone, Debug, PartialEq)]
struct CheckRow {
    name: SharedString,
    outcome: CheckOutcome,
    detail: SharedString,
    url: Option<String>,
    run_id: Option<u64>,
    rerunnable: bool,
}

/// Failed first, then running, passed and skipped; by name within each.
fn check_tier(outcome: CheckOutcome) -> u8 {
    match outcome {
        CheckOutcome::Failed => 0,
        CheckOutcome::Pending => 1,
        CheckOutcome::Passed => 2,
        CheckOutcome::Skipped => 3,
    }
}

fn check_rows(pull: &PullDetail) -> Vec<CheckRow> {
    let Some(checks) = pull.checks() else {
        return Vec::new();
    };
    let mut rows: Vec<CheckRow> = checks
        .contexts
        .iter()
        .map(|check| CheckRow {
            name: check.name().to_string().into(),
            outcome: check.outcome(),
            detail: sentence_case(&check.detail()).into(),
            url: check.url().map(str::to_string),
            run_id: check.workflow_run_id(),
            rerunnable: matches!(
                check,
                CheckContext::CheckRun { status, conclusion, .. }
                    if status == "COMPLETED"
                        && matches!(conclusion.as_deref(), Some("FAILURE" | "TIMED_OUT" | "STARTUP_FAILURE"))
            ),
        })
        .collect();
    rows.sort_by(|a, b| {
        check_tier(a.outcome)
            .cmp(&check_tier(b.outcome))
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    rows
}

/// "timed out" → "Timed out".
fn sentence_case(text: &str) -> String {
    let mut chars = text.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CheckCounts {
    failed: usize,
    pending: usize,
    passed: usize,
    skipped: usize,
}

impl CheckCounts {
    fn of(rows: &[CheckRow]) -> Self {
        let mut counts = Self::default();
        for row in rows {
            match row.outcome {
                CheckOutcome::Failed => counts.failed += 1,
                CheckOutcome::Pending => counts.pending += 1,
                CheckOutcome::Passed => counts.passed += 1,
                CheckOutcome::Skipped => counts.skipped += 1,
            }
        }
        counts
    }

    fn total(self) -> usize {
        self.failed + self.pending + self.passed + self.skipped
    }

    /// "2 failing · 1 running · 21 passed".
    fn summary(self) -> String {
        let parts: Vec<String> = [
            (self.failed, "failing"),
            (self.pending, "running"),
            (self.passed, "passed"),
            (self.skipped, "skipped"),
        ]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, what)| format!("{count} {what}"))
        .collect();
        if parts.is_empty() {
            "No checks".to_string()
        } else {
            parts.join(" · ")
        }
    }

    fn outcome(self) -> Option<CheckOutcome> {
        if self.failed > 0 {
            Some(CheckOutcome::Failed)
        } else if self.pending > 0 {
            Some(CheckOutcome::Pending)
        } else if self.passed > 0 {
            Some(CheckOutcome::Passed)
        } else if self.skipped > 0 {
            Some(CheckOutcome::Skipped)
        } else {
            None
        }
    }
}

fn extract_job_id_from_url(url: &str, expected_host: &str, expected_run_id: u64) -> Option<u64> {
    let url = url::Url::parse(url).ok()?;
    if url.scheme() != "https" || !url.host_str()?.eq_ignore_ascii_case(expected_host) {
        return None;
    }
    let parse_id = |id: &str| {
        if !id.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        id.parse::<u64>().ok().filter(|id| *id > 0)
    };
    let segments: Vec<_> = url.path_segments()?.collect();
    let id = match segments.as_slice() {
        [_, _, "actions", "runs", run, "job", job, ..]
        | ["actions", "runs", run, "job", job, ..]
        | [_, _, "runs", run, "jobs", job, ..]
        | ["runs", run, "jobs", job, ..] => {
            if parse_id(run)? != expected_run_id {
                return None;
            }
            *job
        }
        // With a workflowRun, the bare /runs/<id> is the check-run/job database ID.
        [_, _, "runs", job, rest @ ..] | ["runs", job, rest @ ..]
            if rest.first() != Some(&"jobs") =>
        {
            *job
        }
        _ => return None,
    };
    parse_id(id)
}

/// Where "Review in worktree" puts the pull request: beside the repository.
fn worktree_path(workdir: &Path, number: u64) -> PathBuf {
    let name = workdir.file_name().map_or_else(
        || "repository".to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    workdir
        .parent()
        .unwrap_or(workdir)
        .join(format!("{name}-pr-{number}"))
}

/// Whether a blocked checkout needs to stash untracked files too.
fn checkout_blocker(error: &str) -> Option<bool> {
    let error = error.to_ascii_lowercase();
    if error.contains("would be overwritten") {
        Some(error.contains("untracked working tree files"))
    } else if error.contains("commit your changes or stash them") {
        Some(false)
    } else {
        None
    }
}

/// "alice wants to merge 3 commits", in the pull request's tense.
fn merge_summary(pull: &PullDetail) -> String {
    let commits = pull.commit_count.total_count;
    let verb = if pull.merged {
        "merged"
    } else if pull.is_open() {
        "wants to merge"
    } else {
        "proposed merging"
    };
    format!(
        "{} {verb} {commits} commit{}",
        login(&pull.author),
        if commits == 1 { "" } else { "s" }
    )
}

/// The last `lines` lines of a diff hunk: the ones the thread is about.
pub(crate) fn hunk_tail(hunk: &str, lines: usize) -> String {
    let all: Vec<&str> = hunk.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// Each reviewer once, with their latest decisive review, then everyone
/// still asked for one.
fn reviewer_states(pull: &PullDetail) -> Vec<(String, &'static str)> {
    let mut states: Vec<(String, &'static str)> = Vec::new();
    for review in pull.reviews.iter() {
        let state = match review.state.as_str() {
            "APPROVED" => "APPROVED",
            "CHANGES_REQUESTED" => "CHANGES_REQUESTED",
            "DISMISSED" => "DISMISSED",
            "COMMENTED" => "COMMENTED",
            _ => continue,
        };
        let who = login(&review.author).to_string();
        match states.iter_mut().find(|(name, _)| *name == who) {
            // A later comment does not undo an approval or a change request.
            Some((_, existing))
                if state != "COMMENTED"
                    || !matches!(*existing, "APPROVED" | "CHANGES_REQUESTED") =>
            {
                *existing = state
            }
            Some(_) => {}
            None => states.push((who, state)),
        }
    }
    for requested in pull.requested_reviewers() {
        match states.iter_mut().find(|(name, _)| *name == requested) {
            Some((_, state)) => *state = "REQUESTED",
            None => states.push((requested, "REQUESTED")),
        }
    }
    states
}

/// Plain keys only, and none while the user types in a field.
pub(crate) fn shortcut_key<'a>(event: &'a KeyDownEvent, window: &Window) -> Option<&'a str> {
    let modifiers = event.keystroke.modifiers;
    if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
        return None;
    }
    if window
        .context_stack()
        .iter()
        .any(|context| context.contains("TextInput"))
    {
        return None;
    }
    Some(event.keystroke.key.as_str())
}

/// Monospace ref chip: a branch, a path, a commit.
pub(crate) fn mono_chip(theme: AppTheme, text: impl Into<SharedString>) -> Div {
    div()
        .flex_none()
        .px_1p5()
        .py_0p5()
        .rounded(gitcomet_ui_kit::gpui::px(theme.radii.row))
        .bg(theme.hover_overlay())
        .font_family(UI_MONOSPACE_FONT_FAMILY)
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .text_color(theme.colors.foreground.primary)
        .child(text.into())
}

/// A review's state as a colour and a phrase.
fn review_phrase(theme: AppTheme, state: &str) -> (&'static str, Rgba) {
    let status = theme.colors.status;
    match state {
        "APPROVED" => ("approved", status.success.foreground),
        "CHANGES_REQUESTED" => ("requested changes", status.danger.foreground),
        "DISMISSED" => ("had a review dismissed", theme.colors.foreground.secondary),
        _ => ("reviewed", theme.colors.foreground.secondary),
    }
}

/// The text a markdown view shows for `source`.
fn shown_markdown(source: &str) -> String {
    if source.trim().is_empty() {
        "*No description provided.*".to_string()
    } else {
        source.to_string()
    }
}

/// Labels and assignees, read beside the pull request.
#[derive(Clone, Debug, Deserialize)]
struct PullMeta {
    labels: Nodes<Label>,
    assignees: Nodes<Actor>,
}

fn pull_meta(client: &Client, repo: &RepoRef, number: u64) -> crate::api::Result<Option<PullMeta>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Repository {
        pull_request: Option<PullMeta>,
    }
    #[derive(Deserialize)]
    struct Data {
        repository: Option<Repository>,
    }
    let data: Data = client.query(
        repo,
        "query($owner: String!, $name: String!, $number: Int!) { \
         repository(owner: $owner, name: $name) { pullRequest(number: $number) { \
         labels(first: 20) { nodes { name color } } \
         assignees(first: 20) { nodes { login avatarUrl } } } } }",
        serde_json::json!({ "owner": repo.owner, "name": repo.name, "number": number }),
    )?;
    Ok(data
        .repository
        .and_then(|repository| repository.pull_request))
}

/// A comment or a review in the conversation.
struct Entry {
    /// The comment's or review's id.
    key: String,
    who: String,
    when: String,
    /// The review's state, for a review.
    review: Option<String>,
    /// What it says, when it says anything.
    source: Option<String>,
    /// Its markdown, made only once it is within the shown window.
    body: Option<MarkdownView>,
}

/// An unresolved thread whose lines are no longer in the diff.
struct OutdatedThread {
    id: String,
    path: String,
    hunk: Option<SharedString>,
    comments: Vec<(String, String, Option<MarkdownView>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Busy {
    Checkout,
    Worktree,
}

pub struct PullDetailView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    remote: GitHubRemote,
    number: u64,
    page: Load<Rc<PullPage>>,
    meta: Option<Rc<PullMeta>>,
    request: u64,
    read_task: Option<CancellableTask>,
    meta_task: Option<CancellableTask>,
    resume_read: bool,
    session: Option<u64>,
    _github: Subscription,
    tab: Tab,
    focus: FocusHandle,
    /// Markdown views by comment or review id, with the source each shows.
    markdown: HashMap<String, (String, MarkdownView)>,
    description: Option<MarkdownView>,
    timeline: Vec<Entry>,
    /// How many of the latest timeline entries are drawn.
    timeline_shown: usize,
    outdated: Vec<OutdatedThread>,
    resolving: HashSet<String>,
    unresolved: usize,
    conversation_scroll: ScrollHandle,
    rail_scroll: ScrollHandle,
    checks: Vec<CheckRow>,
    check_counts: CheckCounts,
    check_filter: CheckFilter,
    check_visible: Vec<usize>,
    checks_scroll: UniformListScrollHandle,
    rerunning: HashSet<u64>,
    composer: Entity<TextInput>,
    _composer: [Subscription; 2],
    commenting: bool,
    posted_comments: Vec<Comment>,
    files: Option<Entity<FilesView>>,
    _files: Option<Subscription>,
    /// Pending comments in the files view, as last seen.
    pending: usize,
    busy: Option<(Busy, SharedString)>,
    error: Option<SharedString>,
    checkout_blocked: Option<bool>,
    owner: WeakEntity<PullsView>,
}

impl PullDetailView {
    pub fn new(
        context: RepositoryViewContext,
        remote: GitHubRemote,
        number: u64,
        owner: WeakEntity<PullsView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let github = github(cx);
        let session = auth_session(github.read(cx));
        let observe = cx.observe(&github, |this, _, cx| this.account_changed(cx));
        let composer = ui::text_input("Leave a comment", true, cx);
        composer.update(cx, |input, cx| {
            input.set_submit_on_secondary_enter(true, cx);
            input.set_scrollable(ScrollHandle::new(), 240.0, cx);
        });
        let composer_events = [
            cx.subscribe(&composer, |this, _, _: &TextInputSecondarySubmit, cx| {
                this.comment(cx)
            }),
            // The Comment button follows whether there is anything to send.
            cx.subscribe(&composer, |_, _, _: &TextInputChanged, cx| cx.notify()),
        ];
        let mut this = Self {
            context,
            github,
            session,
            _github: observe,
            remote,
            number,
            page: Load::Idle,
            meta: None,
            request: 0,
            read_task: None,
            meta_task: None,
            resume_read: false,
            tab: Tab::Conversation,
            focus: cx.focus_handle(),
            markdown: HashMap::new(),
            description: None,
            timeline: Vec::new(),
            timeline_shown: TIMELINE_PAGE,
            outdated: Vec::new(),
            resolving: HashSet::new(),
            unresolved: 0,
            conversation_scroll: ScrollHandle::new(),
            rail_scroll: ScrollHandle::new(),
            checks: Vec::new(),
            check_counts: CheckCounts::default(),
            check_filter: CheckFilter::All,
            check_visible: Vec::new(),
            checks_scroll: UniformListScrollHandle::new(),
            rerunning: HashSet::new(),
            composer,
            _composer: composer_events,
            commenting: false,
            posted_comments: Vec::new(),
            files: None,
            _files: None,
            pending: 0,
            busy: None,
            error: None,
            checkout_blocked: None,
            owner,
        };
        this.load(cx);
        this
    }

    fn pull(&self) -> Option<&PullDetail> {
        self.page.ready()?.pull_request.as_ref()
    }

    fn client(&self, cx: &App) -> Option<Client> {
        self.github
            .read(cx)
            .client()
            .filter(|client| Some(client.session()) == self.session)
    }

    fn account_changed(&mut self, cx: &mut Context<Self>) {
        let session = auth_session(self.github.read(cx));
        if self.session != session {
            self.session = session;
            self.request += 1;
            self.page = Load::Idle;
            self.meta = None;
            self.markdown.clear();
            self.description = None;
            self.timeline.clear();
            self.timeline_shown = TIMELINE_PAGE;
            self.outdated.clear();
            self.resolving.clear();
            self.checks.clear();
            self.check_visible.clear();
            self.check_counts = CheckCounts::default();
            self.rerunning.clear();
            self.files = None;
            self._files = None;
            self.pending = 0;
            self.busy = None;
            self.commenting = false;
            self.posted_comments.clear();
            self.error = None;
            self.checkout_blocked = None;
            self.tab = Tab::Conversation;
            ui::set_input(&self.composer, "", cx);
            self.load(cx);
        }
        cx.notify();
    }

    /// Reloads the pull request, and the list beside it when `with_list`.
    pub fn reload(&mut self, with_list: bool, cx: &mut Context<Self>) {
        if let Some(client) = self.client(cx) {
            client.invalidate_pull(&self.remote.repo, self.number);
        }
        self.load(cx);
        if with_list {
            let _ = self.owner.update(cx, |list, cx| list.load(cx));
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.read_task = None;
        self.resume_read = false;
        let Some(client) = self.client(cx) else {
            return;
        };
        self.request += 1;
        let request = self.request;
        let repo = self.remote.repo.clone();
        let number = self.number;
        if self.page.ready().is_none() {
            if let Some(page) = client.cached_pull(&repo, number) {
                self.loaded(page, cx);
            } else {
                self.page = Load::Loading;
            }
        }
        cx.notify();
        let meta_client = client.clone();
        let meta_repo = repo.clone();
        self.meta_task = Some(spawn_work_cancellable(
            cx,
            move |cancel| pull_meta(&meta_client.with_cancel(cancel), &meta_repo, number),
            move |this, result, cx| {
                this.meta_task = None;
                if this.request != request {
                    return;
                }
                // Labels are a nicety: a failure leaves the rail without them.
                if let Ok(Some(meta)) = result {
                    this.meta = Some(Rc::new(meta));
                    cx.notify();
                }
            },
        ));
        self.read_task = Some(spawn_work_cancellable(
            cx,
            move |cancel| client.with_cancel(cancel).pull(&repo, number),
            move |this, result, cx| {
                this.read_task = None;
                if this.request != request || this.client(cx).is_none() {
                    return;
                }
                match result {
                    Ok(page) => this.loaded(page, cx),
                    Err(error) if this.page.ready().is_none() => {
                        this.page = Load::Failed(error.to_string().into())
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            },
        ));
    }

    pub(crate) fn suspend_read(&mut self) {
        self.resume_read |= self.read_task.take().is_some();
    }

    fn loaded(&mut self, mut page: PullPage, cx: &mut Context<Self>) {
        let Some(pull) = page.pull_request.as_mut() else {
            self.page = Load::Failed(format!("Pull request #{} was not found", self.number).into());
            return;
        };
        self.posted_comments.retain(|comment| {
            !pull
                .comments
                .iter()
                .any(|existing| existing.id == comment.id)
        });
        pull.comments
            .nodes
            .extend(self.posted_comments.iter().cloned().map(Some));
        if self.tab == Tab::Files {
            self.ensure_files(pull, cx);
        }
        if let Some(files) = &self.files {
            files.update(cx, |files, cx| files.set_pull(pull, cx));
        }
        self.page = Load::Ready(Rc::new(page));
        self.rebuild(cx);
    }

    /// A markdown view of `source`, reusing the one already made for `key`.
    fn markdown_view(
        &mut self,
        key: &str,
        source: &str,
        used: &mut HashSet<String>,
        cx: &mut App,
    ) -> Option<MarkdownView> {
        used.insert(key.to_string());
        if let Some((shown, view)) = self.markdown.get_mut(key) {
            if shown != source {
                view.set_source(shown_markdown(source), cx);
                *shown = source.to_string();
            }
            return Some(view.clone());
        }
        let view = ui::markdown(&self.context.window, source, cx)?;
        view.set_scroll_handle(Some(self.conversation_scroll.clone()), cx);
        self.markdown
            .insert(key.to_string(), (source.to_string(), view.clone()));
        Some(view)
    }

    /// Works out everything drawn from the page once, not on every frame.
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let Some(page) = self.page.ready().cloned() else {
            return;
        };
        let Some(pull) = page.pull_request.as_ref() else {
            return;
        };
        let mut used = HashSet::new();
        self.description = self.markdown_view("description", &pull.body, &mut used, cx);
        let mut timeline = Vec::new();
        for comment in pull.comments.iter() {
            timeline.push(Entry {
                key: comment.id.clone(),
                who: login(&comment.author).to_string(),
                when: comment.created_at.clone(),
                review: None,
                source: Some(comment.body.clone()),
                body: None,
            });
        }
        for review in pull.reviews.iter() {
            let Some(when) = review.submitted_at.clone() else {
                continue;
            };
            let has_body = !review.body.trim().is_empty();
            if !has_body && review.state == "COMMENTED" {
                // Only inline comments: they show in the diff.
                continue;
            }
            timeline.push(Entry {
                key: review.id.clone(),
                who: login(&review.author).to_string(),
                when,
                review: Some(review.state.clone()),
                source: has_body.then(|| review.body.clone()),
                body: None,
            });
        }
        timeline.sort_by(|a, b| a.when.cmp(&b.when));
        // Long conversations draw their latest entries; earlier ones wait
        // behind "Show earlier", without markdown or layout of their own.
        let hidden = timeline.len().saturating_sub(self.timeline_shown);
        for entry in &mut timeline[hidden..] {
            if let Some(source) = &entry.source {
                entry.body = self.markdown_view(&entry.key, source, &mut used, cx);
            }
        }
        self.timeline = timeline;
        let mut outdated = Vec::new();
        for thread in pull
            .review_threads
            .iter()
            .filter(|thread| thread.line.is_none() && !thread.is_resolved)
        {
            let comments = thread
                .comments
                .iter()
                .map(|comment| {
                    (
                        login(&comment.author).to_string(),
                        comment.created_at.clone(),
                        self.markdown_view(&comment.id, &comment.body, &mut used, cx),
                    )
                })
                .collect();
            outdated.push(OutdatedThread {
                id: thread.id.clone(),
                path: thread.path.clone(),
                hunk: thread
                    .diff_hunk()
                    .map(|hunk| hunk_tail(hunk, HUNK_TAIL_LINES).into()),
                comments,
            });
        }
        self.outdated = outdated;
        self.markdown.retain(|key, _| used.contains(key));
        self.unresolved = pull
            .review_threads
            .iter()
            .filter(|thread| !thread.is_resolved)
            .count();
        self.checks = check_rows(pull);
        self.check_counts = CheckCounts::of(&self.checks);
        self.filter_checks();
        cx.notify();
    }

    fn filter_checks(&mut self) {
        let filter = self.check_filter;
        self.check_visible = self
            .checks
            .iter()
            .enumerate()
            .filter(|(_, row)| filter.admits(row.outcome))
            .map(|(index, _)| index)
            .collect();
    }

    fn show_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.suspend_read();
        }
        self.tab = tab;
        let _ = self
            .owner
            .update(cx, |list, cx| list.set_list_hidden(tab == Tab::Files, cx));
        if tab == Tab::Files
            && let Some(page) = self.page.ready().cloned()
            && let Some(pull) = page.pull_request.as_ref()
        {
            self.ensure_files(pull, cx);
        }
        cx.notify();
    }

    fn ensure_files(&mut self, pull: &PullDetail, cx: &mut Context<Self>) -> Entity<FilesView> {
        if let Some(files) = &self.files {
            return files.clone();
        }
        let context = self.context.clone();
        let remote = self.remote.clone();
        let owner = cx.weak_entity();
        let files = cx.new(|cx| FilesView::new(context, remote, pull, owner, cx));
        self._files = Some(cx.observe(&files, |this, files, cx| {
            let pending = files.read(cx).pending_count();
            if this.pending != pending {
                this.pending = pending;
                cx.notify();
            }
        }));
        self.pending = files.read(cx).pending_count();
        self.files = Some(files.clone());
        files
    }

    pub(crate) fn restore(&mut self, cx: &mut Context<Self>) -> bool {
        self.load(cx);
        self.tab == Tab::Files
    }

    pub(crate) fn focus_handle(&self) -> &FocusHandle {
        &self.focus
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = shortcut_key(event, window) else {
            return;
        };
        match key {
            "1" => self.show_tab(Tab::Conversation, cx),
            "2" => self.show_tab(Tab::Files, cx),
            "3" => self.show_tab(Tab::Checks, cx),
            // The files view handles these first when its diff has focus.
            "]" | "[" => {
                let forward = key == "]";
                self.show_tab(Tab::Files, cx);
                if let Some(files) = self.files.clone() {
                    window.defer(cx, move |window, cx| {
                        crate::files::jump_to_thread(&files, forward, window, cx)
                    });
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn comment(&mut self, cx: &mut Context<Self>) {
        if self.commenting {
            return;
        }
        let body = ui::input_text(&self.composer, cx);
        let Some(client) = self.client(cx) else {
            return;
        };
        if body.is_empty() {
            return;
        }
        let repo = self.remote.repo.clone();
        let number = self.number;
        let session = client.session();
        self.commenting = true;
        self.error = None;
        cx.notify();
        spawn_work(
            cx,
            move || client.comment(&repo, number, &body),
            move |this, result, cx| {
                if auth_session(this.github.read(cx)) != Some(session) {
                    return;
                }
                this.commenting = false;
                match result {
                    Ok(comment) => {
                        ui::set_input(&this.composer, "", cx);
                        this.apply_comment(comment, cx);
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            },
        );
    }

    /// Adds a posted comment to the conversation without reading the pull
    /// request again.
    fn apply_comment(&mut self, comment: Comment, cx: &mut Context<Self>) {
        if !self
            .posted_comments
            .iter()
            .any(|existing| existing.id == comment.id)
        {
            self.posted_comments.push(comment.clone());
        }
        if let Load::Ready(page) = &mut self.page
            && let Some(pull) = Rc::make_mut(page).pull_request.as_mut()
            && !pull
                .comments
                .iter()
                .any(|existing| existing.id == comment.id)
        {
            pull.comments.nodes.push(Some(comment));
            // Keep what was shown in view, with the new comment under it.
            self.timeline_shown += 1;
        }
        self.rebuild(cx);
        self.conversation_scroll.scroll_to_bottom();
    }

    /// Takes in a thread the files view changed (a reply, a resolution).
    pub(crate) fn thread_changed(&mut self, thread: ReviewThread, cx: &mut Context<Self>) {
        if let Load::Ready(page) = &mut self.page
            && let Some(pull) = Rc::make_mut(page).pull_request.as_mut()
            && let Some(existing) = pull
                .review_threads
                .nodes
                .iter_mut()
                .flatten()
                .find(|existing| existing.id == thread.id)
        {
            *existing = thread;
        }
        self.rebuild(cx);
    }

    /// Resolves an outdated thread from the conversation.
    fn resolve_outdated(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(client) = self.client(cx) else {
            return;
        };
        if !self.resolving.insert(id.clone()) {
            return;
        }
        let repo = self.remote.repo.clone();
        let number = self.number;
        let session = client.session();
        let thread_id = id.clone();
        cx.notify();
        spawn_work(
            cx,
            move || client.set_thread_resolved(&repo, number, &thread_id, true),
            move |this, result, cx| {
                this.resolving.remove(&id);
                if auth_session(this.github.read(cx)) != Some(session) {
                    return;
                }
                match result {
                    Ok(resolution) => {
                        let thread = this.pull().and_then(|pull| {
                            pull.review_threads
                                .iter()
                                .find(|thread| thread.id == resolution.id)
                                .cloned()
                        });
                        if let Some(mut thread) = thread {
                            thread.is_resolved = resolution.is_resolved;
                            if let Some(files) = &this.files {
                                let changed = thread.clone();
                                files.update(cx, |files, cx| files.thread_changed(changed, cx));
                            }
                            this.thread_changed(thread, cx);
                        }
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            },
        );
    }

    /// Checks the pull request out: its own branch, tracking it, when it
    /// lives in this repository; `pr/<number>` from GitHub's pull ref for a
    /// fork. Switches with Git, then has the host reload the repository.
    fn checkout(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(pull) = self.pull() else {
            return;
        };
        let Some(client) = self.client(cx) else {
            return;
        };
        let cross_repository = pull.is_cross_repository;
        let head_branch = pull.head_ref_name.clone();
        let revision = PullRevision::from(pull);
        let repo_id = self.context.repository.repo_id();
        let workdir = self.context.repository.workdir().to_path_buf();
        let remote = self.remote.clone();
        let number = self.number;
        let session = client.session();
        self.busy = Some((Busy::Checkout, "Fetching the pull request…".into()));
        self.error = None;
        self.checkout_blocked = None;
        cx.notify();
        spawn_git_work(
            cx,
            move || {
                let branch = if cross_repository {
                    let commits = crate::github::fetch_pull(
                        &workdir,
                        &remote,
                        number,
                        &revision,
                        client.token(),
                    )?;
                    let branch = format!("pr/{number}");
                    crate::git::switch_to(&workdir, &branch, &commits.head, None)?;
                    branch
                } else {
                    let branch = head_branch;
                    crate::git::fetch_branch(&workdir, &remote.remote, &branch)?;
                    let start = format!("refs/remotes/{}/{branch}", remote.remote);
                    crate::git::switch_to(
                        &workdir,
                        &branch,
                        &start,
                        Some((&remote.remote, &branch)),
                    )?;
                    branch
                };
                Ok::<_, String>(branch)
            },
            move |this, result, cx| {
                if auth_session(this.github.read(cx)) != Some(session) {
                    return;
                }
                this.busy = None;
                match result {
                    Ok(branch) => {
                        let _ = this
                            .context
                            .window
                            .dispatch(Msg::ReloadRepo { repo_id }, cx);
                        let _ = this.context.window.toast(
                            NotificationKind::Success,
                            format!("Checked out {branch}"),
                            Vec::new(),
                            cx,
                        );
                    }
                    Err(error) => {
                        this.checkout_blocked = checkout_blocker(&error);
                        this.error = Some(match this.checkout_blocked {
                            Some(true) => "Checking out would overwrite untracked files. Review in a separate worktree or stash changes including untracked files.".into(),
                            Some(false) => "Checking out would overwrite local changes. Review in a separate worktree or stash your changes.".into(),
                            None => error.into(),
                        });
                    }
                }
                cx.notify();
            },
        );
    }

    /// Fetches the pull request and opens it in a linked worktree beside
    /// the repository, leaving the current working tree as it is.
    fn review_in_worktree(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(client) = self.client(cx) else {
            return;
        };
        if self.pull().is_none() {
            return;
        }
        let workdir = self.context.repository.workdir().to_path_buf();
        let remote = self.remote.clone();
        let number = self.number;
        let session = client.session();
        self.busy = Some((Busy::Worktree, "Fetching the pull request…".into()));
        self.error = None;
        self.checkout_blocked = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let repo = remote.repo.clone();
            let reader = client.clone();
            let revision = IoPool::Api
                .run(cx.background_executor(), move || {
                    reader.pull_revision(&repo, number)
                })
                .await;
            let result = match revision {
                Ok(revision) => {
                    IoPool::Git
                        .run(cx.background_executor(), move || {
                            let commits = crate::github::fetch_pull(
                                &workdir,
                                &remote,
                                number,
                                &revision,
                                client.token(),
                            )?;
                            let path = worktree_path(&workdir, number);
                            let (path, reuse) =
                                crate::git::review_worktree(&workdir, path, &commits.head)?;
                            Ok((path, reuse, commits.head))
                        })
                        .await
                }
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                if auth_session(this.github.read(cx)) != Some(session) {
                    return;
                }
                this.busy = None;
                match result {
                    Ok((path, reuse, head)) => this.add_worktree(path, reuse, head, cx),
                    Err(error) => this.error = Some(error.into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_worktree(&mut self, path: PathBuf, reuse: bool, head: String, cx: &mut Context<Self>) {
        let window = self.context.window.clone();
        if reuse {
            if let Err(error) = window.dispatch(Msg::OpenRepo(path), cx) {
                self.error = Some(error.to_string().into());
            }
            return;
        }
        let repo_id = self.context.repository.repo_id();
        let branch = format!("pr/{}", self.number);
        let branch_exists = window.state(cx).ok().is_some_and(|state| {
            state
                .repos
                .iter()
                .find(|repo| repo.id == repo_id)
                .and_then(|repo| repo.branches.ready())
                .is_some_and(|branches| branches.iter().any(|existing| existing.name == branch))
        });
        let checkout = if path == worktree_path(self.context.repository.workdir(), self.number)
            && !branch_exists
        {
            WorktreeCheckout::NewBranch {
                name: branch,
                start: Some(head),
            }
        } else {
            WorktreeCheckout::Existing { reference: head }
        };
        let shown = path.display().to_string();
        match window.dispatch(
            Msg::AddWorktree {
                repo_id,
                path,
                checkout,
                open_after: true,
            },
            cx,
        ) {
            Ok(()) => {
                let _ = window.toast(
                    NotificationKind::Success,
                    format!("Opening #{} in a worktree at {shown}", self.number),
                    Vec::new(),
                    cx,
                );
            }
            Err(error) => self.error = Some(error.to_string().into()),
        }
    }

    fn stash_changes(&mut self, cx: &mut Context<Self>) {
        let Some(include_untracked) = self.checkout_blocked else {
            return;
        };
        let repo_id = self.context.repository.repo_id();
        let message = format!("Before checking out #{}", self.number);
        match self.context.window.dispatch(
            Msg::Stash {
                repo_id,
                message,
                include_untracked,
            },
            cx,
        ) {
            Ok(()) => {
                self.checkout_blocked = None;
                self.error = None;
                let _ = self.context.window.toast(
                    NotificationKind::Success,
                    "Stashing changes…",
                    Vec::new(),
                    cx,
                );
            }
            Err(error) => self.error = Some(error.to_string().into()),
        }
        cx.notify();
    }

    fn open_action_run(&self, run_id: u64, job_id: Option<u64>, cx: &mut Context<Self>) {
        crate::router::show_action_run(
            &self.context.window,
            &self.context.repository,
            OpenActions::Run {
                remote: Some(self.remote.remote.clone()),
                run_id,
                job_id,
            },
            cx,
        );
    }

    fn rerun_failed(&mut self, run_id: u64, cx: &mut Context<Self>) {
        let Some(client) = self.client(cx) else {
            return;
        };
        if !self.rerunning.insert(run_id) {
            return;
        }
        let repo = self.remote.repo.clone();
        let session = client.session();
        cx.notify();
        spawn_work(
            cx,
            move || client.rerun_failed_jobs(&repo, run_id),
            move |this, result, cx| {
                this.rerunning.remove(&run_id);
                if auth_session(this.github.read(cx)) != Some(session) {
                    return;
                }
                match result {
                    Ok(()) => {
                        let _ = this.context.window.toast(
                            NotificationKind::Success,
                            "Re-running the failed jobs",
                            Vec::new(),
                            cx,
                        );
                        this.reload(false, cx);
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            },
        );
    }

    pub(crate) fn open_review(&mut self, cx: &mut Context<Self>) {
        if self.client(cx).is_none() {
            return;
        }
        let Some(page) = self.page.ready().cloned() else {
            return;
        };
        let Some(pull) = page.pull_request.as_ref() else {
            return;
        };
        let files = self.ensure_files(pull, cx);
        crate::dialogs::open_review(
            &self.context.window,
            self.remote.repo.clone(),
            self.number,
            PullRevision::from(pull),
            files,
            cx.weak_entity(),
            cx,
        );
    }

    pub fn review_is_current(&self, revision: &PullRevision, cx: &App) -> bool {
        self.client(cx).is_some()
            && self
                .pull()
                .is_some_and(|pull| &PullRevision::from(pull) == revision)
    }

    fn open_merge(&mut self, cx: &mut Context<Self>) {
        if self.client(cx).is_none() {
            return;
        }
        let (Some(page), Some(pull)) = (self.page.ready(), self.pull()) else {
            return;
        };
        crate::dialogs::open_merge(
            &self.context.window,
            self.remote.repo.clone(),
            page.merge_methods(),
            pull,
            cx.weak_entity(),
            cx,
        );
    }

    /// Called once a review is submitted.
    pub fn reviewed(&mut self, cx: &mut Context<Self>) {
        let _ = self.context.window.toast(
            NotificationKind::Success,
            format!("Review submitted on #{}", self.number),
            Vec::new(),
            cx,
        );
        self.reload(true, cx);
    }

    fn header(
        &self,
        page: &PullPage,
        pull: &PullDetail,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (_, state_color, state_label) = ui::pull_state(theme, &pull.state, pull.is_draft);
        let secondary = theme.colors.foreground.secondary;
        let head = match (&pull.head_repository_owner, pull.is_cross_repository) {
            (Some(owner), true) => format!("{}:{}", owner.login, pull.head_ref_name),
            _ => pull.head_ref_name.clone(),
        };
        let url = pull.url.clone();
        let can_merge = pull.is_open() && !pull.is_draft && page.can_write();
        let conflicting = pull.is_open() && pull.mergeable == "CONFLICTING";
        let busy = self.busy.as_ref().map(|(busy, _)| *busy);
        let pending = self.pending;
        let review_label: SharedString = if pending > 0 {
            format!("Review ({pending})…").into()
        } else {
            "Review…".into()
        };
        let actions = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .when(pull.is_open(), |row| {
                row.child(
                    Button::new("gh-pull-review", review_label)
                        .style(if pending > 0 || !can_merge {
                            ButtonStyle::Filled
                        } else {
                            ButtonStyle::Outlined
                        })
                        .on_click(theme, cx, |this, _, _, cx| this.open_review(cx)),
                )
            })
            .when(can_merge, |row| {
                row.child(
                    Button::new("gh-pull-merge", "Merge…")
                        .style(ButtonStyle::Filled)
                        .disabled(conflicting)
                        .on_click(theme, cx, |this, _, _, cx| this.open_merge(cx))
                        .when(conflicting, |button| {
                            button.gitcomet_tooltip(
                                theme,
                                "Resolve merge conflicts before merging".into(),
                            )
                        }),
                )
            })
            .child(
                Button::new("gh-pull-refresh", "")
                    .start_slot(ui::icon(
                        "icons/refresh.svg",
                        secondary,
                        scale.scale_f32(14.0),
                    ))
                    .on_click(theme, cx, |this, _, _, cx| this.reload(true, cx))
                    .gitcomet_tooltip(theme, "Refresh".into()),
            );
        let title_row = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_2()
                    .text_size(theme.ui_text(TypeScale::TITLE))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(pull.title.clone()),
                    )
                    .child(
                        div()
                            .font_weight(FontWeight::NORMAL)
                            .text_color(secondary)
                            .child(format!("#{}", pull.number)),
                    ),
            )
            .child(actions);
        let link = |id: &'static str, label: &'static str, icon: &'static str| {
            Button::new(id, label)
                .style(ButtonStyle::Subtle)
                .borderless()
                .start_slot(ui::icon(icon, secondary, scale.scale_f32(13.0)))
        };
        let refs_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .text_size(theme.ui_text(TypeScale::CAPTION))
            .text_color(secondary)
            .child(ui::pill(theme, state_label, state_color))
            .child(merge_summary(pull))
            .child(mono_chip(theme, head))
            .child("→")
            .child(mono_chip(theme, pull.base_ref_name.clone()))
            .child(diff_stat(
                theme,
                scale,
                pull.additions as usize,
                pull.deletions as usize,
            ))
            .child(div().flex_1())
            .child(
                link("gh-pull-open-web", "Open on GitHub", "icons/open_external.svg").on_click(
                    theme,
                    cx,
                    move |this, _, _, cx| {
                        crate::util::open_https_url(&this.context.window, &url, cx);
                    },
                ),
            )
            .child(
                link("gh-pull-checkout", "Check out", "icons/git_branch.svg")
                    .disabled(busy.is_some() || pull.merged)
                    .busy(busy == Some(Busy::Checkout))
                    .on_click(theme, cx, |this, _, _, cx| this.checkout(cx)),
            )
            .child(
                link(
                    "gh-pull-worktree",
                    "Review in worktree",
                    "icons/git_worktree.svg",
                )
                .disabled(busy.is_some() || pull.merged)
                .busy(busy == Some(Busy::Worktree))
                .on_click(theme, cx, |this, _, _, cx| this.review_in_worktree(cx))
                .gitcomet_tooltip(
                    theme,
                    "Check the pull request out in a separate worktree; your working tree stays as it is"
                        .into(),
                ),
            );
        let blocked = self.checkout_blocked.map(|include_untracked| {
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(
                    Button::new("gh-pull-blocked-worktree", "Review in worktree")
                        .style(ButtonStyle::Filled)
                        .on_click(theme, cx, |this, _, _, cx| this.review_in_worktree(cx)),
                )
                .child(
                    Button::new(
                        "gh-pull-blocked-stash",
                        if include_untracked {
                            "Stash changes including untracked files"
                        } else {
                            "Stash changes"
                        },
                    )
                    .on_click(theme, cx, |this, _, _, cx| this.stash_changes(cx)),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .child(title_row)
            .child(refs_row)
            .children(
                self.busy
                    .as_ref()
                    .map(|(_, message)| ui::muted(theme, message.clone())),
            )
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .children(blocked)
            .into_any_element()
    }

    fn tabs(
        &self,
        pull: &PullDetail,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let counts = self.check_counts;
        let files = if self.unresolved > 0 {
            format!(
                "Files ({}) · {} unresolved",
                pull.changed_files, self.unresolved
            )
        } else {
            format!("Files ({})", pull.changed_files)
        };
        let checks = if counts.failed > 0 {
            format!("Checks ({} failed / {})", counts.failed, counts.total())
        } else {
            format!("Checks ({})", counts.total())
        };
        let control = SegmentedControl::new("gh-pull-tabs")
            .segment(
                Segment::new(
                    "gh-pull-tab-conversation",
                    format!("Conversation ({})", self.timeline.len()),
                )
                .selected(self.tab == Tab::Conversation)
                .tooltip("Conversation", vec!["1".into()]),
            )
            .segment(
                Segment::new("gh-pull-tab-files", files)
                    .selected(self.tab == Tab::Files)
                    .tooltip("Files changed", vec!["2".into(), "[".into(), "]".into()]),
            )
            .segment({
                let segment = Segment::new("gh-pull-tab-checks", checks)
                    .selected(self.tab == Tab::Checks)
                    .tooltip("Checks", vec!["3".into()]);
                if counts.failed > 0 {
                    segment.icon("icons/circle_alert.svg")
                } else {
                    segment
                }
            })
            .render(theme, scale, cx, |this, index, _, cx| {
                this.show_tab(TABS[index], cx)
            });
        div()
            .flex()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .child(control)
            .into_any_element()
    }

    /// A comment or review in a card, with a header band; a review without a
    /// body as a single line.
    fn entry(
        &self,
        entry: &Entry,
        author: &str,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let secondary = theme.colors.foreground.secondary;
        let review = entry
            .review
            .as_deref()
            .map(|state| review_phrase(theme, state));
        let who = div()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.colors.foreground.primary)
            .child(entry.who.clone());
        let Some(body) = &entry.body else {
            return div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(secondary)
                .child(author_avatar_sized(theme, scale.px(16.0), &entry.who))
                .child(who)
                .children(review.map(|(what, color)| div().text_color(color).child(what)))
                .child(format!("· {}", ago(&entry.when)))
                .into_any_element();
        };
        let key = entry.key.clone();
        div()
            .on_mouse_down(
                gitcomet_ui_kit::gpui::MouseButton::Right,
                cx.listener(
                    move |this, event: &gitcomet_ui_kit::gpui::MouseDownEvent, _, cx| {
                        let Some(entry) = this.timeline.iter().find(|entry| entry.key == key)
                        else {
                            return;
                        };
                        let Some(body) = &entry.source else { return };
                        let branch = this
                            .page
                            .ready()
                            .and_then(|page| page.pull_request.as_ref())
                            .map(|pull| pull.head_ref_name.as_str());
                        cx.stop_propagation();
                        crate::hobotnica::comment_menu(
                            &this.context,
                            event.position,
                            this.number,
                            branch,
                            (&entry.who, body),
                            None,
                            cx,
                        );
                    },
                ),
            )
            .flex()
            .flex_col()
            .rounded(gitcomet_ui_kit::gpui::px(theme.radii.panel))
            .border_1()
            .border_color(theme.colors.stroke.subtle)
            .bg(theme.colors.surface.raised)
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(theme.colors.stroke.subtle)
                    .bg(theme.hover_overlay())
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .text_color(secondary)
                    .child(author_avatar(theme, scale, &entry.who))
                    .child(who)
                    .when(entry.who == author, |row| {
                        row.child(ui::pill(theme, "Author", secondary))
                    })
                    .children(review.map(|(what, color)| div().text_color(color).child(what)))
                    .child(div().flex_1())
                    .child(ago(&entry.when)),
            )
            .child(div().p_3().child(body.view()))
            .into_any_element()
    }

    fn outdated_comment_menu(
        &self,
        id: &str,
        index: usize,
        event: &gitcomet_ui_kit::gpui::MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(pull) = self
            .page
            .ready()
            .and_then(|page| page.pull_request.as_ref())
        else {
            return;
        };
        let Some(thread) = pull.review_threads.iter().find(|thread| thread.id == id) else {
            return;
        };
        let Some(comment) = thread.comments.iter().nth(index) else {
            return;
        };
        cx.stop_propagation();
        crate::hobotnica::comment_menu(
            &self.context,
            event.position,
            self.number,
            Some(&pull.head_ref_name),
            (login(&comment.author), &comment.body),
            Some(thread),
            cx,
        );
    }

    fn outdated_card(
        &self,
        thread: &OutdatedThread,
        theme: AppTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = thread.id.clone();
        let target = id.clone();
        let resolving = self.resolving.contains(&thread.id);
        let secondary = theme.colors.foreground.secondary;
        let header_id = id.clone();
        let header = div()
            .on_mouse_down(
                gitcomet_ui_kit::gpui::MouseButton::Right,
                cx.listener(move |this, event, _, cx| {
                    this.outdated_comment_menu(&header_id, 0, event, cx)
                }),
            )
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .bg(theme.hover_overlay())
            .text_size(theme.ui_text(TypeScale::CAPTION))
            .text_color(secondary)
            .child(mono_chip(theme, thread.path.clone()))
            .child(ui::pill(
                theme,
                "Outdated",
                theme.colors.status.warning.foreground,
            ))
            .child(div().flex_1())
            .child(
                Button::new(
                    SharedString::from(format!("gh-outdated-files-{id}")),
                    "Show in Files",
                )
                .on_click(theme, cx, move |this, _, _, cx| {
                    this.show_tab(Tab::Files, cx);
                    if let Some(files) = &this.files {
                        files.update(cx, |files, cx| files.show_outdated(Some(&target), cx));
                    }
                }),
            )
            .child({
                let id = id.clone();
                Button::new(
                    SharedString::from(format!("gh-outdated-resolve-{id}")),
                    "Resolve",
                )
                .disabled(resolving)
                .busy(resolving)
                .on_click(theme, cx, move |this, _, _, cx| {
                    this.resolve_outdated(id.clone(), cx)
                })
            });
        let hunk = thread.hunk.clone().map(|hunk| {
            div()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(theme.colors.stroke.subtle)
                .font_family(UI_MONOSPACE_FONT_FAMILY)
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(secondary)
                .children(
                    hunk.lines()
                        .map(|line| div().whitespace_nowrap().child(line.to_string()))
                        .collect::<Vec<_>>(),
                )
        });
        let comments = thread
            .comments
            .iter()
            .enumerate()
            .map(|(index, (who, when, body))| {
                let id = thread.id.clone();
                div()
                    .on_mouse_down(
                        gitcomet_ui_kit::gpui::MouseButton::Right,
                        cx.listener(move |this, event, _, cx| {
                            this.outdated_comment_menu(&id, index, event, cx)
                        }),
                    )
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_3()
                    .py_2()
                    .when(index > 0, |comment| {
                        comment
                            .border_t_1()
                            .border_color(theme.colors.stroke.subtle)
                    })
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .text_size(theme.ui_text(TypeScale::CAPTION))
                            .text_color(secondary)
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.colors.foreground.primary)
                                    .child(who.clone()),
                            )
                            .child(format!("· {}", ago(when))),
                    )
                    .children(body.as_ref().map(MarkdownView::view))
            })
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_col()
            .rounded(gitcomet_ui_kit::gpui::px(theme.radii.panel))
            .border_1()
            .border_color(theme.colors.status.warning.border)
            .bg(theme.colors.surface.raised)
            .overflow_hidden()
            .child(header)
            .children(hunk)
            .children(comments)
            .into_any_element()
    }

    fn composer(&self, theme: AppTheme, cx: &mut Context<Self>) -> AnyElement {
        let empty = self.composer.read(cx).text().trim().is_empty();
        ui::card(theme)
            .child(self.composer.clone())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .child(ui::muted(theme, "Ctrl+Enter to comment")),
                    )
                    .child(
                        Button::new("gh-pull-comment", "Comment")
                            .style(ButtonStyle::Filled)
                            .disabled(empty || self.commenting)
                            .busy(self.commenting)
                            .on_click(theme, cx, |this, _, _, cx| this.comment(cx)),
                    ),
            )
            .into_any_element()
    }

    /// The metadata beside the conversation: reviewers, assignees, labels,
    /// refs, mergeability and checks.
    fn meta_sections(
        &self,
        pull: &PullDetail,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let secondary = theme.colors.foreground.secondary;
        let status = theme.colors.status;
        let section = |title: &'static str| {
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .min_w(scale.px(160.0))
                .child(
                    div()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(secondary)
                        .child(title),
                )
        };
        let person = |name: &str, state: Option<(&'static str, Rgba)>| {
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .text_size(theme.ui_text(TypeScale::BODY_SM))
                .child(author_avatar_sized(theme, scale.px(18.0), name))
                .child(div().flex_1().min_w_0().truncate().child(name.to_string()))
                .children(state.map(|(label, color)| {
                    div()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(color)
                        .child(label)
                }))
        };
        let mut sections = Vec::new();
        let reviewers = reviewer_states(pull);
        sections.push(
            section("Reviewers")
                .when(reviewers.is_empty(), |section| {
                    section.child(ui::muted(theme, "No reviews yet"))
                })
                .children(reviewers.iter().map(|(name, state)| {
                    let look = match *state {
                        "APPROVED" => ("Approved", status.success.foreground),
                        "CHANGES_REQUESTED" => ("Changes requested", status.danger.foreground),
                        "REQUESTED" => ("Requested", status.warning.foreground),
                        "DISMISSED" => ("Dismissed", secondary),
                        _ => ("Commented", secondary),
                    };
                    person(name, Some(look))
                }))
                .into_any_element(),
        );
        if let Some(meta) = &self.meta {
            let assignees: Vec<&Actor> = meta.assignees.iter().collect();
            sections.push(
                section("Assignees")
                    .when(assignees.is_empty(), |section| {
                        section.child(ui::muted(theme, "No one assigned"))
                    })
                    .children(assignees.iter().map(|actor| person(&actor.login, None)))
                    .into_any_element(),
            );
            let labels: Vec<&Label> = meta.labels.iter().collect();
            sections.push(
                section("Labels")
                    .when(labels.is_empty(), |section| {
                        section.child(ui::muted(theme, "None yet"))
                    })
                    .child(
                        div().flex().flex_wrap().gap_1().children(
                            labels
                                .iter()
                                .map(|label| ui::label_pill(theme, &label.name, &label.color)),
                        ),
                    )
                    .into_any_element(),
            );
        }
        let head = match (&pull.head_repository_owner, pull.is_cross_repository) {
            (Some(owner), true) => format!("{}:{}", owner.login, pull.head_ref_name),
            _ => pull.head_ref_name.clone(),
        };
        sections.push(
            section("Branches")
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_1()
                        .text_color(secondary)
                        .child(mono_chip(theme, head))
                        .child("→")
                        .child(mono_chip(theme, pull.base_ref_name.clone())),
                )
                .into_any_element(),
        );
        let counts = self.check_counts;
        let (title, detail, color) = if pull.merged {
            (
                "Merged",
                format!("Into {}", pull.base_ref_name),
                ui::merged_color_for(theme),
            )
        } else if !pull.is_open() {
            ("Closed", "Closed without merging".to_string(), secondary)
        } else if pull.is_draft {
            (
                "Draft",
                "Mark it ready for review to merge".to_string(),
                secondary,
            )
        } else if pull.mergeable == "CONFLICTING" {
            (
                "Merge conflicts",
                format!("Resolve conflicts with {} first", pull.base_ref_name),
                status.danger.foreground,
            )
        } else if pull.review_decision.as_deref() == Some("CHANGES_REQUESTED") {
            (
                "Changes requested",
                "A reviewer asked for changes".to_string(),
                status.danger.foreground,
            )
        } else if counts.failed > 0 {
            ("Checks failing", counts.summary(), status.danger.foreground)
        } else if pull.review_decision.as_deref() == Some("REVIEW_REQUIRED") {
            (
                "Review required",
                "Waiting on an approving review".to_string(),
                status.warning.foreground,
            )
        } else if counts.pending > 0 {
            (
                "Checks running",
                counts.summary(),
                status.warning.foreground,
            )
        } else if pull.mergeable == "MERGEABLE" {
            (
                "Ready to merge",
                "No conflicts with the base branch".to_string(),
                status.success.foreground,
            )
        } else {
            (
                "Checking mergeability…",
                "GitHub is still comparing the branches".to_string(),
                secondary,
            )
        };
        sections.push(
            section("Merge")
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .pl_2()
                        .border_l_2()
                        .border_color(color)
                        .child(
                            div()
                                .text_size(theme.ui_text(TypeScale::BODY_SM))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(title),
                        )
                        .child(ui::muted(theme, detail)),
                )
                .into_any_element(),
        );
        if let Some(outcome) = counts.outcome() {
            let (_, color, _) = ui::check_look(theme, outcome);
            sections.push(
                section("Checks")
                    .child(
                        div()
                            .id("gh-pull-rail-checks")
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .cursor_pointer()
                            .text_size(theme.ui_text(TypeScale::BODY_SM))
                            .text_color(color)
                            .child(ui::checks_icon(theme, outcome, scale.scale_f32(13.0)))
                            .child(counts.summary())
                            .on_click(cx.listener(|this, _, _, cx| this.show_tab(Tab::Checks, cx))),
                    )
                    .into_any_element(),
            );
        }
        sections
    }

    fn conversation(
        &self,
        pull: &PullDetail,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let author = login(&pull.author).to_string();
        let description = div()
            .flex()
            .flex_col()
            .rounded(gitcomet_ui_kit::gpui::px(theme.radii.panel))
            .border_1()
            .border_color(theme.colors.stroke.subtle)
            .bg(theme.colors.surface.raised)
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(theme.colors.stroke.subtle)
                    .bg(theme.hover_overlay())
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .text_color(theme.colors.foreground.secondary)
                    .child(author_avatar(theme, scale, &author))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.colors.foreground.primary)
                            .child(author.clone()),
                    )
                    .child("opened this")
                    .child(div().flex_1())
                    .child(ago(&pull.created_at)),
            )
            .children(
                self.description
                    .as_ref()
                    .map(|body| div().p_3().child(body.view())),
            );
        let hidden = self.timeline.len().saturating_sub(self.timeline_shown);
        let earlier = (hidden > 0).then(|| {
            Button::new(
                "gh-pull-earlier",
                format!(
                    "Show {} earlier · {hidden} hidden",
                    hidden.min(TIMELINE_PAGE)
                ),
            )
            .style(ButtonStyle::Outlined)
            .on_click(theme, cx, |this, _, _, cx| {
                this.timeline_shown += TIMELINE_PAGE;
                this.rebuild(cx);
            })
            .into_any_element()
        });
        let entries: Vec<AnyElement> = earlier
            .into_iter()
            .chain(
                self.timeline[hidden..]
                    .iter()
                    .map(|entry| self.entry(entry, &author, theme, scale, cx)),
            )
            .collect();
        let outdated: Vec<AnyElement> = self
            .outdated
            .iter()
            .map(|thread| self.outdated_card(thread, theme, cx))
            .collect();
        let outdated_heading = (!outdated.is_empty()).then(|| {
            ui::muted(
                theme,
                format!(
                    "{} unresolved outdated thread{}",
                    outdated.len(),
                    if outdated.len() == 1 { "" } else { "s" }
                ),
            )
        });
        let composer = self.composer(theme, cx);
        let prose: Vec<AnyElement> = std::iter::once(description.into_any_element())
            .chain(entries)
            .chain(outdated_heading.map(IntoElement::into_any_element))
            .chain(outdated)
            .chain(std::iter::once(composer))
            .collect();
        let rail = self.meta_sections(pull, theme, scale, cx);
        let compact = self.meta_sections(pull, theme, scale, cx);
        let rail_scroll = self.rail_scroll.clone();
        let scroll = self.conversation_scroll.clone();
        let wide = scale.px(WIDE_LAYOUT_WIDTH);
        container_query(move |size, _, _| {
            let wide = size.width >= wide;
            let column = div()
                .flex()
                .flex_col()
                .gap_3()
                .w_full()
                .max_w(scale.px(PROSE_MAX_WIDTH))
                .mx_auto()
                .when(!wide, |column| {
                    column.child(
                        ui::card(theme)
                            .flex_row()
                            .flex_wrap()
                            .gap_x_6()
                            .gap_y_3()
                            .children(compact),
                    )
                })
                .children(prose);
            let pane = div()
                .relative()
                .flex_1()
                .min_w_0()
                .h_full()
                .child(restrict_scroll_to_vertical_axis(
                    div()
                        .id("gh-pull-conversation")
                        .size_full()
                        .overflow_y_scroll()
                        .track_scroll(&scroll)
                        .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                        .child(div().p_3().pb_6().child(column)),
                ))
                .child(Scrollbar::new("gh-pull-conversation-scrollbar", scroll).render(theme));
            div().size_full().flex().child(pane).when(wide, |row| {
                row.child(
                    div()
                        .relative()
                        .flex_none()
                        .w(scale.px(RAIL_WIDTH))
                        .h_full()
                        .border_l_1()
                        .border_color(theme.colors.stroke.default)
                        .bg(theme.colors.surface.panel)
                        .child(restrict_scroll_to_vertical_axis(
                            div()
                                .id("gh-pull-rail")
                                .size_full()
                                .overflow_y_scroll()
                                .track_scroll(&rail_scroll)
                                .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                                .child(div().flex().flex_col().gap_4().p_3().children(rail)),
                        ))
                        .child(Scrollbar::new("gh-pull-rail-scrollbar", rail_scroll).render(theme)),
                )
            })
        })
        .into_any_element()
    }

    fn check_row_elements(
        &mut self,
        range: Range<usize>,
        theme: AppTheme,
        scale: UiScale,
        can_write: bool,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut rows = Vec::with_capacity(range.len());
        for position in range {
            let Some(row) = self
                .check_visible
                .get(position)
                .and_then(|index| self.checks.get(*index))
            else {
                continue;
            };
            let (_, color, _) = ui::check_look(theme, row.outcome);
            let icon_size = scale.px(14.0);
            let icon = if row.outcome == CheckOutcome::Pending {
                svg_spinner(
                    SharedString::from(format!("gh-check-spinner-{position}")),
                    color,
                    icon_size,
                )
                .into_any_element()
            } else {
                ui::checks_icon(theme, row.outcome, scale.scale_f32(14.0)).into_any_element()
            };
            let failed = row.outcome == CheckOutcome::Failed;
            let detail_color = if failed {
                theme.colors.status.danger.foreground
            } else {
                theme.colors.foreground.secondary
            };
            let url = row.url.clone();
            let browser_url = url.clone();
            let run_id = row.run_id;
            let job_id = run_id.and_then(|run_id| {
                extract_job_id_from_url(url.as_deref()?, &self.remote.repo.host, run_id)
            });
            let failed_run = run_id.filter(|_| row.rerunnable);
            let rerunning = failed_run.is_some_and(|run| self.rerunning.contains(&run));
            let line = div()
                .id(SharedString::from(format!("gh-check-{position}")))
                .h(scale.px(CHECK_ROW_HEIGHT))
                .w_full()
                .max_w(scale.px(CHECKS_MAX_WIDTH))
                .mx_auto()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .border_b_1()
                .border_color(theme.colors.stroke.subtle)
                .when(run_id.is_some() || url.is_some(), |line| {
                    line.cursor_pointer()
                })
                .interactive_row(
                    InteractiveRowStyle::new(theme, theme.colors.surface.canvas).flat(),
                    InteractiveRowState::default(),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(run_id) = run_id {
                        this.open_action_run(run_id, job_id, cx);
                    } else if let Some(url) = &url {
                        crate::util::open_https_url(&this.context.window, url, cx);
                    }
                }))
                .child(icon)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(theme.ui_text(TypeScale::BODY_SM))
                        .child(row.name.clone()),
                )
                .child(
                    div()
                        .flex_none()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(detail_color)
                        .child(row.detail.clone()),
                )
                .children(failed_run.map(|run_id| {
                    Button::new(
                        SharedString::from(format!("gh-check-log-{position}")),
                        "Open failed log",
                    )
                    .style(ButtonStyle::Subtle)
                    .start_slot(ui::icon(
                        "icons/terminal.svg",
                        theme.colors.foreground.secondary,
                        scale.scale_f32(13.0),
                    ))
                    .on_click(theme, cx, move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.open_action_run(run_id, job_id, cx);
                    })
                }))
                .children(failed_run.filter(|_| can_write).map(|run_id| {
                    Button::new(
                        SharedString::from(format!("gh-check-rerun-{position}")),
                        "Re-run failed",
                    )
                    .style(ButtonStyle::Subtle)
                    .disabled(rerunning)
                    .busy(rerunning)
                    .on_click(theme, cx, move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.rerun_failed(run_id, cx);
                    })
                }))
                .children(browser_url.map(|url| {
                    Button::new(format!("gh-check-web-{position}"), "")
                        .start_slot(ui::icon(
                            "icons/link.svg",
                            theme.colors.foreground.secondary,
                            scale.scale_f32(13.0),
                        ))
                        .on_click(theme, cx, move |this, _, _, cx| {
                            cx.stop_propagation();
                            crate::util::open_https_url(&this.context.window, &url, cx);
                        })
                        .gitcomet_tooltip(theme, "Open on GitHub".into())
                }));
            rows.push(line.into_any_element());
        }
        rows
    }

    fn checks_pane(
        &self,
        page: &PullPage,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.checks.is_empty() {
            return ui::empty(theme, "No checks ran on the latest commit.").into_any_element();
        }
        let counts = self.check_counts;
        let filter = self.check_filter;
        let label = |filter: CheckFilter| match filter {
            CheckFilter::All => format!("All ({})", counts.total()),
            CheckFilter::Failed => format!("Failed ({})", counts.failed),
            CheckFilter::Running => format!("Running ({})", counts.pending),
        };
        let mut pills = SegmentedControl::new("gh-checks-filter");
        for (index, option) in CHECK_FILTERS.into_iter().enumerate() {
            pills = pills.segment(
                Segment::new(
                    SharedString::from(format!("gh-checks-filter-{index}")),
                    label(option),
                )
                .selected(option == filter),
            );
        }
        let pills = pills.render(theme, scale, cx, |this, index, _, cx| {
            this.check_filter = CHECK_FILTERS[index];
            this.filter_checks();
            cx.notify();
        });
        let summary_color = counts
            .outcome()
            .map_or(theme.colors.foreground.secondary, |outcome| {
                ui::check_look(theme, outcome).1
            });
        let bar = div()
            .w_full()
            .max_w(scale.px(CHECKS_MAX_WIDTH))
            .mx_auto()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .text_size(theme.ui_text(TypeScale::BODY_SM))
                    .text_color(summary_color)
                    .children(
                        counts
                            .outcome()
                            .map(|outcome| ui::checks_icon(theme, outcome, scale.scale_f32(14.0))),
                    )
                    .child(counts.summary()),
            )
            .child(pills);
        let can_write = page.can_write();
        let body = if self.check_visible.is_empty() {
            ui::empty(theme, "No checks match this filter.").into_any_element()
        } else {
            let list = restrict_scroll_to_vertical_axis(
                uniform_list(
                    "gh-pull-checks",
                    self.check_visible.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        this.check_row_elements(range, theme, scale, can_write, cx)
                    }),
                )
                .size_full()
                .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                .track_scroll(&self.checks_scroll),
            );
            div()
                .relative()
                .size_full()
                .child(list)
                .child(
                    Scrollbar::new("gh-pull-checks-scrollbar", self.checks_scroll.clone())
                        .render(theme),
                )
                .into_any_element()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .border_b_1()
                    .border_color(theme.colors.stroke.subtle)
                    .child(bar),
            )
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }
}

impl Render for PullDetailView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.resume_read {
            self.resume_read = false;
            cx.defer_in(window, |this, _, cx| this.load(cx));
        }
        if window.focused(cx).is_none() {
            window.focus(&self.focus, cx);
        }
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let root = div()
            .id("gh-pull-detail")
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down))
            .text_color(theme.colors.foreground.primary);
        if self.session != auth_session(self.github.read(cx)) {
            return root.child(ui::empty(theme, "Loading pull request…"));
        }
        let page = match &self.page {
            Load::Idle | Load::Loading => {
                return root.child(ui::empty(theme, "Loading pull request…"));
            }
            Load::Failed(error) => {
                return root.child(div().p_3().child(ui::error_text(theme, error.clone())));
            }
            Load::Ready(page) => page.clone(),
        };
        let Some(pull) = page.pull_request.as_ref() else {
            return root.child(ui::empty(theme, "Pull request not found."));
        };
        let body = match self.tab {
            Tab::Conversation => self.conversation(pull, theme, scale, cx),
            Tab::Files => match &self.files {
                Some(files) => div().size_full().child(files.clone()).into_any_element(),
                None => ui::empty(theme, "Loading…").into_any_element(),
            },
            Tab::Checks => self.checks_pane(&page, theme, scale, cx),
        };
        root.child(self.header(&page, pull, theme, scale, cx))
            .child(self.tabs(pull, theme, scale, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pull(json: serde_json::Value) -> PullDetail {
        let mut base = serde_json::json!({
            "id": "PR_1", "number": 7, "title": "Add things", "body": "", "url": "https://github.com/o/r/pull/7",
            "state": "OPEN", "isDraft": false, "merged": false, "mergeable": "MERGEABLE",
            "reviewDecision": null, "createdAt": "2026-01-01T00:00:00Z", "additions": 1,
            "deletions": 2, "changedFiles": 3, "baseRefName": "main", "baseRefOid": "a",
            "headRefName": "feature", "headRefOid": "b", "isCrossRepository": false,
            "author": { "login": "alice" }, "headRepositoryOwner": null,
            "commitCount": { "totalCount": 3 }, "reviewRequests": { "nodes": [] },
            "comments": { "nodes": [] }, "reviews": { "nodes": [] },
            "reviewThreads": { "nodes": [] }, "files": null, "lastCommit": { "nodes": [] },
        });
        for (key, value) in json.as_object().unwrap() {
            base[key] = value.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    #[gpui::test]
    fn posted_comment_survives_a_stale_refresh_without_duplication(cx: &mut gpui::TestAppContext) {
        use gitcomet_extension_api::fake_host::FakeWindowHost;

        let fake = FakeWindowHost::new(gpui::WindowId::from(7));
        let repository = fake.open_repository("/fixture/project");
        cx.update(|cx| {
            GitHub::seed_account(crate::github::Account::SignedOut("fixture".into()), cx);
            let view = cx.new(|cx| {
                PullDetailView::new(
                    RepositoryViewContext {
                        window: fake.host(),
                        repository,
                    },
                    GitHubRemote {
                        remote: "origin".into(),
                        repo: RepoRef::new("o", "r"),
                        default_branch: None,
                    },
                    7,
                    WeakEntity::new_invalid(),
                    cx,
                )
            });
            view.update(cx, |view, cx| {
                let mut stale = PullPage {
                    merge_commit_allowed: true,
                    squash_merge_allowed: true,
                    rebase_merge_allowed: false,
                    viewer_permission: None,
                    pull_request: Some(pull(serde_json::json!({}))),
                };
                view.loaded(stale.clone(), cx);
                let comment = Comment {
                    id: "C_1".into(),
                    database_id: None,
                    author: None,
                    body: "Posted".into(),
                    created_at: "2026-01-01T00:00:00Z".into(),
                };
                view.apply_comment(comment.clone(), cx);
                view.loaded(stale.clone(), cx);
                assert_eq!(view.timeline.len(), 1);
                assert_eq!(view.timeline[0].key, comment.id);

                stale
                    .pull_request
                    .as_mut()
                    .unwrap()
                    .comments
                    .nodes
                    .push(Some(comment.clone()));
                view.loaded(stale, cx);
                view.apply_comment(comment, cx);
                assert_eq!(view.timeline.len(), 1);
            });
        });
    }

    #[test]
    fn checks_sort_failed_running_passed_skipped_then_by_name() {
        let pull = pull(serde_json::json!({ "lastCommit": { "nodes": [{ "commit": {
            "statusCheckRollup": { "id": "R", "state": "FAILURE", "contexts": { "nodes": [
                { "__typename": "CheckRun", "name": "lint", "status": "COMPLETED", "conclusion": "SUCCESS", "detailsUrl": null, "checkSuite": null },
                { "__typename": "CheckRun", "name": "docs", "status": "COMPLETED", "conclusion": "SKIPPED", "detailsUrl": null, "checkSuite": null },
                { "__typename": "CheckRun", "name": "build", "status": "IN_PROGRESS", "conclusion": null, "detailsUrl": null, "checkSuite": null },
                { "__typename": "CheckRun", "name": "test", "status": "COMPLETED", "conclusion": "TIMED_OUT", "detailsUrl": null,
                  "checkSuite": { "workflowRun": { "databaseId": 42, "resourcePath": null } } },
                { "__typename": "CheckRun", "name": "Audit", "status": "COMPLETED", "conclusion": "FAILURE", "detailsUrl": null, "checkSuite": null },
                { "__typename": "CheckRun", "name": "Review", "status": "COMPLETED", "conclusion": "ACTION_REQUIRED", "detailsUrl": null,
                  "checkSuite": { "workflowRun": { "databaseId": 84 } } },
            ] } } } }] } }));
        let rows = check_rows(&pull);
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_ref()).collect();
        assert_eq!(names, ["Audit", "Review", "test", "build", "lint", "docs"]);
        assert_eq!(rows[1].detail.as_ref(), "Action required");
        assert_eq!(rows[1].outcome, CheckOutcome::Failed);
        assert_eq!(rows[1].run_id, Some(84));
        assert!(!rows[1].rerunnable);
        assert_eq!(rows[2].detail.as_ref(), "Timed out");
        assert_eq!(rows[2].run_id, Some(42));
        assert!(rows[2].rerunnable);
        assert_eq!(rows[3].detail.as_ref(), "In progress");
        let counts = CheckCounts::of(&rows);
        assert_eq!(
            counts.summary(),
            "3 failing · 1 running · 1 passed · 1 skipped"
        );
        assert_eq!(counts.outcome(), Some(CheckOutcome::Failed));
        assert!(CheckFilter::Running.admits(CheckOutcome::Pending));
        assert!(!CheckFilter::Failed.admits(CheckOutcome::Pending));
    }

    #[test]
    fn the_summary_follows_the_pull_requests_state() {
        assert_eq!(
            merge_summary(&pull(serde_json::json!({}))),
            "alice wants to merge 3 commits"
        );
        assert_eq!(
            merge_summary(&pull(
                serde_json::json!({ "state": "MERGED", "merged": true })
            )),
            "alice merged 3 commits"
        );
        assert_eq!(
            merge_summary(&pull(
                serde_json::json!({ "state": "CLOSED", "commitCount": { "totalCount": 1 } })
            )),
            "alice proposed merging 1 commit"
        );
    }

    #[test]
    fn reviewers_keep_their_decisive_review_and_requests_follow() {
        let review = |who: &str, state: &str| serde_json::json!({ "id": format!("{who}{state}"), "author": { "login": who }, "body": "", "state": state, "submittedAt": "2026-01-01T00:00:00Z" });
        let pull = pull(serde_json::json!({
            "reviews": { "nodes": [review("bob", "APPROVED"), review("bob", "COMMENTED"), review("eve", "COMMENTED"), review("eve", "CHANGES_REQUESTED"), review("zed", "PENDING")] },
            "reviewRequests": { "nodes": [{ "requestedReviewer": { "login": "carol", "name": null } }, { "requestedReviewer": { "login": "eve", "name": null } }] },
        }));
        assert_eq!(
            reviewer_states(&pull),
            [
                ("bob".to_string(), "APPROVED"),
                ("eve".to_string(), "REQUESTED"),
                ("carol".to_string(), "REQUESTED"),
            ]
        );
    }

    #[test]
    fn actions_check_urls_identify_jobs_without_confusing_them_with_runs() {
        const RUN: u64 = 29_679_449;
        const JOB: u64 = 399_444_496;
        for url in [
            "https://github.com/octo/repo/actions/runs/29679449/job/399444496#step:2:4",
            "https://github.com/octo/repo/runs/29679449/jobs/399444496",
            "https://github.com/octo/repo/runs/399444496?check_suite_focus=true",
            "https://github.com/octo/actions/runs/399444496",
            "https://github.com/octo/runs/runs/399444496",
        ] {
            assert_eq!(
                extract_job_id_from_url(url, "GitHub.COM", RUN),
                Some(JOB),
                "{url}"
            );
        }
        for url in [
            "https://github.com/octo/repo/actions/runs/29679450/job/399444496",
            "https://github.com/octo/repo/runs/29679450/jobs/399444496",
            "https://github.com/octo/repo/runs/29679449/jobs",
            "https://github.com/octo/repo/runs/29679449/jobs/",
            "https://github.com/octo/repo/actions/runs/29679449",
            "https://github.com/octo/repo/actions/runs/29679449/job/nope",
            "https://github.com/octo/repo/runs/0",
            "https://github.com/octo/repo/runs/+399444496",
            "https://example.com/octo/repo/runs/399444496",
            "http://github.com/octo/repo/runs/399444496",
            "/octo/repo/runs/399444496",
        ] {
            assert_eq!(
                extract_job_id_from_url(url, "github.com", RUN),
                None,
                "{url}"
            );
        }
    }

    #[test]
    fn worktrees_go_beside_the_repository() {
        assert_eq!(
            worktree_path(Path::new("/src/app"), 12),
            Path::new("/src/app-pr-12")
        );
    }

    #[test]
    fn dirty_trees_are_recognised_and_hunks_keep_their_last_lines() {
        assert_eq!(
            checkout_blocker("Your local changes would be overwritten by checkout."),
            Some(false)
        );
        assert_eq!(
            checkout_blocker(
                "The following untracked working tree files would be overwritten by checkout:"
            ),
            Some(true)
        );
        assert_eq!(checkout_blocker("fatal: not a git repository"), None);
        assert_eq!(hunk_tail("@@ -1 +1 @@\n a\n b\n+c", 2), " b\n+c");
        assert_eq!(hunk_tail("one", 6), "one");
        assert_eq!(sentence_case("action required"), "Action required");
    }
}
