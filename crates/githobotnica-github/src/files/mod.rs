//! A pull request's changes in the host's file list and diff pane, with its
//! review threads drawn between the lines they discuss. Clicking a line's
//! gutter, or commenting on a selection, opens a comment box there: it posts
//! a single comment or adds one to the pending review. Pending comments are
//! kept in the workspace until the review is submitted.

mod recovery;
mod threads {
    include!("threads.rs");

    impl DraftView {
        pub(super) fn draft_text<'a>(&self, cx: &'a App) -> &'a str {
            self.input.read(cx).text()
        }
    }

    impl PendingView {
        pub(super) fn unsaved_edit<'a>(&self, cx: &'a App) -> Option<&'a str> {
            let text = self.editor.as_ref()?.read(cx).text();
            (text != self.comment.body).then_some(text)
        }
    }
}

pub use self::threads::{DraftView, PendingView, ThreadView};
use crate::api::{Client, DraftComment, FileViewedState, PullDetail, ReviewThread};
use crate::git::{PullCommits, PullRevision};
use crate::github::{github, spawn_git_work, spawn_work};
use crate::pull_detail::{PullDetailView, shortcut_key};
use crate::remotes::GitHubRemote;
use crate::review_drafts::{self, ReviewKey, update_workspace_state, workspace_state};
use crate::ui;
use gitcomet_core::domain::{CommitId, DiffTarget};
use gitcomet_core::services::ComparisonOptions;
use gitcomet_extension_api::{
    ChangeSource, CloseDecision, CloseGuard, CloseRequest, CloseScope, DiffAnnotation,
    DiffAnnotations, DiffBar, DiffFileNavigation, DiffHostedView, DiffLineRange, DiffLineSide,
    DiffPane, DiffPaneOptions, DiffScrollAnchor, DiffSelectionAction, FileList, FileListFilterChip,
    FileListMarks, FileListVisible, HostedAction, NotificationKind, RepositoryViewContext,
    RowGlyph, RowMark,
};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Badge, BadgeTone, Button, ButtonStyle, ResizeGripAxis, Scrollbar, ScrollbarAxis, SplitDivider,
    inline_icon_button, progress_bar, shortcut_keys_compact,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyWindowHandle, App, ClipboardItem, Context, Div, DragMoveEvent, DragMoveRefresh, Entity,
    FocusHandle, Global, KeyDownEvent, MouseButton, MouseDownEvent, Pixels, ScrollHandle,
    SharedString, Subscription, WeakEntity, Window, div, rgb_to_hsla,
};
use gitcomet_ui_kit::restrict_scroll_to_vertical_axis;
use gitcomet_ui_kit::smooth_scroll::{SmoothScrollAxis, SmoothScrollElement};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// The file list's width beside the diff, in design pixels.
const LIST_WIDTH: f32 = 280.0;
const LIST_MIN_WIDTH: f32 = 200.0;
const LIST_MAX_WIDTH: f32 = 520.0;
const OUTDATED_MAX_HEIGHT: f32 = 360.0;
/// Where this view keeps its workspace state.
const LIST_WIDTH_KEY: &str = "filesListWidth";

/// Where a comment goes: `line` or `start..=line` on one side of `path`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Anchor {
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

    pub(super) fn describe(&self) -> String {
        let side = if self.left { "old" } else { "new" };
        match self.start.filter(|start| *start < self.line) {
            Some(start) => format!("Lines {start}–{} ({side})", self.line),
            None => format!("Line {} ({side})", self.line),
        }
    }

    pub(super) fn draft(&self, body: String) -> DraftComment {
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

/// The thread to jump to from `here`, wrapping around the sorted targets.
fn pick_next<T: Ord>(targets: &[T], here: Option<T>, forward: bool) -> Option<usize> {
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

#[derive(Clone)]
struct ThreadTarget {
    path: PathBuf,
    side: DiffLineSide,
    line: u32,
    id: String,
}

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
    pub(super) context: RepositoryViewContext,
    remote: GitHubRemote,
    pub(super) number: u64,
    pull_id: String,
    changed_files: u64,
    revision: PullRevision,
    pub(super) head_branch: String,
    request: u64,
    session: Option<u64>,
    stage: Stage,
    list: Option<FileList>,
    _list: Option<Subscription>,
    /// Snapshot before any filter chips are installed. Never derive a replacement
    /// chip from its own filtered results.
    all_paths: Vec<PathBuf>,
    bar_position: Option<(usize, usize)>,
    pane: Option<DiffPane>,
    current_path: Option<PathBuf>,
    old_path: Option<PathBuf>,
    /// Where the last thread jump landed, to step on from.
    cursor: Option<ThreadTarget>,
    thread_selection: Option<(ThreadTarget, AnyWindowHandle)>,
    /// A thread jump asked for before the files were listed.
    pending_jump: Option<(bool, AnyWindowHandle)>,
    threads: Vec<ReviewThread>,
    thread_views: HashMap<String, Entity<ThreadView>>,
    /// Open comment boxes, with their ids and anchors so they are never
    /// read while one of them is handling its own click.
    drafts: Vec<(u64, Anchor, Entity<DraftView>)>,
    pending: Vec<(u64, DraftComment, Entity<PendingView>)>,
    review_key: Option<ReviewKey>,
    _reviews: Subscription,
    recovery: String,
    editors: recovery::EditorRecovery,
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
        let github = github(cx);
        let review_key = ReviewKey::new(github.read(cx), &remote.repo, pull.number);
        let changes = review_drafts::changes(cx);
        let reviews = cx.observe(&changes, |this, _, cx| this.sync_pending(cx));
        let mut this = Self {
            context,
            remote,
            number: pull.number,
            pull_id: pull.id.clone(),
            changed_files: pull.changed_files,
            revision: PullRevision::from(pull),
            head_branch: pull.head_ref_name.clone(),
            request: 0,
            session: crate::util::auth_session(github.read(cx)),
            stage: Stage::Fetching,
            list: None,
            _list: None,
            all_paths: Vec::new(),
            bar_position: None,
            pane: None,
            current_path: None,
            old_path: None,
            cursor: None,
            thread_selection: None,
            pending_jump: None,
            threads: Vec::new(),
            thread_views: HashMap::new(),
            drafts: Vec::new(),
            pending: Vec::new(),
            review_key,
            _reviews: reviews,
            recovery: String::new(),
            editors: recovery::EditorRecovery::default(),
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
        self.comparison().map(|commits| commits.head.as_str())
    }

    pub(crate) fn comparison(&self) -> Option<&PullCommits> {
        match &self.stage {
            Stage::Ready(commits) => Some(commits),
            _ => None,
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    /// Comments that would be lost: pending ones, and boxes with text in them.
    fn unsent(&self, cx: &App) -> usize {
        self.pending.len()
            + self.editors.uncopied()
            + self
                .drafts
                .iter()
                .filter(|(_, _, draft)| draft.read(cx).body(cx).is_some())
                .count()
            + self
                .thread_views
                .values()
                .filter(|view| !view.read(cx).reply.read(cx).text().trim().is_empty())
                .count()
    }

    pub fn set_pull(&mut self, pull: &PullDetail, cx: &mut Context<Self>) {
        let revision = PullRevision::from(pull);
        let changed = self.revision.head_oid != revision.head_oid
            || self.revision.base_oid != revision.base_oid;
        if changed {
            self.recover_editors(cx);
        }
        self.revision = revision;
        self.head_branch.clone_from(&pull.head_ref_name);
        self.pull_id = pull.id.clone();
        self.changed_files = pull.changed_files;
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
            self.drafts.clear();
            self.pending.clear();
            self.current_path = None;
            self.old_path = None;
            self.cursor = None;
            self.thread_selection = None;
            self.all_paths.clear();
            self.bar_position = None;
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
        // Keep the pending editors alive while fetching this comparison again.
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
        self.stage = Stage::Ready(commits);
        self.sync_pending(cx);
        self.mark_files(cx);
    }

    fn sync_pending(&mut self, cx: &mut Context<Self>) {
        let window = self.context.window.clone();
        let comparison = self.comparison();
        if comparison.is_none() {
            return;
        }
        let recovery = self
            .review_key
            .as_ref()
            .map_or_else(String::new, |key| key.recover(&window, comparison, cx));
        let comments = self
            .review_key
            .as_ref()
            .zip(comparison)
            .map_or_else(Vec::new, |(key, commits)| key.current(&window, commits, cx));
        if self.recovery != recovery {
            self.recovery = recovery;
            cx.notify();
        }
        if comments.len() == self.pending.len()
            && comments
                .iter()
                .zip(self.pending.iter())
                .all(|(saved, (id, existing, _))| saved.id == *id && saved.comment == *existing)
        {
            return;
        }
        let mut existing: HashMap<_, _> = self
            .pending
            .drain(..)
            .map(|(id, _, view)| (id, view))
            .collect();
        let owner = cx.weak_entity();
        self.pending = comments
            .into_iter()
            .map(|saved| {
                let (id, comment) = (saved.id, saved.comment);
                let view = match existing.remove(&id) {
                    Some(view) => {
                        let updated = comment.clone();
                        view.update(cx, |view, cx| view.set_comment(updated, cx));
                        view
                    }
                    None => cx.new(|cx| {
                        PendingView::new(id, window.clone(), comment.clone(), owner.clone(), cx)
                    }),
                };
                (id, comment, view)
            })
            .collect();
        self.mark_files(cx);
        self.refresh_pane(cx);
        cx.notify();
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

    pub(crate) fn show_outdated(&mut self, target: Option<&str>, cx: &mut Context<Self>) {
        self.outdated_open = true;
        if let Some(target) = target
            && let Some(index) = self.offside().position(|thread| thread.id == target)
            && let Some(view) = self.thread_views.get(target)
        {
            view.update(cx, |view, cx| {
                view.expanded = true;
                cx.notify();
            });
            self.outdated_scroll.scroll_to_top_of_item(index);
        }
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
        if !self.all_paths.is_empty() {
            list.set_filter_chips(
                review_filters(
                    &self.all_paths,
                    &self.viewed,
                    &unresolved,
                    self.marks_revision,
                ),
                cx,
            );
        }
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
        let (Some(path), Some(commits)) = (self.current_path.as_deref(), self.comparison()) else {
            return;
        };
        let (path, commit) = if range.side == DiffLineSide::Old {
            (
                self.old_path.as_deref().unwrap_or(path),
                &commits.merge_base,
            )
        } else {
            (path, &commits.head)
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
        self.old_path = target.old_file_path().map(Path::to_path_buf);
        if self
            .cursor
            .as_ref()
            .is_some_and(|cursor| Some(&cursor.path) != self.current_path.as_ref())
        {
            self.cursor = None;
        }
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
        if let Some(list) = &self.list {
            self.update_position(&list.ordered_paths(cx), cx);
        }
        if self
            .thread_selection
            .as_ref()
            .is_some_and(|(target, _)| Some(&target.path) == self.current_path.as_ref())
            && let Some((target, window)) = self.thread_selection.take()
        {
            self.reveal_target(target, window, cx);
        } else {
            self.refresh_pane(cx);
        }
        cx.notify();
    }

    fn update_position(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let (Some(current), Some(pane)) = (&self.current_path, &self.pane) else {
            return;
        };
        let position = paths
            .iter()
            .position(|path| path == current)
            .map(|index| (index, paths.len()));
        if position != self.bar_position {
            self.bar_position = position;
            let mut bar = DiffBar::new();
            if let Some((index, count)) = position {
                bar = bar.with_position(index, count);
            }
            pane.set_bar(bar, cx);
        }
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
    fn next_unresolved_thread(
        &mut self,
        forward: bool,
        window: AnyWindowHandle,
        cx: &App,
    ) -> Option<(FileList, ThreadTarget)> {
        let list = match (&self.list, &self.stage) {
            (Some(list), Stage::Ready(_)) if !list.is_loading(cx) => list.clone(),
            _ => {
                self.pending_jump = Some((forward, window));
                return None;
            }
        };
        let order: HashMap<PathBuf, usize> = list
            .ordered_paths(cx)
            .into_iter()
            .enumerate()
            .map(|(index, path)| (path, index))
            .collect();
        let mut targets: Vec<_> = self
            .threads
            .iter()
            .filter(|thread| !thread.is_resolved)
            .filter_map(|thread| {
                let line = thread.line?;
                let path = PathBuf::from(&thread.path);
                Some((
                    *order.get(&path)?,
                    line,
                    side_of(thread),
                    thread.id.as_str(),
                    path,
                ))
            })
            .collect();
        targets.sort_unstable_by_key(|(index, line, side, id, _)| (*index, *line, *side, *id));
        let keys: Vec<_> = targets
            .iter()
            .map(|(index, line, side, id, _)| (*index, *line, *side, *id))
            .collect();
        let here = self
            .thread_selection
            .as_ref()
            .map(|(target, _)| target)
            .or(self.cursor.as_ref())
            .and_then(|target| {
                Some((
                    *order.get(&target.path)?,
                    target.line,
                    target.side,
                    target.id.as_str(),
                ))
            })
            .or_else(|| {
                let index = *order.get(self.current_path.as_ref()?)?;
                Some((
                    index,
                    if forward { 0 } else { u32::MAX },
                    DiffLineSide::Old,
                    "",
                ))
            });
        let (_, line, side, id, path) = targets.swap_remove(pick_next(&keys, here, forward)?);
        Some((
            list,
            ThreadTarget {
                path,
                line,
                side,
                id: id.to_owned(),
            },
        ))
    }

    fn reveal_target(
        &mut self,
        target: ThreadTarget,
        window: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) {
        if let Some(view) = self.thread_views.get(&target.id) {
            view.update(cx, |view, cx| {
                view.expanded = true;
                cx.notify();
            });
        }
        let (side, line) = (target.side, target.line);
        self.cursor = Some(target);
        self.refresh_pane(cx);
        if let Some(pane) = self.pane.clone() {
            pane.reveal(side, line, cx);
            cx.defer(move |cx| {
                let _ = window.update(cx, |_, window, cx| pane.focus(window, cx));
            });
        }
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
                let block = DiffHostedView::block(DiffScrollAnchor { side, line }, view.clone());
                if self
                    .cursor
                    .as_ref()
                    .is_some_and(|target| target.id == thread.id)
                {
                    // The host scrolls to the line, so put the chosen thread first at that anchor.
                    views.insert(0, block);
                } else {
                    views.push(block);
                }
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

    pub(super) fn close_draft(&mut self, id: u64, cx: &mut Context<Self>) {
        self.drafts.retain(|(draft, _, _)| *draft != id);
        self.refresh_pane(cx);
    }

    /// Adds a draft to the pending review.
    pub(super) fn add_pending(&mut self, id: u64, comment: DraftComment, cx: &mut Context<Self>) {
        if !self.drafts.iter().any(|(draft, _, _)| *draft == id) || self.client(cx).is_none() {
            return;
        }
        let Some((key, commits)) = self.review_key.as_ref().zip(self.comparison()) else {
            return;
        };
        match key.add(&self.context.window, commits, comment, cx) {
            Ok(()) => self.close_draft(id, cx),
            Err(error) => {
                self.error = Some(format!("Could not keep the pending review: {error}").into())
            }
        }
        cx.notify();
    }

    pub(super) fn update_pending(
        &mut self,
        id: u64,
        body: String,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some((key, commits)) = self.review_key.as_ref().zip(self.comparison()) else {
            return Err("This pending review is no longer available.".into());
        };
        key.update(&self.context.window, commits, id, body, cx)
    }

    pub(super) fn remove_pending(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some((key, commits)) = self.review_key.as_ref().zip(self.comparison()) else {
            return;
        };
        if let Err(error) = key.remove(&self.context.window, commits, &[id], cx) {
            self.error = Some(format!("Could not update the pending review: {error}").into());
            cx.notify();
        }
    }

    /// Posts a draft as a single comment, outside any review.
    pub(super) fn send_single(
        &mut self,
        id: u64,
        comment: DraftComment,
        cx: &mut Context<Self>,
    ) -> bool {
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

    pub(super) fn reply(
        &mut self,
        thread: &ReviewThread,
        body: String,
        cx: &mut Context<Self>,
    ) -> bool {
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

    pub(super) fn resolve(
        &mut self,
        thread: &ReviewThread,
        resolved: bool,
        cx: &mut Context<Self>,
    ) -> bool {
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

    /// Toggle the shown file on GitHub and advance when marking it viewed.
    fn toggle_viewed(&mut self, cx: &mut Context<Self>) {
        let Some(path) = self.current_path.as_deref().map(path_key) else {
            return;
        };
        let Some(client) = self.client(cx) else {
            return;
        };
        if !self.viewing.insert(path.clone()) {
            return;
        }
        let viewed = !self.viewed.contains(&path);
        // Capture the successor before the Unviewed chip drops this path.
        if viewed && let Some((list, next)) = self.neighbour(1, cx) {
            cx.defer(move |cx| {
                list.select_path(&next, cx);
            });
        }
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
                self.toggle_viewed(cx);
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

    fn header(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> Div {
        let offside: Vec<&ReviewThread> = self.offside().collect();
        let open_offside = offside.iter().filter(|thread| !thread.is_resolved).count();
        let unresolved_inline = self
            .threads
            .iter()
            .filter(|thread| !thread.is_resolved && thread.line.is_some())
            .count();
        let pending = self.pending.len();
        let total_files = self.changed_files as usize;
        let viewed_count = self.viewed.len().min(total_files);
        let fraction = if total_files > 0 {
            viewed_count as f32 / total_files as f32
        } else {
            0.0
        };
        let current_key = self.current_path.as_deref().map(path_key);
        let current_viewed = current_key
            .as_ref()
            .is_some_and(|path| self.viewed.contains(path));
        let current_viewing = current_key
            .as_ref()
            .is_some_and(|path| self.viewing.contains(path));
        let secondary = theme.colors.foreground.secondary;
        let outdated_label = match (offside.len(), open_offside) {
            (1, _) => "1 outdated thread".to_string(),
            (total, 0) => format!("{total} outdated threads"),
            (total, open) => format!("{total} outdated threads · {open} unresolved"),
        };
        let view_for_prev = cx.entity();
        let view_for_next = cx.entity();
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.colors.stroke.hairline)
            .text_size(theme.ui_text(TypeScale::CAPTION))
            .text_color(secondary)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().w(scale.px(72.0)).child(progress_bar(
                        theme,
                        scale,
                        fraction,
                        if viewed_count == total_files && total_files > 0 {
                            theme.colors.status.success.foreground
                        } else {
                            theme.colors.accent.solid
                        },
                    )))
                    .child(
                        ui::tabular_div()
                            .flex_none()
                            .child(format!("{viewed_count} / {total_files} viewed")),
                    ),
            )
            .child(
                Button::new(
                    "gh-files-toggle-viewed",
                    if current_viewed {
                        "Viewed"
                    } else {
                        "Mark viewed"
                    },
                )
                .style(if current_viewed {
                    ButtonStyle::Filled
                } else {
                    ButtonStyle::Outlined
                })
                .start_slot(ui::icon(
                    "icons/check.svg",
                    if current_viewed {
                        theme.colors.status.success.foreground
                    } else {
                        secondary
                    },
                    scale.scale_f32(12.0),
                ))
                .disabled(current_key.is_none() || current_viewing)
                .busy(current_viewing)
                .on_click(theme, cx, |this, _, _, cx| this.toggle_viewed(cx))
                .gitcomet_tooltip(theme, "Toggle current file viewed state (V)".into()),
            )
            .child(shortcut_keys_compact("V", secondary, scale))
            .when(unresolved_inline > 0, |row| {
                row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            Badge::new(format!("{unresolved_inline} unresolved"))
                                .tone(BadgeTone::Info)
                                .tabular_nums()
                                .render(theme, scale),
                        )
                        .child(
                            inline_icon_button(
                                "gh-files-prev-thread",
                                theme,
                                scale.px(22.0),
                                "icons/chevron_up.svg",
                                scale.px(13.0),
                                secondary,
                                true,
                            )
                            .on_click(cx.listener(move |_, _, window, cx| {
                                let view = view_for_prev.clone();
                                window.defer(cx, move |window, cx| {
                                    jump_to_thread(&view, false, window, cx)
                                });
                            }))
                            .gitcomet_tooltip(theme, "Previous unresolved thread ([)".into()),
                        )
                        .child(
                            inline_icon_button(
                                "gh-files-next-thread",
                                theme,
                                scale.px(22.0),
                                "icons/chevron_down.svg",
                                scale.px(13.0),
                                secondary,
                                true,
                            )
                            .on_click(cx.listener(move |_, _, window, cx| {
                                let view = view_for_next.clone();
                                window.defer(cx, move |window, cx| {
                                    jump_to_thread(&view, true, window, cx)
                                });
                            }))
                            .gitcomet_tooltip(theme, "Next unresolved thread (])".into()),
                        ),
                )
            })
            .child(div().flex_1())
            .when(!offside.is_empty(), |row| {
                row.child(
                    Button::new("gh-files-outdated", outdated_label)
                        .selected(self.outdated_open)
                        .start_slot(ui::icon(
                            ui::ICON_COMMENT,
                            if open_offside > 0 {
                                theme.colors.status.warning.foreground
                            } else {
                                secondary
                            },
                            scale.scale_f32(12.0),
                        ))
                        .on_click(theme, cx, |this, _, _, cx| {
                            if this.outdated_open {
                                this.outdated_open = false;
                                cx.notify();
                            } else {
                                this.show_outdated(None, cx);
                            }
                        }),
                )
            })
            .when(!self.recovery.is_empty(), |row| {
                row.child(
                    Button::new("gh-files-recover", "Copy previous review drafts").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(this.recovery.clone()));
                        },
                    ),
                )
            })
            .when(pending > 0, |row| {
                row.child(
                    Button::new("gh-files-finish", format!("Finish review ({pending})…"))
                        .style(ButtonStyle::Accent)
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
                .border_color(theme.colors.stroke.hairline)
                .bg(theme.colors.surface.panel)
                .child(SmoothScrollElement::wrap(
                    "gh-files-outdated-smooth",
                    SmoothScrollAxis::Vertical,
                    self.outdated_scroll.clone(),
                    restrict_scroll_to_vertical_axis(
                        div()
                            .id("gh-files-outdated-threads")
                            .max_h(scale.px(OUTDATED_MAX_HEIGHT))
                            .overflow_y_scroll()
                            .track_scroll(&self.outdated_scroll)
                            .py_1()
                            .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                            .children(views),
                    ),
                ))
                .child(
                    Scrollbar::new("gh-files-outdated-scrollbar", self.outdated_scroll.clone())
                        .auto_hide()
                        .render(theme),
                ),
        )
    }

    fn divider(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> impl IntoElement {
        SplitDivider::new(
            "gh-files-resize",
            "gh-files-resize",
            ResizeGripAxis::Vertical,
        )
        .thickness(scale.px(6.0))
        .dragging(self.resizing.is_some())
        .idle_line(Some(theme.colors.stroke.hairline))
        .on_drag_start(cx.listener(|this, event: &MouseDownEvent, _, cx| {
            gitcomet_ui_kit::press_gesture::claim_press(cx);
            this.resizing = Some((event.position.x, this.list_width));
            cx.notify();
        }))
        .on_double_click(cx.listener(|this, _, _, cx| {
            this.resizing = None;
            this.list_width = LIST_WIDTH;
            let window = this.context.window.clone();
            let _ = update_workspace_state(&window, cx, |state| {
                state.insert(
                    LIST_WIDTH_KEY.to_string(),
                    Value::from(f64::from(LIST_WIDTH)),
                );
            });
            cx.notify();
        }))
        .render(theme, scale)
        .on_drag(ListResize, |_, _, _, cx| cx.new(|_| ResizeGhost))
        .drag_move_refresh(DragMoveRefresh::Preview)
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

fn review_filters(
    paths: &[PathBuf],
    viewed: &HashSet<String>,
    unresolved: &BTreeMap<PathBuf, usize>,
    revision: u64,
) -> Vec<FileListFilterChip> {
    let unviewed: BTreeSet<_> = paths
        .iter()
        .filter(|path| !viewed.contains(&path_key(path)))
        .cloned()
        .collect();
    let open: BTreeSet<_> = unresolved.keys().cloned().collect();
    vec![
        FileListFilterChip::visible("Unviewed", FileListVisible::new(revision * 2, unviewed)),
        FileListFilterChip::visible("Unresolved", FileListVisible::new(revision * 2 + 1, open)),
    ]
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
    let paths = list.ordered_paths(cx);
    if files.read(cx).all_paths.is_empty() && !paths.is_empty() {
        files.update(cx, |this, cx| {
            this.all_paths.clone_from(&paths);
            this.mark_files(cx);
        });
    }
    if let Some((forward, window)) = jump {
        files.update(cx, |this, _| this.pending_jump = None);
        if jump_to_thread_in(&files, forward, window, cx) {
            return;
        }
    }
    if current.as_ref().is_some_and(|path| paths.contains(path)) {
        files.update(cx, |this, cx| this.update_position(&paths, cx));
    } else if let Some(first) = paths.first() {
        // The host defers selection callbacks. Leave an in-flight pick alone.
        if (current.is_none() && files.read(cx).thread_selection.is_none())
            || !list
                .selected(cx)
                .is_some_and(|file| paths.contains(&file.path))
        {
            list.select_path(first, cx);
        }
    } else if current.is_some() {
        files.update(cx, |this, cx| {
            this.current_path = None;
            this.old_path = None;
            this.pane = None;
            this.bar_position = None;
            this.thread_selection = None;
            this.cursor = None;
            cx.notify();
        });
    }
}

/// The host selects files asynchronously. Keep the target until its diff is installed.
fn jump_to_thread_in(
    files: &Entity<FilesView>,
    forward: bool,
    window: AnyWindowHandle,
    cx: &mut App,
) -> bool {
    let selection = files.update(cx, |this, cx| {
        let (list, target) = this.next_unresolved_thread(forward, window, cx)?;
        if this.current_path.as_ref() == Some(&target.path) {
            this.thread_selection = None;
            this.reveal_target(target, window, cx);
            return Some(None);
        }
        let path = target.path.clone();
        this.thread_selection = Some((target, window));
        Some(Some((list, path)))
    });
    match selection {
        Some(Some((list, path))) if !list.select_path(&path, cx) => {
            files.update(cx, |this, _| this.thread_selection = None);
            false
        }
        Some(_) => true,
        None => false,
    }
}

pub(crate) fn jump_to_thread(
    files: &Entity<FilesView>,
    forward: bool,
    window: &mut Window,
    cx: &mut App,
) {
    jump_to_thread_in(files, forward, window.window_handle(), cx);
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
            .on_key_down(cx.listener(Self::key_down))
            .children(self.recovery_bar(theme, cx));
        match &self.stage {
            Stage::Fetching => return root.child(ui::empty(theme, "Fetching the pull request…")),
            Stage::Failed(error) => {
                return root.child(ui::error_state(
                    theme,
                    scale,
                    error.clone(),
                    cx.listener(|this, _, _, cx| this.fetch(cx)),
                ));
            }
            Stage::Ready(_) => {}
        }
        let header = self.header(theme, scale, cx);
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
                    .border_color(theme.colors.stroke.hairline)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_chips_follow_viewed_changes_without_losing_other_paths() {
        let paths = [
            PathBuf::from("src/a"),
            PathBuf::from("src/b"),
            PathBuf::from("src/c"),
        ];
        let mut viewed = HashSet::from(["src/a".to_string()]);
        let unresolved = BTreeMap::from([(paths[0].clone(), 2), (paths[2].clone(), 1)]);
        let before = review_filters(&paths, &viewed, &unresolved, 1);
        viewed.insert("src/b".into());
        let after = review_filters(&paths, &viewed, &unresolved, 2);
        let visible = |chips: &[FileListFilterChip], index: usize| {
            let FileListFilterChip::Visible { visible, .. } = &chips[index] else {
                panic!("expected a path filter");
            };
            visible.clone()
        };
        assert_eq!(before[0].label(), after[0].label());
        assert_eq!(before[1].label(), after[1].label());
        assert_ne!(visible(&before, 0).revision, visible(&after, 0).revision);
        assert_eq!(
            *visible(&before, 0).paths,
            BTreeSet::from([paths[1].clone(), paths[2].clone()])
        );
        assert_eq!(
            *visible(&after, 0).paths,
            BTreeSet::from([paths[2].clone()])
        );
        assert_eq!(
            *visible(&after, 1).paths,
            BTreeSet::from([paths[0].clone(), paths[2].clone()])
        );
    }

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
        let same_line = [
            (0, 4, DiffLineSide::Old, "a"),
            (0, 4, DiffLineSide::Old, "b"),
            (0, 4, DiffLineSide::New, "a"),
        ];
        assert_eq!(pick_next(&same_line, Some(same_line[0]), true), Some(1));
        assert_eq!(pick_next(&same_line, Some(same_line[1]), true), Some(2));
        assert_eq!(pick_next(&same_line, Some(same_line[2]), false), Some(1));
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
}
