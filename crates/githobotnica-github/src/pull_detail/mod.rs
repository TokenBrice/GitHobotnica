//! One pull request: its conversation, its changes with review threads in
//! the diff, and its checks.

mod checks;
mod conversation;
mod rail;

use self::checks::{CheckCounts, CheckFilter, CheckRow, check_rows};
use self::rail::mergeability_summary;
use crate::actions::OpenActions;
use crate::api::{
    Actor, Client, Comment, Label, Nodes, PullDetail, PullPage, RepoRef, ReviewThread, login,
};
use crate::files::FilesView;
use crate::git::PullRevision;
use crate::github::{
    CancellableTask, GitHub, IoPool, github, spawn_git_work, spawn_work, spawn_work_cancellable,
};
use crate::pulls::PullsView;
use crate::remotes::GitHubRemote;
use crate::ui::{self, Load};
use crate::util::auth_session;
use gitcomet_core::services::WorktreeCheckout;
use gitcomet_extension_api::{MarkdownView, NotificationKind, RepositoryViewContext};
use gitcomet_state::msg::Msg;
use gitcomet_ui_kit::TextInputChanged;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    BarTab, BarTabStrip, Button, ButtonStyle, ControlActivation, ControlInteractionExt as _,
    MonoChip, TextInput, TextInputSecondarySubmit, diff_stat, skeleton_shimmer,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Context, Entity, FocusHandle, FontWeight, KeyDownEvent, Rgba, ScrollHandle,
    SharedString, Subscription, UniformListScrollHandle, WeakEntity, Window, div, px, relative,
};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Timeline entries drawn at first, and added per "Show earlier".
pub(super) const TIMELINE_PAGE: usize = 50;
/// Lines of an outdated thread's diff hunk shown above its comments.
pub(crate) const HUNK_TAIL_LINES: usize = 6;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tab {
    Conversation,
    Files,
    Checks,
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

/// A review's state as a colour and a phrase.
pub(super) fn review_phrase(theme: AppTheme, state: &str) -> (&'static str, Rgba) {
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
pub(super) struct PullMeta {
    pub(super) labels: Nodes<Label>,
    pub(super) assignees: Nodes<Actor>,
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
pub(super) struct Entry {
    /// The comment's or review's id.
    pub(super) key: String,
    pub(super) who: String,
    pub(super) avatar_url: Option<String>,
    pub(super) when: String,
    /// The review's state, for a review.
    pub(super) review: Option<String>,
    /// What it says, when it says anything.
    pub(super) source: Option<String>,
    /// Its markdown, made only once it is within the shown window.
    pub(super) body: Option<MarkdownView>,
}

/// An unresolved thread whose lines are no longer in the diff.
pub(super) struct OutdatedThread {
    pub(super) id: String,
    pub(super) path: String,
    pub(super) hunk: Option<SharedString>,
    pub(super) comments: Vec<(String, Option<String>, String, Option<MarkdownView>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Busy {
    Checkout,
    Worktree,
}

pub struct PullDetailView {
    pub(super) context: RepositoryViewContext,
    github: Entity<GitHub>,
    pub(super) remote: GitHubRemote,
    pub(super) number: u64,
    pub(super) page: Load<Rc<PullPage>>,
    pub(super) meta: Option<Rc<PullMeta>>,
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
    pub(super) description: Option<MarkdownView>,
    pub(super) timeline: Vec<Entry>,
    /// How many of the latest timeline entries are drawn.
    pub(super) timeline_shown: usize,
    pub(super) outdated: Vec<OutdatedThread>,
    pub(super) resolving: HashSet<String>,
    unresolved: usize,
    pub(super) conversation_scroll: ScrollHandle,
    pub(super) rail_scroll: ScrollHandle,
    pub(in crate::pull_detail) checks: Vec<CheckRow>,
    pub(in crate::pull_detail) check_counts: CheckCounts,
    pub(in crate::pull_detail) check_filter: CheckFilter,
    pub(super) check_visible: Vec<usize>,
    pub(super) checks_scroll: UniformListScrollHandle,
    pub(super) rerunning: HashSet<u64>,
    pub(super) composer: Entity<TextInput>,
    pub(super) previewing: bool,
    pub(super) preview: Option<MarkdownView>,
    _composer: [Subscription; 2],
    pub(super) commenting: bool,
    posted_comments: Vec<Comment>,
    pub(super) files: Option<Entity<FilesView>>,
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
            previewing: false,
            preview: None,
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

    pub(super) fn set_previewing(&mut self, previewing: bool, cx: &mut Context<Self>) {
        self.previewing = previewing;
        if previewing {
            let source = ui::input_text(&self.composer, cx);
            let text = if source.is_empty() {
                "*Nothing to preview.*".to_string()
            } else {
                source
            };
            self.preview = ui::markdown(&self.context.window, &text, cx);
        } else {
            self.preview = None;
        }
        cx.notify();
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
            self.previewing = false;
            self.preview = None;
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
    pub(super) fn rebuild(&mut self, cx: &mut Context<Self>) {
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
                avatar_url: comment
                    .author
                    .as_ref()
                    .and_then(|actor| actor.avatar_url.clone()),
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
                avatar_url: review
                    .author
                    .as_ref()
                    .and_then(|actor| actor.avatar_url.clone()),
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
                        comment
                            .author
                            .as_ref()
                            .and_then(|actor| actor.avatar_url.clone()),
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

    pub(super) fn show_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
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
            "r" | "R" | "f5" if !event.is_held => self.reload(true, cx),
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

    pub(super) fn comment(&mut self, cx: &mut Context<Self>) {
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
                        this.previewing = false;
                        this.preview = None;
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
    pub(super) fn resolve_outdated(&mut self, id: String, cx: &mut Context<Self>) {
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

    pub(super) fn open_action_run(&self, run_id: u64, job_id: Option<u64>, cx: &mut Context<Self>) {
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

    pub(super) fn rerun_failed(&mut self, run_id: u64, cx: &mut Context<Self>) {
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

    fn loading_skeleton(theme: AppTheme, scale: UiScale, window: &Window, cx: &App) -> AnyElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(
                div()
                    .h(scale.px(22.0))
                    .w(relative(0.58))
                    .child(skeleton_shimmer("gh-pr-skel-title", theme, window, cx)),
            )
            .child(
                div()
                    .h(scale.px(14.0))
                    .w(relative(0.38))
                    .child(skeleton_shimmer("gh-pr-skel-meta", theme, window, cx)),
            )
            .child(
                div()
                    .h(scale.px(28.0))
                    .w(relative(0.45))
                    .child(skeleton_shimmer("gh-pr-skel-tabs", theme, window, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .gap_4()
                    .pt_2()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(div().h(scale.px(160.0)).w_full().child(skeleton_shimmer(
                                "gh-pr-skel-body",
                                theme,
                                window,
                                cx,
                            )))
                            .child(div().h(scale.px(110.0)).w_full().child(skeleton_shimmer(
                                "gh-pr-skel-c1",
                                theme,
                                window,
                                cx,
                            ))),
                    )
                    .child(
                        div()
                            .w(scale.px(260.0))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(div().h(scale.px(72.0)).w_full().child(skeleton_shimmer(
                                "gh-pr-skel-r1",
                                theme,
                                window,
                                cx,
                            )))
                            .child(div().h(scale.px(72.0)).w_full().child(skeleton_shimmer(
                                "gh-pr-skel-r2",
                                theme,
                                window,
                                cx,
                            ))),
                    ),
            )
            .into_any_element()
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
        // Enforce a single ButtonStyle::Accent primary CTA across the view:
        // on the Files tab with pending comments, `FilesView::header` owns the
        // Accent "Finish review (N)…" button so the top header downgrades to
        // Outlined; otherwise pending > 0 promotes "Finish review (N)", else
        // Merge (when mergeable) or Review takes the single Accent slot.
        let files_has_finish_cta = self.tab == Tab::Files && pending > 0;
        let review_is_primary = !files_has_finish_cta && (pending > 0 || !can_merge || conflicting);
        let merge_is_primary = can_merge && !conflicting && pending == 0;
        let review_label: SharedString = if pending > 0 {
            format!("Finish review ({pending})").into()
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
                        .style(if review_is_primary {
                            ButtonStyle::Accent
                        } else {
                            ButtonStyle::Outlined
                        })
                        .on_click(theme, cx, |this, _, _, cx| this.open_review(cx)),
                )
            })
            .when(can_merge, |row| {
                row.child(
                    Button::new("gh-pull-merge", "Merge…")
                        .style(if merge_is_primary {
                            ButtonStyle::Accent
                        } else {
                            ButtonStyle::Outlined
                        })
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
                    .gitcomet_tooltip(theme, "Refresh (R)".into()),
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
                        ui::tabular_div()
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
            .child(ui::pill(theme, scale, state_label, state_color))
            .child(merge_summary(pull))
            .child(MonoChip::new(head).render(theme, scale))
            .child("→")
            .child(MonoChip::new(pull.base_ref_name.clone()).render(theme, scale))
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
            .border_color(theme.colors.stroke.hairline)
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
        page: &PullPage,
        pull: &PullDetail,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let counts = self.check_counts;
        let files_label = if self.unresolved > 0 {
            format!(
                "Files ({}) · {} unresolved",
                pull.changed_files, self.unresolved
            )
        } else {
            format!("Files ({})", pull.changed_files)
        };
        let checks_label = if counts.failed > 0 {
            format!("Checks ({} failed / {})", counts.failed, counts.total())
        } else {
            format!("Checks ({})", counts.total())
        };

        let make_tab = |id: &'static str,
                        label: String,
                        icon: Option<&'static str>,
                        tab: Tab,
                        tooltip: SharedString,
                        cx: &mut Context<Self>| {
            let mut item = BarTab::new(id)
                .label(label)
                .selected(self.tab == tab)
                .without_underline();
            if let Some(icon) = icon {
                item = item.icon(icon);
            }
            item.render(theme, scale)
                .on_activate(
                    false,
                    ControlActivation::ManagedFocus,
                    cx.listener(move |this, _, _, cx| this.show_tab(tab, cx)),
                )
                .gitcomet_tooltip(theme, tooltip)
        };

        let strip = BarTabStrip::new("gh-pull-tabs")
            .tab(
                self.tab == Tab::Conversation,
                make_tab(
                    "gh-pull-tab-conversation",
                    format!("Conversation ({})", self.timeline.len()),
                    Some(ui::ICON_COMMENT),
                    Tab::Conversation,
                    "Conversation (1)".into(),
                    cx,
                ),
            )
            .tab(
                self.tab == Tab::Files,
                make_tab(
                    "gh-pull-tab-files",
                    files_label,
                    Some("icons/file.svg"),
                    Tab::Files,
                    "Files changed (2 · [ / ])".into(),
                    cx,
                ),
            )
            .tab(
                self.tab == Tab::Checks,
                make_tab(
                    "gh-pull-tab-checks",
                    checks_label,
                    (counts.failed > 0).then_some("icons/circle_alert.svg"),
                    Tab::Checks,
                    "Checks (3)".into(),
                    cx,
                ),
            )
            .render(theme, scale);

        // Persistent compact Mergeability & Checks strip visible across all tabs.
        let (merge_title, merge_detail, merge_color) = mergeability_summary(pull, counts, theme);
        let can_open_merge =
            pull.is_open() && !pull.is_draft && page.can_write() && pull.mergeable != "CONFLICTING";
        let checks_pill = counts.outcome().map(|outcome| {
            let (_, color, _) = ui::check_look(theme, outcome);
            div()
                .id("gh-pull-strip-checks")
                .flex()
                .flex_shrink(1.0)
                .min_w_0()
                .overflow_hidden()
                .items_center()
                .gap_1()
                .px_1p5()
                .py_0p5()
                .rounded(px(theme.radii.row))
                .cursor_pointer()
                .hover_style(|s| s.bg(theme.hover_overlay()))
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(color)
                .child(ui::checks_indicator(
                    "gh-pull-strip-checks-ind",
                    theme,
                    outcome,
                    scale.scale_f32(12.0),
                ))
                .child(
                    ui::tabular_div()
                        .min_w_0()
                        .truncate()
                        .child(counts.summary()),
                )
                .on_click(cx.listener(|this, _, _, cx| this.show_tab(Tab::Checks, cx)))
                .gitcomet_tooltip(theme, "Jump to Checks (3)".into())
        });
        let merge_pill = div()
            .id("gh-pull-strip-merge")
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .when(can_open_merge, |el| el.cursor_pointer())
            .child(ui::pill(theme, scale, merge_title, merge_color))
            .when(can_open_merge, |el| {
                el.on_click(cx.listener(|this, _, _, cx| this.open_merge(cx)))
            })
            .gitcomet_tooltip(theme, merge_detail.into());

        div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .h(scale.px(34.0))
            .px_3()
            .border_b_1()
            .border_color(theme.colors.stroke.hairline)
            .child(div().flex_none().child(strip))
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .overflow_hidden()
                    .items_center()
                    .gap_2()
                    .children(checks_pill)
                    .child(merge_pill),
            )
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
            return root.child(Self::loading_skeleton(theme, scale, window, cx));
        }
        let page = match &self.page {
            Load::Idle | Load::Loading => {
                return root.child(Self::loading_skeleton(theme, scale, window, cx));
            }
            Load::Failed(error) => {
                return root.child(ui::error_state(
                    theme,
                    scale,
                    error.clone(),
                    cx.listener(|this, _, _, cx| this.reload(false, cx)),
                ));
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
                None => Self::loading_skeleton(theme, scale, window, cx),
            },
            Tab::Checks => self.checks_pane(&page, theme, scale, cx),
        };
        root.child(self.header(&page, pull, theme, scale, cx))
            .child(self.tabs(&page, pull, theme, scale, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::checks::{
        CheckCounts, CheckFilter, check_rows, extract_job_id_from_url, sentence_case,
    };
    use super::rail::reviewer_states;
    use super::*;
    use crate::api::CheckOutcome;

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
