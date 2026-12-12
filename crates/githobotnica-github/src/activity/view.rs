use super::navigation::Destination;
use super::{Activity, Filter, Row, monitor};
use crate::search_list::{ListKey, list_key};
use crate::{router, ui, util};
use gitcomet_core::domain::CommitId;
use gitcomet_extension_api::{RepositoryViewContext, SettingsTarget};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{Button, ButtonStyle, Checkbox};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Context, Div, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    ScrollStrategy, Subscription, Window, div, uniform_list,
};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::{Scrollbar, ScrollbarAxis, restrict_scroll_to_vertical_axis};
use std::ops::Range;
use std::time::{Duration, Instant};

pub(crate) struct Bar {
    board: Entity<Activity>,
    _updates: Subscription,
}

impl Bar {
    pub(crate) fn new(context: RepositoryViewContext, cx: &mut Context<Self>) -> Self {
        let board = monitor(context.window.id(), cx)
            .expect("the host builds Activity before its action bar");
        let updates = cx.observe(&board, |_, _, cx| cx.notify());
        Self {
            board,
            _updates: updates,
        }
    }
}

impl Render for Bar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let scale = UiScale::current(cx);
        let board = self.board.read(cx);
        let theme = board.host.theme(cx);
        let busy = board.busy();
        let watch = board.watch;
        div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                Button::new(
                    "activity-refresh",
                    if busy { "Checking…" } else { "Refresh" },
                )
                .disabled(busy)
                .start_slot(ui::icon(
                    "icons/refresh.svg",
                    theme.colors.foreground.secondary,
                    scale.scale_f32(13.0),
                ))
                .on_click(theme, cx, |bar, _, _, cx| {
                    bar.board.update(cx, |this, cx| this.refresh(true, cx))
                })
                .gitcomet_tooltip(theme, "Check local and GitHub branches (R)".into()),
            )
            .child(
                Checkbox::new("activity-watch", watch)
                    .label("Watch in background")
                    .on_toggle(theme, cx, |bar, watch, _, cx| {
                        bar.board.update(cx, |this, cx| {
                            this.watch = watch;
                            cx.notify();
                        })
                    })
                    .gitcomet_tooltip(
                        theme,
                        "Keep checking this window’s branches every two minutes in other views"
                            .into(),
                    ),
            )
    }
}

impl Focusable for Activity {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Activity {
    fn header(&self, theme: AppTheme, cx: &mut Context<Self>) -> Div {
        let counts = [
            (Filter::All, "All"),
            (Filter::Failed, "Failed"),
            (Filter::Running, "Running"),
            (Filter::Different, "Out of sync"),
            (Filter::Changed, "New"),
        ];
        let mut header = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.colors.stroke.hairline);
        for (filter, label) in counts {
            let count = self.rows.iter().filter(|r| self.matches(r, filter)).count();
            header = header.child(
                Button::new(format!("activity-{label}"), format!("{label}  {count}"))
                    .selected(self.filter == filter)
                    .on_click(theme, cx, move |board, _, _, cx| {
                        board.filter = filter;
                        board.refilter();
                        board.scroll.scroll_to_item(0, ScrollStrategy::Top);
                        cx.notify();
                    }),
            );
        }
        header.child(div().flex_1()).child(
            Button::new("activity-ack", "Mark seen")
                .disabled(self.seen.changed.is_empty())
                .on_click(theme, cx, |board, _, _, cx| {
                    board.seen.changed.clear();
                    board.refilter();
                    cx.notify();
                })
                .gitcomet_tooltip(
                    theme,
                    "Clear all new branch and push indicators in this window".into(),
                ),
        )
    }

    fn status(&self, theme: AppTheme, cx: &mut Context<Self>) -> Div {
        let client = self.github.read(cx).client();
        let pause = client
            .as_ref()
            .is_some_and(|client| client.background_paused());
        let errors = self
            .readings
            .values()
            .filter(|data| data.error.is_some())
            .count();
        let mut parts = Vec::new();
        if self.busy() {
            parts.push("Checking branches…".to_owned());
        } else if let Some(last) = self.last_local {
            parts.push(format!("Local scan {}", age(last)));
        }
        if pause {
            parts.push("GitHub rate limit · checks paused".into());
        } else if let Some(oldest) = self
            .readings
            .values()
            .filter(|d| d.error.is_none())
            .filter_map(|d| d.last)
            .min()
        {
            parts.push(format!("Oldest GitHub result {}", age(oldest)));
        }
        if errors != 0 {
            parts.push(format!("GitHub unavailable for {errors} branches"));
        }
        if self.limited {
            parts.push(format!(
                "Showing up to {} branches per clone",
                super::local::LIMIT
            ));
        }
        if let Some(warning) = self.warnings.first() {
            parts.push(warning.clone());
        }
        div()
            .px_3()
            .py_1()
            .flex()
            .items_center()
            .gap_2()
            .border_t_1()
            .border_color(theme.colors.stroke.hairline)
            .child(ui::muted(theme, parts.join("   ·   ")).truncate().flex_1())
            .when(client.is_none(), |footer| {
                footer.child(Button::new("activity-settings", "GitHub sign-in").on_click(
                    theme,
                    cx,
                    |board, _, _, cx| {
                        let _ = board
                            .host
                            .open_settings_at(SettingsTarget::Extension(router::settings_id()), cx);
                    },
                ))
            })
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let scale = UiScale::current(cx);
        let theme = self.host.theme(cx);
        range
            .filter_map(|i| {
                let ix = *self.filtered.get(i)?;
                let row = self.rows.get(ix)?;
                Some(self.row(ix, row, theme, scale, cx).into_any_element())
            })
            .collect()
    }

    fn row(
        &self,
        ix: usize,
        row: &Row,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Div {
        let tip = &row.tip;
        let secondary = theme.colors.foreground.secondary;
        let data = self.reading(row);
        let snapshot = data
            .filter(|d| d.error.is_none())
            .and_then(|d| d.snapshot.as_ref());
        let slug = tip
            .remote
            .as_ref()
            .map(|(r, _)| r.repo.slug())
            .unwrap_or_else(|| {
                row.handle
                    .workdir()
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            });
        let worktree = tip.checkout.as_deref().unwrap_or(row.handle.workdir());
        let path = if tip.checkout.is_some() {
            "icons/git_worktree.svg"
        } else {
            "icons/git_branch.svg"
        };
        let title = div()
            .flex()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(ui::icon(path, secondary, scale.scale_f32(14.0)))
            .child(
                div()
                    .id(("activity-source", ix))
                    .truncate()
                    .min_w_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("{slug}  /  {}", tip.branch))
                    .gitcomet_tooltip(
                        theme,
                        format!("{} · {}", worktree.display(), tip.branch).into(),
                    ),
            )
            .when(self.is_new(row), |title| {
                title.child(ui::pill(
                    theme,
                    scale,
                    "New",
                    theme.colors.accent.foreground,
                ))
            });
        let host = self.host.clone();
        let repo = row.handle.clone();
        let commit = CommitId(tip.oid.clone().into());
        let line = div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(
                Button::new(format!("activity-commit-{ix}"), short(&tip.oid))
                    .style(ButtonStyle::Subtle)
                    .on_click_handler(theme, scale, move |_, _, cx| {
                        Destination::History(commit.clone()).visit(&host, &repo, cx);
                    })
                    .gitcomet_tooltip(theme, format!("Show {} in History", tip.oid).into()),
            )
            .child(
                div()
                    .id(("activity-subject", ix))
                    .min_w_0()
                    .truncate()
                    .child(tip.subject.clone())
                    .gitcomet_tooltip(theme, tip.subject.clone().into()),
            )
            .child(
                ui::muted(
                    theme,
                    format!("{} · {}", tip.author, util::age_of_commit(tip.timestamp)),
                )
                .truncate(),
            );
        let mut right = div().flex().items_center().flex_none().gap_1();
        if let Some(id) = row.thread.as_deref()
            && let Some(url) = super::thread_url(id)
        {
            right = right.child(
                Button::new(format!("activity-thread-{ix}"), "Thread")
                    .style(ButtonStyle::Subtle)
                    .on_click(theme, cx, move |board, _, _, cx| {
                        let _ = board.host.open_url(&url, cx);
                    })
                    .gitcomet_tooltip(theme, format!("Open linked Hobotnica thread {id}").into()),
            );
        }
        if let Some(pull) = snapshot.and_then(|s| s.pull.as_ref()) {
            let repo = row.handle.clone();
            let pull = pull.clone();
            let tooltip = format!("{} #{} · {}", pull.repo.slug(), pull.number, pull.title);
            let (icon, color, label) = ui::pull_state(theme, &pull.state, false);
            right = right.child(
                Button::new(
                    format!("activity-pull-{ix}"),
                    format!("{label} #{}", pull.number),
                )
                .start_slot(ui::icon(icon, color, scale.scale_f32(13.0)))
                .style(ButtonStyle::Subtle)
                .on_click(theme, cx, move |board, _, _, cx| {
                    Destination::Pull(pull.clone()).visit(&board.host, &repo, cx);
                })
                .gitcomet_tooltip(theme, tooltip.into()),
            );
        }
        let (text, color) = match (&row.target, data, snapshot) {
            (None, _, _) => ("Local only", secondary),
            (_, Some(d), _) if d.error.is_some() => {
                ("Unavailable", theme.colors.status.warning.foreground)
            }
            (_, _, Some(s)) if s.oid == tip.oid => {
                ("Pushed", theme.colors.status.success.foreground)
            }
            (_, _, Some(_)) => ("Different tip", theme.colors.status.warning.foreground),
            (_, Some(d), _) if d.last.is_some() => ("No remote ref", secondary),
            (_, Some(_), _) => ("Waiting", secondary),
            _ => ("Sign in", secondary),
        };
        let destination = tip
            .remote
            .as_ref()
            .map(|(remote, branch)| format!("{}/{branch}", remote.remote))
            .unwrap_or_else(|| "No GitHub target".into());
        let detail = if let Some(s) = snapshot {
            format!(
                "{destination} · {} · {} · {} · {}",
                s.oid,
                s.subject,
                s.author,
                util::ago(&s.committed_at)
            )
        } else {
            data.and_then(|d| d.error.clone())
                .unwrap_or_else(|| destination.clone())
        };
        let remote = div()
            .id(("activity-delivery", ix))
            .flex()
            .flex_col()
            .gap_1()
            .w(scale.px(144.0))
            .flex_none()
            .child(
                div()
                    .text_color(color)
                    .font_weight(FontWeight::MEDIUM)
                    .child(text),
            )
            .child(
                ui::muted(
                    theme,
                    format!(
                        "{}{}",
                        snapshot.map_or(String::new(), |s| format!("{} · ", short(&s.oid))),
                        destination
                    ),
                )
                .truncate(),
            )
            .gitcomet_tooltip(theme, detail.into());
        let mut ci = div().flex().justify_end().w(scale.px(152.0)).flex_none();
        if let (Some(s), Some(target)) = (snapshot, &row.target) {
            let (path, color, label) = s.checks.map(|c| ui::check_look(theme, c)).unwrap_or((
                ui::ICON_ACTIONS,
                secondary,
                "No checks",
            ));
            let oid = s.oid.clone();
            let repo = row.handle.clone();
            let repo_ref = target.0.clone();
            ci = ci.child(
                Button::new(format!("activity-ci-{ix}"), label)
                    .text_color(color)
                    .style(ButtonStyle::Subtle)
                    .start_slot(ui::icon(path, color, scale.scale_f32(14.0)))
                    .on_click(theme, cx, move |board, _, _, cx| {
                        Destination::Actions(repo_ref.clone(), oid.clone()).visit(
                            &board.host,
                            &repo,
                            cx,
                        );
                    })
                    .gitcomet_tooltip(
                        theme,
                        format!("Show Actions for GitHub commit {}", s.oid).into(),
                    ),
            );
        } else {
            ci = ci.child(ui::muted(theme, "CI unknown"));
        }
        div()
            .h(scale.px(76.0))
            .w_full()
            .px_3()
            .flex()
            .gap_3()
            .items_center()
            .border_b_1()
            .border_color(theme.colors.stroke.hairline)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(title)
                    .child(line),
            )
            .child(right)
            .child(remote)
            .child(ci)
    }
}

fn short(oid: &str) -> String {
    oid.chars().take(7).collect()
}
fn age(instant: Instant) -> String {
    let seconds = instant.elapsed().as_secs();
    match seconds {
        0..=4 => "just now".to_owned(),
        5..=59 => format!("{seconds}s ago"),
        _ => format!("{}m ago", seconds / 60),
    }
}

impl Render for Activity {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.visible {
            self.visible = true;
            cx.defer_in(window, |this, _, cx| {
                if this.visible && !this.busy() {
                    let stale = this
                        .last_local
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(5));
                    this.refresh(stale, cx);
                }
            });
        }
        let theme = self.host.theme(cx);
        let content = if self.filtered.is_empty() {
            let label = if self.rows.is_empty() {
                if self.busy() || self.last_local.is_none() {
                    "Reading open repositories…"
                } else {
                    "No local branches to show."
                }
            } else {
                "No branches match this filter."
            };
            ui::empty(theme, label).into_any_element()
        } else {
            let list = uniform_list(
                "activity-list",
                self.filtered.len(),
                cx.processor(Self::render_rows),
            )
            .size_full()
            .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
            .track_scroll(&self.scroll);
            div()
                .relative()
                .size_full()
                .child(restrict_scroll_to_vertical_axis(list))
                .child(Scrollbar::new("activity-scrollbar", self.scroll.clone()).render(theme))
                .into_any_element()
        };
        div()
            .id("activity-view")
            .track_focus(&self.focus)
            .size_full()
            .flex()
            .flex_col()
            .on_key_down(cx.listener(|board, event: &KeyDownEvent, _, cx| {
                if matches!(list_key(&event.keystroke), Some(ListKey::Refresh)) {
                    board.refresh(true, cx);
                    cx.stop_propagation();
                }
            }))
            .text_color(theme.colors.foreground.primary)
            .text_size(theme.ui_text(TypeScale::BODY_SM))
            .child(self.header(theme, cx))
            .child(div().min_h_0().flex_1().child(content))
            .child(self.status(theme, cx))
    }
}
