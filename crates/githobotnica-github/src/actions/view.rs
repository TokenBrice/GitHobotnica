//! Repository workflow runs and the selected run workspace.

mod refresh;

use self::refresh::{Refresh, Targets, at_least_as_new, matches_filter};
use super::OpenActions;
use super::api::{Workflow, WorkflowRun, WorkflowRunFilter, WorkflowRunsPage};
use super::dispatch::open_dispatch_dialog;
use super::run_detail::{RunDetailEvent, RunDetailView};
use super::style::{ActionState, branch_chip, duration_between, format_duration_secs};
use crate::api::{self, Client};
use crate::github::{Account, CancellableTask, GitHub, github, spawn_work_cancellable};
use crate::remotes::{GitHubRemote, RepoRef, github_remotes};
use crate::search_list::{self, ListHost, ListKey, ListStatus, PaneResize, SavedList, Step};
use crate::ui::{self, Load};
use crate::util::{ago, auth_session, parse_timestamp};
use gitcomet_core::branch_name::is_valid_branch_name;
use gitcomet_extension_api::{
    HostedAction, HostedMenuItem, NotificationKind, RepositoryHandle, RepositoryViewContext,
    StateSubscription,
};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Button, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle, ROW_HIGHLIGHT_INSET_PX,
    ResizeGripAxis, Segment, SegmentedControl, TextInput, TextInputOptions, resize_grip,
};
use gitcomet_ui_kit::font_preferences::tabular_numerals_features;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Context, CursorStyle, DragMoveEvent, DragMoveRefresh, Entity, FocusHandle,
    Focusable, FontWeight, KeyDownEvent, MouseButton, MouseDownEvent, MouseUpEvent, Pixels, Point,
    ScrollStrategy, Subscription, Task, UniformListScrollHandle, Window, div, point, uniform_list,
};
use gitcomet_ui_kit::smooth_scroll::{SmoothScrollAxis, SmoothScrollElement};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::window_focus::keyboard_focus_shown;
use gitcomet_ui_kit::{Scrollbar, ScrollbarAxis, restrict_scroll_to_vertical_axis};
use lru::LruCache;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::time::{SystemTime, UNIX_EPOCH};

const SAVED: &str = "actions";
const RECENT: NonZeroUsize = NonZeroUsize::new(6).expect("six is not zero");
const HISTORY: usize = 50;
const WIDE_VIEWPORT: f32 = 1500.0;
const EVENTS: [Option<&str>; 6] = [
    None,
    Some("pull_request"),
    Some("push"),
    Some("workflow_dispatch"),
    Some("schedule"),
    Some("release"),
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum StatusFilter {
    #[default]
    All,
    Running,
    Failed,
    Passed,
}

impl StatusFilter {
    // Saved filters retain the values used before Running and Failed became client-side filters.
    const OPTIONS: [(Self, &'static str, Option<&'static str>); 4] = [
        (Self::All, "All", None),
        (Self::Running, "Running", Some("in_progress")),
        (Self::Failed, "Failed", Some("failure")),
        (Self::Passed, "Passed", Some("success")),
    ];

    fn server_status(self) -> Option<&'static str> {
        (self == Self::Passed).then_some("success")
    }

    fn matches(self, run: &WorkflowRun) -> bool {
        match self {
            Self::All => true,
            Self::Running => state_of(run).is_active(),
            Self::Failed => matches!(
                state_of(run),
                ActionState::Failure
                    | ActionState::TimedOut
                    | ActionState::Cancelled
                    | ActionState::ActionRequired
            ),
            Self::Passed => state_of(run) == ActionState::Success,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Scope {
    Branch(String),
    Commit(String),
}

impl Scope {
    fn branch(query: &str) -> Option<Self> {
        is_valid_branch_name(query).then(|| Self::Branch(query.into()))
    }

    fn label(&self) -> String {
        match self {
            Self::Branch(branch) => format!("Branch {branch} ×"),
            Self::Commit(sha) => format!("Commit {} ×", sha.chars().take(7).collect::<String>()),
        }
    }
}

fn is_commit_query(query: &str) -> bool {
    (7..=40).contains(&query.len()) && query.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn sha_matches(sha: &str, prefix: &str) -> bool {
    crate::git::is_oid(sha)
        && sha
            .get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

fn loaded_commit(query: &str, runs: &[WorkflowRun]) -> Option<Scope> {
    let mut matches = runs
        .iter()
        .map(|run| &run.head_sha)
        .filter(|sha| sha_matches(sha, query));
    let first = matches.next()?;
    matches
        .all(|sha| sha.eq_ignore_ascii_case(first))
        .then(|| Scope::Commit(first.to_ascii_lowercase()))
}

fn resolve_scope(client: &Client, repo: &RepoRef, query: &str) -> api::Result<Option<Scope>> {
    // GitHub's commits endpoint also resolves branch names, including hex-only names.
    Ok(match client.resolve_commit_sha(repo, query)? {
        Some(sha) if sha_matches(&sha, query) => Some(Scope::Commit(sha.to_ascii_lowercase())),
        _ => Scope::branch(query),
    })
}

fn state_of(run: &WorkflowRun) -> ActionState {
    ActionState::from_api(
        run.status.as_deref().unwrap_or(""),
        run.conclusion.as_deref(),
    )
}

fn matches_run(run: &WorkflowRun, needle: &str) -> bool {
    [
        Some(run.display_title.as_str()),
        run.name.as_deref(),
        run.head_branch.as_deref(),
        run.actor.as_ref().map(|actor| actor.login.as_str()),
        Some(run.head_sha.as_str()),
    ]
    .into_iter()
    .flatten()
    .any(|value| value.to_lowercase().contains(needle))
}

#[derive(Clone, PartialEq, Eq)]
struct RunTarget {
    remote: String,
    repo: RepoRef,
    run_id: u64,
    job_id: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
struct HistoryEntry {
    remote: String,
    repo: RepoRef,
    scope: Option<Scope>,
    selection: Option<(u64, Option<u64>)>,
}

struct Detail {
    view: Entity<RunDetailView>,
    _events: Subscription,
}

pub struct ActionsView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    session: Option<u64>,
    remotes: Vec<GitHubRemote>,
    remote: usize,
    workflows: Load<Vec<Workflow>>,
    workflow: Option<u64>,
    status: StatusFilter,
    event: Option<&'static str>,
    scope: Option<Scope>,
    scope_read: Option<CancellableTask>,
    runs: Load<WorkflowRunsPage>,
    runs_error: Option<String>,
    runs_read: Option<CancellableTask>,
    workflows_read: Option<CancellableTask>,
    runs_generation: u64,
    refresh: Refresh,
    active: bool,
    poll: Option<Task<()>>,
    extra_polls: u8,
    reload_runs: bool,
    reload_workflows: bool,
    refresh_detail: bool,
    visible: bool,
    auto_select: bool,
    focus_failure: Option<u64>,
    pending_open: Option<OpenActions>,
    pending_dispatch: bool,
    input: Entity<TextInput>,
    needle: String,
    filtered: Vec<usize>,
    cursor: Option<u64>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
    detail_focus: FocusHandle,
    selected: Option<RunTarget>,
    detail: Option<Detail>,
    recent: LruCache<(String, u64), Detail>,
    history: Vec<HistoryEntry>,
    history_index: usize,
    viewport_width: f32,
    pane_override: Option<bool>,
    pane_width: f32,
    resize: Option<(Pixels, f32)>,
    _activation: Subscription,
    _account: Subscription,
    _remotes: Option<StateSubscription>,
    _input: Subscription,
}

impl ActionsView {
    pub fn new(
        context: RepositoryViewContext,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let github = github(cx);
        let session = auth_session(github.read(cx));
        let account = cx.observe(&github, |this, _, cx| this.account_changed(cx));
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            this.active = window.is_window_active();
            if this.active {
                this.resume_poll(cx);
            } else {
                this.poll = None;
            }
            if this.visible {
                cx.notify();
            }
        });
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
                    let _ = view.update(cx, |this, cx| this.remotes_changed(remotes.clone(), cx));
                },
                cx,
            )
            .ok();
        let input = cx.new(|cx| {
            TextInput::new_inert(
                TextInputOptions {
                    placeholder: "Filter by branch, title, actor, or SHA…".into(),
                    leading_icon: Some(ui::ICON_SEARCH),
                    ..TextInputOptions::default()
                },
                cx,
            )
        });
        let search = cx.observe_in(&input, window, |this, _, window, cx| {
            this.search_changed(window, cx)
        });
        let saved = search_list::saved(&context, SAVED, cx);
        let remote = remotes
            .iter()
            .position(|remote| Some(&remote.remote) == saved.remote.as_ref())
            .unwrap_or_default();
        let status = StatusFilter::OPTIONS
            .iter()
            .find_map(|(status, _, value)| (*value == saved.filter.as_deref()).then_some(*status))
            .unwrap_or_default();
        let (pending, dispatch) =
            crate::router::register_actions(&context.repository, cx.weak_entity(), cx);
        let initial = pending.or_else(|| {
            Some(OpenActions::Run {
                remote: saved.remote,
                run_id: saved.selected?,
                job_id: None,
            })
        });
        let mut this = Self {
            context,
            github,
            session,
            remotes,
            remote,
            workflows: Load::Idle,
            workflow: None,
            status,
            event: None,
            scope: None,
            scope_read: None,
            runs: Load::Idle,
            runs_error: None,
            runs_read: None,
            workflows_read: None,
            runs_generation: 0,
            refresh: Refresh::default(),
            active: window.is_window_active(),
            poll: None,
            extra_polls: 0,
            reload_runs: true,
            reload_workflows: true,
            refresh_detail: false,
            visible: false,
            auto_select: false,
            focus_failure: None,
            pending_open: None,
            pending_dispatch: dispatch,
            input,
            needle: String::new(),
            filtered: Vec::new(),
            cursor: None,
            scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            detail_focus: cx.focus_handle(),
            selected: None,
            detail: None,
            recent: LruCache::new(RECENT),
            history: Vec::new(),
            history_index: 0,
            viewport_width: UiScale::current(cx)
                .design_units_from_pixels(window.viewport_size().width),
            pane_override: None,
            pane_width: saved.width.unwrap_or(340.0).clamp(300.0, 640.0),
            resize: None,
            _activation: activation,
            _account: account,
            _remotes: watch,
            _input: search,
        };
        if let Some(target) = initial {
            this.open(target, cx);
        }
        this
    }

    fn remote(&self) -> Option<&GitHubRemote> {
        self.remotes.get(self.remote)
    }

    fn items(&self) -> &[WorkflowRun] {
        self.runs.ready().map_or(&[], |page| page.runs.as_slice())
    }

    fn persist(&self, cx: &mut Context<Self>) {
        search_list::save(
            &self.context,
            SAVED,
            &SavedList {
                filter: StatusFilter::OPTIONS
                    .iter()
                    .find_map(|(status, _, value)| (*status == self.status).then_some(*value))
                    .flatten()
                    .map(str::to_owned),
                remote: self.remote().map(|remote| remote.remote.clone()),
                selected: self.selected.as_ref().map(|target| target.run_id),
                width: Some(self.pane_width),
            },
            cx,
        );
    }

    fn account_changed(&mut self, cx: &mut Context<Self>) {
        let session = auth_session(self.github.read(cx));
        if self.session != session {
            self.session = session;
            self.detail = None;
            self.recent.clear();
            self.reset_remote_data(cx);
        }
        cx.notify();
    }

    fn remotes_changed(&mut self, remotes: Vec<GitHubRemote>, cx: &mut Context<Self>) {
        let previous = self.remote().cloned();
        self.recent.retain(|(name, _), _| {
            self.remotes
                .iter()
                .find(|remote| &remote.remote == name)
                .map(|remote| &remote.repo)
                == remotes
                    .iter()
                    .find(|remote| &remote.remote == name)
                    .map(|remote| &remote.repo)
        });
        self.remotes = remotes;
        self.remote = previous
            .as_ref()
            .and_then(|previous| {
                self.remotes
                    .iter()
                    .position(|remote| remote.remote == previous.remote)
            })
            .unwrap_or_default();
        let address = |remote: &GitHubRemote| (remote.remote.clone(), remote.repo.clone());
        if self.remote().map(address) != previous.as_ref().map(address) {
            self.detail = None;
            self.selected = None;
            self.workflow = None;
            self.auto_select = false;
            self.scope = None;
            self.clear_search(cx);
            self.reset_remote_data(cx);
        }
        if let Some(target) = self.pending_open.take() {
            self.open(target, cx);
        }
        cx.notify();
    }

    fn switch_remote(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.remote == index {
            return;
        }
        self.cache_detail(cx);
        self.remote = index;
        self.selected = None;
        self.workflow = None;
        self.auto_select = false;
        self.scope = None;
        self.clear_search(cx);
        self.reset_remote_data(cx);
        self.persist(cx);
    }

    fn reset_remote_data(&mut self, cx: &mut Context<Self>) {
        self.cancel_runs();
        self.refresh = Refresh::default();
        self.workflows_read = None;
        self.scope_read = None;
        self.extra_polls = 0;
        self.runs = Load::Idle;
        self.workflows = Load::Idle;
        self.reload_workflows = true;
        self.reload_runs = true;
        self.runs_error = None;
        self.cursor = None;
        self.refilter();
        self.start_reads(cx);
    }

    fn start_reads(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            return;
        }
        if self.reload_workflows {
            self.read_workflows(cx);
        }
        if self.reload_runs {
            let pages = self
                .runs
                .ready()
                .map_or(1, |page| page.next_page.saturating_sub(1).clamp(1, 3));
            self.read_runs(1, pages, false, cx);
        }
        self.schedule_poll(cx);
    }

    fn read_workflows(&mut self, cx: &mut Context<Self>) {
        let (Some(client), Some(remote)) = (self.github.read(cx).client(), self.remote()) else {
            return;
        };
        let repo = remote.repo.clone();
        let session = client.session();
        self.reload_workflows = false;
        if self.workflows.ready().is_none() {
            self.workflows = Load::Loading;
        }
        self.workflows_read = Some(spawn_work_cancellable(
            cx,
            move |cancel| client.with_cancel(cancel).list_workflows(&repo),
            move |this, result, cx| {
                this.workflows_read = None;
                if auth_session(this.github.read(cx)) == Some(session) {
                    match result {
                        Ok(workflows) => this.workflows = Load::Ready(workflows),
                        Err(error) if this.workflows.ready().is_none() => {
                            this.workflows = Load::Failed(error.to_string().into());
                        }
                        Err(_) => {}
                    }
                }
                cx.notify();
            },
        ));
    }

    fn filter(&self) -> WorkflowRunFilter {
        WorkflowRunFilter {
            workflow_id: self.workflow,
            status: self.status.server_status().map(str::to_owned),
            event: self.event.map(str::to_owned),
            branch: match &self.scope {
                Some(Scope::Branch(branch)) => Some(branch.clone()),
                _ => None,
            },
            head_sha: match &self.scope {
                Some(Scope::Commit(sha)) => Some(sha.clone()),
                _ => None,
            },
            ..WorkflowRunFilter::default()
        }
    }

    fn cancel_runs(&mut self) {
        self.runs_generation += 1;
        self.runs_read = None;
        self.poll = None;
    }

    fn read_runs(
        &mut self,
        first_page: u32,
        last_page: u32,
        background: bool,
        cx: &mut Context<Self>,
    ) {
        let (Some(client), Some(remote)) = (self.github.read(cx).client(), self.remote()) else {
            return;
        };
        let repo = remote.repo.clone();
        let session = client.session();
        let filter = self.filter();
        let status = self.status;
        let targets = (first_page == 1).then(|| {
            Targets::new(
                self.runs.ready(),
                self.detail
                    .as_ref()
                    .map(|detail| detail.view.read(cx).run_id()),
                self.refresh.after,
                if background {
                    filter.head_sha.as_deref()
                } else {
                    None
                },
            )
        });
        self.cancel_runs();
        let generation = self.runs_generation;
        self.reload_runs = false;
        if !background {
            self.runs_error = None;
        }
        if self.runs.ready().is_none() && !background {
            self.runs = Load::Loading;
        }
        self.runs_read = Some(spawn_work_cancellable(
            cx,
            move |cancel| {
                let client = client.with_cancel(cancel);
                let mut page = read_run_pages(
                    &client,
                    &repo,
                    &filter,
                    status,
                    first_page..=last_page,
                    background,
                )?;
                let after = targets.and_then(|targets| {
                    targets.update(&client, &repo, &filter, &mut page, background)
                });
                Ok::<_, api::ApiError>((page, after))
            },
            move |this, result, cx| {
                if this.runs_generation != generation
                    || auth_session(this.github.read(cx)) != Some(session)
                {
                    return;
                }
                this.runs_read = None;
                if first_page == 1 {
                    this.refresh.finished(result.is_ok());
                }
                match (result, &mut this.runs) {
                    (Ok((more, _)), Load::Ready(page)) if first_page > 1 => append_page(page, more),
                    (Ok((fresh, after)), runs) => {
                        this.refresh.after = after;
                        this.runs_error = None;
                        if let Load::Ready(page) = runs {
                            refresh_pages(page, fresh);
                        } else {
                            *runs = Load::Ready(fresh);
                        }
                    }
                    (Err(error), Load::Ready(_)) => this.runs_error = Some(error.to_string()),
                    (Err(error), runs) => *runs = Load::Failed(error.to_string().into()),
                }
                this.runs_loaded(cx);
            },
        ));
        cx.notify();
    }

    fn runs_loaded(&mut self, cx: &mut Context<Self>) {
        self.refilter();
        if self.runs.ready().is_some()
            && std::mem::take(&mut self.auto_select)
            && let Some(index) = commit_selection(self.items(), &self.filtered)
        {
            let id = self.items()[index].id;
            let failed = state_of(&self.items()[index]).is_failure();
            self.show(id, None, false, cx);
            self.focus_failure = failed.then_some(id);
            if let Some(entry) = self.history.get_mut(self.history_index.saturating_sub(1)) {
                entry.selection = Some((id, None));
            }
            self.pane_override = Some(false);
        }
        let run = self
            .selected
            .as_ref()
            .and_then(|target| self.items().iter().find(|run| run.id == target.run_id))
            .cloned();
        if let (Some(run), Some(detail)) = (run, &self.detail) {
            detail
                .view
                .update(cx, |detail, cx| detail.set_run_summary(run, cx));
        }
        self.schedule_poll(cx);
        cx.notify();
    }

    fn can_poll(&self) -> bool {
        self.visible
            && self.active
            && self.remote().is_some()
            && self.session.is_some()
            && self.runs_read.is_none()
    }

    fn resume_poll(&mut self, cx: &mut Context<Self>) {
        if self.can_poll() && !self.reload_runs && self.refresh.due_on_resume() {
            self.poll_tick(cx);
        } else {
            self.schedule_poll(cx);
        }
    }

    fn schedule_poll(&mut self, cx: &mut Context<Self>) {
        if !self.can_poll() || self.poll.is_some() {
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        let live = self.items().iter().any(|run| state_of(run).is_active());
        let interval =
            self.refresh
                .interval(self.extra_polls > 0, live, client.background_paused());
        self.poll = Some(cx.spawn(async move |view, cx| {
            cx.background_executor().timer(interval).await;
            let _ = view.update(cx, Self::poll_tick);
        }));
    }

    fn poll_tick(&mut self, cx: &mut Context<Self>) {
        self.poll = None;
        if !self.can_poll() {
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        if client.background_paused() {
            self.schedule_poll(cx);
            cx.notify();
            return;
        }
        self.extra_polls = self.extra_polls.saturating_sub(1);
        self.read_runs(1, 1, true, cx);
    }

    fn reload(&mut self, keep_rows: bool, cx: &mut Context<Self>) {
        self.cancel_runs();
        if !keep_rows {
            self.refresh = Refresh::default();
            self.runs = Load::Idle;
            self.runs_error = None;
            self.cursor = None;
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            self.refilter();
        }
        self.reload_runs = true;
        self.start_reads(cx);
        cx.notify();
    }

    /// Refreshes workflows, runs and the selected run.
    pub fn load(&mut self, cx: &mut Context<Self>) {
        self.reload_workflows = true;
        self.reload(true, cx);
        if self.visible
            && let Some(detail) = &self.detail
        {
            detail.view.update(cx, |detail, cx| detail.refresh(cx));
        } else {
            self.refresh_detail = self.detail.is_some();
        }
    }

    pub fn suspend_reads(&mut self, cx: &mut Context<Self>) {
        self.visible = false;
        self.reload_runs |= self.runs_read.is_some() && self.runs.ready().is_none();
        self.cancel_runs();
        self.reload_workflows |= self.workflows_read.take().is_some();
        self.scope_read = None;
        for detail in self
            .detail
            .iter()
            .chain(self.recent.iter().map(|(_, detail)| detail))
        {
            detail
                .view
                .update(cx, |detail, cx| detail.suspend_reads(cx));
        }
    }

    fn load_more(&mut self, cx: &mut Context<Self>) {
        if self.visible
            && self.runs_read.is_none()
            && let Some(page) = self.runs.ready().filter(|page| page.has_more)
        {
            self.read_runs(page.next_page, page.next_page, false, cx);
        }
    }

    /// Opens a run or scopes the list to a commit and selects its first run.
    pub fn open(&mut self, target: OpenActions, cx: &mut Context<Self>) {
        let name = match &target {
            OpenActions::Run { remote, .. } | OpenActions::Commit { remote, .. } => remote,
        };
        match name {
            Some(name) => {
                let Some(index) = self
                    .remotes
                    .iter()
                    .position(|remote| &remote.remote == name)
                else {
                    self.pending_open = Some(target);
                    return;
                };
                self.record_history();
                self.switch_remote(index, cx);
            }
            None if self.remote().is_none() => {
                self.pending_open = Some(target);
                return;
            }
            None => self.record_history(),
        }
        self.pending_open = None;
        self.auto_select = false;
        match target {
            OpenActions::Run { run_id, job_id, .. } => self.show(run_id, job_id, true, cx),
            OpenActions::Commit { head_sha, .. } => {
                self.cache_detail(cx);
                self.selected = None;
                self.workflow = None;
                self.status = StatusFilter::All;
                self.event = None;
                self.clear_search(cx);
                self.scope = Some(Scope::Commit(head_sha));
                self.auto_select = true;
                self.record_history();
                self.persist(cx);
                self.reload(false, cx);
            }
        }
    }

    pub fn open_dispatch(&mut self, cx: &mut Context<Self>) {
        self.pending_dispatch = true;
        if matches!(self.workflows, Load::Failed(_)) {
            self.reload_workflows = true;
            self.start_reads(cx);
        }
        cx.notify();
    }

    fn dispatch_ready(&mut self, cx: &mut Context<Self>) {
        if !self.visible {
            self.pending_dispatch = true;
            return;
        }
        let (Some(remote), Some(workflows)) = (self.remote().cloned(), self.workflows.ready())
        else {
            return;
        };
        let branch = self
            .context
            .window
            .state(cx)
            .ok()
            .and_then(|state| {
                state
                    .repos
                    .iter()
                    .find(|repo| repo.id == self.context.repository.repo_id())?
                    .head_branch
                    .ready()
                    .filter(|branch| !branch.is_empty() && branch.as_str() != "HEAD")
                    .cloned()
            })
            .or_else(|| remote.default_branch.clone())
            .unwrap_or_default();
        let view = cx.weak_entity();
        open_dispatch_dialog(
            &self.context,
            remote.clone(),
            workflows.clone(),
            self.workflow,
            branch,
            move |run_id, cx| {
                let _ = view.update(cx, |this, cx| {
                    if this.remote() == Some(&remote) {
                        this.workflow_dispatched(run_id, cx);
                    }
                });
            },
            cx,
        );
    }

    fn workflow_dispatched(&mut self, run_id: Option<u64>, cx: &mut Context<Self>) {
        if let Some(run_id) = run_id {
            self.show(run_id, None, true, cx);
        }
        self.extra_polls = 3;
        self.reload(true, cx);
    }

    fn cache_detail(&mut self, cx: &mut Context<Self>) {
        if let Some(detail) = self.detail.take() {
            let key = detail.view.update(cx, |detail, cx| {
                detail.suspend_reads(cx);
                (detail.remote_name().into(), detail.run_id())
            });
            self.recent.put(key, detail);
        }
    }

    fn show(&mut self, run_id: u64, job_id: Option<u64>, record: bool, cx: &mut Context<Self>) {
        let Some(remote) = self.remote() else {
            return;
        };
        let target = RunTarget {
            remote: remote.remote.clone(),
            repo: remote.repo.clone(),
            run_id,
            job_id,
        };
        self.auto_select = false;
        self.focus_failure = None;
        if let Some(index) = self.position(run_id) {
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
        self.cursor = Some(run_id);
        if self.selected.as_ref().is_some_and(|previous| {
            previous.remote == target.remote && previous.run_id == target.run_id
        }) {
            if let Some(detail) = &self.detail {
                detail
                    .view
                    .update(cx, |detail, cx| detail.select_job(job_id, cx));
            }
        } else {
            self.cache_detail(cx);
            self.pane_override = None;
        }
        self.selected = Some(target);
        if record {
            self.record_history();
        }
        self.persist(cx);
        cx.notify();
    }

    fn mount_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(target), Some(remote)) = (self.selected.as_ref(), self.remote().cloned()) else {
            return;
        };
        if self.detail.is_some() || self.session.is_none() {
            return;
        }
        let run = self
            .items()
            .iter()
            .find(|run| run.id == target.run_id)
            .cloned();
        let (run_id, job_id) = (target.run_id, target.job_id);
        let key = (target.remote.clone(), run_id);
        self.detail = Some(if let Some(detail) = self.recent.pop(&key) {
            detail.view.update(cx, |detail, cx| {
                if let Some(run) = run {
                    detail.set_run_summary(run, cx);
                }
                detail.select_job(job_id, cx);
            });
            detail
        } else {
            let context = self.context.clone();
            let view =
                cx.new(|cx| RunDetailView::new(context, remote, run_id, run, job_id, window, cx));
            let events = cx.subscribe_in(&view, window, Self::detail_event);
            Detail {
                view,
                _events: events,
            }
        });
        if self.focus_failure.take() == Some(run_id)
            && job_id.is_none()
            && let Some(detail) = &self.detail
        {
            detail
                .view
                .update(cx, |view, cx| view.focus_first_failure(cx));
        }
    }

    fn detail_event(
        &mut self,
        detail: &Entity<RunDetailView>,
        event: &RunDetailEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            RunDetailEvent::BackToRuns
                if self
                    .detail
                    .as_ref()
                    .is_some_and(|active| active.view == *detail) =>
            {
                self.pane_override = Some(false);
                window.focus(&self.focus, cx);
                cx.notify();
            }
            RunDetailEvent::BackToRuns => {}
            RunDetailEvent::RunMutated(run_id) => {
                let detail = detail.read(cx);
                if detail.run_id() == *run_id
                    && self
                        .remote()
                        .is_some_and(|remote| remote.remote == detail.remote_name())
                {
                    self.reload(true, cx);
                }
            }
            RunDetailEvent::RunUpdated(run) => {
                let run: &WorkflowRun = run;
                if self
                    .detail
                    .as_ref()
                    .is_none_or(|active| active.view != *detail)
                    || self.session != auth_session(self.github.read(cx))
                    || detail.read(cx).run_id() != run.id
                {
                    return;
                }
                if let Load::Ready(page) = &mut self.runs
                    && let Some(row) = page.runs.iter_mut().find(|row| row.id == run.id)
                    && at_least_as_new(run, row)
                    && row != run
                {
                    *row = run.clone();
                    self.refilter();
                    self.schedule_poll(cx);
                    cx.notify();
                }
            }
        }
    }

    fn record_history(&mut self) {
        let Some(remote) = self.remote() else { return };
        let entry = HistoryEntry {
            remote: remote.remote.clone(),
            repo: remote.repo.clone(),
            scope: self.scope.clone(),
            selection: self
                .selected
                .as_ref()
                .map(|target| (target.run_id, target.job_id)),
        };
        if self.history_index > 0 && self.history[self.history_index - 1] == entry {
            return;
        }
        self.history.truncate(self.history_index);
        self.history.push(entry);
        if self.history.len() > HISTORY {
            self.history.remove(0);
        }
        self.history_index = self.history.len();
    }

    fn history_remote(&self, entry: &HistoryEntry) -> Option<usize> {
        self.remotes
            .iter()
            .position(|remote| remote.remote == entry.remote && remote.repo == entry.repo)
    }

    pub fn can_back(&self) -> bool {
        self.history[..self.history_index.saturating_sub(1)]
            .iter()
            .any(|entry| self.history_remote(entry).is_some())
    }

    pub fn can_forward(&self) -> bool {
        self.history[self.history_index..]
            .iter()
            .any(|entry| self.history_remote(entry).is_some())
    }

    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        let end = self.history_index.saturating_sub(1);
        for index in (0..end).rev() {
            if self.show_history(index, cx) {
                break;
            }
        }
    }

    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        for index in self.history_index..self.history.len() {
            if self.show_history(index, cx) {
                break;
            }
        }
    }

    fn show_history(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        let entry = self.history[index].clone();
        let Some(remote) = self.history_remote(&entry) else {
            return false;
        };
        self.history_index = index + 1;
        self.switch_remote(remote, cx);
        self.auto_select = false;
        let reload = self.scope != entry.scope;
        self.clear_search(cx);
        self.scope = entry.scope;
        if reload {
            self.reload(false, cx);
        }
        if let Some((run_id, job_id)) = entry.selection {
            self.show(run_id, job_id, false, cx);
        } else {
            self.cache_detail(cx);
            self.selected = None;
            self.cursor = None;
            self.persist(cx);
            cx.notify();
        }
        true
    }

    fn pane_hidden(&self) -> bool {
        self.session.is_some()
            && self.selected.is_some()
            && self
                .pane_override
                .unwrap_or(self.viewport_width < WIDE_VIEWPORT)
    }

    fn toggle_pane(&mut self, cx: &mut Context<Self>) {
        self.pane_override = Some(!self.pane_hidden());
        cx.notify();
    }

    fn refilter(&mut self) {
        let status = self.status;
        let needle = self.needle.as_str();
        self.filtered.clear();
        if let Load::Ready(page) = &self.runs {
            self.filtered
                .extend(page.runs.iter().enumerate().filter_map(|(index, run)| {
                    (status.matches(run) && (needle.is_empty() || matches_run(run, needle)))
                        .then_some(index)
                }));
        }
    }

    fn position(&self, id: u64) -> Option<usize> {
        self.filtered
            .iter()
            .position(|index| self.items()[*index].id == id)
    }

    fn move_cursor(&mut self, step: Step, cx: &mut Context<Self>) {
        let Some(last) = self.filtered.len().checked_sub(1) else {
            return;
        };
        let current = self.cursor.as_ref().and_then(|id| self.position(*id));
        let height = self.scroll.0.borrow().base_handle.bounds().size.height;
        let page = ((height / row_height(UiScale::current(cx))) as isize - 1).max(1);
        let target = match (step, current) {
            (Step::First, _) => 0,
            (Step::Last, _) => last,
            (Step::By(delta), Some(index)) => index.saturating_add_signed(delta).min(last),
            (Step::Page(delta), Some(index)) => index.saturating_add_signed(delta * page).min(last),
            (Step::By(delta) | Step::Page(delta), None) => {
                if delta > 0 {
                    0
                } else {
                    last
                }
            }
        };
        self.cursor = Some(self.items()[self.filtered[target]].id);
        self.scroll.scroll_to_item(target, ScrollStrategy::Nearest);
    }

    fn open_cursor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let position = self
            .cursor
            .and_then(|id| self.position(id))
            .unwrap_or_default();
        if let Some(&index) = self.filtered.get(position) {
            self.show_from_list(self.items()[index].id, window, cx);
        }
    }

    fn show_from_list(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.show(id, None, true, cx);
        self.pane_override = Some(false);
        window.focus(&self.focus, cx);
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        self.scope_read = None;
        ui::set_input(&self.input, "", cx);
        self.needle.clear();
        self.refilter();
    }

    fn clear_filter(&mut self, cx: &mut Context<Self>) -> bool {
        if self.needle.is_empty() && self.scope.is_none() {
            return false;
        }
        self.auto_select = false;
        self.clear_search(cx);
        if self.scope.take().is_some() {
            self.record_history();
            self.reload(false, cx);
        }
        cx.notify();
        true
    }

    fn search_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (enter, escape, up, down) = self.input.update(cx, |input, _| {
            let keys = (
                input.take_enter_pressed(),
                input.take_escape_pressed(),
                input.take_arrow_up_pressed(),
                input.take_arrow_down_pressed(),
            );
            input.clear_transient_key_presses();
            keys
        });
        let query = self.input.read(cx).text().trim().to_owned();
        let needle = query.to_lowercase();
        if self.needle != needle {
            self.scope_read = None;
            self.needle = needle;
            self.refilter();
            self.cursor = None;
            self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            cx.notify();
        }
        if escape {
            if !self.clear_filter(cx) {
                window.focus(&self.focus, cx);
            }
        } else if enter {
            if query.is_empty() {
                self.open_cursor(window, cx);
            } else if is_commit_query(&query) {
                if let Some(scope) = loaded_commit(&query, self.items()) {
                    if !self.apply_search_scope(Some(scope), cx) {
                        self.open_cursor(window, cx);
                    }
                } else {
                    self.resolve_search_scope(query, cx);
                }
            } else if !self.apply_search_scope(Scope::branch(&query), cx) {
                self.open_cursor(window, cx);
            }
        } else if up || down {
            self.move_cursor(Step::By(if up { -1 } else { 1 }), cx);
            cx.notify();
        }
    }

    fn apply_search_scope(&mut self, scope: Option<Scope>, cx: &mut Context<Self>) -> bool {
        let changed = self.scope != scope;
        if scope.is_some() {
            self.clear_search(cx);
        }
        if changed {
            self.auto_select = false;
            self.scope = scope;
            self.record_history();
            self.reload(false, cx);
        } else {
            cx.notify();
        }
        changed
    }

    fn resolve_search_scope(&mut self, query: String, cx: &mut Context<Self>) {
        let (Some(client), Some(remote)) = (self.github.read(cx).client(), self.remote()) else {
            return;
        };
        let repo = remote.repo.clone();
        let session = client.session();
        let requested = query.clone();
        self.scope_read = Some(spawn_work_cancellable(
            cx,
            move |cancel| resolve_scope(&client.with_cancel(cancel), &repo, &requested),
            move |this, result, cx| {
                this.scope_read = None;
                if auth_session(this.github.read(cx)) != Some(session)
                    || ui::input_text(&this.input, cx) != query
                {
                    return;
                }
                match result {
                    Ok(scope) => {
                        this.apply_search_scope(scope, cx);
                    }
                    Err(error) => {
                        let _ = this
                            .context
                            .window
                            .report_error(error.to_string(), Vec::new(), cx);
                    }
                }
            },
        ));
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) && !self.detail_focus.is_focused(window) {
            return;
        }
        let Some(key) = search_list::list_key(&event.keystroke) else {
            return;
        };
        match key {
            ListKey::Step(step) => {
                self.pane_override = Some(false);
                window.focus(&self.focus, cx);
                self.move_cursor(step, cx);
            }
            ListKey::Open => self.open_cursor(window, cx),
            ListKey::Escape => {
                if !self.clear_filter(cx) {
                    if !self.pane_hidden() {
                        return;
                    }
                    self.pane_override = Some(false);
                    window.focus(&self.focus, cx);
                }
            }
            ListKey::Search => {
                self.pane_override = Some(false);
                let focus = self.input.read(cx).focus_handle();
                window.defer(cx, move |window, cx| window.focus(&focus, cx));
            }
            ListKey::Refresh => self.load(cx),
            ListKey::TogglePane => self.toggle_pane(cx),
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn workflow_menu(&self, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(remote) = self.remote().cloned() else {
            return;
        };
        let workflows = self.workflows.ready().map_or(&[][..], Vec::as_slice);
        let items = std::iter::once((None, "All workflows"))
            .chain(
                workflows
                    .iter()
                    .map(|workflow| (Some(workflow.id), workflow.name.as_str())),
            )
            .map(|(id, name)| {
                let view = cx.weak_entity();
                let remote = remote.clone();
                let item = HostedMenuItem::action(HostedAction::new(name.to_owned(), move |cx| {
                    let _ = view.update(cx, |this, cx| {
                        if this.remote() == Some(&remote) && this.workflow != id {
                            this.workflow = id;
                            this.auto_select = false;
                            this.reload(false, cx);
                        }
                    });
                }));
                if self.workflow == id {
                    item.with_icon("icons/check.svg")
                } else {
                    item
                }
            })
            .collect();
        let _ = self.context.window.open_menu(anchor, items, cx);
    }

    fn event_menu(&self, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        let items = EVENTS
            .into_iter()
            .map(|event| {
                let view = cx.weak_entity();
                let item = HostedMenuItem::action(HostedAction::new(
                    event.unwrap_or("All events"),
                    move |cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.event != event {
                                this.event = event;
                                this.auto_select = false;
                                this.reload(false, cx);
                            }
                        });
                    },
                ));
                if self.event == event {
                    item.with_icon("icons/check.svg")
                } else {
                    item
                }
            })
            .collect();
        let _ = self.context.window.open_menu(anchor, items, cx);
    }

    fn header(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> AnyElement {
        let remotes = (self.remotes.len() > 1).then(|| {
            self.remotes
                .iter()
                .enumerate()
                .fold(
                    SegmentedControl::new("gh-actions-remotes").adaptive(),
                    |control, (index, remote)| {
                        control.segment(
                            Segment::new(
                                format!("gh-actions-remote-{index}"),
                                remote.remote.clone(),
                            )
                            .selected(index == self.remote)
                            .tooltip(remote.repo.slug(), Vec::new()),
                        )
                    },
                )
                .render(theme, scale, cx, |this, index, _, cx| {
                    this.pending_open = None;
                    this.record_history();
                    this.switch_remote(index, cx);
                    this.record_history();
                    cx.notify();
                })
        });
        let statuses = StatusFilter::OPTIONS.iter().enumerate().fold(
            SegmentedControl::new("gh-actions-status").adaptive(),
            |control, (index, (status, label, _))| {
                control.segment(
                    Segment::new(format!("gh-actions-status-{index}"), *label)
                        .selected(*status == self.status),
                )
            },
        );
        let workflow_name = self
            .workflows
            .ready()
            .and_then(|workflows| {
                workflows
                    .iter()
                    .find(|workflow| Some(workflow.id) == self.workflow)
            })
            .map_or("All workflows", |workflow| workflow.name.as_str());
        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap_2()
            .p_2()
            .border_b_1()
            .border_color(theme.colors.stroke.default)
            .children(remotes)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div().min_w_0().child(
                            Button::new("gh-actions-workflows", workflow_name.to_owned())
                                .truncate_label()
                                .disabled(self.workflows.ready().is_none())
                                .end_slot(ui::icon(
                                    "icons/chevron_down.svg",
                                    theme.colors.foreground.secondary,
                                    scale.scale_f32(12.0),
                                ))
                                .on_click_with_bounds(theme, cx, |this, _, bounds, _, cx| {
                                    this.workflow_menu(point(bounds.left(), bounds.bottom()), cx);
                                }),
                        ),
                    )
                    .child(
                        div().min_w_0().child(
                            Button::new("gh-actions-events", self.event.unwrap_or("All events"))
                                .truncate_label()
                                .end_slot(ui::icon(
                                    "icons/chevron_down.svg",
                                    theme.colors.foreground.secondary,
                                    scale.scale_f32(12.0),
                                ))
                                .on_click_with_bounds(theme, cx, |this, _, bounds, _, cx| {
                                    this.event_menu(point(bounds.left(), bounds.bottom()), cx);
                                }),
                        ),
                    ),
            )
            .children(match &self.workflows {
                Load::Failed(error) => Some(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            ui::error_text(theme, error.clone())
                                .id("gh-actions-workflows-error")
                                .min_w_0()
                                .truncate()
                                .gitcomet_tooltip(theme, error.clone()),
                        )
                        .child(Button::new("gh-actions-retry-workflows", "Retry").on_click(
                            theme,
                            cx,
                            |this, _, _, cx| this.load(cx),
                        )),
                ),
                _ => None,
            })
            .child(statuses.render(theme, scale, cx, |this, index, _, cx| {
                let status = StatusFilter::OPTIONS[index].0;
                if this.status != status {
                    this.status = status;
                    this.auto_select = false;
                    this.reload(false, cx);
                    this.persist(cx);
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().min_w_0().flex_1().child(self.input.clone()))
                    .when(!self.needle.is_empty() && self.scope.is_none(), |row| {
                        row.child(
                            Button::new("gh-actions-clear-text", "×")
                                .on_click(theme, cx, |this, _, _, cx| {
                                    this.clear_filter(cx);
                                })
                                .gitcomet_tooltip(theme, "Clear filter".into()),
                        )
                    }),
            )
            .when_some(self.scope.as_ref().map(Scope::label), |header, label| {
                header.child(
                    div().flex().child(
                        Button::new("gh-actions-clear-scope", label)
                            .truncate_label()
                            .on_click(theme, cx, |this, _, _, cx| {
                                this.clear_filter(cx);
                            })
                            .gitcomet_tooltip(theme, "Clear filter".into()),
                    ),
                )
            })
            .into_any_element()
    }

    fn refresh_status(&self, page: &WorkflowRunsPage, cx: &App) -> String {
        if self.runs_read.is_some() {
            "Refreshing runs…".into()
        } else if !self.active {
            "Auto-refresh paused".into()
        } else if self
            .github
            .read(cx)
            .client()
            .is_some_and(|client| client.background_paused())
        {
            "Auto-refresh paused · rate limit".into()
        } else if page.has_more && (page.runs.len() as u64) < page.total_count {
            format!("{} of {} runs", page.runs.len(), page.total_count)
        } else if page.runs.len() == 1 {
            "1 run".into()
        } else {
            format!("{} runs", page.runs.len())
        }
    }

    fn list(
        &self,
        theme: AppTheme,
        scale: UiScale,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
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
        let page = match &self.runs {
            Load::Idle | Load::Loading => {
                return search_list::placeholder_rows(theme, scale, row_height(scale), window, cx);
            }
            Load::Failed(error) => {
                return ui::error_state(
                    theme,
                    scale,
                    error.clone(),
                    cx.listener(|this, _, _, cx| {
                        this.reload(true, cx);
                    }),
                )
                .into_any_element();
            }
            Load::Ready(page) => page,
        };
        let list = if self.filtered.is_empty() {
            ui::empty(
                theme,
                if self.needle.is_empty()
                    && self.scope.is_none()
                    && self.status == StatusFilter::All
                    && self.workflow.is_none()
                    && self.event.is_none()
                {
                    "No workflow runs yet."
                } else {
                    "No loaded runs match these filters."
                },
            )
            .into_any_element()
        } else {
            let list = uniform_list(
                "gh-actions-runs",
                self.filtered.len(),
                cx.processor(Self::render_rows),
            )
            .size_full()
            .pt(scale.px(2.0))
            .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
            .track_scroll(&self.scroll);
            let list = SmoothScrollElement::wrap_uniform_list(
                "gh-actions-runs-smooth",
                SmoothScrollAxis::Vertical,
                &self.scroll,
                restrict_scroll_to_vertical_axis(list),
            );
            div()
                .relative()
                .size_full()
                .child(list)
                .child(Scrollbar::new("gh-actions-scrollbar", self.scroll.clone()).render(theme))
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .child(div().flex_1().min_h_0().child(list))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.colors.stroke.default)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .children(
                                        self.refresh
                                            .label()
                                            .map(|label| ui::muted(theme, label).truncate()),
                                    )
                                    .child(
                                        ui::muted(theme, self.refresh_status(page, cx)).truncate(),
                                    ),
                            )
                            .when(page.has_more, |footer| {
                                footer.child(
                                    Button::new("gh-actions-more", "Load more")
                                        .disabled(self.runs_read.is_some())
                                        .on_click(theme, cx, |this, _, _, cx| this.load_more(cx)),
                                )
                            }),
                    )
                    .when_some(self.runs_error.as_ref(), |footer, error| {
                        footer.child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    ui::error_text(theme, error.clone())
                                        .id("gh-actions-runs-error")
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .gitcomet_tooltip(theme, error.clone().into()),
                                )
                                .child(Button::new("gh-actions-retry-runs", "Retry").on_click(
                                    theme,
                                    cx,
                                    |this, _, _, cx| this.reload(true, cx),
                                )),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let focused = (self.focus.is_focused(window)
            || self.input.read(cx).focus_handle().is_focused(window))
            && keyboard_focus_shown();
        range
            .filter_map(|index| {
                let run = self.items().get(*self.filtered.get(index)?)?;
                Some(self.run_row(run, theme, scale, focused, cx))
            })
            .collect()
    }

    fn run_row(
        &self,
        run: &WorkflowRun,
        theme: AppTheme,
        scale: UiScale,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = run.id;
        let selected = self
            .selected
            .as_ref()
            .is_some_and(|target| target.run_id == id);
        let state = state_of(run);
        let title = run.display_title.clone();
        let workflow = run
            .name
            .as_deref()
            .or_else(|| {
                self.workflows
                    .ready()?
                    .iter()
                    .find(|workflow| workflow.id == run.workflow_id)
                    .map(|workflow| workflow.name.as_str())
            })
            .unwrap_or(&run.path);
        let workflow = format!("{workflow} #{}", run.run_number);
        let branch = run.head_branch.as_deref().unwrap_or("");
        let actor = run
            .actor
            .as_ref()
            .map_or("ghost", |actor| actor.login.as_str());
        let avatar_url = run
            .actor
            .as_ref()
            .map(|actor| actor.avatar_url.as_str())
            .filter(|url| !url.is_empty());
        let avatar = ui::avatar_for_login(
            &self.context.window,
            theme,
            scale.px(16.0),
            actor,
            avatar_url,
            cx,
        );
        let age = ago(&run.created_at);
        let duration = run_duration(run).map(format_duration_secs);
        let metadata = [
            Some(workflow.as_str()),
            Some(branch),
            Some(actor),
            Some(age.as_str()),
            duration.as_deref(),
        ]
        .into_iter()
        .flatten()
        .filter(|value| !value.is_empty())
        .collect::<Vec<_>>()
        .join(" · ");
        let row = div()
            .id(("gh-actions-run", id))
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .justify_center()
            .gap_1()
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
            focused && self.cursor == Some(id),
            theme,
            scale,
        )
        .on_click(cx.listener(move |this, _, window, cx| {
            this.show_from_list(id, window, cx);
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(
                    div()
                        .id(("gh-actions-run-state", id))
                        .flex_none()
                        .child(state.indicator(
                            ("gh-actions-run-indicator", id),
                            theme,
                            scale.scale_f32(14.0),
                        ))
                        .gitcomet_tooltip(theme, state.label().into()),
                )
                .child(
                    div()
                        .id(("gh-actions-run-title", id))
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.clone())
                        .gitcomet_tooltip(theme, title.into()),
                ),
        )
        .child(
            div()
                .id(("gh-actions-run-meta", id))
                .flex()
                .items_center()
                .gap_1p5()
                .min_w_0()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(theme.colors.foreground.secondary)
                .child(div().min_w_0().truncate().child(workflow))
                .when(!branch.is_empty(), |line| {
                    line.child(branch_chip(theme, branch.to_owned()))
                })
                .child(avatar)
                .child(div().min_w_0().truncate().child(actor.to_owned()))
                .child(div().flex_none().child(age))
                .when_some(duration, |line, duration| {
                    line.child(
                        div()
                            .flex_none()
                            .font_features(tabular_numerals_features(false))
                            .child(duration),
                    )
                })
                .gitcomet_tooltip(theme, metadata.into()),
        );
        div()
            .h(row_height(scale))
            .flex_none()
            .px(scale.px(ROW_HIGHLIGHT_INSET_PX))
            .py(scale.px(1.0))
            .child(row)
            .into_any_element()
    }

    fn divider(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> AnyElement {
        const ID: &str = "gh-actions-resize";
        let end = |this: &mut Self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>| {
            if this.resize.take().is_some() {
                this.persist(cx);
                cx.notify();
            }
        };
        div()
            .id(ID)
            .group(ID)
            .flex_none()
            .w(scale.px(6.0))
            .h_full()
            .cursor(CursorStyle::ResizeLeftRight)
            .child(resize_grip(
                theme,
                scale,
                ID,
                ResizeGripAxis::Vertical,
                self.resize.is_some(),
                Some(theme.colors.stroke.default),
            ))
            .on_drag(PaneResize, |_, _, _, cx| cx.new(|_| DragGhost))
            .drag_move_refresh(DragMoveRefresh::Preview)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    gitcomet_ui_kit::press_gesture::claim_press(cx);
                    this.resize = Some((event.position.x, this.pane_width));
                    cx.notify();
                }),
            )
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<PaneResize>, _, cx| {
                    if let Some((start, width)) = this.resize {
                        this.pane_width = (width
                            + scale.design_units_from_pixels(event.event.position.x - start))
                        .clamp(300.0, 640.0);
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(MouseButton::Left, cx.listener(end))
            .on_mouse_up_out(MouseButton::Left, cx.listener(end))
            .into_any_element()
    }
}

struct DragGhost;

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

fn read_run_page(
    client: &Client,
    repo: &RepoRef,
    filter: &WorkflowRunFilter,
    status: StatusFilter,
    page: u32,
) -> api::Result<WorkflowRunsPage> {
    let mut result = client.list_workflow_runs(repo, filter, page)?;
    let Some(oid) = filter.head_sha.as_deref().filter(|_| page == 1) else {
        return Ok(result);
    };
    let ids = client.commit_workflow_run_ids(repo, oid);
    // Older servers or tokens without check access can still return direct matches.
    if let Ok(ids) = ids {
        let mut seen: HashSet<_> = result.runs.iter().map(|run| run.id).collect();
        result.runs.extend(
            ids.into_iter()
                .filter(|id| seen.insert(*id))
                .take(15)
                .filter_map(|id| {
                    client
                        .workflow_run(repo, id)
                        .ok()
                        .filter(|run| run.id == id)
                })
                .filter(|run| matches_filter(run, filter) && status.matches(run)),
        );
        sort_runs(&mut result.runs);
    }
    Ok(result)
}

fn read_run_pages(
    client: &Client,
    repo: &RepoRef,
    filter: &WorkflowRunFilter,
    status: StatusFilter,
    pages: std::ops::RangeInclusive<u32>,
    background: bool,
) -> api::Result<WorkflowRunsPage> {
    if background {
        // The bounded target pass handles commit links without refetching all of them.
        return client.list_workflow_runs(repo, filter, 1);
    }
    let mut page = read_run_page(client, repo, filter, status, *pages.start())?;
    let last_page = if pages == (1..=1)
        && matches!(status, StatusFilter::Running | StatusFilter::Failed)
        && !page.runs.iter().any(|run| status.matches(run))
    {
        2
    } else {
        *pages.end()
    };
    while page.has_more && page.next_page <= last_page {
        let more = client.list_workflow_runs(repo, filter, page.next_page)?;
        append_page(&mut page, more);
    }
    Ok(page)
}

// A commit link is a diagnosis shortcut. Ordinary list navigation keeps
// the user's selection, even when a later poll reports another failure.
fn commit_selection(runs: &[WorkflowRun], filtered: &[usize]) -> Option<usize> {
    filtered
        .iter()
        .copied()
        .find(|&i| state_of(&runs[i]).is_failure())
        .or_else(|| filtered.first().copied())
}

fn sort_runs(runs: &mut [WorkflowRun]) {
    runs.sort_unstable_by(|a, b| (&b.created_at, b.id).cmp(&(&a.created_at, a.id)));
}

fn merge_runs(
    page: &mut WorkflowRunsPage,
    rows: impl IntoIterator<Item = WorkflowRun>,
    retain: bool,
) {
    let mut positions: HashMap<_, _> = page
        .runs
        .iter()
        .enumerate()
        .map(|(i, run)| (run.id, i))
        .collect();
    for row in rows {
        if let Some(&index) = positions.get(&row.id) {
            if !at_least_as_new(&page.runs[index], &row) {
                page.runs[index] = row;
            }
        } else if retain {
            positions.insert(row.id, page.runs.len());
            page.runs.push(row);
        }
    }
    sort_runs(&mut page.runs);
}

fn append_page(page: &mut WorkflowRunsPage, more: WorkflowRunsPage) {
    merge_runs(page, more.runs, true);
    page.total_count = more.total_count;
    page.has_more = more.has_more;
    page.next_page = more.next_page;
}

fn refresh_pages(page: &mut WorkflowRunsPage, mut fresh: WorkflowRunsPage) {
    let deeper = fresh.has_more && page.next_page > fresh.next_page;
    // A detail event may have superseded a list row while the request was in flight.
    merge_runs(&mut fresh, page.runs.drain(..), deeper);
    if deeper {
        fresh.next_page = page.next_page;
        fresh.has_more = page.has_more
            || (fresh.total_count > page.total_count
                && fresh.total_count > fresh.runs.len() as u64);
    }
    *page = fresh;
}

fn row_height(scale: UiScale) -> Pixels {
    scale.row_height(50.0, 58.0)
}

fn run_duration(run: &WorkflowRun) -> Option<i64> {
    if !state_of(run).is_active() {
        return duration_between(run.run_started_at.as_deref(), Some(run.updated_at.as_str()));
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    let started = parse_timestamp(run.run_started_at.as_deref()?)?;
    Some((now - started).max(0))
}

impl Focusable for ActionsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ListHost for ActionsView {
    const ID: &'static str = "gh-actions-bar";
    const NEW_LABEL: &'static str = "Run workflow…";
    const REFRESH_TOOLTIP: &'static str = "Refresh workflow runs (R)";

    fn find(repository: &RepositoryHandle, cx: &App) -> Option<Entity<Self>> {
        crate::router::actions_view(repository, cx)
    }

    fn status(&self) -> ListStatus {
        ListStatus {
            busy: self.runs_read.is_some() || self.workflows_read.is_some(),
            can_create: self.session.is_some()
                && self.workflows.ready().is_some_and(|list| !list.is_empty()),
            list_hidden: (self.session.is_some() && self.selected.is_some())
                .then(|| self.pane_hidden()),
            web_url: self
                .remote()
                .map(|remote| format!("{}/actions", remote.repo.web_url())),
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        self.open_dispatch(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    fn toggle_list(&mut self, cx: &mut Context<Self>) {
        self.toggle_pane(cx);
    }
}

impl Render for ActionsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.visible {
            self.visible = true;
            cx.defer_in(window, |this, _, cx| {
                this.start_reads(cx);
                this.resume_poll(cx);
                if this.visible
                    && std::mem::take(&mut this.refresh_detail)
                    && let Some(detail) = &this.detail
                {
                    detail.view.update(cx, |detail, cx| detail.refresh(cx));
                }
            });
        }
        if self.pending_dispatch && self.workflows.ready().is_some() {
            self.pending_dispatch = false;
            cx.defer_in(window, |this, _, cx| this.dispatch_ready(cx));
        } else if self.pending_dispatch {
            let message = match &self.github.read(cx).account {
                Account::SignedOut(_) => Some("Sign in to GitHub to run a workflow."),
                Account::SignedIn { .. } if self.remote().is_none() => {
                    Some("This repository has no GitHub remote.")
                }
                _ if matches!(self.workflows, Load::Failed(_)) => {
                    Some("Could not load the repository's workflows.")
                }
                _ => None,
            };
            if let Some(message) = message {
                self.pending_dispatch = false;
                let host = self.context.window.clone();
                cx.defer_in(window, move |_, _, cx| {
                    let _ = host.toast(NotificationKind::Warning, message, Vec::new(), cx);
                });
            }
        }
        let scale = UiScale::current(cx);
        let was_hidden = self.pane_hidden();
        self.viewport_width = scale.design_units_from_pixels(window.viewport_size().width);
        self.mount_detail(window, cx);
        let theme = self.context.window.theme(cx);
        let hidden = self.pane_hidden();
        if was_hidden != hidden {
            cx.defer_in(window, |_, _, cx| cx.notify());
        }
        let list = if hidden {
            search_list::collapsed_pane(
                "gh-actions-show",
                theme,
                scale,
                None,
                cx,
                Self::toggle_pane,
                Self::toggle_pane,
            )
        } else {
            div()
                .flex()
                .flex_col()
                .flex_none()
                .h_full()
                .w(scale.px(self.pane_width))
                .max_w_full()
                .child(self.header(theme, scale, cx))
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(self.list(theme, scale, window, cx)),
                )
                .into_any_element()
        };
        let detail = self.detail.as_ref().map_or_else(
            || ui::empty(theme, "Select a workflow run").into_any_element(),
            |detail| detail.view.clone().into_any_element(),
        );
        div()
            .id("gh-actions-view")
            .track_focus(&self.focus)
            .key_context("GitHubActions")
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .flex()
            .text_color(theme.colors.foreground.primary)
            .text_size(theme.ui_text(TypeScale::BODY_SM))
            .child(list)
            .children((!hidden).then(|| self.divider(theme, scale, cx)))
            .child(
                div()
                    .track_focus(&self.detail_focus)
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(detail),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::auth::{SecretToken, TokenSource};
    use gitcomet_extension_api::fake_host::FakeWindowHost;
    use serde_json::{Value, json};
    use ureq::http::{Request, Response};
    use ureq::middleware::MiddlewareNext;
    use ureq::{Body, SendBody};

    const SHA: &str = "abc1234567890def1234567890def1234567890a";

    fn run_json(id: u64, sha: &str) -> Value {
        json!({
            "id": id,
            "name": "CI",
            "display_title": "Build the release",
            "run_number": 7,
            "workflow_id": 1,
            "path": ".github/workflows/ci.yml",
            "event": "push",
            "head_branch": "feature/Actions",
            "head_sha": sha,
            "html_url": "",
            "created_at": "",
            "updated_at": "",
            "actor": { "login": "OctoCat", "avatar_url": "" }
        })
    }

    fn run(sha: &str) -> WorkflowRun {
        serde_json::from_value(run_json(42, sha)).unwrap()
    }

    fn mock_client(
        respond: impl Fn(Request<SendBody<'_>>) -> Response<Body> + Send + Sync + 'static,
    ) -> Client {
        let agent = ureq::Agent::config_builder()
            .middleware(
                move |request: Request<SendBody<'_>>, _: MiddlewareNext<'_>| Ok(respond(request)),
            )
            .build()
            .into();
        Client::new(SecretToken::new("test-token".into())).with_test_agent(agent)
    }

    fn response(status: u16, body: Value) -> Response<Body> {
        Response::builder()
            .status(status)
            .body(Body::builder().data(body.to_string()))
            .unwrap()
    }

    #[test]
    fn run_search_matches_title_branch_actor_and_sha_case_insensitively() {
        let run = run(SHA);
        for needle in ["build the", "feature/actions", "octocat", "abc1234", "ci"] {
            assert!(matches_run(&run, needle), "{needle}");
        }
        assert!(!matches_run(&run, "main"));
    }

    #[test]
    fn server_search_distinguishes_commit_prefixes_from_branches_and_free_text() {
        let repo = RepoRef::new("octo", "repo");
        let client = mock_client(|request| match request.uri().path() {
            "/repos/octo/repo/commits/ABC1234" | "/repos/octo/repo/commits/20241129" => {
                response(200, json!({"sha": SHA}))
            }
            "/repos/octo/repo/commits/deadbeef" => response(404, Value::Null),
            path => panic!("unexpected request {path}"),
        });
        assert!(is_commit_query("ABC1234"));
        assert!(is_commit_query(SHA));
        assert!(!is_commit_query(&"a".repeat(41)));
        assert!(!is_commit_query("abc123"));
        assert_eq!(
            loaded_commit("ABC1234", &[run(SHA), run(SHA)]),
            Some(Scope::Commit(SHA.into()))
        );
        assert_eq!(
            loaded_commit(
                "abc1234",
                &[run(SHA), run(&format!("abc1234{}", "f".repeat(33)))]
            ),
            None
        );
        assert_eq!(
            Scope::branch("feature/Actions"),
            Some(Scope::Branch("feature/Actions".into()))
        );
        assert_eq!(Scope::branch("Build the release"), None);
        assert_eq!(
            resolve_scope(&client, &repo, "ABC1234").unwrap(),
            Some(Scope::Commit(SHA.into()))
        );
        for branch in ["20241129", "deadbeef"] {
            assert_eq!(
                resolve_scope(&client, &repo, branch).unwrap(),
                Some(Scope::Branch(branch.into()))
            );
        }
    }

    #[test]
    fn status_filters_cover_live_and_failed_states() {
        let mut run = run(SHA);
        for status in ["queued", "waiting", "requested", "pending", "in_progress"] {
            run.status = Some(status.into());
            assert!(StatusFilter::Running.matches(&run), "{status}");
            assert!(!StatusFilter::Failed.matches(&run), "{status}");
        }
        run.status = Some("completed".into());
        for conclusion in [
            "failure",
            "startup_failure",
            "timed_out",
            "cancelled",
            "action_required",
        ] {
            run.conclusion = Some(conclusion.into());
            assert!(StatusFilter::Failed.matches(&run), "{conclusion}");
            assert!(!StatusFilter::Running.matches(&run), "{conclusion}");
        }
        run.conclusion = Some("success".into());
        assert!(StatusFilter::All.matches(&run));
        assert!(StatusFilter::Passed.matches(&run));
        assert!(!StatusFilter::Failed.matches(&run));
        assert_eq!(StatusFilter::Passed.server_status(), Some("success"));
        for filter in [
            StatusFilter::All,
            StatusFilter::Running,
            StatusFilter::Failed,
        ] {
            assert_eq!(filter.server_status(), None);
        }
    }

    #[test]
    fn sparse_status_filter_gets_one_extra_page_but_background_reads_only_page_one() {
        let client = mock_client(|request| {
            let query = request.uri().query().unwrap();
            let mut row = run_json(42, SHA);
            row["event"] = json!("workflow_dispatch");
            let mut output = Response::builder();
            match query {
                "per_page=30&page=1&event=workflow_dispatch" => {
                    output = output.header("link", "<https://api.github.com/next>; rel=\"next\"");
                    row["status"] = json!("completed");
                    row["conclusion"] = json!("success");
                }
                "per_page=30&page=2&event=workflow_dispatch" => {
                    row["id"] = json!(41);
                    row["status"] = json!("waiting");
                }
                _ => panic!("unexpected query {query}"),
            }
            output
                .body(
                    Body::builder()
                        .data(json!({"total_count": 2, "workflow_runs": [row]}).to_string()),
                )
                .unwrap()
        });
        let repo = RepoRef::new("octo", "repo");
        let filter = WorkflowRunFilter {
            event: Some("workflow_dispatch".into()),
            ..Default::default()
        };
        let foreground =
            read_run_pages(&client, &repo, &filter, StatusFilter::Running, 1..=1, false).unwrap();
        assert_eq!(foreground.next_page, 3);
        assert!(
            foreground
                .runs
                .iter()
                .any(|run| StatusFilter::Running.matches(run))
        );
        let background =
            read_run_pages(&client, &repo, &filter, StatusFilter::Running, 1..=1, true).unwrap();
        assert_eq!(background.next_page, 2);
        assert_eq!(background.runs.len(), 1);
    }

    #[test]
    fn commit_search_includes_pr_merge_runs_and_deduplicates_direct_matches() {
        let merge_sha = "f".repeat(40);
        let client = mock_client(move |request| match request.uri().path() {
            "/repos/octo/repo/actions/runs" => {
                assert_eq!(
                    request.uri().query(),
                    Some(format!("per_page=30&page=1&event=pull_request&head_sha={SHA}").as_str())
                );
                let mut run = run_json(42, SHA);
                run["event"] = json!("pull_request");
                response(200, json!({"total_count": 1, "workflow_runs": [run]}))
            }
            "/graphql" => response(
                200,
                json!({"data": {"repository": {"object": {"checkSuites": {"nodes": [
                    {"workflowRun": {"databaseId": 42}},
                    {"workflowRun": {"databaseId": 44}},
                    {"workflowRun": {"databaseId": 44}},
                    {"workflowRun": {"databaseId": 45}}
                ]}}}}}),
            ),
            "/repos/octo/repo/actions/runs/44" => {
                let mut run = run_json(44, &merge_sha);
                run["event"] = json!("pull_request");
                run["created_at"] = json!("2026-01-01T00:00:00Z");
                response(200, run)
            }
            "/repos/octo/repo/actions/runs/45" => response(200, run_json(45, SHA)),
            path => panic!("unexpected request {path}"),
        });
        let filter = WorkflowRunFilter {
            head_sha: Some(SHA.into()),
            event: Some("pull_request".into()),
            ..Default::default()
        };
        let page = read_run_page(
            &client,
            &RepoRef::new("octo", "repo"),
            &filter,
            StatusFilter::All,
            1,
        )
        .unwrap();
        assert_eq!(
            page.runs.iter().map(|run| run.id).collect::<Vec<_>>(),
            [44, 42]
        );
        assert_ne!(page.runs[0].head_sha, SHA);
    }

    #[test]
    fn commit_link_prefers_visible_failures_and_falls_back_to_latest() {
        let mut runs = vec![run(SHA), run(SHA)];
        runs[1].status = Some("completed".into());
        runs[1].conclusion = Some("failure".into());
        assert_eq!(commit_selection(&runs, &[0, 1]), Some(1));
        assert_eq!(commit_selection(&runs, &[0]), Some(0));
        assert_eq!(commit_selection(&runs, &[]), None);
    }

    #[test]
    fn first_page_refresh_updates_by_id_and_preserves_deeper_pages() {
        let mut older = run(SHA);
        older.id = 41;
        let mut page = WorkflowRunsPage {
            total_count: 99,
            runs: vec![run(SHA), older],
            has_more: true,
            next_page: 4,
        };
        let mut updated = run(SHA);
        updated.status = Some("completed".into());
        let fresh = WorkflowRunsPage {
            total_count: 100,
            runs: vec![updated.clone()],
            has_more: true,
            next_page: 2,
        };
        refresh_pages(&mut page, fresh);
        assert_eq!(page.next_page, 4);
        assert!(page.has_more);
        assert_eq!(page.total_count, 100);
        assert_eq!(page.runs.len(), 2);
        assert_eq!(page.runs[0], updated);
        assert_eq!(page.runs[1].id, 41);
    }

    fn run_page(ids: &[u64], next_page: u32) -> WorkflowRunsPage {
        WorkflowRunsPage {
            runs: ids
                .iter()
                .map(|id| {
                    let mut row = run(SHA);
                    row.id = *id;
                    row.status = Some("in_progress".into());
                    row
                })
                .collect(),
            next_page,
            has_more: true,
            total_count: 100,
        }
    }

    #[test]
    fn refresh_rotates_bounded_reads_past_failures_and_skips_detail_and_fresh_ids() {
        use std::sync::{Arc, Mutex};
        let requested = Arc::new(Mutex::new(Vec::new()));
        let requests = requested.clone();
        let client = mock_client(move |request| {
            let id: u64 = request
                .uri()
                .path()
                .rsplit('/')
                .next()
                .unwrap()
                .parse()
                .unwrap();
            requests.lock().unwrap().push(id);
            if id == 1 {
                return response(404, Value::Null);
            }
            let mut row = run_json(id, SHA);
            if id == 3 {
                row["status"] = json!("completed");
                row["conclusion"] = json!("success");
            } else {
                row["status"] = json!("in_progress");
            }
            response(200, row)
        });
        let repo = RepoRef::new("octo", "repo");
        let filter = WorkflowRunFilter::default();
        let mut page = run_page(&[8, 7, 6, 5, 4, 3, 2, 1], 5);
        page.runs[1].status = Some("completed".into());
        let mut after = None;
        for _ in 0..2 {
            let mut fresh = run_page(&[9, 8], 2);
            let targets = Targets::new(Some(&page), Some(6), after, None);
            after = targets.update(&client, &repo, &filter, &mut fresh, true);
            refresh_pages(&mut page, fresh);
        }
        assert_eq!(*requested.lock().unwrap(), [1, 2, 3, 4, 5, 1]);
        assert_eq!(page.next_page, 5);
        assert_eq!(page.runs.len(), 9);
        assert_eq!(page.runs[0].id, 9);
        assert_eq!(state_of(&page.runs[6]), ActionState::Success);
        assert!(state_of(&page.runs[8]).is_active());
    }

    #[test]
    fn commit_poll_reuses_finished_merge_runs_and_discovers_new_links() {
        let client = mock_client(|request| match request.uri().path() {
            "/graphql" => response(
                200,
                json!({"data": {"repository": {"object": {"checkSuites": {"nodes": [
                    {"workflowRun": {"databaseId": 1}},
                    {"workflowRun": {"databaseId": 2}},
                    {"workflowRun": {"databaseId": 3}}
                ]}}}}}),
            ),
            "/repos/octo/repo/actions/runs/3" => response(200, run_json(3, &"e".repeat(40))),
            path => panic!("unneeded request {path}"),
        });
        let filter = WorkflowRunFilter {
            head_sha: Some(SHA.into()),
            ..Default::default()
        };
        let mut page = run_page(&[2, 1], 2);
        page.runs[0].status = Some("completed".into());
        page.runs[0].head_sha = "f".repeat(40);
        let mut fresh = run_page(&[1], 2);
        fresh.has_more = false;
        let targets = Targets::new(Some(&page), None, None, Some(SHA));
        targets.update(
            &client,
            &RepoRef::new("octo", "repo"),
            &filter,
            &mut fresh,
            true,
        );
        refresh_pages(&mut page, fresh);
        assert_eq!(
            page.runs.iter().map(|run| run.id).collect::<Vec<_>>(),
            [3, 2, 1]
        );
        assert!(!page.has_more);
    }

    #[test]
    fn new_arrivals_do_not_reopen_pagination_when_all_rows_are_loaded() {
        let mut page = run_page(&[2, 1], 3);
        page.has_more = false;
        page.total_count = 2;
        let mut fresh = run_page(&[3, 2], 2);
        fresh.total_count = 3;
        refresh_pages(&mut page, fresh);
        assert_eq!(page.runs.len(), 3);
        assert_eq!(page.next_page, 3);
        assert!(!page.has_more);
    }

    #[test]
    fn delayed_page_and_load_more_cannot_reopen_completed_runs_or_lose_attempts() {
        let mut page = run_page(&[3, 2, 1], 3);
        page.runs[0].run_attempt = 2;
        page.runs[1].status = Some("completed".into());
        page.runs[2].updated_at = "2026-12-01T10:00:01Z".into();
        page.has_more = false;
        let expected = page.runs.clone();
        let fresh = run_page(&[3, 2, 1], 2);
        refresh_pages(&mut page, fresh);
        assert_eq!(page.runs, expected);
        assert_eq!(page.next_page, 3);
        assert!(!page.has_more);
        let mut more = run_page(&[3, 2, 1, 0], 4);
        more.runs[1].run_attempt = 2;
        append_page(&mut page, more);
        assert_eq!(page.runs.len(), 4);
        assert_eq!(page.runs[0], expected[0]);
        assert_eq!(page.runs[1].run_attempt, 2);
        assert_eq!(page.runs[2], expected[2]);
        assert_eq!(page.next_page, 4);
        let mut exhaustive = run_page(&[4], 2);
        exhaustive.has_more = false;
        refresh_pages(&mut page, exhaustive.clone());
        assert_eq!(page, exhaustive);
    }

    #[gpui::test]
    fn quiet_list_resumes_without_overlapping_reads_or_changing_a_deep_link(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = FakeWindowHost::new(gpui::WindowId::from(7));
        let context = RepositoryViewContext {
            repository: fake.open_repository("/fixture/project"),
            window: fake.host(),
        };
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            let client =
                mock_client(|_| response(200, json!({"total_count":0, "workflow_runs":[]})));
            GitHub::seed_account(
                Account::SignedIn {
                    client,
                    login: "octo".into(),
                    avatar_url: None,
                    source: TokenSource::GitHubCli,
                },
                cx,
            );
            let view = cx.new(|cx| ActionsView::new(context, window, cx));
            view.update(cx, |view, cx| {
                view.remotes.push(GitHubRemote {
                    remote: "origin".into(),
                    repo: RepoRef::new("octo", "repo"),
                    default_branch: None,
                });
                view.open(
                    OpenActions::Run {
                        remote: None,
                        run_id: 42,
                        job_id: Some(99),
                    },
                    cx,
                );
                view.visible = true;
                view.active = true;
                view.reload_runs = false;
                view.runs = Load::Ready(run_page(&[], 2));
                view.runs_loaded(cx);
                assert!(view.poll.is_some());
                view.suspend_reads(cx);
                assert!(view.poll.is_none());
                view.resume_poll(cx);
                assert!(view.runs_read.is_none());
                view.visible = true;
                view.active = false;
                view.resume_poll(cx);
                assert!(view.runs_read.is_none());
                view.active = true;
                view.resume_poll(cx);
                assert!(view.runs_read.is_some());
                let generation = view.runs_generation;
                view.resume_poll(cx);
                view.load_more(cx);
                assert_eq!(view.runs_generation, generation);
                view.suspend_reads(cx);
                assert_ne!(view.runs_generation, generation);
                assert!(view.runs_read.is_none());
                view.visible = true;
                view.refresh.finished(true);
                view.resume_poll(cx);
                assert!(view.runs_read.is_none());
                assert!(view.poll.is_some());
                let selected = view.selected.as_ref().unwrap();
                assert_eq!((selected.run_id, selected.job_id), (42, Some(99)));
                view.suspend_reads(cx);
            });
        });
    }

    #[test]
    fn duration_covers_live_and_completed_runs() {
        let mut run = run(SHA);
        run.run_started_at = Some("2026-01-01T00:00:00Z".into());
        run.updated_at = "2026-01-01T00:03:25Z".into();
        run.status = Some("in_progress".into());
        assert!(run_duration(&run).is_some_and(|seconds| seconds > 0));
        run.status = Some("completed".into());
        run.conclusion = Some("success".into());
        assert_eq!(run_duration(&run), Some(205));
        run.run_started_at = None;
        assert_eq!(run_duration(&run), None);
    }

    #[gpui::test]
    fn rate_limited_poll_reschedules_without_using_a_dispatch_poll(cx: &mut gpui::TestAppContext) {
        let fake = FakeWindowHost::new(gpui::WindowId::from(7));
        let context = RepositoryViewContext {
            repository: fake.open_repository("/fixture/project"),
            window: fake.host(),
        };
        let client = mock_client(|request| {
            assert_eq!(request.uri().path(), "/repos/octo/repo/actions/runs");
            Response::builder()
                .header("x-ratelimit-remaining", "1")
                .header("x-ratelimit-limit", "100")
                .header("x-ratelimit-resource", "core")
                .header(
                    "x-ratelimit-reset",
                    (SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap()
                        .as_secs()
                        + 60)
                        .to_string(),
                )
                .body(Body::builder().data(r#"{"total_count":0,"workflow_runs":[]}"#))
                .unwrap()
        });
        let repo = RepoRef::new("octo", "repo");
        client
            .list_workflow_runs(&repo, &WorkflowRunFilter::default(), 1)
            .unwrap();
        assert!(client.background_paused());
        let loaded = run_page(&[2, 1], 3);
        let mut fresh = run_page(&[2], 2);
        let targets = Targets::new(Some(&loaded), None, None, None);
        assert_eq!(
            targets.update(
                &client,
                &repo,
                &WorkflowRunFilter::default(),
                &mut fresh,
                true
            ),
            None
        );
        assert_eq!(fresh.runs.len(), 1);
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            GitHub::seed_account(
                Account::SignedIn {
                    client,
                    login: "octo".into(),
                    avatar_url: None,
                    source: TokenSource::GitHubCli,
                },
                cx,
            );
            let view = cx.new(|cx| ActionsView::new(context, window, cx));
            view.update(cx, |view, cx| {
                view.remotes.push(GitHubRemote {
                    remote: "origin".into(),
                    repo,
                    default_branch: None,
                });
                view.visible = true;
                view.active = true;
                view.extra_polls = 3;
                view.poll_tick(cx);
                assert!(view.runs_read.is_none());
                assert!(view.poll.is_some());
                assert_eq!(view.extra_polls, 3);
                view.suspend_reads(cx);
            });
        });
    }

    #[gpui::test]
    fn commit_history_restores_branch_selection_even_if_the_commit_has_no_runs(
        cx: &mut gpui::TestAppContext,
    ) {
        let fake = FakeWindowHost::new(gpui::WindowId::from(7));
        let context = RepositoryViewContext {
            repository: fake.open_repository("/fixture/project"),
            window: fake.host(),
        };
        let window = cx.add_empty_window();
        window.update(|window, cx| {
            GitHub::seed_account(Account::SignedOut("fixture".into()), cx);
            let view = cx.new(|cx| ActionsView::new(context, window, cx));
            view.update(cx, |view, cx| {
                view.remotes.push(GitHubRemote {
                    remote: "origin".into(),
                    repo: RepoRef::new("octo", "repo"),
                    default_branch: None,
                });
                let branch = Some(Scope::Branch("main".into()));
                view.apply_search_scope(branch.clone(), cx);
                view.show(42, Some(7), true, cx);
                view.open(
                    OpenActions::Commit {
                        remote: None,
                        head_sha: SHA.into(),
                    },
                    cx,
                );
                view.runs = Load::Ready(WorkflowRunsPage {
                    total_count: 0,
                    runs: vec![],
                    has_more: false,
                    next_page: 2,
                });
                view.runs_loaded(cx);
                assert!(view.selected.is_none());
                assert!(view.can_back());
                view.go_back(cx);
                assert_eq!(view.scope, branch);
                assert_eq!(
                    view.selected
                        .as_ref()
                        .map(|target| (target.run_id, target.job_id)),
                    Some((42, Some(7)))
                );
                assert!(view.can_forward());
                view.go_forward(cx);
                assert_eq!(view.scope, Some(Scope::Commit(SHA.into())));
                assert!(view.selected.is_none());
                assert!(!view.can_forward());

                view.runs = Load::Ready(WorkflowRunsPage {
                    total_count: 1,
                    runs: vec![run(SHA)],
                    has_more: false,
                    next_page: 2,
                });
                view.refilter();
                view.open_cursor(window, cx);
                assert!(view.focus.is_focused(window));
                assert!(!view.pane_hidden());
                view.show_from_list(42, window, cx);
                assert!(view.focus.is_focused(window));
                assert_eq!(view.cursor, Some(42));

                view.visible = true;
                view.workflow_dispatched(Some(99), cx);
                assert_eq!(view.selected.as_ref().unwrap().run_id, 99);
                assert_eq!(view.extra_polls, 3);
                assert!(view.poll.is_none(), "signed out");
                view.workflow_dispatched(None, cx);
                assert_eq!(view.selected.as_ref().unwrap().run_id, 99);
                assert!(view.runs.ready().is_some());
                view.suspend_reads(cx);
            });
        });
    }
}
