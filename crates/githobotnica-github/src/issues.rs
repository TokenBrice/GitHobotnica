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
    HostedAction, HostedMenuItem, MarkdownView, RepositoryHandle, RepositoryViewContext,
    StateSubscription, WindowHost,
};
use gitcomet_ui_kit::TextInputChanged;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, EmptyState, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle,
    ROW_HIGHLIGHT_INSET_PX, TextInput, TextInputSecondarySubmit, skeleton_shimmer,
};
use gitcomet_ui_kit::font_preferences::ui_tabular_font_features;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, ScrollHandle, SharedString, Subscription, WeakEntity,
    Window, div, px, relative,
};
use gitcomet_ui_kit::search_keys::{SearchKey, on_search_keys};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::window_focus::keyboard_focus_shown;
use lru::LruCache;
use std::num::NonZeroUsize;
use std::ops::Range;

/// Issues shown recently, kept with their scroll position and loaded state.
const RECENT: NonZeroUsize = NonZeroUsize::new(6).expect("six is not zero");
/// The view's key in the workspace's saved state.
const SAVED: &str = "issues";
/// Labels shown on a row before the rest fold into a count.
const ROW_LABELS: usize = 2;
/// Width of the detail right metadata rail.
const RAIL_WIDTH: f32 = 240.0;

pub struct IssuesView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    focus: FocusHandle,
    remotes: Vec<GitHubRemote>,
    remote: usize,
    filter: IssueFilter,
    rows: SearchList<IssueSummary>,
    detail: Option<Entity<IssueDetailView>>,
    /// Issues shown recently, keyed by remote and number.
    recent: LruCache<(String, u64), Entity<IssueDetailView>>,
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
            recent: LruCache::new(RECENT),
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
            self.recent.clear();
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
        self.recent.clear();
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
        let details: Vec<_> = self
            .detail
            .iter()
            .chain(self.recent.iter().map(|(_, detail)| detail))
            .cloned()
            .collect();
        for detail in details {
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

    /// Shows issue `number`, restoring it as it was left when it was shown
    /// recently. With `record`, Back returns to the one it replaces.
    fn show(&mut self, number: u64, record: bool, cx: &mut Context<Self>) {
        let Some(remote) = self.remote().cloned() else {
            return;
        };
        // One just created is newer than the list.
        let newer = self.rows.is_newer(number);
        let previous = self.rows.selected;
        if !self.rows.select(number, record) && self.detail.is_some() {
            cx.notify();
            return;
        }
        if let (Some(previous), Some(detail)) = (previous, self.detail.take()) {
            detail.update(cx, |detail, _| detail.suspend_read());
            self.recent.put((remote.remote.clone(), previous), detail);
        }
        let detail = match self.recent.pop(&(remote.remote.clone(), number)) {
            Some(detail) => {
                detail.update(cx, |detail, cx| detail.restore(cx));
                detail
            }
            None => {
                let context = self.context.clone();
                let owner = cx.weak_entity();
                cx.new(|cx| IssueDetailView::new(context, remote, number, owner, cx))
            }
        };
        self.detail = Some(detail);
        if newer {
            self.reload(true, cx);
        }
        self.persist(cx);
        cx.notify();
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        if self.rows.clear_search(cx) {
            self.reload(false, cx);
        }
        cx.notify();
    }

    fn open_remote_menu(&mut self, event: &ClickEvent, cx: &mut Context<Self>) {
        if self.remotes.len() <= 1 {
            return;
        }
        let view = cx.weak_entity();
        let items: Vec<HostedMenuItem> = self
            .remotes
            .iter()
            .enumerate()
            .map(|(index, remote)| {
                let view = view.clone();
                let label = format!("{} ({})", remote.remote, remote.repo.slug());
                let action = HostedAction::new(label, move |cx| {
                    let _ = view.update(cx, |this, cx| this.set_remote(index, cx));
                });
                let item = HostedMenuItem::action(action);
                if index == self.remote {
                    item.with_icon("icons/check.svg")
                } else {
                    item
                }
            })
            .collect();
        let _ = self.context.window.open_menu(event.position(), items, cx);
    }

    fn active_filter_summary(&self) -> Option<SharedString> {
        let mut parts: Vec<&str> = Vec::new();
        if self.filter != IssueFilter::Open {
            parts.push(self.filter.label());
        }
        if self.rows.has_text() {
            parts.push("Search");
        }
        (!parts.is_empty()).then(|| SharedString::from(parts.join(" · ")))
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
            ListKey::Refresh => self.refresh(cx),
            ListKey::TogglePane => self.toggle_pane(cx),
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn header(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> AnyElement {
        let count = self.rows.total_count();
        let status_pills = [(IssueFilter::Open, "Open"), (IssueFilter::Closed, "Closed")]
            .into_iter()
            .map(|(filter, label)| {
                let active = match filter {
                    IssueFilter::Open => matches!(
                        self.filter,
                        IssueFilter::Open | IssueFilter::Assigned | IssueFilter::Mine
                    ),
                    other => self.filter == other,
                };
                let text: SharedString = if self.filter == filter {
                    match count {
                        Some(total) => format!("{label} {total}").into(),
                        None => label.into(),
                    }
                } else {
                    label.into()
                };
                Button::new(format!("gh-issues-status-{filter:?}"), text)
                    .style(if active {
                        ButtonStyle::Filled
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(theme, cx, move |this, _, _, cx| this.set_filter(filter, cx))
                    .font_features(ui_tabular_font_features())
            })
            .collect::<Vec<_>>();

        let repo_control: AnyElement = if self.remotes.len() > 1 {
            let remote_label = self
                .remote()
                .map(|r| r.remote.clone())
                .unwrap_or_else(|| "Remote".to_string());
            let slug = self
                .remote()
                .map(|r| r.repo.slug())
                .unwrap_or_else(|| "Select remote".to_string());
            Button::new("gh-issues-remote-menu", remote_label)
                .style(ButtonStyle::Subtle)
                .end_slot(ui::icon(
                    "icons/chevron_down.svg",
                    theme.colors.foreground.secondary,
                    scale.scale_f32(12.0),
                ))
                .on_click(theme, cx, |this, event, _, cx| {
                    this.open_remote_menu(event, cx)
                })
                .gitcomet_tooltip(theme, slug.into())
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w(px(0.0))
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(theme.ui_text(TypeScale::BODY_SM))
                .child(match self.remote() {
                    Some(remote) => remote.repo.slug(),
                    None => "Issues".to_string(),
                })
                .into_any_element()
        };

        let band1 = div()
            .flex()
            .items_center()
            .justify_between()
            .gap_1p5()
            .min_w(px(0.0))
            .child(repo_control)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .children(status_pills)
                    .children(self.rows.busy_indicator("gh-issues-busy", theme, scale)),
            );

        let quick_chip = |id: &'static str,
                          label: &'static str,
                          active: bool,
                          target: IssueFilter,
                          cx: &mut Context<Self>| {
            Button::new(id, label)
                .style(if active {
                    ButtonStyle::Filled
                } else {
                    ButtonStyle::Subtle
                })
                .on_click(theme, cx, move |this, _, _, cx| {
                    let next = if this.filter == target {
                        IssueFilter::Open
                    } else {
                        target
                    };
                    this.set_filter(next, cx);
                })
        };

        let quick_filters = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .px(scale.px(3.0))
            .child(quick_chip(
                "gh-issues-chip-assigned",
                "Assigned",
                self.filter == IssueFilter::Assigned,
                IssueFilter::Assigned,
                cx,
            ))
            .child(quick_chip(
                "gh-issues-chip-mine",
                "Mine",
                self.filter == IssueFilter::Mine,
                IssueFilter::Mine,
                cx,
            ));

        let band2 = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.rows.search_bar(
                "gh-issues-clear-search",
                theme,
                scale,
                Self::clear_search,
                cx,
            ))
            .child(quick_filters);

        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap_1p5()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(theme.colors.stroke.hairline)
            .child(band1)
            .child(band2)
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
        let host = self.context.window.clone();
        range
            .filter_map(|index| {
                let issue = self.rows.row(index)?;
                Some(issue_row(&host, &self.rows, issue, look, cx))
            })
            .collect()
    }

    fn list(
        &mut self,
        theme: AppTheme,
        scale: UiScale,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.github.read(cx).account.clone() {
            Account::Checking => {
                return search_list::placeholder_rows(theme, scale, row_height(scale), window, cx);
            }
            Account::SignedOut(reason) => {
                return search_list::signed_out(&self.context, reason, theme, scale, cx);
            }
            Account::SignedIn { .. } => {}
        }
        if self.remotes.is_empty() {
            return EmptyState::new(theme, "No GitHub remote")
                .icon(ui::ICON_ISSUE)
                .subtitle("Add a github.com remote to this repository to browse issues.")
                .render(scale)
                .size_full()
                .into_any_element();
        }
        if self.rows.session != auth_session(self.github.read(cx)) {
            return search_list::placeholder_rows(theme, scale, row_height(scale), window, cx);
        }
        self.rows.content(
            "gh-issues-list",
            "issues",
            row_height(scale),
            theme,
            scale,
            window,
            cx,
            Self::rows_of,
            Self::render_rows,
            Self::load_more,
            Self::retry,
        )
    }
}

fn row_height(scale: UiScale) -> Pixels {
    scale.row_height(56.0, 64.0)
}

/// Two lines: 18px author avatar, `#num`, title and state glyph on line 1;
/// author, up to 2 crisp `Badge` labels (never crushing meta), comments and
/// relative time on line 2.
fn issue_row(
    window: &WindowHost,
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
    let author_name = login(&issue.author);
    let updated = ago(&issue.updated_at);
    let avatar = ui::actor_avatar(window, theme, scale.px(18.0), &issue.author, cx);
    let row = div()
        .id(("gh-issue", number))
        .relative()
        .size_full()
        .flex()
        .flex_col()
        .justify_center()
        .gap(scale.px(4.0))
        .pl(scale.px(10.0))
        .pr_2()
        .interactive_row(
            InteractiveRowStyle::new(theme, theme.colors.surface.canvas),
            InteractiveRowState::default()
                .selected(selected, theme.colors.interaction.selected_background),
        );
    let row = search_list::apply_row_focus_and_selection(
        row,
        selected,
        focused && rows.cursor == Some(number),
        theme,
        scale,
    )
    .on_click(cx.listener(move |this, _, _, cx| this.show(number, true, cx)))
    .child(
        div()
            .flex()
            .items_center()
            .gap_1p5()
            .min_w(px(0.0))
            .child(avatar)
            .child(
                ui::tabular_div()
                    .flex_none()
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(secondary)
                    .child(format!("#{number}")),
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
            )
            .child(
                div()
                    .id(("gh-issue-state", number))
                    .flex_none()
                    .child(ui::icon(icon, color, scale.scale_f32(14.0)))
                    .gitcomet_tooltip(theme, state_label.into()),
            ),
    )
    .child(
        div()
            .flex()
            .items_center()
            .gap_1p5()
            .pl(scale.px(24.0))
            .min_w(px(0.0))
            .text_size(theme.ui_text(TypeScale::CAPTION))
            .text_color(secondary)
            .child(
                div()
                    .flex_shrink(1.0)
                    .min_w(scale.px(44.0))
                    .truncate()
                    .child(author_name.to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .flex()
                    .items_center()
                    .gap_1p5()
                    .children(labels.iter().take(ROW_LABELS).map(|label| {
                        ui::label_pill(theme, scale, &label.name, &label.color)
                            .max_w(scale.px(96.0))
                            .overflow_hidden()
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
                                .child(ui::pill(theme, scale, format!("+{folded}"), secondary))
                                .gitcomet_tooltip(theme, names.into()),
                        )
                    }),
            )
            .when(comments > 0, |line| {
                line.child(search_list::comment_chip(theme, scale, comments))
            })
            .child(ui::tabular_div().flex_none().child(updated)),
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
        self.recent.clear();
        if let Some(detail) = &self.detail {
            detail.update(cx, |detail, cx| detail.refresh(cx));
        }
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
            None => {
                let mut empty = EmptyState::new(theme, "Pick an issue")
                    .icon(ui::ICON_ISSUE)
                    .subtitle("Select an issue from the list to read its discussion and reply.")
                    .shortcuts(vec![
                        ("↑ ↓".into(), "Navigate".into()),
                        ("/".into(), "Search".into()),
                        ("R".into(), "Refresh".into()),
                    ]);
                if self.remote().is_some() {
                    empty = empty.action(
                        Button::new("gh-issues-empty-new", "New issue")
                            .style(ButtonStyle::Accent)
                            .on_click(theme, cx, |this, _, _, cx| this.create(cx)),
                    );
                }
                empty.render(scale).size_full().into_any_element()
            }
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
                        .child(self.list(theme, scale, window, cx)),
                )
                .into_any_element()
        } else {
            search_list::collapsed_pane(
                "gh-issues-show",
                theme,
                scale,
                self.active_filter_summary(),
                cx,
                |this: &mut Self, cx| this.toggle_pane(cx),
                |this: &mut Self, cx| this.request_search_focus(cx),
            )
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

struct IssueCommentEntry {
    who: String,
    avatar_url: Option<String>,
    when: String,
    source: String,
    body: Option<MarkdownView>,
}

struct IssueCommentCard<'a> {
    id: SharedString,
    who: String,
    avatar_url: Option<String>,
    when: String,
    is_author: bool,
    source: String,
    body: Option<&'a MarkdownView>,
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
    comments: Vec<IssueCommentEntry>,
    composer: Entity<TextInput>,
    previewing: bool,
    preview: Option<MarkdownView>,
    busy: Option<SharedString>,
    error: Option<SharedString>,
    owner: WeakEntity<IssuesView>,
    scroll: ScrollHandle,
    _composer: [Subscription; 2],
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
        let composer_events = [
            cx.subscribe(&composer, |this, _, _: &TextInputSecondarySubmit, cx| {
                this.comment(cx)
            }),
            cx.subscribe(&composer, |_, _, _: &TextInputChanged, cx| cx.notify()),
        ];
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
            previewing: false,
            preview: None,
            busy: None,
            error: None,
            owner,
            scroll: ScrollHandle::new(),
            _composer: composer_events,
        };
        this.load(cx);
        this
    }

    fn restore(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        if let Some(client) = self.client(cx) {
            client.invalidate_issue(&self.remote.repo, self.number);
        }
        self.load(cx);
    }

    fn set_previewing(&mut self, previewing: bool, cx: &mut Context<Self>) {
        self.previewing = previewing;
        if previewing {
            let source = ui::input_text(&self.composer, cx);
            let text = if source.is_empty() {
                "*Nothing to preview.*".to_string()
            } else {
                source
            };
            self.preview = ui::markdown(&self.context.window, &text, cx);
        } else {
            self.preview = None;
        }
        cx.notify();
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
            self.previewing = false;
            self.preview = None;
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
            .map(|comment| IssueCommentEntry {
                who: login(&comment.author).to_string(),
                avatar_url: comment
                    .author
                    .as_ref()
                    .and_then(|actor| actor.avatar_url.clone()),
                when: ago(&comment.created_at),
                source: comment.body.clone(),
                body: ui::markdown(&window, &comment.body, cx),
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
                    self.previewing = false;
                    self.preview = None;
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

impl IssueDetailView {
    fn loading_skeleton(theme: AppTheme, scale: UiScale, window: &Window, cx: &App) -> AnyElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(
                div()
                    .h(scale.px(22.0))
                    .w(relative(0.55))
                    .child(skeleton_shimmer("gh-issue-skel-title", theme, window, cx)),
            )
            .child(
                div()
                    .h(scale.px(14.0))
                    .w(relative(0.32))
                    .child(skeleton_shimmer("gh-issue-skel-sub", theme, window, cx)),
            )
            .child(
                div()
                    .flex_1()
                    .flex()
                    .gap_4()
                    .pt_2()
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(div().h(scale.px(140.0)).w_full().child(skeleton_shimmer(
                                "gh-issue-skel-body",
                                theme,
                                window,
                                cx,
                            )))
                            .child(div().h(scale.px(96.0)).w_full().child(skeleton_shimmer(
                                "gh-issue-skel-c1",
                                theme,
                                window,
                                cx,
                            ))),
                    )
                    .child(
                        div()
                            .w(scale.px(RAIL_WIDTH))
                            .flex_none()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .child(div().h(scale.px(64.0)).w_full().child(skeleton_shimmer(
                                "gh-issue-skel-r1",
                                theme,
                                window,
                                cx,
                            )))
                            .child(div().h(scale.px(64.0)).w_full().child(skeleton_shimmer(
                                "gh-issue-skel-r2",
                                theme,
                                window,
                                cx,
                            ))),
                    ),
            )
            .into_any_element()
    }

    fn comment_card(
        &self,
        card: IssueCommentCard<'_>,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let IssueCommentCard {
            id,
            who,
            avatar_url,
            when,
            is_author,
            source,
            body,
        } = card;
        let secondary = theme.colors.foreground.secondary;
        let avatar = ui::avatar_for_login(
            &self.context.window,
            theme,
            scale.px(18.0),
            &who,
            avatar_url.as_deref(),
            cx,
        );
        let menu_who = who.clone();
        div()
            .id(id)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    crate::hobotnica::comment_menu(
                        &this.context,
                        event.position,
                        "Issue",
                        this.number,
                        None,
                        (&menu_who, &source),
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
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.colors.foreground.primary)
                            .child(who),
                    )
                    .when(is_author, |row| {
                        row.child(ui::pill(theme, scale, "Author", secondary))
                    })
                    .child(div().flex_1())
                    .child(ui::tabular_div().child(when)),
            )
            .child(div().p_3().children(body.map(MarkdownView::view)))
            .into_any_element()
    }

    fn metadata_rail(
        &self,
        issue: &IssueDetail,
        theme: AppTheme,
        scale: UiScale,
        cx: &App,
    ) -> AnyElement {
        let secondary = theme.colors.foreground.secondary;
        let (_, state_color, state_label) = ui::issue_state(theme, &issue.state);
        let section = |title: &'static str, content: AnyElement| {
            div()
                .flex()
                .flex_col()
                .gap_1p5()
                .pb_3()
                .border_b_1()
                .border_color(theme.colors.stroke.hairline)
                .child(
                    div()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(secondary)
                        .child(title),
                )
                .child(content)
        };
        let assignees_content: AnyElement = if issue.assignees.nodes.is_empty() {
            ui::muted(theme, "Unassigned").into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .children(issue.assignees.iter().map(|actor| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(ui::avatar_for_login(
                            &self.context.window,
                            theme,
                            scale.px(16.0),
                            &actor.login,
                            actor.avatar_url.as_deref(),
                            cx,
                        ))
                        .child(
                            div()
                                .text_size(theme.ui_text(TypeScale::CAPTION))
                                .text_color(theme.colors.foreground.primary)
                                .child(actor.login.clone()),
                        )
                }))
                .into_any_element()
        };
        let labels_content: AnyElement = if issue.labels.nodes.is_empty() {
            ui::muted(theme, "None").into_any_element()
        } else {
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(
                    issue
                        .labels
                        .iter()
                        .map(|label| ui::label_pill(theme, scale, &label.name, &label.color)),
                )
                .into_any_element()
        };
        let state_content = div()
            .flex()
            .items_center()
            .gap_1p5()
            .child(ui::pill(theme, scale, state_label, state_color))
            .into_any_element();

        div()
            .w(scale.px(RAIL_WIDTH))
            .flex_none()
            .flex()
            .flex_col()
            .gap_3()
            .child(section("State", state_content))
            .child(section("Assignees", assignees_content))
            .child(section("Labels", labels_content))
            .into_any_element()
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
            return root.child(Self::loading_skeleton(theme, scale, window, cx));
        }
        let issue = match &self.issue {
            Load::Idle | Load::Loading => {
                return root.child(Self::loading_skeleton(theme, scale, window, cx));
            }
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
        let author_login = login(&issue.author).to_string();
        let author_avatar_url = issue
            .author
            .as_ref()
            .and_then(|actor| actor.avatar_url.clone());
        let header = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_b_1()
            .border_color(theme.colors.stroke.hairline)
            .child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_2()
                    .min_w(px(0.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(theme.ui_text(TypeScale::TITLE))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(issue.title.clone()),
                    )
                    .child(
                        ui::tabular_div()
                            .flex_none()
                            .text_size(theme.ui_text(TypeScale::TITLE))
                            .text_color(theme.colors.foreground.secondary)
                            .child(format!("#{}", issue.number)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .text_size(theme.ui_text(TypeScale::CAPTION))
                            .text_color(theme.colors.foreground.secondary)
                            .child(ui::pill(theme, scale, label, color))
                            .child(ui::actor_avatar(
                                &self.context.window,
                                theme,
                                scale.px(18.0),
                                &issue.author,
                                cx,
                            ))
                            .child(format!(
                                "{} opened this {}",
                                author_login,
                                ago(&issue.created_at)
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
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
                                |this, _, _, cx| this.refresh(cx),
                            )),
                    ),
            )
            .children(self.busy.clone().map(|busy| ui::muted(theme, busy)))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)));

        let description_card = self.comment_card(
            IssueCommentCard {
                id: "gh-issue-body".into(),
                who: author_login.clone(),
                avatar_url: author_avatar_url,
                when: ago(&issue.created_at),
                is_author: true,
                source: issue.body.clone(),
                body: self.body.as_ref(),
            },
            theme,
            scale,
            cx,
        );
        let comment_cards: Vec<AnyElement> = self
            .comments
            .iter()
            .enumerate()
            .map(|(ix, entry)| {
                self.comment_card(
                    IssueCommentCard {
                        id: format!("gh-issue-comment-{ix}").into(),
                        who: entry.who.clone(),
                        avatar_url: entry.avatar_url.clone(),
                        when: entry.when.clone(),
                        is_author: entry.who == author_login,
                        source: entry.source.clone(),
                        body: entry.body.as_ref(),
                    },
                    theme,
                    scale,
                    cx,
                )
            })
            .collect();

        let timeline = div()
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
            .child(description_card)
            .children(comment_cards);

        let composer_empty = self.composer.read(cx).text().trim().is_empty();
        let composer = div()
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
                        Button::new("gh-issue-composer-write", "Write")
                            .style(if !self.previewing {
                                ButtonStyle::Filled
                            } else {
                                ButtonStyle::Subtle
                            })
                            .on_click(theme, cx, |this, _, _, cx| this.set_previewing(false, cx)),
                    )
                    .child(
                        Button::new("gh-issue-composer-preview", "Preview")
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
                                Button::new("gh-issue-comment", "Comment")
                                    .style(ButtonStyle::Accent)
                                    .disabled(composer_empty || self.busy.is_some())
                                    .on_click(theme, cx, |this, _, _, cx| this.comment(cx)),
                            ),
                    ),
            );

        let rail = self.metadata_rail(&issue, theme, scale, cx);
        let conversation = div()
            .w_full()
            .mx_auto()
            .max_w(scale.px(1160.0))
            .p_3()
            .flex()
            .items_start()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(timeline)
                    .child(composer),
            )
            .child(rail);

        root.child(header)
            .child(div().flex_1().min_h_0().child(ui::scrollable(
                "gh-issue-conversation",
                &self.scroll,
                theme,
                conversation,
            )))
    }
}
