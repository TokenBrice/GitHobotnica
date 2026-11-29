//! A pull request's changes in the host's file list and diff pane, with its
//! review threads drawn between the lines they discuss. Clicking a line's
//! gutter, or commenting on a selection, opens a comment box there: it posts
//! a single comment or adds one to the pending review.

use crate::api::{Client, DraftComment, ReviewThread, login};
use crate::git::{PullCommits, PullRevision};
use crate::github::{github, spawn_git_work, spawn_work};
use crate::pull_detail::PullDetailView;
use crate::remotes::GitHubRemote;
use crate::ui;
use crate::util::ago;
use gitcomet_core::domain::{CommitId, DiffTarget};
use gitcomet_core::services::ComparisonOptions;
use gitcomet_extension_api::{
    ChangeSource, DiffAnnotation, DiffAnnotations, DiffBar, DiffFileNavigation, DiffHostedView,
    DiffLineSide, DiffPane, DiffPaneOptions, DiffScrollAnchor, DiffSelectionAction, FileList,
    FileListMarks, HostedAction, MarkdownView, RepositoryViewContext, RowGlyph, RowMark,
    WindowHost,
};
use gitcomet_ui_kit::components::{Button, ButtonStyle, TextInput};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    App, Context, Entity, FontWeight, SharedString, WeakEntity, Window, div, px, rgb_to_hsla,
};
use gitcomet_ui_kit::theme::AppTheme;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;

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

enum Stage {
    Fetching,
    Failed(SharedString),
    Ready(PullCommits),
}

pub struct FilesView {
    context: RepositoryViewContext,
    remote: GitHubRemote,
    number: u64,
    revision: PullRevision,
    request: u64,
    session: Option<u64>,
    stage: Stage,
    list: Option<FileList>,
    pane: Option<DiffPane>,
    current_path: Option<PathBuf>,
    threads: Vec<ReviewThread>,
    thread_views: HashMap<String, Entity<ThreadView>>,
    /// Open comment boxes, with their ids and anchors so they are never
    /// read while one of them is handling its own click.
    drafts: Vec<(u64, Anchor, Entity<DraftView>)>,
    pending: Vec<(u64, DraftComment, Entity<PendingView>)>,
    next_id: u64,
    marks_revision: u64,
    owner: WeakEntity<PullDetailView>,
}

impl FilesView {
    pub fn new(
        context: RepositoryViewContext,
        remote: GitHubRemote,
        number: u64,
        revision: PullRevision,
        threads: Vec<ReviewThread>,
        owner: WeakEntity<PullDetailView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self {
            context,
            remote,
            number,
            revision,
            request: 0,
            session: crate::util::auth_session(github(cx).read(cx)),
            stage: Stage::Fetching,
            list: None,
            pane: None,
            current_path: None,
            threads: Vec::new(),
            thread_views: HashMap::new(),
            drafts: Vec::new(),
            pending: Vec::new(),
            next_id: 0,
            marks_revision: 0,
            owner,
        };
        this.set_threads(threads, cx);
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

    pub fn pending_comments(&self) -> Vec<(u64, DraftComment)> {
        self.pending
            .iter()
            .map(|(id, comment, _)| (*id, comment.clone()))
            .collect()
    }

    pub fn clear_pending(&mut self, submitted: &[u64], cx: &mut Context<Self>) {
        self.pending.retain(|(id, _, _)| !submitted.contains(id));
        self.mark_files(cx);
        self.refresh_pane(cx);
        cx.notify();
    }

    pub fn set_pull(
        &mut self,
        revision: PullRevision,
        threads: Vec<ReviewThread>,
        cx: &mut Context<Self>,
    ) {
        let changed = self.revision.head_oid != revision.head_oid
            || self.revision.base_oid != revision.base_oid;
        self.revision = revision;
        if changed {
            // Draft line numbers refer to the previous comparison.
            self.drafts.clear();
            self.pending.clear();
            self.current_path = None;
            self.list = None;
            self.pane = None;
            self.fetch(cx);
        }
        self.set_threads(threads, cx);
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
            }
        }
        self.stage = Stage::Ready(commits);
        self.mark_files(cx);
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

    fn mark_files(&mut self, cx: &mut Context<Self>) {
        let Some(list) = &self.list else {
            return;
        };
        let theme = self.context.window.theme(cx);
        let mark = RowMark::new(rgb_to_hsla(theme.colors.accent.solid))
            .with_glyph(RowGlyph::Icon(ui::ICON_COMMENT.into()));
        let rows: BTreeMap<PathBuf, RowMark> = self
            .threads
            .iter()
            .filter(|thread| !thread.is_resolved)
            .map(|thread| (PathBuf::from(&thread.path), mark.clone()))
            .chain(
                self.pending
                    .iter()
                    .map(|(_, comment, _)| (PathBuf::from(&comment.path), mark.clone())),
            )
            .collect();
        self.marks_revision += 1;
        list.set_marks(FileListMarks::new(self.marks_revision, rows), cx);
    }

    fn pane_options(&self, cx: &mut Context<Self>) -> DiffPaneOptions {
        let view = cx.weak_entity();
        let (gutter, annotation, selection) = (view.clone(), view.clone(), view.clone());
        let (back, ahead) = (view.clone(), view);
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
            ..DiffPaneOptions::default()
        }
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
            let side = if thread.is_left() {
                DiffLineSide::Old
            } else {
                DiffLineSide::New
            };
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
        self.mark_files(cx);
        self.refresh_pane(cx);
        cx.notify();
    }

    fn remove_pending(&mut self, id: u64, cx: &mut Context<Self>) {
        self.pending.retain(|(pending, _, _)| *pending != id);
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
                this.thread_done(
                    &thread_id,
                    result.map(drop).map_err(|error| error.to_string()),
                    true,
                    cx,
                )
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
                this.thread_done(
                    &thread_id,
                    result.map(drop).map_err(|error| error.to_string()),
                    false,
                    cx,
                )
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
            view.update(cx, |view, cx| view.finished(result.clone(), replied, cx));
        }
        if result.is_ok() {
            self.reload_owner(cx);
        }
    }

    fn reload_owner(&self, cx: &mut Context<Self>) {
        if self.client(cx).is_some() {
            let _ = self.owner.update(cx, |detail, cx| detail.reload(false, cx));
        }
    }

    fn outdated(&self) -> usize {
        self.threads
            .iter()
            .filter(|thread| thread.line.is_none() && !thread.is_resolved)
            .count()
    }
}

/// Picks the file `direction` places from the current one, outside the view's
/// update: picking a file calls back into the view.
fn step(view: &WeakEntity<FilesView>, direction: i8, cx: &mut App) {
    if let Ok(Some((list, path))) = view.read_with(cx, |this, cx| this.neighbour(direction, cx)) {
        list.select_path(&path, cx);
    }
}

impl Render for FilesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.context.window.theme(cx);
        let root = div().size_full().flex().flex_col();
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
        let outdated = self.outdated();
        let pending = self.pending.len();
        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .text_size(theme.ui_text(12.0))
            .text_color(theme.colors.foreground.secondary)
            .child(
                div()
                    .flex_1()
                    .child("Click a line number to comment, or select lines and choose Comment."),
            )
            .when(outdated > 0, |row| {
                row.child(format!(
                    "{outdated} outdated thread{}",
                    if outdated == 1 { "" } else { "s" }
                ))
            })
            .when(pending > 0, |row| {
                row.child(
                    div()
                        .text_color(theme.colors.status.warning.foreground)
                        .child(format!("{pending} pending in your review")),
                )
            })
            .child(Button::new("gh-files-reload", "Fetch again").on_click(
                theme,
                cx,
                |this, _, _, cx| this.fetch(cx),
            ));
        let list = match &self.list {
            Some(list) => div().size_full().child(list.view()).into_any_element(),
            None => ui::empty(theme, "The file list could not be created.").into_any_element(),
        };
        let pane = match &self.pane {
            Some(pane) => div().size_full().child(pane.view()).into_any_element(),
            None => ui::empty(theme, "Pick a file").into_any_element(),
        };
        root.child(header).child(
            div()
                .flex_1()
                .min_h_0()
                .flex()
                .child(
                    div()
                        .w(px(260.0))
                        .flex_none()
                        .h_full()
                        .border_r_1()
                        .border_color(theme.colors.stroke.subtle)
                        .child(list),
                )
                .child(div().flex_1().min_w_0().h_full().child(pane)),
        )
    }
}

fn box_style(theme: AppTheme) -> gitcomet_ui_kit::gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .mx_3()
        .my_1()
        .p_2()
        .rounded(px(theme.radii.panel))
        .border_1()
        .border_color(theme.colors.stroke.subtle)
        .bg(theme.colors.surface.raised)
        .text_size(theme.ui_text(12.0))
        .text_color(theme.colors.foreground.primary)
}

/// A review thread between the lines it discusses.
pub struct ThreadView {
    window: WindowHost,
    thread: ReviewThread,
    comments: Vec<(String, String, Option<MarkdownView>)>,
    reply: Entity<TextInput>,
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
        let mut this = Self {
            reply: ui::text_input("Reply", true, cx),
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
            self.comments = thread
                .comments
                .iter()
                .map(|comment| {
                    (
                        login(&comment.author).to_string(),
                        ago(&comment.created_at),
                        ui::markdown(&self.window, &comment.body, cx),
                    )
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
            Ok(()) if replied => ui::set_input(&self.reply, "", cx),
            Ok(()) => {}
            Err(error) => self.error = Some(error.into()),
        }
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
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
        let header = div()
            .flex()
            .items_center()
            .gap_2()
            .child(ui::icon(
                ui::ICON_COMMENT,
                theme.colors.foreground.secondary,
                12.0,
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.colors.foreground.secondary)
                    .child(title),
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
        let card = box_style(theme).child(header);
        if !self.expanded {
            return card;
        }
        let comments = self.comments.iter().map(|(who, when, body)| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .text_size(theme.ui_text(11.0))
                        .text_color(theme.colors.foreground.secondary)
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.colors.foreground.primary)
                                .child(who.clone()),
                        )
                        .child(format!("· {when}")),
                )
                .children(body.as_ref().map(MarkdownView::view))
        });
        card.children(comments)
            .child(self.reply.clone())
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_1()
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
                        .on_click(theme, cx, |this, _, _, cx| this.toggle_resolved(cx)),
                    )
                    .child(
                        Button::new(SharedString::from(format!("gh-thread-reply-{id}")), "Reply")
                            .style(ButtonStyle::Filled)
                            .disabled(self.busy)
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
        Self {
            id,
            window,
            anchor,
            input: ui::text_input("Leave a comment", true, cx),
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
}

impl Render for DraftView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let id = self.id;
        box_style(theme)
            .child(ui::muted(
                theme,
                format!("Comment on {}", self.anchor.describe()),
            ))
            .child(self.input.clone())
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_1()
                    .child(
                        Button::new(
                            SharedString::from(format!("gh-draft-cancel-{id}")),
                            "Cancel",
                        )
                        .on_click(theme, cx, |this, _, _, cx| {
                            let id = this.id;
                            let _ = this.owner.update(cx, |files, cx| files.close_draft(id, cx));
                        }),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("gh-draft-single-{id}")),
                            "Add single comment",
                        )
                        .disabled(self.busy)
                        .on_click(theme, cx, |this, _, _, cx| {
                            if this.busy {
                                return;
                            }
                            let Some(body) = this.body(cx) else {
                                return;
                            };
                            this.busy = true;
                            this.error = None;
                            cx.notify();
                            let (id, comment) = (this.id, this.anchor.draft(body));
                            if !this
                                .owner
                                .update(cx, |files, cx| files.send_single(id, comment, cx))
                                .unwrap_or(false)
                            {
                                this.failed(
                                    "This comment's comparison is no longer available.".into(),
                                    cx,
                                );
                            }
                        }),
                    )
                    .child(
                        Button::new(
                            SharedString::from(format!("gh-draft-review-{id}")),
                            "Add to review",
                        )
                        .style(ButtonStyle::Filled)
                        .disabled(self.busy)
                        .on_click(theme, cx, |this, _, _, cx| {
                            if this.busy {
                                return;
                            }
                            let Some(body) = this.body(cx) else {
                                return;
                            };
                            let (id, comment) = (this.id, this.anchor.draft(body));
                            let _ = this
                                .owner
                                .update(cx, |files, cx| files.add_pending(id, comment, cx));
                        }),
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
        let id = self.id;
        let lines = match self
            .comment
            .start_line
            .filter(|start| *start < self.comment.line)
        {
            Some(start) => format!("lines {start}–{}", self.comment.line),
            None => format!("line {}", self.comment.line),
        };
        box_style(theme)
            .border_color(theme.colors.status.warning.foreground)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_color(theme.colors.status.warning.foreground)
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
