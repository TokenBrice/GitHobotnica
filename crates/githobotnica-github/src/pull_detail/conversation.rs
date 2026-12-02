use super::{Entry, OutdatedThread, PullDetailView, TIMELINE_PAGE, Tab, review_phrase};
use crate::api::{PullDetail, login};
use crate::ui;
use crate::util::ago;
use gitcomet_extension_api::MarkdownView;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::components::{Button, ButtonStyle, MonoChip, Scrollbar, ScrollbarAxis};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, Context, FontWeight, MouseButton, MouseDownEvent, SharedString, container_query,
    div, px,
};
use gitcomet_ui_kit::restrict_scroll_to_vertical_axis;
use gitcomet_ui_kit::smooth_scroll::{SmoothScrollAxis, SmoothScrollElement};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::ui_scale::UiScale;

/// The metadata rail's width beside the conversation, in design pixels.
const RAIL_WIDTH: f32 = 280.0;
/// The conversation's reading measure.
const PROSE_MAX_WIDTH: f32 = 760.0;
/// From this pane width on, metadata moves into a rail of its own.
const WIDE_LAYOUT_WIDTH: f32 = 1280.0;

impl PullDetailView {
    /// A comment or review in a card, with a dedicated header band and real
    /// author avatar; a review without a body renders as a compact timeline line.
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
        let avatar = ui::avatar_for_login(
            &self.context.window,
            theme,
            scale.px(18.0),
            &entry.who,
            entry.avatar_url.as_deref(),
            cx,
        );
        let Some(body) = &entry.body else {
            return div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(secondary)
                .child(avatar)
                .child(who)
                .children(review.map(|(what, color)| div().text_color(color).child(what)))
                .child(ui::tabular_div().child(format!("· {}", ago(&entry.when))))
                .into_any_element();
        };
        let key = entry.key.clone();
        div()
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let Some(entry) = this.timeline.iter().find(|entry| entry.key == key) else {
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
                        "PR",
                        this.number,
                        branch,
                        (&entry.who, body),
                        None,
                        cx,
                    );
                }),
            )
            .flex()
            .flex_col()
            .rounded(px(theme.radii.panel))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(theme.colors.stroke.hairline)
            .bg(theme.colors.surface.raised)
            .overflow_hidden()
            .child(
                ui::card_header_band(theme)
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .text_color(secondary)
                    .child(avatar)
                    .child(who)
                    .when(entry.who == author, |row| {
                        row.child(ui::pill(theme, scale, "Author", secondary))
                    })
                    .children(review.map(|(what, color)| div().text_color(color).child(what)))
                    .child(div().flex_1())
                    .child(ui::tabular_div().child(ago(&entry.when))),
            )
            .child(div().p_3().child(body.view()))
            .into_any_element()
    }

    fn outdated_comment_menu(
        &self,
        id: &str,
        index: usize,
        event: &MouseDownEvent,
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
            "PR",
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
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = thread.id.clone();
        let target = id.clone();
        let resolving = self.resolving.contains(&thread.id);
        let secondary = theme.colors.foreground.secondary;
        let header_id = id.clone();
        let header = ui::card_header_band(theme)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event, _, cx| {
                    this.outdated_comment_menu(&header_id, 0, event, cx)
                }),
            )
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1p5()
            .text_size(theme.ui_text(TypeScale::CAPTION))
            .text_color(secondary)
            .child(MonoChip::new(thread.path.clone()).render(theme, scale))
            .child(ui::pill(
                theme,
                scale,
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
                .border_color(theme.colors.stroke.hairline)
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
            .map(|(index, (who, avatar_url, when, body))| {
                let id = thread.id.clone();
                div()
                    .on_mouse_down(
                        MouseButton::Right,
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
                            .border_color(theme.colors.stroke.hairline)
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(theme.ui_text(TypeScale::CAPTION))
                            .text_color(secondary)
                            .child(ui::avatar_for_login(
                                &self.context.window,
                                theme,
                                scale.px(16.0),
                                who,
                                avatar_url.as_deref(),
                                cx,
                            ))
                            .child(
                                div()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.colors.foreground.primary)
                                    .child(who.clone()),
                            )
                            .child(ui::tabular_div().child(format!("· {}", ago(when)))),
                    )
                    .children(body.as_ref().map(MarkdownView::view))
            })
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.panel))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(theme.colors.status.warning.border)
            .bg(theme.colors.surface.raised)
            .overflow_hidden()
            .child(header)
            .children(hunk)
            .children(comments)
            .into_any_element()
    }

    fn composer(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> AnyElement {
        let empty = self.composer.read(cx).text().trim().is_empty();
        div()
            .flex()
            .flex_col()
            .rounded(px(theme.radii.panel))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(theme.colors.stroke.hairline)
            .bg(theme.colors.surface.raised)
            .overflow_hidden()
            .child(
                ui::card_header_band(theme)
                    .flex()
                    .items_center()
                    .gap_1()
                    .px_3()
                    .py_1p5()
                    .child(
                        Button::new("gh-pull-composer-write", "Write")
                            .style(if !self.previewing {
                                ButtonStyle::Filled
                            } else {
                                ButtonStyle::Subtle
                            })
                            .on_click(theme, cx, |this, _, _, cx| this.set_previewing(false, cx)),
                    )
                    .child(
                        Button::new("gh-pull-composer-preview", "Preview")
                            .style(if self.previewing {
                                ButtonStyle::Filled
                            } else {
                                ButtonStyle::Subtle
                            })
                            .on_click(theme, cx, |this, _, _, cx| this.set_previewing(true, cx)),
                    ),
            )
            .child(
                div()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(if self.previewing {
                        div()
                            .min_h(scale.px(84.0))
                            .p_2()
                            .rounded(px(theme.radii.control))
                            .border_1()
                            .border_color(theme.colors.stroke.hairline)
                            .bg(theme.colors.surface.canvas)
                            .children(self.preview.as_ref().map(MarkdownView::view))
                            .into_any_element()
                    } else {
                        div()
                            .p(scale.px(3.0))
                            .child(self.composer.clone())
                            .into_any_element()
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(ui::secondary_enter_hint(theme, scale))
                                    .child(ui::muted(theme, "to comment")),
                            )
                            .child(
                                Button::new("gh-pull-comment", "Comment")
                                    .style(ButtonStyle::Filled)
                                    .disabled(empty || self.commenting)
                                    .busy(self.commenting)
                                    .on_click(theme, cx, |this, _, _, cx| this.comment(cx)),
                            ),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn conversation(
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
            .rounded(px(theme.radii.panel))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(theme.colors.stroke.hairline)
            .bg(theme.colors.surface.raised)
            .overflow_hidden()
            .child(
                ui::card_header_band(theme)
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1p5()
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .text_color(theme.colors.foreground.secondary)
                    .child(ui::actor_avatar(
                        &self.context.window,
                        theme,
                        scale.px(18.0),
                        &pull.author,
                        cx,
                    ))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.colors.foreground.primary)
                            .child(author.clone()),
                    )
                    .child("opened this")
                    .child(div().flex_1())
                    .child(ui::tabular_div().child(ago(&pull.created_at))),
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
            .map(|thread| self.outdated_card(thread, theme, scale, cx))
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
        let timeline_stack = div()
            .relative()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .absolute()
                    .left(scale.px(21.0))
                    .top(scale.px(24.0))
                    .bottom(scale.px(24.0))
                    .w(px(1.0))
                    .bg(theme.colors.stroke.hairline),
            )
            .child(description)
            .children(entries);

        let composer = self.composer(theme, scale, cx);
        let prose: Vec<AnyElement> = std::iter::once(timeline_stack.into_any_element())
            .chain(outdated_heading.map(IntoElement::into_any_element))
            .chain(outdated)
            .chain(std::iter::once(composer))
            .collect();
        let meta = self.meta_sections(pull, theme, scale, cx);
        let rail_scroll = self.rail_scroll.clone();
        let scroll = self.conversation_scroll.clone();
        let wide = scale.px(WIDE_LAYOUT_WIDTH);
        container_query(move |size, _, _| {
            let wide = size.width >= wide;
            let (compact, rail) = if wide {
                (Vec::new(), meta)
            } else {
                (meta, Vec::new())
            };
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
                        .child(SmoothScrollElement::new(
                            "gh-pull-conversation-smooth",
                            SmoothScrollAxis::Vertical,
                            scroll.clone(),
                            div().p_3().pb_6().child(column),
                        )),
                ))
                .child(
                    Scrollbar::new("gh-pull-conversation-scrollbar", scroll)
                        .auto_hide()
                        .render(theme),
                );
            div().size_full().flex().child(pane).when(wide, |row| {
                row.child(
                    div()
                        .relative()
                        .flex_none()
                        .w(scale.px(RAIL_WIDTH))
                        .h_full()
                        .border_l_1()
                        .border_color(theme.colors.stroke.hairline)
                        .bg(theme.colors.surface.panel)
                        .child(restrict_scroll_to_vertical_axis(
                            div()
                                .id("gh-pull-rail")
                                .size_full()
                                .overflow_y_scroll()
                                .track_scroll(&rail_scroll)
                                .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                                .child(SmoothScrollElement::new(
                                    "gh-pull-rail-smooth",
                                    SmoothScrollAxis::Vertical,
                                    rail_scroll.clone(),
                                    div().flex().flex_col().gap_4().p_3().children(rail),
                                )),
                        ))
                        .child(
                            Scrollbar::new("gh-pull-rail-scrollbar", rail_scroll)
                                .auto_hide()
                                .render(theme),
                        ),
                )
            })
        })
        .into_any_element()
    }
}
