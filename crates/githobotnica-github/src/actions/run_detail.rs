//! Workflow run detail workspace: summary header, left job sidebar, DAG flow
//! canvas, job log viewer, usage timing, workflow YAML file, and artifacts.
//!
//! The run's header carries its state and the run-level actions (attempts,
//! cancel, re-run, refresh, open on GitHub). Below it a sidebar lists the run's
//! jobs and its details; the pane beside it shows the section picked there:
//! the summary strip over the workflow graph, one job's log, the run's usage,
//! the workflow file at the run's commit, or its artifacts.
//!
//! Reads run on the GitHub I/O pools and are dropped when superseded; while the
//! run is live, the run and its jobs are polled every few seconds, and a job's
//! log is fetched again once that job finishes. Out of sight, nothing is read
//! or repainted until the view shows again.

use crate::actions::api::{
    JobAnnotation, JobLogResult, WorkflowArtifact, WorkflowJob, WorkflowRun, WorkflowRunTiming,
    file_at_commit,
};
use crate::actions::flow_canvas::{FlowCanvas, JobSelected};
use crate::actions::log_view::{JobLogEvent, JobLogView};
use crate::actions::style::{
    ActionState, FlowMetrics, ICON_ACTIONS, branch_chip, duration_between, format_duration_secs,
    sidebar_section_label, stat_cell,
};
use crate::actions::workflow_graph::{LayoutConfig, RuntimeJobInput, build_workflow_dag};
use crate::api::{Client, RepoRef};
use crate::github::{
    Account, CancellableTask, GitHub, IoPool, github, spawn_work, spawn_work_cancellable,
};
use crate::remotes::GitHubRemote;
use crate::search_list::{ListKey, Step, list_key};
use crate::ui::{self, Load};
use crate::util::{ago, auth_session, open_https_url, parse_timestamp};
use gitcomet_extension_api::{
    HostedAction, HostedMenuItem, NotificationKind, RepositoryViewContext,
};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::components::{
    Button, ButtonStyle, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle, Segment,
    SegmentedControl, TextInput, TextInputOptions, author_avatar_sized,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Bounds, Context, Div, Entity, EventEmitter, FocusHandle, FontWeight,
    KeyDownEvent, Pixels, Rgba, ScrollHandle, ScrollStrategy, SharedString, Stateful, Subscription,
    Task, UniformListScrollHandle, Window, div, point, px, relative, uniform_list,
};
use gitcomet_ui_kit::theme::{AppTheme, composite_over, with_alpha};
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::window_focus::keyboard_focus_shown;
use gitcomet_ui_kit::{
    Scrollbar, ScrollbarAxis, TextInputChanged, restrict_scroll_to_vertical_axis,
};
use lru::LruCache;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[path = "run_subtabs.rs"]
mod run_subtabs;

use run_subtabs::{HighlightCache, WorkflowFile, YamlSource};

/// How often a live run and its jobs are read again.
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Live durations count up once a second.
const TICK_INTERVAL: Duration = Duration::from_secs(1);
/// Polls after a cancel, re-run or approval even while the run still reads
/// as settled: GitHub takes a moment to queue the new attempt.
const MUTATION_POLLS: u8 = 3;
/// GitHub archives a finished job's log a few seconds late; until then it
/// answers as if the job still ran. Reads of such a log are retried this
/// often, this many times.
const LOG_RETRY_INTERVAL: Duration = Duration::from_secs(4);
const LOG_RETRIES: u8 = 4;
/// How long after its job finished a log GitHub answers as missing may still
/// be on its way; missing for longer, it has expired.
const LOG_ARCHIVE_GRACE_SECS: i64 = 180;
/// Jobs whose logs and annotations stay in memory, and the bytes they may hold.
const JOB_CACHE_ENTRIES: usize = 8;
const JOB_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// A sidebar row's height in design pixels.
const SIDEBAR_ROW_HEIGHT: f32 = 30.0;
/// The workflow graph never shrinks below this.
const CANVAS_MIN_HEIGHT: f32 = 320.0;
/// The header's title keeps this much width before the controls wrap below.
const TITLE_MIN_WIDTH: f32 = 240.0;

const ICON_BACK: &str = "icons/arrow_left.svg";
const ICON_USAGE: &str = "icons/history.svg";
const ICON_WORKFLOW_FILE: &str = "icons/code.svg";
const ICON_ARTIFACTS: &str = "icons/box.svg";
const ICON_DOWNLOAD: &str = "icons/arrow_down_to_line.svg";
const ICON_REFRESH: &str = "icons/refresh.svg";
const ICON_EXTERNAL: &str = "icons/open_external.svg";
const ICON_COPY: &str = "icons/copy.svg";
const ICON_CLOSE: &str = "icons/generic_close.svg";
const ICON_ALERT: &str = "icons/circle_alert.svg";
const ICON_CHEVRON_DOWN: &str = "icons/chevron_down.svg";
const ICON_CHECK: &str = "icons/check.svg";
const ICON_COMMIT: &str = "icons/git_commit.svg";
const ICON_FILE: &str = "icons/file.svg";
const ICON_FILTER: &str = ui::ICON_SEARCH;

/// Events emitted by [`RunDetailView`] to its host [`crate::actions::view::ActionsView`].
#[derive(Clone, Debug)]
#[allow(
    clippy::large_enum_variant,
    reason = "the host matches on this shape; events are rare, so the size costs nothing"
)]
pub enum RunDetailEvent {
    BackToRuns,
    RunMutated(u64),
    RunUpdated(WorkflowRun),
}

/// What the pane beside the sidebar shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Summary,
    Job(u64),
    Usage,
    WorkflowFile,
    Artifacts,
}

/// The view's background reads; a new read of a kind replaces the old one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Read {
    Run,
    Jobs,
    Timing,
    Artifacts,
    Logs,
    Annotations,
    Poll,
}

/// A change asked of GitHub from this view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mutation {
    Cancel,
    RerunFailed,
    RerunAll,
    RerunJob(u64),
    /// Lets a run waiting on approval, such as a fork's pull request, start.
    Approve,
}

impl Mutation {
    fn started(self, run_number: u64, job: Option<&str>) -> String {
        match self {
            Self::Cancel => format!("Cancelling run #{run_number}"),
            Self::RerunFailed => format!("Re-running the failed jobs of run #{run_number}"),
            Self::RerunAll => format!("Re-running every job of run #{run_number}"),
            Self::RerunJob(_) => format!("Re-running {}", job.unwrap_or("the job")),
            Self::Approve => "Approved workflow run".to_owned(),
        }
    }

    fn failed(self) -> &'static str {
        match self {
            Self::Cancel => "Could not cancel the run",
            Self::RerunFailed => "Could not re-run the failed jobs",
            Self::RerunAll => "Could not re-run the run",
            Self::RerunJob(_) => "Could not re-run the job",
            Self::Approve => "Could not approve the run",
        }
    }
}

/// The run-level actions the header offers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunControls {
    /// `Approve and run` for a run that waits on a maintainer.
    Approve,
    Cancel,
    /// `Re-run failed` beside `Re-run all`.
    RerunFailed,
    RerunAll,
}

/// A header button: its element id, label, change, and whether it is the
/// primary, filled one.
type ControlButton = (&'static str, &'static str, Mutation, bool);

impl RunControls {
    fn buttons(self) -> &'static [ControlButton] {
        const RERUN_ALL: ControlButton =
            ("gh-run-rerun-all", "Re-run all", Mutation::RerunAll, false);
        match self {
            Self::Approve => &[("gh-run-approve", "Approve and run", Mutation::Approve, true)],
            Self::Cancel => &[("gh-run-cancel", "Cancel run", Mutation::Cancel, false)],
            Self::RerunFailed => &[
                (
                    "gh-run-rerun-failed",
                    "Re-run failed",
                    Mutation::RerunFailed,
                    true,
                ),
                RERUN_ALL,
            ],
            Self::RerunAll => &[RERUN_ALL],
        }
    }
}

/// A run waiting on approval is approved; a live run can be cancelled; a
/// finished one with failed or cancelled jobs re-runs those or everything;
/// any other finished run re-runs everything.
fn run_controls(run: ActionState, jobs: &[WorkflowJob]) -> RunControls {
    if run == ActionState::ActionRequired {
        return RunControls::Approve;
    }
    if run.is_active() || jobs.iter().any(|job| job_state(job).is_active()) {
        return RunControls::Cancel;
    }
    let failed = |state: ActionState| state.is_failure() || state == ActionState::Cancelled;
    if failed(run) || jobs.iter().any(|job| failed(job_state(job))) {
        RunControls::RerunFailed
    } else {
        RunControls::RerunAll
    }
}

/// Where a re-run job went once its new attempt is listed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RerunFollow {
    /// The old job is still listed: the new attempt is not in yet.
    Pending,
    /// The job of the same name that replaced it.
    Moved(u64),
    /// The new attempt has no job of that name.
    Lost,
}

/// A re-run job starts again under a new id; it keeps its name.
fn follow_rerun(jobs: &[WorkflowJob], old: u64, name: &str) -> RerunFollow {
    if jobs.iter().any(|job| job.id == old) {
        return RerunFollow::Pending;
    }
    jobs.iter()
        .find(|job| job.name == name)
        .map_or(RerunFollow::Lost, |job| RerunFollow::Moved(job.id))
}

/// A log GitHub answers as missing is still on its way while its job runs or
/// for a moment after it finished; after that, or for a job that never
/// finished, it has expired and is not asked for again. A job not yet read
/// leaves the answer as it is.
fn classify_log(logs: JobLogResult, job: Option<&WorkflowJob>, now: i64) -> JobLogResult {
    let archiving = |job: &WorkflowJob| {
        job_state(job).is_active()
            || job
                .completed_at
                .as_deref()
                .and_then(parse_timestamp)
                .is_some_and(|completed| now - completed <= LOG_ARCHIVE_GRACE_SECS)
    };
    match (logs, job) {
        (JobLogResult::UnavailableWhileRunning, Some(job)) if !archiving(job) => {
            JobLogResult::Expired
        }
        (logs, _) => logs,
    }
}

/// A job's log and annotations as last read; `live` while the job was still
/// running then, so the read is made again once it finishes.
#[derive(Default)]
struct CachedJob {
    logs: Option<JobLogResult>,
    annotations: Option<Vec<JobAnnotation>>,
    live: bool,
}

impl CachedJob {
    /// The text bytes held: the log's and the annotations'.
    fn bytes(&self) -> usize {
        let log = match &self.logs {
            Some(JobLogResult::Available { text, .. }) => text.len(),
            _ => 0,
        };
        let annotations = self.annotations.iter().flatten().map(|annotation| {
            annotation.path.len()
                + annotation.title.as_ref().map_or(0, String::len)
                + annotation.message.len()
                + annotation.raw_details.as_ref().map_or(0, String::len)
        });
        log + annotations.sum::<usize>()
    }
}

/// Recently read jobs, so switching between them is instant; bounded both by
/// count and by the bytes their logs hold.
struct JobCache {
    entries: LruCache<u64, CachedJob>,
    max_bytes: usize,
}

impl JobCache {
    fn new(entries: usize, max_bytes: usize) -> Self {
        Self {
            entries: LruCache::new(NonZeroUsize::new(entries.max(1)).expect("at least one entry")),
            max_bytes,
        }
    }

    fn get(&mut self, job_id: u64) -> Option<&CachedJob> {
        self.entries.get(&job_id)
    }

    fn peek(&self, job_id: u64) -> Option<&CachedJob> {
        self.entries.peek(&job_id)
    }

    fn store_logs(&mut self, job_id: u64, logs: JobLogResult, live: bool) {
        let entry = self.entries.get_or_insert_mut(job_id, CachedJob::default);
        entry.logs = Some(logs);
        entry.live |= live;
        self.trim(job_id);
    }

    fn store_annotations(&mut self, job_id: u64, annotations: Vec<JobAnnotation>, live: bool) {
        let entry = self.entries.get_or_insert_mut(job_id, CachedJob::default);
        entry.annotations = Some(annotations);
        entry.live |= live;
        self.trim(job_id);
    }

    fn invalidate(&mut self, job_id: u64) {
        self.entries.pop(&job_id);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn bytes(&self) -> usize {
        self.entries.iter().map(|(_, entry)| entry.bytes()).sum()
    }

    /// Drops the least recent jobs past the byte budget, never `keep`.
    fn trim(&mut self, keep: u64) {
        self.entries.promote(&keep);
        while self.entries.len() > 1 && self.bytes() > self.max_bytes {
            self.entries.pop_lru();
        }
    }
}

pub struct RunDetailView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    session: Option<u64>,
    remote: GitHubRemote,
    run_id: u64,
    run: Load<WorkflowRun>,
    /// The attempt whose jobs are shown; `None` follows the latest.
    attempt: Option<u32>,
    jobs: Load<Vec<WorkflowJob>>,
    timing: Load<WorkflowRunTiming>,
    artifacts: Load<Vec<WorkflowArtifact>>,
    workflow_file: Load<Rc<WorkflowFile>>,
    workflow_task: Option<Task<()>>,
    highlights: HighlightCache,
    section: Section,
    focus_failure: bool,
    canvas: Entity<FlowCanvas>,
    /// Whether the canvas has a real layout yet; the first one is fitted.
    dag_ready: bool,
    log_view: Entity<JobLogView>,
    /// The job [`Self::log_view`] holds.
    shown_job: Option<u64>,
    /// The jobs whose log and annotations are being read.
    log_job: Option<u64>,
    annotation_job: Option<u64>,
    log_retry: Option<Task<()>>,
    job_cache: JobCache,
    filter: Entity<TextInput>,
    filter_open: bool,
    failed_only: bool,
    query: String,
    /// Indices into the jobs of the rows the sidebar lists.
    visible_jobs: Vec<usize>,
    /// The job list's focus, and the job its keyboard row is on.
    jobs_focus: FocusHandle,
    job_cursor: Option<u64>,
    busy: Option<Mutation>,
    /// A job re-run from here, by id and name, until its new attempt lists
    /// the job that replaced it.
    rerun_job: Option<(u64, String)>,
    downloading: HashSet<u64>,
    error: Option<SharedString>,
    generation: u64,
    reads: HashMap<Read, CancellableTask>,
    poll: Option<Task<()>>,
    ticker: Option<Task<()>>,
    extra_polls: u8,
    suspended: bool,
    /// A change landed while out of sight: read everything once shown.
    pending_refresh: bool,
    /// The refresh asked for from the header, until the run and jobs arrive.
    refreshing: bool,
    jobs_scroll: UniformListScrollHandle,
    summary_scroll: ScrollHandle,
    usage_scroll: ScrollHandle,
    artifacts_scroll: ScrollHandle,
    yaml_scroll: UniformListScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<RunDetailEvent> for RunDetailView {}

impl RunDetailView {
    pub fn new(
        context: RepositoryViewContext,
        remote: GitHubRemote,
        run_id: u64,
        initial_run: Option<WorkflowRun>,
        initial_job_id: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let github = github(cx);
        let session = auth_session(github.read(cx));
        let path = initial_run.as_ref().map_or("", |run| run.path.as_str());
        let empty = build_workflow_dag(None, path, &[], layout_config());
        let canvas = cx.new(|cx| FlowCanvas::new(empty, cx));
        let log_view = cx.new(|cx| JobLogView::new(window, cx));
        let filter = cx.new(|cx| {
            TextInput::new_inert(
                TextInputOptions {
                    placeholder: "Filter jobs".into(),
                    leading_icon: Some(ui::ICON_SEARCH),
                    ..TextInputOptions::default()
                },
                cx,
            )
        });
        let subscriptions = vec![
            cx.observe(&github, |this, _, cx| this.account_changed(cx)),
            cx.subscribe(&canvas, |this, _, event: &JobSelected, cx| {
                this.open_section(Section::Job(event.job_id), cx);
            }),
            cx.subscribe(&log_view, |this, _, event: &JobLogEvent, cx| {
                this.log_event(event.clone(), cx);
            }),
            cx.subscribe(&filter, |this, _, _: &TextInputChanged, cx| {
                this.refilter(cx)
            }),
        ];
        let mut this = Self {
            context,
            github,
            session,
            remote,
            run_id,
            run: initial_run
                .filter(|run| run.id == run_id)
                .map_or(Load::Idle, Load::Ready),
            attempt: None,
            jobs: Load::Idle,
            timing: Load::Idle,
            artifacts: Load::Idle,
            workflow_file: Load::Idle,
            workflow_task: None,
            highlights: HighlightCache::default(),
            section: initial_job_id.map_or(Section::Summary, Section::Job),
            focus_failure: false,
            canvas,
            dag_ready: false,
            log_view,
            shown_job: None,
            log_job: None,
            annotation_job: None,
            log_retry: None,
            job_cache: JobCache::new(JOB_CACHE_ENTRIES, JOB_CACHE_BYTES),
            filter,
            filter_open: false,
            failed_only: false,
            query: String::new(),
            visible_jobs: Vec::new(),
            jobs_focus: cx.focus_handle(),
            job_cursor: None,
            busy: None,
            rerun_job: None,
            downloading: HashSet::new(),
            error: None,
            generation: 0,
            reads: HashMap::new(),
            poll: None,
            ticker: None,
            extra_polls: 0,
            suspended: false,
            pending_refresh: false,
            refreshing: false,
            jobs_scroll: UniformListScrollHandle::new(),
            summary_scroll: ScrollHandle::new(),
            usage_scroll: ScrollHandle::new(),
            artifacts_scroll: ScrollHandle::new(),
            yaml_scroll: UniformListScrollHandle::new(),
            _subscriptions: subscriptions,
        };
        // Loading opens the initial section, so a deep-linked job's log is
        // read at once, beside the jobs.
        this.load(cx);
        this
    }

    pub fn run_id(&self) -> u64 {
        self.run_id
    }

    pub fn remote_name(&self) -> &str {
        &self.remote.remote
    }

    /// A fresher summary of this run, such as the runs list polled; an
    /// older one than shown is ignored.
    pub fn set_run_summary(&mut self, run: WorkflowRun, cx: &mut Context<Self>) {
        if run.id != self.run_id {
            return;
        }
        if let Some(shown) = self.run.ready() {
            let stamp = |run: &WorkflowRun| parse_timestamp(&run.updated_at);
            if shown == &run || stamp(&run) < stamp(shown) {
                return;
            }
        }
        if self.suspended {
            // A cached detail can be retargeted before its first render.
            // Defer any dependent reads to load().
            self.run = Load::Ready(run);
        } else {
            self.apply_run(run, false, cx);
        }
        cx.notify();
    }

    /// Shows one job's log, or the summary for `None`. A job the older
    /// attempt shown lacks, as a link from a pull request's checks names,
    /// is looked for in the latest attempt.
    pub fn select_job(&mut self, job_id: Option<u64>, cx: &mut Context<Self>) {
        if let Some(job_id) = job_id
            && self.attempt.is_some()
            && self.job(job_id).is_none()
        {
            self.show_attempt(None, cx);
        }
        self.open_section(job_id.map_or(Section::Summary, Section::Job), cx);
    }

    /// Reads everything again, logs included, with the header's refresh
    /// busy until the run and its jobs arrive.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.reload_all(cx);
        self.refreshing =
            self.reads.contains_key(&Read::Run) || self.reads.contains_key(&Read::Jobs);
    }

    /// A cached run keeps its navigation, but releases its job logs and
    /// annotations. The next render reads the selected job again.
    pub fn suspend_reads(&mut self, cx: &mut Context<Self>) {
        self.reads.clear();
        self.workflow_task = None;
        self.poll = None;
        self.ticker = None;
        self.job_cache.clear();
        self.log_job = None;
        self.annotation_job = None;
        self.log_retry = None;
        self.refreshing = false;
        self.suspended = true;
        self.sync_child_visibility(cx);
    }

    /// Reads everything again, logs included.
    fn reload_all(&mut self, cx: &mut Context<Self>) {
        self.job_cache.clear();
        self.error = None;
        self.pending_refresh = false;
        self.load(cx);
    }

    /// Only visible children tick. A hidden job drops its parsed log,
    /// even when the run itself remains on screen.
    fn sync_child_visibility(&mut self, cx: &mut Context<Self>) {
        let shown = !self.suspended;
        let summary = shown && self.section == Section::Summary;
        let job = shown && matches!(self.section, Section::Job(id) if self.job(id).is_some());
        if !job {
            // On return, sync_job_view must restore even the same job id.
            self.shown_job = None;
        }
        self.canvas
            .update(cx, |canvas, cx| canvas.set_suspended(!summary, cx));
        self.log_view
            .update(cx, |view, cx| view.set_suspended(!job, cx));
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
            self.jobs = Load::Idle;
            self.timing = Load::Idle;
            self.artifacts = Load::Idle;
            self.visible_jobs.clear();
            self.job_cache.clear();
            self.busy = None;
            self.rerun_job = None;
            self.downloading.clear();
            self.error = None;
            // Out of sight, the next render reads for the new account.
            if !self.suspended {
                self.load(cx);
            }
        }
        cx.notify();
    }

    // Reads.

    /// Reads all of the run again, keeping what is shown until the new data
    /// arrives.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.reads.clear();
        self.poll = None;
        self.log_job = None;
        self.annotation_job = None;
        self.log_retry = None;
        self.refreshing = false;
        self.suspended = false;
        self.generation += 1;
        self.sync_child_visibility(cx);
        if self.client(cx).is_none() {
            cx.notify();
            return;
        }
        if self.run.ready().is_none() {
            self.run = Load::Loading;
        }
        self.load_run(cx);
        self.load_jobs(cx);
        self.load_timing(cx);
        self.load_artifacts(cx);
        self.load_workflow_file(cx);
        if let Section::Job(job_id) = self.section {
            self.open_section(Section::Job(job_id), cx);
        }
        cx.notify();
    }

    /// Runs `work` on the API pool with a cancellable client; `done` sees the
    /// result unless a newer read of the same kind, a reload, or a suspend
    /// came first.
    fn read<R: Send + 'static>(
        &mut self,
        read: Read,
        cx: &mut Context<Self>,
        work: impl FnOnce(&Client, &RepoRef) -> R + Send + 'static,
        done: impl FnOnce(&mut Self, R, &mut Context<Self>) + 'static,
    ) {
        let Some(client) = self.client(cx) else {
            return;
        };
        let repo = self.remote.repo.clone();
        let generation = self.generation;
        let task = spawn_work_cancellable(
            cx,
            move |cancel| work(&client.with_cancel(cancel), &repo),
            move |this, result, cx| {
                if this.suspended || this.generation != generation {
                    return;
                }
                this.reads.remove(&read);
                done(this, result, cx);
                cx.notify();
            },
        );
        self.reads.insert(read, task);
    }

    fn load_run(&mut self, cx: &mut Context<Self>) {
        let run_id = self.run_id;
        self.read(
            Read::Run,
            cx,
            move |client, repo| client.workflow_run(repo, run_id),
            |this, result, cx| {
                this.end_refresh();
                match result {
                    Ok(run) => this.apply_run(run, true, cx),
                    Err(error) if this.run.ready().is_none() => {
                        this.run = Load::Failed(error.to_string().into());
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
            },
        );
    }

    /// The header's refresh is done once both the run and its jobs are in.
    fn end_refresh(&mut self) {
        if !self.reads.contains_key(&Read::Run) && !self.reads.contains_key(&Read::Jobs) {
            self.refreshing = false;
        }
    }

    fn load_jobs(&mut self, cx: &mut Context<Self>) {
        if self.jobs.ready().is_none() {
            self.jobs = Load::Loading;
        }
        let (run_id, attempt) = (self.run_id, self.attempt);
        self.read(
            Read::Jobs,
            cx,
            move |client, repo| client.workflow_run_jobs(repo, run_id, attempt),
            move |this, result, cx| {
                this.end_refresh();
                if this.attempt != attempt {
                    return;
                }
                match result {
                    Ok(jobs) => this.apply_jobs(jobs, cx),
                    Err(error) if this.jobs.ready().is_none() => {
                        this.jobs = Load::Failed(error.to_string().into());
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
            },
        );
    }

    /// Reads `field` again, keeping what it shows; a failure shows only when
    /// there is nothing to keep.
    fn load_field<T: Send + 'static>(
        &mut self,
        read: Read,
        field: fn(&mut Self) -> &mut Load<T>,
        work: impl FnOnce(&Client, &RepoRef) -> crate::api::Result<T> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if field(self).ready().is_none() {
            *field(self) = Load::Loading;
        }
        self.read(read, cx, work, move |this, result, _| {
            let slot = field(this);
            match result {
                Ok(value) => *slot = Load::Ready(value),
                Err(error) if slot.ready().is_none() => {
                    *slot = Load::Failed(error.to_string().into());
                }
                Err(_) => {}
            }
        });
    }

    /// GitHub is retiring this endpoint; usage falls back to the jobs.
    fn load_timing(&mut self, cx: &mut Context<Self>) {
        let run_id = self.run_id;
        let work = move |client: &Client, repo: &RepoRef| client.workflow_run_timing(repo, run_id);
        self.load_field(Read::Timing, |this| &mut this.timing, work, cx);
    }

    fn load_artifacts(&mut self, cx: &mut Context<Self>) {
        let run_id = self.run_id;
        let work =
            move |client: &Client, repo: &RepoRef| client.workflow_run_artifacts(repo, run_id);
        self.load_field(Read::Artifacts, |this| &mut this.artifacts, work, cx);
    }

    /// The workflow file at the run's commit: from the local repository when
    /// it has the commit, which is instant and spends no API quota, else from
    /// GitHub. A file once read is kept; a commit's files never change.
    fn load_workflow_file(&mut self, cx: &mut Context<Self>) {
        let Some(run) = self.run.ready() else {
            return;
        };
        let (sha, path) = (run.head_sha.clone(), run.path.clone());
        match &self.workflow_file {
            Load::Ready(file) if file.sha == sha && file.path == path => return,
            Load::Loading if self.workflow_task.is_some() => return,
            _ => {}
        }
        let Some(client) = self.client(cx) else {
            return;
        };
        self.workflow_file = Load::Loading;
        let workdir = self.context.repository.workdir().to_path_buf();
        let repo = self.remote.repo.clone();
        self.workflow_task = Some(cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let (local_sha, local_path) = (sha.clone(), path.clone());
            let local = IoPool::Git
                .run(&executor, move || {
                    file_at_commit(&workdir, &local_sha, &local_path)
                })
                .await;
            let result = match local {
                Ok(Some(text)) => Ok((Some(text), YamlSource::Local)),
                _ => {
                    let (remote_sha, remote_path) = (sha.clone(), path.clone());
                    IoPool::Api
                        .run(&executor, move || {
                            client.workflow_file_at_sha(&repo, &remote_path, &remote_sha)
                        })
                        .await
                        .map(|text| (text, YamlSource::GitHub))
                        .map_err(|error| error.to_string())
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.workflow_file_loaded(sha, path, result, cx);
            });
        }));
    }

    fn workflow_file_loaded(
        &mut self,
        sha: String,
        path: String,
        result: Result<(Option<String>, YamlSource), String>,
        cx: &mut Context<Self>,
    ) {
        self.workflow_task = None;
        let current = self
            .run
            .ready()
            .is_some_and(|run| run.head_sha == sha && run.path == path);
        if !current {
            return;
        }
        self.workflow_file = match result {
            Ok((text, source)) => Load::Ready(Rc::new(WorkflowFile::new(sha, path, text, source))),
            Err(error) => Load::Failed(error.into()),
        };
        self.highlights = HighlightCache::default();
        self.rebuild_dag(true, cx);
        cx.notify();
    }

    fn job_live(&self, job_id: u64) -> bool {
        self.job(job_id)
            .is_some_and(|job| job_state(job).is_active())
    }

    /// Reads a job's log and annotations; a job read while running is read
    /// again once it finishes.
    fn load_job(&mut self, job_id: u64, cx: &mut Context<Self>) {
        self.load_logs(job_id, 0, cx);
        self.load_annotations(job_id, cx);
    }

    fn load_logs(&mut self, job_id: u64, retry: u8, cx: &mut Context<Self>) {
        let live = self.job_live(job_id);
        self.log_job = Some(job_id);
        if self.shown_job == Some(job_id) && retry == 0 {
            self.log_view
                .update(cx, |view, cx| view.set_logs(Load::Loading, cx));
        }
        self.read(
            Read::Logs,
            cx,
            move |client, repo| client.job_logs(repo, job_id),
            move |this, result, cx| {
                if this.log_job == Some(job_id) {
                    this.log_job = None;
                }
                let shown = this.shown_job == Some(job_id);
                let logs = match result {
                    Ok(logs) => classify_log(logs, this.job(job_id), now_secs()),
                    Err(error) => {
                        if shown {
                            let error = Load::Failed(error.to_string().into());
                            this.log_view
                                .update(cx, |view, cx| view.set_logs(error, cx));
                        }
                        return;
                    }
                };
                let pending = matches!(logs, JobLogResult::UnavailableWhileRunning);
                let live_now = this.job_live(job_id);
                if shown {
                    let logs = logs.clone();
                    this.log_view
                        .update(cx, |view, cx| view.set_logs(Load::Ready(logs), cx));
                }
                if pending && !live_now && this.jobs.ready().is_some() {
                    // Finished, but not archived yet: ask again shortly.
                    if shown && retry < LOG_RETRIES {
                        this.retry_logs(job_id, retry + 1, cx);
                    }
                    return;
                }
                this.job_cache
                    .store_logs(job_id, logs, live || pending || live_now);
            },
        );
    }

    fn retry_logs(&mut self, job_id: u64, retry: u8, cx: &mut Context<Self>) {
        self.log_retry = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LOG_RETRY_INTERVAL).await;
            let _ = this.update(cx, |this, cx| {
                this.log_retry = None;
                if this.shown_job == Some(job_id) && this.log_job.is_none() {
                    this.load_logs(job_id, retry, cx);
                }
            });
        }));
    }

    fn load_annotations(&mut self, job_id: u64, cx: &mut Context<Self>) {
        let live = self.job_live(job_id);
        self.annotation_job = Some(job_id);
        self.read(
            Read::Annotations,
            cx,
            move |client, repo| client.job_annotations(repo, job_id),
            move |this, result, cx| {
                if this.annotation_job == Some(job_id) {
                    this.annotation_job = None;
                }
                // Annotations are a nicety: a failure leaves the log without them.
                let Ok(annotations) = result else {
                    return;
                };
                if this.shown_job == Some(job_id) {
                    let annotations = annotations.clone();
                    this.log_view
                        .update(cx, |view, cx| view.set_annotations(annotations, cx));
                }
                let live = live || this.job_live(job_id);
                this.job_cache.store_annotations(job_id, annotations, live);
            },
        );
    }

    // Applying reads.

    fn apply_run(&mut self, run: WorkflowRun, fetched: bool, cx: &mut Context<Self>) {
        let was_live = self.is_live();
        let changed = self.run.ready() != Some(&run);
        let latest = self.run.ready().map(|shown| shown.run_attempt);
        // A commit's file is read once; a failed read waits for a refresh.
        let file_changed = self
            .run
            .ready()
            .is_none_or(|shown| shown.head_sha != run.head_sha || shown.path != run.path);
        self.run = Load::Ready(run.clone());
        if file_changed || matches!(self.workflow_file, Load::Idle) {
            self.load_workflow_file(cx);
        }
        if latest.is_some_and(|latest| latest < run.run_attempt) && self.attempt.is_none() {
            self.load_jobs(cx);
        }
        if fetched && changed {
            cx.emit(RunDetailEvent::RunUpdated(run));
        }
        self.settle(was_live, cx);
    }

    /// The next list of jobs is authoritative, including after resuming a
    /// cached run. A manual section or attempt selection cancels this request.
    pub(super) fn focus_first_failure(&mut self, cx: &mut Context<Self>) {
        if self.attempt.is_some() {
            self.show_attempt(None, cx);
        }
        self.focus_failure = true;
    }

    fn apply_jobs(&mut self, jobs: Vec<WorkflowJob>, cx: &mut Context<Self>) {
        let was_live = self.is_live();
        if self.jobs.ready() != Some(&jobs) {
            for job in &jobs {
                let finished = !job_state(job).is_active();
                if finished
                    && self
                        .job_cache
                        .peek(job.id)
                        .is_some_and(|cached| cached.live)
                {
                    self.job_cache.invalidate(job.id);
                }
            }
            self.jobs = Load::Ready(jobs);
            self.refilter_jobs();
            self.rebuild_dag(false, cx);
            self.follow_rerun_job(cx);
            self.sync_child_visibility(cx);
            self.sync_job_view(cx);
        }
        if std::mem::take(&mut self.focus_failure)
            && self.section == Section::Summary
            && let Some(job) = self
                .jobs
                .ready()
                .and_then(|jobs| jobs.iter().find(|job| job_state(job).is_failure()))
        {
            self.open_section(Section::Job(job.id), cx);
        }
        self.settle(was_live, cx);
    }

    /// Once the attempt a job re-run started is listed, shows the job that
    /// replaced it, while the old one is still on screen.
    fn follow_rerun_job(&mut self, cx: &mut Context<Self>) {
        let (Some((old, name)), Some(jobs)) = (&self.rerun_job, self.jobs.ready()) else {
            return;
        };
        let (old, follow) = (*old, follow_rerun(jobs, *old, name));
        match follow {
            RerunFollow::Pending => {}
            RerunFollow::Moved(job_id) => {
                self.rerun_job = None;
                if self.section == Section::Job(old) {
                    self.open_section(Section::Job(job_id), cx);
                }
            }
            RerunFollow::Lost => self.rerun_job = None,
        }
    }

    /// Once a run settles its usage and artifacts are final; read them again.
    /// Live or not, polling and the ticker follow.
    fn settle(&mut self, was_live: bool, cx: &mut Context<Self>) {
        if was_live && !self.is_live() {
            self.load_timing(cx);
            self.load_artifacts(cx);
        }
        self.sync_ticker(cx);
        self.schedule_poll(cx);
    }

    fn rebuild_dag(&mut self, reset: bool, cx: &mut Context<Self>) {
        let Some(jobs) = self.jobs.ready() else {
            return;
        };
        // The graph waits for the workflow file, so it is laid out once.
        let yaml = match &self.workflow_file {
            Load::Ready(file) => file.text.clone(),
            Load::Failed(_) => None,
            Load::Idle | Load::Loading => return,
        };
        let path = self.run.ready().map_or("", |run| run.path.as_str());
        let dag = build_workflow_dag(yaml.as_deref(), path, &runtime_jobs(jobs), layout_config());
        let reset = reset || !self.dag_ready;
        self.dag_ready = true;
        self.canvas
            .update(cx, |canvas, cx| canvas.set_dag(dag, reset, cx));
    }

    /// Puts the selected job, with its latest steps, in the log view, and its
    /// log from the cache or a read.
    fn sync_job_view(&mut self, cx: &mut Context<Self>) {
        let Section::Job(job_id) = self.section else {
            return;
        };
        let Some(job) = self.job(job_id).cloned() else {
            return;
        };
        let rerunning = self.busy == Some(Mutation::RerunJob(job_id));
        self.log_view
            .update(cx, |view, cx| view.set_job(job, rerunning, cx));
        let switched = self.shown_job != Some(job_id);
        self.shown_job = Some(job_id);
        if switched {
            self.log_retry = None;
            let cached = self.job_cache.get(job_id);
            let logs = cached
                .and_then(|cached| cached.logs.clone())
                .map_or(Load::Loading, Load::Ready);
            let annotations = cached
                .and_then(|cached| cached.annotations.clone())
                .unwrap_or_default();
            self.log_view.update(cx, |view, cx| {
                view.set_logs(logs, cx);
                view.set_annotations(annotations, cx);
            });
        }
        let cached = self.job_cache.peek(job_id);
        let has_logs = cached.is_some_and(|cached| cached.logs.is_some());
        let has_annotations = cached.is_some_and(|cached| cached.annotations.is_some());
        if !has_logs && self.log_job != Some(job_id) && self.log_retry.is_none() {
            self.load_logs(job_id, 0, cx);
        }
        if !has_annotations && self.annotation_job != Some(job_id) {
            self.load_annotations(job_id, cx);
        }
    }

    // Polling.

    fn is_live(&self) -> bool {
        self.run
            .ready()
            .is_some_and(|run| run_state(run).is_active())
            || self
                .jobs
                .ready()
                .is_some_and(|jobs| jobs.iter().any(|job| job_state(job).is_active()))
    }

    fn schedule_poll(&mut self, cx: &mut Context<Self>) {
        let wanted = !self.suspended
            && self.client(cx).is_some()
            && (self.is_live() || self.extra_polls > 0);
        if !wanted {
            self.poll = None;
            return;
        }
        if self.poll.is_some() || self.reads.contains_key(&Read::Poll) {
            return;
        }
        self.poll = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(POLL_INTERVAL).await;
            let _ = this.update(cx, |this, cx| {
                this.poll = None;
                // Near the rate limit, background reads wait their turn.
                if this
                    .client(cx)
                    .is_some_and(|client| client.background_paused())
                {
                    this.schedule_poll(cx);
                } else {
                    this.poll_now(cx);
                }
            });
        }));
    }

    fn poll_now(&mut self, cx: &mut Context<Self>) {
        self.extra_polls = self.extra_polls.saturating_sub(1);
        let (run_id, attempt) = (self.run_id, self.attempt);
        self.read(
            Read::Poll,
            cx,
            move |client, repo| {
                (
                    client.workflow_run(repo, run_id),
                    client.workflow_run_jobs(repo, run_id, attempt),
                )
            },
            move |this, (run, jobs), cx| {
                // A failed poll keeps what is shown and tries again.
                if let Ok(run) = run {
                    this.apply_run(run, true, cx);
                }
                if let Ok(jobs) = jobs
                    && this.attempt == attempt
                {
                    this.apply_jobs(jobs, cx);
                }
                this.schedule_poll(cx);
            },
        );
    }

    fn sync_ticker(&mut self, cx: &mut Context<Self>) {
        if self.suspended || !self.is_live() {
            self.ticker = None;
            return;
        }
        if self.ticker.is_none() {
            self.ticker = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(TICK_INTERVAL).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    // Navigation.

    fn open_section(&mut self, section: Section, cx: &mut Context<Self>) {
        self.focus_failure = false;
        if self.section != section {
            self.reads.remove(&Read::Logs);
            self.reads.remove(&Read::Annotations);
            self.log_job = None;
            self.annotation_job = None;
            self.log_retry = None;
        }
        self.section = section;
        self.sync_child_visibility(cx);
        if !self.suspended
            && let Section::Job(job_id) = section
        {
            self.canvas
                .update(cx, |canvas, cx| canvas.set_selected_job(Some(job_id), cx));
            if self.job(job_id).is_some() {
                self.sync_job_view(cx);
            } else if self.jobs.ready().is_none()
                && self.log_job != Some(job_id)
                && self.job_cache.peek(job_id).is_none()
            {
                // The jobs are still on their way; the log need not wait.
                self.load_job(job_id, cx);
            }
        }
        cx.notify();
    }

    fn set_attempt(&mut self, attempt: u32, cx: &mut Context<Self>) {
        let Some(latest) = self.run.ready().map(|run| run.run_attempt) else {
            return;
        };
        let attempt = (attempt != latest).then_some(attempt);
        if attempt == self.attempt {
            return;
        }
        // Every attempt runs jobs of its own.
        if let Section::Job(_) = self.section {
            self.open_section(Section::Summary, cx);
        }
        self.show_attempt(attempt, cx);
        cx.notify();
    }

    /// Reads and shows the jobs of `attempt`, `None` for the latest.
    fn show_attempt(&mut self, attempt: Option<u32>, cx: &mut Context<Self>) {
        self.focus_failure = false;
        self.attempt = attempt;
        self.jobs = Load::Loading;
        self.visible_jobs.clear();
        self.dag_ready = false;
        if !self.suspended {
            self.load_jobs(cx);
        }
    }

    fn open_attempts(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        let Some(run) = self.run.ready() else {
            return;
        };
        let latest = run.run_attempt;
        let current = self.attempt.unwrap_or(latest);
        let view = cx.weak_entity();
        let mut items = vec![HostedMenuItem::Header("Run attempts".into())];
        items.extend((1..=latest).rev().map(|attempt| {
            let view = view.clone();
            let label = if attempt == latest {
                format!("Attempt #{attempt} (latest)")
            } else {
                format!("Attempt #{attempt}")
            };
            let item = HostedMenuItem::action(HostedAction::new(label, move |cx| {
                let _ = view.update(cx, |this, cx| this.set_attempt(attempt, cx));
            }));
            if attempt == current {
                item.with_icon(ICON_CHECK)
            } else {
                item
            }
        }));
        let anchor = point(bounds.origin.x, bounds.bottom_left().y + px(4.0));
        let _ = self.context.window.open_menu(anchor, items, cx);
    }

    fn job(&self, job_id: u64) -> Option<&WorkflowJob> {
        self.jobs.ready()?.iter().find(|job| job.id == job_id)
    }

    // Job filter.

    fn refilter(&mut self, cx: &mut Context<Self>) {
        self.query = ui::input_text(&self.filter, cx);
        self.refilter_jobs();
        cx.notify();
    }

    fn refilter_jobs(&mut self) {
        self.visible_jobs = self.jobs.ready().map_or_else(Vec::new, |jobs| {
            filter_jobs(jobs, &self.query, self.failed_only)
        });
    }

    fn toggle_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_open = !self.filter_open;
        if self.filter_open {
            let focus = self.filter.read(cx).focus_handle();
            window.focus(&focus, cx);
        } else {
            self.failed_only = false;
            ui::set_input(&self.filter, "", cx);
        }
        self.refilter(cx);
    }

    // Job list keys.

    /// Up/Down or `k`/`j` move the job list's keyboard row; Enter opens its
    /// job. Other keys go on to the host.
    fn jobs_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.jobs_focus.is_focused(window) {
            return;
        }
        match list_key(&event.keystroke) {
            Some(ListKey::Step(Step::By(delta))) => self.step_job_cursor(delta, cx),
            Some(ListKey::Open) => {
                let Some(job_id) = self.job_cursor() else {
                    return;
                };
                self.open_section(Section::Job(job_id), cx);
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// The job the keyboard row is on: where it last moved, else the job
    /// shown.
    fn job_cursor(&self) -> Option<u64> {
        let shown = match self.section {
            Section::Job(job_id) => Some(job_id),
            _ => None,
        };
        self.job_cursor.or(shown)
    }

    fn step_job_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        let target = {
            let Some(jobs) = self.jobs.ready() else {
                return;
            };
            let id_at = |row: usize| {
                let job = jobs.get(*self.visible_jobs.get(row)?)?;
                Some(job.id)
            };
            let rows = self.visible_jobs.len();
            let current = self
                .job_cursor()
                .and_then(|job_id| (0..rows).find(|row| id_at(*row) == Some(job_id)));
            step_row(rows, current, delta).and_then(|row| Some((row, id_at(row)?)))
        };
        let Some((row, job_id)) = target else {
            return;
        };
        self.job_cursor = Some(job_id);
        self.jobs_scroll
            .scroll_to_item(row, ScrollStrategy::Nearest);
        cx.notify();
    }

    // Mutations.

    fn mutate(&mut self, mutation: Mutation, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(client) = self.client(cx) else {
            return;
        };
        let repo = self.remote.repo.clone();
        let run_id = self.run_id;
        let run_number = self.run.ready().map_or(0, |run| run.run_number);
        let job_name = match mutation {
            Mutation::RerunJob(job_id) => self.job(job_id).map(|job| job.name.clone()),
            _ => None,
        };
        let session = client.session();
        self.busy = Some(mutation);
        self.error = None;
        self.sync_rerunning(cx);
        cx.notify();
        spawn_work(
            cx,
            move || match mutation {
                Mutation::Cancel => client.cancel_workflow_run(&repo, run_id),
                Mutation::RerunFailed => client.rerun_failed_jobs(&repo, run_id),
                Mutation::RerunAll => client.rerun_workflow(&repo, run_id),
                Mutation::RerunJob(job_id) => client.rerun_job(&repo, job_id),
                Mutation::Approve => client.approve_workflow_run(&repo, run_id),
            },
            move |this, result, cx| {
                this.busy = None;
                this.sync_rerunning(cx);
                cx.notify();
                if auth_session(this.github.read(cx)) != Some(session) {
                    return;
                }
                match result {
                    Ok(()) => {
                        let message = mutation.started(run_number, job_name.as_deref());
                        let _ = this.context.window.toast(
                            NotificationKind::Success,
                            message,
                            Vec::new(),
                            cx,
                        );
                        cx.emit(RunDetailEvent::RunMutated(run_id));
                        this.mutation_landed(mutation, job_name, cx);
                    }
                    Err(error) => {
                        this.error = Some(format!("{}: {error}", mutation.failed()).into());
                    }
                }
            },
        );
    }

    /// A change GitHub took: a re-run starts a new attempt, which the view
    /// follows, onto the job's new run for a job re-run, else onto the
    /// summary's graph. Everything is read again, and polled a few times
    /// more: at once in sight, else once shown again.
    fn mutation_landed(
        &mut self,
        mutation: Mutation,
        job_name: Option<String>,
        cx: &mut Context<Self>,
    ) {
        match mutation {
            Mutation::Cancel | Mutation::Approve => {}
            Mutation::RerunJob(job_id) => {
                self.attempt = None;
                self.rerun_job = job_name.map(|name| (job_id, name));
            }
            Mutation::RerunAll | Mutation::RerunFailed => {
                self.attempt = None;
                if let Section::Job(_) = self.section {
                    self.open_section(Section::Summary, cx);
                }
            }
        }
        self.extra_polls = MUTATION_POLLS;
        if self.suspended {
            self.pending_refresh = true;
        } else {
            self.reload_all(cx);
        }
    }

    fn sync_rerunning(&mut self, cx: &mut Context<Self>) {
        let rerunning = self
            .shown_job
            .is_some_and(|job_id| self.busy == Some(Mutation::RerunJob(job_id)));
        self.log_view
            .update(cx, |view, cx| view.set_rerunning(rerunning, cx));
    }

    fn log_event(&mut self, event: JobLogEvent, cx: &mut Context<Self>) {
        match event {
            JobLogEvent::RerunJob(job_id) => self.mutate(Mutation::RerunJob(job_id), cx),
            JobLogEvent::OpenUrl(url) => open_https_url(&self.context.window, &url, cx),
            JobLogEvent::SendFailure { job_id, excerpt } => {
                let (Some(run), Some(job)) = (self.run.ready(), self.job(job_id)) else {
                    return;
                };
                if self.section != Section::Job(job_id)
                    || job.run_id != run.id
                    || !job_state(job).is_failure()
                {
                    return;
                }
                crate::hobotnica::JobFailure {
                    repo: &self.remote.repo,
                    run,
                    job,
                    attempt: job.run_attempt.or(self.attempt).unwrap_or(run.run_attempt),
                    excerpt: &excerpt,
                }
                .send(&self.context, cx);
            }
            JobLogEvent::CopyNotice(notice) => {
                let _ =
                    self.context
                        .window
                        .toast(NotificationKind::Success, notice, Vec::new(), cx);
            }
            JobLogEvent::LineContextMenu {
                anchor,
                job_name,
                line_number,
                line_text,
                step_name,
                step_range,
            } => {
                let window = self.context.window.clone();
                let copy_line_text = line_text.clone();
                let mut items = vec![HostedMenuItem::action(HostedAction::new(
                    "Copy line",
                    move |cx| {
                        gitcomet_ui_kit::clipboard::write_text(
                            cx,
                            copy_line_text.clone(),
                            gitcomet_ui_kit::clipboard::CopySource::Extension,
                        );
                        let _ = window.toast(
                            NotificationKind::Success,
                            format!("Copied line {line_number}"),
                            Vec::new(),
                            cx,
                        );
                    },
                ))];
                if let (Some(step_name), Some(step_range)) = (step_name.clone(), step_range) {
                    let log_view = self.log_view.downgrade();
                    let window = self.context.window.clone();
                    items.push(HostedMenuItem::action(HostedAction::new(
                        "Copy step log",
                        move |cx| {
                            let Some(step_text) = log_view
                                .read_with(cx, |view, _| view.line_range_text(step_range.clone()))
                                .ok()
                                .flatten()
                            else {
                                return;
                            };
                            gitcomet_ui_kit::clipboard::write_text(
                                cx,
                                step_text,
                                gitcomet_ui_kit::clipboard::CopySource::Extension,
                            );
                            let _ = window.toast(
                                NotificationKind::Success,
                                format!("Copied log of “{step_name}”"),
                                Vec::new(),
                                cx,
                            );
                        },
                    )));
                }
                let context = self.context.clone();
                let branch = self.run.ready().and_then(|run| run.head_branch.clone());
                let commit_sha = self
                    .run
                    .ready()
                    .map(|run| run.head_sha.clone())
                    .unwrap_or_default();
                let title = match &step_name {
                    Some(step) => format!("CI log: {job_name} · {step} (L{line_number})"),
                    None => format!("CI log: {job_name} (L{line_number})"),
                };
                items.push(HostedMenuItem::Separator);
                items.push(HostedMenuItem::action(HostedAction::new(
                    crate::hobotnica::SEND_LABEL,
                    move |cx| {
                        crate::hobotnica::send_log_snippet(
                            &context,
                            title.clone(),
                            line_text.clone(),
                            branch.as_deref(),
                            &commit_sha,
                            cx,
                        );
                    },
                )));
                let _ = self.context.window.open_menu(anchor, items, cx);
            }
        }
    }
}

// Pure helpers.

fn run_state(run: &WorkflowRun) -> ActionState {
    ActionState::from_api(
        run.status.as_deref().unwrap_or_default(),
        run.conclusion.as_deref(),
    )
}

fn job_state(job: &WorkflowJob) -> ActionState {
    ActionState::from_api(&job.status, job.conclusion.as_deref())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// The layout the flow canvas paints: [`FlowMetrics`], so edges land on ports.
fn layout_config() -> LayoutConfig {
    LayoutConfig {
        card_width: FlowMetrics::CARD_WIDTH,
        single_card_height: FlowMetrics::SINGLE_CARD_HEIGHT,
        matrix_header_height: FlowMetrics::MATRIX_HEADER_HEIGHT,
        matrix_row_height: FlowMetrics::MATRIX_ROW_HEIGHT,
        matrix_pad_v: FlowMetrics::MATRIX_PAD_V,
        column_gap: FlowMetrics::COLUMN_GAP,
        row_gap: FlowMetrics::ROW_GAP,
        canvas_pad_x: FlowMetrics::CANVAS_PAD_X,
        canvas_pad_y: FlowMetrics::CANVAS_PAD_Y,
    }
}

/// The jobs as the DAG builder matches them to the workflow file.
fn runtime_jobs(jobs: &[WorkflowJob]) -> Vec<RuntimeJobInput> {
    jobs.iter()
        .map(|job| {
            let steps_total = job.steps.len().min(usize::from(u16::MAX)) as u16;
            let steps_done = job
                .steps
                .iter()
                .filter(|step| step.status.eq_ignore_ascii_case("completed"))
                .count()
                .min(usize::from(u16::MAX)) as u16;
            RuntimeJobInput {
                id: job.id,
                name: job.name.clone(),
                status: job.status.clone(),
                conclusion: job.conclusion.clone(),
                started_at: job.started_at.clone(),
                completed_at: job.completed_at.clone(),
                html_url: job.html_url.clone(),
                steps_done,
                steps_total,
            }
        })
        .collect()
}

/// Indices of the jobs whose names hold `query` (ignoring case), only the
/// failed ones when `failed_only`.
fn filter_jobs(jobs: &[WorkflowJob], query: &str, failed_only: bool) -> Vec<usize> {
    let query = query.trim().to_lowercase();
    jobs.iter()
        .enumerate()
        .filter(|(_, job)| !failed_only || job_state(job).is_failure())
        .filter(|(_, job)| query.is_empty() || job.name.to_lowercase().contains(&query))
        .map(|(index, _)| index)
        .collect()
}

/// Seconds a job ran: start to finish, or start to `now` while it runs.
fn job_duration_secs(job: &WorkflowJob, now: i64) -> Option<i64> {
    if job.completed_at.is_some() {
        return duration_between(job.started_at.as_deref(), job.completed_at.as_deref());
    }
    let started = parse_timestamp(job.started_at.as_deref()?)?;
    (job_state(job) == ActionState::InProgress).then(|| (now - started).max(0))
}

/// First start to last finish over the jobs; a running job finishes `now`.
fn jobs_span_secs(jobs: &[WorkflowJob], now: i64) -> Option<i64> {
    let start = jobs
        .iter()
        .filter_map(|job| parse_timestamp(job.started_at.as_deref()?))
        .min()?;
    let end = jobs
        .iter()
        .filter_map(|job| match job.completed_at.as_deref() {
            Some(completed) => parse_timestamp(completed),
            None if job_state(job).is_active() && job.started_at.is_some() => Some(now),
            None => None,
        })
        .max()?;
    Some((end - start).max(0))
}

/// The run's wall-clock time. A live run counts from its start to `now`; a
/// finished one takes GitHub's own figure, then its start to its last update,
/// then the span of its jobs. An earlier attempt has only its jobs to go by.
fn total_duration_secs(
    run: &WorkflowRun,
    timing: Option<&WorkflowRunTiming>,
    jobs: &[WorkflowJob],
    latest_attempt: bool,
    now: i64,
) -> Option<i64> {
    if latest_attempt {
        if run_state(run).is_active() {
            let started = run.run_started_at.as_deref().unwrap_or(&run.created_at);
            return parse_timestamp(started).map(|started| (now - started).max(0));
        }
        if let Some(ms) = timing
            .and_then(|timing| timing.run_duration_ms)
            .filter(|ms| *ms > 0)
        {
            return Some(i64::try_from(ms / 1_000).unwrap_or(i64::MAX));
        }
        if let Some(secs) = duration_between(run.run_started_at.as_deref(), Some(&run.updated_at)) {
            return Some(secs);
        }
    }
    jobs_span_secs(jobs, now)
}

/// What the triggering actor did, as GitHub words a run's trigger.
fn event_verb(event: &str, attempt: u32) -> &'static str {
    if attempt > 1 {
        return "re-ran";
    }
    match event {
        "push" => "pushed",
        "pull_request" | "pull_request_target" => "updated pull request",
        "workflow_dispatch" => "ran the workflow manually",
        "schedule" => "scheduled",
        "release" => "published a release",
        "merge_group" => "queued for merge",
        _ => "triggered",
    }
}

/// The run's page on GitHub, the attempt's when one is picked. GitHub's own
/// link is followed only when it is HTTPS on the remote's host and carries
/// no credentials; any other is replaced by the page built from the remote.
fn run_web_url(run: &WorkflowRun, repo: &RepoRef, attempt: Option<u32>) -> String {
    let page = trusted_web_url(&run.html_url, &repo.host)
        .unwrap_or_else(|| format!("{}/actions/runs/{}", repo.web_url(), run.id));
    match attempt {
        Some(attempt) => format!("{}/attempts/{attempt}", page.trim_end_matches('/')),
        None => page,
    }
}

/// `url` when it is an HTTPS page on `host`, a port included, without a
/// user name or password.
fn trusted_web_url(url: &str, host: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    let authority = match (url.host_str()?, url.port()) {
        (name, Some(port)) => format!("{name}:{port}"),
        (name, None) => name.to_owned(),
    };
    let trusted = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && authority.eq_ignore_ascii_case(host);
    trusted.then(|| url.into())
}

/// The keyboard row `delta` rows from `current`, held to the `rows` listed;
/// with no row yet, the first going down and the last going up.
fn step_row(rows: usize, current: Option<usize>, delta: isize) -> Option<usize> {
    let last = rows.checked_sub(1)?;
    Some(match current {
        Some(row) => row.saturating_add_signed(delta).min(last),
        None if delta > 0 => 0,
        None => last,
    })
}

fn short_sha(sha: &str) -> &str {
    sha.get(..7).unwrap_or(sha)
}

// Drawing.

fn text(theme: AppTheme, size: f32, color: Rgba, content: impl Into<SharedString>) -> Div {
    div()
        .text_size(theme.ui_text(size))
        .text_color(color)
        .child(content.into())
}

/// Body text in the primary colour.
fn body(theme: AppTheme, content: impl Into<SharedString>) -> Div {
    text(
        theme,
        TypeScale::BODY_SM,
        theme.colors.foreground.primary,
        content,
    )
}

fn mono(theme: AppTheme, size: f32, color: Rgba, content: impl Into<SharedString>) -> Div {
    text(theme, size, color, content).font_family(UI_MONOSPACE_FONT_FAMILY)
}

/// A section's title at `TITLE`, a card's at `BODY`.
fn heading(theme: AppTheme, size: f32, content: impl Into<SharedString>) -> Div {
    text(theme, size, theme.colors.foreground.primary, content).font_weight(FontWeight::SEMIBOLD)
}

/// A quiet, borderless control drawn as its icon alone.
fn icon_button(id: &'static str, icon: &'static str, theme: AppTheme, scale: UiScale) -> Button {
    let color = theme.colors.foreground.secondary;
    Button::new(id, "")
        .style(ButtonStyle::Subtle)
        .borderless()
        .start_slot(ui::icon(icon, color, scale.scale_f32(13.0)))
}

/// A monospace chip: a commit, a path.
fn mono_chip(
    theme: AppTheme,
    scale: UiScale,
    icon: &'static str,
    content: impl Into<SharedString>,
) -> Div {
    gitcomet_ui_kit::components::MonoChip::new(content)
        .icon(icon)
        .render(theme, scale)
}

/// A centred loading note with the kit's spinner.
fn loading(theme: AppTheme, scale: UiScale, id: &'static str, note: &'static str) -> Div {
    let color = theme.colors.foreground.secondary;
    div()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .gap_2()
        .child(gitcomet_ui_kit::icons::svg_spinner(
            id,
            color,
            scale.px(14.0),
        ))
        .child(text(theme, TypeScale::BODY_SM, color, note))
}

fn plural(count: usize, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

/// A sidebar entry: its element id, icon, label and section.
type NavItem = (&'static str, &'static str, &'static str, Section);

const SUMMARY_NAV: NavItem = (
    "gh-run-nav-summary",
    ICON_ACTIONS,
    "Summary",
    Section::Summary,
);
const DETAIL_NAV: [NavItem; 3] = [
    ("gh-run-nav-usage", ICON_USAGE, "Usage", Section::Usage),
    (
        "gh-run-nav-workflow",
        ICON_WORKFLOW_FILE,
        "Workflow file",
        Section::WorkflowFile,
    ),
    (
        "gh-run-nav-artifacts",
        ICON_ARTIFACTS,
        "Artifacts",
        Section::Artifacts,
    ),
];

impl RunDetailView {
    fn header(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> Div {
        let secondary = theme.colors.foreground.secondary;
        let run = self.run.ready();
        let workflow = run
            .and_then(|run| {
                run.name
                    .clone()
                    .or_else(|| run.path.rsplit('/').next().map(Into::into))
            })
            .unwrap_or_else(|| "Workflow runs".to_owned());
        let back = Button::new("gh-run-back", workflow)
            .style(ButtonStyle::Subtle)
            .borderless()
            .truncate_label()
            .start_slot(ui::icon(ICON_BACK, secondary, scale.scale_f32(13.0)))
            .on_click(theme, cx, |_, _, _, cx| cx.emit(RunDetailEvent::BackToRuns));
        let title = match run {
            Some(run) => {
                let state = run_state(run);
                let title: SharedString = run.display_title.clone().into();
                let number = format!("#{}", run.run_number);
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .min_w_0()
                    .child(state.indicator("gh-run-header-state", theme, scale.scale_f32(18.0)))
                    .child(
                        heading(theme, TypeScale::TITLE, title.clone())
                            .id("gh-run-title")
                            .min_w_0()
                            .truncate()
                            .gitcomet_tooltip(theme, title),
                    )
                    .child(text(theme, TypeScale::TITLE, secondary, number).flex_none())
            }
            None => text(
                theme,
                TypeScale::TITLE,
                secondary,
                format!("Run {}", self.run_id),
            ),
        };
        // A long title keeps its room: the controls wrap below it instead.
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(scale.px(4.0))
            .px(scale.px(16.0))
            .pt(scale.px(8.0))
            .pb(scale.px(10.0))
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .child(div().flex().ml(scale.px(-6.0)).child(back))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_3()
                    .gap_y_1p5()
                    .child(title.flex_1().min_w(scale.px(TITLE_MIN_WIDTH)))
                    .children(run.map(|run| self.controls(run, theme, scale, cx))),
            )
    }

    fn controls(
        &self,
        run: &WorkflowRun,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Div {
        let secondary = theme.colors.foreground.secondary;
        let jobs = self.jobs.ready().map_or(&[][..], Vec::as_slice);
        let (busy, signed_in) = (self.busy, self.client(cx).is_some());
        let attempt = (run.run_attempt > 1).then(|| {
            let current = self.attempt.unwrap_or(run.run_attempt);
            Button::new(
                "gh-run-attempt",
                format!("Attempt {current} / {}", run.run_attempt),
            )
            .style(ButtonStyle::Outlined)
            .end_slot(ui::icon(
                ICON_CHEVRON_DOWN,
                secondary,
                scale.scale_f32(12.0),
            ))
            .on_click_with_bounds(theme, cx, |this, _, bounds, _, cx| {
                this.open_attempts(bounds, cx);
            })
        });
        // Busy for a refresh asked for, never for the background polls.
        let refresh = icon_button("gh-run-refresh", ICON_REFRESH, theme, scale)
            .busy(self.refreshing)
            .on_click(theme, cx, |this, _, _, cx| this.refresh(cx))
            .gitcomet_tooltip(theme, "Refresh".into());
        let url = run_web_url(run, &self.remote.repo, self.attempt);
        let open = Button::new("gh-run-open-web", "Open on GitHub")
            .style(ButtonStyle::Subtle)
            .borderless()
            .start_slot(ui::icon(ICON_EXTERNAL, secondary, scale.scale_f32(13.0)))
            .on_click(theme, cx, move |this, _, _, cx| {
                open_https_url(&this.context.window, &url, cx);
            });
        let mutations: Vec<_> = run_controls(run_state(run), jobs)
            .buttons()
            .iter()
            .map(|&(id, label, mutation, primary)| {
                let style = if primary {
                    ButtonStyle::Filled
                } else {
                    ButtonStyle::Outlined
                };
                Button::new(id, label)
                    .style(style)
                    .busy(busy == Some(mutation))
                    .disabled(busy.is_some() || !signed_in)
                    .on_click(theme, cx, move |this, _, _, cx| this.mutate(mutation, cx))
            })
            .collect();
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .max_w_full()
            .ml_auto()
            .items_center()
            .gap_1()
            .children(attempt)
            .children(mutations)
            .child(refresh)
            .child(open)
    }

    fn banner(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> Option<Div> {
        let message = self.error.clone()?;
        let danger = theme.colors.status.danger.foreground;
        let dismiss = icon_button("gh-run-error-dismiss", ICON_CLOSE, theme, scale)
            .on_click(theme, cx, |this, _, _, cx| {
                this.error = None;
                cx.notify();
            })
            .gitcomet_tooltip(theme, "Dismiss".into());
        Some(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_2()
                .mx(scale.px(16.0))
                .mt(scale.px(10.0))
                .pl(scale.px(12.0))
                .pr(scale.px(4.0))
                .py(scale.px(4.0))
                .rounded(px(theme.radii.panel))
                .border_1()
                .border_color(with_alpha(danger, 0.45))
                .bg(with_alpha(danger, if theme.is_dark { 0.12 } else { 0.08 }))
                .child(ui::icon(ICON_ALERT, danger, scale.scale_f32(14.0)))
                .child(div().flex_1().min_w_0().child(message))
                .child(dismiss),
        )
    }

    // Sidebar.

    fn sidebar(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> Div {
        let secondary = theme.colors.foreground.secondary;
        let subtle = theme.colors.stroke.subtle;
        let total = self.jobs.ready().map_or(0, Vec::len);
        let tip = if self.filter_open {
            "Clear the filter"
        } else {
            "Filter jobs"
        };
        let filter = icon_button("gh-run-jobs-filter", ICON_FILTER, theme, scale)
            .selected(self.filter_open)
            .on_click(theme, cx, |this, _, window, cx| {
                this.toggle_filter(window, cx)
            })
            .gitcomet_tooltip(theme, tip.into());
        let jobs_header = div()
            .flex()
            .items_center()
            .pr_1()
            .child(sidebar_section_label(theme, "All jobs"))
            .when(total > 0, |row| {
                row.child(ui::muted(theme, total.to_string()).pt_3().pb_1())
            })
            .child(div().flex_1())
            .child(filter);
        let filter_bar = self.filter_open.then(|| {
            let failed = self.jobs.ready().map_or(0, |jobs| {
                jobs.iter()
                    .filter(|job| job_state(job).is_failure())
                    .count()
            });
            let scope = SegmentedControl::new("gh-run-jobs-scope")
                .segment(
                    Segment::new("gh-run-jobs-all", format!("All ({total})"))
                        .selected(!self.failed_only),
                )
                .segment(
                    Segment::new("gh-run-jobs-failed", format!("Failed ({failed})"))
                        .selected(self.failed_only),
                )
                .render(theme, scale, cx, |this, index, _, cx| {
                    this.failed_only = index == 1;
                    this.refilter_jobs();
                    cx.notify();
                });
            div()
                .flex()
                .flex_col()
                .gap(scale.px(6.0))
                .px_2()
                .pb(scale.px(6.0))
                .child(self.filter.clone())
                .child(scope)
        });
        let details = div()
            .flex()
            .flex_col()
            .flex_none()
            .pb(scale.px(8.0))
            .border_t_1()
            .border_color(subtle)
            .child(sidebar_section_label(theme, "Run details"))
            .children(DETAIL_NAV.map(|item| self.nav_row(item, theme, scale, cx)));
        div()
            .flex()
            .flex_col()
            .flex_none()
            .w(scale.px(FlowMetrics::RUN_SIDEBAR_WIDTH))
            .h_full()
            .min_h_0()
            .border_r_1()
            .border_color(subtle)
            .bg(sidebar_surface(theme))
            .text_color(secondary)
            .child(
                div()
                    .flex_none()
                    .py(scale.px(6.0))
                    .border_b_1()
                    .border_color(subtle)
                    .child(self.nav_row(SUMMARY_NAV, theme, scale, cx)),
            )
            .child(div().flex_none().child(jobs_header).children(filter_bar))
            .child(self.job_list(theme, scale, cx))
            .child(details)
    }

    /// The row style and state of a sidebar entry.
    fn sidebar_row(
        id: impl Into<gitcomet_ui_kit::gpui::ElementId>,
        selected: bool,
        focused_cursor: bool,
        theme: AppTheme,
        scale: UiScale,
    ) -> Stateful<Div> {
        let style = InteractiveRowStyle::new(theme, sidebar_surface(theme));
        let fill = style.selection_fill(theme.colors.interaction.selected_background);
        let row = div()
            .id(id)
            .relative()
            .h(scale.px(SIDEBAR_ROW_HEIGHT))
            .mx_1()
            .flex()
            .items_center()
            .gap_2()
            .pl(scale.px(10.0))
            .pr_2()
            .cursor_pointer()
            .interactive_row(
                style,
                InteractiveRowState::default().selected(selected, fill),
            );
        crate::search_list::apply_row_focus_and_selection(
            row,
            selected,
            focused_cursor,
            theme,
            scale,
        )
    }

    fn nav_row(
        &self,
        (id, icon, label, section): NavItem,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let selected = self.section == section;
        let colors = theme.colors.foreground;
        let badge = match (section, &self.artifacts) {
            (Section::Artifacts, Load::Ready(artifacts)) if !artifacts.is_empty() => Some(
                ui::pill(theme, scale, artifacts.len().to_string(), colors.secondary),
            ),
            _ => None,
        };
        Self::sidebar_row(id, selected, false, theme, scale)
            .on_click(cx.listener(move |this, _, _, cx| this.open_section(section, cx)))
            .child(ui::icon(
                icon,
                if selected {
                    colors.primary
                } else {
                    colors.secondary
                },
                scale.scale_f32(14.0),
            ))
            .child(
                text(theme, TypeScale::BODY_SM, colors.primary, label)
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(selected, |label| label.font_weight(FontWeight::MEDIUM)),
            )
            .children(badge)
    }

    fn job_list(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> Div {
        let note = |note: SharedString| {
            ui::muted(theme, note)
                .flex_none()
                .px(scale.px(16.0))
                .py(scale.px(6.0))
        };
        match &self.jobs {
            Load::Idle | Load::Loading => return note("Loading jobs…".into()),
            Load::Failed(error) => {
                return note(error.clone()).text_color(theme.colors.status.danger.foreground);
            }
            Load::Ready(jobs) if jobs.is_empty() => return note("No jobs yet".into()),
            Load::Ready(_) if self.visible_jobs.is_empty() => {
                return note("No jobs match the filter".into());
            }
            Load::Ready(_) => {}
        }
        let rows = self.visible_jobs.len();
        let list = uniform_list("gh-run-jobs", rows, cx.processor(Self::job_rows))
            .size_full()
            .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
            .track_scroll(&self.jobs_scroll);
        // As tall as its rows, shrinking to scroll when the sidebar is short.
        div()
            .track_focus(&self.jobs_focus)
            .key_context("GitHubRunJobs")
            .on_key_down(cx.listener(Self::jobs_key_down))
            .relative()
            .flex_shrink(1.0)
            .min_h(px(0.0))
            .h(scale.px(SIDEBAR_ROW_HEIGHT * rows as f32 + 4.0))
            .child(restrict_scroll_to_vertical_axis(list))
            .child(Scrollbar::new("gh-run-jobs-scrollbar", self.jobs_scroll.clone()).render(theme))
    }

    fn job_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let Some(jobs) = self.jobs.ready() else {
            return Vec::new();
        };
        let cursor = (self.jobs_focus.is_focused(window) && keyboard_focus_shown())
            .then(|| self.job_cursor())
            .flatten();
        let (now, colors) = (now_secs(), theme.colors.foreground);
        let mut rows = Vec::with_capacity(range.len());
        for job in range.filter_map(|row| jobs.get(*self.visible_jobs.get(row)?)) {
            let state = job_state(job);
            let selected = self.section == Section::Job(job.id);
            let job_id = job.id;
            let name: SharedString = job.name.clone().into();
            let duration = job_duration_secs(job, now).map(format_duration_secs);
            let row = Self::sidebar_row(
                ("gh-run-job", job.id),
                selected,
                cursor == Some(job_id),
                theme,
                scale,
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.job_cursor = Some(job_id);
                window.focus(&this.jobs_focus, cx);
                this.open_section(Section::Job(job_id), cx);
            }))
            .gitcomet_tooltip(theme, format!("{name} · {}", state.label()).into())
            .child(state.indicator(("gh-run-job-state", job.id), theme, scale.scale_f32(14.0)))
            .child(
                text(theme, TypeScale::BODY_SM, colors.primary, name)
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(selected, |name| name.font_weight(FontWeight::MEDIUM)),
            )
            .children(duration.map(|duration| {
                mono(theme, TypeScale::CAPTION, colors.secondary, duration).flex_none()
            }));
            rows.push(row.into_any_element());
        }
        rows
    }

    // Sections.

    fn section_pane(
        &self,
        run: &WorkflowRun,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match self.section {
            Section::Summary => self.summary(run, theme, scale, cx),
            Section::Job(job_id) => self.job_pane(job_id, run, theme, scale, cx),
            Section::Usage => self.usage(run, theme, scale, cx),
            Section::WorkflowFile => self.workflow_pane(run, theme, scale, cx),
            Section::Artifacts => self.artifacts_pane(theme, scale, cx),
        }
    }

    fn retry(
        &self,
        theme: AppTheme,
        scale: UiScale,
        error: SharedString,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        ui::error_state(
            theme,
            scale,
            error,
            cx.listener(|this, _, _, cx| this.refresh(cx)),
        )
        .into_any_element()
    }

    fn summary(
        &self,
        run: &WorkflowRun,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let graph = match (&self.jobs, self.dag_ready) {
            (Load::Failed(error), _) => self.retry(theme, scale, error.clone(), cx),
            (_, true) => self.canvas.clone().into_any_element(),
            (_, false) => ui::card(theme)
                .size_full()
                .child(loading(
                    theme,
                    scale,
                    "gh-run-graph-loading",
                    "Laying out the workflow…",
                ))
                .into_any_element(),
        };
        // The graph takes what the strip leaves, and scrolls past its minimum.
        let content = div()
            .flex()
            .flex_col()
            .gap(scale.px(12.0))
            .p(scale.px(16.0))
            .min_h(relative(1.0))
            .child(self.summary_card(run, theme, scale, cx))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h(scale.px(CANVAS_MIN_HEIGHT))
                    .child(graph),
            );
        ui::scrollable("gh-run-summary", &self.summary_scroll, theme, content).into_any_element()
    }

    fn summary_card(
        &self,
        run: &WorkflowRun,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Div {
        let secondary = theme.colors.foreground.secondary;
        let actor = run.triggering_actor.as_ref().or(run.actor.as_ref());
        let login = actor
            .map_or("GitHub", |actor| actor.login.as_str())
            .to_owned();
        let reference = run
            .pull_requests
            .first()
            .filter(|_| run.event.starts_with("pull_request"))
            .map_or_else(
                || format!("run #{}", run.run_number),
                |pull| format!("#{}", pull.number),
            );
        let trigger = div()
            .flex()
            .flex_col()
            .gap(scale.px(6.0))
            .flex_1()
            .min_w(scale.px(260.0))
            .child(ui::muted(
                theme,
                format!("Triggered via {} {}", run.event, ago(&run.created_at)),
            ))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(scale.px(6.0))
                    .child(author_avatar_sized(theme, scale.px(20.0), &login))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child(login))
                    .child(text(
                        theme,
                        TypeScale::BODY_SM,
                        secondary,
                        event_verb(&run.event, run.run_attempt),
                    ))
                    .child(text(theme, TypeScale::BODY_SM, secondary, reference))
                    .children(
                        run.head_branch
                            .clone()
                            .map(|branch| branch_chip(theme, branch).max_w(scale.px(240.0))),
                    )
                    .child(mono_chip(
                        theme,
                        scale,
                        ICON_COMMIT,
                        short_sha(&run.head_sha).to_owned(),
                    )),
            );

        let state = run_state(run);
        let (_, state_color, state_label) = state.look(theme);
        let status = div()
            .flex()
            .items_center()
            .gap_1p5()
            .child(state.indicator("gh-run-summary-state", theme, scale.scale_f32(14.0)))
            .child(div().text_color(state_color).child(state_label));

        let jobs = self.jobs.ready().map_or(&[][..], Vec::as_slice);
        let latest = self.attempt.is_none();
        let duration = total_duration_secs(run, self.timing.ready(), jobs, latest, now_secs())
            .map_or_else(|| "—".to_owned(), format_duration_secs);
        let duration = div()
            .id("gh-run-total-duration")
            .font_family(UI_MONOSPACE_FONT_FAMILY)
            .cursor_pointer()
            .hover_style(|style| style.underline())
            .on_click(cx.listener(|this, _, _, cx| this.open_section(Section::Usage, cx)))
            .gitcomet_tooltip(theme, "Show usage".into())
            .child(duration);

        let count = self.artifacts.ready().map_or(0, Vec::len);
        let artifacts = match &self.artifacts {
            Load::Ready(_) => div().child(count.to_string()),
            Load::Failed(_) => div().text_color(secondary).child("—"),
            Load::Idle | Load::Loading => div().text_color(secondary).child("…"),
        }
        .id("gh-run-artifact-count")
        .when(count > 0, |link| {
            link.cursor_pointer()
                .underline()
                .text_color(theme.colors.accent.foreground)
                .on_click(cx.listener(|this, _, _, cx| this.open_section(Section::Artifacts, cx)))
                .gitcomet_tooltip(theme, "Show artifacts".into())
        });

        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap(scale.px(24.0))
            .px(scale.px(16.0))
            .py(scale.px(14.0))
            .rounded(px(theme.radii.panel))
            .border_1()
            .border_color(theme.colors.stroke.default)
            .bg(raised_surface(theme))
            .child(trigger)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_start()
                    .gap(scale.px(36.0))
                    .child(stat_cell(theme, "Status", status.into_any_element()))
                    .child(stat_cell(
                        theme,
                        "Total duration",
                        duration.into_any_element(),
                    ))
                    .child(stat_cell(theme, "Artifacts", artifacts.into_any_element())),
            )
    }

    fn job_pane(
        &self,
        job_id: u64,
        run: &WorkflowRun,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.shown_job == Some(job_id) && self.job(job_id).is_some() {
            return div()
                .size_full()
                .min_w_0()
                .child(self.log_view.clone())
                .into_any_element();
        }
        match &self.jobs {
            Load::Ready(_) => {
                let attempt = self.attempt.unwrap_or(run.run_attempt);
                let back = Button::new("gh-run-job-missing", "Show the summary").on_click(
                    theme,
                    cx,
                    |this, _, _, cx| this.open_section(Section::Summary, cx),
                );
                ui::empty(
                    theme,
                    format!("This job did not run in attempt #{attempt}."),
                )
                .flex_col()
                .gap_2()
                .child(back)
                .into_any_element()
            }
            Load::Failed(error) => self.retry(theme, scale, error.clone(), cx),
            Load::Idle | Load::Loading => {
                loading(theme, scale, "gh-run-job-loading", "Loading the job…").into_any_element()
            }
        }
    }
}

/// A raised card's opaque ground.
fn raised_surface(theme: AppTheme) -> Rgba {
    composite_over(theme.colors.surface.canvas, theme.colors.surface.raised)
}

/// The sidebar's opaque ground.
fn sidebar_surface(theme: AppTheme) -> Rgba {
    composite_over(theme.colors.surface.canvas, theme.colors.surface.panel)
}

impl Render for RunDetailView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.suspended {
            // Back in sight: read again, in full when a change landed while
            // hidden; unless hidden again before the read starts.
            self.suspended = false;
            let refresh = std::mem::take(&mut self.pending_refresh);
            cx.defer_in(window, move |this, _, cx| {
                if this.suspended {
                    this.pending_refresh |= refresh;
                } else if refresh {
                    this.reload_all(cx);
                } else {
                    this.load(cx);
                }
            });
        }
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let root = div()
            .id("gh-run-detail")
            .size_full()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .bg(theme.colors.surface.canvas)
            .text_color(theme.colors.foreground.primary)
            .text_size(theme.ui_text(TypeScale::BODY_SM))
            .child(self.header(theme, scale, cx))
            .children(self.banner(theme, scale, cx));
        let run = match &self.run {
            Load::Ready(run) => run.clone(),
            Load::Failed(error) => return root.child(self.retry(theme, scale, error.clone(), cx)),
            _ if matches!(self.github.read(cx).account, Account::SignedOut(_)) => {
                return root.child(ui::empty(theme, "Sign in to GitHub to see this run."));
            }
            Load::Idle | Load::Loading => {
                return root.child(loading(theme, scale, "gh-run-loading", "Loading the run…"));
            }
        };
        let pane = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(self.section_pane(&run, theme, scale, cx));
        root.child(
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(self.sidebar(theme, scale, cx))
                .child(pane),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::workflow_graph::{DagNodeKind, WorkflowDag};
    use serde_json::json;

    /// A job of run 42; `start` and `end` are times on 2026-11-28, `""` for none.
    pub(super) fn job(
        id: u64,
        name: &str,
        state: (&str, Option<&str>),
        start: &str,
        end: &str,
    ) -> WorkflowJob {
        let at = |time: &str| (!time.is_empty()).then(|| format!("2026-11-28T{time}Z"));
        serde_json::from_value(json!({
            "id": id, "run_id": 42, "name": name, "status": state.0, "conclusion": state.1,
            "started_at": at(start), "completed_at": at(end),
            "html_url": format!("https://github.com/octo/repo/actions/runs/42/job/{id}"),
        }))
        .unwrap()
    }

    pub(super) const OK: (&str, Option<&str>) = ("completed", Some("success"));
    pub(super) const FAILED: (&str, Option<&str>) = ("completed", Some("failure"));
    pub(super) const CANCELLED: (&str, Option<&str>) = ("completed", Some("cancelled"));
    pub(super) const SKIPPED: (&str, Option<&str>) = ("completed", Some("skipped"));
    pub(super) const RUNNING: (&str, Option<&str>) = ("in_progress", None);
    const QUEUED: (&str, Option<&str>) = ("queued", None);

    fn run(status: &str, conclusion: Option<&str>) -> WorkflowRun {
        serde_json::from_value(json!({
            "id": 42, "name": "CI", "display_title": "Fix tests", "run_number": 12,
            "run_attempt": 1, "event": "push", "status": status, "conclusion": conclusion,
            "workflow_id": 7, "path": ".github/workflows/ci.yml", "head_branch": "main",
            "head_sha": "bd1152a1227de51436f3c34463e032ab2474bc9d",
            "html_url": "https://github.com/octo/repo/actions/runs/42",
            "created_at": "2026-11-28T09:00:00Z", "updated_at": "2026-11-28T09:10:00Z",
            "run_started_at": "2026-11-28T09:01:00Z",
        }))
        .unwrap()
    }

    /// Seconds since the epoch of a time on 2026-11-28.
    pub(super) fn at(time: &str) -> i64 {
        parse_timestamp(&format!("2026-11-28T{time}Z")).unwrap()
    }

    fn timing(run_duration_ms: Option<u64>) -> WorkflowRunTiming {
        WorkflowRunTiming {
            billable: Default::default(),
            run_duration_ms,
        }
    }

    #[test]
    fn job_durations_tick_only_while_running() {
        let now = at("09:05:00");
        let duration = |state, start, end| job_duration_secs(&job(1, "j", state, start, end), now);
        assert_eq!(duration(OK, "09:01:00", "09:02:30"), Some(90));
        assert_eq!(duration(RUNNING, "09:03:00", ""), Some(120));
        assert_eq!(duration(QUEUED, "09:03:00", ""), None);
        assert_eq!(duration(SKIPPED, "", ""), None);
    }

    #[test]
    fn total_duration_falls_back_from_live_to_timing_to_run_to_jobs() {
        let now = at("09:30:00");
        let jobs = [
            job(1, "build", OK, "09:02:00", "09:04:00"),
            job(2, "test", FAILED, "09:03:00", "09:07:00"),
        ];
        let total = |run: &WorkflowRun, timing: Option<&WorkflowRunTiming>, latest| {
            total_duration_secs(run, timing, &jobs, latest, now)
        };
        // Live: from the run's start, or its creation, until now.
        let mut live = run("in_progress", None);
        assert_eq!(total(&live, None, true), Some(29 * 60));
        live.run_started_at = None;
        assert_eq!(total(&live, None, true), Some(30 * 60));
        // Finished: GitHub's own figure, then the run's own timestamps.
        let mut done = run("completed", Some("failure"));
        assert_eq!(total(&done, Some(&timing(Some(301_500))), true), Some(301));
        assert_eq!(total(&done, Some(&timing(Some(0))), true), Some(9 * 60));
        assert_eq!(total(&done, None, true), Some(9 * 60));
        // An earlier attempt, or a run without a start: the jobs' span.
        assert_eq!(
            total(&done, Some(&timing(Some(301_500))), false),
            Some(5 * 60)
        );
        done.run_started_at = None;
        assert_eq!(total(&done, None, true), Some(5 * 60));
        assert_eq!(total_duration_secs(&done, None, &[], true, now), None);
    }

    #[test]
    fn job_span_runs_live_jobs_until_now() {
        let jobs = [
            job(1, "build", OK, "09:02:00", "09:04:00"),
            job(2, "test", RUNNING, "09:05:00", ""),
            job(3, "deploy", QUEUED, "", ""),
        ];
        assert_eq!(jobs_span_secs(&jobs, at("09:10:00")), Some(8 * 60));
        assert_eq!(jobs_span_secs(&jobs[2..], at("09:10:00")), None);
    }

    #[test]
    fn sidebar_filter_matches_names_and_failures() {
        let jobs = [
            job(1, "Build (linux)", OK, "", ""),
            job(2, "Test (linux)", FAILED, "", ""),
            job(3, "Test (macOS)", ("completed", Some("timed_out")), "", ""),
            job(4, "Lint", CANCELLED, "", ""),
            job(5, "Deploy", RUNNING, "", ""),
        ];
        let none: [usize; 0] = [];
        assert_eq!(filter_jobs(&jobs, "", false), [0, 1, 2, 3, 4]);
        assert_eq!(filter_jobs(&jobs, "  LINUX ", false), [0, 1]);
        assert_eq!(filter_jobs(&jobs, "", true), [1, 2]);
        assert_eq!(filter_jobs(&jobs, "macos", true), [2]);
        assert_eq!(filter_jobs(&jobs, "build", true), none);
        assert_eq!(filter_jobs(&jobs, "nothing", false), none);
    }

    #[test]
    fn layout_config_follows_flow_metrics() {
        // `layout_config` is built from `FlowMetrics`; the graph's own
        // default must agree, field for field.
        let ours = format!("{:?}", layout_config());
        assert_eq!(ours, format!("{:?}", LayoutConfig::default()));
        assert!(ours.contains(&format!("card_width: {:?}", FlowMetrics::CARD_WIDTH)));
    }

    #[test]
    fn runtime_jobs_carry_every_field_the_graph_reads() {
        let source = job(7, "Test (linux)", FAILED, "09:02:00", "09:04:00");
        let [input] = runtime_jobs(std::slice::from_ref(&source))
            .try_into()
            .unwrap();
        let expected = RuntimeJobInput {
            id: 7,
            name: "Test (linux)".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            started_at: Some("2026-11-28T09:02:00Z".into()),
            completed_at: Some("2026-11-28T09:04:00Z".into()),
            html_url: source.html_url.clone(),
            steps_done: 0,
            steps_total: 0,
        };
        assert_eq!(input, expected);
    }

    #[test]
    fn runtime_jobs_lay_out_as_the_workflow_graph() {
        let yaml = [
            "name: CI",
            "on: push",
            "jobs:",
            "  build: { runs-on: ubuntu-latest, steps: [] }",
            "  test:",
            "    needs: build",
            "    strategy: { matrix: { os: [linux, macos] } }",
            "    runs-on: ${{ matrix.os }}",
            "    steps: []",
            "  deploy: { needs: [test], runs-on: ubuntu-latest, steps: [] }",
        ]
        .join("\n");
        let jobs = runtime_jobs(&[
            job(1, "build", OK, "", ""),
            job(2, "test (linux)", OK, "", ""),
            job(3, "test (macos)", RUNNING, "", ""),
            job(4, "deploy", QUEUED, "", ""),
        ]);
        let path = ".github/workflows/ci.yml";
        let dag = build_workflow_dag(Some(&yaml), path, &jobs, layout_config());
        assert!(dag.yaml_loaded);
        assert_eq!(dag.workflow_name.as_deref(), Some("CI"));
        assert_eq!(dag.workflow_file_name, "ci.yml");
        assert_eq!(dag.nodes.len(), 3);
        let matrix = dag.nodes.iter().find_map(|node| match &node.kind {
            DagNodeKind::Matrix { jobs, .. } => Some(jobs.iter().map(|job| job.id).collect()),
            DagNodeKind::Single(_) => None,
        });
        assert_eq!(matrix, Some(vec![2, 3]), "the test legs form a matrix");
        assert_eq!(dag.edges.len(), 2);
        let columns: Vec<_> = dag.nodes.iter().map(|node| node.column).collect();
        assert!(
            columns.is_sorted() && columns[0] < columns[2],
            "{columns:?}"
        );

        // Without the workflow file every job stands alone.
        let plain = build_workflow_dag(None, path, &jobs, layout_config());
        assert!(!plain.yaml_loaded);
        assert_eq!((plain.nodes.len(), plain.edges.len()), (4, 0));
        let empty: WorkflowDag = build_workflow_dag(None, "", &[], layout_config());
        assert!(empty.nodes.is_empty());
    }

    #[test]
    fn header_offers_cancel_while_live_and_reruns_once_done() {
        use ActionState::*;
        let ok = job(1, "build", OK, "", "");
        let failed = job(2, "test", FAILED, "", "");
        let cancelled = job(3, "lint", CANCELLED, "", "");
        let running = job(4, "deploy", RUNNING, "", "");
        for (run, jobs, expected) in [
            (InProgress, vec![], RunControls::Cancel),
            (Queued, vec![ok.clone()], RunControls::Cancel),
            (Success, vec![ok.clone(), running], RunControls::Cancel),
            (Failure, vec![ok.clone()], RunControls::RerunFailed),
            (Success, vec![ok.clone(), failed], RunControls::RerunFailed),
            (
                Cancelled,
                vec![ok.clone(), cancelled],
                RunControls::RerunFailed,
            ),
            (Success, vec![ok.clone()], RunControls::RerunAll),
            (Skipped, vec![], RunControls::RerunAll),
            (ActionRequired, vec![], RunControls::Approve),
            (ActionRequired, vec![ok], RunControls::Approve),
        ] {
            assert_eq!(run_controls(run, &jobs), expected, "{run:?}");
        }
        // A run waiting on approval offers to approve it, as the primary
        // action, and no re-run.
        let waiting = run("completed", Some("action_required"));
        let controls = run_controls(run_state(&waiting), &[]);
        let [(id, label, mutation, primary)] = controls.buttons() else {
            panic!("{:?}", controls.buttons());
        };
        assert_eq!((*id, *label), ("gh-run-approve", "Approve and run"));
        assert_eq!((*mutation, *primary), (Mutation::Approve, true));
        assert_eq!(Mutation::Approve.started(12, None), "Approved workflow run");
        let labels = |controls: RunControls| -> Vec<_> {
            controls.buttons().iter().map(|button| button.1).collect()
        };
        assert_eq!(
            labels(RunControls::RerunFailed),
            ["Re-run failed", "Re-run all"]
        );
        assert_eq!(labels(RunControls::RerunAll), ["Re-run all"]);
        assert_eq!(labels(RunControls::Cancel), ["Cancel run"]);
    }

    #[test]
    fn job_cache_is_bounded_by_count_and_bytes() {
        let log = |bytes| JobLogResult::Available {
            text: "x".repeat(bytes).into(),
            truncated: false,
        };
        let mut cache = JobCache::new(3, 100);
        for job_id in 1..=4 {
            cache.store_logs(job_id, log(10), false);
        }
        assert!(cache.peek(1).is_none(), "the least recent job leaves first");
        assert!(cache.get(2).is_some());
        cache.store_logs(5, log(90), false);
        assert!(cache.peek(5).is_some(), "the job just read stays");
        assert!(cache.bytes() <= 100, "{}", cache.bytes());
        // A job larger than the whole budget is still kept while shown.
        cache.store_logs(6, log(500), true);
        assert_eq!(cache.entries.len(), 1);
        cache.store_annotations(6, Vec::new(), false);
        let kept = cache.peek(6).unwrap();
        assert!(kept.live && kept.logs.is_some() && kept.annotations.is_some());
        cache.invalidate(6);
        assert!(cache.peek(6).is_none());

        // Annotations count against the budget too.
        let annotation: JobAnnotation = serde_json::from_value(json!({
            "path": "src/lib.rs", "start_line": 1, "end_line": 1,
            "annotation_level": "failure", "message": "m".repeat(40),
            "title": "t".repeat(20), "raw_details": "r".repeat(30),
        }))
        .unwrap();
        let mut cache = JobCache::new(3, 100);
        cache.store_logs(1, log(10), false);
        cache.store_annotations(2, vec![annotation.clone()], false);
        assert_eq!(cache.peek(2).unwrap().bytes(), 10 + 40 + 20 + 30);
        assert_eq!(
            cache.bytes(),
            100,
            "the job just read stays, the oldest goes"
        );
        assert!(cache.peek(1).is_none());
        cache.store_annotations(3, vec![annotation; 2], false);
        assert_eq!(cache.entries.len(), 1, "{}", cache.bytes());
    }

    #[test]
    fn triggers_and_labels_read_naturally() {
        assert_eq!(event_verb("push", 1), "pushed");
        assert_eq!(event_verb("pull_request", 1), "updated pull request");
        assert_eq!(event_verb("push", 2), "re-ran");
        assert_eq!(event_verb("something_new", 1), "triggered");
        let shown = run("completed", Some("success"));
        assert_eq!(short_sha(&shown.head_sha), "bd1152a");
        assert_eq!(short_sha("abc"), "abc");
        assert_eq!(plural(1, "job"), "1 job");
        assert_eq!(plural(3, "job"), "3 jobs");
    }

    #[test]
    fn run_links_open_only_https_pages_on_the_remotes_host() {
        let repo = RepoRef::new("octo", "repo");
        let mut shown = run("completed", Some("success"));
        assert_eq!(run_web_url(&shown, &repo, None), shown.html_url);
        let first = "https://github.com/octo/repo/actions/runs/42/attempts/1";
        assert_eq!(run_web_url(&shown, &repo, Some(1)), first);
        let built = "https://github.com/octo/repo/actions/runs/42";
        for url in [
            "http://github.com/octo/repo/actions/runs/42",
            "https://evil.example/octo/repo/actions/runs/42",
            "https://github.com.evil.example/octo/repo/actions/runs/42",
            "https://user:secret@github.com/octo/repo/actions/runs/42",
            "https://github.com:8443/octo/repo/actions/runs/42",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "",
        ] {
            shown.html_url = url.into();
            assert_eq!(run_web_url(&shown, &repo, None), built, "{url:?}");
            assert_eq!(
                run_web_url(&shown, &repo, Some(2)),
                format!("{built}/attempts/2"),
                "{url:?}"
            );
        }
        // An Enterprise host, with its port, and host names in any case.
        let enterprise = RepoRef {
            host: "ghe.example.com:8443".into(),
            ..RepoRef::new("team", "app")
        };
        shown.html_url = "https://GHE.example.com:8443/team/app/actions/runs/42/".into();
        assert_eq!(
            run_web_url(&shown, &enterprise, Some(3)),
            "https://ghe.example.com:8443/team/app/actions/runs/42/attempts/3"
        );
        shown.html_url = "https://github.com/team/app/actions/runs/42".into();
        assert_eq!(
            run_web_url(&shown, &enterprise, None),
            "https://ghe.example.com:8443/team/app/actions/runs/42"
        );
    }

    #[test]
    fn missing_logs_expire_unless_their_job_runs_or_just_finished() {
        let now = at("10:00:00");
        let missing = JobLogResult::UnavailableWhileRunning;
        let classify = |job: Option<&WorkflowJob>| classify_log(missing.clone(), job, now);
        // Running, or finished within the grace: GitHub is still archiving.
        assert_eq!(
            classify(Some(&job(1, "a", RUNNING, "09:50:00", ""))),
            missing
        );
        assert_eq!(classify(Some(&job(1, "a", QUEUED, "", ""))), missing);
        let recent = job(1, "a", OK, "09:50:00", "09:57:00");
        assert_eq!(classify(Some(&recent)), missing, "3 minutes ago, just in");
        // Finished longer ago, or never: the log is gone.
        let old = job(1, "a", FAILED, "09:50:00", "09:56:59");
        assert_eq!(classify(Some(&old)), JobLogResult::Expired);
        let undated = job(1, "a", OK, "", "");
        assert_eq!(classify(Some(&undated)), JobLogResult::Expired);
        // A job not yet read keeps its answer, and so does a log that came.
        assert_eq!(classify(None), missing);
        let log = JobLogResult::Available {
            text: "done".into(),
            truncated: false,
        };
        assert_eq!(classify_log(log.clone(), Some(&old), now), log);
        assert_eq!(
            classify_log(JobLogResult::Expired, Some(&recent), now),
            JobLogResult::Expired
        );
    }

    #[test]
    fn a_rerun_job_is_followed_to_its_new_attempt_by_name() {
        let first = [
            job(11, "build", OK, "", ""),
            job(12, "test (linux)", FAILED, "", ""),
            job(13, "test (macos)", OK, "", ""),
        ];
        assert_eq!(
            follow_rerun(&first, 12, "test (linux)"),
            RerunFollow::Pending
        );
        let second = [
            job(11, "build", OK, "", ""),
            job(22, "test (linux)", QUEUED, "", ""),
            job(13, "test (macos)", OK, "", ""),
        ];
        assert_eq!(
            follow_rerun(&second, 12, "test (linux)"),
            RerunFollow::Moved(22)
        );
        assert_eq!(follow_rerun(&second, 12, "lint"), RerunFollow::Lost);
        assert_eq!(follow_rerun(&[], 12, "test (linux)"), RerunFollow::Lost);
    }

    #[test]
    fn the_job_list_keyboard_row_steps_within_the_rows() {
        assert_eq!(step_row(0, None, 1), None);
        assert_eq!(step_row(0, Some(0), -1), None);
        assert_eq!(step_row(3, None, 1), Some(0));
        assert_eq!(step_row(3, None, -1), Some(2));
        assert_eq!(step_row(3, Some(0), 1), Some(1));
        assert_eq!(step_row(3, Some(0), -1), Some(0));
        assert_eq!(step_row(3, Some(2), 1), Some(2));
        assert_eq!(step_row(3, Some(5), -1), Some(2), "a stale row is held");
    }

    fn view(
        cx: &mut gpui::TestAppContext,
    ) -> (Entity<RunDetailView>, &mut gpui::VisualTestContext) {
        use gitcomet_extension_api::fake_host::FakeWindowHost;
        let fake = FakeWindowHost::new(gpui::WindowId::from(7));
        let repository = fake.open_repository("/fixture/project");
        cx.update(|cx| {
            GitHub::seed_account(Account::SignedOut("fixture".into()), cx);
        });
        cx.add_window_view(move |window, cx| {
            let context = RepositoryViewContext {
                window: fake.host(),
                repository,
            };
            let remote = GitHubRemote {
                remote: "origin".into(),
                repo: RepoRef::new("octo", "repo"),
                default_branch: None,
            };
            let shown = Some(run("completed", Some("failure")));
            RunDetailView::new(context, remote, 42, shown, Some(12), window, cx)
        })
    }

    #[gpui::test]
    fn failure_shortcut_is_one_shot_and_respects_manual_navigation(cx: &mut gpui::TestAppContext) {
        let (view, cx) = view(cx);
        view.update(cx, |view, cx| {
            let jobs = vec![
                job(11, "build", OK, "", ""),
                job(12, "lint", FAILED, "", ""),
            ];
            view.select_job(None, cx);
            view.focus_first_failure(cx);
            view.apply_jobs(jobs.clone(), cx);
            assert_eq!(view.section, Section::Job(12));
            view.select_job(None, cx);
            view.apply_jobs(jobs.clone(), cx);
            assert_eq!(view.section, Section::Summary);
            view.focus_first_failure(cx);
            view.select_job(Some(11), cx);
            view.apply_jobs(jobs, cx);
            assert_eq!(view.section, Section::Job(11));
        });
    }

    #[gpui::test]
    fn leaving_a_job_reuses_raw_text_but_suspending_the_run_releases_it(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::sync::Arc;
        let (view, cx) = view(cx);
        let raw: Arc<str> = "a job log".into();
        let weak = Arc::downgrade(&raw);
        view.update(cx, |view, cx| {
            view.job_cache.store_logs(
                12,
                JobLogResult::Available {
                    text: raw,
                    truncated: false,
                },
                false,
            );
            view.job_cache.store_annotations(12, Vec::new(), false);
            view.job_cache.store_logs(13, JobLogResult::Expired, false);
            view.apply_jobs(vec![job(12, "test", FAILED, "", "")], cx);
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert_eq!(
                view.log_view.read(cx).line_range_text(0..1).as_deref(),
                Some("a job log")
            );
            view.open_section(Section::Summary, cx);
            assert!(view.log_view.read(cx).line_range_text(0..1).is_none());
            assert_eq!(weak.strong_count(), 1, "only the cache retains the raw log");
            view.select_job(Some(12), cx);
            assert_eq!(view.shown_job, Some(12));
            assert!(view.log_job.is_none() && view.annotation_job.is_none());
        });
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert_eq!(
                view.log_view.read(cx).line_range_text(0..1).as_deref(),
                Some("a job log")
            );
            view.suspend_reads(cx);
            assert!(view.job_cache.entries.is_empty());
            assert!(weak.upgrade().is_none());
            assert!(view.log_view.read(cx).line_range_text(0..1).is_none());
            assert_eq!((view.section, view.shown_job), (Section::Job(12), None));
            // A cached view can be retargeted before render resumes its reads.
            view.select_job(Some(12), cx);
            assert!(view.shown_job.is_none() && view.log_job.is_none());
        });
    }

    #[gpui::test]
    fn resuming_requests_the_selected_job_even_when_its_metadata_is_unchanged(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::auth::{SecretToken, TokenSource};
        use ureq::http::{Request, Response};
        use ureq::middleware::MiddlewareNext;
        use ureq::{Body, SendBody};
        let (view, cx) = view(cx);
        view.update(cx, |view, cx| {
            view.apply_jobs(vec![job(12, "test", FAILED, "", "")], cx);
            view.suspend_reads(cx);
            let agent = ureq::Agent::config_builder()
                .middleware(
                    |_: Request<SendBody<'_>>,
                     _: MiddlewareNext<'_>|
                     -> Result<Response<Body>, ureq::Error> {
                        panic!("cancelled read reached the API")
                    },
                )
                .build()
                .into();
            let client = Client::new(SecretToken::new("test-token".into())).with_test_agent(agent);
            view.session = Some(client.session());
            view.github.update(cx, |github, _| {
                github.account = Account::SignedIn {
                    client,
                    login: "octo".into(),
                    avatar_url: None,
                    source: TokenSource::GitHubCli,
                };
            });
            view.select_job(Some(12), cx);
            assert!(view.reads.is_empty());
            view.load(cx);
            assert_eq!(view.shown_job, Some(12));
            assert_eq!((view.log_job, view.annotation_job), (Some(12), Some(12)));
            assert!(view.reads.contains_key(&Read::Logs));
            assert!(view.reads.contains_key(&Read::Annotations));
            // Cancel before any of the queued work runs.
            view.suspend_reads(cx);
            assert!(view.reads.is_empty() && view.log_retry.is_none());
            // This fixture remains mounted. Its next render resumes the view,
            // so restore the signed-out fixture before leaving the update.
            view.github.update(cx, |github, _| {
                github.account = Account::SignedOut("fixture".into());
            });
        });
    }

    #[gpui::test]
    fn a_change_landing_while_hidden_reads_again_once_shown(cx: &mut gpui::TestAppContext) {
        let (view, cx) = view(cx);
        let generation = view.update(cx, |view, cx| {
            assert_eq!(view.section, Section::Job(12));
            view.suspend_reads(cx);
            view.mutation_landed(Mutation::RerunAll, None, cx);
            // Nothing is read, polled or ticked out of sight.
            assert!(view.suspended && view.pending_refresh);
            assert!(view.poll.is_none() && view.ticker.is_none() && view.reads.is_empty());
            assert_eq!(view.extra_polls, MUTATION_POLLS);
            // The new attempt's graph will show, not a job of the old one.
            assert_eq!((view.section, view.attempt), (Section::Summary, None));
            view.generation
        });
        gitcomet_ui_kit::test_support::refresh_and_draw(cx);
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            assert!(!view.suspended && !view.pending_refresh);
            assert_eq!(view.generation, generation + 1, "read once, in full");
            // In sight, a change reads again at once.
            view.mutation_landed(Mutation::Cancel, None, cx);
            assert!(!view.pending_refresh);
            assert_eq!(view.generation, generation + 2);
        });
    }

    #[gpui::test]
    fn a_job_rerun_is_followed_and_a_deep_link_finds_the_latest_attempt(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = view(cx);
        view.update(cx, |view, cx| {
            view.apply_jobs(
                vec![
                    job(11, "build", OK, "", ""),
                    job(12, "test", FAILED, "", ""),
                ],
                cx,
            );
            view.mutation_landed(Mutation::RerunJob(12), Some("test".into()), cx);
            assert_eq!(view.rerun_job, Some((12, "test".into())));
            assert_eq!(view.section, Section::Job(12), "the job stays in view");
            view.apply_jobs(
                vec![
                    job(11, "build", OK, "", ""),
                    job(22, "test", QUEUED, "", ""),
                ],
                cx,
            );
            assert_eq!(view.section, Section::Job(22));
            assert_eq!(view.rerun_job, None);

            // On an older attempt, a link to a job it lacks reads the latest.
            view.attempt = Some(1);
            view.select_job(Some(33), cx);
            assert_eq!((view.attempt, view.section), (None, Section::Job(33)));
            assert!(
                view.jobs.ready().is_none(),
                "the latest attempt's jobs are read"
            );
            // A job the attempt has stays on it.
            view.apply_jobs(vec![job(31, "build", OK, "", "")], cx);
            view.attempt = Some(1);
            view.select_job(Some(31), cx);
            assert_eq!((view.attempt, view.section), (Some(1), Section::Job(31)));
        });
    }

    #[test]
    fn every_icon_is_served() {
        use gitcomet_ui_kit::assets::KitAssets;
        let prefix = format!("extensions/{}/", crate::EXTENSION_ID);
        for path in [
            ICON_ACTIONS,
            ICON_BACK,
            ICON_USAGE,
            ICON_WORKFLOW_FILE,
            ICON_ARTIFACTS,
            ICON_DOWNLOAD,
            ICON_REFRESH,
            ICON_EXTERNAL,
            ICON_COPY,
            ICON_CLOSE,
            ICON_ALERT,
            ICON_CHEVRON_DOWN,
            ICON_CHECK,
            ICON_COMMIT,
            ICON_FILE,
            ICON_FILTER,
        ] {
            let served = match path.strip_prefix(&prefix) {
                Some(local) => ui::ASSETS.iter().any(|(asset, _)| *asset == local),
                None => KitAssets::load_static(path).is_some(),
            };
            assert!(served, "{path} is not served");
        }
    }
}
