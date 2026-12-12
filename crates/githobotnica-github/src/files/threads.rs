use super::{Anchor, FilesView};
use crate::api::{DraftComment, ReviewThread, login};
use crate::pull_detail::{HUNK_TAIL_LINES, hunk_tail};
use crate::ui;
use crate::util::ago;
use gitcomet_extension_api::{MarkdownView, WindowHost};
use gitcomet_ui_kit::TextInputChanged;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, MonoChip, TextInput, TextInputSecondarySubmit, inline_icon_button,
    secondary_shortcut, shortcut_keys_compact,
};
use gitcomet_ui_kit::elevation::{ElevationLevel, elevation_shadows};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    App, Context, Div, Entity, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, Rgba,
    ScrollHandle, SharedString, Subscription, WeakEntity, Window, div, px,
};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use std::collections::HashMap;

/// How wide a review box grows in the diff.
const BOX_MAX_WIDTH: f32 = 780.0;

/// An elevated inline review box in the diff: full hairline perimeter, 2px
/// leading accent bar, `ElevationLevel::Floating` shadow, and squircle corners.
pub(super) fn box_style(theme: AppTheme, scale: UiScale, accent: Rgba) -> Div {
    div()
        .relative()
        .flex()
        .flex_col()
        .gap_2()
        .mx_3()
        .my_1()
        .pl(scale.px(12.0))
        .pr_2p5()
        .py_2()
        .max_w(scale.px(BOX_MAX_WIDTH))
        .rounded(px(theme.radii.panel))
        .rounded_smoothing_ios()
        .border_1()
        .border_color(theme.colors.stroke.hairline)
        .bg(theme.colors.surface.raised)
        .shadow(elevation_shadows(theme, ElevationLevel::Floating))
        .overflow_hidden()
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .text_color(theme.colors.foreground.primary)
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(px(2.0))
                .bg(accent),
        )
}

/// One comment in a thread.
struct ThreadComment {
    id: String,
    who: String,
    avatar_url: Option<String>,
    when: String,
    body: String,
    view: Option<MarkdownView>,
}

/// A review thread between the lines it discusses.
pub struct ThreadView {
    window: WindowHost,
    thread: ReviewThread,
    comments: Vec<ThreadComment>,
    pub(super) reply: Entity<TextInput>,
    _reply: [Subscription; 2],
    reply_open: bool,
    focus_reply: bool,
    pub(super) expanded: bool,
    busy: bool,
    error: Option<SharedString>,
    owner: WeakEntity<FilesView>,
}

impl ThreadView {
    fn comment_menu(&self, index: usize, event: &MouseDownEvent, cx: &mut Context<Self>) {
        let Some(owner) = self.owner.upgrade() else {
            return;
        };
        let files = owner.read(cx);
        let Some(comment) = self.comments.get(index) else {
            return;
        };
        let context = files.context.clone();
        let number = files.number;
        let branch = files.head_branch.clone();
        cx.stop_propagation();
        crate::hobotnica::comment_menu(
            &context,
            event.position,
            "PR",
            number,
            Some(&branch),
            (&comment.who, &comment.body),
            Some(&self.thread),
            cx,
        );
    }

    pub(super) fn new(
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

    pub(super) fn set_thread(&mut self, thread: ReviewThread, cx: &mut Context<Self>) {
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
                        avatar_url: comment
                            .author
                            .as_ref()
                            .and_then(|actor| actor.avatar_url.clone()),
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

    pub(super) fn finished(
        &mut self,
        result: Result<(), String>,
        replied: bool,
        cx: &mut Context<Self>,
    ) {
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
        let chevron = if self.expanded {
            "icons/chevron_down.svg"
        } else {
            "icons/chevron_right.svg"
        };
        let header = div()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event, _, cx| this.comment_menu(0, event, cx)),
            )
            .flex()
            .items_center()
            .gap_1p5()
            .child(
                inline_icon_button(
                    SharedString::from(format!("gh-thread-toggle-{id}")),
                    theme,
                    scale.px(20.0),
                    chevron,
                    scale.px(12.0),
                    secondary,
                    true,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.expanded = !this.expanded;
                    cx.notify();
                }))
                .gitcomet_tooltip(
                    theme,
                    if self.expanded {
                        "Collapse thread"
                    } else {
                        "Expand thread"
                    }
                    .into(),
                ),
            )
            .child(ui::icon(ui::ICON_COMMENT, secondary, scale.scale_f32(12.0)))
            .when(offside, |row| {
                row.child(MonoChip::new(self.thread.path.clone()).render(theme, scale))
                    .when(self.thread.is_outdated, |row| {
                        row.child(ui::pill(
                            theme,
                            scale,
                            "Outdated",
                            theme.colors.status.warning.foreground,
                        ))
                    })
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
                    .bg(theme.colors.surface.panel)
                    .border_1()
                    .border_color(theme.colors.stroke.hairline)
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
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event, _, cx| this.comment_menu(index, event, cx)),
                )
                .flex()
                .flex_col()
                .gap_1()
                .when(index > 0, |row| {
                    row.pt_2()
                        .border_t_1()
                        .border_color(theme.colors.stroke.hairline)
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_color(secondary)
                        .child(ui::avatar_for_login(
                            &self.window,
                            theme,
                            scale.px(16.0),
                            &comment.who,
                            comment.avatar_url.as_deref(),
                            cx,
                        ))
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.colors.foreground.primary)
                                .child(comment.who.clone()),
                        )
                        .child(ui::tabular_div().child(format!("· {}", ago(&comment.when)))),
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
                .p(scale.px(3.0))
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
                .gap_1p5()
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(ui::secondary_enter_hint(theme, scale))
                        .child(ui::muted(theme, "to reply")),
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
                        .style(ButtonStyle::Accent)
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
    pub(super) fn draft_text<'a>(&self, cx: &'a App) -> &'a str {
        self.input.read(cx).text()
    }

    pub(super) fn new(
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
            // Secondary+Enter adds to the review; with Shift it posts on its own.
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

    pub(super) fn failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.busy = false;
        self.error = Some(error.into());
        cx.notify();
    }

    pub(super) fn body(&self, cx: &App) -> Option<String> {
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
        let secondary = theme.colors.foreground.secondary;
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
            .child(div().p(scale.px(3.0)).child(self.input.clone()))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_end()
                    .gap_1p5()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .child(ui::secondary_enter_hint(theme, scale))
                            .child(ui::muted(theme, "add"))
                            .child(shortcut_keys_compact(
                                &secondary_shortcut("Shift+Enter"),
                                secondary,
                                scale,
                            ))
                            .child(ui::muted(theme, "post now")),
                    )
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
                        .style(ButtonStyle::Accent)
                        .disabled(self.busy || empty)
                        .on_click(theme, cx, |this, _, _, cx| this.add_to_review(cx)),
                    ),
            )
    }
}

/// A comment waiting in the pending review, supporting inline edit mode.
pub struct PendingView {
    id: u64,
    window: WindowHost,
    comment: DraftComment,
    body: Option<MarkdownView>,
    editing: bool,
    editor: Option<Entity<TextInput>>,
    _editor: Vec<Subscription>,
    focus_editor: bool,
    error: Option<SharedString>,
    owner: WeakEntity<FilesView>,
}

impl PendingView {
    pub(super) fn unsaved_edit<'a>(&self, cx: &'a App) -> Option<&'a str> {
        let text = self.editor.as_ref()?.read(cx).text();
        (text != self.comment.body).then_some(text)
    }

    pub(super) fn new(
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
            editing: false,
            editor: None,
            _editor: Vec::new(),
            focus_editor: false,
            error: None,
            owner,
        }
    }

    pub(super) fn set_comment(&mut self, comment: DraftComment, cx: &mut Context<Self>) {
        if self.comment != comment {
            self.body = ui::markdown(&self.window, &comment.body, cx);
            self.comment = comment;
            cx.notify();
        }
    }

    fn start_edit(&mut self, cx: &mut Context<Self>) {
        let input = ui::text_input("Edit review comment", true, cx);
        let initial = self.comment.body.clone();
        input.update(cx, |input, cx| {
            input.set_text(initial, cx);
            input.set_submit_on_secondary_enter(true, cx);
            input.set_scrollable(ScrollHandle::new(), 180.0, cx);
        });
        let subs = vec![
            cx.subscribe(&input, |this, _, _: &TextInputSecondarySubmit, cx| {
                this.save_edit(cx)
            }),
            cx.subscribe(&input, |_, _, _: &TextInputChanged, cx| cx.notify()),
        ];
        self.editor = Some(input);
        self._editor = subs;
        self.editing = true;
        self.focus_editor = true;
        self.error = None;
        cx.notify();
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.editing = false;
        self.editor = None;
        self._editor.clear();
        self.error = None;
        cx.notify();
    }

    fn save_edit(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = &self.editor else {
            return;
        };
        let text = ui::input_text(editor, cx);
        if text.is_empty() {
            return;
        }
        let id = self.id;
        let result = self
            .owner
            .update(cx, |files, cx| files.update_pending(id, text.clone(), cx))
            .unwrap_or_else(|_| Err("This pending review is no longer open.".into()));
        match result {
            Ok(()) => {
                self.comment.body = text;
                self.body = ui::markdown(&self.window, &self.comment.body, cx);
                self.cancel_edit(cx);
            }
            Err(error) => {
                self.error = Some(error.into());
                cx.notify();
            }
        }
    }
}

impl Render for PendingView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.focus_editor)
            && let Some(editor) = &self.editor
        {
            let focus = editor.read(cx).focus_handle();
            window.focus(&focus, cx);
        }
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
        let card = box_style(theme, scale, warning).child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(
                    div()
                        .flex_1()
                        .text_color(warning)
                        .font_weight(FontWeight::MEDIUM)
                        .child(format!("Pending review comment on {lines}")),
                )
                .when(!self.editing, |row| {
                    row.child(
                        Button::new(SharedString::from(format!("gh-pending-edit-{id}")), "Edit")
                            .style(ButtonStyle::Subtle)
                            .on_click(theme, cx, |this, _, _, cx| this.start_edit(cx)),
                    )
                })
                .child(
                    Button::new(
                        SharedString::from(format!("gh-pending-remove-{id}")),
                        "Remove",
                    )
                    .style(ButtonStyle::Subtle)
                    .on_click(theme, cx, |this, _, _, cx| {
                        let id = this.id;
                        let _ = this
                            .owner
                            .update(cx, |files, cx| files.remove_pending(id, cx));
                    }),
                ),
        );
        if self.editing
            && let Some(editor) = &self.editor
        {
            let empty = editor.read(cx).text().trim().is_empty();
            return card
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        this.cancel_edit(cx);
                    }
                }))
                .child(div().p(scale.px(3.0)).child(editor.clone()))
                .children(self.error.clone().map(|error| ui::error_text(theme, error)))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap_1p5()
                        .child(
                            div()
                                .flex_1()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(ui::secondary_enter_hint(theme, scale))
                                .child(ui::muted(theme, "to save")),
                        )
                        .child(
                            Button::new(
                                SharedString::from(format!("gh-pending-cancel-{id}")),
                                "Cancel",
                            )
                            .on_click(theme, cx, |this, _, _, cx| this.cancel_edit(cx)),
                        )
                        .child(
                            Button::new(
                                SharedString::from(format!("gh-pending-save-{id}")),
                                "Save",
                            )
                            .style(ButtonStyle::Accent)
                            .disabled(empty)
                            .on_click(theme, cx, |this, _, _, cx| this.save_edit(cx)),
                        ),
                );
        }
        card.children(self.body.as_ref().map(MarkdownView::view))
    }
}
