//! Virtualized job step list, ANSI/grouped log viewer, and annotations panel.
//!
//! [`JobLogView`] inspects one workflow job: a header with its state, timing,
//! runner and actions; the check run's annotations; the job's steps, each a
//! filter over the log; and the log itself. The log is parsed and wrapped off
//! the main thread and drawn as a virtualized list, so a 100,000-line log
//! scrolls at display rate, and search runs off the main thread over the lines
//! in scope whatever is folded. With the view focused, Up/Down or k/j scroll a
//! row, Page Up/Down a screen, Home/g and End/G to either end, `/` searches,
//! and Alt+Up/Down steps between errors.

mod rows;
mod search;

use self::rows::{
    CachedRow, Level, LogInk, LogRow, RowMetrics, annotation_label, annotation_row, banner,
    capped_list, cells, chip, lines_text, panel, panel_header, quick_copy_right_inset,
    widest_cells,
};
use self::search::{
    LogKey, Matcher, Reveal, VisualRow, WrappedRows, build_scrollbar_markers, build_wrap_rows,
    first_match_from, log_key, page_rows, scrolled, step_match, visual_row_for_line,
    wrap_bucket_cols,
};
use super::api::{JobAnnotation, JobLogResult, WorkflowJob, WorkflowStep};
use super::logs::{ParsedJobLog, StepWindow};
use super::style::{self, ActionState, window_theme};
use crate::search_list::Step;
use crate::ui::{self, Load};
use crate::util::parse_timestamp;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::clipboard::{self, CopySource};
use gitcomet_ui_kit::components::{
    Button, ButtonSlot, ButtonStyle, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle,
    TextInput, TextInputOptions,
};
use gitcomet_ui_kit::font_preferences::tabular_numerals_features;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, Context, Div, Entity, EventEmitter, FocusHandle, FontWeight, KeyDownEvent,
    ListHorizontalSizingBehavior, MouseButton, Pixels, Point, ScrollHandle, ScrollStrategy,
    SharedString, Subscription, Task, UniformListScrollHandle, Window, div, point, px,
    uniform_list,
};
use gitcomet_ui_kit::smooth_scroll::{SmoothScrollAxis, SmoothScrollElement};
use gitcomet_ui_kit::theme::{AppTheme, with_alpha};
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::{Scrollbar, ScrollbarAxis, ScrollbarMarker};
use lru::LruCache;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(super) const ICON_CHEVRON_RIGHT: &str = "icons/chevron_right.svg";
pub(super) const ICON_CHEVRON_DOWN: &str = "icons/chevron_down.svg";
const ICON_RERUN: &str = "icons/refresh.svg";
const ICON_EXTERNAL: &str = "icons/open_external.svg";
pub(super) const ICON_COPY: &str = "icons/copy.svg";
const ICON_PREV: &str = "icons/arrow_up.svg";
const ICON_NEXT: &str = "icons/arrow_down.svg";
const ICON_CLEAR: &str = "icons/generic_close.svg";
pub(super) const ICON_ERROR: &str = "icons/circle_alert.svg";
pub(super) const ICON_WARNING: &str = "icons/warning.svg";
const ICON_CLOCK: &str = "icons/history.svg";
const ICON_GROUPS: &str = "icons/list_tree.svg";
const ICON_RUNNER: &str = "icons/terminal.svg";
const ICON_WRAP: &str = "icons/squash_arrow.svg";

/// Bytes of a line that are drawn. The rest is still searched and copied, but
/// never shaped, so a minified megabyte on one line cannot stall a frame.
pub(super) const MAX_DRAWN_BYTES: usize = 3_000;
/// Rows the steps and annotations panels show before they scroll, half a
/// row more showing that they do.
const STEPS_MAX_ROWS: f32 = 6.5;
const ANNOTATIONS_MAX_ROWS: f32 = 3.5;
/// Panel row heights in design pixels.
const STEP_ROW_HEIGHT: f32 = 26.0;
pub(super) const ANNOTATION_ROW_HEIGHT: f32 = 44.0;
/// The log pane's least height in design pixels, however much stacks above.
const LOG_MIN_HEIGHT: f32 = 160.0;
/// A monospace glyph's advance as a fraction of the font size.
pub(super) const MONO_ADVANCE: f32 = 0.62;
/// Styled rows kept for repaints: several screens of the tallest window.
const CACHED_ROWS: NonZeroUsize = NonZeroUsize::new(1_024).unwrap();
/// Default column bucket before the log pane has been measured once.
const DEFAULT_WRAP_COLS: u16 = 96;

/// What [`JobLogView`] asks its host to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobLogEvent {
    /// Re-run this job (by id) on GitHub.
    RerunJob(u64),
    /// Open this GitHub page in the browser.
    OpenUrl(String),
    /// The log went to the clipboard; worth a toast.
    CopyNotice(SharedString),
    /// Open a context menu for a log line (Copy line, Copy step log, Send to Hobotnica).
    LineContextMenu {
        anchor: Point<Pixels>,
        job_name: String,
        line_number: usize,
        line_text: String,
        step_name: Option<String>,
        step_range: Option<Range<usize>>,
    },
}

/// A job's log as the view holds it.
enum LogState {
    Idle,
    Loading,
    Failed(SharedString),
    /// GitHub serves no log until a job finishes, nor for one that never ran.
    Unavailable,
    Expired,
    Parsing {
        text: Arc<str>,
        truncated: bool,
    },
    Ready {
        text: Arc<str>,
        /// Shared with searches and line wrapping running off the main thread.
        log: Arc<ParsedLog>,
        truncated: bool,
    },
}

impl LogState {
    fn text(&self) -> Option<(Arc<str>, bool)> {
        match self {
            Self::Parsing { text, truncated }
            | Self::Ready {
                text, truncated, ..
            } => Some((text.clone(), *truncated)),
            _ => None,
        }
    }
}

/// A parsed log and each line's drawn width in monospace cells, so the widest
/// visible row (which sizes horizontal scrolling) is found without measuring.
struct ParsedLog {
    log: ParsedJobLog,
    widths: Vec<u16>,
}

impl ParsedLog {
    fn new(raw: &str, steps: &[StepWindow]) -> Self {
        let log = ParsedJobLog::parse(raw, steps);
        let widths = log
            .lines
            .iter()
            .map(|line| {
                let drawn = line.plain.floor_char_boundary(MAX_DRAWN_BYTES);
                let elided = if drawn < line.plain.len() { 24 } else { 0 };
                let label = line
                    .annotation
                    .and_then(annotation_label)
                    .map_or(0, |label| label.len() + 1);
                let cells =
                    cells(&line.plain[..drawn]) + elided + label + 2 * (line.group_depth + 1);
                u16::try_from(cells).unwrap_or(u16::MAX)
            })
            .collect();
        Self { log, widths }
    }
}

/// Enough to return to the same place after discarding a parsed log.
struct LogPosition {
    top: usize,
    matched_line: Option<usize>,
    selected_line: Option<usize>,
    active_error: Option<usize>,
    folded: Vec<bool>,
}

/// Inspects one workflow job: its steps, annotations and log.
pub struct JobLogView {
    job: Option<WorkflowJob>,
    windows: Vec<StepWindow>,
    rerunning: bool,
    logs: LogState,
    annotations: Vec<JobAnnotation>,
    annotations_open: bool,
    annotations_user_toggled: bool,
    steps_open: bool,
    /// Folded `##[group]`s; every group starts folded, as on GitHub.
    collapsed: HashSet<usize>,
    groups_folded_once: bool,
    resume: Option<LogPosition>,
    step_filter: Option<u64>,
    problems_only: bool,
    timestamps: bool,
    /// Soft line-wrap mode backed by off-thread visual row pre-wrapping.
    wrap: bool,
    wrap_cols: u16,
    wrapped: Option<Arc<WrappedRows>>,
    wrap_generation: u64,
    _wrap: Option<Task<()>>,
    /// Scroll target deferred until an in-flight off-thread line-wrap rebuild lands.
    pending_scroll: Option<(usize, ScrollStrategy)>,
    /// Cached scrollbar markers, recomputed only when visible/wrapped/matches change.
    scrollbar_markers: Vec<ScrollbarMarker>,
    /// Clicked / highlighted logical line index.
    selected_line: Option<usize>,
    /// Active error cursor for Prev / Next Error navigation.
    active_error: Option<usize>,
    /// The lines a step and the problem filter keep, folded or not: what
    /// search looks through and what Copy copies.
    scope: Arc<Vec<usize>>,
    /// Line indices of the rows drawn, ascending.
    visible: Vec<usize>,
    /// Monospace cells of the widest row drawn.
    widest_cells: u16,
    search: Entity<TextInput>,
    query: String,
    matcher: Option<Arc<Matcher>>,
    matches: Vec<usize>,
    active_match: Option<usize>,
    search_generation: u64,
    _search: Option<Task<()>>,
    /// Drawn logical lines' text and highlights by line index.
    rows: LruCache<usize, CachedRow>,
    scroll: UniformListScrollHandle,
    steps_scroll: ScrollHandle,
    annotations_scroll: UniformListScrollHandle,
    focus: FocusHandle,
    ink: Option<LogInk>,
    parse_generation: u64,
    _parse: Option<Task<()>>,
    suspended: bool,
    ticker: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<JobLogEvent> for JobLogView {}

impl JobLogView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search = cx.new(|cx| {
            TextInput::new_inert(
                TextInputOptions {
                    placeholder: "Search log…".into(),
                    leading_icon: Some(ui::ICON_SEARCH),
                    ..TextInputOptions::default()
                },
                cx,
            )
        });
        let observe = cx.observe_in(&search, window, |this, _, window, cx| {
            this.search_event(window, cx);
        });
        let view = cx.weak_entity();
        let field = search.read(cx).focus_handle();
        let shift_enter = cx.intercept_keystrokes(move |event, window, cx| {
            let keystroke = &event.keystroke;
            let modifiers = keystroke.modifiers;
            if keystroke.key == "enter"
                && modifiers.shift
                && !(modifiers.control || modifiers.alt || modifiers.platform)
                && field.is_focused(window)
            {
                cx.stop_propagation();
                let _ = view.update(cx, |this, cx| this.go_to_match(false, cx));
            }
        });
        Self {
            job: None,
            windows: Vec::new(),
            rerunning: false,
            logs: LogState::Idle,
            annotations: Vec::new(),
            annotations_open: false,
            annotations_user_toggled: false,
            steps_open: true,
            collapsed: HashSet::new(),
            groups_folded_once: false,
            resume: None,
            step_filter: None,
            problems_only: false,
            timestamps: false,
            wrap: false,
            wrap_cols: DEFAULT_WRAP_COLS,
            wrapped: None,
            wrap_generation: 0,
            _wrap: None,
            pending_scroll: None,
            scrollbar_markers: Vec::new(),
            selected_line: None,
            active_error: None,
            scope: Arc::default(),
            visible: Vec::new(),
            widest_cells: 0,
            search,
            query: String::new(),
            matcher: None,
            matches: Vec::new(),
            active_match: None,
            search_generation: 0,
            _search: None,
            rows: LruCache::new(CACHED_ROWS),
            scroll: UniformListScrollHandle::new(),
            steps_scroll: ScrollHandle::new(),
            annotations_scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            ink: None,
            parse_generation: 0,
            _parse: None,
            suspended: false,
            ticker: None,
            _subscriptions: vec![observe, shift_enter],
        }
    }

    pub fn set_job(&mut self, job: WorkflowJob, rerunning: bool, cx: &mut Context<Self>) {
        let same = self.job.as_ref().is_some_and(|shown| shown.id == job.id);
        if !same {
            self.reset();
        }
        let windows = step_windows(&job.steps);
        let retimed = same && windows != self.windows;
        self.windows = windows;
        self.rerunning = rerunning;
        self.job = Some(job);
        if retimed && let Some((text, truncated)) = self.logs.text() {
            self.parse(text, truncated, cx);
        }
        self.sync_ticker(cx);
        cx.notify();
    }

    pub fn set_rerunning(&mut self, rerunning: bool, cx: &mut Context<Self>) {
        if self.rerunning != rerunning {
            self.rerunning = rerunning;
            cx.notify();
        }
    }

    pub fn set_logs(&mut self, logs: Load<JobLogResult>, cx: &mut Context<Self>) {
        match logs {
            Load::Idle => self.set_log_state(LogState::Idle),
            Load::Loading => {
                if self.logs.text().is_none() {
                    self.set_log_state(LogState::Loading);
                }
            }
            Load::Failed(error) => self.set_log_state(LogState::Failed(error)),
            Load::Ready(JobLogResult::UnavailableWhileRunning) => {
                self.set_log_state(LogState::Unavailable);
            }
            Load::Ready(JobLogResult::Expired) => self.set_log_state(LogState::Expired),
            Load::Ready(JobLogResult::Available { text, truncated }) => match &mut self.logs {
                LogState::Parsing {
                    text: shown,
                    truncated: was,
                }
                | LogState::Ready {
                    text: shown,
                    truncated: was,
                    ..
                } if *shown == text => {
                    // Even an unchanged refresh replaces the cache's allocation.
                    *shown = text;
                    *was = truncated;
                }
                _ => self.parse(text, truncated, cx),
            },
        }
        cx.notify();
    }

    /// The check run's annotations, shown worst first. Auto-collapses when
    /// there are no failure annotations unless the user manually toggled it.
    pub fn set_annotations(&mut self, mut annotations: Vec<JobAnnotation>, cx: &mut Context<Self>) {
        annotations.sort_by_key(Level::of);
        if !self.annotations_user_toggled {
            self.annotations_open = annotations.iter().any(|a| Level::of(a) == Level::Failure);
        }
        self.annotations = annotations;
        cx.notify();
    }

    pub fn job_id(&self) -> Option<u64> {
        self.job.as_ref().map(|job| job.id)
    }

    pub fn set_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) {
        if self.suspended == suspended {
            return;
        }
        self.suspended = suspended;
        if suspended {
            self.ticker = None;
            if let LogState::Ready { log, .. } = &self.logs {
                self.resume = Some(LogPosition {
                    top: self.top_line(),
                    matched_line: self.active_match.and_then(|i| self.matches.get(i).copied()),
                    selected_line: self.selected_line,
                    active_error: self.active_error,
                    folded: (0..log.log.groups.len())
                        .map(|id| self.collapsed.contains(&id))
                        .collect(),
                });
                self.collapsed = HashSet::new();
            }
            self.set_log_state(LogState::Idle);
            self.annotations = Vec::new();
            self.ink = None;
        } else {
            self.sync_ticker(cx);
            if self.ticker.is_some() {
                cx.notify();
            }
        }
    }

    fn reset(&mut self) {
        self.set_log_state(LogState::Idle);
        self.annotations.clear();
        self.annotations_open = false;
        self.annotations_user_toggled = false;
        self.collapsed = HashSet::new();
        self.groups_folded_once = false;
        self.resume = None;
        self.step_filter = None;
        self.problems_only = false;
        self.selected_line = None;
        self.active_error = None;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn set_log_state(&mut self, state: LogState) {
        self.parse_generation += 1;
        self._parse = None;
        self.cancel_search();
        self.cancel_wrap();
        self.pending_scroll = None;
        self.logs = state;
        self.scope = Arc::default();
        self.visible = Vec::new();
        self.widest_cells = 0;
        self.matcher = None;
        self.matches = Vec::new();
        self.active_match = None;
        self.active_error = None;
        self.selected_line = None;
        self.rows.clear();
        self.scrollbar_markers = Vec::new();
    }

    fn parse(&mut self, text: Arc<str>, truncated: bool, cx: &mut Context<Self>) {
        self.set_log_state(LogState::Parsing {
            text: text.clone(),
            truncated,
        });
        let generation = self.parse_generation;
        let windows = self.windows.clone();
        self._parse = Some(cx.spawn(async move |this, cx| {
            let log = cx
                .background_executor()
                .spawn(async move { Arc::new(ParsedLog::new(&text, &windows)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.parse_generation == generation {
                    this.show_parsed(log, cx);
                }
            });
        }));
    }

    fn show_parsed(&mut self, log: Arc<ParsedLog>, cx: &mut Context<Self>) {
        let Some((text, truncated)) = self.logs.text() else {
            return;
        };
        let first = !self.groups_folded_once;
        let resume = self.resume.take();
        if let Some(position) = &resume {
            self.collapsed = (0..log.log.groups.len())
                .filter(|&id| position.folded.get(id).copied().unwrap_or(true))
                .collect();
            self.selected_line = position
                .selected_line
                .filter(|&line| line < log.log.lines.len());
            self.active_error = position.active_error;
        } else if first {
            self.collapsed = log.log.groups.iter().map(|group| group.id).collect();
            self.groups_folded_once = true;
        } else {
            let groups = log.log.groups.len();
            self.collapsed.retain(|id| *id < groups);
        }
        self.logs = LogState::Ready {
            text,
            log,
            truncated,
        };
        self.rows.clear();
        self.rescope_lines();
        self.recompute_visible(cx);
        if let Some(position) = resume {
            self.scroll_to_logical_line(position.top, ScrollStrategy::Top);
            self.refresh_matches(
                position.matched_line.unwrap_or(position.top),
                Reveal::Nothing,
                cx,
            );
        } else {
            let reveal = if first {
                Reveal::MatchOrFailure
            } else {
                Reveal::Match
            };
            self.refresh_matches(0, reveal, cx);
        }
        cx.notify();
    }

    fn job_state(&self) -> Option<ActionState> {
        self.job
            .as_ref()
            .map(|job| ActionState::from_api(&job.status, job.conclusion.as_deref()))
    }

    fn sync_ticker(&mut self, cx: &mut Context<Self>) {
        if self.suspended || !self.job_state().is_some_and(ActionState::is_active) {
            self.ticker = None;
            return;
        }
        if self.ticker.is_none() {
            self.ticker = Some(cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(1)).await;
                    if this.update(cx, |_, cx| cx.notify()).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn cancel_wrap(&mut self) {
        self.wrap_generation += 1;
        self._wrap = None;
        self.wrapped = None;
        self.pending_scroll = None;
    }

    fn rebuild_scrollbar_markers(&mut self) {
        let LogState::Ready { log, .. } = &self.logs else {
            self.scrollbar_markers.clear();
            return;
        };
        let row_count = self.visual_row_count();
        let wrapped = self.active_wrapped_rows();
        self.scrollbar_markers = build_scrollbar_markers(
            row_count,
            &self.visible,
            wrapped,
            &log.log.error_lines,
            &log.log.warning_lines,
            &self.matches,
        );
    }

    fn recompute_visible(&mut self, cx: &mut Context<Self>) {
        let LogState::Ready { log, .. } = &self.logs else {
            self.visible.clear();
            self.widest_cells = 0;
            self.cancel_wrap();
            self.scrollbar_markers.clear();
            return;
        };
        self.visible = log
            .log
            .visible_lines(&self.collapsed, self.step_filter, self.problems_only);
        self.widest_cells = widest_cells(&self.visible, &log.widths);
        if self.wrap {
            // Drop stale wrapped rows immediately so old visible sets are never
            // painted or searched while the background rebuild is in flight.
            self.wrapped = None;
            self.schedule_wrap_rebuild(self.wrap_cols, cx);
        } else {
            self.cancel_wrap();
        }
        self.rebuild_scrollbar_markers();
    }

    fn schedule_wrap_rebuild(&mut self, cols: u16, cx: &mut Context<Self>) {
        self.wrap_cols = cols;
        self.wrap_generation += 1;
        self._wrap = None;
        let LogState::Ready { log, .. } = &self.logs else {
            self.wrapped = None;
            return;
        };
        let generation = self.wrap_generation;
        let log = log.clone();
        let visible = self.visible.clone();
        self._wrap = Some(cx.spawn(async move |this, cx| {
            let built = cx
                .background_executor()
                .spawn(async move { Arc::new(build_wrap_rows(&log.log, &visible, cols)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.wrap_generation == generation && this.wrap {
                    this.wrapped = Some(built);
                    this._wrap = None;
                    this.rebuild_scrollbar_markers();
                    if let Some((line, strategy)) = this.pending_scroll.take() {
                        this.scroll_to_logical_line(line, strategy);
                    }
                    cx.notify();
                }
            });
        }));
    }

    fn toggle_wrap(&mut self, cx: &mut Context<Self>) {
        let anchor = self.top_line();
        self.wrap = !self.wrap;
        if self.wrap {
            let cols = self.measured_wrap_cols(UiScale::current(cx));
            self.schedule_wrap_rebuild(cols, cx);
        } else {
            self.cancel_wrap();
            self.rebuild_scrollbar_markers();
        }
        self.scroll_to_logical_line(anchor, ScrollStrategy::Top);
        cx.notify();
    }

    fn measured_wrap_cols(&self, scale: UiScale) -> u16 {
        let lines_len = match &self.logs {
            LogState::Ready { log, .. } => log.log.lines.len(),
            _ => 0,
        };
        let metrics = RowMetrics::new(scale, lines_len, self.timestamps);
        let viewport_w = {
            let state = self.scroll.0.borrow();
            let bounds_w = f32::from(state.base_handle.bounds().size.width);
            if bounds_w > 0.0 {
                bounds_w
            } else {
                state
                    .last_item_size
                    .map(|s| f32::from(s.item.width))
                    .unwrap_or(0.0)
            }
        };
        if viewport_w <= 0.0 {
            return self.wrap_cols;
        }
        let avail = (viewport_w - metrics.fixed_gutter_px()).max(metrics.cell * 24.0);
        wrap_bucket_cols(avail, metrics.cell)
    }

    fn active_wrapped_rows(&self) -> Option<&[VisualRow]> {
        self.wrap
            .then(|| self.wrapped.as_deref().map(|w| w.rows.as_slice()))
            .flatten()
    }

    fn visual_row_count(&self) -> usize {
        self.active_wrapped_rows()
            .map_or(self.visible.len(), |rows| rows.len())
    }

    fn rescope_lines(&mut self) {
        self.scope = Arc::new(match &self.logs {
            LogState::Ready { log, .. } => {
                log.log
                    .visible_lines(&HashSet::new(), self.step_filter, self.problems_only)
            }
            _ => Vec::new(),
        });
    }

    fn cancel_search(&mut self) {
        self.search_generation += 1;
        self._search = None;
    }

    fn refresh_matches(&mut self, from: usize, reveal: Reveal, cx: &mut Context<Self>) {
        self.cancel_search();
        let (LogState::Ready { log, .. }, Some(matcher)) = (&self.logs, Matcher::new(&self.query))
        else {
            self.show_matches(None, Vec::new(), from, reveal, cx);
            return;
        };
        let generation = self.search_generation;
        let (log, scope, matcher) = (log.clone(), self.scope.clone(), Arc::new(matcher));
        self._search = Some(cx.spawn(async move |this, cx| {
            let found = cx
                .background_executor()
                .spawn({
                    let matcher = matcher.clone();
                    async move { matcher.find(&log.log, &scope) }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.search_generation == generation {
                    this.show_matches(Some(matcher), found, from, reveal, cx);
                    cx.notify();
                }
            });
        }));
    }

    fn show_matches(
        &mut self,
        matcher: Option<Arc<Matcher>>,
        matches: Vec<usize>,
        from: usize,
        reveal: Reveal,
        cx: &mut Context<Self>,
    ) {
        self.matcher = matcher;
        self.matches = matches;
        self.active_match = first_match_from(&self.matches, from);
        self.rows.clear();
        self.rebuild_scrollbar_markers();
        match reveal {
            Reveal::Nothing => {}
            Reveal::MatchOrFailure if self.active_match.is_none() => {
                self.jump_to_failure(false, cx);
            }
            Reveal::Match | Reveal::MatchOrFailure => self.reveal_active_match(cx),
        }
    }

    fn reveal_active_match(&mut self, cx: &mut Context<Self>) {
        let Some(line) = self
            .active_match
            .and_then(|index| self.matches.get(index).copied())
        else {
            return;
        };
        self.reveal(line, ScrollStrategy::Center, cx);
    }

    fn scroll_to_logical_line(&mut self, line: usize, strategy: ScrollStrategy) {
        if self.wrap && self._wrap.is_some() {
            self.pending_scroll = Some((line, strategy));
            return;
        }
        self.pending_scroll = None;
        if let Some(row_idx) = visual_row_for_line(line, &self.visible, self.active_wrapped_rows())
        {
            match strategy {
                ScrollStrategy::Nearest => self.scroll.scroll_to_item(row_idx, strategy),
                _ => self.scroll.scroll_to_item_strict(row_idx, strategy),
            }
        }
    }

    fn reveal(&mut self, line: usize, strategy: ScrollStrategy, cx: &mut Context<Self>) {
        let unfolded = match &self.logs {
            LogState::Ready { log, .. } => reveal_line(&mut self.collapsed, &log.log, line),
            _ => false,
        };
        if unfolded {
            self.recompute_visible(cx);
        }
        self.scroll_to_logical_line(line, strategy);
    }

    /// Logical line at the top of the view.
    fn top_line(&self) -> usize {
        let count = self.visual_row_count();
        let state = self.scroll.0.borrow();
        let position = match (&state.deferred_scroll_to_item, state.last_item_size) {
            (Some(deferred), _) => deferred.item_index,
            (None, Some(size)) if count > 0 && size.contents.height > px(0.0) => {
                let row = size.contents.height / count as f32;
                (-state.base_handle.offset().y / row).floor().max(0.0) as usize
            }
            _ => 0,
        };
        if let Some(wrapped) = self.active_wrapped_rows() {
            wrapped
                .get(position)
                .or(wrapped.last())
                .map(|r| r.line)
                .unwrap_or(0)
        } else {
            self.visible
                .get(position)
                .or(self.visible.last())
                .copied()
                .unwrap_or(0)
        }
    }

    /// Zero-allocation check for whether any error or warning exists in scope.
    fn has_navigable_problem_lines(&self) -> bool {
        let LogState::Ready { log, .. } = &self.logs else {
            return false;
        };
        let in_scope = |line: &usize| self.scope.binary_search(line).is_ok();
        log.log.error_lines.iter().any(in_scope) || log.log.warning_lines.iter().any(in_scope)
    }

    /// Problem lines navigable via Prev/Next Error (errors in current scope,
    /// falling back to warnings in current scope when no errors exist).
    fn navigable_problem_lines(&self) -> Vec<usize> {
        let LogState::Ready { log, .. } = &self.logs else {
            return Vec::new();
        };
        let in_scope = |line: usize| self.scope.binary_search(&line).is_ok();
        let errors: Vec<usize> = log
            .log
            .error_lines
            .iter()
            .copied()
            .filter(|&line| in_scope(line))
            .collect();
        if !errors.is_empty() {
            return errors;
        }
        log.log
            .warning_lines
            .iter()
            .copied()
            .filter(|&line| in_scope(line))
            .collect()
    }

    fn go_to_error(&mut self, forward: bool, cx: &mut Context<Self>) {
        let problems = self.navigable_problem_lines();
        if problems.is_empty() {
            self.active_error = None;
            return;
        }
        let next = step_match(self.active_error, problems.len(), forward);
        self.active_error = next;
        if let Some(line) = next.and_then(|idx| problems.get(idx).copied()) {
            self.selected_line = Some(line);
            self.reveal(line, ScrollStrategy::Center, cx);
        }
        cx.notify();
    }

    /// Step active at the top of the viewport (or the filtered step).
    fn active_step(&self) -> Option<&WorkflowStep> {
        let job = self.job.as_ref()?;
        if job.steps.is_empty() {
            return None;
        }
        if let Some(number) = self.step_filter {
            return job.steps.iter().find(|step| step.number == number);
        }
        if let LogState::Ready { log, .. } = &self.logs {
            let top = self.top_line();
            if let Some(range) = log
                .log
                .step_ranges
                .iter()
                .find(|r| r.line_range.contains(&top))
                && let Some(step) = job.steps.iter().find(|s| s.number == range.step_number)
            {
                return Some(step);
            }
        }
        job.steps.first()
    }

    /// Moves to the previous or next workflow step from the sticky breadcrumb bar.
    fn step_breadcrumb_navigate(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(job) = self.job.as_ref() else {
            return;
        };
        if job.steps.is_empty() {
            return;
        }
        let current_num = self.active_step().map(|s| s.number);
        let current_idx = current_num
            .and_then(|num| job.steps.iter().position(|s| s.number == num))
            .unwrap_or(0);
        let len = job.steps.len() as isize;
        if self.step_filter.is_some() {
            let next_idx = ((current_idx as isize + delta).rem_euclid(len)) as usize;
            let target_step = job.steps[next_idx].number;
            self.step_filter = Some(target_step);
            self.rescope(cx);
            return;
        }
        let LogState::Ready { log, .. } = &self.logs else {
            return;
        };
        let target_line = (1..job.steps.len()).find_map(|offset| {
            let idx = ((current_idx as isize + delta * offset as isize).rem_euclid(len)) as usize;
            let range = log.log.line_range_for_step(job.steps[idx].number)?;
            if range.is_empty() {
                return None;
            }
            let pos = self.scope.partition_point(|&line| line < range.start);
            self.scope
                .get(pos)
                .copied()
                .filter(|&line| line < range.end)
        });
        if let Some(line) = target_line {
            self.reveal(line, ScrollStrategy::Top, cx);
            cx.notify();
        }
    }

    fn search_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (enter, escape) = self.search.update(cx, |input, _| {
            let keys = (input.take_enter_pressed(), input.take_escape_pressed());
            input.clear_transient_key_presses();
            keys
        });
        let text = self.search.read(cx).text();
        if text != self.query {
            self.query = text.to_string();
            let from = self.top_line();
            self.refresh_matches(from, Reveal::Match, cx);
            cx.notify();
        }
        if escape {
            if self.query.is_empty() {
                window.focus(&self.focus, cx);
            } else {
                self.clear_search(cx);
            }
        }
        if enter {
            self.go_to_match(true, cx);
        }
    }

    fn clear_search(&mut self, cx: &mut Context<Self>) {
        ui::set_input(&self.search, "", cx);
        self.query.clear();
        self.cancel_search();
        self.show_matches(None, Vec::new(), 0, Reveal::Nothing, cx);
        cx.notify();
    }

    fn go_to_match(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.active_match = step_match(self.active_match, self.matches.len(), forward);
        self.reveal_active_match(cx);
        cx.notify();
    }

    fn select_step(&mut self, number: u64, cx: &mut Context<Self>) {
        self.step_filter = (self.step_filter != Some(number)).then_some(number);
        self.rescope(cx);
    }

    fn toggle_problems(&mut self, cx: &mut Context<Self>) {
        self.problems_only = !self.problems_only;
        self.rescope(cx);
    }

    fn rescope(&mut self, cx: &mut Context<Self>) {
        self.active_error = None;
        self.pending_scroll = None;
        self.rescope_lines();
        self.recompute_visible(cx);
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        let from = self.visible.first().copied().unwrap_or(0);
        self.refresh_matches(from, Reveal::Match, cx);
        cx.notify();
    }

    pub(super) fn toggle_group(&mut self, id: usize, cx: &mut Context<Self>) {
        self.pending_scroll = None;
        toggle_group(&mut self.collapsed, id);
        self.recompute_visible(cx);
        cx.notify();
    }

    fn toggle_all_groups(&mut self, cx: &mut Context<Self>) {
        let LogState::Ready { log, .. } = &self.logs else {
            return;
        };
        let anchor = self.top_line();
        if self.collapsed.is_empty() {
            self.collapsed = log.log.groups.iter().map(|group| group.id).collect();
        } else {
            self.collapsed.clear();
        }
        self.recompute_visible(cx);
        let position = self.visible.partition_point(|&line| line <= anchor);
        if let Some(&line) = self.visible.get(position.saturating_sub(1)) {
            self.scroll_to_logical_line(line, ScrollStrategy::Top);
        }
        cx.notify();
    }

    fn jump_to_failure(&mut self, filter: bool, cx: &mut Context<Self>) {
        let (Some(job), LogState::Ready { log, .. }) = (&self.job, &self.logs) else {
            return;
        };
        let failed = ActionState::from_api(&job.status, job.conclusion.as_deref()).is_failure();
        let step = failed_step(&job.steps).filter(|step| {
            log.log
                .line_range_for_step(step.number)
                .is_some_and(|range| !range.is_empty())
        });
        let target = failure_line(&log.log, &job.steps, failed);
        if filter {
            self.step_filter = step.map(|step| step.number);
            self.rescope_lines();
            self.recompute_visible(cx);
            self.refresh_matches(target.unwrap_or(0), Reveal::Nothing, cx);
        }
        if let Some(line) = target {
            self.reveal(line, ScrollStrategy::Center, cx);
        }
    }

    pub(super) fn select_line(
        &mut self,
        line_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        if self.selected_line != Some(line_index) {
            self.selected_line = Some(line_index);
            cx.notify();
        }
    }

    pub(super) fn copy_single_line(&mut self, line_index: usize, cx: &mut Context<Self>) {
        let LogState::Ready { log, .. } = &self.logs else {
            return;
        };
        let text = lines_text(&log.log, &[line_index], self.timestamps);
        clipboard::write_text(cx, text, CopySource::Extension);
        cx.emit(JobLogEvent::CopyNotice(
            format!("Copied line {}", line_index + 1).into(),
        ));
    }

    /// Materializes a range of logical lines lazily (for example when `"Copy step log"`
    /// is activated from a line context menu).
    pub fn line_range_text(&self, range: Range<usize>) -> Option<String> {
        let LogState::Ready { log, .. } = &self.logs else {
            return None;
        };
        let end = range.end.min(log.log.lines.len());
        if range.start >= end {
            return None;
        }
        let indices: Vec<usize> = (range.start..end).collect();
        Some(lines_text(&log.log, &indices, self.timestamps))
    }

    pub(super) fn open_line_context_menu(
        &mut self,
        line_index: usize,
        anchor: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_line(line_index, window, cx);
        let LogState::Ready { log, .. } = &self.logs else {
            return;
        };
        let line_text = lines_text(&log.log, &[line_index], self.timestamps);
        let job_name = self
            .job
            .as_ref()
            .map(|j| j.name.clone())
            .unwrap_or_else(|| "Job".into());
        let (step_name, step_range) = log
            .log
            .step_ranges
            .iter()
            .find(|r| r.line_range.contains(&line_index))
            .map(|r| {
                let name = self
                    .job
                    .as_ref()
                    .and_then(|job| job.steps.iter().find(|s| s.number == r.step_number))
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| format!("Step #{}", r.step_number));
                (Some(name), Some(r.line_range.clone()))
            })
            .unwrap_or((None, None));
        cx.emit(JobLogEvent::LineContextMenu {
            anchor,
            job_name,
            line_number: line_index + 1,
            line_text,
            step_name,
            step_range,
        });
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus.is_focused(window) || !matches!(self.logs, LogState::Ready { .. }) {
            return;
        }
        match log_key(&event.keystroke) {
            Some(LogKey::Search) => {
                let field = self.search.read(cx).focus_handle();
                window.defer(cx, move |window, cx| window.focus(&field, cx));
            }
            Some(LogKey::PrevError) => {
                self.go_to_error(false, cx);
            }
            Some(LogKey::NextError) => {
                self.go_to_error(true, cx);
            }
            Some(LogKey::Scroll(step)) if self.visual_row_count() > 0 => {
                self.pending_scroll = None;
                let row = RowMetrics::new(UiScale::current(cx), 0, false).height;
                self.scroll_log(step, row);
                cx.notify();
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn scroll_log(&self, step: Step, row: Pixels) {
        let count = self.visual_row_count();
        let last = count.saturating_sub(1);
        let rows = match step {
            Step::First => return self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top),
            Step::Last => {
                return self
                    .scroll
                    .scroll_to_item_strict(last, ScrollStrategy::Bottom);
            }
            Step::By(rows) => rows,
            Step::Page(pages) => {
                let viewport = self.viewport_height();
                pages * page_rows(viewport, row)
            }
        };
        let state = self.scroll.0.borrow();
        let max = row * count as f32 - self.viewport_height();
        let offset = state.base_handle.offset();
        let y = scrolled(offset.y, row * rows as f32, max);
        state.base_handle.set_offset(point(offset.x, y));
    }

    fn viewport_height(&self) -> Pixels {
        self.scroll
            .0
            .borrow()
            .last_item_size
            .map_or(px(0.0), |size| size.item.height)
    }

    fn copy_log(&mut self, cx: &mut Context<Self>) {
        let LogState::Ready { log, .. } = &self.logs else {
            return;
        };
        let lines = self.scope.clone();
        let text = lines_text(&log.log, &lines, self.timestamps);
        let step = self.step_filter.and_then(|number| {
            self.job
                .as_ref()?
                .steps
                .iter()
                .find(|step| step.number == number)
        });
        let count = lines.len();
        let noun = if count == 1 { "line" } else { "lines" };
        let notice = match step {
            Some(step) => format!("Copied {count} {noun} of “{}”", step.name),
            None => format!("Copied {count} {noun}"),
        };
        clipboard::write_text(cx, text, CopySource::Extension);
        cx.emit(JobLogEvent::CopyNotice(notice.into()));
    }

    fn rerun(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.job_id().filter(|_| !self.rerunning) {
            cx.emit(JobLogEvent::RerunJob(id));
        }
    }

    fn open_on_github(&mut self, cx: &mut Context<Self>) {
        if let Some(url) = self
            .job
            .as_ref()
            .map(|job| job.html_url.clone())
            .filter(|url| url.starts_with("https://"))
        {
            cx.emit(JobLogEvent::OpenUrl(url));
        }
    }
}

impl Render for JobLogView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = window_theme(window, cx);
        let scale = UiScale::current(cx);
        if self.ink.as_ref().is_none_or(|ink| ink.theme != theme) {
            self.ink = Some(LogInk::new(theme));
            self.rows.clear();
        }
        if self.wrap {
            let cols = self.measured_wrap_cols(scale);
            let stale = self.wrapped.as_ref().is_some_and(|w| w.cols != cols);
            if cols != self.wrap_cols || (stale && self._wrap.is_none()) {
                self.schedule_wrap_rebuild(cols, cx);
            }
        }
        let root = div()
            .id("gh-job-log")
            .track_focus(&self.focus)
            .key_context("GitHubJobLog")
            .on_key_down(cx.listener(Self::key_down))
            .size_full()
            .min_h(px(0.0))
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(theme.colors.surface.canvas)
            .text_color(theme.colors.foreground.primary)
            .text_size(theme.ui_text(TypeScale::BODY_SM));
        let Some(job) = self.job.as_ref() else {
            return root
                .child(ui::empty(theme, "Select a job to see its steps and log."))
                .into_any_element();
        };
        let state = ActionState::from_api(&job.status, job.conclusion.as_deref());
        let has_log = match self.logs {
            LogState::Parsing { .. } | LogState::Ready { .. } => true,
            LogState::Loading => !state.is_active(),
            _ => false,
        };
        let header = self.header(theme, scale, cx);
        let annotations = self.annotations_strip(theme, scale, cx);
        let notice = self.log_notice(state, theme, scale, cx);
        // When the steps drawer is collapsed and a log is ready, the sticky
        // breadcrumb bar anchored inside `log_pane` takes over step controls
        // to reclaim vertical viewport height.
        let show_sticky_breadcrumb = !self.steps_open
            && matches!(self.logs, LogState::Ready { .. })
            && !job.steps.is_empty();
        let steps = (!show_sticky_breadcrumb)
            .then(|| self.steps_panel(!has_log, theme, scale, cx))
            .flatten();
        let toolbar = self.toolbar(theme, scale, cx);
        let pane = has_log.then(|| self.log_pane(show_sticky_breadcrumb, theme, scale, cx));
        root.child(header)
            .children(annotations)
            .children(notice)
            .children(steps)
            .children(toolbar)
            .children(pane)
            .into_any_element()
    }
}

impl JobLogView {
    fn header(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> Div {
        let Some(job) = self.job.as_ref() else {
            return div();
        };
        let state = ActionState::from_api(&job.status, job.conclusion.as_deref());
        let quiet = theme.colors.foreground.secondary;
        let duration = span_secs(
            job.started_at.as_deref(),
            job.completed_at.as_deref(),
            state.is_active(),
            now_secs(),
        )
        .map(style::format_duration_secs);
        let title = div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(state.indicator("gh-job-state", theme, scale.scale_f32(16.0)))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_size(theme.ui_text(TypeScale::BODY))
                    .child(job.name.clone()),
            )
            .child(state.badge(theme, scale))
            .children(duration.map(|duration| {
                ui::pill(theme, scale, duration, quiet)
                    .font_family(UI_MONOSPACE_FONT_FAMILY)
                    .font_features(tabular_numerals_features(false))
            }));
        let runner = job.runner_name.as_ref().filter(|name| !name.is_empty());
        let meta = (runner.is_some() || !job.labels.is_empty()).then(|| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .min_w_0()
                .children(runner.map(|name| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .mr_1()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(quiet)
                        .child(ui::icon(ICON_RUNNER, quiet, scale.scale_f32(12.0)))
                        .child(name.clone())
                }))
                .children(job.labels.iter().map(|label| chip(theme, label.clone())))
        });
        let can_rerun = !state.is_active() && !self.rerunning;
        let rerun = if self.rerunning {
            Button::new("gh-job-rerun", "Re-running…")
                .busy(true)
                .start_slot(ButtonSlot::spinner(
                    "gh-job-rerun-spinner",
                    quiet,
                    scale.px(12.0),
                ))
        } else {
            Button::new("gh-job-rerun", "Re-run job").start_slot(ui::icon(
                ICON_RERUN,
                quiet,
                scale.scale_f32(13.0),
            ))
        };
        let rerun_tip = if state.is_active() {
            "A job can be re-run once it finishes"
        } else {
            "Run this job again on GitHub"
        };
        let open = Button::new("gh-job-open", "Open on GitHub")
            .start_slot(ui::icon(ICON_EXTERNAL, quiet, scale.scale_f32(13.0)))
            .disabled(!job.html_url.starts_with("https://"))
            .on_click(theme, cx, |this, _, _, cx| this.open_on_github(cx));
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .flex_1()
                    .min_w_0()
                    .child(title)
                    .children(meta),
            )
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1p5()
                    .child(
                        rerun
                            .disabled(!can_rerun)
                            .on_click(theme, cx, |this, _, _, cx| this.rerun(cx))
                            .gitcomet_tooltip(theme, rerun_tip.into()),
                    )
                    .child(open),
            )
    }

    fn annotations_strip(
        &self,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if self.annotations.is_empty() {
            return None;
        }
        let palette = self.ink.as_ref()?.palette;
        let mut counts = [0usize; 3];
        for annotation in &self.annotations {
            counts[Level::of(annotation) as usize] += 1;
        }
        let pills = [Level::Failure, Level::Warning, Level::Notice]
            .into_iter()
            .zip(counts)
            .filter(|(_, count)| *count > 0)
            .map(|(level, count)| {
                let (_, color, label) = level.look(theme, &palette);
                let noun = if count == 1 {
                    label.to_lowercase()
                } else {
                    format!("{}s", label.to_lowercase())
                };
                ui::pill(theme, scale, format!("{count} {noun}"), color)
            });
        let open = self.annotations_open;
        let header = panel_header(
            "gh-job-annotations-toggle",
            theme,
            scale,
            open,
            "Annotations",
        )
        .on_click(cx.listener(|this, _, _, cx| {
            this.annotations_open = !this.annotations_open;
            this.annotations_user_toggled = true;
            cx.notify();
        }))
        .children(pills);
        let body = open.then(|| {
            let count = self.annotations.len();
            let list = uniform_list(
                "gh-job-annotations-list",
                count,
                cx.processor(Self::render_annotations),
            )
            .size_full()
            .track_scroll(&self.annotations_scroll);
            let list = SmoothScrollElement::wrap_uniform_list(
                "gh-job-annotations-smooth",
                SmoothScrollAxis::Vertical,
                &self.annotations_scroll,
                list,
            );
            div()
                .relative()
                .flex_shrink_1()
                .min_h(px(0.0))
                .h(scale.px((count as f32).min(ANNOTATIONS_MAX_ROWS) * ANNOTATION_ROW_HEIGHT))
                .child(
                    div()
                        .size_full()
                        .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                        .child(list),
                )
                .child(
                    Scrollbar::new(
                        "gh-job-annotations-scrollbar",
                        self.annotations_scroll.clone(),
                    )
                    .render(theme),
                )
        });
        Some(
            panel(scale)
                .border_b_1()
                .border_color(theme.colors.stroke.subtle)
                .child(header)
                .children(body),
        )
    }

    fn render_annotations(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = window_theme(window, cx);
        let scale = UiScale::current(cx);
        let Some(palette) = self.ink.as_ref().map(|ink| ink.palette) else {
            return Vec::new();
        };
        range
            .filter_map(|index| {
                let annotation = self.annotations.get(index)?;
                Some(annotation_row(index, annotation, theme, scale, &palette))
            })
            .collect()
    }

    fn steps_panel(
        &self,
        fill: bool,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let job = self.job.as_ref()?;
        if job.steps.is_empty() {
            return None;
        }
        let LogInk { palette, .. } = self.ink.as_ref()?;
        let palette = *palette;
        let ready = matches!(self.logs, LogState::Ready { .. });
        let live = ActionState::from_api(&job.status, job.conclusion.as_deref()).is_active();
        let now = now_secs();
        let done = job
            .steps
            .iter()
            .filter(|step| {
                !ActionState::from_api(&step.status, step.conclusion.as_deref()).is_active()
            })
            .count();
        let open = self.steps_open;
        let failed = failed_step(&job.steps).is_some();
        let quiet = theme.colors.foreground.secondary;
        let header = panel_header("gh-job-steps-toggle", theme, scale, open, "Steps")
            .on_click(cx.listener(|this, _, _, cx| {
                this.steps_open = !this.steps_open;
                cx.notify();
            }))
            .child(
                div()
                    .font_features(tabular_numerals_features(false))
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .text_color(quiet)
                    .child(format!("{done} of {} done", job.steps.len())),
            )
            .child(div().flex_1())
            .children(self.step_filter.map(|_| {
                Button::new("gh-job-steps-all", "Show all steps").on_click(
                    theme,
                    cx,
                    |this, _, _, cx| {
                        this.step_filter = None;
                        this.rescope(cx);
                    },
                )
            }))
            .children((failed && ready).then(|| {
                Button::new("gh-job-steps-failure", "Jump to failure")
                    .start_slot(ui::icon(
                        ICON_ERROR,
                        palette.log_error_border,
                        scale.scale_f32(13.0),
                    ))
                    .on_click(theme, cx, |this, _, _, cx| {
                        this.jump_to_failure(true, cx);
                        cx.notify();
                    })
            }));
        let body = open.then(|| {
            let rows = job
                .steps
                .iter()
                .enumerate()
                .map(|(index, step)| self.step_row(index, step, ready, live, now, theme, scale, cx))
                .collect();
            if fill {
                let list = ui::scrollable("gh-job-steps-list", &self.steps_scroll, theme, {
                    div().flex().flex_col().children(rows)
                });
                div().flex_1().min_h(px(0.0)).child(list)
            } else {
                let shown = (job.steps.len() as f32).min(STEPS_MAX_ROWS);
                capped_list(
                    "gh-job-steps-list",
                    &self.steps_scroll,
                    theme,
                    scale.px(shown * STEP_ROW_HEIGHT),
                    rows,
                )
            }
        });
        let panel_div = if fill && open {
            div().flex().flex_col().flex_1().min_h(px(0.0))
        } else {
            panel(scale)
        };
        Some(
            panel_div
                .border_b_1()
                .border_color(theme.colors.stroke.subtle)
                .child(header)
                .children(body),
        )
    }

    /// Compact sticky breadcrumb bar anchored at the top of `log_pane` when
    /// the steps drawer is collapsed.
    fn sticky_step_breadcrumb(
        &self,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Option<gitcomet_ui_kit::gpui::Stateful<Div>> {
        let job = self.job.as_ref()?;
        let step = self.active_step()?;
        let state = ActionState::from_api(&step.status, step.conclusion.as_deref());
        let live = ActionState::from_api(&job.status, job.conclusion.as_deref()).is_active();
        let duration = span_secs(
            step.started_at.as_deref(),
            step.completed_at.as_deref(),
            live && state == ActionState::InProgress,
            now_secs(),
        )
        .map(style::format_duration_secs);
        let quiet = theme.colors.foreground.secondary;
        let icon_size = scale.scale_f32(12.0);
        let multi = job.steps.len() > 1;
        Some(
            div()
                .id("gh-job-step-breadcrumb")
                .debug_selector(|| "gh-job-step-breadcrumb".into())
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .px_2()
                .py_1()
                .bg(theme.colors.surface.panel)
                .border_b_1()
                .border_color(theme.colors.stroke.hairline)
                .child(
                    div()
                        .id("gh-job-step-breadcrumb-toggle")
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.steps_open = true;
                            cx.notify();
                        }))
                        .gitcomet_tooltip(theme, "Expand steps list".into())
                        .child(ui::icon(ICON_CHEVRON_RIGHT, quiet, icon_size))
                        .child(
                            div()
                                .flex_none()
                                .font_family(UI_MONOSPACE_FONT_FAMILY)
                                .font_features(tabular_numerals_features(false))
                                .text_size(theme.ui_text(TypeScale::CAPTION))
                                .text_color(quiet)
                                .child(format!("#{}", step.number)),
                        )
                        .child(state.indicator(
                            "gh-job-breadcrumb-state",
                            theme,
                            scale.scale_f32(13.0),
                        ))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::MEDIUM)
                                .text_size(theme.ui_text(TypeScale::CAPTION))
                                .text_color(theme.colors.foreground.primary)
                                .child(step.name.clone()),
                        )
                        .child(
                            div()
                                .flex_none()
                                .text_size(theme.ui_text(TypeScale::CAPTION))
                                .text_color(quiet)
                                .child(format!("· {}", state.label())),
                        )
                        .children(duration.map(|d| {
                            div()
                                .flex_none()
                                .font_family(UI_MONOSPACE_FONT_FAMILY)
                                .font_features(tabular_numerals_features(false))
                                .text_size(theme.ui_text(TypeScale::CAPTION))
                                .text_color(quiet)
                                .child(format!("· {d}"))
                        })),
                )
                .children(self.step_filter.map(|_| {
                    Button::new("gh-job-breadcrumb-all", "All steps")
                        .style(ButtonStyle::Subtle)
                        .on_click(theme, cx, |this, _, _, cx| {
                            this.step_filter = None;
                            this.rescope(cx);
                        })
                }))
                .child(
                    Button::new("gh-job-breadcrumb-prev", "")
                        .style(ButtonStyle::Subtle)
                        .disabled(!multi)
                        .start_slot(ui::icon(ICON_PREV, quiet, icon_size))
                        .on_click(theme, cx, |this, _, _, cx| {
                            this.step_breadcrumb_navigate(-1, cx);
                        })
                        .gitcomet_tooltip(theme, "Previous step".into()),
                )
                .child(
                    Button::new("gh-job-breadcrumb-next", "")
                        .style(ButtonStyle::Subtle)
                        .disabled(!multi)
                        .start_slot(ui::icon(ICON_NEXT, quiet, icon_size))
                        .on_click(theme, cx, |this, _, _, cx| {
                            this.step_breadcrumb_navigate(1, cx);
                        })
                        .gitcomet_tooltip(theme, "Next step".into()),
                ),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn step_row(
        &self,
        index: usize,
        step: &WorkflowStep,
        ready: bool,
        live: bool,
        now: i64,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = ActionState::from_api(&step.status, step.conclusion.as_deref());
        let failed = state.is_failure();
        let selected = self.step_filter == Some(step.number);
        let quiet = theme.colors.foreground.secondary;
        let danger = theme.colors.status.danger.foreground;
        let style = InteractiveRowStyle::new(theme, theme.colors.surface.canvas)
            .flat()
            .tinted(failed.then(|| with_alpha(danger, if theme.is_dark { 0.1 } else { 0.07 })));
        let style = if ready { style } else { style.without_hover() };
        let row_state = InteractiveRowState::default().selected(
            selected,
            style.selection_fill(theme.colors.interaction.selected_background),
        );
        let duration = span_secs(
            step.started_at.as_deref(),
            step.completed_at.as_deref(),
            live && state == ActionState::InProgress,
            now,
        )
        .map(style::format_duration_secs);
        let number = step.number;
        let tip = if !ready {
            None
        } else if selected {
            Some("Show every step")
        } else {
            Some("Show only this step's log")
        };
        div()
            .id(("gh-job-step", index))
            .relative()
            .h(scale.px(STEP_ROW_HEIGHT))
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_3()
            .interactive_row(style, row_state)
            .when(selected, |row| {
                row.child(crate::search_list::selection_bar(theme, scale))
            })
            .when(ready, |row| {
                row.cursor_pointer()
                    .tab_index(0)
                    .on_click(cx.listener(move |this, _, _, cx| this.select_step(number, cx)))
            })
            .when_some(tip, |row, tip| row.gitcomet_tooltip(theme, tip.into()))
            .child(
                div()
                    .w(scale.px(26.0))
                    .flex_none()
                    .font_family(UI_MONOSPACE_FONT_FAMILY)
                    .font_features(tabular_numerals_features(false))
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .text_color(quiet)
                    .child(format!("#{number}")),
            )
            .child(state.indicator(("gh-job-step-state", index), theme, scale.scale_f32(14.0)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .when(failed || selected, |name| {
                        name.font_weight(FontWeight::SEMIBOLD)
                    })
                    .when(state == ActionState::Skipped, |name| name.text_color(quiet))
                    .child(step.name.clone()),
            )
            .children(duration.map(|duration| {
                div()
                    .flex_none()
                    .font_family(UI_MONOSPACE_FONT_FAMILY)
                    .font_features(tabular_numerals_features(false))
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .text_color(quiet)
                    .child(duration)
            }))
            .into_any_element()
    }

    fn log_notice(
        &self,
        state: ActionState,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let status = theme.colors.status;
        let size = scale.scale_f32(14.0);
        let open = |label: &'static str, id: &'static str, cx: &mut Context<Self>| {
            Button::new(id, label)
                .start_slot(ui::icon(
                    ICON_EXTERNAL,
                    theme.colors.foreground.secondary,
                    scale.scale_f32(13.0),
                ))
                .on_click(theme, cx, |this, _, _, cx| this.open_on_github(cx))
        };
        let (tone, glyph, text, action) = match &self.logs {
            LogState::Ready {
                truncated: true, ..
            }
            | LogState::Parsing {
                truncated: true, ..
            } => (
                status.warning.foreground,
                ui::icon(ICON_WARNING, status.warning.foreground, size).into_any_element(),
                "This log is over GitHub's 20 MiB download cap, so only its first 20 MiB is shown."
                    .into(),
                Some(open("Open full log on GitHub", "gh-job-log-full", cx)),
            ),
            LogState::Unavailable | LogState::Idle | LogState::Loading if state.is_active() => {
                let text: SharedString = if state == ActionState::InProgress {
                    "This job is running. Step progress updates live here, and the full log \
                     loads as soon as the job finishes."
                        .into()
                } else {
                    "This job hasn't started yet. Its steps appear here once a runner picks \
                     it up."
                        .into()
                };
                (
                    status.info.foreground,
                    div()
                        .flex_none()
                        .child(gitcomet_ui_kit::icons::svg_spinner(
                            "gh-job-live-spinner",
                            status.info.foreground,
                            px(size),
                        ))
                        .into_any_element(),
                    text,
                    Some(open("Open live logs on GitHub", "gh-job-log-live", cx)),
                )
            }
            LogState::Unavailable => (
                theme.colors.foreground.secondary,
                ui::icon(ICON_RUNNER, theme.colors.foreground.secondary, size).into_any_element(),
                "GitHub has no log for this job.".into(),
                None,
            ),
            LogState::Expired => (
                status.warning.foreground,
                ui::icon(ICON_CLOCK, status.warning.foreground, size).into_any_element(),
                "This job's log has expired: GitHub keeps logs only for the repository's \
                 retention period."
                    .into(),
                Some(open("Open on GitHub", "gh-job-log-expired", cx)),
            ),
            LogState::Failed(error) => (
                status.danger.foreground,
                ui::icon(ICON_ERROR, status.danger.foreground, size).into_any_element(),
                format!("Could not load the log: {error}").into(),
                Some(open("Open on GitHub", "gh-job-log-failed", cx)),
            ),
            _ => return None,
        };
        Some(banner(theme, tone, glyph, text, action))
    }

    fn toolbar(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> Option<Div> {
        let LogState::Ready { log, .. } = &self.logs else {
            return None;
        };
        let quiet = theme.colors.foreground.secondary;
        let icon_size = scale.scale_f32(13.0);
        let has_query = !self.query.is_empty();
        let found = !self.matches.is_empty();
        let counter = has_query.then(|| match self.active_match {
            Some(index) => format!("{} / {}", index + 1, self.matches.len()),
            None => "0 matches".to_string(),
        });
        let problems = log.log.error_lines.len() + log.log.warning_lines.len();
        let has_navigable_problems = self.has_navigable_problem_lines();
        let icon_button = |id: &'static str, path: &'static str| {
            Button::new(id, "").start_slot(ui::icon(path, quiet, icon_size))
        };
        Some(
            div()
                .flex()
                .flex_none()
                .flex_wrap()
                .items_center()
                .gap_1p5()
                .px_3()
                .py_2()
                .child(
                    div()
                        .w(scale.px(280.0))
                        .min_w(scale.px(160.0))
                        .child(self.search.clone()),
                )
                .children(counter.map(|counter| {
                    div()
                        .flex_none()
                        .min_w(scale.px(64.0))
                        .font_family(UI_MONOSPACE_FONT_FAMILY)
                        .font_features(tabular_numerals_features(false))
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(quiet)
                        .child(counter)
                }))
                .child(
                    icon_button("gh-job-log-prev", ICON_PREV)
                        .disabled(!found)
                        .on_click(theme, cx, |this, _, _, cx| this.go_to_match(false, cx))
                        .gitcomet_tooltip_keyed(
                            theme,
                            "Previous match".into(),
                            vec!["Shift+Enter".into()],
                        ),
                )
                .child(
                    icon_button("gh-job-log-next", ICON_NEXT)
                        .disabled(!found)
                        .on_click(theme, cx, |this, _, _, cx| this.go_to_match(true, cx))
                        .gitcomet_tooltip_keyed(theme, "Next match".into(), vec!["Enter".into()]),
                )
                .when(has_query, |bar| {
                    bar.child(
                        icon_button("gh-job-log-clear", ICON_CLEAR)
                            .on_click(theme, cx, |this, _, _, cx| this.clear_search(cx))
                            .gitcomet_tooltip_keyed(
                                theme,
                                "Clear search".into(),
                                vec!["Escape".into()],
                            ),
                    )
                })
                .child(div().flex_1())
                .when(problems > 0, |bar| {
                    bar.child(
                        Button::new(
                            "gh-job-log-problems",
                            format!("Errors & warnings ({problems})"),
                        )
                        .selected(self.problems_only)
                        .start_slot(ui::icon(
                            ICON_WARNING,
                            theme.colors.status.warning.foreground,
                            icon_size,
                        ))
                        .on_click(theme, cx, |this, _, _, cx| this.toggle_problems(cx)),
                    )
                    .child(
                        icon_button("gh-job-log-prev-error", ICON_PREV)
                            .disabled(!has_navigable_problems)
                            .on_click(theme, cx, |this, _, _, cx| this.go_to_error(false, cx))
                            .gitcomet_tooltip_keyed(
                                theme,
                                "Previous error".into(),
                                vec!["Alt+Up".into()],
                            ),
                    )
                    .child(
                        icon_button("gh-job-log-next-error", ICON_NEXT)
                            .disabled(!has_navigable_problems)
                            .on_click(theme, cx, |this, _, _, cx| this.go_to_error(true, cx))
                            .gitcomet_tooltip_keyed(
                                theme,
                                "Next error".into(),
                                vec!["Alt+Down".into()],
                            ),
                    )
                })
                .child(
                    Button::new("gh-job-log-wrap", "Wrap")
                        .selected(self.wrap)
                        .start_slot(ui::icon(ICON_WRAP, quiet, icon_size))
                        .on_click(theme, cx, |this, _, _, cx| this.toggle_wrap(cx))
                        .gitcomet_tooltip(theme, "Wrap long log lines".into()),
                )
                .child(
                    Button::new("gh-job-log-timestamps", "Timestamps")
                        .selected(self.timestamps)
                        .start_slot(ui::icon(ICON_CLOCK, quiet, icon_size))
                        .on_click(theme, cx, |this, _, _, cx| {
                            this.timestamps = !this.timestamps;
                            if this.wrap {
                                let cols = this.measured_wrap_cols(UiScale::current(cx));
                                this.schedule_wrap_rebuild(cols, cx);
                            }
                            cx.notify();
                        }),
                )
                .when(!log.log.groups.is_empty(), |bar| {
                    let label = if self.collapsed.is_empty() {
                        "Collapse groups"
                    } else {
                        "Expand all"
                    };
                    bar.child(
                        Button::new("gh-job-log-groups", label)
                            .start_slot(ui::icon(ICON_GROUPS, quiet, icon_size))
                            .on_click(theme, cx, |this, _, _, cx| this.toggle_all_groups(cx)),
                    )
                })
                .child(
                    Button::new("gh-job-log-copy", "Copy log")
                        .start_slot(ui::icon(ICON_COPY, quiet, icon_size))
                        .on_click(theme, cx, |this, _, _, cx| this.copy_log(cx))
                        .gitcomet_tooltip(
                            theme,
                            if self.step_filter.is_some() || self.problems_only {
                                "Copy the filtered lines".into()
                            } else {
                                "Copy the whole log".into()
                            },
                        ),
                ),
        )
    }

    fn log_pane(
        &self,
        show_sticky_breadcrumb: bool,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let frame = div()
            .debug_selector(|| "gh-job-log-pane".into())
            .relative()
            .flex_1()
            .flex()
            .flex_col()
            .min_h(scale.px(LOG_MIN_HEIGHT))
            .mx_3()
            .mb_3()
            .rounded(px(theme.radii.panel))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(theme.colors.stroke.subtle)
            .overflow_hidden()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| window.focus(&this.focus, cx)),
            );
        let Some(ink) = self.ink.as_ref() else {
            return frame.into_any_element();
        };
        let frame = frame.bg(ink.palette.log_bg);
        let log = match &self.logs {
            LogState::Ready { log, .. } => log,
            _ => {
                return frame
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(theme.colors.foreground.secondary)
                    .child(gitcomet_ui_kit::icons::svg_spinner(
                        "gh-job-log-parsing",
                        theme.colors.foreground.secondary,
                        scale.px(14.0),
                    ))
                    .child(if matches!(self.logs, LogState::Loading) {
                        "Loading log…"
                    } else {
                        "Preparing log…"
                    })
                    .into_any_element();
            }
        };
        let breadcrumb = show_sticky_breadcrumb
            .then(|| self.sticky_step_breadcrumb(theme, scale, cx))
            .flatten();
        if self.visible.is_empty() {
            let text = match (self.step_filter.is_some(), self.problems_only) {
                (true, true) => "No errors or warnings in this step.",
                (true, false) => "This step wrote nothing to the log.",
                (false, true) => "No errors or warnings in this log.",
                (false, false) if log.log.lines.is_empty() => "This log is empty.",
                (false, false) => "Every line is folded away.",
            };
            return frame
                .children(breadcrumb)
                .child(div().flex_1().child(ui::empty(theme, text)))
                .into_any_element();
        }
        let metrics = RowMetrics::new(scale, log.log.lines.len(), self.timestamps);
        let row_count = self.visual_row_count();
        let mut list = uniform_list(
            "gh-job-log-lines",
            row_count,
            cx.processor(Self::render_rows),
        )
        .size_full()
        .track_scroll(&self.scroll);
        if !self.wrap {
            list =
                list.with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained);
        }
        let list = SmoothScrollElement::wrap_uniform_list(
            "gh-job-log-lines-smooth",
            if self.wrap {
                SmoothScrollAxis::Vertical
            } else {
                SmoothScrollAxis::Both
            },
            &self.scroll,
            list,
        );
        let vertical = Scrollbar::gutter(ScrollbarAxis::Vertical);
        let horizontal = if self.wrap {
            px(0.0)
        } else {
            Scrollbar::gutter(ScrollbarAxis::Horizontal)
        };
        let markers = self.scrollbar_markers.clone();
        let body = div()
            .relative()
            .flex_1()
            .min_h(px(0.0))
            .font_family(UI_MONOSPACE_FONT_FAMILY)
            .text_size(metrics.font)
            .child(div().size_full().pr(vertical).pb(horizontal).child(list))
            .child(
                Scrollbar::new("gh-job-log-scrollbar", self.scroll.clone())
                    .auto_hide()
                    .markers(markers)
                    .render(theme),
            )
            .when(!self.wrap, |body| {
                body.child(
                    div()
                        .absolute()
                        .left_0()
                        .right(vertical)
                        .bottom_0()
                        .h(horizontal)
                        .child(
                            Scrollbar::horizontal("gh-job-log-hscrollbar", self.scroll.clone())
                                .auto_hide()
                                .render(theme),
                        ),
                )
            });

        frame.children(breadcrumb).child(body).into_any_element()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = window_theme(window, cx);
        let scale = UiScale::current(cx);
        let (LogState::Ready { log, .. }, Some(ink)) = (&self.logs, self.ink.as_mut()) else {
            return Vec::new();
        };
        let metrics = RowMetrics::new(scale, log.log.lines.len(), self.timestamps);
        let width = (!self.wrap).then(|| metrics.row_width(self.widest_cells));
        let (viewport_width, scroll_offset_x) = {
            let state = self.scroll.0.borrow();
            (
                state.base_handle.bounds().size.width,
                state.base_handle.offset().x,
            )
        };
        let quick_copy_right =
            quick_copy_right_inset(width, viewport_width, scroll_offset_x, scale.px(6.0));
        let active = self
            .active_match
            .and_then(|index| self.matches.get(index).copied());
        let wrapped = self.wrap.then(|| self.wrapped.clone()).flatten();
        let mut rows = Vec::with_capacity(range.len());
        for position in range {
            let (line_index, visual) = match wrapped.as_deref() {
                Some(wrapped) => match wrapped.rows.get(position).copied() {
                    Some(v) => (v.line, Some(v)),
                    None => continue,
                },
                None => match self.visible.get(position).copied() {
                    Some(idx) => (idx, None),
                    None => continue,
                },
            };
            let Some(line) = log.log.lines.get(line_index) else {
                continue;
            };
            let current = active == Some(line.index);
            let matcher = self
                .matcher
                .as_deref()
                .filter(|_| self.matches.binary_search(&line.index).is_ok());
            let styled = self
                .rows
                .get_or_insert_mut(line.index, || CachedRow::new(line, matcher, current, ink));
            if styled.active != current {
                *styled = CachedRow::new(line, matcher, current, ink);
            }
            let row = LogRow {
                line,
                styled,
                position,
                visual,
                folded: line
                    .group_header_id
                    .is_some_and(|id| self.collapsed.contains(&id)),
                selected: self.selected_line == Some(line.index),
                timestamps: self.timestamps,
                width,
                quick_copy_right,
            };
            rows.push(row.render(ink, &metrics, theme, scale, cx));
        }
        rows
    }
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

fn span_secs(started: Option<&str>, completed: Option<&str>, live: bool, now: i64) -> Option<i64> {
    if completed.is_some() {
        return style::duration_between(started, completed);
    }
    let started = parse_timestamp(started?)?;
    live.then(|| (now - started).max(0))
}

fn step_windows(steps: &[WorkflowStep]) -> Vec<StepWindow> {
    steps
        .iter()
        .map(|step| StepWindow {
            number: step.number,
            name: step.name.clone(),
            started_at: step.started_at.clone(),
            completed_at: step.completed_at.clone(),
        })
        .collect()
}

fn failed_step(steps: &[WorkflowStep]) -> Option<&WorkflowStep> {
    steps
        .iter()
        .find(|step| ActionState::from_api(&step.status, step.conclusion.as_deref()).is_failure())
}

fn failure_line(log: &ParsedJobLog, steps: &[WorkflowStep], job_failed: bool) -> Option<usize> {
    let range = failed_step(steps)
        .and_then(|step| log.line_range_for_step(step.number))
        .filter(|range| !range.is_empty());
    match range {
        Some(range) => log
            .error_lines
            .iter()
            .copied()
            .find(|line| range.contains(line))
            .or(Some(range.end - 1)),
        None if job_failed => log.error_lines.first().copied(),
        None => None,
    }
}

fn toggle_group(collapsed: &mut HashSet<usize>, id: usize) -> bool {
    if collapsed.remove(&id) {
        false
    } else {
        collapsed.insert(id);
        true
    }
}

fn reveal_line(collapsed: &mut HashSet<usize>, log: &ParsedJobLog, line_index: usize) -> bool {
    log.enclosing_groups(line_index)
        .into_iter()
        .fold(false, |unfolded, id| collapsed.remove(&id) | unfolded)
}

#[cfg(test)]
mod tests {
    use super::rows::{hsla, line_highlights, slice_highlights};
    use super::search::{PAGE_ROWS, wrap_line_slices};
    use super::*;
    use crate::actions::logs::{AnsiColor, AnsiStyle};
    use gitcomet_ui_kit::ScrollbarMarkerKind;
    use gitcomet_ui_kit::gpui::{Keystroke, Modifiers, TestAppContext, VisualTestContext, size};
    use gitcomet_ui_kit::test_support::refresh_and_draw;
    use gitcomet_ui_kit::theme::WCAG_AA_TEXT;

    fn step(number: u64, conclusion: Option<&str>, times: Option<(&str, &str)>) -> WorkflowStep {
        WorkflowStep {
            name: format!("Step {number}"),
            status: "completed".into(),
            conclusion: conclusion.map(str::to_owned),
            number,
            started_at: times.map(|(start, _)| start.to_owned()),
            completed_at: times.map(|(_, end)| end.to_owned()),
        }
    }

    #[test]
    fn steps_convert_to_parser_windows_and_place_lines() {
        let steps = [
            step(
                1,
                Some("success"),
                Some(("1970-01-01T00:00:01Z", "1970-01-01T00:00:02Z")),
            ),
            WorkflowStep {
                status: "in_progress".into(),
                completed_at: None,
                ..step(2, None, Some(("1970-01-01T00:00:03Z", "")))
            },
            step(3, Some("skipped"), None),
        ];
        let windows = step_windows(&steps);
        assert_eq!(
            windows,
            vec![
                StepWindow {
                    number: 1,
                    name: "Step 1".into(),
                    started_at: Some("1970-01-01T00:00:01Z".into()),
                    completed_at: Some("1970-01-01T00:00:02Z".into()),
                },
                StepWindow {
                    number: 2,
                    name: "Step 2".into(),
                    started_at: Some("1970-01-01T00:00:03Z".into()),
                    completed_at: None,
                },
                StepWindow {
                    number: 3,
                    name: "Step 3".into(),
                    started_at: None,
                    completed_at: None,
                },
            ]
        );
        let log = ParsedJobLog::parse(
            "1970-01-01T00:00:01Z one\n1970-01-01T00:00:02Z two\n1970-01-01T00:00:03Z three",
            &windows,
        );
        assert_eq!(log.line_range_for_step(1), Some(0..2));
        assert_eq!(log.line_range_for_step(2), Some(2..3));
        assert_eq!(log.line_range_for_step(3), None);
    }

    #[test]
    fn search_navigation_wraps_both_ways() {
        assert_eq!(step_match(None, 0, true), None);
        assert_eq!(step_match(Some(2), 0, false), None);
        assert_eq!(step_match(None, 3, true), Some(0));
        assert_eq!(step_match(None, 3, false), Some(2));
        assert_eq!(step_match(Some(0), 3, true), Some(1));
        assert_eq!(step_match(Some(2), 3, true), Some(0));
        assert_eq!(step_match(Some(0), 3, false), Some(2));
        assert_eq!(step_match(Some(1), 3, false), Some(0));
        assert_eq!(step_match(Some(0), 1, true), Some(0));
        assert_eq!(step_match(Some(0), 1, false), Some(0));
        assert_eq!(step_match(Some(7), 3, false), Some(0));

        let matches = [4, 9, 15];
        assert_eq!(first_match_from(&[], 0), None);
        assert_eq!(first_match_from(&matches, 0), Some(0));
        assert_eq!(first_match_from(&matches, 9), Some(1));
        assert_eq!(first_match_from(&matches, 10), Some(2));
        assert_eq!(first_match_from(&matches, 16), Some(0));
    }

    fn match_ranges(haystack: &str, query: &str) -> Vec<Range<usize>> {
        Matcher::new(query).map_or_else(Vec::new, |matcher| matcher.ranges(haystack))
    }

    fn contains(haystack: &str, query: &str) -> bool {
        Matcher::new(query).is_some_and(|matcher| matcher.is_match(haystack, &mut String::new()))
    }

    #[test]
    fn matches_ignore_case_without_overlapping() {
        assert_eq!(match_ranges("aAa", "aa"), vec![0..2]);
        assert_eq!(
            match_ranges("Build build BUILD", "build"),
            vec![0..5, 6..11, 12..17]
        );
        assert_eq!(match_ranges("Échec ÉCHEC", "ÉCHEC"), vec![0..6, 7..13]);
        assert!(match_ranges("short", "").is_empty());
        assert!(match_ranges("ab", "abc").is_empty());
        assert!(contains("error: E0425", "e0425"));
        assert!(!contains("warning", "error"));
        assert!(!contains("short", ""));
    }

    #[test]
    fn unicode_queries_fold_case_and_highlight_every_hit() {
        let line = "Échec: build ÉCHEC échec";
        let hits: Vec<_> = match_ranges(line, "échec")
            .into_iter()
            .map(|range| &line[range])
            .collect();
        assert_eq!(hits, ["Échec", "ÉCHEC", "échec"]);
        assert_eq!(match_ranges("échec", "ÉCHEC"), vec![0..6]);
        assert!(contains("Erreur : Échec du test", "échec"));
        assert!(contains("ΚΑΛΩΣ ΗΡΘΑΤΕ", "καλως"));
        assert!(contains("καλως ηρθατε", "ΚΑΛΩΣ"));
        assert!(!contains("plain ascii log", "é"));
        assert!(match_ranges("plain ascii log", "é").is_empty());
        assert_eq!(match_ranges("xİy", "İy"), vec![1..4]);
        assert_eq!(match_ranges("İİ", "i\u{307}"), vec![0..2, 2..4]);
        let line = "run: Fehler in Schritt «Größe»";
        let ranges = match_ranges(line, "GRÖSSE");
        assert!(ranges.is_empty(), "ß is not folded to ss");
        let ranges = match_ranges(line, "GRÖßE");
        assert_eq!(&line[ranges[0].clone()], "Größe");

        let mut ink = LogInk::new(AppTheme::gitcomet_dark());
        let line = &ParsedJobLog::parse("\x1b[31mÉchec\x1b[0m: échec", &[]).lines[0];
        let ranges = match_ranges(&line.plain, "ÉCHEC");
        assert_eq!(ranges, vec![0..6, 8..14]);
        let base = ink.text;
        let style = ink.match_style(false);
        let highlights = line_highlights(
            &line.spans,
            line.plain.len(),
            &ranges,
            |ansi| ink.highlight(ansi, base),
            style,
        );
        let matched: Vec<_> = highlights
            .iter()
            .filter(|(_, highlight)| highlight.background_color == style.background_color)
            .map(|(range, _)| &line.plain[range.clone()])
            .collect();
        assert_eq!(matched, ["Échec", "échec"]);
    }

    #[test]
    fn wrap_mapping_preserves_utf8_boundaries_ansi_and_search_highlights() {
        let mut ink = LogInk::new(AppTheme::gitcomet_dark());
        let raw = "\x1b[31merror: very long diagnostic message with\x1b[0m needle inside wrapped output\nshort";
        let log = ParsedJobLog::parse(raw, &[]);
        let wrapped = build_wrap_rows(&log, &[0, 1], 32);
        assert!(
            wrapped.rows.len() > 2,
            "long line must split into multiple visual rows"
        );

        // Rejoining all slices of logical line 0 reproduces its exact plain text.
        let mut rebuilt = String::new();
        for (i, row) in wrapped.rows.iter().filter(|r| r.line == 0).enumerate() {
            assert_eq!(row.continuation, i > 0);
            rebuilt.push_str(&log.lines[0].plain[row.byte_range()]);
        }
        assert_eq!(rebuilt, log.lines[0].plain);

        // O(log N) lookup maps logical lines back to their first visual row.
        assert_eq!(
            visual_row_for_line(0, &[0, 1], Some(&wrapped.rows)),
            Some(0)
        );
        let line1_first = wrapped.rows.iter().position(|r| r.line == 1).unwrap();
        assert_eq!(
            visual_row_for_line(1, &[0, 1], Some(&wrapped.rows)),
            Some(line1_first)
        );

        // ANSI + search highlights slice and rebase cleanly across every wrapped visual row.
        let base = ink.text;
        let match_style = ink.match_style(true);
        let ranges = match_ranges(&log.lines[0].plain, "needle");
        let full = line_highlights(
            &log.lines[0].spans,
            log.lines[0].plain.len(),
            &ranges,
            |s| ink.highlight(s, base),
            match_style,
        );
        let mut saw_match_highlight = false;
        for row in wrapped.rows.iter().filter(|r| r.line == 0) {
            let sliced = slice_highlights(&full, row.byte_range());
            let slice_len = row.byte_range().len();
            for (r, style) in &sliced {
                assert!(r.start < r.end && r.end <= slice_len);
                if style.background_color == match_style.background_color {
                    saw_match_highlight = true;
                }
            }
        }
        assert!(
            saw_match_highlight,
            "search highlight must survive line wrap slicing"
        );

        // Unbroken multi-byte UTF-8 runs split on valid char boundaries.
        let unicode_text = "ビルド失敗".repeat(8);
        let unicode_slices = wrap_line_slices(&unicode_text, 12);
        assert!(unicode_slices.len() > 2);
        let joined: String = unicode_slices
            .iter()
            .map(|r| &unicode_text[r.clone()])
            .collect();
        assert_eq!(joined, unicode_text);
    }

    #[test]
    fn scrollbar_markers_map_errors_warnings_and_matches_in_wrapped_and_unwrapped_modes() {
        let text = format!(
            "ok\n::warning::warn one\n{}\n::error::boom\nmatch_me",
            "x".repeat(90)
        );
        let log = ParsedJobLog::parse(&text, &[]);
        let visible = vec![0, 1, 2, 3, 4];
        let unwrapped_markers = build_scrollbar_markers(
            visible.len(),
            &visible,
            None,
            &log.error_lines,
            &log.warning_lines,
            &[4],
        );
        assert!(
            unwrapped_markers
                .iter()
                .any(|m| m.kind == ScrollbarMarkerKind::Remove)
        );
        assert!(
            unwrapped_markers
                .iter()
                .any(|m| m.kind == ScrollbarMarkerKind::Modify)
        );
        assert!(
            unwrapped_markers
                .iter()
                .any(|m| m.kind == ScrollbarMarkerKind::Add)
        );

        let wrapped = build_wrap_rows(&log, &visible, 32);
        let wrapped_markers = build_scrollbar_markers(
            wrapped.rows.len(),
            &visible,
            Some(&wrapped.rows),
            &log.error_lines,
            &log.warning_lines,
            &[4],
        );
        let err_marker = wrapped_markers
            .iter()
            .find(|m| m.kind == ScrollbarMarkerKind::Remove)
            .expect("error marker in wrapped mode");
        let err_row = visual_row_for_line(3, &visible, Some(&wrapped.rows)).unwrap();
        let expected_start = err_row as f32 / wrapped.rows.len() as f32;
        assert!((err_marker.start - expected_start).abs() < 0.01);
    }

    #[test]
    fn scope_search_finds_lines_off_any_fold() {
        let log = ParsedJobLog::parse(
            "one\n::group::G\nÉCHEC inside\n::endgroup::\nlast échec",
            &[],
        );
        let scope = log.visible_lines(&HashSet::new(), None, false);
        let matcher = Matcher::new("échec").unwrap();
        assert_eq!(matcher.find(&log, &scope), vec![2, 3]);
        assert_eq!(matcher.find(&log, &[0, 3]), vec![3]);
        assert_eq!(Matcher::new("ONE").unwrap().find(&log, &scope), vec![0]);
        assert!(Matcher::new("").is_none());
    }

    #[test]
    fn groups_fold_unfold_and_open_around_a_search_match() {
        let log = ParsedJobLog::parse(
            "top\n::group::Outer\n##[group]Inner\nneedle\n##[endgroup]\nouter body\n::endgroup::\nafter",
            &[],
        );
        let mut collapsed: HashSet<usize> = log.groups.iter().map(|group| group.id).collect();
        assert_eq!(log.visible_lines(&collapsed, None, false), vec![0, 1, 5]);

        assert!(!toggle_group(&mut collapsed, 0));
        assert_eq!(
            log.visible_lines(&collapsed, None, false),
            vec![0, 1, 2, 4, 5]
        );
        assert!(!toggle_group(&mut collapsed, 1));
        assert_eq!(
            log.visible_lines(&collapsed, None, false),
            vec![0, 1, 2, 3, 4, 5]
        );
        assert!(toggle_group(&mut collapsed, 0));
        assert_eq!(log.visible_lines(&collapsed, None, false), vec![0, 1, 5]);
        assert!(!collapsed.contains(&1));

        let mut collapsed = HashSet::from([0, 1]);
        assert!(reveal_line(&mut collapsed, &log, 3));
        assert!(collapsed.is_empty());
        assert!(!reveal_line(&mut collapsed, &log, 3));
        let mut collapsed = HashSet::from([1]);
        assert!(!reveal_line(&mut collapsed, &log, 2));
        assert_eq!(collapsed, HashSet::from([1]));
    }

    #[test]
    fn highlights_split_ansi_runs_at_search_matches() {
        let theme = AppTheme::gitcomet_dark();
        let mut ink = LogInk::new(theme);
        let red = AnsiStyle {
            fg: AnsiColor::Named(1),
            bold: true,
            ..AnsiStyle::default()
        };
        let line = &ParsedJobLog::parse("\x1b[1;31merror\x1b[0m: cannot find value", &[]).lines[0];
        assert_eq!(line.plain, "error: cannot find value");
        let base = ink.text;
        let match_style = ink.match_style(true);
        let ranges = match_ranges(&line.plain, "or: c");
        assert_eq!(ranges, vec![3..8]);
        let highlights = line_highlights(
            &line.spans,
            line.plain.len(),
            &ranges,
            |style| ink.highlight(style, base),
            match_style,
        );
        let spans: Vec<_> = highlights.iter().map(|(range, _)| range.clone()).collect();
        assert_eq!(spans, vec![0..3, 3..5, 5..8]);
        let red_ink = style::ansi_named_color(theme, 1);
        assert_eq!(highlights[0].1.color, Some(hsla(red_ink)));
        assert_eq!(highlights[0].1.font_weight, Some(FontWeight::BOLD));
        assert_eq!(highlights[0].1.background_color, None);
        for (_, style) in &highlights[1..] {
            assert_eq!(style.color, match_style.color);
            assert_eq!(
                style.background_color,
                Some(hsla(ink.palette.log_active_match_bg))
            );
        }
        assert_eq!(highlights[1].1.font_weight, Some(FontWeight::BOLD));
        assert_eq!(highlights[2].1.font_weight, None);
        assert!(
            highlights[1..]
                .iter()
                .all(|(_, style)| style.fade_out.is_none())
        );
        assert_ne!(ink.highlight(&red, base), None);
        assert_eq!(ink.highlight(&AnsiStyle::default(), base), None);

        let plain = &ParsedJobLog::parse("plain text here", &[]).lines[0];
        let matches = match_ranges(&plain.plain, "text");
        let passive = ink.match_style(false);
        let highlights = line_highlights(
            &plain.spans,
            plain.plain.len(),
            &matches,
            |style| ink.highlight(style, base),
            passive,
        );
        assert_eq!(highlights.len(), 1);
        assert_eq!(highlights[0].0, 6..10);
        assert_eq!(
            highlights[0].1.background_color,
            Some(hsla(ink.palette.log_match_bg))
        );

        let highlights = line_highlights(
            &line.spans,
            4,
            &ranges,
            |style| ink.highlight(style, base),
            match_style,
        );
        let spans: Vec<_> = highlights.iter().map(|(range, _)| range.clone()).collect();
        assert_eq!(spans, vec![0..3, 3..4]);
    }

    #[test]
    fn rgb_converts_to_hsl_in_degrees() {
        use gitcomet_ui_kit::gpui::rgb;
        for (hex, (hue, saturation, lightness)) in [
            (0xff0000, (0.0, 1.0, 0.5)),
            (0x00ff00, (120.0, 1.0, 0.5)),
            (0x0000ff, (240.0, 1.0, 0.5)),
            (0xff00ff, (300.0, 1.0, 0.5)),
            (0x808080, (0.0, 0.0, 128.0 / 255.0)),
            (0xffffff, (0.0, 0.0, 1.0)),
        ] {
            let color = hsla(rgb(hex));
            let close = |a: f32, b: f32| (a - b).abs() < 1e-3;
            assert!(
                close(color.hue.into_degrees().rem_euclid(360.0), hue)
                    && close(color.saturation, saturation)
                    && close(color.lightness, lightness)
                    && close(color.alpha, 1.0),
                "#{hex:06x} -> {color:?}"
            );
        }
        assert_eq!(hsla(with_alpha(rgb(0xff0000), 0.25)).alpha, 0.25);
    }

    #[test]
    fn match_ink_reads_at_aa_on_both_themes() {
        use gitcomet_ui_kit::theme::contrast_ratio;
        for theme in [AppTheme::gitcomet_dark(), AppTheme::gitcomet_light()] {
            let ink = LogInk::new(theme);
            for (text, fill) in [
                (ink.match_text, ink.palette.log_match_bg),
                (ink.active_match_text, ink.palette.log_active_match_bg),
                (ink.text, ink.palette.log_bg),
                (ink.text, ink.palette.log_error_bg),
            ] {
                let ratio = contrast_ratio(text, fill);
                assert!(
                    ratio >= WCAG_AA_TEXT - 0.01,
                    "dark={} {ratio}",
                    theme.is_dark
                );
            }
        }
    }

    #[test]
    fn failure_lands_on_the_failed_steps_first_error() {
        let steps = [
            step(
                1,
                Some("success"),
                Some(("1970-01-01T00:00:01Z", "1970-01-01T00:00:02Z")),
            ),
            step(
                2,
                Some("failure"),
                Some(("1970-01-01T00:00:03Z", "1970-01-01T00:00:05Z")),
            ),
        ];
        let windows = step_windows(&steps);
        let with_error = ParsedJobLog::parse(
            "1970-01-01T00:00:01Z ::error::early\n1970-01-01T00:00:03Z build\n1970-01-01T00:00:04Z ::error::broke\n1970-01-01T00:00:05Z exit 1",
            &windows,
        );
        assert_eq!(failure_line(&with_error, &steps, true), Some(2));
        let without_error = ParsedJobLog::parse(
            "1970-01-01T00:00:01Z ok\n1970-01-01T00:00:03Z build\n1970-01-01T00:00:05Z exit 1",
            &windows,
        );
        assert_eq!(failure_line(&without_error, &steps, true), Some(2));
        let passing = [steps[0].clone()];
        assert_eq!(failure_line(&with_error, &passing, true), Some(0));
        assert_eq!(failure_line(&with_error, &passing, false), None);
    }

    #[test]
    fn copied_text_and_widest_row_follow_the_shown_lines() {
        let log = ParsedLog::new(
            "1970-01-01T00:00:01Z a\n1970-01-01T00:00:02Z ::error::much longer\nmid",
            &[],
        );
        assert_eq!(lines_text(&log.log, &[0, 2], false), "a\nmid");
        assert_eq!(lines_text(&log.log, &[1], true), "00:00:02 much longer");
        assert_eq!(log.widths, [3, 2 + 7 + 11, 5]);
        assert_eq!(widest_cells(&[0, 1, 2], &log.widths), 20);
        assert_eq!(widest_cells(&[0, 2], &log.widths), 5);
        assert_eq!(widest_cells(&[], &log.widths), 0);
        assert_eq!(widest_cells(&[9], &log.widths), 0);
    }

    #[test]
    fn row_width_comes_from_cells_not_layout() {
        assert_eq!(cells("plain ascii"), 11);
        assert_eq!(cells("Échec"), 5);
        assert_eq!(cells("\tx"), 5);
        assert_eq!(cells("ビルド失敗 ✅"), 13);
        let log = ParsedLog::new(&format!("{}\nshort", "x".repeat(MAX_DRAWN_BYTES + 10)), &[]);
        assert_eq!(usize::from(log.widths[0]), MAX_DRAWN_BYTES + 24 + 2);

        let scale = UiScale::from_percent(100);
        let metrics = RowMetrics::new(scale, 100_000, true);
        let gutters = metrics.row_width(0);
        assert_eq!(
            gutters,
            metrics.accent + metrics.line_numbers + metrics.timestamp + metrics.indent * 1.5
        );
        let wide = metrics.row_width(log.widths[0]);
        let advance = f32::from(metrics.font) * MONO_ADVANCE;
        assert!(wide - gutters >= px(advance * f32::from(log.widths[0])));
        assert!(wide - gutters < px(advance * f32::from(log.widths[0]) + 1.0));
        assert!(RowMetrics::new(scale, 10, false).row_width(5) < metrics.row_width(5));
    }

    #[test]
    fn ansi_ink_reads_at_aa_over_its_own_background_wash() {
        use gitcomet_ui_kit::theme::contrast_ratio;
        for theme in [AppTheme::gitcomet_dark(), AppTheme::gitcomet_light()] {
            let mut ink = LogInk::new(theme);
            let base = ink.text;
            let colors = (0..16)
                .map(AnsiColor::Named)
                .chain([AnsiColor::Indexed(196), AnsiColor::Rgb(250, 250, 40)])
                .chain([AnsiColor::Default]);
            for fg in colors.clone() {
                for bg in colors.clone().filter(|bg| *bg != AnsiColor::Default) {
                    let style = AnsiStyle {
                        fg,
                        bg,
                        ..AnsiStyle::default()
                    };
                    let (Some(text), Some(wash)) = ink.ansi_ink(&style, base) else {
                        panic!("{fg:?} on {bg:?} has ink and a wash");
                    };
                    let ratio = contrast_ratio(text, wash);
                    assert!(
                        ratio >= WCAG_AA_TEXT - 0.01,
                        "dark={} {fg:?} on {bg:?}: {ratio}",
                        theme.is_dark
                    );
                }
            }
            let red = AnsiStyle {
                fg: AnsiColor::Named(1),
                ..AnsiStyle::default()
            };
            assert_eq!(
                ink.ansi_ink(&red, base),
                (Some(style::ansi_named_color(theme, 1)), None)
            );
        }
    }

    #[test]
    fn log_keys_scroll_search_and_step_errors() {
        let key = |key: &str, key_char: Option<&str>, modifiers: Modifiers| {
            log_key(&Keystroke {
                modifiers,
                key: key.into(),
                key_char: key_char.map(str::to_owned),
            })
        };
        let none = Modifiers::default();
        let shift = Modifiers::shift();
        let alt = Modifiers::alt();
        let scroll = |step| Some(LogKey::Scroll(step));
        assert_eq!(key("up", None, none), scroll(Step::By(-1)));
        assert_eq!(key("k", Some("k"), none), scroll(Step::By(-1)));
        assert_eq!(key("down", None, none), scroll(Step::By(1)));
        assert_eq!(key("j", Some("j"), none), scroll(Step::By(1)));
        assert_eq!(key("pageup", None, none), scroll(Step::Page(-1)));
        assert_eq!(key("pagedown", None, none), scroll(Step::Page(1)));
        assert_eq!(key("home", None, none), scroll(Step::First));
        assert_eq!(key("g", Some("g"), none), scroll(Step::First));
        assert_eq!(key("end", None, none), scroll(Step::Last));
        assert_eq!(key("g", Some("G"), shift), scroll(Step::Last));
        assert_eq!(key("g", Some("G"), none), scroll(Step::Last));
        assert_eq!(key("/", Some("/"), none), Some(LogKey::Search));
        assert_eq!(key("7", Some("/"), shift), Some(LogKey::Search));
        assert_eq!(key("up", None, alt), Some(LogKey::PrevError));
        assert_eq!(key("down", None, alt), Some(LogKey::NextError));
        assert_eq!(key("j", None, Modifiers::control()), None);
        assert_eq!(key("down", None, shift), None);
        assert_eq!(key("x", Some("x"), none), None);

        let row = px(20.0);
        assert_eq!(page_rows(px(0.0), row), PAGE_ROWS);
        assert_eq!(page_rows(px(410.0), row), 19);
        assert_eq!(page_rows(px(25.0), row), 1);
        assert_eq!(scrolled(px(0.0), px(20.0), px(100.0)), px(-20.0));
        assert_eq!(scrolled(px(-90.0), px(20.0), px(100.0)), px(-100.0));
        assert_eq!(scrolled(px(-10.0), px(-20.0), px(100.0)), px(0.0));
        assert_eq!(scrolled(px(0.0), px(20.0), px(-5.0)), px(0.0));
    }

    #[test]
    fn spans_run_to_now_only_while_live() {
        let start = Some("1970-01-01T00:01:00Z");
        assert_eq!(
            span_secs(start, Some("1970-01-01T00:02:05Z"), false, 0),
            Some(65)
        );
        assert_eq!(span_secs(start, None, true, 90), Some(30));
        assert_eq!(span_secs(start, None, true, 10), Some(0));
        assert_eq!(span_secs(start, None, false, 90), None);
        assert_eq!(span_secs(None, None, true, 90), None);
    }

    #[test]
    fn annotations_sort_worst_first() {
        let annotation = |level: &str| JobAnnotation {
            path: "src/lib.rs".into(),
            start_line: 1,
            end_line: 1,
            annotation_level: level.into(),
            message: String::new(),
            title: None,
            raw_details: None,
        };
        let mut annotations = [
            annotation("notice"),
            annotation("warning"),
            annotation("FAILURE"),
            annotation(""),
        ];
        annotations.sort_by_key(Level::of);
        let levels: Vec<_> = annotations.iter().map(Level::of).collect();
        assert_eq!(
            levels,
            [Level::Failure, Level::Warning, Level::Notice, Level::Notice]
        );
    }

    fn job(status: &str, conclusion: Option<&str>, steps: Vec<WorkflowStep>) -> WorkflowJob {
        WorkflowJob {
            id: 7,
            run_id: 1,
            run_attempt: Some(1),
            name: "test".into(),
            status: status.into(),
            conclusion: conclusion.map(str::to_owned),
            created_at: None,
            started_at: Some("1970-01-01T00:00:00Z".into()),
            completed_at: (status == "completed").then(|| "1970-01-01T00:01:00Z".into()),
            html_url: "https://github.com/octo/repo/actions/runs/1/job/7".into(),
            runner_name: None,
            runner_group_name: None,
            labels: Vec::new(),
            steps,
        }
    }

    fn log_result(text: &str) -> Load<JobLogResult> {
        Load::Ready(JobLogResult::Available {
            text: text.into(),
            truncated: false,
        })
    }

    fn open_log<'a>(
        cx: &'a mut TestAppContext,
        text: &str,
    ) -> (Entity<JobLogView>, &'a mut VisualTestContext) {
        let (view, cx) = cx.add_window_view(JobLogView::new);
        view.update_in(cx, |view, _, cx| {
            view.set_job(job("completed", Some("success"), Vec::new()), false, cx);
            view.set_logs(log_result(text), cx);
        });
        cx.run_until_parked();
        (view, cx)
    }

    #[gpui::test]
    fn suspension_releases_log_data_and_restores_navigation(cx: &mut TestAppContext) {
        let raw: Arc<str> = "start\n::group::Tests\ninside\n::endgroup::\nlast".into();
        let (view, cx) = open_log(cx, &raw);
        let parsed = view.update_in(cx, |view, _, cx| {
            let LogState::Ready { log, .. } = &view.logs else {
                panic!("expected a parsed log");
            };
            let parsed = Arc::downgrade(log);
            view.set_logs(
                Load::Ready(JobLogResult::Available {
                    text: raw.clone(),
                    truncated: true,
                }),
                cx,
            );
            let (text, truncated) = view.logs.text().unwrap();
            assert!(Arc::ptr_eq(&text, &raw) && truncated);
            view.toggle_group(0, cx);
            view.selected_line = Some(2);
            view.toggle_wrap(cx);
            view.query = "inside".into();
            view.refresh_matches(0, Reveal::Match, cx);
            view.set_suspended(true, cx);
            parsed
        });
        cx.run_until_parked();
        assert!(parsed.upgrade().is_none());
        view.update_in(cx, |view, _, cx| {
            assert!(matches!(view.logs, LogState::Idle));
            assert!(view._wrap.is_none() && view._search.is_none() && view._parse.is_none());
            assert!(view.wrapped.is_none() && view.rows.is_empty() && view.scope.is_empty());
            assert_eq!((view.visible.capacity(), view.matches.capacity()), (0, 0));
            view.set_suspended(false, cx);
            view.set_logs(log_result(&raw), cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert!(view.collapsed.is_empty());
            assert_eq!(view.selected_line, Some(2));
            assert_eq!(view.matches, [2]);
            assert!(view.wrapped.is_some());
        });
    }

    #[gpui::test]
    fn suspending_stops_the_live_ticker_until_shown_again(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(JobLogView::new);
        let ticking =
            |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.ticker.is_some());
        let running = job("in_progress", None, Vec::new());
        view.update_in(cx, |view, _, cx| view.set_job(running.clone(), false, cx));
        assert!(ticking(cx));
        view.update_in(cx, |view, _, cx| view.set_suspended(true, cx));
        assert!(!ticking(cx));
        view.update_in(cx, |view, _, cx| view.set_job(running.clone(), false, cx));
        assert!(!ticking(cx));
        view.update_in(cx, |view, _, cx| view.set_suspended(false, cx));
        assert!(ticking(cx));
        view.update_in(cx, |view, _, cx| {
            view.set_job(job("completed", Some("success"), Vec::new()), false, cx);
            view.set_suspended(true, cx);
            view.set_suspended(false, cx);
        });
        assert!(!ticking(cx));
    }

    #[gpui::test]
    fn search_runs_off_thread_and_folds_unicode_case(cx: &mut TestAppContext) {
        let (view, cx) = open_log(
            cx,
            "start\n::group::Tests\nÉchec: test_a\nok\n::endgroup::\nfinal échec",
        );
        view.update_in(cx, |view, _, cx| {
            assert_eq!(view.visible, [0, 1, 4]);
            assert_eq!(*view.scope, [0, 1, 2, 3, 4]);
            view.query = "ÉCHEC".into();
            view.refresh_matches(0, Reveal::Match, cx);
            assert!(view.matches.is_empty() && view.matcher.is_none());
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.matches, [2, 4]);
            assert_eq!(view.active_match, Some(0));
            assert_eq!(view.visible, [0, 1, 2, 3, 4]);
            let LogState::Ready { log, .. } = &view.logs else {
                panic!("the log is shown");
            };
            let matcher = view
                .matcher
                .as_deref()
                .expect("matches came with their matcher");
            assert_eq!(matcher.ranges(&log.log.lines[2].plain), vec![0..6]);
            assert_eq!(matcher.ranges(&log.log.lines[4].plain), vec![6..12]);
        });
        refresh_and_draw(cx);
        view.update_in(cx, |view, _, cx| {
            assert!(view.rows.peek(&2).is_some_and(|row| row.active));
            assert!(view.rows.peek(&4).is_some_and(|row| !row.active));
            view.go_to_match(true, cx);
        });
        refresh_and_draw(cx);
        view.read_with(cx, |view, _| {
            assert!(view.rows.peek(&2).is_some_and(|row| !row.active));
            assert!(view.rows.peek(&4).is_some_and(|row| row.active));
        });
        view.update_in(cx, |view, _, cx| {
            view.query = "ok".into();
            view.refresh_matches(0, Reveal::Nothing, cx);
            view.query = "start".into();
            view.refresh_matches(0, Reveal::Nothing, cx);
        });
        cx.run_until_parked();
        view.update_in(cx, |view, _, cx| {
            assert_eq!(view.matches, [0]);
            view.clear_search(cx);
            assert!(view.matches.is_empty() && view.matcher.is_none());
        });
    }

    #[gpui::test]
    fn problems_filter_shows_problems_inside_folded_groups(cx: &mut TestAppContext) {
        let (view, cx) = open_log(
            cx,
            "::group::Lint\n::warning::unused import\nchecking\n::group::Inner\n::error::broken\n::endgroup::\n::endgroup::\ndone",
        );
        view.update_in(cx, |view, _, cx| {
            assert_eq!(view.visible, [0, 5]);
            view.toggle_problems(cx);
            assert_eq!(view.visible, [1, 4]);
            assert_eq!(*view.scope, [1, 4]);
            assert_eq!(view.collapsed, HashSet::from([0, 1]));
        });
        refresh_and_draw(cx);
        view.update_in(cx, |view, _, cx| {
            view.toggle_problems(cx);
            assert_eq!(view.visible, [0, 5]);
            assert_eq!(*view.scope, [0, 1, 2, 3, 4, 5]);
        });
    }

    #[gpui::test]
    fn annotations_auto_collapse_without_failures_and_steps_collapse_to_sticky_breadcrumb(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(JobLogView::new);
        let steps = vec![
            step(
                1,
                Some("success"),
                Some(("1970-01-01T00:00:01Z", "1970-01-01T00:00:02Z")),
            ),
            step(
                2,
                Some("failure"),
                Some(("1970-01-01T00:00:03Z", "1970-01-01T00:00:04Z")),
            ),
        ];
        view.update_in(cx, |view, _, cx| {
            view.set_job(job("completed", Some("failure"), steps), false, cx);
            view.set_annotations(
                vec![JobAnnotation {
                    path: "src/lib.rs".into(),
                    start_line: 1,
                    end_line: 1,
                    annotation_level: "warning".into(),
                    message: "warn only".into(),
                    title: None,
                    raw_details: None,
                }],
                cx,
            );
            assert!(
                !view.annotations_open,
                "warning-only annotations should start collapsed"
            );
            view.set_logs(
                log_result(
                    "1970-01-01T00:00:01Z ::error::first\n1970-01-01T00:00:03Z ::error::second",
                ),
                cx,
            );
        });
        cx.run_until_parked();

        // Collapse steps -> sticky breadcrumb bar renders inside the log pane.
        view.update_in(cx, |view, _, cx| {
            view.steps_open = false;
            cx.notify();
        });
        refresh_and_draw(cx);
        assert!(cx.debug_bounds("gh-job-step-breadcrumb").is_some());

        // Prev / Next error navigation steps through errors and selects the line.
        view.update_in(cx, |view, _, cx| {
            view.go_to_error(true, cx);
            assert_eq!(view.selected_line, Some(0));
            view.go_to_error(true, cx);
            assert_eq!(view.selected_line, Some(1));
            view.go_to_error(false, cx);
            assert_eq!(view.selected_line, Some(0));
        });

        // Toggle wrap runs off-thread and renders wrapped rows cleanly.
        view.update_in(cx, |view, _, cx| view.toggle_wrap(cx));
        cx.run_until_parked();
        refresh_and_draw(cx);
        view.read_with(cx, |view, _| {
            assert!(view.wrap);
            assert!(view.wrapped.is_some());
        });
    }

    #[gpui::test]
    fn keys_scroll_the_focused_log_and_slash_searches(cx: &mut TestAppContext) {
        let text = (0..500)
            .map(|n| format!("line {n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let (view, cx) = open_log(cx, &text);
        refresh_and_draw(cx);
        let offset = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                f32::from(view.scroll.0.borrow().base_handle.offset().y)
            })
        };
        let (row, viewport) = view.update_in(cx, |view, window, cx| {
            window.focus(&view.focus, cx);
            let row = RowMetrics::new(UiScale::current(cx), 0, false).height;
            (row, view.viewport_height())
        });
        assert!(viewport > px(0.0));
        let row_px = f32::from(row);
        cx.simulate_keystrokes("j j down");
        assert_eq!(offset(cx), -3.0 * row_px);
        cx.simulate_keystrokes("k up");
        assert_eq!(offset(cx), -row_px);
        cx.simulate_keystrokes("pagedown");
        let page = page_rows(viewport, row) as f32;
        assert_eq!(offset(cx), -(1.0 + page) * row_px);
        cx.simulate_keystrokes("pageup");
        assert_eq!(offset(cx), -row_px);
        cx.simulate_keystrokes("shift-g");
        refresh_and_draw(cx);
        let bottom = 500.0 * row_px - f32::from(viewport);
        assert!(
            (offset(cx) + bottom).abs() < 1.0,
            "{} vs {bottom}",
            offset(cx)
        );
        cx.simulate_keystrokes("g");
        refresh_and_draw(cx);
        assert_eq!(offset(cx), 0.0);
        cx.simulate_keystrokes("end");
        refresh_and_draw(cx);
        assert!((offset(cx) + bottom).abs() < 1.0);
        cx.simulate_keystrokes("home");
        refresh_and_draw(cx);
        assert_eq!(offset(cx), 0.0);

        cx.simulate_keystrokes("/");
        let searching = view.update_in(cx, |view, window, cx| {
            view.search.read(cx).focus_handle().is_focused(window)
        });
        assert!(searching, "/ focuses the search field");
        cx.simulate_keystrokes("j");
        assert_eq!(offset(cx), 0.0);
    }

    #[gpui::test]
    fn panels_give_way_so_the_log_stays_usable_on_short_windows(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(JobLogView::new);
        let height = px(560.0);
        cx.simulate_resize(size(px(1280.0), height));
        let steps = (1..=30).map(|n| step(n, Some("success"), None)).collect();
        let annotations = (0..100)
            .map(|n| JobAnnotation {
                path: "src/lib.rs".into(),
                start_line: n,
                end_line: n,
                annotation_level: "warning".into(),
                message: format!("lint {n}"),
                title: None,
                raw_details: None,
            })
            .collect();
        view.update_in(cx, |view, _, cx| {
            view.set_job(job("completed", Some("success"), steps), false, cx);
            view.set_annotations(annotations, cx);
            view.set_logs(log_result("one\ntwo\nthree"), cx);
        });
        cx.run_until_parked();
        refresh_and_draw(cx);
        let pane = cx
            .debug_bounds("gh-job-log-pane")
            .expect("the log pane is drawn");
        let least = view.update_in(cx, |_, _, cx| UiScale::current(cx).px(LOG_MIN_HEIGHT));
        assert!(pane.size.height >= least - px(0.5), "{pane:?}");
        assert!(pane.bottom() <= height + px(0.5), "{pane:?}");
        cx.simulate_resize(size(px(1280.0), px(1400.0)));
        refresh_and_draw(cx);
        let tall = cx
            .debug_bounds("gh-job-log-pane")
            .expect("the log pane is drawn");
        assert!(tall.size.height > pane.size.height + px(500.0), "{tall:?}");
    }

    #[gpui::test]
    fn deferred_scroll_lands_after_async_wrap_on_reveal_and_toggle(cx: &mut TestAppContext) {
        let mut lines = Vec::new();
        for i in 0..120 {
            lines.push(format!("prefix {i} {}", "a".repeat(160)));
        }
        lines.push("##[group]Hidden failures".to_string());
        for i in 0..10 {
            lines.push(format!("inside group {i} {}", "b".repeat(160)));
        }
        lines.push("::error::hidden boom inside folded group".to_string());
        lines.push("##[endgroup]".to_string());
        let error_line = 120 + 1 + 10;
        let text = lines.join("\n");

        let (view, cx) = open_log(cx, &text);
        cx.simulate_resize(size(px(560.0), px(400.0)));
        refresh_and_draw(cx);

        // 1. Scroll down in unwrapped mode, then toggle Wrap ON -> deferred anchor lands after async wrap.
        view.update_in(cx, |view, _, cx| {
            view.scroll.scroll_to_item(40, ScrollStrategy::Top);
            view.toggle_wrap(cx);
            assert!(view.wrap);
            assert!(
                view.pending_scroll.is_some(),
                "toggle_wrap(ON) must defer scroll target while async wrap is in flight"
            );
        });
        cx.run_until_parked();
        refresh_and_draw(cx);
        view.read_with(cx, |view, _| {
            assert!(view.wrapped.is_some());
            assert!(view.pending_scroll.is_none());
            assert_eq!(view.top_line(), 40);
        });

        // 2. While wrap == true, reveal() a line inside a folded group:
        //    recompute_visible clears stale `wrapped`, records pending_scroll, and lands on the
        //    wrapped visual row once async wrap completes.
        view.update_in(cx, |view, _, cx| {
            view.reveal(error_line, ScrollStrategy::Center, cx);
            assert!(
                view.wrapped.is_none(),
                "recompute_visible must clear stale wrapped rows immediately"
            );
            assert_eq!(
                view.pending_scroll,
                Some((error_line, ScrollStrategy::Center))
            );
        });
        cx.run_until_parked();
        refresh_and_draw(cx);
        let expected_row = view.read_with(cx, |view, _| {
            assert!(view.pending_scroll.is_none());
            let wrapped = view.active_wrapped_rows().expect("wrapped rows built");
            let row = visual_row_for_line(error_line, &view.visible, Some(wrapped))
                .expect("revealed line present in wrapped rows");
            let top = view.top_line();
            assert!(
                top > 40 && top <= error_line,
                "expected viewport to scroll near revealed error_line {error_line}, got top_line {top}"
            );
            row
        });
        assert!(
            expected_row > error_line,
            "wrapped lines expand visual row index"
        );
    }

    #[gpui::test]
    fn step_breadcrumb_navigation_skips_empty_skipped_and_out_of_scope_steps(
        cx: &mut TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(JobLogView::new);
        let s1 = WorkflowStep {
            name: "Setup".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            number: 1,
            started_at: Some("1970-01-01T00:00:00Z".into()),
            completed_at: Some("1970-01-01T00:00:02Z".into()),
        };
        let s2_skipped = WorkflowStep {
            name: "Skipped".into(),
            status: "completed".into(),
            conclusion: Some("skipped".into()),
            number: 2,
            started_at: None,
            completed_at: None,
        };
        let s3_info_only = WorkflowStep {
            name: "Build".into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            number: 3,
            started_at: Some("1970-01-01T00:00:03Z".into()),
            completed_at: Some("1970-01-01T00:00:05Z".into()),
        };
        let s4_failed = WorkflowStep {
            name: "Test".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            number: 4,
            started_at: Some("1970-01-01T00:00:06Z".into()),
            completed_at: Some("1970-01-01T00:00:08Z".into()),
        };
        let text = "\
1970-01-01T00:00:01Z ::warning::setup warn
1970-01-01T00:00:04Z compiling cleanly
1970-01-01T00:00:07Z ::error::test failed";

        view.update_in(cx, |view, _, cx| {
            view.set_job(
                job(
                    "completed",
                    Some("failure"),
                    vec![s1, s2_skipped, s3_info_only, s4_failed],
                ),
                false,
                cx,
            );
            view.set_logs(log_result(text), cx);
        });
        cx.run_until_parked();
        refresh_and_draw(cx);

        // Start at step 1; Next skips empty/skipped step 2 and lands on step 3.
        view.update_in(cx, |view, _, cx| {
            view.scroll.scroll_to_item(0, ScrollStrategy::Top);
            assert_eq!(view.active_step().map(|s| s.number), Some(1));
            view.step_breadcrumb_navigate(1, cx);
            assert_eq!(view.active_step().map(|s| s.number), Some(3));
            // Prev skips step 2 again and returns to step 1.
            view.step_breadcrumb_navigate(-1, cx);
            assert_eq!(view.active_step().map(|s| s.number), Some(1));
        });

        // Under problems_only, step 3 has no errors/warnings -> Next skips BOTH step 2 and step 3 to land on step 4!
        view.update_in(cx, |view, _, cx| {
            view.toggle_problems(cx);
            assert_eq!(view.active_step().map(|s| s.number), Some(1));
            view.step_breadcrumb_navigate(1, cx);
            assert_eq!(view.active_step().map(|s| s.number), Some(4));
            view.step_breadcrumb_navigate(-1, cx);
            assert_eq!(view.active_step().map(|s| s.number), Some(1));
        });
    }

    #[test]
    fn quick_copy_right_inset_stays_pinned_to_visible_viewport_in_unwrapped_mode() {
        let margin = px(6.0);
        // Wrapped mode uses margin directly.
        assert_eq!(
            quick_copy_right_inset(None, px(800.0), px(0.0), margin),
            margin
        );
        // Unwrapped row wider than viewport: button right edge = 4000 - inset = 794 (inside 800px viewport).
        let inset_at_zero = quick_copy_right_inset(Some(px(4000.0)), px(800.0), px(0.0), margin);
        assert_eq!(px(4000.0) - inset_at_zero, px(794.0));
        // Scrolled right by 500px: button right edge in row coords = 1294 -> screen x = 794.
        let inset_scrolled =
            quick_copy_right_inset(Some(px(4000.0)), px(800.0), px(-500.0), margin);
        assert_eq!(px(4000.0) - inset_scrolled - px(500.0), px(794.0));
        // Narrow unwrapped row fits in viewport: stays at margin.
        assert_eq!(
            quick_copy_right_inset(Some(px(400.0)), px(800.0), px(0.0), margin),
            margin
        );
    }

    #[test]
    fn scrollbar_markers_filter_visible_before_subsampling_large_error_sets() {
        // 1,200 total errors across the full log (>= 512), but only 1 error is inside
        // the filtered `visible` slice (at odd index 1001 which `step_by(2)` over the full
        // error_lines list would skip).
        let visible = vec![1000, 1001, 1002];
        // Make only line 1001 an error in visible:
        let filtered_errors: Vec<usize> = (0..1200).filter(|&i| i != 1000 && i != 1002).collect();
        let markers =
            build_scrollbar_markers(visible.len(), &visible, None, &filtered_errors, &[], &[]);
        assert_eq!(
            markers.len(),
            1,
            "filtered step error marker must not be dropped by full-log subsampling"
        );
        assert_eq!(
            markers[0].kind,
            gitcomet_ui_kit::ScrollbarMarkerKind::Remove
        );
    }
}
