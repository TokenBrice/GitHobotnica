//! The Issues view: the repository's issues, and the one picked with its
//! conversation.

use crate::api::{Client, IssueDetail, IssueFilter, IssueSummary, Page, login};
use crate::github::{Account, CancellableTask, GitHub, github, spawn_work, spawn_work_cancellable};
use crate::remotes::{GitHubRemote, github_remotes};
use crate::router::Open;
use crate::ui::{self, Load};
use crate::util::{ago, auth_session};
use gitcomet_extension_api::{MarkdownView, RepositoryViewContext, StateSubscription};
use gitcomet_ui_kit::components::{Button, ButtonStyle, TextInput};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Context, Entity, FontWeight, SharedString, Subscription, WeakEntity, Window,
    div, px,
};
use gitcomet_ui_kit::theme::AppTheme;

pub struct IssuesView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    remotes: Vec<GitHubRemote>,
    remote: usize,
    filter: IssueFilter,
    list: Load<Page<IssueSummary>>,
    loading_more: bool,
    load_more_error: Option<SharedString>,
    request: u64,
    read_task: Option<CancellableTask>,
    resume_read: bool,
    session: Option<u64>,
    selected: Option<u64>,
    detail: Option<Entity<IssueDetailView>>,
    _github: Subscription,
    _remotes: Option<StateSubscription>,
}

impl IssuesView {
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
                    let _ = view.update(cx, |this, cx| {
                        let current = this.remote().cloned();
                        this.remotes = remotes;
                        this.remote = current
                            .as_ref()
                            .and_then(|previous| {
                                this.remotes
                                    .iter()
                                    .position(|remote| remote.remote == previous.remote)
                            })
                            .unwrap_or(0);
                        if this.remote().map(|remote| (&remote.remote, &remote.repo))
                            != current
                                .as_ref()
                                .map(|remote| (&remote.remote, &remote.repo))
                        {
                            this.detail = None;
                            this.selected = None;
                        }
                        this.load(cx);
                    });
                },
                cx,
            )
            .ok();
        let mut this = Self {
            context,
            github,
            remotes,
            remote: 0,
            filter: IssueFilter::Open,
            list: Load::Idle,
            request: 0,
            read_task: None,
            resume_read: false,
            session: None,
            loading_more: false,
            load_more_error: None,
            selected: None,
            detail: None,
            _github: observe,
            _remotes: watch,
        };
        let pending =
            crate::router::register_issues(&this.context.repository, cx.weak_entity(), cx);
        this.load(cx);
        if let Some(open) = pending {
            this.open(open, cx);
        }
        this
    }

    fn remote(&self) -> Option<&GitHubRemote> {
        self.remotes.get(self.remote)
    }

    fn account_changed(&mut self, cx: &mut Context<Self>) {
        if self.session != auth_session(self.github.read(cx)) {
            self.load(cx);
        }
        cx.notify();
    }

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
                    .list_issues(&remote.repo, filter, None, None)
            },
            move |this, result, cx| {
                this.read_task = None;
                if this.request != request || this.session != auth_session(this.github.read(cx)) {
                    return;
                }
                this.list = match result {
                    Ok(issues) => Load::Ready(issues),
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
                    .list_issues(&remote.repo, filter, None, Some(&next))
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
    fn set_remote(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.remote != index && index < self.remotes.len() {
            self.remote = index;
            self.selected = None;
            self.detail = None;
            self.load(cx);
        }
    }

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
            Some(cx.new(|cx| IssueDetailView::new(context, remote, open.number, owner, cx)));
        cx.notify();
    }

    fn header(&self, theme: AppTheme, cx: &mut Context<Self>) -> AnyElement {
        let remotes = (self.remotes.len() > 1).then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(self.remotes.iter().enumerate().map(|(index, remote)| {
                    Button::new(
                        SharedString::from(format!("gh-issues-remote-{index}")),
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
            .children(IssueFilter::ALL.into_iter().map(|filter| {
                Button::new(
                    SharedString::from(format!("gh-issues-filter-{filter:?}")),
                    filter.label(),
                )
                .selected(filter == self.filter)
                .on_click(theme, cx, move |this, _, _, cx| {
                    if this.filter != filter {
                        this.filter = filter;
                        this.load(cx);
                    }
                })
            }));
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
                            None => "Issues".to_string(),
                        },
                    ))
                    .child(
                        Button::new("gh-issues-new", "New")
                            .style(ButtonStyle::Filled)
                            .disabled(self.remote().is_none())
                            .on_click(theme, cx, |this, _, _, cx| {
                                if let Some(remote) = this.remote().cloned() {
                                    crate::dialogs::new_issue(
                                        &this.context.window,
                                        &this.context.repository,
                                        remote,
                                        cx,
                                    );
                                }
                            }),
                    )
                    .child(Button::new("gh-issues-refresh", "Refresh").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| this.load(cx),
                    )),
            )
            .children(remotes)
            .child(filters)
            .into_any_element()
    }

    fn row(&self, issue: &IssueSummary, theme: AppTheme, cx: &mut Context<Self>) -> AnyElement {
        let number = issue.number;
        let selected = self.selected == Some(number);
        let (icon, color, _) = ui::issue_state(theme, &issue.state);
        let hover = theme.colors.interaction.hover_background;
        let selected_background = theme.colors.interaction.selected_background;
        let secondary = theme.colors.foreground.secondary;
        let comments = issue.comments.total_count;
        div()
            .id(SharedString::from(format!("gh-issue-{number}")))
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
            .child(div().pt(px(2.0)).child(ui::icon(icon, color, 14.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(div().truncate().child(issue.title.clone()))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1p5()
                            .text_size(theme.ui_text(11.0))
                            .text_color(secondary)
                            .child(format!(
                                "#{number} · {} · {}",
                                login(&issue.author),
                                ago(&issue.updated_at)
                            ))
                            .when(comments > 0, |meta| {
                                meta.child(ui::icon(ui::ICON_COMMENT, secondary, 11.0))
                                    .child(comments.to_string())
                            })
                            .children(
                                issue
                                    .labels
                                    .iter()
                                    .map(|label| ui::label_pill(theme, &label.name, &label.color)),
                            ),
                    ),
            )
            .into_any_element()
    }

    /// How much of the list is shown, and a way to show more.
    fn footer(
        &self,
        page: &Page<IssueSummary>,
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
            .child(format!("{shown} of {} issues", page.total));
        let row = if page.next.is_some() {
            row.child(
                Button::new(
                    "gh-issues-more",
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
        match self.github.read(cx).account.clone() {
            Account::Checking => {
                return ui::empty(theme, "Connecting to GitHub…").into_any_element();
            }
            Account::SignedOut(reason) => {
                return div()
                    .p_3()
                    .child(ui::muted(theme, reason))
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
            Load::Idle | Load::Loading => ui::empty(theme, "Loading issues…").into_any_element(),
            Load::Failed(error) => div()
                .p_3()
                .child(ui::error_text(theme, error.clone()))
                .into_any_element(),
            Load::Ready(issues) if issues.items.is_empty() => {
                ui::empty(theme, "No issues here.").into_any_element()
            }
            Load::Ready(issues) => {
                let footer = self.footer(issues, theme, cx);
                let rows: Vec<AnyElement> = issues
                    .items
                    .iter()
                    .map(|issue| self.row(issue, theme, cx))
                    .collect();
                div()
                    .id("gh-issues-list")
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

impl Render for IssuesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.resume_read {
            self.resume_read = false;
            cx.defer_in(window, |this, _, cx| this.load(cx));
        }
        let theme = self.context.window.theme(cx);
        let detail = match &self.detail {
            Some(detail) => div().size_full().child(detail.clone()).into_any_element(),
            None => ui::empty(theme, "Pick an issue").into_any_element(),
        };
        div()
            .id("gh-issues-view")
            .size_full()
            .flex()
            .text_color(theme.colors.foreground.primary)
            .text_size(theme.ui_text(13.0))
            .child(
                div()
                    .w(px(380.0))
                    .flex_none()
                    .h_full()
                    .flex()
                    .flex_col()
                    .border_r_1()
                    .border_color(theme.colors.stroke.subtle)
                    .child(self.header(theme, cx))
                    .child(div().flex_1().min_h_0().child(self.list(theme, cx))),
            )
            .child(div().flex_1().min_w_0().h_full().child(detail))
    }
}

pub struct IssueDetailView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    remote: GitHubRemote,
    number: u64,
    issue: Load<IssueDetail>,
    request: u64,
    read_task: Option<CancellableTask>,
    resume_read: bool,
    session: Option<u64>,
    _github: Subscription,
    body: Option<MarkdownView>,
    comments: Vec<(String, String, Option<MarkdownView>)>,
    composer: Entity<TextInput>,
    busy: Option<SharedString>,
    error: Option<SharedString>,
    owner: WeakEntity<IssuesView>,
}

impl IssueDetailView {
    fn new(
        context: RepositoryViewContext,
        remote: GitHubRemote,
        number: u64,
        owner: WeakEntity<IssuesView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let github = github(cx);
        let session = auth_session(github.read(cx));
        let observe = cx.observe(&github, |this, _, cx| this.account_changed(cx));
        let mut this = Self {
            context,
            github,
            session,
            _github: observe,
            remote,
            number,
            issue: Load::Idle,
            request: 0,
            read_task: None,
            resume_read: false,
            body: None,
            comments: Vec::new(),
            composer: ui::text_input("Leave a comment", true, cx),
            busy: None,
            error: None,
            owner,
        };
        this.load(cx);
        this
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
            self.issue = Load::Idle;
            self.body = None;
            self.comments.clear();
            self.busy = None;
            self.error = None;
            ui::set_input(&self.composer, "", cx);
            self.load(cx);
        }
        cx.notify();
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
        if self.issue.ready().is_none() {
            if let Some(issue) = client.cached_issue(&repo, number) {
                self.loaded(issue, cx);
            } else {
                self.issue = Load::Loading;
            }
        }
        cx.notify();
        self.read_task = Some(spawn_work_cancellable(
            cx,
            move |cancel| client.with_cancel(cancel).issue(&repo, number),
            move |this, result, cx| {
                this.read_task = None;
                if this.request != request || this.client(cx).is_none() {
                    return;
                }
                match result {
                    Ok(issue) => this.loaded(issue, cx),
                    Err(error) if this.issue.ready().is_none() => {
                        this.issue = Load::Failed(error.to_string().into())
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            },
        ));
    }

    fn loaded(&mut self, issue: IssueDetail, cx: &mut Context<Self>) {
        let window = self.context.window.clone();
        self.body = ui::markdown(&window, &issue.body, cx);
        self.comments = issue
            .comments
            .iter()
            .map(|comment| {
                (
                    login(&comment.author).to_string(),
                    ago(&comment.created_at),
                    ui::markdown(&window, &comment.body, cx),
                )
            })
            .collect();
        self.issue = Load::Ready(issue);
    }

    fn suspend_read(&mut self) {
        self.resume_read |= self.read_task.take().is_some();
    }

    fn done(&mut self, result: crate::api::Result<()>, clear: bool, cx: &mut Context<Self>) {
        self.busy = None;
        match result {
            Ok(()) => {
                if clear {
                    ui::set_input(&self.composer, "", cx);
                }
                self.load(cx);
                let _ = self.owner.update(cx, |list, cx| list.load(cx));
            }
            Err(error) => self.error = Some(error.to_string().into()),
        }
        cx.notify();
    }

    fn comment(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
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
        self.busy = Some("Commenting…".into());
        self.error = None;
        cx.notify();
        spawn_work(
            cx,
            move || client.comment(&repo, number, &body),
            move |this, result, cx| {
                if auth_session(this.github.read(cx)) == Some(session) {
                    this.done(result.map(drop), true, cx);
                }
            },
        );
    }

    fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(client) = self.client(cx) else {
            return;
        };
        let repo = self.remote.repo.clone();
        let number = self.number;
        let session = client.session();
        self.busy = Some(if open { "Reopening…" } else { "Closing…" }.into());
        self.error = None;
        cx.notify();
        spawn_work(
            cx,
            move || client.set_issue_open(&repo, number, open),
            move |this, result, cx| {
                if auth_session(this.github.read(cx)) == Some(session) {
                    this.done(result.map(drop), false, cx);
                }
            },
        );
    }
}

impl Render for IssueDetailView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.resume_read {
            self.resume_read = false;
            cx.defer_in(window, |this, _, cx| this.load(cx));
        }
        let theme = self.context.window.theme(cx);
        let root = div().size_full().flex().flex_col();
        if self.session != auth_session(self.github.read(cx)) {
            return root.child(ui::empty(theme, "Loading issue…"));
        }
        let issue = match &self.issue {
            Load::Idle | Load::Loading => return root.child(ui::empty(theme, "Loading issue…")),
            Load::Failed(error) => {
                return root.child(div().p_3().child(ui::error_text(theme, error.clone())));
            }
            Load::Ready(issue) => issue.clone(),
        };
        let (_, color, label) = ui::issue_state(theme, &issue.state);
        let is_open = issue.state == "OPEN";
        let url = issue.url.clone();
        let assignees: Vec<String> = issue
            .assignees
            .iter()
            .map(|actor| actor.login.clone())
            .collect();
        let header = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .child(
                div()
                    .text_size(theme.ui_text(17.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("{} #{}", issue.title, issue.number)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .text_size(theme.ui_text(12.0))
                    .text_color(theme.colors.foreground.secondary)
                    .child(ui::pill(theme, label, color))
                    .child(format!(
                        "{} opened this {}",
                        login(&issue.author),
                        ago(&issue.created_at)
                    ))
                    .when(!assignees.is_empty(), |row| {
                        row.child(format!("Assigned to {}", assignees.join(", ")))
                    })
                    .children(
                        issue
                            .labels
                            .iter()
                            .map(|label| ui::label_pill(theme, &label.name, &label.color)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(Button::new("gh-issue-open-web", "Open on GitHub").on_click(
                        theme,
                        cx,
                        move |this, _, _, cx| {
                            crate::util::open_https_url(&this.context.window, &url, cx);
                        },
                    ))
                    .when(issue.viewer_can_update, |row| {
                        row.child(
                            Button::new(
                                "gh-issue-state",
                                if is_open {
                                    "Close issue"
                                } else {
                                    "Reopen issue"
                                },
                            )
                            .disabled(self.busy.is_some())
                            .on_click(
                                theme,
                                cx,
                                move |this, _, _, cx| this.set_open(!is_open, cx),
                            ),
                        )
                    })
                    .child(Button::new("gh-issue-refresh", "Refresh").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| {
                            if let Some(client) = this.client(cx) {
                                client.invalidate_issue(&this.remote.repo, this.number);
                            }
                            this.load(cx);
                        },
                    )),
            )
            .children(self.busy.clone().map(|busy| ui::muted(theme, busy)))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)));
        let comments = self.comments.iter().map(|(who, when, body)| {
            ui::card(theme)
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
        let composer = ui::card(theme).child(self.composer.clone()).child(
            div().flex().justify_end().child(
                Button::new("gh-issue-comment", "Comment")
                    .style(ButtonStyle::Filled)
                    .disabled(self.busy.is_some())
                    .on_click(theme, cx, |this, _, _, cx| this.comment(cx)),
            ),
        );
        root.child(header).child(
            div().flex_1().min_h_0().child(
                div()
                    .id("gh-issue-conversation")
                    .size_full()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .p_3()
                            .max_w(px(960.0))
                            .child(
                                ui::card(theme)
                                    .children(self.body.as_ref().map(MarkdownView::view)),
                            )
                            .children(comments)
                            .child(composer),
                    ),
            ),
        )
    }
}
