//! The Pull requests view: the repository's pull requests, and the one picked.

use crate::api::{CheckOutcome, MAX_PAGES, PullFilter, PullSummary, login};
use crate::github::{Account, GitHub, github};
use crate::pull_detail::PullDetailView;
use crate::remotes::{GitHubRemote, github_remotes};
use crate::router::{BranchPull, Open};
use crate::search_list::{
    self, Fetch, ListHost, ListKey, ListStatus, SavedList, SearchAction, SearchList,
};
use crate::ui;
use crate::util::{ago, auth_session};
use gitcomet_extension_api::{
    HostedAction, HostedMenuItem, NotificationKind, RepositoryHandle, RepositoryViewContext,
    StateSubscription, WindowHost,
};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, EmptyState, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle,
    MonoChip, ROW_HIGHLIGHT_INSET_PX,
};
use gitcomet_ui_kit::font_preferences::ui_tabular_font_features;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, ClickEvent, Context, Entity, FocusHandle, Focusable, FontWeight, KeyDownEvent,
    Pixels, SharedString, Subscription, Window, div, px,
};
use gitcomet_ui_kit::search_keys::{SearchKey, on_search_keys};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use lru::LruCache;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::rc::Rc;

/// Pull requests shown recently, kept with their tab and scroll position.
const RECENT: NonZeroUsize = NonZeroUsize::new(6).expect("six is not zero");
/// From this window width the list stays beside a pull request's files.
const WIDE_VIEWPORT: f32 = 1600.0;
/// The view's key in the workspace's saved state.
const SAVED: &str = "pulls";

pub struct PullsView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    focus: FocusHandle,
    remotes: Vec<GitHubRemote>,
    remote: usize,
    filter: PullFilter,
    drafts_only: bool,
    failing_ci_only: bool,
    rows: SearchList<PullSummary>,
    detail: Option<Entity<PullDetailView>>,
    pending_open: Option<Open>,
    /// Pull requests shown before, by remote and number.
    recent: LruCache<(String, u64), Entity<PullDetailView>>,
    viewport_width: Pixels,
    /// The branch searched for: its pull request opens once found.
    branch_search: Option<BranchPull>,
    _github: Subscription,
    _remotes: Option<StateSubscription>,
    _search: Subscription,
    _activation: Subscription,
}

/// One pull request entry handed to the searchable quick switcher.
#[derive(Clone, Debug)]
pub struct PullPickerItem {
    pub number: u64,
    pub title: String,
    pub head_ref_name: String,
    pub author: String,
    pub state: String,
    pub is_draft: bool,
}

/// How a row is drawn this frame.
#[derive(Clone, Copy)]
struct RowLook {
    theme: AppTheme,
    scale: UiScale,
    height: Pixels,
    focused: bool,
}

impl PullsView {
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
        let rows = SearchList::new("Filter PRs (Enter to search GitHub)…", cx);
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
            filter: PullFilter::Open,
            drafts_only: false,
            failing_ci_only: false,
            rows,
            detail: None,
            pending_open: None,
            recent: LruCache::new(RECENT),
            viewport_width: px(0.0),
            branch_search: None,
            _github: observe,
            _remotes: watch,
            _search: search,
            _activation: activation,
        };
        this.restore(&saved);
        let repository = this.context.repository.clone();
        let pending = crate::router::register_pulls(&repository, cx.weak_entity(), cx);
        this.rows.focus_search = crate::router::take_pending_search(&repository, cx);
        match crate::router::take_pending_branch(&repository, cx) {
            Some(branch) => this.find_branch_pull(branch, cx),
            None => this.reload(false, cx),
        }
        match (pending, saved.selected) {
            (Some(open), _) => this.open(open, cx),
            (None, Some(number)) if this.branch_search.is_none() => this.show(number, false, cx),
            _ => {}
        }
        this
    }

    pub fn remote(&self) -> Option<&GitHubRemote> {
        self.remotes.get(self.remote)
    }

    fn rows_of(this: &mut Self) -> &mut SearchList<PullSummary> {
        &mut this.rows
    }

    fn restore(&mut self, saved: &SavedList) {
        if let Some(filter) = PullFilter::ALL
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
            self.forget_details();
            self.reload(false, cx);
        }
        if !self.remotes.is_empty()
            && let Some(open) = self.pending_open.take()
        {
            self.open(open, cx);
        }
        cx.notify();
    }

    fn forget_details(&mut self) {
        self.detail = None;
        self.recent.clear();
        self.rows.deselect();
        self.rows.hidden = false;
    }

    fn fetcher(&self, cx: &App) -> Option<Fetch<PullSummary>> {
        let client = self.github.read(cx).client()?;
        let repo = self.remote()?.repo.clone();
        let filter = self.filter;
        let branch = self.branch_search.clone();
        Some(Box::new(move |cancel, query, after| {
            let client = client.with_cancel(cancel);
            let mut page = client.list_pulls(&repo, filter, query.as_deref(), after.as_deref())?;
            if let Some(branch) = branch {
                for _ in 1..MAX_PAGES {
                    if page.items.iter().any(|pull| branch.matches(pull)) {
                        break;
                    }
                    let Some(next) = page.next.as_deref() else {
                        break;
                    };
                    page.append(client.list_pulls(&repo, filter, query.as_deref(), Some(next))?);
                }
            }
            Ok(page)
        }))
    }

    fn reload(&mut self, keep_rows: bool, cx: &mut Context<Self>) {
        let session = auth_session(self.github.read(cx));
        let fetch = self.fetcher(cx);
        self.rows
            .reload(keep_rows, session, fetch, Self::rows_of, Self::loaded, cx);
    }

    /// Reloads the list, keeping its rows up until the new ones land.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        self.reload(true, cx);
    }

    fn retry(&mut self, cx: &mut Context<Self>) {
        self.reload(true, cx);
    }

    /// Appends the next page of the list.
    fn load_more(&mut self, cx: &mut Context<Self>) {
        let session = auth_session(self.github.read(cx));
        let fetch = self.fetcher(cx);
        self.rows.load_more(session, fetch, Self::rows_of, cx);
    }

    fn loaded(&mut self, cx: &mut Context<Self>) {
        if self.rows.list.ready().is_none() {
            return;
        }
        let Some(branch) = self.branch_search.take() else {
            return;
        };
        match self
            .rows
            .items()
            .iter()
            .find(|pull| branch.matches(pull))
            .map(|pull| pull.number)
        {
            Some(number) => self.show(number, true, cx),
            None => {
                let _ = self.context.window.toast(
                    NotificationKind::Warning,
                    format!(
                        "No open pull request for {}:{}.",
                        branch.repo.slug(),
                        branch.branch
                    ),
                    Vec::new(),
                    cx,
                );
            }
        }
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

    fn set_filter(&mut self, filter: PullFilter, cx: &mut Context<Self>) {
        if self.filter != filter {
            self.filter = filter;
            self.branch_search = None;
            self.reload(false, cx);
            self.persist(cx);
        }
    }

    fn toggle_drafts(&mut self, cx: &mut Context<Self>) {
        self.drafts_only = !self.drafts_only;
        self.sync_quick_filters();
        cx.notify();
    }

    fn toggle_failing_ci(&mut self, cx: &mut Context<Self>) {
        self.failing_ci_only = !self.failing_ci_only;
        self.sync_quick_filters();
        cx.notify();
    }

    fn sync_quick_filters(&mut self) {
        let drafts = self.drafts_only;
        let failing = self.failing_ci_only;
        if !drafts && !failing {
            self.rows.set_extra_filter(None);
            return;
        }
        self.rows
            .set_extra_filter(Some(Rc::new(move |pull: &PullSummary| {
                (!drafts || pull.is_draft)
                    && (!failing
                        || pull.checks().map(CheckOutcome::of_rollup) == Some(CheckOutcome::Failed))
            })));
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        if self.rows.clear_search(cx) {
            self.branch_search = None;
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
        if self.filter != PullFilter::Open {
            parts.push(self.filter.label());
        }
        if self.drafts_only {
            parts.push("Drafts");
        }
        if self.failing_ci_only {
            parts.push("Failing CI");
        }
        if self.rows.has_text() {
            parts.push("Search");
        }
        (!parts.is_empty()).then(|| SharedString::from(parts.join(" · ")))
    }

    fn set_remote(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.remote != index && index < self.remotes.len() {
            self.remote = index;
            self.forget_details();
            self.reload(false, cx);
            self.persist(cx);
        }
    }

    /// Picks pull request `open.number`, on `open.remote` when given.
    pub fn open(&mut self, open: Open, cx: &mut Context<Self>) {
        if self.remotes.is_empty() {
            self.pending_open = Some(open);
            return;
        }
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

    /// Shows pull request `number`, restoring it as it was left when it was
    /// shown recently. With `record`, Back returns to the one it replaces.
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
                let files = detail.update(cx, |detail, cx| detail.restore(cx));
                self.set_list_hidden(files, cx);
                detail
            }
            None => {
                self.set_list_hidden(false, cx);
                let context = self.context.clone();
                let owner = cx.weak_entity();
                cx.new(|cx| PullDetailView::new(context, remote, number, owner, cx))
            }
        };
        self.detail = Some(detail);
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

    /// Hides the list beside a pull request's files, unless the window is
    /// wide enough for both.
    pub fn set_list_hidden(&mut self, hidden: bool, cx: &mut Context<Self>) {
        let hidden = hidden && self.viewport_width < UiScale::current(cx).px(WIDE_VIEWPORT);
        if self.rows.hidden != hidden {
            self.rows.hidden = hidden;
            cx.notify();
        }
    }

    fn toggle_pane(&mut self, cx: &mut Context<Self>) {
        if self.detail.is_some() || self.rows.hidden {
            self.rows.hidden = !self.rows.hidden;
            cx.notify();
        }
    }

    /// Shows the list and puts the keyboard in its search field.
    pub fn request_search_focus(&mut self, cx: &mut Context<Self>) {
        self.rows.hidden = false;
        self.rows.focus_search = true;
        cx.notify();
    }

    /// Searches the selected base repository for the tracked head.
    pub(crate) fn find_branch_pull(&mut self, branch: BranchPull, cx: &mut Context<Self>) {
        if self
            .remote()
            .is_none_or(|remote| remote.repo.host != branch.repo.host)
        {
            let Some(index) = self
                .remotes
                .iter()
                .position(|remote| remote.repo.host == branch.repo.host)
            else {
                return;
            };
            self.set_remote(index, cx);
        }
        self.filter = PullFilter::Open;
        self.rows.set_query(format!("head:{}", branch.branch), cx);
        self.rows.hidden = false;
        self.branch_search = Some(branch);
        self.reload(false, cx);
        self.persist(cx);
    }

    /// Loaded pull requests for the searchable quick switcher.
    pub fn loaded_pulls(&self) -> Vec<PullPickerItem> {
        self.rows
            .items()
            .iter()
            .map(|pull| PullPickerItem {
                number: pull.number,
                title: pull.title.clone(),
                head_ref_name: pull.head_ref_name.clone(),
                author: login(&pull.author).to_string(),
                state: pull.state.clone(),
                is_draft: pull.is_draft,
            })
            .collect()
    }

    fn search_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.rows.search_event(cx) {
            SearchAction::None => {}
            SearchAction::Reload => {
                self.branch_search = None;
                self.reload(false, cx);
            }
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
                    if let Some(detail) = &self.detail {
                        let focus = detail.read(cx).focus_handle().clone();
                        window.focus(&focus, cx);
                    }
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
        let status_pills = [
            (PullFilter::Open, "Open"),
            (PullFilter::Merged, "Merged"),
            (PullFilter::Closed, "Closed"),
        ]
        .into_iter()
        .map(|(filter, label)| {
            let active = match filter {
                PullFilter::Open => matches!(
                    self.filter,
                    PullFilter::Open | PullFilter::Mine | PullFilter::ReviewRequested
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
            Button::new(format!("gh-pulls-status-{filter:?}"), text)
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
            Button::new("gh-pulls-remote-menu", remote_label)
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
                    None => "Pull requests".to_string(),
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
                    .children(self.rows.busy_indicator("gh-pulls-busy", theme, scale)),
            );

        let quick_chip = |id: &'static str,
                          label: &'static str,
                          active: bool,
                          on_click: fn(&mut Self, &mut Context<Self>),
                          cx: &mut Context<Self>| {
            Button::new(id, label)
                .style(if active {
                    ButtonStyle::Filled
                } else {
                    ButtonStyle::Subtle
                })
                .on_click(theme, cx, move |this, _, _, cx| on_click(this, cx))
        };

        let mine_active = self.filter == PullFilter::Mine;
        let review_active = self.filter == PullFilter::ReviewRequested;
        let quick_filters = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_1()
            .px(scale.px(3.0))
            .child(quick_chip(
                "gh-pulls-chip-mine",
                "Mine",
                mine_active,
                |this, cx| {
                    let next = if this.filter == PullFilter::Mine {
                        PullFilter::Open
                    } else {
                        PullFilter::Mine
                    };
                    this.set_filter(next, cx);
                },
                cx,
            ))
            .child(quick_chip(
                "gh-pulls-chip-review",
                "Review requested",
                review_active,
                |this, cx| {
                    let next = if this.filter == PullFilter::ReviewRequested {
                        PullFilter::Open
                    } else {
                        PullFilter::ReviewRequested
                    };
                    this.set_filter(next, cx);
                },
                cx,
            ))
            .child(quick_chip(
                "gh-pulls-chip-drafts",
                "Drafts",
                self.drafts_only,
                Self::toggle_drafts,
                cx,
            ))
            .child(quick_chip(
                "gh-pulls-chip-failing",
                "Failing CI",
                self.failing_ci_only,
                Self::toggle_failing_ci,
                cx,
            ));

        let band2 = div()
            .flex()
            .flex_col()
            .gap_1()
            .child(self.rows.search_bar(
                "gh-pulls-clear-search",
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
            focused: self.rows.cursor_visible(&self.focus, window, cx),
        };
        let host = self.context.window.clone();
        range
            .filter_map(|index| {
                let pull = self.rows.row(index)?;
                Some(pull_row(&host, &self.rows, pull, look, cx))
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
                .icon(ui::ICON_PULL)
                .subtitle("Add a github.com remote to this repository to browse pull requests.")
                .render(scale)
                .size_full()
                .into_any_element();
        }
        if self.rows.session != auth_session(self.github.read(cx)) {
            return search_list::placeholder_rows(theme, scale, row_height(scale), window, cx);
        }
        self.rows.content(
            "gh-pulls-list",
            "pull requests",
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

/// Two lines: 18px author avatar, `#num`, title, state glyph & CI on line 1;
/// author, branch MonoChip, review badge, comments and relative time on line 2.
fn pull_row(
    window: &WindowHost,
    rows: &SearchList<PullSummary>,
    pull: &PullSummary,
    look: RowLook,
    cx: &mut Context<PullsView>,
) -> AnyElement {
    let RowLook {
        theme,
        scale,
        height,
        focused,
    } = look;
    let number = pull.number;
    let selected = rows.selected == Some(number);
    let (state_icon, state_color, state_label) = ui::pull_state(theme, &pull.state, pull.is_draft);
    let secondary = theme.colors.foreground.secondary;
    let title: SharedString = pull.title.clone().into();
    let checks = pull.checks().map(CheckOutcome::of_rollup);
    let comments = pull.comments.total_count;
    let author_name = login(&pull.author);
    let updated = ago(&pull.updated_at);
    let avatar = ui::actor_avatar(window, theme, scale.px(18.0), &pull.author, cx);
    let branch_chip = (!pull.head_ref_name.is_empty()).then(|| {
        MonoChip::new(pull.head_ref_name.clone())
            .icon("icons/git_branch.svg")
            .render(theme, scale)
            .max_w(scale.px(130.0))
            .overflow_hidden()
            .truncate()
    });
    let row = div()
        .id(("gh-pull", number))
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
                    .id(("gh-pull-title", number))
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
                    .id(("gh-pull-state", number))
                    .flex_none()
                    .child(ui::icon(state_icon, state_color, scale.scale_f32(14.0)))
                    .gitcomet_tooltip(theme, state_label.into()),
            )
            .children(checks.map(|outcome| {
                let (_, _, label) = ui::check_look(theme, outcome);
                div()
                    .id(("gh-pull-checks", number))
                    .flex_none()
                    .child(ui::checks_indicator(
                        ("gh-pull-checks-spinner", number),
                        theme,
                        outcome,
                        scale.scale_f32(14.0),
                    ))
                    .gitcomet_tooltip(theme, label.into())
            })),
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
                    .children(branch_chip)
                    .children(
                        pull.review_decision
                            .as_deref()
                            .and_then(|decision| ui::review_badge(theme, scale, decision)),
                    ),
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

impl Focusable for PullsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ListHost for PullsView {
    const ID: &'static str = "gh-pulls-actions";
    const NEW_LABEL: &'static str = "New pull request";
    const REFRESH_TOOLTIP: &'static str = "Refresh pull requests (R)";

    fn find(repository: &RepositoryHandle, cx: &App) -> Option<Entity<Self>> {
        crate::router::pulls_view(repository, cx)
    }

    fn status(&self) -> ListStatus {
        ListStatus {
            busy: self.rows.busy(),
            can_create: self.remote().is_some(),
            list_hidden: (self.detail.is_some() || self.rows.hidden).then_some(self.rows.hidden),
            web_url: self
                .remote()
                .map(|remote| format!("{}/pulls", remote.repo.web_url())),
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        crate::dialogs::create_pull_for_head(&self.context.window, &self.context.repository, cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload(true, cx);
        if let Some(detail) = &self.detail {
            detail.update(cx, |detail, cx| detail.reload(false, cx));
        }
    }

    fn toggle_list(&mut self, cx: &mut Context<Self>) {
        self.toggle_pane(cx);
    }
}

impl Render for PullsView {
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
        self.viewport_width = window.viewport_size().width;
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let detail = match &self.detail {
            Some(detail) => div().size_full().child(detail.clone()).into_any_element(),
            None => {
                let mut empty = EmptyState::new(theme, "Pick a pull request")
                    .icon(ui::ICON_PULL)
                    .subtitle(
                        "Inspect conversation, checks, and changed files without leaving the workspace.",
                    )
                    .shortcuts(vec![
                        ("↑ ↓".into(), "Navigate".into()),
                        ("/".into(), "Search".into()),
                        ("R".into(), "Refresh".into()),
                    ]);
                if self.remote().is_some() {
                    empty = empty.action(
                        Button::new("gh-pulls-empty-new", "New pull request")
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
                "gh-pulls-show",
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
                "gh-pulls-resize",
                theme,
                scale,
                Self::rows_of,
                Self::persist,
                cx,
            )
        });
        let root = div()
            .id("gh-pulls-view")
            .track_focus(&self.focus)
            .key_context("GitHubPulls")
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
