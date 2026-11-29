//! The Issues view: the repository's issues, and the one picked with its
//! conversation.

use crate::api::{Client, IssueDetail, IssueFilter, IssueSummary, login};
use crate::github::{Account, CancellableTask, GitHub, github, spawn_work, spawn_work_cancellable};
use crate::remotes::{GitHubRemote, github_remotes};
use crate::router::Open;
use crate::search_list::{
    self, Fetch, ListHost, ListKey, ListStatus, SavedList, SearchAction, SearchList,
};
use crate::ui::{self, Load};
use crate::util::{ago, auth_session};
use gitcomet_extension_api::{
    MarkdownView, RepositoryHandle, RepositoryViewContext, StateSubscription,
};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle,
    ROW_HIGHLIGHT_INSET_PX, Segment, SegmentedControl, TextInput, TextInputSecondarySubmit,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent, Pixels,
    ScrollHandle, SharedString, Subscription, WeakEntity, Window, div, px,
};
use gitcomet_ui_kit::interaction::focus_outline;
use gitcomet_ui_kit::search_keys::{SearchKey, on_search_keys};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::window_focus::keyboard_focus_shown;
use std::ops::Range;

/// The view's key in the workspace's saved state.
const SAVED: &str = "issues";
/// Labels shown on a row before the rest fold into a count.
const ROW_LABELS: usize = 3;

pub struct IssuesView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    focus: FocusHandle,
    remotes: Vec<GitHubRemote>,
    remote: usize,
    filter: IssueFilter,
    rows: SearchList<IssueSummary>,
    detail: Option<Entity<IssueDetailView>>,
    _github: Subscription,
    _remotes: Option<StateSubscription>,
    _search: Subscription,
    _activation: Subscription,
}

/// How a row is drawn this frame.
#[derive(Clone, Copy)]
struct RowLook {
    theme: AppTheme,
    scale: UiScale,
    height: Pixels,
    focused: bool,
}

impl IssuesView {
    pub fn new(
        context: RepositoryViewContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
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
        let rows = SearchList::new("Filter issues (Enter to search GitHub)…", cx);
        let search = cx.observe_in(&rows.search, window, |this, _, window, cx| {
            this.search_changed(window, cx)
        });
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.rows.check_stale = true;
                cx.notify();
            }
        });
        let saved = search_list::saved(&context, SAVED, cx);
        let mut this = Self {
            context,
            github,
            focus: cx.focus_handle(),
            remotes,
            remote: 0,
            filter: IssueFilter::Open,
            rows,
            detail: None,
            _github: observe,
            _remotes: watch,
            _search: search,
            _activation: activation,
        };
        this.restore(&saved);
        let pending =
            crate::router::register_issues(&this.context.repository, cx.weak_entity(), cx);
        this.reload(false, cx);
        match (pending, saved.selected) {
            (Some(open), _) => this.open(open, cx),
            (None, Some(number)) => this.show(number, false, cx),
            (None, None) => {}
        }
        this
    }

    fn remote(&self) -> Option<&GitHubRemote> {
        self.remotes.get(self.remote)
    }

    fn rows_of(this: &mut Self) -> &mut SearchList<IssueSummary> {
        &mut this.rows
    }

    fn restore(&mut self, saved: &SavedList) {
        if let Some(filter) = IssueFilter::ALL
            .into_iter()
            .find(|filter| saved.filter.as_deref() == Some(format!("{filter:?}").as_str()))
        {
            self.filter = filter;
        }
        if let Some(index) = saved.remote.as_ref().and_then(|name| {
            self.remotes
                .iter()
                .position(|remote| &remote.remote == name)
        }) {
            self.remote = index;
        }
        if let Some(width) = saved.width {
            self.rows.set_width(width);
        }
    }

    fn persist(&mut self, cx: &mut Context<Self>) {
        let saved = SavedList {
            filter: Some(format!("{:?}", self.filter)),
            remote: self.remote().map(|remote| remote.remote.clone()),
            selected: self.rows.selected,
            width: Some(self.rows.design_width()),
        };
        search_list::save(&self.context, SAVED, &saved, cx);
    }

    fn account_changed(&mut self, cx: &mut Context<Self>) {
        if self.rows.session != auth_session(self.github.read(cx)) {
            self.rows.hidden = false;
            self.reload(false, cx);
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
            self.forget_detail();
        }
        self.reload(false, cx);
    }

    fn forget_detail(&mut self) {
        self.detail = None;
        self.rows.deselect();
        self.rows.hidden = false;
    }

    fn fetcher(&self, cx: &App) -> Option<Fetch<IssueSummary>> {
        let client = self.github.read(cx).client()?;
        let repo = self.remote()?.repo.clone();
        let filter = self.filter;
        Some(Box::new(move |cancel, query, after| {
            client.with_cancel(cancel).list_issues(
                &repo,
                filter,
                query.as_deref(),
                after.as_deref(),
            )
        }))
    }

    fn reload(&mut self, keep_rows: bool, cx: &mut Context<Self>) {
        let session = auth_session(self.github.read(cx));
        let fetch = self.fetcher(cx);
        self.rows
            .reload(keep_rows, session, fetch, Self::rows_of, |_, _| {}, cx);
    }

    /// Reloads the list, keeping its rows up until the new ones land.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        self.reload(true, cx);
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        self.reload(true, cx);
    }

    pub(crate) fn suspend_reads(&mut self, cx: &mut Context<Self>) {
        self.rows.suspend();
        if let Some(detail) = &self.detail {
            detail.update(cx, |detail, _| detail.suspend_read());
        }
    }

    /// Appends the next page of the list.
    fn load_more(&mut self, cx: &mut Context<Self>) {
        let session = auth_session(self.github.read(cx));
        let fetch = self.fetcher(cx);
        self.rows.load_more(session, fetch, Self::rows_of, cx);
    }

    fn set_filter(&mut self, filter: IssueFilter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.reload(false, cx);
            self.persist(cx);
        }
    }

    fn set_remote(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.remote != index && index < self.remotes.len() {
            self.remote = index;
            self.forget_detail();
            self.reload(false, cx);
            self.persist(cx);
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
        self.show(open.number, true, cx);
    }

    /// Shows issue `number`. With `record`, Back returns to the one it
    /// replaces.
    fn show(&mut self, number: u64, record: bool, cx: &mut Context<Self>) {
        let Some(remote) = self.remote().cloned() else {
            return;
        };
        // One just created is newer than the list.
        let newer = self.rows.is_newer(number);
        if !self.rows.select(number, record) && self.detail.is_some() {
            cx.notify();
            return;
        }
        let context = self.context.clone();
        let owner = cx.weak_entity();
        self.detail = Some(cx.new(|cx| IssueDetailView::new(context, remote, number, owner, cx)));
        if newer {
            self.reload(true, cx);
        }
        self.persist(cx);
        cx.notify();
    }

    pub fn can_back(&self) -> bool {
        self.rows.can_back()
    }

    pub fn can_forward(&self) -> bool {
        self.rows.can_forward()
    }

    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        if let Some(number) = self.rows.back() {
            self.show(number, false, cx);
        }
    }

    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        if let Some(number) = self.rows.forward() {
            self.show(number, false, cx);
        }
    }

    pub fn set_list_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        if self.rows.hidden != hidden {
            self.rows.hidden = hidden;
            cx.notify();
        }
    }

    fn toggle_pane(&mut self, cx: &mut Context<Self>) {
        if self.detail.is_some() || self.rows.hidden {
            let hidden = !self.rows.hidden;
            self.set_list_hidden(hidden, cx);
        }
    }

    /// Shows the list and puts the keyboard in its search field.
    pub fn request_search_focus(&mut self, cx: &mut Context<Self>) {
        self.rows.hidden = false;
        self.rows.focus_search = true;
        cx.notify();
    }

    fn search_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.rows.search_event(cx) {
            SearchAction::None => {}
            SearchAction::Reload => self.reload(false, cx),
            SearchAction::Open(number) => {
                self.show(number, true, cx);
                window.focus(&self.focus, cx);
            }
            SearchAction::Leave => window.focus(&self.focus, cx),
        }
        cx.notify();
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys typed in a field, the comment box among them, are its own.
        if !self.focus.is_focused(window) {
            return;
        }
        let Some(key) = search_list::list_key(&event.keystroke) else {
            return;
        };
        match key {
            ListKey::Step(step) => {
                self.rows.move_cursor(step);
            }
            ListKey::Open => {
                if let Some(number) = self.rows.cursor_or_first() {
                    self.show(number, true, cx);
                }
            }
            ListKey::Escape => {
                if self.rows.has_text() {
                    if self.rows.clear_search(cx) {
                        self.reload(false, cx);
                    }
                } else if self.rows.can_back() {
                    self.go_back(cx);
                } else {
                    return;
                }
            }
            ListKey::Search => self.request_search_focus(cx),
            ListKey::Refresh => self.reload(true, cx),
            ListKey::TogglePane => self.toggle_pane(cx),
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn header(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> AnyElement {
        let remotes = (self.remotes.len() > 1).then(|| {
            let control = self.remotes.iter().enumerate().fold(
                SegmentedControl::new("gh-issues-remotes").adaptive(),
                |control, (index, remote)| {
                    control.segment(
                        Segment::new(format!("gh-issues-remote-{index}"), remote.remote.clone())
                            .selected(index == self.remote)
                            .tooltip(remote.repo.slug(), Vec::new()),
                    )
                },
            );
            div()
                .flex()
                .w_full()
                .child(control.render(theme, scale, cx, |this, index, _, cx| {
                    this.set_remote(index, cx)
                }))
        });
        let filters = IssueFilter::ALL.into_iter().fold(
            SegmentedControl::new("gh-issues-filters").adaptive(),
            |control, filter| {
                control.segment(
                    Segment::new(format!("gh-issues-filter-{filter:?}"), filter.label())
                        .selected(filter == self.filter),
                )
            },
        );
        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap_2()
            .p_2()
            .border_b_1()
            .border_color(theme.colors.stroke.default)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(theme.ui_text(TypeScale::BODY))
                            .child(match self.remote() {
                                Some(remote) => remote.repo.slug(),
                                None => "Issues".to_string(),
                            }),
                    )
                    .children(self.rows.busy_indicator("gh-issues-busy", theme, scale)),
            )
            .children(remotes)
            .child(div().flex().w_full().child(filters.render(
                theme,
                scale,
                cx,
                |this, index, _, cx| this.set_filter(IssueFilter::ALL[index], cx),
            )))
            .child(self.rows.search.clone())
            .into_any_element()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let scale = UiScale::current(cx);
        let look = RowLook {
            theme: self.context.window.theme(cx),
            scale,
            height: row_height(scale),
            // The keyboard's row is ringed only while the keyboard drives.
            focused: self.focus.is_focused(window) && keyboard_focus_shown(),
        };
        range
            .filter_map(|index| {
                let issue = self.rows.row(index)?;
                Some(issue_row(&self.rows, issue, look, cx))
            })
            .collect()
    }

    fn list(&mut self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> AnyElement {
        match self.github.read(cx).account.clone() {
            Account::Checking => {
                return ui::empty(theme, "Connecting to GitHub…").into_any_element();
            }
            Account::SignedOut(reason) => {
                return search_list::signed_out(&self.context, reason, theme, scale, cx);
            }
            Account::SignedIn { .. } => {}
        }
        if self.remotes.is_empty() {
            return ui::empty(theme, "This repository has no remote on github.com.")
                .into_any_element();
        }
        if self.rows.session != auth_session(self.github.read(cx)) {
            return ui::empty(theme, "Loading…").into_any_element();
        }
        self.rows.content(
            "gh-issues-list",
            "issues",
            row_height(scale),
            theme,
            scale,
            cx,
            Self::render_rows,
            Self::load_more,
            Self::retry,
        )
    }
}

fn row_height(scale: UiScale) -> Pixels {
    scale.row_height(50.0, 58.0)
}

/// Two lines: state and title; then number, author and age, with up to
/// three labels (the rest folded into a count) and the comment count.
fn issue_row(
    rows: &SearchList<IssueSummary>,
    issue: &IssueSummary,
    look: RowLook,
    cx: &mut Context<IssuesView>,
) -> AnyElement {
    let RowLook {
        theme,
        scale,
        height,
        focused,
    } = look;
    let number = issue.number;
    let selected = rows.selected == Some(number);
    let (icon, color, state_label) = ui::issue_state(theme, &issue.state);
    let secondary = theme.colors.foreground.secondary;
    let title: SharedString = issue.title.clone().into();
    let comments = issue.comments.total_count;
    let labels: Vec<_> = issue.labels.iter().collect();
    let folded = labels.len().saturating_sub(ROW_LABELS);
    let meta = format!(
        "#{number} · {} · {}",
        login(&issue.author),
        ago(&issue.updated_at)
    );
    let row = div()
        .id(("gh-issue", number))
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .justify_center()
        .gap(scale.px(2.0))
        .px_2()
        .interactive_row(
            InteractiveRowStyle::new(theme, theme.colors.surface.canvas),
            InteractiveRowState::default()
                .selected(selected, theme.colors.interaction.selected_background),
        )
        .when(focused && rows.cursor == Some(number), |row| {
            row.shadow(vec![focus_outline(theme.colors.interaction.focus_ring)])
        })
        .on_click(cx.listener(move |this, _, _, cx| this.show(number, true, cx)))
        .when(selected, |row| {
            row.child(search_list::selection_bar(theme, scale))
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .min_w(px(0.0))
                .child(
                    div()
                        .id(("gh-issue-state", number))
                        .flex_none()
                        .child(ui::icon(icon, color, scale.scale_f32(14.0)))
                        .gitcomet_tooltip(theme, state_label.into()),
                )
                .child(
                    div()
                        .id(("gh-issue-title", number))
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(theme.ui_text(TypeScale::BODY_SM))
                        .text_color(theme.colors.foreground.primary)
                        .when(selected, |title| title.font_weight(FontWeight::MEDIUM))
                        .child(title.clone())
                        .gitcomet_tooltip(theme, title),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_w(px(0.0))
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(secondary)
                .child(div().flex_1().min_w(px(0.0)).truncate().child(meta))
                .children(labels.iter().take(ROW_LABELS).map(|label| {
                    ui::label_pill(theme, &label.name, &label.color)
                        .max_w(scale.px(110.0))
                        .truncate()
                }))
                .when(folded > 0, |line| {
                    let names = labels
                        .iter()
                        .map(|label| label.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    line.child(
                        div()
                            .id(("gh-issue-labels", number))
                            .flex_none()
                            .child(ui::pill(theme, format!("+{folded}"), secondary))
                            .gitcomet_tooltip(theme, names.into()),
                    )
                })
                .when(comments > 0, |line| {
                    line.child(search_list::comment_chip(theme, scale, comments))
                }),
        );
    div()
        .h(height)
        .flex_none()
        .px(scale.px(ROW_HIGHLIGHT_INSET_PX))
        .py(scale.px(1.0))
        .child(row)
        .into_any_element()
}

impl Focusable for IssuesView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ListHost for IssuesView {
    const ID: &'static str = "gh-issues-actions";
    const NEW_LABEL: &'static str = "New issue";
    const REFRESH_TOOLTIP: &'static str = "Refresh issues (R)";

    fn find(repository: &RepositoryHandle, cx: &App) -> Option<Entity<Self>> {
        crate::router::issues_view(repository, cx)
    }

    fn status(&self) -> ListStatus {
        ListStatus {
            busy: self.rows.busy(),
            can_create: self.remote().is_some(),
            list_hidden: (self.detail.is_some() || self.rows.hidden).then_some(self.rows.hidden),
            web_url: self
                .remote()
                .map(|remote| format!("{}/issues", remote.repo.web_url())),
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        if let Some(remote) = self.remote().cloned() {
            crate::dialogs::new_issue(&self.context.window, &self.context.repository, remote, cx);
        }
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(true, cx);
    }

    fn toggle_list(&mut self, cx: &mut Context<Self>) {
        self.toggle_pane(cx);
    }
}

impl Render for IssuesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let resume = self.rows.take_resume();
        let stale = self.rows.take_stale();
        if resume || stale {
            cx.defer_in(window, |this, _, cx| this.reload(true, cx));
        }
        if std::mem::take(&mut self.rows.focus_search) {
            cx.defer_in(window, |this, window, cx| {
                this.rows.focus_search_now(window, cx)
            });
        }
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let detail = match &self.detail {
            Some(detail) => div().size_full().child(detail.clone()).into_any_element(),
            None => ui::empty(theme, "Pick an issue").into_any_element(),
        };
        let shown = !(self.rows.hidden && self.detail.is_some());
        let list_pane = if shown {
            div()
                .w(self.rows.width(scale))
                .flex_none()
                .h_full()
                .flex()
                .flex_col()
                .child(self.header(theme, scale, cx))
                .child(
                    div()
                        .flex_1()
                        .min_h(px(0.0))
                        .child(self.list(theme, scale, cx)),
                )
                .into_any_element()
        } else {
            search_list::collapsed_pane("gh-issues-show", theme, cx, |this: &mut Self, cx| {
                this.toggle_pane(cx)
            })
        };
        let divider = shown.then(|| {
            self.rows.divider(
                "gh-issues-resize",
                theme,
                scale,
                Self::rows_of,
                Self::persist,
                cx,
            )
        });
        let root = div()
            .id("gh-issues-view")
            .track_focus(&self.focus)
            .key_context("GitHubIssues")
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .flex()
            .text_color(theme.colors.foreground.primary)
            .text_size(theme.ui_text(TypeScale::BODY_SM))
            .child(list_pane)
            .children(divider)
            .child(div().flex_1().min_w(px(0.0)).h_full().child(detail));
        on_search_keys(root, cx, |this, key, _, cx| {
            let open = key == SearchKey::Open;
            if open {
                this.request_search_focus(cx);
            }
            open
        })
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
    scroll: ScrollHandle,
    _submit: Subscription,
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
        let composer = ui::text_input("Leave a comment", true, cx);
        let submit = cx.subscribe(&composer, |this, _, _: &TextInputSecondarySubmit, cx| {
            this.comment(cx)
        });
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
            composer,
            busy: None,
            error: None,
            owner,
            scroll: ScrollHandle::new(),
            _submit: submit,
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
        let scale = UiScale::current(cx);
        let root = div().size_full().flex().flex_col();
        if self.session != auth_session(self.github.read(cx)) {
            return root.child(ui::empty(theme, "Loading issue…"));
        }
        let issue = match &self.issue {
            Load::Idle | Load::Loading => return root.child(ui::empty(theme, "Loading issue…")),
            Load::Failed(error) => {
                return root.child(ui::error_state(
                    theme,
                    scale,
                    error.clone(),
                    cx.listener(|this, _, _, cx| this.load(cx)),
                ));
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
            .border_color(theme.colors.stroke.default)
            .child(
                div()
                    .text_size(theme.ui_text(TypeScale::TITLE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("{} #{}", issue.title, issue.number)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .text_size(theme.ui_text(TypeScale::CAPTION))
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
                        .text_size(theme.ui_text(TypeScale::CAPTION))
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
        let conversation = div()
            .w_full()
            .mx_auto()
            .flex()
            .flex_col()
            .gap_3()
            .p_3()
            .max_w(scale.px(960.0))
            .child(ui::card(theme).children(self.body.as_ref().map(MarkdownView::view)))
            .children(comments)
            .child(composer);
        root.child(header)
            .child(div().flex_1().min_h_0().child(ui::scrollable(
                "gh-issue-conversation",
                &self.scroll,
                theme,
                conversation,
            )))
    }
}
