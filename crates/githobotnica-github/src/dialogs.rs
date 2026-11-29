//! Merging, submitting a review, opening a pull request, and filing an issue.
//!
//! Every dialog draws one footer of its own, `[Cancel] … [Primary]`, under a
//! body that scrolls, opens on its first field, and submits with Ctrl+Enter.
//! Work it starts runs on the shared account, so dismissing the dialog while
//! it runs still ends in a toast and a refresh.

use crate::api::{
    ApiError, CheckOutcome, Merge, MergeMethod, NewPull, PullDetail, RepoRef, ReviewEvent,
};
use crate::files::FilesView;
use crate::git::{PullCommits, PullRevision};
use crate::github::{GitHub, IoPool, github, spawn_git_then_api, spawn_git_work};
use crate::pull_detail::{PullDetailView, mono_chip};
use crate::remotes::{GitHubRemote, github_remotes};
use crate::review_drafts::{self, ReviewChanges, ReviewKey, SavedComment};
use crate::router::{self, Open};
use crate::ui;
use crate::util::auth_session;
use gitcomet_extension_api::{
    DialogHandle, DialogOptions, HostedAction, NotificationKind, RefMenuContext, RefMenuTarget,
    RepositoryHandle, WindowHost,
};
use gitcomet_state::model::AppState;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, Scrollbar, ScrollbarAxis, Segment, SegmentedControl, TextInput,
    TextInputSecondarySubmit,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    App, ClipboardItem, Context, Div, Entity, FocusHandle, FontWeight, ScrollHandle, SharedString,
    Subscription, WeakEntity, Window, div, px,
};
use gitcomet_ui_kit::restrict_scroll_to_vertical_axis;
use gitcomet_ui_kit::theme::{AppTheme, StatusColorSet};
use gitcomet_ui_kit::ui_scale::UiScale;
use std::cell::RefCell;
use std::rc::Rc;

/// Holds a dialog's handle so the dialog can close itself.
type CloseSlot = Rc<RefCell<Option<DialogHandle>>>;

/// The tallest a dialog's body grows before it scrolls, in design pixels.
const BODY_MAX_HEIGHT: f32 = 520.0;
/// The tallest a description field grows before it scrolls.
const FIELD_MAX_HEIGHT: f32 = 180.0;

trait Dialog: Render {
    /// The field the dialog opens on.
    fn initial_focus(&self, cx: &App) -> Option<FocusHandle>;
}

fn open<V: Dialog>(
    window: &WindowHost,
    title: &str,
    build: impl FnOnce(CloseSlot, &mut Context<V>) -> V + 'static,
    cx: &mut App,
) {
    let slot: CloseSlot = Rc::default();
    let inner = slot.clone();
    match window.open_dialog_with_options(
        DialogOptions::new(title.to_string()).with_custom_footer(true),
        move |window, cx| {
            let view = cx.new(|cx| build(inner, cx));
            if let Some(focus) = view.read(cx).initial_focus(cx) {
                // After the host has put the dialog up and taken focus for it.
                window.defer(cx, move |window, cx| window.focus(&focus, cx));
            }
            view.into()
        },
        cx,
    ) {
        Ok(handle) => *slot.borrow_mut() = Some(handle),
        Err(error) => {
            let _ = window.report_error(error.to_string(), Vec::new(), cx);
        }
    }
}

fn close(slot: &CloseSlot, cx: &mut App) {
    let handle = slot.borrow_mut().take();
    if let Some(handle) = handle {
        handle.close(cx);
    }
}

/// A field that submits its dialog with Ctrl+Enter and, when it takes
/// several lines, scrolls inside its border.
fn submitting_input<V: 'static>(
    placeholder: &str,
    multiline: bool,
    submit: impl Fn(&mut V, &mut Context<V>) + 'static,
    subscriptions: &mut Vec<Subscription>,
    cx: &mut Context<V>,
) -> Entity<TextInput> {
    let input = ui::text_input(placeholder, multiline, cx);
    input.update(cx, |input, cx| {
        input.set_submit_on_secondary_enter(true, cx);
        if multiline {
            input.set_scrollable(ScrollHandle::new(), FIELD_MAX_HEIGHT, cx);
        }
    });
    subscriptions.push(
        cx.subscribe(&input, move |this, _, _: &TextInputSecondarySubmit, cx| {
            submit(this, cx)
        }),
    );
    input
}

/// Runs the mutation and its completion even after the dialog closes.
pub(crate) fn spawn_detached<R: Send + 'static>(
    cx: &App,
    work: impl FnOnce() -> R + Send + 'static,
    done: impl FnOnce(R, &mut App) + 'static,
) {
    cx.spawn(async move |cx| {
        let result = IoPool::Api.run(cx.background_executor(), work).await;
        cx.update(|cx| done(result, cx));
    })
    .detach();
}

/// A dialog's scrolling body above its one footer.
fn frame(
    theme: AppTheme,
    scale: UiScale,
    scroll: &ScrollHandle,
    body: Div,
    footer: impl IntoElement,
) -> Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .text_size(theme.ui_text(TypeScale::BODY_SM))
        .text_color(theme.colors.foreground.primary)
        .child(
            div()
                .relative()
                .child(restrict_scroll_to_vertical_axis(
                    div()
                        .id("gh-dialog-body")
                        .max_h(scale.px(BODY_MAX_HEIGHT))
                        .overflow_y_scroll()
                        .track_scroll(scroll)
                        .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                        .child(body.flex().flex_col().gap_3().py_2()),
                ))
                .child(Scrollbar::new("gh-dialog-scrollbar", scroll.clone()).render(theme)),
        )
        .child(footer)
}

/// `[Cancel] … [primary]`.
fn footer(theme: AppTheme, cancel: impl IntoElement, primary: impl IntoElement) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .mt_1()
        .pt_2()
        .pb_1()
        .border_t_1()
        .border_color(theme.colors.stroke.default)
        .child(cancel)
        .child(div().flex_1())
        .child(primary)
}

fn cancel_button<V: 'static>(
    theme: AppTheme,
    cx: &mut Context<V>,
    slot: impl Fn(&V) -> &CloseSlot + 'static,
) -> impl IntoElement {
    Button::new("gh-dialog-cancel", "Cancel").on_click(theme, cx, move |this, _, _, cx| {
        let slot = slot(this).clone();
        close(&slot, cx);
    })
}

/// A notice in a status colour: a blocker or a warning.
fn banner(
    theme: AppTheme,
    scale: UiScale,
    tone: StatusColorSet,
    text: impl Into<SharedString>,
) -> Div {
    div()
        .flex()
        .items_start()
        .gap_2()
        .px_2()
        .py_1p5()
        .rounded(px(theme.radii.row))
        .border_1()
        .border_color(tone.border)
        .bg(tone.background)
        .text_color(tone.foreground)
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .child(ui::icon(
            "icons/warning.svg",
            tone.foreground,
            scale.scale_f32(13.0),
        ))
        .child(div().flex_1().min_w_0().child(text.into()))
}

// Merge ----------------------------------------------------------------------

/// What stands in the way of a merge, or should give pause before one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct MergeChecks {
    conflicting: bool,
    failing: usize,
    running: usize,
    changes_requested: bool,
    unresolved: usize,
}

impl MergeChecks {
    fn of(pull: &PullDetail) -> Self {
        let mut checks = Self {
            conflicting: pull.mergeable == "CONFLICTING",
            changes_requested: pull.review_decision.as_deref() == Some("CHANGES_REQUESTED"),
            unresolved: pull
                .review_threads
                .iter()
                .filter(|thread| !thread.is_resolved)
                .count(),
            ..Self::default()
        };
        if let Some(rollup) = pull.checks() {
            for check in rollup.contexts.iter() {
                match check.outcome() {
                    CheckOutcome::Failed => checks.failing += 1,
                    CheckOutcome::Pending => checks.running += 1,
                    _ => {}
                }
            }
        }
        checks
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

pub fn open_merge(
    window: &WindowHost,
    repo: RepoRef,
    methods: Vec<MergeMethod>,
    pull: &PullDetail,
    owner: WeakEntity<PullDetailView>,
    cx: &mut App,
) {
    if methods.is_empty() {
        let _ = window.report_error("This repository allows no merge method.", Vec::new(), cx);
        return;
    }
    let host = window.clone();
    let number = pull.number;
    let head = pull.head_ref_oid.clone();
    let title = format!("{} (#{number})", pull.title);
    let head_label = match (&pull.head_repository_owner, pull.is_cross_repository) {
        (Some(owner), true) => format!("{}:{}", owner.login, pull.head_ref_name),
        _ => pull.head_ref_name.clone(),
    };
    let base = pull.base_ref_name.clone();
    let checks = MergeChecks::of(pull);
    open(
        window,
        &format!("Merge pull request #{number}"),
        move |close, cx: &mut Context<MergeDialog>| {
            let mut subscriptions = Vec::new();
            let title_input = submitting_input(
                "Commit title",
                false,
                MergeDialog::merge,
                &mut subscriptions,
                cx,
            );
            ui::set_input(&title_input, title, cx);
            let message = submitting_input(
                "Commit message (optional)",
                true,
                MergeDialog::merge,
                &mut subscriptions,
                cx,
            );
            MergeDialog {
                method: if methods.contains(&MergeMethod::Squash) {
                    MergeMethod::Squash
                } else {
                    methods[0]
                },
                methods,
                title: title_input,
                message,
                _inputs: subscriptions,
                window: host,
                session: auth_session(github(cx).read(cx)),
                github: github(cx),
                repo,
                number,
                head,
                head_label,
                base,
                checks,
                scroll: ScrollHandle::new(),
                busy: false,
                error: None,
                owner,
                close,
            }
        },
        cx,
    );
}

pub struct MergeDialog {
    window: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    repo: RepoRef,
    number: u64,
    head: String,
    head_label: String,
    base: String,
    checks: MergeChecks,
    methods: Vec<MergeMethod>,
    method: MergeMethod,
    title: Entity<TextInput>,
    message: Entity<TextInput>,
    _inputs: Vec<Subscription>,
    scroll: ScrollHandle,
    busy: bool,
    error: Option<SharedString>,
    owner: WeakEntity<PullDetailView>,
    close: CloseSlot,
}

impl Dialog for MergeDialog {
    fn initial_focus(&self, cx: &App) -> Option<FocusHandle> {
        (self.method != MergeMethod::Rebase).then(|| self.title.read(cx).focus_handle())
    }
}

impl MergeDialog {
    fn merge(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.checks.conflicting {
            return;
        }
        if self.session != auth_session(self.github.read(cx)) {
            self.error = Some("The GitHub account changed. Reopen this dialog to continue.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        let merge = Merge {
            method: self.method,
            title: ui::input_text(&self.title, cx),
            message: ui::input_text(&self.message, cx),
            head_sha: self.head.clone(),
        };
        let repo = self.repo.clone();
        let number = self.number;
        self.busy = true;
        self.error = None;
        cx.notify();
        let (window, owner, session) = (self.window.clone(), self.owner.clone(), self.session);
        let (github, dialog) = (self.github.clone(), cx.weak_entity());
        spawn_detached(
            cx,
            move || client.merge_pull(&repo, number, &merge),
            move |result, cx| {
                if session != auth_session(github.read(cx)) {
                    if let Some(dialog) = dialog.upgrade() {
                        let slot = dialog.read(cx).close.clone();
                        close(&slot, cx);
                    }
                    return;
                }
                match result {
                    Ok(()) => {
                        let _ = window.toast(
                            NotificationKind::Success,
                            format!("Merged pull request #{number}"),
                            Vec::new(),
                            cx,
                        );
                        let _ = owner.update(cx, |detail, cx| detail.reload(true, cx));
                        if let Some(dialog) = dialog.upgrade() {
                            let slot = dialog.read(cx).close.clone();
                            close(&slot, cx);
                        }
                    }
                    Err(error) => {
                        let shown = dialog.update(cx, |this, cx| {
                            this.busy = false;
                            this.error = Some(error.to_string().into());
                            cx.notify();
                        });
                        if shown.is_err() {
                            let _ = window.report_error(error.to_string(), Vec::new(), cx);
                        }
                    }
                }
            },
        );
    }
}

impl Render for MergeDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let scale = UiScale::current(cx);
        let status = theme.colors.status;
        let checks = &self.checks;
        let short = self.head.get(..7).unwrap_or(&self.head).to_string();
        let target = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .text_color(theme.colors.foreground.secondary)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.colors.foreground.primary)
                    .child(self.repo.slug()),
            )
            .child(mono_chip(theme, self.head_label.clone()))
            .child("→")
            .child(mono_chip(theme, self.base.clone()))
            .child("at")
            .child(mono_chip(theme, short));
        let mut banners = Vec::new();
        if checks.conflicting {
            banners.push(banner(
                theme,
                scale,
                status.danger,
                format!(
                    "This branch has conflicts with {}. Resolve them before merging.",
                    self.base
                ),
            ));
        }
        if checks.failing > 0 {
            banners.push(banner(
                theme,
                scale,
                status.danger,
                format!(
                    "{} failing.",
                    plural(checks.failing, "check is", "checks are")
                ),
            ));
        }
        if checks.running > 0 {
            banners.push(banner(
                theme,
                scale,
                status.warning,
                format!(
                    "{} still running.",
                    plural(checks.running, "check is", "checks are")
                ),
            ));
        }
        if checks.changes_requested {
            banners.push(banner(
                theme,
                scale,
                status.warning,
                "A reviewer requested changes.",
            ));
        }
        if checks.unresolved > 0 {
            banners.push(banner(
                theme,
                scale,
                status.warning,
                format!(
                    "{} unresolved.",
                    plural(checks.unresolved, "review thread is", "review threads are")
                ),
            ));
        }
        let mut methods = SegmentedControl::new("gh-merge-method");
        for method in &self.methods {
            methods = methods.segment(
                Segment::new(
                    SharedString::from(format!("gh-merge-method-{method:?}")),
                    method.label(),
                )
                .selected(*method == self.method)
                .disabled(self.busy),
            );
        }
        let methods = methods.render(theme, scale, cx, |this, index, window, cx| {
            if this.busy {
                return;
            }
            if let Some(method) = this.methods.get(index) {
                this.method = *method;
                if *method == MergeMethod::Rebase
                    && (this.title.read(cx).focus_handle().is_focused(window)
                        || this.message.read(cx).focus_handle().is_focused(window))
                {
                    window.blur(cx);
                }
                cx.notify();
            }
        });
        let body = div()
            .child(target)
            .children(banners)
            .child(div().flex().child(methods))
            .when(self.method != MergeMethod::Rebase, |column| {
                column
                    .child(ui::field(theme, "Commit title", &self.title))
                    .child(ui::field(theme, "Commit message", &self.message))
            })
            .children(self.error.clone().map(|error| ui::error_text(theme, error)));
        let confirm = Button::new("gh-merge-confirm", "Confirm merge")
            .style(ButtonStyle::Filled)
            .disabled(self.busy || checks.conflicting)
            .busy(self.busy)
            .on_click(theme, cx, |this, _, _, cx| this.merge(cx));
        let cancel = cancel_button(theme, cx, |this: &Self| &this.close);
        frame(
            theme,
            scale,
            &self.scroll,
            body,
            footer(theme, cancel, confirm),
        )
    }
}

// Review ---------------------------------------------------------------------

const VERDICTS: [(ReviewEvent, &str); 3] = [
    (ReviewEvent::Comment, "Comment"),
    (ReviewEvent::Approve, "Approve"),
    (ReviewEvent::RequestChanges, "Request changes"),
];

/// GitHub takes an approval on its own; a comment or a change request needs
/// words, in the body or on lines.
fn review_needs_words(event: ReviewEvent, body: &str, pending: usize) -> bool {
    event != ReviewEvent::Approve && body.trim().is_empty() && pending == 0
}

pub fn open_review(
    window: &WindowHost,
    repo: RepoRef,
    number: u64,
    revision: PullRevision,
    files: Entity<FilesView>,
    owner: WeakEntity<PullDetailView>,
    cx: &mut App,
) {
    let host = window.clone();
    let github = github(cx);
    let session = auth_session(github.read(cx));
    let Some(key) = ReviewKey::new(github.read(cx), &repo, number) else {
        return;
    };
    open(
        window,
        &format!("Review pull request #{number}"),
        move |close, cx: &mut Context<ReviewDialog>| {
            let mut subscriptions = Vec::new();
            let body = submitting_input(
                "Leave a comment",
                true,
                ReviewDialog::submit,
                &mut subscriptions,
                cx,
            );
            subscriptions.push(
                cx.subscribe(&body, |_, _, _: &gitcomet_ui_kit::TextInputChanged, cx| {
                    cx.notify()
                }),
            );
            let changes = review_drafts::changes(cx);
            subscriptions.push(cx.observe(&changes, |_, _, cx| cx.notify()));
            subscriptions.push(cx.observe(&files, |_, _, cx| cx.notify()));
            subscriptions.push(cx.observe(&github, |_, _, cx| cx.notify()));
            ReviewDialog {
                body,
                _inputs: subscriptions,
                verdict: ReviewEvent::Comment,
                window: host,
                session,
                github,
                repo,
                number,
                revision,
                files: files.downgrade(),
                key,
                changes,
                scroll: ScrollHandle::new(),
                error: None,
                owner,
                close,
            }
        },
        cx,
    );
}

pub struct ReviewDialog {
    window: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    repo: RepoRef,
    number: u64,
    revision: PullRevision,
    files: WeakEntity<FilesView>,
    key: ReviewKey,
    changes: Entity<ReviewChanges>,
    body: Entity<TextInput>,
    _inputs: Vec<Subscription>,
    verdict: ReviewEvent,
    scroll: ScrollHandle,
    error: Option<SharedString>,
    owner: WeakEntity<PullDetailView>,
    close: CloseSlot,
}

impl Dialog for ReviewDialog {
    fn initial_focus(&self, cx: &App) -> Option<FocusHandle> {
        Some(self.body.read(cx).focus_handle())
    }
}

impl ReviewDialog {
    fn comparison(&self, cx: &App) -> Option<PullCommits> {
        self.files.upgrade()?.read(cx).comparison().cloned()
    }

    fn pending(&self, comparison: Option<&PullCommits>, cx: &App) -> Vec<SavedComment> {
        comparison.map_or_else(Vec::new, |commits| {
            self.key.current(&self.window, commits, cx)
        })
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.key.submitting(self.changes.read(cx)) {
            return;
        }
        if self.session != auth_session(self.github.read(cx)) {
            self.error = Some("The GitHub account changed. Reopen this dialog to continue.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        if self
            .owner
            .upgrade()
            .is_none_or(|owner| !owner.read(cx).review_is_current(&self.revision, cx))
        {
            self.error = Some("The pull request changed. Reopen the review to submit it.".into());
            cx.notify();
            return;
        }
        let event = self.verdict;
        let body = ui::input_text(&self.body, cx);
        let comparison = self.comparison(cx);
        if comparison.is_none() && self.key.has_drafts(&self.window, cx) {
            self.error = Some("Load the current comparison in Files changed before submitting saved line comments.".into());
            cx.notify();
            return;
        }
        let comments = self.pending(comparison.as_ref(), cx);
        if review_needs_words(event, &body, comments.len()) {
            self.error = Some("Write a comment, or add comments in Files changed first.".into());
            cx.notify();
            return;
        }
        let (submitted, comments): (Vec<_>, Vec<_>) = comments
            .into_iter()
            .map(|saved| (saved.id, saved.comment))
            .unzip();
        let repo = self.repo.clone();
        let (number, revision) = (self.number, self.revision.clone());
        self.key.set_submitting(true, cx);
        self.error = None;
        cx.notify();
        let (window, owner, key, session) = (
            self.window.clone(),
            self.owner.clone(),
            self.key.clone(),
            self.session,
        );
        let (github, dialog) = (self.github.clone(), cx.weak_entity());
        spawn_detached(
            cx,
            move || {
                if !comments.is_empty() && client.pull_revision(&repo, number)? != revision {
                    return Err(ApiError("The pull request changed. Refresh it and reopen the review to submit saved line comments.".into()));
                }
                client.submit_review(&repo, number, &revision.head_oid, event, &body, &comments)
            },
            move |result, cx| {
                key.set_submitting(false, cx);
                if result.is_ok()
                    && let Some(commits) = comparison
                    && let Err(error) = key.remove(&window, &commits, &submitted, cx)
                {
                    let _ = window.report_error(
                        format!(
                            "Review submitted. Could not clear the saved line comments: {error}"
                        ),
                        Vec::new(),
                        cx,
                    );
                }
                let slot = dialog.upgrade().map(|dialog| dialog.read(cx).close.clone());
                if session != auth_session(github.read(cx)) {
                    if let Some(slot) = slot {
                        close(&slot, cx);
                    }
                    return;
                }
                match result {
                    Ok(()) => {
                        let _ = owner.update(cx, |detail, cx| detail.reviewed(cx));
                        if let Some(slot) = slot {
                            close(&slot, cx);
                        }
                    }
                    Err(error) => {
                        let shown = dialog.update(cx, |this, cx| {
                            this.error = Some(error.to_string().into());
                            cx.notify();
                        });
                        if shown.is_err() {
                            let _ = window.report_error(error.to_string(), Vec::new(), cx);
                        }
                    }
                }
            },
        );
    }
}

impl Render for ReviewDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let scale = UiScale::current(cx);
        let account_changed = self.session != auth_session(self.github.read(cx));
        let (pending, needs_comparison, recovery) = if account_changed {
            (0, false, String::new())
        } else {
            let comparison = self.comparison(cx);
            (
                self.pending(comparison.as_ref(), cx).len(),
                comparison.is_none() && self.key.has_drafts(&self.window, cx),
                self.key.recover(&self.window, comparison.as_ref(), cx),
            )
        };
        let busy = self.key.submitting(self.changes.read(cx));
        let note = match pending {
            _ if account_changed => {
                "The GitHub account changed. Reopen this dialog to continue.".to_string()
            }
            _ if needs_comparison => {
                "Saved line comments need the current comparison. Load it in Files changed."
                    .to_string()
            }
            0 => "No line comments yet: add them from Files changed.".to_string(),
            1 => "1 line comment will be submitted with this review.".to_string(),
            n => format!("{n} line comments will be submitted with this review."),
        };
        let mut verdicts = SegmentedControl::new("gh-review-verdict");
        for (index, (event, label)) in VERDICTS.into_iter().enumerate() {
            verdicts = verdicts.segment(
                Segment::new(
                    SharedString::from(format!("gh-review-verdict-{index}")),
                    label,
                )
                .selected(event == self.verdict)
                .disabled(busy),
            );
        }
        let verdicts = verdicts.render(theme, scale, cx, |this, index, _, cx| {
            if this.key.submitting(this.changes.read(cx)) {
                return;
            }
            this.verdict = VERDICTS[index].0;
            this.error = None;
            cx.notify();
        });
        let blocked = review_needs_words(self.verdict, self.body.read(cx).text(), pending);
        let body = div()
            .child(div().flex().child(verdicts))
            .child(self.body.clone())
            .child(ui::muted(theme, note))
            .when(!recovery.is_empty(), |body| {
                body.child(
                    Button::new("gh-review-recover", "Copy previous review drafts").on_click(
                        theme,
                        cx,
                        move |this, _, _, cx| {
                            if this.session == auth_session(this.github.read(cx)) {
                                cx.write_to_clipboard(ClipboardItem::new_string(recovery.clone()));
                            }
                        },
                    ),
                )
            })
            .children(self.error.clone().map(|error| ui::error_text(theme, error)));
        let submit = Button::new("gh-review-submit", "Submit review")
            .style(if self.verdict == ReviewEvent::RequestChanges {
                ButtonStyle::Danger
            } else {
                ButtonStyle::Filled
            })
            .disabled(busy || blocked || needs_comparison || account_changed)
            .busy(busy)
            .on_click(theme, cx, |this, _, _, cx| this.submit(cx));
        let cancel = cancel_button(theme, cx, |this: &Self| &this.close);
        frame(
            theme,
            scale,
            &self.scroll,
            body,
            footer(theme, cancel, submit),
        )
    }
}

// Create a pull request ------------------------------------------------------

/// The branch a pull request is opened from.
#[derive(Clone, Debug)]
struct Head {
    /// The local branch, pushed first when `needs_push`.
    local: Option<String>,
    /// Its name on the remote.
    branch: String,
    /// The remote it is on, if it is on one already.
    remote: Option<String>,
    needs_push: bool,
}

fn local_head(state: &AppState, repository: &RepositoryHandle, name: &str) -> Head {
    let branch = state
        .repos
        .iter()
        .find(|repo| repo.id == repository.repo_id())
        .and_then(|repo| repo.branches.ready())
        .and_then(|branches| branches.iter().find(|branch| branch.name == name).cloned());
    let upstream = branch.as_ref().and_then(|branch| branch.upstream.clone());
    let ahead = branch
        .as_ref()
        .and_then(|branch| branch.divergence)
        .is_some_and(|divergence| divergence.ahead > 0);
    Head {
        local: Some(name.to_string()),
        branch: upstream
            .as_ref()
            .map_or_else(|| name.to_string(), |upstream| upstream.branch.clone()),
        needs_push: upstream.is_none() || ahead,
        remote: upstream.map(|upstream| upstream.remote),
    }
}

/// Opens the dialog for the repository's current branch.
pub fn create_pull_for_head(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let Ok(state) = window.state(cx) else {
        return;
    };
    let branch = state
        .repos
        .iter()
        .find(|repo| repo.id == repository.repo_id())
        .and_then(|repo| repo.head_branch.ready().cloned());
    match branch {
        Some(branch) if !branch.is_empty() && branch != "HEAD" => {
            let head = local_head(&state, repository, &branch);
            create_pull(window, repository, &state, head, cx);
        }
        _ => {
            let _ = window.report_error(
                "Check out a branch to open a pull request from it.",
                Vec::new(),
                cx,
            );
        }
    }
}

/// Opens the dialog for the branch a branch menu was opened on.
pub fn create_pull_from_ref(context: &RefMenuContext, cx: &mut App) {
    let Ok(state) = context.window.state(cx) else {
        return;
    };
    let head = match &context.target {
        RefMenuTarget::LocalBranch { name } => local_head(&state, &context.repository, name),
        RefMenuTarget::RemoteBranch { remote, branch } => Head {
            local: None,
            branch: branch.clone(),
            remote: Some(remote.clone()),
            needs_push: false,
        },
        _ => return,
    };
    create_pull(&context.window, &context.repository, &state, head, cx);
}

fn create_pull(
    window: &WindowHost,
    repository: &RepositoryHandle,
    state: &AppState,
    head: Head,
    cx: &mut App,
) {
    let remotes = github_remotes(state, repository.repo_id());
    if remotes.is_empty() {
        let _ = window.report_error(
            "This repository has no remote on github.com.",
            Vec::new(),
            cx,
        );
        return;
    }
    // Where the branch goes: its upstream if that is on GitHub, else origin.
    let head_remote = head
        .remote
        .as_ref()
        .and_then(|name| remotes.iter().find(|remote| &remote.remote == name))
        .or_else(|| remotes.iter().find(|remote| remote.remote == "origin"))
        .unwrap_or(&remotes[0])
        .clone();
    // Where it merges: upstream for a fork, else the same repository.
    let targets: Vec<GitHubRemote> = remotes.iter().fold(Vec::new(), |mut targets, remote| {
        if !targets
            .iter()
            .any(|target: &GitHubRemote| target.repo == remote.repo)
        {
            targets.push(remote.clone());
        }
        targets
    });
    let target = targets
        .iter()
        .position(|remote| remote.remote == "upstream")
        .or_else(|| {
            targets
                .iter()
                .position(|remote| remote.repo == head_remote.repo)
        })
        .unwrap_or(0);
    let host = window.clone();
    let repository = repository.clone();
    open(
        window,
        "Open a pull request",
        move |close, cx: &mut Context<CreatePullDialog>| {
            let mut subscriptions = Vec::new();
            let base = submitting_input(
                "Base branch",
                false,
                CreatePullDialog::create,
                &mut subscriptions,
                cx,
            );
            let title = submitting_input(
                "Title",
                false,
                CreatePullDialog::create,
                &mut subscriptions,
                cx,
            );
            let body = submitting_input(
                "Description",
                true,
                CreatePullDialog::create,
                &mut subscriptions,
                cx,
            );
            let mut dialog = CreatePullDialog {
                base,
                title,
                body,
                _inputs: subscriptions,
                window: host,
                session: auth_session(github(cx).read(cx)),
                github: github(cx),
                repository,
                head,
                head_remote,
                targets,
                target,
                draft: false,
                prefill_generation: 0,
                prefilled: None,
                scroll: ScrollHandle::new(),
                busy: None,
                error: None,
                close,
            };
            dialog.set_target(target, cx);
            dialog
        },
        cx,
    );
}

pub struct CreatePullDialog {
    window: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    repository: RepositoryHandle,
    head: Head,
    head_remote: GitHubRemote,
    targets: Vec<GitHubRemote>,
    target: usize,
    base: Entity<TextInput>,
    title: Entity<TextInput>,
    body: Entity<TextInput>,
    _inputs: Vec<Subscription>,
    draft: bool,
    /// Bumped per prefill, so only the latest one fills the fields.
    prefill_generation: u64,
    /// The title and description the last prefill wrote, replaced by the
    /// next one unless the user has edited them.
    prefilled: Option<(String, String)>,
    scroll: ScrollHandle,
    busy: Option<SharedString>,
    error: Option<SharedString>,
    close: CloseSlot,
}

impl Dialog for CreatePullDialog {
    fn initial_focus(&self, cx: &App) -> Option<FocusHandle> {
        Some(self.title.read(cx).focus_handle())
    }
}

impl CreatePullDialog {
    fn set_target(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.target = index;
        let base = self.targets[index]
            .default_branch
            .clone()
            .unwrap_or_else(|| "main".to_string());
        ui::set_input(&self.base, base, cx);
        self.prefill(cx);
        cx.notify();
    }

    /// Fills the title and description from the branch's commits.
    fn prefill(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.prefill_generation += 1;
        let generation = self.prefill_generation;
        let workdir = self.repository.workdir().to_path_buf();
        let target = &self.targets[self.target];
        let base = format!("{}/{}", target.remote, ui::input_text(&self.base, cx));
        let tip = self
            .head
            .local
            .clone()
            .unwrap_or_else(|| format!("{}/{}", self.head_remote.remote, self.head.branch));
        let branch = self.head.branch.clone();
        spawn_git_work(
            cx,
            move || crate::git::commits_between(&workdir, &base, &tip),
            move |this, commits, cx| {
                if this.busy.is_some() || this.prefill_generation != generation {
                    return;
                }
                let (title, body) = match commits.as_slice() {
                    [(subject, body)] => (subject.clone(), body.clone()),
                    commits => (
                        humanize(&branch),
                        commits
                            .iter()
                            .map(|(subject, _)| format!("- {subject}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                };
                let (old_title, old_body) = this.prefilled.clone().unwrap_or_default();
                let current_title = ui::input_text(&this.title, cx);
                if current_title.is_empty() || current_title == old_title.trim() {
                    ui::set_input(&this.title, title.clone(), cx);
                }
                let current_body = ui::input_text(&this.body, cx);
                if current_body.is_empty() || current_body == old_body.trim() {
                    ui::set_input(&this.body, body.clone(), cx);
                }
                this.prefilled = Some((title, body));
            },
        );
    }

    fn head_label(&self) -> String {
        let target = &self.targets[self.target];
        if self.head_remote.repo.owner == target.repo.owner {
            self.head.branch.clone()
        } else {
            format!("{}:{}", self.head_remote.repo.owner, self.head.branch)
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        if self.session != auth_session(self.github.read(cx)) {
            self.error = Some("The GitHub account changed. Reopen this dialog to continue.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        let title = ui::input_text(&self.title, cx);
        let base = ui::input_text(&self.base, cx);
        if title.is_empty() || base.is_empty() {
            self.error = Some("A pull request needs a title and a base branch.".into());
            cx.notify();
            return;
        }
        let target = self.targets[self.target].clone();
        let pull = NewPull {
            title,
            body: ui::input_text(&self.body, cx),
            head: self.head_label(),
            base,
            draft: self.draft,
        };
        if !client.supports(&target.repo) || self.head_remote.repo.host != target.repo.host {
            self.error =
                Some("The pull request base and head must use the signed-in GitHub host.".into());
            cx.notify();
            return;
        }
        let push = self
            .head
            .local
            .clone()
            .filter(|_| self.head.needs_push)
            .map(|local| {
                (
                    self.head_remote.remote.clone(),
                    local,
                    self.head.branch.clone(),
                )
            });
        let workdir = self.repository.workdir().to_path_buf();
        self.busy = Some(if push.is_some() {
            format!("Pushing to {}…", self.head_remote.remote).into()
        } else {
            "Opening the pull request…".into()
        });
        self.error = None;
        cx.notify();
        let (window, repository, session) =
            (self.window.clone(), self.repository.clone(), self.session);
        let (github, dialog) = (self.github.clone(), cx.weak_entity());
        let target_remote = target.remote.clone();
        spawn_git_then_api(
            cx,
            move || match push {
                Some((remote, local, branch)) => {
                    crate::git::push_branch(&workdir, &remote, &local, &branch)
                        .map(|()| true)
                        .map_err(|error| (false, error))
                }
                None => Ok(false),
            },
            move |pushed| {
                client
                    .create_pull(&target.repo, &pull)
                    .map(|created| (pushed, created))
                    .map_err(|error| (pushed, error.to_string()))
            },
            move |result, cx| {
                let pushed = match &result {
                    Ok((pushed, _)) | Err((pushed, _)) => *pushed,
                };
                let slot = dialog.upgrade().map(|dialog| {
                    dialog.update(cx, |this, _| {
                        // Pushed already: a retry only opens the pull request.
                        if pushed {
                            this.head.needs_push = false;
                        }
                        this.close.clone()
                    })
                });
                if session != auth_session(github.read(cx)) {
                    if let Some(slot) = slot {
                        close(&slot, cx);
                    }
                    return;
                }
                match result {
                    Ok((_, created)) => {
                        let url = created.html_url.clone();
                        let link = window.clone();
                        let _ = window.toast(
                            NotificationKind::Success,
                            format!("Opened pull request #{}", created.number),
                            vec![HostedAction::new("Open on GitHub", move |cx| {
                                crate::util::open_https_url(&link, &url, cx);
                            })],
                            cx,
                        );
                        router::show_pull(
                            &window,
                            &repository,
                            Open {
                                remote: Some(target_remote),
                                number: created.number,
                            },
                            cx,
                        );
                        if let Some(slot) = slot {
                            close(&slot, cx);
                        }
                    }
                    Err((_, error)) => {
                        let shown = dialog.update(cx, |this, cx| {
                            this.busy = None;
                            this.error = Some(error.clone().into());
                            cx.notify();
                        });
                        if shown.is_err() {
                            let _ = window.report_error(error, Vec::new(), cx);
                        }
                    }
                }
            },
        );
    }
}

/// `fix/login-timeout` → "Fix login timeout".
fn humanize(branch: &str) -> String {
    let name = branch
        .rsplit('/')
        .next()
        .unwrap_or(branch)
        .replace(['-', '_'], " ");
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// A labelled on/off box.
fn checkbox<V: 'static>(
    id: &'static str,
    label: &'static str,
    checked: bool,
    theme: AppTheme,
    scale: UiScale,
    cx: &mut Context<V>,
    toggle: impl Fn(&mut V, &mut Context<V>) + 'static,
) -> impl IntoElement {
    let size = scale.px(14.0);
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(size)
                .rounded(px(theme.radii.row))
                .border_1()
                .border_color(if checked {
                    theme.colors.accent.solid
                } else {
                    theme.colors.stroke.control
                })
                .when(checked, |box_| {
                    box_.bg(theme.colors.accent.solid).child(ui::icon(
                        "icons/check.svg",
                        theme.colors.accent.on_solid,
                        scale.scale_f32(11.0),
                    ))
                }),
        )
        .child(label)
        .on_click(cx.listener(move |this, _, _, cx| toggle(this, cx)))
}

impl Render for CreatePullDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let scale = UiScale::current(cx);
        let target = &self.targets[self.target];
        let route = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1p5()
            .text_color(theme.colors.foreground.secondary)
            .child(mono_chip(theme, self.head_label()))
            .child("→")
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.colors.foreground.primary)
                    .child(target.repo.slug()),
            )
            .when(self.head.needs_push && self.head.local.is_some(), |row| {
                row.child(format!("· pushed to {} first", self.head_remote.remote))
            });
        let targets = (self.targets.len() > 1).then(|| {
            let mut control = SegmentedControl::new("gh-create-target");
            for (index, target) in self.targets.iter().enumerate() {
                control = control.segment(
                    Segment::new(
                        SharedString::from(format!("gh-create-target-{index}")),
                        target.repo.slug(),
                    )
                    .selected(index == self.target)
                    .disabled(self.busy.is_some()),
                );
            }
            div()
                .flex()
                .child(control.render(theme, scale, cx, |this, index, _, cx| {
                    this.set_target(index, cx)
                }))
        });
        let draft = checkbox(
            "gh-create-draft",
            "Create as draft",
            self.draft,
            theme,
            scale,
            cx,
            |this, cx| {
                if this.busy.is_none() {
                    this.draft = !this.draft;
                    cx.notify();
                }
            },
        );
        let body = div()
            .child(route)
            .children(targets)
            .child(ui::field(theme, "Base branch", &self.base))
            .child(ui::field(theme, "Title", &self.title))
            .child(ui::field(theme, "Description", &self.body))
            .child(draft)
            .children(self.busy.clone().map(|busy| ui::muted(theme, busy)))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)));
        let create = Button::new(
            "gh-create-confirm",
            if self.draft {
                "Create draft pull request"
            } else {
                "Create pull request"
            },
        )
        .style(ButtonStyle::Filled)
        .disabled(self.busy.is_some())
        .busy(self.busy.is_some())
        .on_click(theme, cx, |this, _, _, cx| this.create(cx));
        let cancel = cancel_button(theme, cx, |this: &Self| &this.close);
        frame(
            theme,
            scale,
            &self.scroll,
            body,
            footer(theme, cancel, create),
        )
    }
}

// New issue ------------------------------------------------------------------

pub fn new_issue(
    window: &WindowHost,
    repository: &RepositoryHandle,
    remote: GitHubRemote,
    cx: &mut App,
) {
    let host = window.clone();
    let repository = repository.clone();
    open(
        window,
        &format!("New issue in {}", remote.repo.slug()),
        move |close, cx: &mut Context<NewIssueDialog>| {
            let mut subscriptions = Vec::new();
            let title = submitting_input(
                "Title",
                false,
                NewIssueDialog::create,
                &mut subscriptions,
                cx,
            );
            let body = submitting_input(
                "Description",
                true,
                NewIssueDialog::create,
                &mut subscriptions,
                cx,
            );
            NewIssueDialog {
                title,
                body,
                _inputs: subscriptions,
                window: host,
                session: auth_session(github(cx).read(cx)),
                github: github(cx),
                repository,
                remote,
                scroll: ScrollHandle::new(),
                busy: false,
                error: None,
                close,
            }
        },
        cx,
    );
}

pub struct NewIssueDialog {
    window: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    repository: RepositoryHandle,
    remote: GitHubRemote,
    title: Entity<TextInput>,
    body: Entity<TextInput>,
    _inputs: Vec<Subscription>,
    scroll: ScrollHandle,
    busy: bool,
    error: Option<SharedString>,
    close: CloseSlot,
}

impl Dialog for NewIssueDialog {
    fn initial_focus(&self, cx: &App) -> Option<FocusHandle> {
        Some(self.title.read(cx).focus_handle())
    }
}

impl NewIssueDialog {
    fn create(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.session != auth_session(self.github.read(cx)) {
            self.error = Some("The GitHub account changed. Reopen this dialog to continue.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        let title = ui::input_text(&self.title, cx);
        if title.is_empty() {
            self.error = Some("An issue needs a title.".into());
            cx.notify();
            return;
        }
        let body = ui::input_text(&self.body, cx);
        let repo = self.remote.repo.clone();
        self.busy = true;
        self.error = None;
        cx.notify();
        let (window, repository, session) =
            (self.window.clone(), self.repository.clone(), self.session);
        let remote = self.remote.remote.clone();
        let (github, dialog) = (self.github.clone(), cx.weak_entity());
        spawn_detached(
            cx,
            move || client.create_issue(&repo, &title, &body),
            move |result, cx| {
                let slot = dialog.upgrade().map(|dialog| dialog.read(cx).close.clone());
                if session != auth_session(github.read(cx)) {
                    if let Some(slot) = slot {
                        close(&slot, cx);
                    }
                    return;
                }
                match result {
                    Ok(created) => {
                        let _ = window.toast(
                            NotificationKind::Success,
                            format!("Opened issue #{}", created.number),
                            Vec::new(),
                            cx,
                        );
                        router::show_issue(
                            &window,
                            &repository,
                            Open {
                                remote: Some(remote),
                                number: created.number,
                            },
                            cx,
                        );
                        if let Some(slot) = slot {
                            close(&slot, cx);
                        }
                    }
                    Err(error) => {
                        let shown = dialog.update(cx, |this, cx| {
                            this.busy = false;
                            this.error = Some(error.to_string().into());
                            cx.notify();
                        });
                        if shown.is_err() {
                            let _ = window.report_error(error.to_string(), Vec::new(), cx);
                        }
                    }
                }
            },
        );
    }
}

impl Render for NewIssueDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let scale = UiScale::current(cx);
        let body = div()
            .child(ui::field(theme, "Title", &self.title))
            .child(ui::field(theme, "Description", &self.body))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)));
        let create = Button::new("gh-issue-create", "Create issue")
            .style(ButtonStyle::Filled)
            .disabled(self.busy)
            .busy(self.busy)
            .on_click(theme, cx, |this, _, _, cx| this.create(cx));
        let cancel = cancel_button(theme, cx, |this: &Self| &this.close);
        frame(
            theme,
            scale,
            &self.scroll,
            body,
            footer(theme, cancel, create),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn branch_names_become_titles() {
        assert_eq!(super::humanize("fix/login-timeout"), "Login timeout");
        assert_eq!(super::humanize("add_github_reviews"), "Add github reviews");
    }

    #[test]
    fn comments_and_change_requests_need_words() {
        assert!(review_needs_words(ReviewEvent::Comment, " ", 0));
        assert!(review_needs_words(ReviewEvent::RequestChanges, "", 0));
        assert!(!review_needs_words(ReviewEvent::RequestChanges, "", 2));
        assert!(!review_needs_words(
            ReviewEvent::RequestChanges,
            "Fix it",
            0
        ));
        assert!(!review_needs_words(ReviewEvent::Approve, "", 0));
    }

    #[test]
    fn counts_read_as_sentences() {
        assert_eq!(plural(1, "check is", "checks are"), "1 check is");
        assert_eq!(plural(3, "check is", "checks are"), "3 checks are");
    }
}
