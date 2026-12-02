//! Virtualized job step list, ANSI/grouped log viewer, and annotations panel.
//!
//! [`JobLogView`] inspects one workflow job: a header with its state, timing,
//! runner and actions; the check run's annotations; the job's steps, each a
//! filter over the log; and the log itself. The log is parsed off the main
//! thread and drawn as a virtualized list, so a 100,000-line log scrolls at
//! display rate, and search runs off the main thread over the lines in scope
//! whatever is folded. With the view focused, Up/Down or k/j scroll a row,
//! Page Up/Down a screen, Home/g and End/G to either end, and `/` searches.

use super::api::{JobAnnotation, JobLogResult, WorkflowJob, WorkflowStep};
use super::logs::{
    AnsiColor, AnsiStyle, LogAnnotationKind, ParsedJobLog, ParsedLogLine, StepWindow, StyledSpan,
};
use super::style::{self, ActionState, FlowPalette};
use crate::search_list::Step;
use crate::ui::{self, Load};
use crate::util::parse_timestamp;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::clipboard::{self, CopySource};
use gitcomet_ui_kit::components::{
    Button, ButtonSlot, InteractiveRowExt, InteractiveRowState, InteractiveRowStyle, TextInput,
    TextInputOptions, control_height,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, Context, Div, Entity, EventEmitter, FocusHandle, FontStyle, FontWeight,
    HighlightStyle, Hsla, KeyDownEvent, Keystroke, ListHorizontalSizingBehavior, MouseButton,
    Pixels, Rgba, ScrollHandle, ScrollStrategy, SharedString, Stateful, StyledText, Subscription,
    Task, UnderlineStyle, UniformListScrollHandle, Window, div, point, px, uniform_list,
};
use gitcomet_ui_kit::theme::{AppTheme, WCAG_AA_TEXT, composite_over, readable_on, with_alpha};
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::{Scrollbar, ScrollbarAxis};
use lru::LruCache;
use rustc_hash::FxHashMap;
use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ICON_CHEVRON_RIGHT: &str = "icons/chevron_right.svg";
const ICON_CHEVRON_DOWN: &str = "icons/chevron_down.svg";
const ICON_RERUN: &str = "icons/refresh.svg";
const ICON_EXTERNAL: &str = "icons/open_external.svg";
const ICON_COPY: &str = "icons/copy.svg";
const ICON_PREV: &str = "icons/arrow_up.svg";
const ICON_NEXT: &str = "icons/arrow_down.svg";
const ICON_CLEAR: &str = "icons/generic_close.svg";
const ICON_ERROR: &str = "icons/circle_alert.svg";
const ICON_WARNING: &str = "icons/warning.svg";
const ICON_CLOCK: &str = "icons/history.svg";
const ICON_GROUPS: &str = "icons/list_tree.svg";
const ICON_RUNNER: &str = "icons/terminal.svg";

/// Bytes of a line that are drawn. The rest is still searched and copied, but
/// never shaped, so a minified megabyte on one line cannot stall a frame.
const MAX_DRAWN_BYTES: usize = 3_000;
/// Rows the steps and annotations panels show before they scroll, half a
/// row more showing that they do. Kept compact (about 170 and 150 design
/// pixels) so the log keeps the height; a short window shrinks them first.
const STEPS_MAX_ROWS: f32 = 6.5;
const ANNOTATIONS_MAX_ROWS: f32 = 3.5;
/// Panel row heights in design pixels.
const STEP_ROW_HEIGHT: f32 = 26.0;
const ANNOTATION_ROW_HEIGHT: f32 = 44.0;
/// The log pane's least height in design pixels, however much stacks above.
const LOG_MIN_HEIGHT: f32 = 160.0;
/// A monospace glyph's advance as a fraction of the font size (Lilex's is
/// 0.6, so this errs wide); line-number and timestamp columns and the
/// horizontal scroll width are sized from it.
const MONO_ADVANCE: f32 = 0.62;
/// Distinct ANSI colours kept lifted before the cache starts over.
const MAX_CACHED_COLORS: usize = 4_096;
/// Styled rows kept for repaints: several screens of the tallest window.
const CACHED_ROWS: NonZeroUsize = NonZeroUsize::new(1_024).unwrap();
/// Rows Page Up/Down move before the log has been laid out once.
const PAGE_ROWS: isize = 20;

/// What [`JobLogView`] asks its host to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobLogEvent {
    /// Re-run this job (by id) on GitHub.
    RerunJob(u64),
    /// Open this GitHub page in the browser.
    OpenUrl(String),
    /// The log went to the clipboard; worth a toast.
    CopyNotice(SharedString),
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
        text: Arc<String>,
        truncated: bool,
    },
    Ready {
        text: Arc<String>,
        /// Shared with searches running off the main thread.
        log: Arc<ParsedLog>,
        truncated: bool,
    },
}

impl LogState {
    fn text(&self) -> Option<(Arc<String>, bool)> {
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

/// Monospace cells `text` takes: two for East Asian wide characters and
/// emoji, four for a tab, one for the rest. Erring wide only adds scroll
/// room; erring narrow would cut the widest row's end off.
fn cells(text: &str) -> usize {
    if text.is_ascii() && !text.contains('\t') {
        return text.len();
    }
    text.chars()
        .map(|c| match c as u32 {
            0x09 => 4,
            0x1100..=0x115F
            | 0x2600..=0x27BF
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE4F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1FAFF
            | 0x20000..=0x3FFFD => 2,
            _ => 1,
        })
        .sum()
}

/// A case-insensitive search query. An ASCII query compares bytes, ignoring
/// ASCII case; any other folds both sides to Unicode lowercase a character
/// at a time, so "échec" finds "Échec" and the spans drawn are exactly the
/// hits counted.
#[derive(Debug, PartialEq, Eq)]
struct Matcher {
    /// The query, folded unless `ascii`.
    needle: String,
    ascii: bool,
}

impl Matcher {
    fn new(query: &str) -> Option<Self> {
        if query.is_empty() {
            return None;
        }
        let ascii = query.is_ascii();
        let needle = if ascii {
            query.to_owned()
        } else {
            fold_case(query)
        };
        Some(Self { needle, ascii })
    }

    /// The lines of `scope` holding a match, ascending.
    fn find(&self, log: &ParsedJobLog, scope: &[usize]) -> Vec<usize> {
        let mut folded = String::new();
        scope
            .iter()
            .copied()
            .filter(|&index| {
                log.lines
                    .get(index)
                    .is_some_and(|line| self.is_match(&line.plain, &mut folded))
            })
            .collect()
    }

    /// Whether `haystack` holds a match; `scratch` is reused across lines.
    fn is_match(&self, haystack: &str, scratch: &mut String) -> bool {
        if self.ascii {
            return find_ascii(haystack.as_bytes(), self.needle.as_bytes(), 0).is_some();
        }
        // ASCII folds to ASCII, which never holds a non-ASCII needle.
        if haystack.is_ascii() && !self.needle.is_ascii() {
            return false;
        }
        scratch.clear();
        scratch.extend(haystack.chars().flat_map(fold_char));
        scratch.contains(self.needle.as_str())
    }

    /// Byte ranges of `haystack` that match, left to right and disjoint, on
    /// character boundaries of `haystack` itself.
    fn ranges(&self, haystack: &str) -> Vec<Range<usize>> {
        if self.ascii {
            let (bytes, needle) = (haystack.as_bytes(), self.needle.as_bytes());
            let mut ranges = Vec::new();
            let mut from = 0;
            while let Some(start) = find_ascii(bytes, needle, from) {
                ranges.push(start..start + needle.len());
                from = start + needle.len();
            }
            return ranges;
        }
        if haystack.is_ascii() && !self.needle.is_ascii() {
            return Vec::new();
        }
        // Where each character's fold starts in `folded`, with the bytes it
        // came from: a match maps back to the characters it touches.
        let mut folded = String::with_capacity(haystack.len());
        let mut marks: Vec<(usize, Range<usize>)> = Vec::with_capacity(haystack.len());
        for (start, ch) in haystack.char_indices() {
            marks.push((folded.len(), start..start + ch.len_utf8()));
            folded.extend(fold_char(ch));
        }
        let mut ranges: Vec<Range<usize>> = Vec::new();
        for (at, found) in folded.match_indices(self.needle.as_str()) {
            let first = marks.partition_point(|(mark, _)| *mark <= at) - 1;
            let last = marks.partition_point(|(mark, _)| *mark < at + found.len()) - 1;
            let range = marks[first].1.start..marks[last].1.end;
            // Two matches inside one character's longer fold share it.
            match ranges.last_mut() {
                Some(previous) if range.start < previous.end => {
                    previous.end = previous.end.max(range.end);
                }
                _ => ranges.push(range),
            }
        }
        ranges
    }
}

/// `text` folded for search, a character at a time, the same on both sides
/// (`str::to_lowercase` would fold a word-final capital sigma apart).
fn fold_case(text: &str) -> String {
    text.chars().flat_map(fold_char).collect()
}

/// A character in Unicode lowercase, with final sigma as plain sigma, as
/// Unicode case folding has it.
fn fold_char(ch: char) -> impl Iterator<Item = char> {
    ch.to_lowercase()
        .map(|ch| if ch == '\u{3c2}' { '\u{3c3}' } else { ch })
}

/// What a search shows once its matches arrive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reveal {
    /// Leave the view where it is.
    Nothing,
    /// Scroll to the current match.
    Match,
    /// Scroll to the current match, or with none to the failure.
    MatchOrFailure,
}

/// A drawn row's text and styling, kept so repaints restyle nothing.
struct CachedRow {
    text: SharedString,
    highlights: Vec<(Range<usize>, HighlightStyle)>,
    number: SharedString,
    timestamp: Option<SharedString>,
    elided: Option<SharedString>,
    /// Styled as the current match.
    active: bool,
}

impl CachedRow {
    fn new(
        line: &ParsedLogLine,
        matcher: Option<&Matcher>,
        active: bool,
        ink: &mut LogInk,
    ) -> Self {
        let drawn = line.plain.floor_char_boundary(MAX_DRAWN_BYTES);
        let text = &line.plain[..drawn];
        let ranges = matcher
            .map(|matcher| matcher.ranges(text))
            .unwrap_or_default();
        let base = ink.line_color(line.annotation);
        let match_style = ink.match_style(active);
        let highlights = line_highlights(
            &line.spans,
            drawn,
            &ranges,
            |style| ink.highlight(style, base),
            match_style,
        );
        let elided = line.plain.len() - drawn;
        Self {
            text: text.to_owned().into(),
            highlights,
            number: (line.index + 1).to_string().into(),
            timestamp: line.timestamp.clone().map(SharedString::from),
            elided: (elided > 0).then(|| format!("… {elided} more bytes").into()),
            active,
        }
    }
}

/// What a key pressed on the log (not in a field) asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LogKey {
    Scroll(Step),
    Search,
}

/// The log's keys: Up/k, Down/j, Page Up/Down, Home/g, End/G and `/`.
fn log_key(keystroke: &Keystroke) -> Option<LogKey> {
    let modifiers = keystroke.modifiers;
    if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
        return None;
    }
    let typed = keystroke.key_char.as_deref();
    // Some layouts type `/` with Shift.
    if keystroke.key == "/" || typed == Some("/") {
        return Some(LogKey::Search);
    }
    if typed == Some("G") || (modifiers.shift && keystroke.key == "g") {
        return Some(LogKey::Scroll(Step::Last));
    }
    if modifiers.shift {
        return None;
    }
    Some(LogKey::Scroll(match keystroke.key.as_str() {
        "up" | "k" => Step::By(-1),
        "down" | "j" => Step::By(1),
        "pageup" => Step::Page(-1),
        "pagedown" => Step::Page(1),
        "home" | "g" => Step::First,
        "end" => Step::Last,
        _ => return None,
    }))
}

/// Rows a page moves: a screenful less one kept for context.
fn page_rows(viewport: Pixels, row: Pixels) -> isize {
    if viewport <= px(0.0) || row <= px(0.0) {
        return PAGE_ROWS;
    }
    ((viewport / row).floor() as isize - 1).max(1)
}

/// The vertical scroll offset `by` further down from `offset`, within the
/// `max` a list scrolls (offsets run negative as a list scrolls down).
fn scrolled(offset: Pixels, by: Pixels, max: Pixels) -> Pixels {
    (offset - by).clamp(-max.max(px(0.0)), px(0.0))
}

/// How bad an annotation is, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Failure,
    Warning,
    Notice,
}

impl Level {
    fn of(annotation: &JobAnnotation) -> Self {
        let level = annotation.annotation_level.trim();
        if level.eq_ignore_ascii_case("failure") {
            Self::Failure
        } else if level.eq_ignore_ascii_case("warning") {
            Self::Warning
        } else {
            Self::Notice
        }
    }

    fn look(self, theme: AppTheme, palette: &FlowPalette) -> (&'static str, Rgba, &'static str) {
        match self {
            Self::Failure => (ICON_ERROR, palette.log_error_border, "Error"),
            Self::Warning => (ICON_WARNING, palette.log_warning_border, "Warning"),
            Self::Notice => (
                ui::ICON_COMMENT,
                theme.colors.status.info.foreground,
                "Notice",
            ),
        }
    }
}

/// Inspects one workflow job: its steps, annotations and log.
pub struct JobLogView {
    job: Option<WorkflowJob>,
    windows: Vec<StepWindow>,
    rerunning: bool,
    logs: LogState,
    annotations: Vec<JobAnnotation>,
    annotations_open: bool,
    steps_open: bool,
    /// Folded `##[group]`s; every group starts folded, as on GitHub.
    collapsed: HashSet<usize>,
    groups_folded_once: bool,
    step_filter: Option<u64>,
    problems_only: bool,
    timestamps: bool,
    /// The lines a step and the problem filter keep, folded or not: what
    /// search looks through and what Copy copies. Rebuilt only when the
    /// log, the step or the filter changes, never per keystroke.
    scope: Arc<Vec<usize>>,
    /// Line indices of the rows drawn, ascending.
    visible: Vec<usize>,
    /// Monospace cells of the widest row drawn, which sizes horizontal
    /// scrolling without that row being laid out to measure it.
    widest_cells: u16,
    search: Entity<TextInput>,
    query: String,
    /// What `matches` were found with. Rows highlight with it, so they
    /// agree with the counter while a newer search is still running.
    matcher: Option<Arc<Matcher>>,
    /// Line indices in scope that match, ascending; folding never hides a
    /// match, it unfolds when the match becomes current.
    matches: Vec<usize>,
    active_match: Option<usize>,
    search_generation: u64,
    _search: Option<Task<()>>,
    /// Drawn rows' text and highlights by line index, so a repaint (a
    /// spinner ticks at 30 fps) styles no row again. Cleared when the log,
    /// the matches or the theme change.
    rows: LruCache<usize, CachedRow>,
    scroll: UniformListScrollHandle,
    steps_scroll: ScrollHandle,
    annotations_scroll: UniformListScrollHandle,
    focus: FocusHandle,
    ink: Option<LogInk>,
    parse_generation: u64,
    _parse: Option<Task<()>>,
    /// Out of sight: live durations stop ticking.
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
        // A single-line field ignores Shift+Enter; take it before key
        // bindings do, as the field itself takes Ctrl+Enter.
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
            annotations_open: true,
            steps_open: true,
            collapsed: HashSet::new(),
            groups_folded_once: false,
            step_filter: None,
            problems_only: false,
            timestamps: false,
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

    /// Shows `job`. Another job starts afresh (logs and annotations follow
    /// with their own setters); the same job keeps its filters, search and
    /// folds while its steps update.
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
        // Step times place lines in steps, so a log parsed under other times
        // is parsed again.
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

    /// The job's log. A reload keeps the log on screen until the new one is
    /// ready, and the same text again changes nothing.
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
                } if **shown == text => *was = truncated,
                _ => self.parse(Arc::new(text), truncated, cx),
            },
        }
        cx.notify();
    }

    /// The check run's annotations, shown worst first.
    pub fn set_annotations(&mut self, mut annotations: Vec<JobAnnotation>, cx: &mut Context<Self>) {
        annotations.sort_by_key(Level::of);
        self.annotations = annotations;
        cx.notify();
    }

    pub fn job_id(&self) -> Option<u64> {
        self.job.as_ref().map(|job| job.id)
    }

    /// Stops the live duration ticker while the view is out of sight; back
    /// in sight, a running job's times tick again straight away.
    pub fn set_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) {
        self.suspended = suspended;
        if suspended {
            self.ticker = None;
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
        self.collapsed.clear();
        self.groups_folded_once = false;
        self.step_filter = None;
        self.problems_only = false;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    fn set_log_state(&mut self, state: LogState) {
        // A parse or search still running belongs to the log being replaced.
        self.parse_generation += 1;
        self._parse = None;
        self.cancel_search();
        self.logs = state;
        self.scope = Arc::default();
        self.visible.clear();
        self.widest_cells = 0;
        self.matcher = None;
        self.matches.clear();
        self.active_match = None;
        self.rows.clear();
    }

    fn parse(&mut self, text: Arc<String>, truncated: bool, cx: &mut Context<Self>) {
        self.set_log_state(LogState::Parsing {
            text: text.clone(),
            truncated,
        });
        let generation = self.parse_generation;
        let windows = self.windows.clone();
        self._parse = Some(cx.spawn(async move |this, cx| {
            let source = text.clone();
            let log = cx
                .background_executor()
                .spawn(async move { Arc::new(ParsedLog::new(&source, &windows)) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.parse_generation == generation {
                    this.show_parsed(text, log, cx);
                }
            });
        }));
    }

    fn show_parsed(&mut self, text: Arc<String>, log: Arc<ParsedLog>, cx: &mut Context<Self>) {
        let truncated = matches!(
            self.logs,
            LogState::Parsing {
                truncated: true,
                ..
            }
        );
        let first = !self.groups_folded_once;
        if first {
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
        self.recompute_visible();
        // A failed job opens where it failed, unless a search takes the view.
        let reveal = if first {
            Reveal::MatchOrFailure
        } else {
            Reveal::Match
        };
        self.refresh_matches(0, reveal, cx);
        cx.notify();
    }

    fn job_state(&self) -> Option<ActionState> {
        self.job
            .as_ref()
            .map(|job| ActionState::from_api(&job.status, job.conclusion.as_deref()))
    }

    /// Ticks once a second while the job runs in sight, so elapsed times
    /// stay live.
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

    fn recompute_visible(&mut self) {
        let LogState::Ready { log, .. } = &self.logs else {
            self.visible.clear();
            self.widest_cells = 0;
            return;
        };
        self.visible = log
            .log
            .visible_lines(&self.collapsed, self.step_filter, self.problems_only);
        self.widest_cells = widest_cells(&self.visible, &log.widths);
    }

    /// Rebuilds [`Self::scope`] for the log, step and filter now shown.
    fn rescope_lines(&mut self) {
        self.scope = Arc::new(match &self.logs {
            LogState::Ready { log, .. } => {
                log.log
                    .visible_lines(&HashSet::new(), self.step_filter, self.problems_only)
            }
            _ => Vec::new(),
        });
    }

    /// Drops a search still running: its matches would be stale.
    fn cancel_search(&mut self) {
        self.search_generation += 1;
        self._search = None;
    }

    /// Finds the query in scope off the main thread. Once found, the first
    /// match at or below `from` (a line index) is current and `reveal` says
    /// what to show; until then the last search's matches stay up.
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
        match reveal {
            Reveal::Nothing => {}
            Reveal::MatchOrFailure if self.active_match.is_none() => {
                self.jump_to_failure(false, cx);
            }
            Reveal::Match | Reveal::MatchOrFailure => self.reveal_active_match(),
        }
    }

    /// Unfolds the groups around the current match and scrolls it into view.
    fn reveal_active_match(&mut self) {
        let Some(line) = self
            .active_match
            .and_then(|index| self.matches.get(index).copied())
        else {
            return;
        };
        self.reveal(line, ScrollStrategy::Center);
    }

    fn reveal(&mut self, line: usize, strategy: ScrollStrategy) {
        let unfolded = match &self.logs {
            LogState::Ready { log, .. } => reveal_line(&mut self.collapsed, &log.log, line),
            _ => false,
        };
        if unfolded {
            self.recompute_visible();
        }
        if let Ok(position) = self.visible.binary_search(&line) {
            self.scroll.scroll_to_item(position, strategy);
        }
    }

    /// The line at the top of the view: where a pending scroll is headed, or
    /// the row the last layout's offset reaches.
    fn top_line(&self) -> usize {
        let state = self.scroll.0.borrow();
        let position = match (&state.deferred_scroll_to_item, state.last_item_size) {
            (Some(deferred), _) => deferred.item_index,
            (None, Some(size)) if !self.visible.is_empty() && size.contents.height > px(0.0) => {
                let row = size.contents.height / self.visible.len() as f32;
                (-state.base_handle.offset().y / row).floor().max(0.0) as usize
            }
            _ => 0,
        };
        self.visible
            .get(position)
            .or(self.visible.last())
            .copied()
            .unwrap_or(0)
    }

    fn search_event(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (enter, escape) = self.search.update(cx, |input, _| {
            let keys = (input.take_enter_pressed(), input.take_escape_pressed());
            input.clear_transient_key_presses();
            keys
        });
        // The field also notifies for caret blinks and selection moves.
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
        self.reveal_active_match();
        cx.notify();
    }

    /// Filters the log to step `number`, or back to every step when it is
    /// the step already shown.
    fn select_step(&mut self, number: u64, cx: &mut Context<Self>) {
        self.step_filter = (self.step_filter != Some(number)).then_some(number);
        self.rescope(cx);
    }

    fn toggle_problems(&mut self, cx: &mut Context<Self>) {
        self.problems_only = !self.problems_only;
        self.rescope(cx);
    }

    fn rescope(&mut self, cx: &mut Context<Self>) {
        self.rescope_lines();
        self.recompute_visible();
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        let from = self.visible.first().copied().unwrap_or(0);
        self.refresh_matches(from, Reveal::Match, cx);
        cx.notify();
    }

    fn toggle_group(&mut self, id: usize, cx: &mut Context<Self>) {
        toggle_group(&mut self.collapsed, id);
        self.recompute_visible();
        cx.notify();
    }

    /// Unfolds every group, or folds them all when none is folded, keeping
    /// the line at the top of the view in place.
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
        self.recompute_visible();
        let position = self.visible.partition_point(|&line| line <= anchor);
        self.scroll
            .scroll_to_item(position.saturating_sub(1), ScrollStrategy::Top);
        cx.notify();
    }

    /// Shows the failure: the first failed step's first error, or its last
    /// line, where runners print why it stopped. With `filter`, the log is
    /// narrowed to that step too.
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
            self.recompute_visible();
            // The search follows the new scope without taking the view.
            self.refresh_matches(target.unwrap_or(0), Reveal::Nothing, cx);
        }
        if let Some(line) = target {
            self.reveal(line, ScrollStrategy::Center);
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        // Keys typed in the search field or on a focused step row are theirs.
        if !self.focus.is_focused(window) || !matches!(self.logs, LogState::Ready { .. }) {
            return;
        }
        match log_key(&event.keystroke) {
            Some(LogKey::Search) => {
                let field = self.search.read(cx).focus_handle();
                window.defer(cx, move |window, cx| window.focus(&field, cx));
            }
            Some(LogKey::Scroll(step)) if !self.visible.is_empty() => {
                let row = RowMetrics::new(UiScale::current(cx), 0, false).height;
                self.scroll_log(step, row);
                cx.notify();
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Scrolls the log a row or a page of `row`-high rows, or to an end.
    fn scroll_log(&self, step: Step, row: Pixels) {
        let last = self.visible.len().saturating_sub(1);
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
        let max = row * self.visible.len() as f32 - self.viewport_height();
        let offset = state.base_handle.offset();
        let y = scrolled(offset.y, row * rows as f32, max);
        state.base_handle.set_offset(point(offset.x, y));
    }

    /// The log list's height at its last layout, or zero before one.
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = gitcomet_ui_kit::theme::AppTheme::current(cx);
        let scale = UiScale::current(cx);
        if self.ink.as_ref().is_none_or(|ink| ink.theme != theme) {
            self.ink = Some(LogInk::new(theme));
            self.rows.clear();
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
        // A running job's log is explained by its banner instead.
        let has_log = match self.logs {
            LogState::Parsing { .. } | LogState::Ready { .. } => true,
            LogState::Loading => !state.is_active(),
            _ => false,
        };
        let header = self.header(theme, scale, cx);
        let annotations = self.annotations_strip(theme, scale, cx);
        let notice = self.log_notice(state, theme, scale, cx);
        let steps = self.steps_panel(!has_log, theme, scale, cx);
        let toolbar = self.toolbar(theme, scale, cx);
        let pane = has_log.then(|| self.log_pane(theme, scale, cx));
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
                ui::pill(theme, scale, duration, quiet).font_family(UI_MONOSPACE_FONT_FAMILY)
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
            cx.notify();
        }))
        .children(pills);
        // A lint job can annotate hundreds of lines: only the rows in view
        // are built.
        let body = open.then(|| {
            let count = self.annotations.len();
            let list = uniform_list(
                "gh-job-annotations-list",
                count,
                cx.processor(Self::render_annotations),
            )
            .size_full()
            .track_scroll(&self.annotations_scroll);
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
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = AppTheme::current(cx);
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
        let panel = if fill && open {
            div().flex().flex_col().flex_1().min_h(px(0.0))
        } else {
            panel(scale)
        };
        Some(
            panel
                .border_b_1()
                .border_color(theme.colors.stroke.subtle)
                .child(header)
                .children(body),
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
        // Without a log a step filters nothing, so it neither lights on hover
        // nor takes focus.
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
            // Focused, Enter or Space clicks it, and the row shows the ring.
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
                    .text_size(theme.ui_text(TypeScale::CAPTION))
                    .text_color(quiet)
                    .child(duration)
            }))
            .into_any_element()
    }

    /// Why there is no log, or what to know about the one shown.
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
                        .w(scale.px(300.0))
                        .min_w(scale.px(160.0))
                        .child(self.search.clone()),
                )
                .children(counter.map(|counter| {
                    div()
                        .flex_none()
                        .min_w(scale.px(64.0))
                        .font_family(UI_MONOSPACE_FONT_FAMILY)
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
                })
                .child(
                    Button::new("gh-job-log-timestamps", "Timestamps")
                        .selected(self.timestamps)
                        .start_slot(ui::icon(ICON_CLOCK, quiet, icon_size))
                        .on_click(theme, cx, |this, _, _, cx| {
                            this.timestamps = !this.timestamps;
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

    fn log_pane(&self, theme: AppTheme, scale: UiScale, cx: &mut Context<Self>) -> AnyElement {
        // Panels above give up their height first, so the log never folds
        // away; a click in it takes the keyboard for scrolling.
        let frame = div()
            .debug_selector(|| "gh-job-log-pane".into())
            .relative()
            .flex_1()
            .min_h(scale.px(LOG_MIN_HEIGHT))
            .mx_3()
            .mb_3()
            .rounded(px(theme.radii.panel))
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
                    .flex()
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
        if self.visible.is_empty() {
            let text = match (self.step_filter.is_some(), self.problems_only) {
                (true, true) => "No errors or warnings in this step.",
                (true, false) => "This step wrote nothing to the log.",
                (false, true) => "No errors or warnings in this log.",
                (false, false) if log.log.lines.is_empty() => "This log is empty.",
                (false, false) => "Every line is folded away.",
            };
            return frame.child(ui::empty(theme, text)).into_any_element();
        }
        let metrics = RowMetrics::new(scale, log.log.lines.len(), self.timestamps);
        // Every row is at least the widest row's estimated width, so the
        // list's measured first row sizes horizontal scrolling and the
        // widest row is never laid out (and shaped) just to measure it.
        let list = uniform_list(
            "gh-job-log-lines",
            self.visible.len(),
            cx.processor(Self::render_rows),
        )
        .size_full()
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.scroll);
        let vertical = Scrollbar::gutter(ScrollbarAxis::Vertical);
        let horizontal = Scrollbar::gutter(ScrollbarAxis::Horizontal);
        frame
            .font_family(UI_MONOSPACE_FONT_FAMILY)
            .text_size(metrics.font)
            .child(div().size_full().pr(vertical).pb(horizontal).child(list))
            .child(Scrollbar::new("gh-job-log-scrollbar", self.scroll.clone()).render(theme))
            .child(
                div()
                    .absolute()
                    .left_0()
                    .right(vertical)
                    .bottom_0()
                    .h(horizontal)
                    .child(
                        Scrollbar::horizontal("gh-job-log-hscrollbar", self.scroll.clone())
                            .render(theme),
                    ),
            )
            .into_any_element()
    }

    fn render_rows(
        &mut self,
        range: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = gitcomet_ui_kit::theme::AppTheme::current(cx);
        let scale = UiScale::current(cx);
        let (LogState::Ready { log, .. }, Some(ink)) = (&self.logs, self.ink.as_mut()) else {
            return Vec::new();
        };
        let metrics = RowMetrics::new(scale, log.log.lines.len(), self.timestamps);
        let width = metrics.row_width(self.widest_cells);
        let active = self
            .active_match
            .and_then(|index| self.matches.get(index).copied());
        let mut rows = Vec::with_capacity(range.len());
        for position in range {
            let Some(line) = self
                .visible
                .get(position)
                .and_then(|&index| log.log.lines.get(index))
            else {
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
            // Moving between matches restyles only the two rows involved.
            if styled.active != current {
                *styled = CachedRow::new(line, matcher, current, ink);
            }
            let row = LogRow {
                line,
                styled,
                position,
                folded: line
                    .group_header_id
                    .is_some_and(|id| self.collapsed.contains(&id)),
                timestamps: self.timestamps,
                width,
            };
            rows.push(row.render(ink, &metrics, theme, cx));
        }
        rows
    }
}

/// Geometry of a log row, from the log font.
struct RowMetrics {
    font: Pixels,
    height: Pixels,
    /// One monospace cell's advance.
    cell: f32,
    line_numbers: Pixels,
    timestamp: Pixels,
    /// One fold level, and the chevron slot every row keeps so text lines up
    /// under its group's title.
    indent: Pixels,
    accent: Pixels,
}

impl RowMetrics {
    fn new(scale: UiScale, lines: usize, timestamps: bool) -> Self {
        let font = scale.ui_text(TypeScale::CAPTION);
        let size = f32::from(font);
        let cell = size * MONO_ADVANCE;
        let cells = |count: usize| px((cell * count as f32).ceil());
        let digits = lines.max(1).ilog10() as usize + 1;
        Self {
            font,
            height: px((size * 1.6).round()),
            cell,
            line_numbers: cells(digits.max(3)) + scale.px(20.0),
            timestamp: if timestamps {
                cells("00:00:00.000".len()) + scale.px(12.0)
            } else {
                px(0.0)
            },
            indent: px((size * 1.25).round()),
            accent: scale.px(2.0),
        }
    }

    /// A row `cells` wide (its [`ParsedLog::widths`], which count the fold
    /// slot, label and elision): the gutters, then the cells, then the half
    /// slot and trailing padding the cells leave out.
    fn row_width(&self, cells: u16) -> Pixels {
        self.accent
            + self.line_numbers
            + self.timestamp
            + self.indent * 1.5
            + px((self.cell * f32::from(cells)).ceil())
    }
}

/// One line of the log, ready to draw.
struct LogRow<'a> {
    line: &'a ParsedLogLine,
    styled: &'a CachedRow,
    position: usize,
    folded: bool,
    timestamps: bool,
    /// The least width of every row: the widest row's.
    width: Pixels,
}

impl LogRow<'_> {
    fn render(
        self,
        ink: &mut LogInk,
        metrics: &RowMetrics,
        theme: AppTheme,
        cx: &mut Context<JobLogView>,
    ) -> AnyElement {
        let palette = ink.palette;
        let (line, styled) = (self.line, self.styled);
        let header = line.group_header_id;
        let (fill, accent) = match line.annotation {
            Some(LogAnnotationKind::Error) => {
                (Some(palette.log_error_bg), Some(palette.log_error_border))
            }
            Some(LogAnnotationKind::Warning) => (
                Some(palette.log_warning_bg),
                Some(palette.log_warning_border),
            ),
            _ if header.is_some() => (Some(palette.log_group_bg), None),
            _ => (None, None),
        };
        let text_color = ink.line_color(line.annotation);
        let text =
            StyledText::new(styled.text.clone()).with_highlights(styled.highlights.iter().cloned());
        let chevron = header.map(|_| {
            ui::icon(
                if self.folded {
                    ICON_CHEVRON_RIGHT
                } else {
                    ICON_CHEVRON_DOWN
                },
                palette.log_gutter_text,
                f32::from(metrics.font),
            )
        });
        let content = div()
            .h_full()
            .flex()
            .flex_none()
            .items_center()
            .child(
                div()
                    .w(metrics.accent)
                    .h_full()
                    .flex_none()
                    .when_some(accent, |bar, color| bar.bg(color)),
            )
            .child(
                div()
                    .w(metrics.line_numbers)
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr(metrics.indent * 0.5)
                    .bg(palette.log_gutter_bg)
                    .text_color(palette.log_gutter_text)
                    .child(styled.number.clone()),
            )
            .when(self.timestamps, |row| {
                row.child(
                    div()
                        .w(metrics.timestamp)
                        .flex_none()
                        .pl(metrics.indent * 0.5)
                        .text_color(palette.log_gutter_text)
                        .children(styled.timestamp.clone()),
                )
            })
            .child(
                div()
                    .w(metrics.indent * (line.group_depth as f32 + 1.0) + metrics.indent * 0.5)
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .children(chevron),
            )
            .children(line.annotation.and_then(annotation_label).map(|label| {
                div()
                    .flex_none()
                    .mr(metrics.indent * 0.5)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(label)
            }))
            .child(
                div()
                    .flex_none()
                    .pr(metrics.indent)
                    .when(header.is_some(), |text| {
                        text.font_weight(FontWeight::MEDIUM)
                    })
                    .child(text),
            )
            .children(styled.elided.clone().map(|elided| {
                div()
                    .flex_none()
                    .pr(metrics.indent)
                    .text_color(palette.log_gutter_text)
                    .child(elided)
            }));
        let row = div()
            .id(("gh-job-log-row", self.position))
            .h(metrics.height)
            .w_full()
            .min_w(self.width)
            .flex()
            .whitespace_nowrap()
            .text_color(text_color)
            .when_some(fill, |row, fill| row.bg(fill))
            .child(content);
        match header {
            Some(id) => row
                .cursor_pointer()
                .interactive_row(
                    InteractiveRowStyle::new(theme, palette.log_group_bg).flat(),
                    InteractiveRowState::default(),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_group(id, cx)))
                .into_any_element(),
            None => row.into_any_element(),
        }
    }
}

/// Theme-derived log colours, rebuilt when the theme changes. ANSI colours
/// are lifted to AA once each and kept, since rows repaint every frame.
struct LogInk {
    theme: AppTheme,
    palette: FlowPalette,
    text: Rgba,
    match_text: Rgba,
    active_match_text: Rgba,
    ansi: FxHashMap<u32, Rgba>,
}

impl LogInk {
    fn new(theme: AppTheme) -> Self {
        let palette = FlowPalette::for_theme(theme);
        let rows = [
            palette.log_bg,
            palette.log_group_bg,
            palette.log_error_bg,
            palette.log_warning_bg,
        ];
        let ink = theme.colors.editor.foreground;
        let text = rows
            .iter()
            .fold(ink, |color, row| readable_on(color, *row, WCAG_AA_TEXT));
        Self {
            theme,
            palette,
            text,
            match_text: readable_on(ink, palette.log_match_bg, WCAG_AA_TEXT),
            active_match_text: readable_on(ink, palette.log_active_match_bg, WCAG_AA_TEXT),
            ansi: FxHashMap::default(),
        }
    }

    fn color(&mut self, color: AnsiColor) -> Option<Rgba> {
        let key = match color {
            AnsiColor::Default => return None,
            AnsiColor::Named(index) => 1 << 24 | u32::from(index),
            AnsiColor::Indexed(index) => 2 << 24 | u32::from(index),
            AnsiColor::Rgb(r, g, b) => {
                3 << 24 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
            }
        };
        if let Some(found) = self.ansi.get(&key) {
            return Some(*found);
        }
        let theme = self.theme;
        let lifted = match color {
            AnsiColor::Named(index) => style::ansi_named_color(theme, index),
            AnsiColor::Indexed(index) => style::ansi_indexed_color(theme, index),
            AnsiColor::Rgb(r, g, b) => style::ansi_rgb_color(theme, r, g, b),
            AnsiColor::Default => return None,
        };
        if self.ansi.len() >= MAX_CACHED_COLORS {
            self.ansi.clear();
        }
        self.ansi.insert(key, lifted);
        Some(lifted)
    }

    /// A line's own ink: workflow commands read in their status hue, as on
    /// GitHub, and everything else in the editor's.
    fn line_color(&mut self, annotation: Option<LogAnnotationKind>) -> Rgba {
        let named = match annotation {
            Some(LogAnnotationKind::Error) => 1,
            Some(LogAnnotationKind::Warning) => 3,
            Some(LogAnnotationKind::Debug) => 5,
            Some(LogAnnotationKind::Notice) | None => return self.text,
        };
        self.color(AnsiColor::Named(named)).unwrap_or(self.text)
    }

    /// An ANSI style's ink and background wash. Over a wash, the tool's ink
    /// (or the row's `base` ink) is lifted again to read at AA on it.
    fn ansi_ink(&mut self, style: &AnsiStyle, base: Rgba) -> (Option<Rgba>, Option<Rgba>) {
        let wash = self
            .color(style.bg)
            .map(|color| composite_over(self.palette.log_bg, with_alpha(color, 0.3)));
        let ink = self.color(style.fg);
        let ink = match wash {
            Some(wash) => Some(readable_on(ink.unwrap_or(base), wash, WCAG_AA_TEXT)),
            None => ink,
        };
        (ink, wash)
    }

    /// The highlight for an ANSI style on a row inked `base`; `None` for
    /// plain text, which takes the row's colour.
    fn highlight(&mut self, style: &AnsiStyle, base: Rgba) -> Option<HighlightStyle> {
        if *style == AnsiStyle::default() {
            return None;
        }
        let (ink, wash) = self.ansi_ink(style, base);
        Some(HighlightStyle {
            color: ink.map(hsla),
            background_color: wash.map(hsla),
            font_weight: style.bold.then_some(FontWeight::BOLD),
            font_style: style.italic.then_some(FontStyle::Italic),
            underline: style.underline.then(|| UnderlineStyle {
                thickness: px(1.0),
                ..UnderlineStyle::default()
            }),
            fade_out: style.dim.then_some(0.35),
            ..HighlightStyle::default()
        })
    }

    /// Search matches in the theme's own high-contrast ink over the match
    /// fill, whatever colour the tool printed them in.
    fn match_style(&self, active: bool) -> HighlightStyle {
        let (text, fill) = if active {
            (self.active_match_text, self.palette.log_active_match_bg)
        } else {
            (self.match_text, self.palette.log_match_bg)
        };
        HighlightStyle {
            color: Some(hsla(text)),
            background_color: Some(hsla(fill)),
            ..HighlightStyle::default()
        }
    }
}

/// `color` as the HSL that text highlights take. This crate cannot name
/// `palette`'s conversion trait, so it converts as `palette` does between
/// sRGB and HSL in the same (gamma-encoded) space, hue in degrees.
fn hsla(color: Rgba) -> Hsla {
    let [red, green, blue] = [color.red, color.green, color.blue].map(|c| c.clamp(0.0, 1.0));
    let (max, min) = (red.max(green).max(blue), red.min(green).min(blue));
    let lightness = (max + min) / 2.0;
    let chroma = max - min;
    if chroma <= f32::EPSILON {
        return Hsla::new(0.0, 0.0, lightness, color.alpha);
    }
    let saturation = chroma / (1.0 - (2.0 * lightness - 1.0).abs());
    let hue = if max == red {
        ((green - blue) / chroma).rem_euclid(6.0)
    } else if max == green {
        (blue - red) / chroma + 2.0
    } else {
        (red - green) / chroma + 4.0
    };
    Hsla::new(hue * 60.0, saturation.min(1.0), lightness, color.alpha)
}

/// The word GitHub prints before a workflow command's message.
fn annotation_label(kind: LogAnnotationKind) -> Option<&'static str> {
    match kind {
        LogAnnotationKind::Error => Some("Error:"),
        LogAnnotationKind::Warning => Some("Warning:"),
        LogAnnotationKind::Notice => Some("Notice:"),
        LogAnnotationKind::Debug => None,
    }
}

/// A panel's title row's height: its tallest control with room around it.
fn panel_header_height(scale: UiScale) -> Pixels {
    control_height(scale) + scale.px(8.0)
}

/// A steps or annotations panel. Where the window is short it shrinks, down
/// to its title row, before the log pane gives up its least height.
fn panel(scale: UiScale) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_shrink_1()
        .min_h(panel_header_height(scale) + px(1.0))
        .overflow_hidden()
}

/// A panel's title row: a chevron that folds it and its name.
fn panel_header(
    id: &'static str,
    theme: AppTheme,
    scale: UiScale,
    open: bool,
    title: &'static str,
) -> Stateful<Div> {
    let quiet = theme.colors.foreground.secondary;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .px_3()
        .h(panel_header_height(scale))
        .cursor_pointer()
        .child(ui::icon(
            if open {
                ICON_CHEVRON_DOWN
            } else {
                ICON_CHEVRON_RIGHT
            },
            quiet,
            scale.scale_f32(12.0),
        ))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(quiet)
                .child(title),
        )
}

/// Rows in a list `height` tall that scrolls past it, and shrinks with its
/// panel on a short window.
fn capped_list(
    id: &'static str,
    scroll: &ScrollHandle,
    theme: AppTheme,
    height: Pixels,
    rows: Vec<AnyElement>,
) -> Div {
    div()
        .flex_shrink_1()
        .min_h(px(0.0))
        .h(height)
        .child(ui::scrollable(
            id,
            scroll,
            theme,
            div().flex().flex_col().children(rows),
        ))
}

fn annotation_row(
    index: usize,
    annotation: &JobAnnotation,
    theme: AppTheme,
    scale: UiScale,
    palette: &FlowPalette,
) -> AnyElement {
    let (glyph, color, label) = Level::of(annotation).look(theme, palette);
    let quiet = theme.colors.foreground.secondary;
    let title = annotation
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(label)
        .to_string();
    let message = annotation.message.trim().to_string();
    let location = if annotation.path.is_empty() {
        None
    } else {
        Some(format!("{}:{}", annotation.path, annotation.start_line))
    };
    div()
        .id(("gh-job-annotation", index))
        .relative()
        .w_full()
        .h(scale.px(ANNOTATION_ROW_HEIGHT))
        .flex()
        .flex_none()
        .flex_col()
        .justify_center()
        .gap_0p5()
        .pl(scale.px(14.0))
        .pr_3()
        .bg(composite_over(
            theme.colors.surface.canvas,
            with_alpha(color, if theme.is_dark { 0.07 } else { 0.05 }),
        ))
        .border_b_1()
        .border_color(theme.colors.stroke.subtle)
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(scale.px(2.0))
                .bg(color),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(ui::icon(glyph, color, scale.scale_f32(13.0)))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(div().flex_1())
                .children(location.map(|location| {
                    div()
                        .flex_none()
                        .max_w(scale.px(360.0))
                        .truncate()
                        .font_family(UI_MONOSPACE_FONT_FAMILY)
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(quiet)
                        .child(location)
                })),
        )
        .child(
            div()
                .pl(scale.px(21.0))
                .min_w_0()
                .truncate()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(quiet)
                .child(message.clone()),
        )
        .when(!message.is_empty(), |row| {
            row.gitcomet_tooltip(theme, message.into())
        })
        .into_any_element()
}

/// A runner label, as GitHub sets them.
fn chip(theme: AppTheme, text: String) -> Div {
    div()
        .flex_none()
        .px_1p5()
        .rounded(px(theme.radii.row))
        .border_1()
        .border_color(theme.colors.stroke.subtle)
        .bg(theme.colors.surface.input)
        .font_family(UI_MONOSPACE_FONT_FAMILY)
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .text_color(theme.colors.foreground.secondary)
        .child(text)
}

/// A calm tinted strip: what to know, and what to do about it.
fn banner(
    theme: AppTheme,
    tone: Rgba,
    glyph: AnyElement,
    text: SharedString,
    action: Option<Stateful<Div>>,
) -> Div {
    let (fill, edge) = if theme.is_dark {
        (0.1, 0.35)
    } else {
        (0.07, 0.3)
    };
    div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap_2()
        .mx_3()
        .mt_2()
        .mb_1()
        .px_3()
        .py_2()
        .rounded(px(theme.radii.panel))
        .border_1()
        .border_color(with_alpha(tone, edge))
        .bg(composite_over(
            theme.colors.surface.canvas,
            with_alpha(tone, fill),
        ))
        .child(glyph)
        .child(
            div()
                .flex_1()
                .min_w(px(160.0))
                .text_color(theme.colors.foreground.primary)
                .child(text),
        )
        .children(action)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Seconds a job or step ran: start to finish, or start to `now` while it
/// is `live`.
fn span_secs(started: Option<&str>, completed: Option<&str>, live: bool, now: i64) -> Option<i64> {
    if completed.is_some() {
        return style::duration_between(started, completed);
    }
    let started = parse_timestamp(started?)?;
    live.then(|| (now - started).max(0))
}

/// The step windows the log parser places lines in.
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

/// Where a failure shows in the log: the first error in the first failed
/// step, else that step's last line, where runners print why it stopped;
/// failing a step with output, the job's first error if the job failed.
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

/// Byte offset of the first match of ASCII `needle` at or after `from`,
/// ignoring ASCII case. A match always starts and ends on a character
/// boundary: ASCII bytes never occur inside a multi-byte character.
fn find_ascii(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    (from..=haystack.len() - needle.len())
        .find(|&start| haystack[start..start + needle.len()].eq_ignore_ascii_case(needle))
}

/// The match after (`forward`) or before the current one, wrapping round
/// either end; from no match, the first or the last.
fn step_match(active: Option<usize>, count: usize, forward: bool) -> Option<usize> {
    if count == 0 {
        return None;
    }
    Some(match (active, forward) {
        (None, true) => 0,
        (None, false) => count - 1,
        (Some(index), true) => (index + 1) % count,
        (Some(index), false) => (index % count + count - 1) % count,
    })
}

/// The first match at or below line `from`, else the first of all.
fn first_match_from(matches: &[usize], from: usize) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let at = matches.partition_point(|&line| line < from);
    Some(if at == matches.len() { 0 } else { at })
}

/// Folds or unfolds group `id`; true when it is now folded.
fn toggle_group(collapsed: &mut HashSet<usize>, id: usize) -> bool {
    if collapsed.remove(&id) {
        false
    } else {
        collapsed.insert(id);
        true
    }
}

/// Unfolds every group around `line`; true when one was folded.
fn reveal_line(collapsed: &mut HashSet<usize>, log: &ParsedJobLog, line_index: usize) -> bool {
    log.enclosing_groups(line_index)
        .into_iter()
        .fold(false, |unfolded, id| collapsed.remove(&id) | unfolded)
}

/// The width in monospace cells of the widest of the `visible` lines.
fn widest_cells(visible: &[usize], widths: &[u16]) -> u16 {
    visible
        .iter()
        .filter_map(|&line| widths.get(line).copied())
        .max()
        .unwrap_or(0)
}

/// `lines` as text, one per line, each after its timestamp when asked.
fn lines_text(log: &ParsedJobLog, lines: &[usize], timestamps: bool) -> String {
    let mut text = String::new();
    for (count, line) in lines
        .iter()
        .filter_map(|&index| log.lines.get(index))
        .enumerate()
    {
        if count != 0 {
            text.push('\n');
        }
        if timestamps && let Some(timestamp) = &line.timestamp {
            text.push_str(timestamp);
            text.push(' ');
        }
        text.push_str(&line.plain);
    }
    text
}

/// A line's highlights for [`StyledText`]: its ANSI runs (`resolve` gives
/// `None` for plain text), split where search matches begin and end, with
/// `match_style` laid over the matched parts. Only the first `drawn` bytes
/// count. Ranges come out sorted and disjoint, as `StyledText` needs.
fn line_highlights(
    spans: &[StyledSpan],
    drawn: usize,
    matches: &[Range<usize>],
    mut resolve: impl FnMut(&AnsiStyle) -> Option<HighlightStyle>,
    match_style: HighlightStyle,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut highlights = Vec::new();
    let mut push = |range: Range<usize>, style: Option<HighlightStyle>| {
        if let Some(style) = style.filter(|_| !range.is_empty()) {
            highlights.push((range, style));
        }
    };
    let mut next_match = 0;
    let mut offset = 0;
    for span in spans {
        let start = offset;
        offset += span.text.len();
        let end = offset.min(drawn);
        if start >= end {
            if start >= drawn {
                break;
            }
            continue;
        }
        let base = resolve(&span.style);
        let matched = HighlightStyle {
            font_weight: base.and_then(|base| base.font_weight),
            font_style: base.and_then(|base| base.font_style),
            underline: base.and_then(|base| base.underline),
            ..match_style
        };
        let mut cursor = start;
        while cursor < end {
            while matches
                .get(next_match)
                .is_some_and(|range| range.end <= cursor)
            {
                next_match += 1;
            }
            match matches.get(next_match) {
                Some(range) if range.start < end => {
                    let match_start = range.start.max(cursor);
                    let match_end = range.end.min(end);
                    push(cursor..match_start, base);
                    push(match_start..match_end, Some(matched));
                    cursor = match_end;
                }
                _ => {
                    push(cursor..end, base);
                    cursor = end;
                }
            }
        }
    }
    highlights
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcomet_ui_kit::test_support::refresh_and_draw;
    use gpui::{Modifiers, TestAppContext, VisualTestContext, size};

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
        // A stale index past a shrunken match list still lands inside it.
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
        // Either case finds the other, and the spans drawn are the hits.
        let line = "Échec: build ÉCHEC échec";
        let hits: Vec<_> = match_ranges(line, "échec")
            .into_iter()
            .map(|range| &line[range])
            .collect();
        assert_eq!(hits, ["Échec", "ÉCHEC", "échec"]);
        assert_eq!(match_ranges("échec", "ÉCHEC"), vec![0..6]);
        assert!(contains("Erreur : Échec du test", "échec"));
        // A final sigma folds like any other, whichever side it is on.
        assert!(contains("ΚΑΛΩΣ ΗΡΘΑΤΕ", "καλως"));
        assert!(contains("καλως ηρθατε", "ΚΑΛΩΣ"));
        assert!(!contains("plain ascii log", "é"));
        assert!(match_ranges("plain ascii log", "é").is_empty());
        // A character whose lowercase is longer maps back whole: İ (2 bytes)
        // folds to i + U+0307 (3 bytes).
        assert_eq!(match_ranges("xİy", "İy"), vec![1..4]);
        assert_eq!(match_ranges("İİ", "i\u{307}"), vec![0..2, 2..4]);
        // ASCII text around the hit keeps its byte offsets.
        let line = "run: Fehler in Schritt «Größe»";
        let ranges = match_ranges(line, "GRÖSSE");
        assert!(ranges.is_empty(), "ß is not folded to ss");
        let ranges = match_ranges(line, "GRÖßE");
        assert_eq!(&line[ranges[0].clone()], "Größe");

        // Highlights cover exactly the matched bytes of a styled line.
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
        // Lines: 0 top, 1 Outer, 2 Inner, 3 needle, 4 outer body, 5 after.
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
        // The inner group stays open under its folded parent.
        assert!(!collapsed.contains(&1));

        let mut collapsed = HashSet::from([0, 1]);
        assert!(reveal_line(&mut collapsed, &log, 3));
        assert!(collapsed.is_empty());
        assert!(!reveal_line(&mut collapsed, &log, 3));
        let mut collapsed = HashSet::from([1]);
        // A header's own fold is not around it.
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
        // Matched text drops the ANSI hue for the theme's readable ink but
        // keeps the weight, across the span boundary.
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

        // Plain text outside matches takes the row's colour: no highlight.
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

        // Nothing past the drawn bytes.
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
        // "a" and "mid" at depth 0 take two fold cells; the error adds its
        // "Error:" label and a space.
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
        // Past the drawn bytes a line counts as its elision note.
        assert_eq!(usize::from(log.widths[0]), MAX_DRAWN_BYTES + 24 + 2);

        let scale = UiScale::from_percent(100);
        let metrics = RowMetrics::new(scale, 100_000, true);
        let gutters = metrics.row_width(0);
        assert_eq!(
            gutters,
            metrics.accent + metrics.line_numbers + metrics.timestamp + metrics.indent * 1.5
        );
        // Each cell adds an advance, rounded up so the end is never cut.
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
            // Without a wash, the tool's ink is kept as lifted for the log.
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
    fn log_keys_scroll_and_search() {
        let key = |key: &str, key_char: Option<&str>, modifiers: Modifiers| {
            log_key(&Keystroke {
                modifiers,
                key: key.into(),
                key_char: key_char.map(str::to_owned),
            })
        };
        let none = Modifiers::default();
        let shift = Modifiers::shift();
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
        // Caps Lock types G without Shift.
        assert_eq!(key("g", Some("G"), none), scroll(Step::Last));
        assert_eq!(key("/", Some("/"), none), Some(LogKey::Search));
        assert_eq!(key("7", Some("/"), shift), Some(LogKey::Search));
        assert_eq!(key("j", None, Modifiers::control()), None);
        assert_eq!(key("down", None, shift), None);
        assert_eq!(key("x", Some("x"), none), None);

        let row = px(20.0);
        assert_eq!(page_rows(px(0.0), row), PAGE_ROWS);
        assert_eq!(page_rows(px(410.0), row), 19);
        assert_eq!(page_rows(px(25.0), row), 1);
        // Offsets run negative downwards and stop at either end.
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

    /// A finished job's log, parsed.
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
    fn suspending_stops_the_live_ticker_until_shown_again(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(JobLogView::new);
        let ticking =
            |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.ticker.is_some());
        let running = job("in_progress", None, Vec::new());
        view.update_in(cx, |view, _, cx| view.set_job(running.clone(), false, cx));
        assert!(ticking(cx));
        view.update_in(cx, |view, _, cx| view.set_suspended(true, cx));
        assert!(!ticking(cx));
        // An update while hidden does not restart it.
        view.update_in(cx, |view, _, cx| view.set_job(running.clone(), false, cx));
        assert!(!ticking(cx));
        view.update_in(cx, |view, _, cx| view.set_suspended(false, cx));
        assert!(ticking(cx));
        // Shown with nothing running, there is nothing to tick.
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
        // Lines: 0 start, 1 Tests, 2 Échec: test_a, 3 ok, 4 final échec.
        view.update_in(cx, |view, _, cx| {
            assert_eq!(view.visible, [0, 1, 4]);
            assert_eq!(*view.scope, [0, 1, 2, 3, 4]);
            view.query = "ÉCHEC".into();
            view.refresh_matches(0, Reveal::Match, cx);
            // Nothing is searched on the main thread.
            assert!(view.matches.is_empty() && view.matcher.is_none());
        });
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.matches, [2, 4]);
            assert_eq!(view.active_match, Some(0));
            // The current match opened the group folding it.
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
        // Rows drew with the match styling, and moving on restyles them.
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
        // Only the latest of several searches lands.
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
        // Lines: 0 Lint, 1 unused import, 2 checking, 3 Inner, 4 broken, 5 done.
        view.update_in(cx, |view, _, cx| {
            assert_eq!(view.visible, [0, 5]);
            view.toggle_problems(cx);
            // Both problems show though every group stays folded.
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
        // Keys typed in the field are its own.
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
        // Taller, the panels take their capped heights back and the log the
        // rest.
        cx.simulate_resize(size(px(1280.0), px(1400.0)));
        refresh_and_draw(cx);
        let tall = cx
            .debug_bounds("gh-job-log-pane")
            .expect("the log pane is drawn");
        assert!(tall.size.height > pane.size.height + px(500.0), "{tall:?}");
    }
}
