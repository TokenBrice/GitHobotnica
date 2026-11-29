//! The Pull requests view: the repository's pull requests, and the one picked.

use crate::api::{CheckOutcome, Page, PullFilter, PullSummary, login};
use crate::github::{Account, CancellableTask, GitHub, github, spawn_work_cancellable};
use crate::pull_detail::PullDetailView;
use crate::remotes::{GitHubRemote, github_remotes};
use crate::router::Open;
use crate::ui::{self, Load};
use crate::util::{ago, auth_session};
use gitcomet_extension_api::{RepositoryViewContext, StateSubscription};
use gitcomet_ui_kit::components::{Button, ButtonStyle};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, Context, Entity, FontWeight, SharedString, Subscription, Window, div, px,
};
use gitcomet_ui_kit::theme::AppTheme;

pub struct PullsView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    remotes: Vec<GitHubRemote>,
    remote: usize,
    filter: PullFilter,
    list: Load<Page<PullSummary>>,
    loading_more: bool,
    load_more_error: Option<SharedString>,
    request: u64,
    read_task: Option<CancellableTask>,
    resume_read: bool,
    session: Option<u64>,
    selected: Option<u64>,
    detail: Option<Entity<PullDetailView>>,
    /// The list steps aside while a pull request's files are shown.
    list_hidden: bool,
    _github: Subscription,
    _remotes: Option<StateSubscription>,
}

impl PullsView {
    pub fn new(context: RepositoryViewContext, cx: &mut Context<Self>) -> Self {
        let github = github(cx);
        let observe = cx.observe(&github, |this, _, cx| this.account_changed(cx));
        let repo_id = context.repository.repo_id();
        let remotes = context
            .window
            .state(cx)
            .map(|state| github_remotes(&state, repo_id))
            .unwrap_or_default();
        let view = cx.weak_entity();
        let watch = context
            .window
            .observe_selected(
                move |state| github_remotes(state, repo_id),
                move |_, remotes, cx| {
                    let remotes = remotes.clone();
                    let _ = view.update(cx, |this, cx| this.remotes_changed(remotes, cx));
                },
                cx,
            )
            .ok();
        let mut this = Self {
            context,
            github,
            remotes,
            remote: 0,
            filter: PullFilter::Open,
            list: Load::Idle,
            request: 0,
            read_task: None,
            resume_read: false,
            session: None,
            loading_more: false,
            load_more_error: None,
            selected: None,
            detail: None,
            list_hidden: false,
            _github: observe,
            _remotes: watch,
        };
        let pending = crate::router::register_pulls(&this.context.repository, cx.weak_entity(), cx);
        this.load(cx);
        if let Some(open) = pending {
            this.open(open, cx);
        }
        this
    }

    pub fn remote(&self) -> Option<&GitHubRemote> {
        self.remotes.get(self.remote)
    }

    fn account_changed(&mut self, cx: &mut Context<Self>) {
        if self.session != auth_session(self.github.read(cx)) {
            self.list_hidden = false;
            self.load(cx);
        }
        cx.notify();
    }

    fn remotes_changed(&mut self, remotes: Vec<GitHubRemote>, cx: &mut Context<Self>) {
        let current = self.remote().cloned();
        self.remotes = remotes;
        self.remote = current
            .as_ref()
            .and_then(|previous| {
                self.remotes
                    .iter()
                    .position(|remote| remote.remote == previous.remote)
            })
            .unwrap_or(0);
        if self.remote().map(|remote| (&remote.remote, &remote.repo))
            != current
                .as_ref()
                .map(|remote| (&remote.remote, &remote.repo))
        {
            self.detail = None;
            self.selected = None;
            self.list_hidden = false;
            self.load(cx);
        }
        cx.notify();
    }

    /// Reloads the list.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        let account = self.github.read(cx);
        self.session = auth_session(account);
        self.read_task = None;
        self.resume_read = false;
        self.request += 1;
        self.loading_more = false;
        self.load_more_error = None;
        let client = account.client();
        let (Some(client), Some(remote)) = (client, self.remote().cloned()) else {
            self.list = Load::Idle;
            cx.notify();
            return;
        };
        let request = self.request;
        let filter = self.filter;
        self.list = Load::Loading;
        cx.notify();
        self.read_task = Some(spawn_work_cancellable(
            cx,
            move |cancel| {
                client
                    .with_cancel(cancel)
                    .list_pulls(&remote.repo, filter, None, None)
            },
            move |this, result, cx| {
                this.read_task = None;
                if this.request != request || this.session != auth_session(this.github.read(cx)) {
                    return;
                }
                this.list = match result {
                    Ok(pulls) => Load::Ready(pulls),
                    Err(error) => Load::Failed(error.to_string().into()),
                };
                cx.notify();
            },
        ));
    }

    pub(crate) fn suspend_reads(&mut self, cx: &mut Context<Self>) {
        if self.read_task.take().is_some() {
            self.resume_read = matches!(self.list, Load::Loading);
            self.loading_more = false;
        }
        if let Some(detail) = &self.detail {
            detail.update(cx, |detail, _| detail.suspend_read());
        }
    }

    /// Appends the next page of the list.
    fn load_more(&mut self, cx: &mut Context<Self>) {
        if self.loading_more || self.session != auth_session(self.github.read(cx)) {
            return;
        }
        let client = self.github.read(cx).client();
        let next = self.list.ready().and_then(|page| page.next.clone());
        let (Some(client), Some(remote), Some(next)) = (client, self.remote().cloned(), next)
        else {
            return;
        };
        self.loading_more = true;
        self.load_more_error = None;
        let request = self.request;
        let filter = self.filter;
        cx.notify();
        self.read_task = Some(spawn_work_cancellable(
            cx,
            move |cancel| {
                client
                    .with_cancel(cancel)
                    .list_pulls(&remote.repo, filter, None, Some(&next))
            },
            move |this, result, cx| {
                this.read_task = None;
                if this.request != request || this.session != auth_session(this.github.read(cx)) {
                    return;
                }
                this.loading_more = false;
                match (result, &mut this.list) {
                    (Ok(more), Load::Ready(page)) => page.append(more),
                    (Err(error), _) => this.load_more_error = Some(error.to_string().into()),
                    _ => {}
                }
                cx.notify();
            },
        ));
    }
    fn set_filter(&mut self, filter: PullFilter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.load(cx);
        }
    }

    fn set_remote(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.remote != index && index < self.remotes.len() {
            self.remote = index;
            self.selected = None;
            self.detail = None;
            self.load(cx);
        }
    }

    /// Picks pull request `open.number`, on `open.remote` when given.
    pub fn open(&mut self, open: Open, cx: &mut Context<Self>) {
        if let Some(name) = &open.remote
            && let Some(index) = self
                .remotes
                .iter()
                .position(|remote| &remote.remote == name)
        {
            self.set_remote(index, cx);
        }
        let Some(remote) = self.remote().cloned() else {
            return;
        };
        if self.selected == Some(open.number) && self.detail.is_some() {
            return;
        }
        self.selected = Some(open.number);
        let context = self.context.clone();
        let owner = cx.weak_entity();
        self.detail =
            Some(cx.new(|cx| PullDetailView::new(context, remote, open.number, owner, cx)));
        cx.notify();
    }

    pub fn set_list_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if self.list_hidden != hidden {
            self.list_hidden = hidden;
            cx.notify();
        }
    }

    fn header(&self, theme: AppTheme, cx: &mut Context<Self>) -> AnyElement {
        let remotes = (self.remotes.len() > 1).then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(self.remotes.iter().enumerate().map(|(index, remote)| {
                    Button::new(
                        SharedString::from(format!("gh-pulls-remote-{index}")),
                        format!("{} · {}", remote.remote, remote.repo.slug()),
                    )
                    .selected(index == self.remote)
                    .on_click(theme, cx, move |this, _, _, cx| this.set_remote(index, cx))
                }))
        });
        let filters = div()
            .flex()
            .flex_wrap()
            .gap_1()
            .children(PullFilter::ALL.into_iter().map(|filter| {
                Button::new(
                    SharedString::from(format!("gh-pulls-filter-{filter:?}")),
                    filter.label(),
                )
                .selected(filter == self.filter)
                .on_click(theme, cx, move |this, _, _, cx| this.set_filter(filter, cx))
            }));
        let window = self.context.window.clone();
        let repository = self.context.repository.clone();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_2()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child(
                        match self.remote() {
                            Some(remote) => remote.repo.slug(),
                            None => "Pull requests".to_string(),
                        },
                    ))
                    .child(
                        Button::new("gh-pulls-new", "New")
                            .style(ButtonStyle::Filled)
                            .disabled(self.remote().is_none())
                            .on_click(theme, cx, move |_, _, _, cx| {
                                crate::dialogs::create_pull_for_head(&window, &repository, cx);
                            }),
                    )
                    .child(Button::new("gh-pulls-refresh", "Refresh").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| this.load(cx),
                    ))
                    .when(self.detail.is_some(), |row| {
                        row.child(Button::new("gh-pulls-hide", "Hide").on_click(
                            theme,
                            cx,
                            |this, _, _, cx| this.set_list_hidden(true, cx),
                        ))
                    }),
            )
            .children(remotes)
            .child(filters)
            .into_any_element()
    }

    fn row(&self, pull: &PullSummary, theme: AppTheme, cx: &mut Context<Self>) -> AnyElement {
        let number = pull.number;
        let selected = self.selected == Some(number);
        let (state_icon, state_color, _) = ui::pull_state(theme, &pull.state, pull.is_draft);
        let hover = theme.colors.interaction.hover_background;
        let selected_background = theme.colors.interaction.selected_background;
        let secondary = theme.colors.foreground.secondary;
        let meta = format!(
            "#{number} · {} · {}",
            login(&pull.author),
            ago(&pull.updated_at)
        );
        let comments = pull.comments.total_count;
        div()
            .id(SharedString::from(format!("gh-pull-{number}")))
            .flex()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .cursor_pointer()
            .when(selected, |row| row.bg(selected_background))
            .hover_style(move |style| style.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open(
                    Open {
                        remote: None,
                        number,
                    },
                    cx,
                )
            }))
            .child(
                div()
                    .pt(px(2.0))
                    .child(ui::icon(state_icon, state_color, 14.0)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .truncate()
                            .text_color(theme.colors.foreground.primary)
                            .child(pull.title.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .text_size(theme.ui_text(11.0))
                            .text_color(secondary)
                            .child(meta)
                            .children(
                                pull.review_decision
                                    .as_deref()
                                    .and_then(|decision| ui::review_decision(theme, decision)),
                            )
                            .when(comments > 0, |meta| {
                                meta.child(ui::icon(ui::ICON_COMMENT, secondary, 11.0))
                                    .child(comments.to_string())
                            }),
                    ),
            )
            .children(
                pull.checks()
                    .map(|state| ui::checks_icon(theme, CheckOutcome::of_rollup(state), 14.0)),
            )
            .into_any_element()
    }

    /// How much of the list is shown, and a way to show more.
    fn footer(
        &self,
        page: &Page<PullSummary>,
        theme: AppTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let shown = page.items.len();
        let row = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_2()
            .text_size(theme.ui_text(11.0))
            .text_color(theme.colors.foreground.secondary)
            .child(format!("{shown} of {} pull requests", page.total));
        let row = if page.next.is_some() {
            row.child(
                Button::new(
                    "gh-pull-requests-more",
                    if self.loading_more {
                        "Loading…"
                    } else {
                        "Load more"
                    },
                )
                .disabled(self.loading_more)
                .on_click(theme, cx, |this, _, _, cx| this.load_more(cx)),
            )
        } else if (shown as u64) < page.total {
            row.child("GitHub lists the first 1000 only")
        } else {
            row
        };
        row.into_any_element()
    }

    fn list(&self, theme: AppTheme, cx: &mut Context<Self>) -> AnyElement {
        let account = self.github.read(cx).account.clone();
        match account {
            Account::Checking => {
                return ui::empty(theme, "Connecting to GitHub…").into_any_element();
            }
            Account::SignedOut(reason) => {
                return div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .child(ui::muted(theme, reason))
                    .child(Button::new("gh-pulls-sign-in", "Check again").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| {
                            this.github.update(cx, |github, cx| github.check(cx));
                        },
                    ))
                    .into_any_element();
            }
            Account::SignedIn { .. } => {}
        }
        if self.remotes.is_empty() {
            return ui::empty(theme, "This repository has no remote on github.com.")
                .into_any_element();
        }
        if self.session != auth_session(self.github.read(cx)) {
            return ui::empty(theme, "Loading…").into_any_element();
        }
        match &self.list {
            Load::Idle | Load::Loading => {
                ui::empty(theme, "Loading pull requests…").into_any_element()
            }
            Load::Failed(error) => div()
                .p_3()
                .child(ui::error_text(theme, error.clone()))
                .into_any_element(),
            Load::Ready(pulls) if pulls.items.is_empty() => {
                ui::empty(theme, "No pull requests here.").into_any_element()
            }
            Load::Ready(pulls) => {
                let footer = self.footer(pulls, theme, cx);
                let rows: Vec<AnyElement> = pulls
                    .items
                    .iter()
                    .map(|pull| self.row(pull, theme, cx))
                    .collect();
                div()
                    .id("gh-pulls-list")
                    .size_full()
                    .overflow_y_scroll()
                    .children(rows)
                    .children(
                        self.load_more_error
                            .clone()
                            .map(|error| div().px_3().pt_2().child(ui::error_text(theme, error))),
                    )
                    .child(footer)
                    .into_any_element()
            }
        }
    }
}

impl Render for PullsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.resume_read {
            self.resume_read = false;
            cx.defer_in(window, |this, _, cx| this.load(cx));
        }
        let theme = self.context.window.theme(cx);
        let detail = match &self.detail {
            Some(detail) => div().size_full().child(detail.clone()).into_any_element(),
            None => ui::empty(theme, "Pick a pull request").into_any_element(),
        };
        let shown_list = if self.list_hidden && self.detail.is_some() {
            div()
                .flex_none()
                .h_full()
                .p_1()
                .border_r_1()
                .border_color(theme.colors.stroke.subtle)
                .child(Button::new("gh-pulls-show", "List").on_click(
                    theme,
                    cx,
                    |this, _, _, cx| this.set_list_hidden(false, cx),
                ))
                .into_any_element()
        } else {
            div()
                .w(px(380.0))
                .flex_none()
                .h_full()
                .flex()
                .flex_col()
                .border_r_1()
                .border_color(theme.colors.stroke.subtle)
                .child(self.header(theme, cx))
                .child(div().flex_1().min_h_0().child(self.list(theme, cx)))
                .into_any_element()
        };
        div()
            .id("gh-pulls-view")
            .size_full()
            .flex()
            .text_color(theme.colors.foreground.primary)
            .text_size(theme.ui_text(13.0))
            .child(shown_list)
            .child(div().flex_1().min_w_0().h_full().child(detail))
    }
}
