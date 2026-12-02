//! Visual design tokens, status badges, and layout metrics for GitHub Actions.
//!
//! Every colour here derives from the active [`AppTheme`], so the Actions views
//! follow whichever theme the user picks. Colours that carry text are lifted to
//! WCAG AA, and colours that carry state in graphics (edges, ports, borders)
//! to 3:1, on the surfaces they are drawn over.

use crate::ui::{ICON_CHECK_SKIPPED, ICON_DOT, ICON_SPINNER, icon, pill};
use crate::util::parse_timestamp;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Div, ElementId, FontWeight, Rgba, SharedString, Window, div, px, rgb, svg,
};
use gitcomet_ui_kit::theme::{AppTheme, WCAG_AA_TEXT, composite_over, readable_on, with_alpha};
use gitcomet_ui_kit::ui_scale::UiScale;
use std::cell::RefCell;
use std::collections::HashMap;

/// Resolves the per-window theme when registered, falling back to `AppTheme::current(cx)`.
pub fn window_theme(window: &Window, cx: &App) -> AppTheme {
    AppTheme::for_window(cx, window.window_handle().window_id())
        .unwrap_or_else(|| AppTheme::current(cx))
}

/// The Actions emblem: a play mark in a circle.
pub const ICON_ACTIONS: &str = "extensions/dev.githobotnica.github/icons/actions.svg";

const ICON_SUCCESS: &str = "icons/circle_check.svg";
const ICON_FAILURE: &str = "icons/circle_alert.svg";
const ICON_CANCELLED: &str = "icons/generic_close.svg";
const ICON_WAITING: &str = "icons/shield_alert.svg";
const ICON_TIMED_OUT: &str = "icons/history.svg";
const ICON_ACTION_REQUIRED: &str = "icons/warning.svg";
const ICON_NEUTRAL: &str = "icons/minus.svg";
const ICON_BRANCH: &str = "icons/git_branch.svg";

/// WCAG 2.x minimum for graphics that carry meaning (SC 1.4.11).
const WCAG_AA_GRAPHICS: f32 = 3.0;

/// Where a workflow run, job or step stands: the API's `status` and
/// `conclusion` folded into one value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ActionState {
    Queued,
    Waiting,
    InProgress,
    Success,
    Failure,
    Cancelled,
    Skipped,
    TimedOut,
    ActionRequired,
    Neutral,
}

const STATUSES: [(&str, ActionState); 5] = [
    ("in_progress", ActionState::InProgress),
    ("queued", ActionState::Queued),
    ("requested", ActionState::Queued),
    ("pending", ActionState::Queued),
    ("waiting", ActionState::Waiting),
];

const CONCLUSIONS: [(&str, ActionState); 7] = [
    ("success", ActionState::Success),
    ("failure", ActionState::Failure),
    ("startup_failure", ActionState::Failure),
    ("cancelled", ActionState::Cancelled),
    ("skipped", ActionState::Skipped),
    ("timed_out", ActionState::TimedOut),
    ("action_required", ActionState::ActionRequired),
];

fn lookup(table: &[(&str, ActionState)], word: &str) -> Option<ActionState> {
    let word = word.trim();
    table
        .iter()
        .find(|(name, _)| word.eq_ignore_ascii_case(name))
        .map(|(_, state)| *state)
}

impl ActionState {
    /// Reads REST (`in_progress`, `timed_out`) and GraphQL (`IN_PROGRESS`,
    /// `TIMED_OUT`) spellings alike. A live status wins over a stray
    /// conclusion; `completed`, or a status this code does not know, defers to
    /// the conclusion. A status GitHub adds later that has no conclusion yet
    /// still counts as [`Self::InProgress`], so live polling keeps going;
    /// whatever is left (`neutral`, `stale`, no status and no conclusion) is
    /// [`Self::Neutral`].
    pub fn from_api(status: &str, conclusion: Option<&str>) -> Self {
        if let Some(state) = lookup(&STATUSES, status)
            .or_else(|| conclusion.and_then(|conclusion| lookup(&CONCLUSIONS, conclusion)))
        {
            return state;
        }
        let status = status.trim();
        if conclusion.is_none() && !status.is_empty() && !status.eq_ignore_ascii_case("completed") {
            Self::InProgress
        } else {
            Self::Neutral
        }
    }

    /// Still going: worth polling, and not yet done.
    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Waiting | Self::InProgress)
    }

    /// Finished badly: what "re-run failed jobs" and failure filters pick.
    pub fn is_failure(self) -> bool {
        matches!(self, Self::Failure | Self::TimedOut | Self::ActionRequired)
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::Waiting => "Waiting",
            Self::InProgress => "In progress",
            Self::Success => "Success",
            Self::Failure => "Failure",
            Self::Cancelled => "Cancelled",
            Self::Skipped => "Skipped",
            Self::TimedOut => "Timed out",
            Self::ActionRequired => "Action required",
            Self::Neutral => "Neutral",
        }
    }

    /// The state's glyph, colour and word. Every state has a glyph of its own,
    /// so they differ without colour; the colour reads at WCAG AA on the canvas
    /// and on raised cards.
    pub fn look(self, theme: AppTheme) -> (&'static str, Rgba, &'static str) {
        let status = theme.colors.status;
        let quiet = theme.colors.foreground.secondary;
        let (path, color) = match self {
            Self::Queued => (ICON_DOT, quiet),
            Self::Waiting => (ICON_WAITING, status.warning.foreground),
            Self::InProgress => (ICON_SPINNER, status.warning.foreground),
            Self::Success => (ICON_SUCCESS, status.success.foreground),
            Self::Failure => (ICON_FAILURE, status.danger.foreground),
            Self::Cancelled => (ICON_CANCELLED, quiet),
            Self::Skipped => (ICON_CHECK_SKIPPED, quiet),
            Self::TimedOut => (ICON_TIMED_OUT, status.danger.foreground),
            Self::ActionRequired => (ICON_ACTION_REQUIRED, status.danger.foreground),
            Self::Neutral => (ICON_NEUTRAL, quiet),
        };
        let canvas = theme.colors.surface.canvas;
        let surfaces = [canvas, composite_over(canvas, theme.colors.surface.raised)];
        (
            path,
            readable_over(color, &surfaces, WCAG_AA_TEXT),
            self.label(),
        )
    }

    /// [`Self::look`]'s glyph, turning while the state is in progress; `id`
    /// keys the animation.
    pub fn indicator(self, id: impl Into<ElementId>, theme: AppTheme, size_px: f32) -> AnyElement {
        let (path, color, _) = self.look(theme);
        if self == Self::InProgress {
            div()
                .flex_none()
                .child(gitcomet_ui_kit::icons::svg_spinner(id, color, px(size_px)))
                .into_any_element()
        } else {
            icon(path, color, size_px).into_any_element()
        }
    }

    /// The state's word as a tinted pill, for headers and dense rows.
    pub fn badge(self, theme: AppTheme, scale: UiScale) -> Div {
        let (_, color, label) = self.look(theme);
        pill(theme, scale, label, color).font_weight(FontWeight::MEDIUM)
    }
}

/// The flow canvas's geometry in design pixels, before `UiScale`. The layout
/// engine and the painter read the same numbers, so edges land on ports.
#[derive(Clone, Copy, Debug)]
pub struct FlowMetrics;

impl FlowMetrics {
    /// A job card's width; a matrix group is as wide.
    pub const CARD_WIDTH: f32 = 240.0;
    pub const SINGLE_CARD_HEIGHT: f32 = 44.0;
    /// The `Matrix: <name>` folder tab atop a matrix group.
    pub const MATRIX_HEADER_HEIGHT: f32 = 30.0;
    /// One leg of a matrix inside its group.
    pub const MATRIX_ROW_HEIGHT: f32 = 34.0;
    /// Space above a group's first leg and below its last.
    pub const MATRIX_PAD_V: f32 = 8.0;
    /// Between dependency columns, where edges curve.
    pub const COLUMN_GAP: f32 = 84.0;
    /// Between cards stacked in one column.
    pub const ROW_GAP: f32 = 24.0;
    pub const CANVAS_PAD_X: f32 = 36.0;
    pub const CANVAS_PAD_Y: f32 = 36.0;
    /// The connector dot where an edge meets a card.
    pub const PORT_RADIUS: f32 = 4.5;
    pub const EDGE_STROKE: f32 = 1.75;
    /// Edges on the selected job's dependency path.
    pub const EDGE_HIGHLIGHT_STROKE: f32 = 2.25;
    /// The run page's job sidebar.
    pub const RUN_SIDEBAR_WIDTH: f32 = 248.0;
}

/// Colours of the flow canvas and the job log, for one theme. Fills are
/// opaque, already flattened onto the surface beneath them.
#[derive(Clone, Copy, Debug)]
pub struct FlowPalette {
    /// The ground under the graph: the deepest surface on dark themes, a
    /// faint tint under white cards on light ones.
    pub canvas_bg: Rgba,
    pub canvas_grid_dot: Rgba,
    pub card_bg: Rgba,
    pub card_hover_bg: Rgba,
    pub card_selected_bg: Rgba,
    pub card_border: Rgba,
    pub card_hover_border: Rgba,
    /// 3:1 on the canvas and on the selected card.
    pub card_selected_border: Rgba,
    /// The body of a matrix group, a tray between the canvas and its legs.
    pub matrix_bg: Rgba,
    /// The `Matrix: <name>` folder tab.
    pub matrix_tab_bg: Rgba,
    pub matrix_border: Rgba,
    pub matrix_tab_text: Rgba,
    /// 3:1 on the canvas and on cards.
    pub edge_default: Rgba,
    /// Edges leaving a failed job, tinted in danger hue at 3:1 on canvas and cards.
    pub edge_failure: Rgba,
    /// Edges entering an in-progress job, tinted in warning/info hue at 3:1 on canvas and cards.
    pub edge_running: Rgba,
    /// The selected job's dependency path, 3:1 on the canvas and on cards.
    /// Its glow is this colour at about a quarter alpha, three strokes wide.
    pub edge_highlight: Rgba,
    /// Edges off the selected path while another path is lit. Faded on
    /// purpose: they sit below 3:1 so the lit path stands out, and only ever
    /// show beside [`Self::edge_highlight`], never on their own.
    pub edge_dimmed: Rgba,
    pub port_fill: Rgba,
    pub port_ring: Rgba,
    pub port_highlight_fill: Rgba,
    /// A soft halo round a highlighted port.
    pub port_highlight_ring: Rgba,
    /// AA on cards at rest, hovered or selected, and on matrix groups.
    pub duration_text: Rgba,
    pub log_bg: Rgba,
    pub log_gutter_bg: Rgba,
    pub log_gutter_text: Rgba,
    /// A `##[group]` header row.
    pub log_group_bg: Rgba,
    pub log_match_bg: Rgba,
    /// The search match the cursor is on.
    pub log_active_match_bg: Rgba,
    pub log_error_bg: Rgba,
    /// The accent bar beside an error row, 3:1 on the log.
    pub log_error_border: Rgba,
    pub log_warning_bg: Rgba,
    pub log_warning_border: Rgba,
}

impl FlowPalette {
    pub fn for_theme(theme: AppTheme) -> Self {
        let colors = theme.colors;
        let dark = theme.is_dark;
        let canvas = colors.surface.canvas;
        let raised = composite_over(canvas, colors.surface.raised);
        let panel = composite_over(canvas, colors.surface.panel);
        let ink = colors.foreground.primary;
        let quiet = colors.foreground.secondary;
        let over =
            |base: Rgba, color: Rgba, alpha: f32| composite_over(base, with_alpha(color, alpha));

        // Dark themes lift cards off the deepest surface; light ones set white
        // cards on a faintly tinted ground, as GitHub does.
        let (canvas_bg, card_bg) = if dark {
            (canvas, raised)
        } else {
            (panel, canvas)
        };
        let card_hover_bg = composite_over(card_bg, colors.interaction.hover_overlay);
        // Some themes paint selection in their raised colour, which is a card's
        // own; a wash of the selection indicator keeps a selected card apart.
        let card_selected_bg = over(
            composite_over(card_bg, colors.interaction.selected_background),
            colors.interaction.selected_indicator,
            if dark { 0.1 } else { 0.08 },
        );
        let card_border = composite_over(card_bg, colors.stroke.default);
        let matrix_bg = over(canvas_bg, card_bg, 0.6);
        let matrix_tab_bg = over(matrix_bg, ink, if dark { 0.06 } else { 0.045 });

        let edge_default = readable_over(
            over(canvas_bg, quiet, 0.55),
            &[canvas_bg, card_bg],
            WCAG_AA_GRAPHICS,
        );
        let edge_highlight = readable_over(
            colors.accent.foreground,
            &[canvas_bg, card_bg],
            WCAG_AA_GRAPHICS,
        );

        let log = LogSurfaces::for_theme(theme);
        let danger = colors.status.danger.foreground;
        let warning = colors.status.warning.foreground;
        let edge_failure = readable_over(
            over(edge_default, danger, if dark { 0.78 } else { 0.82 }),
            &[canvas_bg, card_bg],
            WCAG_AA_GRAPHICS,
        );
        let edge_running = readable_over(
            over(edge_default, warning, if dark { 0.78 } else { 0.82 }),
            &[canvas_bg, card_bg],
            WCAG_AA_GRAPHICS,
        );

        Self {
            canvas_bg,
            canvas_grid_dot: over(canvas_bg, quiet, if dark { 0.14 } else { 0.18 }),
            card_bg,
            card_hover_bg,
            card_selected_bg,
            card_border,
            card_hover_border: over(card_border, quiet, 0.35),
            card_selected_border: readable_over(
                colors.interaction.selected_indicator,
                &[canvas_bg, card_selected_bg],
                WCAG_AA_GRAPHICS,
            ),
            matrix_bg,
            matrix_tab_bg,
            matrix_border: composite_over(matrix_bg, colors.stroke.default),
            matrix_tab_text: readable_over(quiet, &[matrix_tab_bg], WCAG_AA_TEXT),
            edge_default,
            edge_failure,
            edge_running,
            edge_highlight,
            edge_dimmed: over(canvas_bg, edge_default, 0.35),
            port_fill: card_bg,
            port_ring: edge_default,
            port_highlight_fill: edge_highlight,
            port_highlight_ring: over(canvas_bg, edge_highlight, 0.4),
            duration_text: readable_over(
                quiet,
                &[card_bg, card_hover_bg, card_selected_bg, matrix_bg],
                WCAG_AA_TEXT,
            ),
            log_bg: log.bg,
            log_gutter_bg: log.gutter,
            log_gutter_text: readable_over(
                colors.editor.line_number,
                &[log.gutter, log.bg],
                WCAG_AA_TEXT,
            ),
            log_group_bg: log.group,
            log_match_bg: log.matched,
            log_active_match_bg: log.active_match,
            log_error_bg: log.error,
            log_error_border: readable_over(danger, &[log.bg, log.error], WCAG_AA_GRAPHICS),
            log_warning_bg: log.warning,
            log_warning_border: readable_over(warning, &[log.bg, log.warning], WCAG_AA_GRAPHICS),
        }
    }
}

/// The job log's fills, apart from the palette so ANSI colours can be lifted
/// over them without deriving the whole palette per span.
struct LogSurfaces {
    bg: Rgba,
    gutter: Rgba,
    group: Rgba,
    matched: Rgba,
    active_match: Rgba,
    error: Rgba,
    warning: Rgba,
}

impl LogSurfaces {
    fn for_theme(theme: AppTheme) -> Self {
        let colors = theme.colors;
        let dark = theme.is_dark;
        let bg = composite_over(colors.surface.canvas, colors.editor.background);
        let over =
            |base: Rgba, color: Rgba, alpha: f32| composite_over(base, with_alpha(color, alpha));
        // The theme's own match fill; the current match stacks the theme's
        // match ink on it, which deepens pale opaque fills and saturated
        // translucent ones alike.
        let matched = composite_over(bg, colors.editor.search_match_background);
        Self {
            bg,
            gutter: composite_over(bg, colors.editor.gutter_background),
            group: over(
                bg,
                colors.foreground.primary,
                if dark { 0.045 } else { 0.035 },
            ),
            matched,
            active_match: over(
                matched,
                colors.editor.search_match_foreground,
                if dark { 0.24 } else { 0.2 },
            ),
            error: over(
                bg,
                colors.status.danger.foreground,
                if dark { 0.12 } else { 0.08 },
            ),
            warning: over(
                bg,
                colors.status.warning.foreground,
                if dark { 0.11 } else { 0.1 },
            ),
        }
    }

    /// Row fills log text sits on. Search highlights are left out: they are
    /// fleeting, and clearing them too would wash every colour out.
    fn text_rows(&self) -> [Rgba; 4] {
        [self.bg, self.group, self.error, self.warning]
    }
}

/// The sixteen named SGR colours, normal then bright, for dark logs: bright
/// 400-weight hues that sit with the themes' own status colours.
const ANSI_DARK: [u32; 16] = [
    0x737783, 0xf87171, 0x4ade80, 0xfbbf24, 0x60a5fa, 0xc084fc, 0x22d3ee, 0xd4d4d8, //
    0x9ca3af, 0xfca5a5, 0x86efac, 0xfde047, 0x93c5fd, 0xd8b4fe, 0x67e8f9, 0xfafafa,
];

/// The same for light logs: deep 700-weight hues, "white" as a mid grey.
const ANSI_LIGHT: [u32; 16] = [
    0x27272a, 0xb91c1c, 0x15803d, 0xa16207, 0x1d4ed8, 0x7e22ce, 0x0e7490, 0x71717a, //
    0x52525b, 0xdc2626, 0x16a34a, 0xca8a04, 0x2563eb, 0x9333ea, 0x0891b2, 0xa1a1aa,
];

/// A named SGR colour: 0–7 normal, 8–15 bright (higher bits are ignored),
/// lifted to WCAG AA on every log row.
pub fn ansi_named_color(theme: AppTheme, index: u8) -> Rgba {
    let table = if theme.is_dark {
        &ANSI_DARK
    } else {
        &ANSI_LIGHT
    };
    log_text(theme, rgb(table[usize::from(index % 16)]))
}

/// A colour of xterm's 256 (`38;5;n`): the named sixteen, the 6×6×6 cube,
/// then the grey ramp.
pub fn ansi_indexed_color(theme: AppTheme, index: u8) -> Rgba {
    match index {
        0..=15 => ansi_named_color(theme, index),
        16..=231 => {
            let cube = index - 16;
            let level = |step: u8| if step == 0 { 0 } else { 55 + step * 40 };
            ansi_rgb_color(
                theme,
                level(cube / 36),
                level(cube / 6 % 6),
                level(cube % 6),
            )
        }
        232..=255 => {
            let grey = 8 + (index - 232) * 10;
            ansi_rgb_color(theme, grey, grey, grey)
        }
    }
}

/// A 24-bit colour (`38;2;r;g;b`), its hue kept but lifted to WCAG AA on
/// every log row.
pub fn ansi_rgb_color(theme: AppTheme, r: u8, g: u8, b: u8) -> Rgba {
    log_text(
        theme,
        rgb(u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)),
    )
}

fn log_text(theme: AppTheme, color: Rgba) -> Rgba {
    readable_over(
        color,
        &LogSurfaces::for_theme(theme).text_rows(),
        WCAG_AA_TEXT,
    )
}

/// The most surfaces one colour is lifted over.
const MAX_SURFACES: usize = 4;

thread_local! {
    /// `readable_on` bisects in OKLCH; logs and the flow canvas repaint at
    /// display rate.
    static READABLE: RefCell<HashMap<[u32; MAX_SURFACES + 2], Rgba>> =
        RefCell::new(HashMap::new());
}

fn pack(color: Rgba) -> u32 {
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u32;
    channel(color.red) << 24
        | channel(color.green) << 16
        | channel(color.blue) << 8
        | channel(color.alpha)
}

/// `color`, opaque, nudged until it reaches `ratio` on each of `surfaces`.
/// A theme's surfaces all sit on one side of mid-grey, so each pass only moves
/// the colour further from every one of them.
fn readable_over(color: Rgba, surfaces: &[Rgba], ratio: f32) -> Rgba {
    debug_assert!(surfaces.len() <= MAX_SURFACES);
    let color = with_alpha(color, 1.0);
    let mut key = [0; MAX_SURFACES + 2];
    key[0] = pack(color);
    key[1] = ratio.to_bits();
    for (slot, surface) in key[2..].iter_mut().zip(surfaces) {
        *slot = pack(*surface);
    }
    if let Some(found) = READABLE.with(|cache| cache.borrow().get(&key).copied()) {
        return found;
    }
    let readable = surfaces
        .iter()
        .fold(color, |text, surface| readable_on(text, *surface, ratio));
    READABLE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.len() >= 1_024 {
            cache.clear();
        }
        cache.insert(key, readable);
    });
    readable
}

/// A duration as GitHub writes one: `0s`, `54s`, `9m 43s`, `1h 2m 5s`. Smaller
/// units stay once a larger one shows; a negative span (clock skew) is `0s`.
pub fn format_duration_secs(secs: i64) -> String {
    let secs = secs.max(0);
    let (hours, minutes, seconds) = (secs / 3_600, secs / 60 % 60, secs % 60);
    if hours > 0 {
        format!("{hours}h {minutes}m {seconds}s")
    } else if minutes > 0 {
        format!("{minutes}m {seconds}s")
    } else {
        format!("{seconds}s")
    }
}

/// `842ms` under a second, then [`format_duration_secs`], rounding down so a
/// step never reads longer than it ran.
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else {
        format_duration_secs(i64::try_from(ms / 1_000).unwrap_or(i64::MAX))
    }
}

/// Whole seconds from `started` to `completed`, both GitHub timestamps.
/// `None` while either is missing (not started, still running) or unreadable;
/// clock skew never makes the span negative.
pub fn duration_between(started: Option<&str>, completed: Option<&str>) -> Option<i64> {
    let started = parse_timestamp(started?)?;
    let completed = parse_timestamp(completed?)?;
    Some((completed - started).max(0))
}

/// A size in SI units, as GitHub lists artifacts: `512 B`, `842 KB`, `1.4 MB`.
/// One decimal under ten, whole numbers above; a value that would round to
/// 1000 moves up a unit instead.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["KB", "MB", "GB", "TB", "PB", "EB"];
    if bytes < 1_000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1_000.0;
    let mut unit = 0;
    while value >= 999.5 && unit + 1 < UNITS.len() {
        value /= 1_000.0;
        unit += 1;
    }
    if value < 9.95 {
        format!("{value:.1} {}", UNITS[unit])
    } else {
        format!("{value:.0} {}", UNITS[unit])
    }
}

/// The surfaces a chip is laid on: the canvas, a raised card, and a selected
/// row, as [`crate::ui::pill`] reads them.
fn chip_grounds(theme: AppTheme) -> [Rgba; 3] {
    let canvas = theme.colors.surface.canvas;
    [
        canvas,
        composite_over(canvas, theme.colors.surface.raised),
        composite_over(canvas, theme.colors.interaction.selected_background),
    ]
}

/// A branch chip's translucent fill and its text, AA over the fill on each of
/// [`chip_grounds`].
fn branch_chip_colors(theme: AppTheme) -> (Rgba, Rgba) {
    let hue = theme.colors.status.info.foreground;
    let fill = with_alpha(hue, if theme.is_dark { 0.15 } else { 0.1 });
    let filled = chip_grounds(theme).map(|ground| composite_over(ground, fill));
    (fill, readable_over(hue, &filled, WCAG_AA_TEXT))
}

/// A branch or tag as GitHub sets refs: monospace on a faint info tint behind
/// the branch glyph, truncating rather than wrapping.
pub fn branch_chip(theme: AppTheme, text: impl Into<SharedString>) -> Div {
    let (fill, color) = branch_chip_colors(theme);
    let size = theme.ui_text(TypeScale::CAPTION);
    div()
        .flex()
        .items_center()
        .gap_1()
        .min_w_0()
        .px_1p5()
        .py_0p5()
        .rounded(px(theme.radii.row))
        .bg(fill)
        .text_color(color)
        .text_size(size)
        .font_family(UI_MONOSPACE_FONT_FAMILY)
        .child(
            svg()
                .path(ICON_BRANCH)
                .flex_none()
                .size(size)
                .text_color(color),
        )
        .child(div().min_w_0().truncate().child(text.into()))
}

/// One figure in a run's summary header (`Status`, `Total duration`,
/// `Artifacts`): its caption above, the value below.
pub fn stat_cell(theme: AppTheme, label: &'static str, value: AnyElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .child(
            div()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(theme.colors.foreground.secondary)
                .child(label),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .min_w_0()
                .text_size(theme.ui_text(TypeScale::BODY))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.colors.foreground.primary)
                .child(value),
        )
}

/// A heading over a group in the run sidebar (`Jobs`, `Run details`).
pub fn sidebar_section_label(theme: AppTheme, label: &'static str) -> Div {
    div()
        .px_2()
        .pt_3()
        .pb_1()
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.colors.foreground.secondary)
        .child(label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcomet_ui_kit::assets::KitAssets;
    use gitcomet_ui_kit::theme::{available_themes, contrast_ratio, relative_luminance};
    use std::path::Path;

    const ALL: [ActionState; 10] = [
        ActionState::Queued,
        ActionState::Waiting,
        ActionState::InProgress,
        ActionState::Success,
        ActionState::Failure,
        ActionState::Cancelled,
        ActionState::Skipped,
        ActionState::TimedOut,
        ActionState::ActionRequired,
        ActionState::Neutral,
    ];

    /// Every theme the app ships, keyed for messages.
    fn themes() -> Vec<(String, AppTheme)> {
        let themes: Vec<_> = available_themes()
            .into_iter()
            .filter(|option| !option.custom)
            .filter_map(|option| AppTheme::from_key(&option.key).map(|theme| (option.key, theme)))
            .collect();
        assert!(themes.iter().any(|(_, theme)| theme.is_dark));
        assert!(themes.iter().any(|(_, theme)| !theme.is_dark));
        themes
    }

    fn assert_reads(text: Rgba, surface: Rgba, min: f32, what: &str) {
        let ratio = contrast_ratio(text, surface);
        assert!(
            ratio >= min - 0.01,
            "{what} reads at {ratio:.2}:1, under {min}:1"
        );
    }

    fn local_asset(path: &str) -> Option<&str> {
        path.strip_prefix("extensions/")?
            .strip_prefix(crate::EXTENSION_ID)?
            .strip_prefix('/')
    }

    #[test]
    fn api_status_and_conclusion_fold_into_one_state() {
        use ActionState::*;
        for (status, conclusion, expected) in [
            ("queued", None, Queued),
            ("requested", None, Queued),
            ("pending", None, Queued),
            ("waiting", None, Waiting),
            ("in_progress", None, InProgress),
            ("IN_PROGRESS", None, InProgress),
            ("completed", Some("success"), Success),
            ("COMPLETED", Some("SUCCESS"), Success),
            ("completed", Some("failure"), Failure),
            ("completed", Some("startup_failure"), Failure),
            ("completed", Some("cancelled"), Cancelled),
            ("completed", Some("skipped"), Skipped),
            ("completed", Some("timed_out"), TimedOut),
            ("COMPLETED", Some("TIMED_OUT"), TimedOut),
            ("completed", Some("action_required"), ActionRequired),
            ("completed", Some("neutral"), Neutral),
            ("completed", Some("stale"), Neutral),
            ("completed", None, Neutral),
            ("in_progress", Some("success"), InProgress),
            ("", Some("failure"), Failure),
            // A status GitHub adds later stays live until it concludes.
            ("mystery", None, InProgress),
            ("MYSTERY", None, InProgress),
            ("mystery", Some("success"), Success),
            ("mystery", Some("stale"), Neutral),
            ("", None, Neutral),
            ("  ", None, Neutral),
        ] {
            assert_eq!(
                ActionState::from_api(status, conclusion),
                expected,
                "{status} / {conclusion:?}"
            );
        }
    }

    #[test]
    fn only_live_states_are_active_and_only_bad_endings_fail() {
        let active: Vec<_> = ALL.into_iter().filter(|state| state.is_active()).collect();
        let failed: Vec<_> = ALL.into_iter().filter(|state| state.is_failure()).collect();
        assert_eq!(
            active,
            [
                ActionState::Queued,
                ActionState::Waiting,
                ActionState::InProgress
            ]
        );
        assert_eq!(
            failed,
            [
                ActionState::Failure,
                ActionState::TimedOut,
                ActionState::ActionRequired
            ]
        );
    }

    #[test]
    fn durations_read_like_github() {
        for (secs, text) in [
            (0, "0s"),
            (3, "3s"),
            (54, "54s"),
            (60, "1m 0s"),
            (64, "1m 4s"),
            (583, "9m 43s"),
            (3_725, "1h 2m 5s"),
            (-5, "0s"),
        ] {
            assert_eq!(format_duration_secs(secs), text);
        }
        for (ms, text) in [
            (0, "0ms"),
            (842, "842ms"),
            (1_000, "1s"),
            (64_999, "1m 4s"),
            (3_725_000, "1h 2m 5s"),
        ] {
            assert_eq!(format_duration_ms(ms), text);
        }
    }

    #[test]
    fn durations_span_github_timestamps() {
        let start = Some("2026-11-28T22:11:27Z");
        assert_eq!(
            duration_between(start, Some("2026-11-28T22:21:10Z")),
            Some(583)
        );
        assert_eq!(
            duration_between(start, Some("2026-11-28T22:11:20Z")),
            Some(0)
        );
        assert_eq!(duration_between(start, None), None);
        assert_eq!(duration_between(None, start), None);
        assert_eq!(duration_between(Some("soon"), start), None);
    }

    #[test]
    fn sizes_read_like_github_artifacts() {
        for (bytes, text) in [
            (0, "0 B"),
            (999, "999 B"),
            (1_000, "1.0 KB"),
            (9_949, "9.9 KB"),
            (9_950, "10 KB"),
            (842_000, "842 KB"),
            (999_499, "999 KB"),
            (999_500, "1.0 MB"),
            (1_400_000, "1.4 MB"),
            (u64::MAX, "18 EB"),
        ] {
            assert_eq!(format_bytes(bytes), text, "{bytes}");
        }
    }

    #[test]
    fn state_colours_clear_aa_on_canvas_and_raised() {
        for (key, theme) in themes() {
            let canvas = theme.colors.surface.canvas;
            let raised = composite_over(canvas, theme.colors.surface.raised);
            for state in ALL {
                let (_, color, label) = state.look(theme);
                assert_eq!(label, state.label());
                for surface in [canvas, raised] {
                    assert_reads(color, surface, WCAG_AA_TEXT, &format!("{key} {label}"));
                }
            }
        }
    }

    #[test]
    fn branch_chip_text_clears_aa_on_canvas_raised_and_selected_rows() {
        let themes = themes();
        assert!(themes.len() >= 36, "{} built-in themes", themes.len());
        for (key, theme) in themes {
            let (fill, text) = branch_chip_colors(theme);
            let canvas = theme.colors.surface.canvas;
            for (ground, what) in [
                (canvas, "canvas"),
                (
                    composite_over(canvas, theme.colors.surface.raised),
                    "raised",
                ),
                (
                    composite_over(canvas, theme.colors.interaction.selected_background),
                    "selected row",
                ),
            ] {
                assert_reads(
                    text,
                    composite_over(ground, fill),
                    WCAG_AA_TEXT,
                    &format!("{key} branch chip on {what}"),
                );
            }
        }
    }

    #[test]
    fn every_state_has_its_own_glyph_and_every_glyph_is_served() {
        let (_, theme) = themes().remove(0);
        let glyphs: Vec<_> = ALL.iter().map(|state| state.look(theme).0).collect();
        for (index, path) in glyphs.iter().enumerate() {
            assert!(!glyphs[index + 1..].contains(path), "{path} is shared");
        }
        for path in glyphs.into_iter().chain([ICON_BRANCH]) {
            let served = match local_asset(path) {
                Some(local) => crate::ui::ASSETS.iter().any(|(asset, _)| *asset == local),
                None => KitAssets::load_static(path).is_some(),
            };
            assert!(served, "{path} is not served");
        }
    }

    #[test]
    fn actions_icon_is_a_lucide_style_stroke_glyph() {
        let local = local_asset(ICON_ACTIONS).expect("the icon lives under the extension id");
        let source = std::fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("assets")
                .join(local),
        )
        .expect("actions.svg ships with the extension");
        for attribute in [
            r#"viewBox="0 0 24 24""#,
            r#"fill="none""#,
            r#"stroke="currentColor""#,
            r#"stroke-width="2""#,
            r#"stroke-linecap="round""#,
            r#"stroke-linejoin="round""#,
        ] {
            assert!(source.contains(attribute), "{attribute}");
        }
    }

    #[test]
    fn flow_palette_text_and_graphics_clear_wcag_on_every_theme() {
        for (key, theme) in themes() {
            let p = FlowPalette::for_theme(theme);
            for surface in [p.card_bg, p.card_hover_bg, p.card_selected_bg, p.matrix_bg] {
                assert_reads(
                    p.duration_text,
                    surface,
                    WCAG_AA_TEXT,
                    &format!("{key} duration"),
                );
            }
            assert_reads(
                p.matrix_tab_text,
                p.matrix_tab_bg,
                WCAG_AA_TEXT,
                &format!("{key} matrix tab"),
            );
            for surface in [p.log_gutter_bg, p.log_bg] {
                assert_reads(
                    p.log_gutter_text,
                    surface,
                    WCAG_AA_TEXT,
                    &format!("{key} gutter"),
                );
            }
            for surface in [p.canvas_bg, p.card_bg] {
                assert_reads(
                    p.edge_default,
                    surface,
                    WCAG_AA_GRAPHICS,
                    &format!("{key} edge"),
                );
                assert_reads(
                    p.edge_failure,
                    surface,
                    WCAG_AA_GRAPHICS,
                    &format!("{key} failure edge"),
                );
                assert_reads(
                    p.edge_running,
                    surface,
                    WCAG_AA_GRAPHICS,
                    &format!("{key} running edge"),
                );
                assert_reads(
                    p.edge_highlight,
                    surface,
                    WCAG_AA_GRAPHICS,
                    &format!("{key} path"),
                );
                assert_reads(
                    p.port_ring,
                    surface,
                    WCAG_AA_GRAPHICS,
                    &format!("{key} port"),
                );
            }
            for surface in [p.canvas_bg, p.card_selected_bg] {
                assert_reads(
                    p.card_selected_border,
                    surface,
                    WCAG_AA_GRAPHICS,
                    &format!("{key} selected"),
                );
            }
            for surface in [p.log_bg, p.log_error_bg] {
                assert_reads(
                    p.log_error_border,
                    surface,
                    WCAG_AA_GRAPHICS,
                    &format!("{key} error bar"),
                );
            }
            for surface in [p.log_bg, p.log_warning_bg] {
                assert_reads(
                    p.log_warning_border,
                    surface,
                    WCAG_AA_GRAPHICS,
                    &format!("{key} warning bar"),
                );
            }
        }
    }

    #[test]
    fn flow_palette_layers_read_as_depth() {
        for (key, theme) in themes() {
            let p = FlowPalette::for_theme(theme);
            assert!(
                relative_luminance(p.card_bg) > relative_luminance(p.canvas_bg),
                "{key}: cards sit above the canvas"
            );
            for (layer, under, what) in [
                (p.card_hover_bg, p.card_bg, "hover"),
                (p.card_selected_bg, p.card_bg, "selection"),
                (p.matrix_bg, p.canvas_bg, "matrix tray"),
                (p.matrix_tab_bg, p.matrix_bg, "matrix tab"),
                (p.canvas_grid_dot, p.canvas_bg, "grid"),
                (p.log_group_bg, p.log_bg, "group row"),
                (p.log_match_bg, p.log_bg, "match"),
                (p.log_active_match_bg, p.log_match_bg, "current match"),
                (p.log_error_bg, p.log_bg, "error row"),
                (p.log_warning_bg, p.log_bg, "warning row"),
            ] {
                assert_ne!(pack(layer), pack(under), "{key}: {what} is invisible");
            }
            assert!(
                contrast_ratio(p.edge_dimmed, p.canvas_bg)
                    < contrast_ratio(p.edge_default, p.canvas_bg),
                "{key}: dimmed edges recede"
            );
        }
    }

    #[test]
    fn named_ansi_colours_clear_aa_on_every_log_row() {
        for (key, theme) in themes() {
            let p = FlowPalette::for_theme(theme);
            let named: Vec<_> = (0..16)
                .map(|index| ansi_named_color(theme, index))
                .collect();
            for (index, color) in named.iter().enumerate() {
                for surface in [p.log_bg, p.log_group_bg, p.log_error_bg, p.log_warning_bg] {
                    assert_reads(
                        *color,
                        surface,
                        WCAG_AA_TEXT,
                        &format!("{key} ansi {index}"),
                    );
                }
            }
            // Lifting must not merge red, green, yellow, blue, magenta and cyan.
            for a in 1..7 {
                for b in a + 1..7 {
                    assert_ne!(pack(named[a]), pack(named[b]), "{key}: ansi {a} = {b}");
                }
            }
        }
    }

    #[test]
    fn indexed_and_rgb_ansi_colours_clear_aa_on_the_log() {
        for (key, theme) in themes() {
            let log_bg = FlowPalette::for_theme(theme).log_bg;
            for index in 0..=255 {
                let color = ansi_indexed_color(theme, index);
                assert_reads(
                    color,
                    log_bg,
                    WCAG_AA_TEXT,
                    &format!("{key} 256-colour {index}"),
                );
            }
            for (r, g, b) in [
                (0, 0, 0),
                (255, 255, 255),
                (0, 0, 128),
                (255, 255, 0),
                (40, 40, 40),
            ] {
                let color = ansi_rgb_color(theme, r, g, b);
                assert_reads(
                    color,
                    log_bg,
                    WCAG_AA_TEXT,
                    &format!("{key} rgb {r},{g},{b}"),
                );
            }
        }
    }

    #[test]
    fn xterm_table_maps_named_cube_and_grey_ramp() {
        let (_, theme) = themes().remove(0);
        for index in 0..16 {
            assert_eq!(
                ansi_indexed_color(theme, index),
                ansi_named_color(theme, index)
            );
        }
        for (index, (r, g, b)) in [
            (16, (0, 0, 0)),
            (21, (0, 0, 255)),
            (46, (0, 255, 0)),
            (196, (255, 0, 0)),
            (110, (135, 175, 215)),
            (231, (255, 255, 255)),
            (232, (8, 8, 8)),
            (255, (238, 238, 238)),
        ] {
            assert_eq!(
                ansi_indexed_color(theme, index),
                ansi_rgb_color(theme, r, g, b),
                "{index}"
            );
        }
    }
}
