//! A pull request's changes in the host's file list and diff pane, with its
//! review threads drawn between the lines they discuss. Clicking a line's
//! gutter, or commenting on a selection, opens a comment box there: it posts
//! a single comment or adds one to the pending review. Pending comments are
//! kept in the workspace until the review is submitted.

use crate::api::{Client, DraftComment, FileViewedState, PullDetail, ReviewThread, login};
use crate::git::{PullCommits, PullRevision};
use crate::github::{github, spawn_git_work, spawn_work};
use crate::pull_detail::{HUNK_TAIL_LINES, PullDetailView, hunk_tail, mono_chip, shortcut_key};
use crate::remotes::GitHubRemote;
use crate::ui;
use crate::util::ago;
use gitcomet_core::domain::{CommitId, DiffTarget};
use gitcomet_core::services::ComparisonOptions;
use gitcomet_extension_api::{
    ChangeSource, CloseDecision, CloseGuard, CloseRequest, CloseScope, DiffAnnotation,
    DiffAnnotations, DiffBar, DiffFileNavigation, DiffHostedView, DiffLineRange, DiffLineSide,
    DiffPane, DiffPaneOptions, DiffScrollAnchor, DiffSelectionAction, FileList, FileListMarks,
    HostError, HostedAction, MarkdownView, NotificationKind, RepositoryViewContext, RowGlyph,
    RowMark, WindowHost,
};
use gitcomet_ui_kit::TextInputChanged;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, ResizeGripAxis, Scrollbar, TextInput, TextInputSecondarySubmit,
    resize_grip,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    App, ClipboardItem, Context, CursorStyle, Div, DragMoveEvent, DragMoveRefresh, Entity,
    FocusHandle, FontWeight, Global, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, Rgba,
    ScrollHandle, SharedString, Subscription, WeakEntity, Window, div, px, rgb_to_hsla,
};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::ui_scale::UiScale;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The file list's width beside the diff, in design pixels.
const LIST_WIDTH: f32 = 280.0;
const LIST_MIN_WIDTH: f32 = 200.0;
const LIST_MAX_WIDTH: f32 = 520.0;
/// How wide a review box grows in the diff.
const BOX_MAX_WIDTH: f32 = 780.0;
const OUTDATED_MAX_HEIGHT: f32 = 360.0;
/// Where this view keeps its workspace state.
const PENDING_KEY: &str = "pendingReviews";
const LIST_WIDTH_KEY: &str = "filesListWidth";

/// Where a comment goes: `line` or `start..=line` on one side of `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Anchor {
    path: String,
    left: bool,
    line: u32,
    start: Option<u32>,
}

impl Anchor {
    fn side(&self) -> DiffLineSide {
        if self.left {
            DiffLineSide::Old
        } else {
            DiffLineSide::New
        }
    }

    fn describe(&self) -> String {
        let side = if self.left { "old" } else { "new" };
        match self.start.filter(|start| *start < self.line) {
            Some(start) => format!("Lines {start}–{} ({side})", self.line),
            None => format!("Line {} ({side})", self.line),
        }
    }

    fn draft(&self, body: String) -> DraftComment {
        DraftComment {
            path: self.path.clone(),
            left: self.left,
            line: self.line,
            start_line: self.start,
            body,
        }
    }
}

/// A path as GitHub writes it.
fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn side_of(thread: &ReviewThread) -> DiffLineSide {
    if thread.is_left() {
        DiffLineSide::Old
    } else {
        DiffLineSide::New
    }
}

/// A pending comment as the workspace keeps it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedComment {
    path: String,
    left: bool,
    line: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_line: Option<u32>,
    body: String,
}

impl From<&DraftComment> for SavedComment {
    fn from(comment: &DraftComment) -> Self {
        Self {
            path: comment.path.clone(),
            left: comment.left,
            line: comment.line,
            start_line: comment.start_line,
            body: comment.body.clone(),
        }
    }
}

impl From<SavedComment> for DraftComment {
    fn from(comment: SavedComment) -> Self {
        Self {
            path: comment.path,
            left: comment.left,
            line: comment.line,
            start_line: comment.start_line,
            body: comment.body,
        }
    }
}

/// A pull request's pending review, kept for the head its lines refer to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SavedReview {
    head: String,
    comments: Vec<SavedComment>,
}

fn review_key(remote: &GitHubRemote, number: u64) -> String {
    format!("{}/{}#{number}", remote.repo.host, remote.repo.slug())
}

fn workspace_state(window: &WindowHost, cx: &App) -> Map<String, Value> {
    match window.workspace_state(&crate::extension_id(), cx) {
        Ok(Some(Value::Object(state))) => state,
        _ => Map::new(),
    }
}

/// Changes this extension's workspace state, keeping what other views keep there.
fn update_workspace_state(
    window: &WindowHost,
    cx: &mut App,
    change: impl FnOnce(&mut Map<String, Value>),
) -> Result<(), String> {
    let mut state = workspace_state(window, cx);
    change(&mut state);
    match window.set_workspace_state(&crate::extension_id(), Value::Object(state), cx) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(error.to_string()),
        // A window without a workspace keeps nothing; that is not an error here.
        Err(HostError::Unsupported | HostError::WindowClosed) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

fn saved_review(state: &Map<String, Value>, key: &str) -> Option<SavedReview> {
    let review = state.get(PENDING_KEY)?.get(key)?.clone();
    serde_json::from_value(review).ok()
}

fn store_review(state: &mut Map<String, Value>, key: &str, review: Option<SavedReview>) {
    let reviews = state
        .entry(PENDING_KEY)
        .or_insert_with(|| Value::Object(Map::new()));
    if !reviews.is_object() {
        *reviews = Value::Object(Map::new());
    }
    let Some(reviews) = reviews.as_object_mut() else {
        return;
    };
    match review.and_then(|review| serde_json::to_value(review).ok()) {
        Some(review) => {
            reviews.insert(key.to_string(), review);
        }
        None => {
            reviews.remove(key);
        }
    }
}

/// The GitHub page for `start..=end` of `path` at `commit`.
fn permalink(web_url: &str, commit: &str, path: &str, start: u32, end: u32) -> Option<String> {
    let mut url = url::Url::parse(web_url).ok()?;
    url.path_segments_mut()
        .ok()?
        .push("blob")
        .push(commit)
        .extend(path.split('/'));
    url.set_fragment(Some(&if start < end {
        format!("L{start}-L{end}")
    } else {
        format!("L{end}")
    }));
    Some(url.into())
}

/// The thread to jump to from `here`, in (file, line) order, wrapping round.
fn pick_next(targets: &[(usize, u32)], here: Option<(usize, u32)>, forward: bool) -> Option<usize> {
    if targets.is_empty() {
        return None;
    }
    let Some(here) = here else {
        return Some(if forward { 0 } else { targets.len() - 1 });
    };
    if forward {
        Some(
            targets
                .iter()
                .position(|target| *target > here)
                .unwrap_or(0),
        )
    } else {
        Some(
            targets
                .iter()
                .rposition(|target| *target < here)
                .unwrap_or(targets.len() - 1),
        )
    }
}

/// Where a thread jump lands: the file, the line, and the thread's view.
type ThreadJump = (
    FileList,
    PathBuf,
    DiffLineSide,
    u32,
    Option<Entity<ThreadView>>,
);

enum Stage {
    Fetching,
    Failed(SharedString),
    Ready(PullCommits),
}

/// Every open files view, so a close can ask about unsent comments.
#[derive(Default)]
struct OpenReviews(Vec<WeakEntity<FilesView>>);

impl Global for OpenReviews {}

/// Asks before closing a window or repository with review comments not yet
/// submitted. Registered by the extension with `Registrar::close_guard`.
pub(crate) fn close_guard() -> CloseGuard {
    Rc::new(|request: &CloseRequest, cx: &App| {
        let unsent: usize = cx.try_global::<OpenReviews>().map_or(0, |open| {
            open.0
                .iter()
                .filter_map(WeakEntity::upgrade)
                .map(|files| {
                    let files = files.read(cx);
                    let in_scope = match request.scope {
                        CloseScope::Repository => request
                            .repository
                            .as_ref()
                            .is_none_or(|repository| *repository == files.context.repository),
                        CloseScope::Window => files.context.window == request.window,
                        _ => true,
                    };
                    if in_scope { files.unsent(cx) } else { 0 }
                })
                .sum()
        });
        if unsent == 0 {
            CloseDecision::Allow
        } else {
            CloseDecision::Confirm {
                reason: format!(
                    "{unsent} review comment{} not submitted yet.",
                    if unsent == 1 { " is" } else { "s are" }
                )
                .into(),
            }
        }
    })
}

/// Drag payload for the file list's divider.
struct ListResize;

struct ResizeGhost;

impl Render for ResizeGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

pub struct FilesView {
    context: RepositoryViewContext,
    remote: GitHubRemote,
    number: u64,
    pull_id: String,
    revision: PullRevision,
    request: u64,
    session: Option<u64>,
    stage: Stage,
    list: Option<FileList>,
    _list: Option<Subscription>,
    pane: Option<DiffPane>,
    current_path: Option<PathBuf>,
    /// Where the last thread jump landed, to step on from.
    cursor: Option<(PathBuf, u32)>,
    /// A thread jump asked for before the files were listed.
    pending_jump: Option<bool>,
    threads: Vec<ReviewThread>,
    thread_views: HashMap<String, Entity<ThreadView>>,
    /// Open comment boxes, with their ids and anchors so they are never
    /// read while one of them is handling its own click.
    drafts: Vec<(u64, Anchor, Entity<DraftView>)>,
    pending: Vec<(u64, DraftComment, Entity<PendingView>)>,
    /// Whether the saved pending review has been brought back for this head.
    restored: bool,
    next_id: u64,
    marks_revision: u64,
    viewed: HashSet<String>,
    /// Files whose viewed state is being sent.
    viewing: HashSet<String>,
    outdated_open: bool,
    outdated_scroll: ScrollHandle,
    list_width: f32,
    resizing: Option<(Pixels, f32)>,
    focus: FocusHandle,
    error: Option<SharedString>,
    owner: WeakEntity<PullDetailView>,
}

impl FilesView {
    pub fn new(
        context: RepositoryViewContext,
        remote: GitHubRemote,
        pull: &PullDetail,
        owner: WeakEntity<PullDetailView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let list_width = workspace_state(&context.window, cx)
            .get(LIST_WIDTH_KEY)
            .and_then(Value::as_f64)
            .map_or(LIST_WIDTH, |width| {
                (width as f32).clamp(LIST_MIN_WIDTH, LIST_MAX_WIDTH)
            });
        let open = cx.weak_entity();
        let reviews = cx.default_global::<OpenReviews>();
        reviews.0.retain(|view| view.upgrade().is_some());
        reviews.0.push(open);
        let mut this = Self {
            context,
            remote,
            number: pull.number,
            pull_id: pull.id.clone(),
            revision: PullRevision::from(pull),
            request: 0,
            session: crate::util::auth_session(github(cx).read(cx)),
            stage: Stage::Fetching,
            list: None,
            _list: None,
            pane: None,
            current_path: None,
            cursor: None,
            pending_jump: None,
            threads: Vec::new(),
            thread_views: HashMap::new(),
            drafts: Vec::new(),
            pending: Vec::new(),
            restored: false,
            next_id: 0,
            marks_revision: 0,
            viewed: viewed_files(pull),
            viewing: HashSet::new(),
            outdated_open: false,
            outdated_scroll: ScrollHandle::new(),
            list_width,
            resizing: None,
            focus: cx.focus_handle(),
            error: None,
            owner,
        };
        this.set_threads(pull.review_threads.iter().cloned().collect(), cx);
        this.fetch(cx);
        this
    }

    /// The head commit the diff shows, which new comments are made on.
    pub fn head(&self) -> Option<&str> {
        match &self.stage {
            Stage::Ready(commits) => Some(&commits.head),
            _ => None,
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Comments that would be lost: pending ones, and boxes with text in them.
    fn unsent(&self, cx: &App) -> usize {
        self.pending.len()
            + self
                .drafts
                .iter()
                .filter(|(_, _, draft)| draft.read(cx).body(cx).is_some())
                .count()
    }

    pub fn pending_comments(&self) -> Vec<(u64, DraftComment)> {
        self.pending
            .iter()
            .map(|(id, comment, _)| (*id, comment.clone()))
            .collect()
    }

    pub fn clear_pending(&mut self, submitted: &[u64], cx: &mut Context<Self>) {
        self.pending.retain(|(id, _, _)| !submitted.contains(id));
        self.save_pending(cx);
        self.mark_files(cx);
        self.refresh_pane(cx);
        cx.notify();
    }

    pub fn set_pull(&mut self, pull: &PullDetail, cx: &mut Context<Self>) {
        let revision = PullRevision::from(pull);
        let changed = self.revision.head_oid != revision.head_oid
            || self.revision.base_oid != revision.base_oid;
        self.revision = revision;
        self.pull_id = pull.id.clone();
        let mut viewed = viewed_files(pull);
        // Keep what the user just toggled until GitHub has it.
        for path in &self.viewing {
            if self.viewed.contains(path) {
                viewed.insert(path.clone());
            } else {
                viewed.remove(path);
            }
        }
        self.viewed = viewed;
        if changed {
            // Draft line numbers refer to the previous comparison.
            if !self.pending.is_empty() {
                let dropped = self.pending.len();
                let _ = self.context.window.toast(
                    NotificationKind::Warning,
                    format!(
                        "{dropped} pending review comment{} on #{} no longer match{} the new commits and {} removed.",
                        if dropped == 1 { "" } else { "s" },
                        self.number,
                        if dropped == 1 { "es" } else { "" },
                        if dropped == 1 { "was" } else { "were" },
                    ),
                    Vec::new(),
                    cx,
                );
            }
            self.drafts.clear();
            self.pending.clear();
            self.save_pending(cx);
            self.restored = true;
            self.current_path = None;
            self.cursor = None;
            self.list = None;
            self._list = None;
            self.pane = None;
            self.fetch(cx);
        }
        self.set_threads(pull.review_threads.iter().cloned().collect(), cx);
    }

    fn client(&self, cx: &mut App) -> Option<Client> {
        github(cx)
            .read(cx)
            .client()
            .filter(|client| Some(client.session()) == self.session)
    }

    fn fetch(&mut self, cx: &mut Context<Self>) {
        self.request += 1;
        let request = self.request;
        let Some(client) = self.client(cx) else {
            self.stage = Stage::Failed("Not signed in to GitHub.".into());
            cx.notify();
            return;
        };
        self.stage = Stage::Fetching;
        cx.notify();
        let workdir = self.context.repository.workdir().to_path_buf();
        let remote = self.remote.clone();
        let number = self.number;
        let revision = self.revision.clone();
        spawn_git_work(
            cx,
            move || crate::github::fetch_pull(&workdir, &remote, number, &revision, client.token()),
            move |this, result, cx| {
                if this.request != request || this.client(cx).is_none() {
                    return;
                }
                match result {
                    Ok(commits) => this.fetched(commits, cx),
                    Err(error) => this.stage = Stage::Failed(error.into()),
                }
                cx.notify();
            },
        );
    }

    fn fetched(&mut self, commits: PullCommits, cx: &mut Context<Self>) {
        let source = ChangeSource::comparison(
            CommitId(commits.merge_base.clone().into()),
            Some(CommitId(commits.head.clone().into())),
            ComparisonOptions::direct(),
        );
        match &self.list {
            Some(list) => list.set_source(source, cx),
            None => {
                let view = cx.weak_entity();
                self.list = self
                    .context
                    .window
                    .create_file_list(
                        &self.context.repository,
                        source,
                        move |_, target, cx| {
                            let _ = view.update(cx, |this, cx| this.show(target, cx));
                        },
                        cx,
                    )
                    .ok();
                let view = cx.weak_entity();
                self._list = self
                    .list
                    .as_ref()
                    .and_then(|list| list.observe(move |cx| list_changed(&view, cx), cx));
            }
        }
        if !self.restored {
            self.restored = true;
            self.restore_pending(&commits.head, cx);
        }
        self.stage = Stage::Ready(commits);
        self.mark_files(cx);
    }

    /// Brings back the pending review saved for this head.
    fn restore_pending(&mut self, head: &str, cx: &mut Context<Self>) {
        let key = review_key(&self.remote, self.number);
        let Some(saved) = saved_review(&workspace_state(&self.context.window, cx), &key) else {
            return;
        };
        if saved.head != head {
            // Its line numbers refer to commits the pull request no longer has.
            let dropped = saved.comments.len();
            let _ = self.context.window.toast(
                NotificationKind::Warning,
                format!(
                    "{dropped} saved review comment{} on #{} were for older commits and were removed.",
                    if dropped == 1 { "" } else { "s" },
                    self.number,
                ),
                Vec::new(),
                cx,
            );
            let window = self.context.window.clone();
            let _ = update_workspace_state(&window, cx, |state| store_review(state, &key, None));
            return;
        }
        for comment in saved.comments {
            let id = self.next_id;
            self.next_id += 1;
            let comment = DraftComment::from(comment);
            let owner = cx.weak_entity();
            let window = self.context.window.clone();
            let shown = comment.clone();
            let view = cx.new(|cx| PendingView::new(id, window, shown, owner, cx));
            self.pending.push((id, comment, view));
        }
        self.refresh_pane(cx);
    }

    /// Keeps the pending review in the workspace, so closing loses nothing.
    fn save_pending(&mut self, cx: &mut Context<Self>) {
        let key = review_key(&self.remote, self.number);
        let review = match (&self.stage, self.pending.is_empty()) {
            (_, true) => None,
            (Stage::Ready(commits), false) => Some(SavedReview {
                head: commits.head.clone(),
                comments: self
                    .pending
                    .iter()
                    .map(|(_, comment, _)| SavedComment::from(comment))
                    .collect(),
            }),
            _ => return,
        };
        let window = self.context.window.clone();
        if let Err(error) =
            update_workspace_state(&window, cx, |state| store_review(state, &key, review))
        {
            self.error = Some(format!("Could not keep the pending review: {error}").into());
        }
    }

    /// Replaces the review threads, keeping each thread's view (and what is
    /// typed in it) when the thread is still there.
    pub fn set_threads(&mut self, threads: Vec<ReviewThread>, cx: &mut Context<Self>) {
        let owner = cx.weak_entity();
        let mut views = HashMap::new();
        for thread in &threads {
            let view = match self.thread_views.remove(&thread.id) {
                Some(view) => {
                    let thread = thread.clone();
                    view.update(cx, |view, cx| view.set_thread(thread, cx));
                    view
                }
                None => {
                    let window = self.context.window.clone();
                    let thread = thread.clone();
                    let owner = owner.clone();
                    cx.new(|cx| ThreadView::new(window, thread, owner, cx))
                }
            };
            views.insert(thread.id.clone(), view);
        }
        self.thread_views = views;
        self.threads = threads;
        self.mark_files(cx);
        self.refresh_pane(cx);
        cx.notify();
    }

    /// Takes in a thread the conversation changed.
    pub(crate) fn thread_changed(&mut self, thread: ReviewThread, cx: &mut Context<Self>) {
        if let Some(existing) = self
            .threads
            .iter_mut()
            .find(|existing| existing.id == thread.id)
        {
            *existing = thread.clone();
        }
        if let Some(view) = self.thread_views.get(&thread.id) {
            view.update(cx, |view, cx| view.set_thread(thread, cx));
        }
        self.mark_files(cx);
        self.refresh_pane(cx);
        cx.notify();
    }

    /// A thread changed here: show it, and tell the conversation.
    fn thread_updated(&mut self, thread: ReviewThread, cx: &mut Context<Self>) {
        self.thread_changed(thread.clone(), cx);
        let _ = self
            .owner
            .update(cx, |detail, cx| detail.thread_changed(thread, cx));
    }

    pub(crate) fn show_outdated(&mut self, cx: &mut Context<Self>) {
        self.outdated_open = true;
        cx.notify();
    }

    fn mark_files(&mut self, cx: &mut Context<Self>) {
        let Some(list) = &self.list else {
            return;
        };
        let colors = self.context.window.theme(cx).colors;
        let mut unresolved: BTreeMap<PathBuf, usize> = BTreeMap::new();
        for thread in self.threads.iter().filter(|thread| !thread.is_resolved) {
            *unresolved.entry(PathBuf::from(&thread.path)).or_default() += 1;
        }
        let mut drafts: BTreeMap<PathBuf, usize> = BTreeMap::new();
        for (_, comment, _) in &self.pending {
            *drafts.entry(PathBuf::from(&comment.path)).or_default() += 1;
        }
        let comment = RowGlyph::Icon(ui::ICON_COMMENT.into());
        let mut trailing: BTreeMap<PathBuf, RowMark> = unresolved
            .iter()
            .map(|(path, count)| {
                (
                    path.clone(),
                    RowMark::new(rgb_to_hsla(colors.accent.solid))
                        .with_glyph(comment.clone())
                        .with_label(count.to_string()),
                )
            })
            .collect();
        for (path, count) in drafts {
            let label = match unresolved.get(&path) {
                Some(open) => format!("{open} · {count} pending"),
                None => format!("{count} pending"),
            };
            trailing.insert(
                path,
                RowMark::new(rgb_to_hsla(colors.status.warning.foreground))
                    .with_glyph(comment.clone())
                    .with_label(label),
            );
        }
        let viewed: BTreeMap<PathBuf, RowMark> = self
            .viewed
            .iter()
            .map(|path| {
                (
                    PathBuf::from(path),
                    RowMark::new(rgb_to_hsla(colors.status.success.foreground))
                        .with_glyph(RowGlyph::Icon("icons/check.svg".into())),
                )
            })
            .collect();
        self.marks_revision += 1;
        list.set_marks(
            FileListMarks::new(self.marks_revision, viewed).with_trailing(trailing),
            cx,
        );
    }

    fn pane_options(&self, cx: &mut Context<Self>) -> DiffPaneOptions {
        let view = cx.weak_entity();
        let (gutter, annotation, selection) = (view.clone(), view.clone(), view.clone());
        let (back, ahead, link) = (view.clone(), view.clone(), view);
        DiffPaneOptions {
            file_navigation: DiffFileNavigation {
                previous: Some(HostedAction::new("Previous file", move |cx| {
                    step(&back, -1, cx)
                })),
                next: Some(HostedAction::new("Next file", move |cx| {
                    step(&ahead, 1, cx)
                })),
            },
            on_gutter_click: Some(Rc::new(move |side, line, cx| {
                let _ = gutter.update(cx, |this, cx| this.open_draft(side, line, None, cx));
            })),
            on_annotation_click: Some(Rc::new(move |side, line, cx| {
                let _ = annotation.update(cx, |this, cx| this.toggle_thread_at(side, line, cx));
            })),
            selection_actions: vec![DiffSelectionAction::new("Comment", move |range, cx| {
                let _ = selection.update(cx, |this, cx| {
                    this.open_draft(range.side, range.end, Some(range.start), cx)
                });
            })],
            context_actions: vec![DiffSelectionAction::new(
                "Copy GitHub Permalink",
                move |range, cx| {
                    let _ = link.update(cx, |this, cx| this.copy_permalink(range, cx));
                },
            )],
            ..DiffPaneOptions::default()
        }
    }

    fn copy_permalink(&mut self, range: DiffLineRange, cx: &mut Context<Self>) {
        let (Some(path), Stage::Ready(commits)) = (self.current_path.as_deref(), &self.stage)
        else {
            return;
        };
        let commit = if range.side == DiffLineSide::Old {
            &commits.merge_base
        } else {
            &commits.head
        };
        let Some(url) = permalink(
            &self.remote.repo.web_url(),
            commit,
            &path_key(path),
            range.start,
            range.end,
        ) else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(url));
        let _ = self.context.window.toast(
            NotificationKind::Success,
            "Copied the GitHub permalink",
            Vec::new(),
            cx,
        );
    }

    fn show(&mut self, target: DiffTarget, cx: &mut Context<Self>) {
        self.current_path = target.file_path().map(Path::to_path_buf);
        match &self.pane {
            Some(pane) => pane.set_target(target, cx),
            None => {
                let options = self.pane_options(cx);
                self.pane = self
                    .context
                    .window
                    .create_diff_pane(&self.context.repository, target, options, cx)
                    .ok();
            }
        }
        if let Some((pane, (index, count))) = self.pane.clone().zip(self.position(cx)) {
            pane.set_bar(DiffBar::new().with_position(index, count), cx);
        }
        self.refresh_pane(cx);
        cx.notify();
    }

    fn position(&self, cx: &App) -> Option<(usize, usize)> {
        let paths = self.list.as_ref()?.ordered_paths(cx);
        let current = self.current_path.as_ref()?;
        let index = paths.iter().position(|path| path == current)?;
        Some((index, paths.len()))
    }

    fn neighbour(&self, direction: i8, cx: &App) -> Option<(FileList, PathBuf)> {
        let list = self.list.as_ref()?;
        let paths = list.ordered_paths(cx);
        let at = self
            .current_path
            .as_ref()
            .and_then(|current| paths.iter().position(|path| path == current));
        let next = match (at, direction) {
            (Some(at), direction) if direction < 0 => at.checked_sub(1)?,
            (Some(at), _) => at + 1,
            (None, _) => 0,
        };
        Some((list.clone(), paths.get(next)?.clone()))
    }

    /// The next (or previous) unresolved thread across every file.
    fn next_unresolved_thread(&mut self, forward: bool, cx: &App) -> Option<ThreadJump> {
        let list = match (&self.list, &self.stage) {
            (Some(list), Stage::Ready(_)) if !list.is_loading(cx) => list.clone(),
            _ => {
                self.pending_jump = Some(forward);
                return None;
            }
        };
        let order: HashMap<PathBuf, usize> = list
            .ordered_paths(cx)
            .into_iter()
            .enumerate()
            .map(|(index, path)| (path, index))
            .collect();
        let mut targets: Vec<(usize, u32, PathBuf, DiffLineSide)> = self
            .threads
            .iter()
            .filter(|thread| !thread.is_resolved)
            .filter_map(|thread| {
                let line = thread.line?;
                let path = PathBuf::from(&thread.path);
                Some((*order.get(&path)?, line, path, side_of(thread)))
            })
            .collect();
        targets.sort_by_key(|(index, line, _, _)| (*index, *line));
        let keys: Vec<(usize, u32)> = targets
            .iter()
            .map(|(index, line, _, _)| (*index, *line))
            .collect();
        let here = self
            .cursor
            .as_ref()
            .filter(|(path, _)| Some(path) == self.current_path.as_ref())
            .and_then(|(path, line)| Some((*order.get(path)?, *line)))
            .or_else(|| {
                let index = *order.get(self.current_path.as_ref()?)?;
                Some((index, if forward { 0 } else { u32::MAX }))
            });
        let (_, line, path, side) = targets.swap_remove(pick_next(&keys, here, forward)?);
        self.cursor = Some((path.clone(), line));
        let view = self
            .threads
            .iter()
            .find(|thread| {
                !thread.is_resolved && thread.path == path_key(&path) && thread.line == Some(line)
            })
            .and_then(|thread| self.thread_views.get(&thread.id))
            .cloned();
        Some((list, path, side, line, view))
    }

    /// Draws the current file's threads, pending comments and comment boxes.
    fn refresh_pane(&mut self, cx: &mut Context<Self>) {
        let (Some(pane), Some(path)) = (self.pane.clone(), self.current_path.as_deref()) else {
            return;
        };
        let path = path_key(path);
        let colors = self.context.window.theme(cx).colors;
        let mut annotations = DiffAnnotations::new();
        let mut views = Vec::new();
        for thread in self.threads.iter().filter(|thread| thread.path == path) {
            let Some(line) = thread.line else {
                continue;
            };
            let side = side_of(thread);
            let color = if thread.is_resolved {
                colors.foreground.secondary
            } else {
                colors.accent.solid
            };
            let count = thread.comments.iter().count();
            let label = format!(
                "{count} comment{}{}",
                if count == 1 { "" } else { "s" },
                if thread.is_resolved { ", resolved" } else { "" }
            );
            annotations.insert(
                side,
                line,
                DiffAnnotation::new(rgb_to_hsla(color))
                    .with_label(label)
                    .with_people(thread.people()),
            );
            if let Some(view) = self.thread_views.get(&thread.id) {
                views.push(DiffHostedView::block(
                    DiffScrollAnchor { side, line },
                    view.clone(),
                ));
            }
        }
        for (_, comment, view) in self
            .pending
            .iter()
            .filter(|(_, comment, _)| comment.path == path)
        {
            let side = if comment.left {
                DiffLineSide::Old
            } else {
                DiffLineSide::New
            };
            annotations.insert(
                side,
                comment.line,
                DiffAnnotation::new(rgb_to_hsla(colors.status.warning.foreground))
                    .with_label("Pending review comment"),
            );
            views.push(DiffHostedView::block(
                DiffScrollAnchor {
                    side,
                    line: comment.line,
                },
                view.clone(),
            ));
        }
        for (_, anchor, draft) in &self.drafts {
            if anchor.path == path {
                views.push(DiffHostedView::block(
                    DiffScrollAnchor {
                        side: anchor.side(),
                        line: anchor.line,
                    },
                    draft.clone(),
                ));
            }
        }
        pane.set_annotations(annotations, cx);
        pane.set_views(views, cx);
    }

    fn open_draft(
        &mut self,
        side: DiffLineSide,
        line: u32,
        start: Option<u32>,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.current_path.as_deref().map(path_key) else {
            return;
        };
        if !matches!(self.stage, Stage::Ready(_)) {
            return;
        }
        let anchor = Anchor {
            path,
            left: side == DiffLineSide::Old,
            line,
            start,
        };
        if self.drafts.iter().any(|(_, open, _)| *open == anchor) {
            return;
        }
        let id = self.next_id;
        self.next_id += 1;
        let owner = cx.weak_entity();
        let window = self.context.window.clone();
        let shown = anchor.clone();
        let view = cx.new(|cx| DraftView::new(id, window, shown, owner, cx));
        self.drafts.push((id, anchor, view));
        self.refresh_pane(cx);
    }

    fn toggle_thread_at(&mut self, side: DiffLineSide, line: u32, cx: &mut Context<Self>) {
        let Some(path) = self.current_path.as_deref().map(path_key) else {
            return;
        };
        let left = side == DiffLineSide::Old;
        let thread = self.threads.iter().find(|thread| {
            thread.path == path && thread.line == Some(line) && thread.is_left() == left
        });
        match thread.and_then(|thread| self.thread_views.get(&thread.id)) {
            Some(view) => view.update(cx, |view, cx| {
                view.expanded = !view.expanded;
                cx.notify();
            }),
            None => self.open_draft(side, line, None, cx),
        }
    }

    fn close_draft(&mut self, id: u64, cx: &mut Context<Self>) {
        self.drafts.retain(|(draft, _, _)| *draft != id);
        self.refresh_pane(cx);
    }

    /// Adds a draft to the pending review.
    fn add_pending(&mut self, id: u64, comment: DraftComment, cx: &mut Context<Self>) {
        if self.head().is_none() || !self.drafts.iter().any(|(draft, _, _)| *draft == id) {
            return;
        }
        self.drafts.retain(|(draft, _, _)| *draft != id);
        let owner = cx.weak_entity();
        let window = self.context.window.clone();
        let shown = comment.clone();
        let view = cx.new(|cx| PendingView::new(id, window, shown, owner, cx));
        self.pending.push((id, comment, view));
        self.save_pending(cx);
        self.mark_files(cx);
        self.refresh_pane(cx);
        cx.notify();
    }

    fn remove_pending(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pending.retain(|(pending, _, _)| *pending != id);
        self.save_pending(cx);
        self.mark_files(cx);
        self.refresh_pane(cx);
        cx.notify();
    }

    /// Posts a draft as a single comment, outside any review.
    fn send_single(&mut self, id: u64, comment: DraftComment, cx: &mut Context<Self>) -> bool {
        if !self.drafts.iter().any(|(draft, _, _)| *draft == id) {
            return false;
        }
        let (Some(client), Some(head)) = (self.client(cx), self.head().map(str::to_string)) else {
            return false;
        };
        let repo = self.remote.repo.clone();
        let number = self.number;
        spawn_work(
            cx,
            move || client.add_review_comment(&repo, number, &head, &comment),
            move |this, result, cx| match result {
                Ok(()) => {
                    this.close_draft(id, cx);
                    // The new thread comes back with the pull request.
                    this.reload_owner(cx);
                }
                Err(error) => {
                    if let Some((_, _, draft)) =
                        this.drafts.iter().find(|(draft, _, _)| *draft == id)
                    {
                        draft.update(cx, |draft, cx| draft.failed(error.to_string(), cx));
                    }
                }
            },
        );
        true
    }

    fn reply(&mut self, thread: &ReviewThread, body: String, cx: &mut Context<Self>) -> bool {
        let (Some(client), Some(comment_id)) = (self.client(cx), thread.first_comment_id()) else {
            return false;
        };
        let repo = self.remote.repo.clone();
        let number = self.number;
        let thread_id = thread.id.clone();
        spawn_work(
            cx,
            move || client.reply(&repo, number, comment_id, &body),
            move |this, result, cx| {
                let outcome = result.as_ref().map(drop).map_err(|error| error.to_string());
                this.thread_done(&thread_id, outcome, true, cx);
                if let Ok(comment) = result
                    && let Some(mut thread) = this
                        .threads
                        .iter()
                        .find(|thread| thread.id == thread_id)
                        .cloned()
                {
                    thread.comments.nodes.push(Some(comment));
                    this.thread_updated(thread, cx);
                }
            },
        );
        true
    }

    fn resolve(&mut self, thread: &ReviewThread, resolved: bool, cx: &mut Context<Self>) -> bool {
        let Some(client) = self.client(cx) else {
            return false;
        };
        let thread_id = thread.id.clone();
        let id = thread_id.clone();
        let repo = self.remote.repo.clone();
        let number = self.number;
        spawn_work(
            cx,
            move || client.set_thread_resolved(&repo, number, &id, resolved),
            move |this, result, cx| {
                let outcome = result.as_ref().map(drop).map_err(|error| error.to_string());
                this.thread_done(&thread_id, outcome, false, cx);
                if let Ok(resolution) = result
                    && let Some(mut thread) = this
                        .threads
                        .iter()
                        .find(|thread| thread.id == resolution.id)
                        .cloned()
                {
                    thread.is_resolved = resolution.is_resolved;
                    this.thread_updated(thread, cx);
                }
            },
        );
        true
    }

    fn thread_done(
        &mut self,
        thread_id: &str,
        result: Result<(), String>,
        replied: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.thread_views.get(thread_id) {
            view.update(cx, |view, cx| view.finished(result, replied, cx));
        }
    }

    fn reload_owner(&self, cx: &mut Context<Self>) {
        if self.client(cx).is_some() {
            let _ = self.owner.update(cx, |detail, cx| detail.reload(false, cx));
        }
    }

    /// Threads that cannot be drawn in the diff: outdated ones, and comments
    /// on a whole file.
    fn offside(&self) -> impl Iterator<Item = &ReviewThread> {
        self.threads.iter().filter(|thread| thread.line.is_none())
    }

    /// Marks the shown file viewed (or not) on GitHub; true once it is viewed.
    fn toggle_viewed(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(path) = self.current_path.as_deref().map(path_key) else {
            return false;
        };
        let Some(client) = self.client(cx) else {
            return false;
        };
        if !self.viewing.insert(path.clone()) {
            return false;
        }
        let viewed = !self.viewed.contains(&path);
        if viewed {
            self.viewed.insert(path.clone());
        } else {
            self.viewed.remove(&path);
        }
        self.mark_files(cx);
        let repo = self.remote.repo.clone();
        let (number, pull_id, file) = (self.number, self.pull_id.clone(), path.clone());
        spawn_work(
            cx,
            move || {
                if viewed {
                    client.mark_file_as_viewed(&repo, number, &pull_id, &file)
                } else {
                    client.unmark_file_as_viewed(&repo, number, &pull_id, &file)
                }
            },
            move |this, result, cx| {
                this.viewing.remove(&path);
                if let Err(error) = result {
                    if viewed {
                        this.viewed.remove(&path);
                    } else {
                        this.viewed.insert(path);
                    }
                    this.error = Some(error.to_string().into());
                    this.mark_files(cx);
                }
                cx.notify();
            },
        );
        viewed
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = shortcut_key(event, window) else {
            return;
        };
        let view = cx.entity();
        match key {
            "]" | "[" => {
                let forward = key == "]";
                window.defer(cx, move |window, cx| {
                    jump_to_thread(&view, forward, window, cx)
                });
            }
            "v" | "V" if !event.is_held => {
                if self.toggle_viewed(cx) {
                    let view = view.downgrade();
                    window.defer(cx, move |_, cx| step(&view, 1, cx));
                }
            }
            "c" | "C" if !event.is_held => {
                let Some(range) = self.pane.as_ref().and_then(|pane| pane.selection(cx)) else {
                    return;
                };
                self.open_draft(range.side, range.end, Some(range.start), cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn finish_resize(&mut self, cx: &mut Context<Self>) {
        if self.resizing.take().is_none() {
            return;
        }
        let width = self.list_width;
        let window = self.context.window.clone();
        let _ = update_workspace_state(&window, cx, |state| {
            state.insert(LIST_WIDTH_KEY.to_string(), Value::from(f64::from(width)));
        });
        cx.notify();
    }

    fn header(&self, theme: AppTheme, cx: &mut Context<Self>) -> Div {
        let offside: Vec<&ReviewThread> = self.offside().collect();
        let open = offside.iter().filter(|thread| !thread.is_resolved).count();
        let pending = self.pending.len();
        let outdated_label = match (offside.len(), open) {
            (1, _) => "1 outdated thread".to_string(),
            (total, 0) => format!("{total} outdated threads"),
            (total, open) => format!("{total} outdated threads · {open} unresolved"),
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .text_size(theme.ui_text(TypeScale::CAPTION))
            .text_color(theme.colors.foreground.secondary)
            .child(div().flex_1().min_w_0().truncate().child(
                "Click a line number to comment · C comments on the selection · V marks viewed · ] and [ step through threads",
            ))
            .when(!offside.is_empty(), |row| {
                row.child(
                    Button::new("gh-files-outdated", outdated_label)
                        .selected(self.outdated_open)
                        .start_slot(ui::icon(
                            ui::ICON_COMMENT,
                            if open > 0 {
                                theme.colors.status.warning.foreground
                            } else {
                                theme.colors.foreground.secondary
                            },
                            12.0,
                        ))
                        .on_click(theme, cx, |this, _, _, cx| {
                            this.outdated_open = !this.outdated_open;
                            cx.notify();
                        }),
                )
            })
            .when(pending > 0, |row| {
                row.child(
                    Button::new("gh-files-finish", format!("Finish review ({pending})…"))
                        .style(ButtonStyle::Filled)
                        .on_click(theme, cx, |this, _, _, cx| {
                            let owner = this.owner.clone();
                            // The review reads this view: open it once this click is done.
                            cx.defer(move |cx| {
                                let _ = owner.update(cx, |detail, cx| detail.open_review(cx));
                            });
                        }),
                )
            })
            .child(Button::new("gh-files-reload", "Fetch again").on_click(
                theme,
                cx,
                |this, _, _, cx| this.fetch(cx),
            ))
    }

    fn outdated_drawer(&self, theme: AppTheme, scale: UiScale) -> Option<Div> {
        if !self.outdated_open {
            return None;
        }
        let views: Vec<_> = self
            .offside()
            .filter_map(|thread| self.thread_views.get(&thread.id).cloned())
            .collect();
        if views.is_empty() {
            return None;
        }
        Some(
            div()
                .relative()
                .flex_none()
                .max_h(scale.px(OUTDATED_MAX_HEIGHT))
                .border_b_1()
                .border_color(theme.colors.stroke.subtle)
                .bg(theme.colors.surface.panel)
                .child(
                    div()
                        .id("gh-files-outdated-threads")
                        .max_h(scale.px(OUTDATED_MAX_HEIGHT))
                        .overflow_y_scroll()
                        .track_scroll(&self.outdated_scroll)
                        .py_1()
                        .children(views),
                )
                .child(
                    Scrollbar::new("gh-files-outdated-scrollbar", self.outdated_scroll.clone())
                        .render(theme),
                ),
        )
    }

    fn divider(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("gh-files-resize")
            .group("gh-files-resize")
            .relative()
            .flex_none()
            .w(scale.px(6.0))
            .h_full()
            .cursor(CursorStyle::ResizeLeftRight)
            .child(resize_grip(
                theme,
                scale,
                "gh-files-resize",
                ResizeGripAxis::Vertical,
                self.resizing.is_some(),
                Some(theme.colors.stroke.subtle),
            ))
            .on_drag(ListResize, |_, _, _, cx| cx.new(|_| ResizeGhost))
            .drag_move_refresh(DragMoveRefresh::Preview)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.resizing = Some((event.position.x, this.list_width));
                    cx.notify();
                }),
            )
            .on_drag_move(
                cx.listener(|this, event: &DragMoveEvent<ListResize>, _, cx| {
                    let Some((start, width)) = this.resizing else {
                        return;
                    };
                    let scale = UiScale::current(cx);
                    let moved = scale.design_units_from_pixels(event.event.position.x - start);
                    let width = (width + moved).clamp(LIST_MIN_WIDTH, LIST_MAX_WIDTH);
                    if (width - this.list_width).abs() >= 0.5 {
                        this.list_width = width;
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_resize(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.finish_resize(cx)),
            )
    }
}

fn viewed_files(pull: &PullDetail) -> HashSet<String> {
    pull.files
        .iter()
        .flat_map(|files| files.iter())
        .filter(|file| file.viewer_viewed_state == FileViewedState::Viewed)
        .map(|file| file.path.clone())
        .collect()
}

/// Picks the file `direction` places from the current one, outside the view's
/// update: picking a file calls back into the view.
fn step(view: &WeakEntity<FilesView>, direction: i8, cx: &mut App) {
    if let Ok(Some((list, path))) = view.read_with(cx, |this, cx| this.neighbour(direction, cx)) {
        list.select_path(&path, cx);
    }
}

/// Once the file list has its files: opens the first one, or the thread a
/// jump asked for before then.
fn list_changed(view: &WeakEntity<FilesView>, cx: &mut App) {
    let Some(files) = view.upgrade() else {
        return;
    };
    let (list, current, jump) = {
        let this = files.read(cx);
        let Some(list) = this.list.clone() else {
            return;
        };
        (list, this.current_path.clone(), this.pending_jump)
    };
    if list.is_loading(cx) {
        return;
    }
    if let Some(forward) = jump {
        files.update(cx, |this, _| this.pending_jump = None);
        if reveal_thread(&files, forward, cx).is_some() {
            return;
        }
    }
    if current.is_none()
        && let Some(first) = list.ordered_paths(cx).into_iter().next()
    {
        list.select_path(&first, cx);
    }
}

fn reveal_thread(files: &Entity<FilesView>, forward: bool, cx: &mut App) -> Option<DiffPane> {
    let (list, path, side, line, view) =
        files.update(cx, |this, cx| this.next_unresolved_thread(forward, cx))?;
    if files.read(cx).current_path.as_ref() != Some(&path) {
        list.select_path(&path, cx);
    }
    if let Some(view) = view {
        view.update(cx, |view, cx| {
            view.expanded = true;
            cx.notify();
        });
    }
    let pane = files.read(cx).pane.clone()?;
    pane.reveal(side, line, cx);
    Some(pane)
}

/// Shows the next (or previous) unresolved thread, in whichever file it is,
/// and gives its diff the keyboard.
pub(crate) fn jump_to_thread(
    files: &Entity<FilesView>,
    forward: bool,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(pane) = reveal_thread(files, forward, cx) {
        pane.focus(window, cx);
    }
}

impl Render for FilesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let root = div()
            .id("gh-files")
            .size_full()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key_down));
        match &self.stage {
            Stage::Fetching => return root.child(ui::empty(theme, "Fetching the pull request…")),
            Stage::Failed(error) => {
                return root.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_3()
                        .child(ui::error_text(theme, error.clone()))
                        .child(Button::new("gh-files-retry", "Try again").on_click(
                            theme,
                            cx,
                            |this, _, _, cx| this.fetch(cx),
                        )),
                );
            }
            Stage::Ready(_) => {}
        }
        let header = self.header(theme, cx);
        let list = match &self.list {
            Some(list) => div().size_full().child(list.view()).into_any_element(),
            None => ui::empty(theme, "The file list could not be created.").into_any_element(),
        };
        let pane = match &self.pane {
            Some(pane) => div().size_full().child(pane.view()).into_any_element(),
            None => ui::empty(theme, "Pick a file").into_any_element(),
        };
        let divider = self.divider(theme, scale, cx);
        root.child(header)
            .children(self.error.clone().map(|error| {
                div()
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(theme.colors.stroke.subtle)
                    .child(ui::error_text(theme, error))
            }))
            .children(self.outdated_drawer(theme, scale))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(
                        div()
                            .w(scale.px(self.list_width))
                            .flex_none()
                            .h_full()
                            .child(list),
                    )
                    .child(divider)
                    .child(div().flex_1().min_w_0().h_full().child(pane)),
            )
    }
}

/// A review box in the diff: capped so it reads on an ultrawide screen, with
/// an accent rule down its left edge.
fn box_style(theme: AppTheme, scale: UiScale, accent: Rgba) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .mx_3()
        .my_1()
        .p_2()
        .w_full()
        .max_w(scale.px(BOX_MAX_WIDTH))
        .rounded(px(theme.radii.panel))
        .border_l_2()
        .border_color(accent)
        .bg(theme.colors.surface.raised)
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .text_color(theme.colors.foreground.primary)
}

/// One comment in a thread.
struct ThreadComment {
    id: String,
    who: String,
    when: String,
    body: String,
    view: Option<MarkdownView>,
}

/// A review thread between the lines it discusses.
pub struct ThreadView {
    window: WindowHost,
    thread: ReviewThread,
    comments: Vec<ThreadComment>,
    reply: Entity<TextInput>,
    _reply: [Subscription; 2],
    reply_open: bool,
    focus_reply: bool,
    expanded: bool,
    busy: bool,
    error: Option<SharedString>,
    owner: WeakEntity<FilesView>,
}

impl ThreadView {
    fn new(
        window: WindowHost,
        thread: ReviewThread,
        owner: WeakEntity<FilesView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let reply = ui::text_input("Reply", true, cx);
        reply.update(cx, |input, cx| {
            input.set_submit_on_secondary_enter(true, cx);
            input.set_scrollable(ScrollHandle::new(), 180.0, cx);
        });
        let events = [
            cx.subscribe(&reply, |this, _, _: &TextInputSecondarySubmit, cx| {
                this.send_reply(cx)
            }),
            cx.subscribe(&reply, |_, _, _: &TextInputChanged, cx| cx.notify()),
        ];
        let mut this = Self {
            reply,
            _reply: events,
            reply_open: false,
            focus_reply: false,
            window,
            expanded: !thread.is_resolved,
            thread: ReviewThread {
                comments: crate::api::Nodes {
                    nodes: Vec::new(),
                    page_info: None,
                },
                ..thread.clone()
            },
            comments: Vec::new(),
            busy: false,
            error: None,
            owner,
        };
        this.set_thread(thread, cx);
        this
    }

    fn set_thread(&mut self, thread: ReviewThread, cx: &mut Context<Self>) {
        if thread.comments != self.thread.comments {
            let mut old: HashMap<String, ThreadComment> = self
                .comments
                .drain(..)
                .map(|comment| (comment.id.clone(), comment))
                .collect();
            self.comments = thread
                .comments
                .iter()
                .map(|comment| {
                    let view = match old.remove(&comment.id) {
                        Some(kept) if kept.body == comment.body => kept.view,
                        _ => ui::markdown(&self.window, &comment.body, cx),
                    };
                    ThreadComment {
                        id: comment.id.clone(),
                        who: login(&comment.author).to_string(),
                        when: comment.created_at.clone(),
                        body: comment.body.clone(),
                        view,
                    }
                })
                .collect();
        }
        if thread.is_resolved != self.thread.is_resolved {
            self.expanded = !thread.is_resolved;
        }
        self.thread = thread;
        cx.notify();
    }

    fn finished(&mut self, result: Result<(), String>, replied: bool, cx: &mut Context<Self>) {
        self.busy = false;
        match result {
            Ok(()) if replied => {
                ui::set_input(&self.reply, "", cx);
                self.reply_open = false;
            }
            Ok(()) => {}
            Err(error) => self.error = Some(error.into()),
        }
        cx.notify();
    }

    fn open_reply(&mut self, cx: &mut Context<Self>) {
        self.reply_open = true;
        self.expanded = true;
        self.focus_reply = true;
        cx.notify();
    }

    fn send_reply(&mut self, cx: &mut Context<Self>) {
        let body = ui::input_text(&self.reply, cx);
        if body.is_empty() || self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let thread = self.thread.clone();
        if !self
            .owner
            .update(cx, |files, cx| files.reply(&thread, body, cx))
            .unwrap_or(false)
        {
            self.finished(
                Err("This thread is no longer available for replies.".into()),
                false,
                cx,
            );
        }
    }

    fn toggle_resolved(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let thread = self.thread.clone();
        let resolved = !thread.is_resolved;
        if !self
            .owner
            .update(cx, |files, cx| files.resolve(&thread, resolved, cx))
            .unwrap_or(false)
        {
            self.finished(Err("This thread is no longer available.".into()), false, cx);
        }
    }
}

impl Render for ThreadView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_reply) {
            let focus = self.reply.read(cx).focus_handle();
            window.focus(&focus, cx);
        }
        let theme = self.window.theme(cx);
        let scale = UiScale::current(cx);
        let secondary = theme.colors.foreground.secondary;
        let id = self.thread.id.clone();
        let count = self.comments.len();
        let people = self.thread.people().join(", ");
        let title = if self.thread.is_resolved {
            format!("Resolved conversation · {people}")
        } else {
            format!(
                "{count} comment{} · {people}",
                if count == 1 { "" } else { "s" }
            )
        };
        let offside = self.thread.line.is_none();
        let accent = if self.thread.is_resolved {
            theme.colors.stroke.default
        } else {
            theme.colors.status.info.border
        };
        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .child(ui::icon(ui::ICON_COMMENT, secondary, 12.0))
            .when(offside, |row| {
                row.child(mono_chip(theme, self.thread.path.clone())).when(
                    self.thread.is_outdated,
                    |row| {
                        row.child(ui::pill(
                            theme,
                            "Outdated",
                            theme.colors.status.warning.foreground,
                        ))
                    },
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(secondary)
                    .child(title),
            )
            .child(
                Button::new(
                    SharedString::from(format!("gh-thread-resolve-{id}")),
                    if self.thread.is_resolved {
                        "Unresolve"
                    } else {
                        "Resolve"
                    },
                )
                .disabled(self.busy)
                .busy(self.busy && !self.reply_open)
                .on_click(theme, cx, |this, _, _, cx| this.toggle_resolved(cx)),
            )
            .child(
                Button::new(
                    SharedString::from(format!("gh-thread-toggle-{id}")),
                    if self.expanded { "Hide" } else { "Show" },
                )
                .on_click(theme, cx, |this, _, _, cx| {
                    this.expanded = !this.expanded;
                    cx.notify();
                }),
            );
        let card = box_style(theme, scale, accent).child(header);
        if !self.expanded {
            return card;
        }
        let hunk = self
            .thread
            .diff_hunk()
            .filter(|_| offside)
            .map(|hunk| hunk_tail(hunk, HUNK_TAIL_LINES))
            .map(|hunk| {
                div()
                    .px_2()
                    .py_1()
                    .rounded(px(theme.radii.row))
                    .bg(theme.hover_overlay())
                    .font_family(UI_MONOSPACE_FONT_FAMILY)
                    .text_color(secondary)
                    .children(
                        hunk.lines()
                            .map(|line| div().whitespace_nowrap().child(line.to_string()))
                            .collect::<Vec<_>>(),
                    )
            });
        let comments = self.comments.iter().enumerate().map(|(index, comment)| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .when(index > 0, |row| {
                    row.pt_2()
                        .border_t_1()
                        .border_color(theme.colors.stroke.subtle)
                })
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .text_color(secondary)
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.colors.foreground.primary)
                                .child(comment.who.clone()),
                        )
                        .child(format!("· {}", ago(&comment.when))),
                )
                .children(comment.view.as_ref().map(MarkdownView::view))
        });
        let card = card
            .children(hunk)
            .children(comments)
            .children(self.error.clone().map(|error| ui::error_text(theme, error)));
        if !self.reply_open {
            return card.child(
                Button::new(
                    SharedString::from(format!("gh-thread-open-reply-{id}")),
                    "Reply…",
                )
                .style(ButtonStyle::Outlined)
                .on_click(theme, cx, |this, _, _, cx| this.open_reply(cx)),
            );
        }
        let empty = self.reply.read(cx).text().trim().is_empty();
        card.child(
            div()
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape"
                        && this.reply.read(cx).text().trim().is_empty()
                    {
                        this.reply_open = false;
                        cx.stop_propagation();
                        cx.notify();
                    }
                }))
                .child(self.reply.clone()),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap_1()
                .child(
                    div()
                        .flex_1()
                        .child(ui::muted(theme, "Ctrl+Enter to reply")),
                )
                .child(
                    Button::new(
                        SharedString::from(format!("gh-thread-cancel-{id}")),
                        "Cancel",
                    )
                    .on_click(theme, cx, |this, _, _, cx| {
                        this.reply_open = false;
                        cx.notify();
                    }),
                )
                .child(
                    Button::new(SharedString::from(format!("gh-thread-reply-{id}")), "Reply")
                        .style(ButtonStyle::Filled)
                        .disabled(self.busy || empty)
                        .busy(self.busy)
                        .on_click(theme, cx, |this, _, _, cx| this.send_reply(cx)),
                ),
        )
    }
}

/// A comment being written on some lines.
pub struct DraftView {
    id: u64,
    window: WindowHost,
    anchor: Anchor,
    input: Entity<TextInput>,
    _input: [Subscription; 2],
    focus_input: bool,
    busy: bool,
    error: Option<SharedString>,
    owner: WeakEntity<FilesView>,
}

impl DraftView {
    fn new(
        id: u64,
        window: WindowHost,
        anchor: Anchor,
        owner: WeakEntity<FilesView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = ui::text_input("Leave a comment", true, cx);
        input.update(cx, |input, cx| {
            input.set_submit_on_secondary_enter(true, cx);
            input.set_scrollable(ScrollHandle::new(), 180.0, cx);
        });
        let events = [
            // Ctrl+Enter adds to the review; with Shift it posts on its own.
            cx.subscribe(&input, |this, _, event: &TextInputSecondarySubmit, cx| {
                if event.shift {
                    this.send_single(cx)
                } else {
                    this.add_to_review(cx)
                }
            }),
            cx.subscribe(&input, |_, _, _: &TextInputChanged, cx| cx.notify()),
        ];
        Self {
            id,
            window,
            anchor,
            input,
            _input: events,
            focus_input: true,
            busy: false,
            error: None,
            owner,
        }
    }

    fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.error = Some(error.into());
        cx.notify();
    }

    fn body(&self, cx: &App) -> Option<String> {
        let body = ui::input_text(&self.input, cx);
        (!body.is_empty()).then_some(body)
    }

    fn cancel(&mut self, cx: &mut Context<Self>) {
        let id = self.id;
        let _ = self.owner.update(cx, |files, cx| files.close_draft(id, cx));
    }

    fn send_single(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(body) = self.body(cx) else {
            return;
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let (id, comment) = (self.id, self.anchor.draft(body));
        if !self
            .owner
            .update(cx, |files, cx| files.send_single(id, comment, cx))
            .unwrap_or(false)
        {
            self.failed(
                "This comment's comparison is no longer available.".into(),
                cx,
            );
        }
    }

    fn add_to_review(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Some(body) = self.body(cx) else {
            return;
        };
        let (id, comment) = (self.id, self.anchor.draft(body));
        let _ = self
            .owner
            .update(cx, |files, cx| files.add_pending(id, comment, cx));
    }
}

impl Render for DraftView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_input) {
            let focus = self.input.read(cx).focus_handle();
            window.focus(&focus, cx);
        }
        let theme = self.window.theme(cx);
        let scale = UiScale::current(cx);
        let id = self.id;
        let empty = self.input.read(cx).text().trim().is_empty();
        box_style(theme, scale, theme.colors.status.info.border)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.body(cx).is_none() {
                    cx.stop_propagation();
                    this.cancel(cx);
                }
            }))
            .child(ui::muted(
                theme,
                format!("Comment on {}", self.anchor.describe()),
            ))
            .child(self.input.clone())
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap_1()
                    .child(div().flex_1().child(ui::muted(
                        theme,
                        "Ctrl+Enter adds to the review · Ctrl+Shift+Enter comments now",
                    )))
                    .child(
                        Button::new(
                            SharedString::from(format!("gh-draft-cancel-{id}")),
                            "Cancel",
                        )
                        .on_click(theme, cx, |this, _, _, cx| this.cancel(cx)),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("gh-draft-single-{id}")),
                            "Add single comment",
                        )
                        .disabled(self.busy || empty)
                        .busy(self.busy)
                        .on_click(theme, cx, |this, _, _, cx| this.send_single(cx)),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("gh-draft-review-{id}")),
                            "Add to review",
                        )
                        .style(ButtonStyle::Filled)
                        .disabled(self.busy || empty)
                        .on_click(theme, cx, |this, _, _, cx| this.add_to_review(cx)),
                    ),
            )
    }
}

/// A comment waiting in the pending review.
pub struct PendingView {
    id: u64,
    window: WindowHost,
    comment: DraftComment,
    body: Option<MarkdownView>,
    owner: WeakEntity<FilesView>,
}

impl PendingView {
    fn new(
        id: u64,
        window: WindowHost,
        comment: DraftComment,
        owner: WeakEntity<FilesView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let body = ui::markdown(&window, &comment.body, cx);
        Self {
            id,
            window,
            comment,
            body,
            owner,
        }
    }
}

impl Render for PendingView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let scale = UiScale::current(cx);
        let id = self.id;
        let lines = match self
            .comment
            .start_line
            .filter(|start| *start < self.comment.line)
        {
            Some(start) => format!("lines {start}–{}", self.comment.line),
            None => format!("line {}", self.comment.line),
        };
        let warning = theme.colors.status.warning.foreground;
        box_style(theme, scale, warning)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_color(warning)
                            .child(format!("Pending review comment on {lines}")),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("gh-pending-remove-{id}")),
                            "Remove",
                        )
                        .on_click(theme, cx, |this, _, _, cx| {
                            let id = this.id;
                            let _ = this
                                .owner
                                .update(cx, |files, cx| files.remove_pending(id, cx));
                        }),
                    ),
            )
            .children(self.body.as_ref().map(MarkdownView::view))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_close_guard_can_be_registered() {
        let _guard: CloseGuard = close_guard();
    }

    #[test]
    fn thread_jumps_wrap_round_in_file_then_line_order() {
        let targets = [(0, 4), (0, 9), (2, 1)];
        assert_eq!(pick_next(&targets, None, true), Some(0));
        assert_eq!(pick_next(&targets, None, false), Some(2));
        assert_eq!(pick_next(&targets, Some((0, 4)), true), Some(1));
        assert_eq!(pick_next(&targets, Some((0, 9)), true), Some(2));
        assert_eq!(pick_next(&targets, Some((2, 1)), true), Some(0));
        assert_eq!(pick_next(&targets, Some((0, 4)), false), Some(2));
        assert_eq!(pick_next(&targets, Some((1, 0)), false), Some(1));
        assert_eq!(pick_next(&[], Some((1, 0)), true), None);
    }

    #[test]
    fn permalinks_name_the_commit_path_and_lines() {
        assert_eq!(
            permalink("https://github.com/octo/repo", "abc", "src/a b.rs", 10, 20).as_deref(),
            Some("https://github.com/octo/repo/blob/abc/src/a%20b.rs#L10-L20")
        );
        assert_eq!(
            permalink("https://github.com/octo/repo", "abc", "README.md", 7, 7).as_deref(),
            Some("https://github.com/octo/repo/blob/abc/README.md#L7")
        );
    }

    #[test]
    fn pending_reviews_round_trip_beside_other_state() {
        let mut state = Map::new();
        state.insert(LIST_WIDTH_KEY.into(), Value::from(300.0));
        let review = SavedReview {
            head: "abc".into(),
            comments: vec![SavedComment {
                path: "src/lib.rs".into(),
                left: false,
                line: 4,
                start_line: Some(2),
                body: "Why?".into(),
            }],
        };
        store_review(&mut state, "github.com/o/r#1", Some(review.clone()));
        store_review(&mut state, "github.com/o/r#2", None);
        assert_eq!(
            saved_review(&state, "github.com/o/r#1"),
            Some(review.clone())
        );
        assert_eq!(state.get(LIST_WIDTH_KEY), Some(&Value::from(300.0)));
        let draft = DraftComment::from(review.comments[0].clone());
        assert_eq!(SavedComment::from(&draft), review.comments[0]);
        store_review(&mut state, "github.com/o/r#1", None);
        assert_eq!(saved_review(&state, "github.com/o/r#1"), None);
    }
}
