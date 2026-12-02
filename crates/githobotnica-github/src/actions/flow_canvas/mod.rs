//! Interactive GPU-accelerated workflow DAG flow canvas.
//!
//! The run page's graph card: the workflow's file and triggers over a
//! recessed well that pans and zooms. The dot grid, the edges and the ports
//! are painted on the GPU; job and matrix cards are real elements laid over
//! them through the same transform, so every port lands on its card's border.

mod minimap;
mod paint;

use self::minimap::render_minimap;
use self::paint::{EdgeRoute, edge_routes, paint_edges, paint_grid, paint_ports};
use crate::actions::style::{
    ActionState, FlowMetrics, FlowPalette, duration_between, format_duration_secs, window_theme,
};
use crate::actions::workflow_graph::{DagNode, DagNodeKind, RuntimeJobInput, WorkflowDag};
use crate::ui::{icon, pill};
use crate::util::parse_timestamp;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::components::{Button, ButtonStyle};
use gitcomet_ui_kit::elevation::{ElevationLevel, elevation_shadows};
use gitcomet_ui_kit::font_preferences::tabular_numerals_features;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, BoxShadow, Context, CursorStyle, DispatchPhase, Div, Entity, EventEmitter,
    FocusHandle, FontWeight, Hitbox, HitboxBehavior, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, Pixels, Point, Rgba, ScrollDelta, ScrollWheelEvent, SharedString,
    Task, Window, canvas, div, point, px, transparent_black,
};
use gitcomet_ui_kit::theme::{AppTheme, composite_over, with_alpha};
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::zoom_wheel::{ZoomStep, is_zoom_wheel, on_zoom_wheel};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MIN_ZOOM: f32 = 0.4;
pub const MAX_ZOOM: f32 = 2.0;
/// A fit never enlarges past 100%: a small graph keeps its natural size.
const FIT_MAX_ZOOM: f32 = 1.0;
/// The stops the toolbar buttons and keyboard zoom step through.
const ZOOM_STEPS: [f32; 11] = [0.4, 0.5, 0.6, 0.75, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0];
/// Zooms closer than this are the same stop.
const ZOOM_EPSILON: f32 = 1e-3;
/// Room a fit leaves round the graph, past the layout's own padding.
const FIT_MARGIN: f32 = 12.0;
const WELL_MIN_HEIGHT: f32 = 180.0;
const WELL_MAX_HEIGHT: f32 = 560.0;
const CARD_PAD_X: f32 = 12.0;
const CARD_GAP: f32 = 8.0;
const STATE_ICON: f32 = 14.0;
/// Width of the status-colored leading accent bar inside DAG cards and matrix legs.
const CARD_ACCENT_BAR_PX: f32 = 3.0;
/// Height of the bottom step-progress bar on in-progress jobs.
const STEP_PROGRESS_HEIGHT_PX: f32 = 2.0;
/// A matrix leg's inset from its group's sides.
const MATRIX_ROW_INSET: f32 = 6.0;
const MATRIX_TAB_PAD_X: f32 = 10.0;
/// Sensitivity of continuous pixel pinch / Ctrl+wheel zoom.
const CONTINUOUS_PIXEL_ZOOM_RATE: f32 = 0.0045;
/// Sensitivity of discrete line Ctrl+wheel zoom.
const CONTINUOUS_LINE_ZOOM_RATE: f32 = 0.12;

/// A job card or matrix leg was clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct JobSelected {
    pub job_id: u64,
}

/// A box in the well, in logical pixels from its top-left corner.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Rect {
    pub(super) x: f32,
    pub(super) y: f32,
    pub(super) w: f32,
    pub(super) h: f32,
}

impl Rect {
    fn contains(&self, (x, y): (f32, f32)) -> bool {
        (self.x..=self.x + self.w).contains(&x) && (self.y..=self.y + self.h).contains(&y)
    }

    /// The box grown by `by` on every side.
    pub(super) fn grown(self, by: f32) -> Self {
        Self {
            x: self.x - by,
            y: self.y - by,
            w: self.w + 2.0 * by,
            h: self.h + 2.0 * by,
        }
    }

    pub(super) fn overlaps(&self, other: &Rect) -> bool {
        self.x <= other.x + other.w
            && other.x <= self.x + self.w
            && self.y <= other.y + other.h
            && other.y <= self.y + self.h
    }

    /// The box round `points`, grown by `by` on every side.
    pub(super) fn around(points: &[(f32, f32)], by: f32) -> Self {
        let (mut left, mut top) = (f32::INFINITY, f32::INFINITY);
        let (mut right, mut bottom) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for &(x, y) in points {
            (left, right) = (left.min(x), right.max(x));
            (top, bottom) = (top.min(y), bottom.max(y));
        }
        Self {
            x: left - by,
            y: top - by,
            w: right - left + 2.0 * by,
            h: bottom - top + 2.0 * by,
        }
    }
}

/// Where the graph sits in the well. A design point `p` of the layout draws
/// at `pan + p * zoom * ui` from the well's top-left corner, for the edge
/// painter and the cards alike.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Viewport {
    pub(super) zoom: f32,
    pub(super) pan: (f32, f32),
    /// The well in logical pixels; zero until it is first laid out.
    pub(super) size: (f32, f32),
    /// The `UiScale` factor the pan was set under.
    pub(super) ui: f32,
    /// The layout's canvas in design pixels, padding included.
    pub(super) content: (f32, f32),
    /// Refits on a resize or a new layout until the user pans or zooms.
    pub(super) auto_fit: bool,
}

impl Viewport {
    fn new(content: (f32, f32)) -> Self {
        Self {
            zoom: 1.0,
            pan: (0.0, 0.0),
            size: (0.0, 0.0),
            ui: 1.0,
            content,
            auto_fit: true,
        }
    }

    /// Logical pixels per design pixel.
    pub(super) fn scale(&self) -> f32 {
        self.zoom * self.ui
    }

    fn is_measured(&self) -> bool {
        self.size.0 > 0.0 && self.size.1 > 0.0
    }

    pub(super) fn bounds(&self) -> Rect {
        Rect {
            x: 0.0,
            y: 0.0,
            w: self.size.0,
            h: self.size.1,
        }
    }

    fn center(&self) -> (f32, f32) {
        (self.size.0 / 2.0, self.size.1 / 2.0)
    }

    pub(super) fn to_screen(self, (x, y): (f32, f32)) -> (f32, f32) {
        let k = self.scale();
        (self.pan.0 + x * k, self.pan.1 + y * k)
    }

    pub(super) fn to_world(self, (x, y): (f32, f32)) -> (f32, f32) {
        let k = self.scale().max(f32::EPSILON);
        ((x - self.pan.0) / k, (y - self.pan.1) / k)
    }

    /// The graph's size on screen.
    fn extent(&self) -> (f32, f32) {
        let k = self.scale();
        (self.content.0 * k, self.content.1 * k)
    }

    /// Whether the scaled graph exceeds the well along either axis.
    pub(super) fn overflows(&self) -> bool {
        if !self.is_measured() {
            return false;
        }
        let (width, height) = self.extent();
        width > self.size.0 + 0.5 || height > self.size.1 + 0.5
    }

    /// Shows the whole graph, centred, as large as fits up to 100%. Before
    /// the well is laid out this only arms the fit for the first layout.
    fn fit(&mut self) {
        self.auto_fit = true;
        if !self.is_measured() {
            return;
        }
        let margin = 2.0 * FIT_MARGIN * self.ui;
        let zoom = ((self.size.0 - margin) / (self.content.0.max(1.0) * self.ui))
            .min((self.size.1 - margin) / (self.content.1.max(1.0) * self.ui));
        self.zoom = if zoom.is_finite() {
            zoom.clamp(MIN_ZOOM, FIT_MAX_ZOOM)
        } else {
            1.0
        };
        let (width, height) = self.extent();
        self.pan = ((self.size.0 - width) / 2.0, (self.size.1 - height) / 2.0);
    }

    /// Keeps the graph in reach: along an axis it fits on, it stays inside
    /// the well; along one it overflows, it keeps covering the well.
    fn clamp(&mut self) {
        let (width, height) = self.extent();
        let axis = |pan: f32, view: f32, extent: f32| {
            let far = view - extent;
            pan.clamp(far.min(0.0), far.max(0.0))
        };
        self.pan = (
            axis(self.pan.0, self.size.0, width),
            axis(self.pan.1, self.size.1, height),
        );
    }

    /// Whether the graph moved.
    fn pan_by(&mut self, dx: f32, dy: f32) -> bool {
        let before = self.pan;
        self.pan = (self.pan.0 + dx, self.pan.1 + dy);
        self.clamp();
        let moved = self.pan != before;
        if moved {
            self.auto_fit = false;
        }
        moved
    }

    /// Centres the viewport on `world` design coordinates, clamped to graph reach.
    pub(super) fn pan_to_world_center(&mut self, world: (f32, f32)) -> bool {
        let before = self.pan;
        let k = self.scale();
        let center = self.center();
        self.pan = (center.0 - world.0 * k, center.1 - world.1 * k);
        self.clamp();
        let moved = self.pan != before;
        if moved {
            self.auto_fit = false;
        }
        moved
    }

    /// A wheel pans only along axes the graph overflows, so one over a
    /// fitted graph still scrolls the page. Whether the wheel was taken: once
    /// the graph is at its edge the wheel passes on, and the page scrolls.
    fn wheel_pan(&mut self, dx: f32, dy: f32) -> bool {
        let (width, height) = self.extent();
        let dx = if width > self.size.0 + 0.5 { dx } else { 0.0 };
        let dy = if height > self.size.1 + 0.5 { dy } else { 0.0 };
        if dx == 0.0 && dy == 0.0 {
            return false;
        }
        self.pan_by(dx, dy)
    }

    /// Zooms to `zoom`, clamped, keeping the graph point under `anchor`
    /// still. Whether the zoom changed.
    fn zoom_to(&mut self, zoom: f32, anchor: (f32, f32)) -> bool {
        if !zoom.is_finite() {
            return false;
        }
        let zoom = zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if (zoom - self.zoom).abs() < ZOOM_EPSILON {
            return false;
        }
        let world = self.to_world(anchor);
        self.zoom = zoom;
        let k = self.scale();
        self.pan = (anchor.0 - world.0 * k, anchor.1 - world.1 * k);
        self.clamp();
        self.auto_fit = false;
        true
    }

    /// Fluid continuous zoom by multiplicative `factor` around `anchor`.
    fn zoom_by_factor(&mut self, factor: f32, anchor: (f32, f32)) -> bool {
        if !factor.is_finite() || factor <= 0.0 {
            return false;
        }
        self.zoom_to(self.zoom * factor, anchor)
    }

    fn step_zoom(&mut self, step: ZoomStep, anchor: (f32, f32)) -> bool {
        self.zoom_to(next_zoom(self.zoom, step), anchor)
    }

    /// Takes the well's size and the UI scale from a layout. While following
    /// the graph it refits; otherwise the graph point at the centre stays
    /// there. Whether a frame drawn before this is now out of date.
    fn measure(&mut self, size: (f32, f32), ui: f32) -> bool {
        if self.size == size && self.ui == ui {
            return false;
        }
        let before = *self;
        let anchor = (self.is_measured() && !self.auto_fit).then(|| self.to_world(self.center()));
        self.size = size;
        self.ui = ui;
        if let Some(world) = anchor {
            let k = self.scale();
            let (x, y) = self.center();
            self.pan = (x - world.0 * k, y - world.1 * k);
            self.clamp();
        } else {
            self.fit();
        }
        !before.is_measured()
            || self.pan != before.pan
            || self.zoom != before.zoom
            || self.ui != before.ui
    }

    /// A new layout: refits when asked to or while following the graph.
    fn set_content(&mut self, content: (f32, f32), refit: bool) {
        self.content = content;
        if refit || self.auto_fit {
            self.fit();
        } else {
            self.clamp();
        }
    }
}

/// Computes a smooth continuous multiplicative zoom factor from a Ctrl/Cmd+wheel
/// or trackpad pinch scroll event.
fn continuous_zoom_factor(event: &ScrollWheelEvent) -> Option<f32> {
    let exponent = match event.delta {
        ScrollDelta::Pixels(pixels) => {
            let dy = f32::from(pixels.y);
            if dy.abs() < f32::EPSILON {
                return None;
            }
            (dy * CONTINUOUS_PIXEL_ZOOM_RATE).clamp(-0.6, 0.6)
        }
        ScrollDelta::Lines(lines) => {
            if lines.y.abs() < f32::EPSILON {
                return None;
            }
            (lines.y * CONTINUOUS_LINE_ZOOM_RATE).clamp(-0.6, 0.6)
        }
    };
    Some(exponent.exp())
}

/// The next stop from `zoom` in `step`'s direction, pinned at the ends.
fn next_zoom(zoom: f32, step: ZoomStep) -> f32 {
    match step {
        ZoomStep::In => ZOOM_STEPS
            .into_iter()
            .find(|&stop| stop > zoom + ZOOM_EPSILON)
            .unwrap_or(MAX_ZOOM),
        ZoomStep::Out => ZOOM_STEPS
            .into_iter()
            .rev()
            .find(|&stop| stop < zoom - ZOOM_EPSILON)
            .unwrap_or(MIN_ZOOM),
    }
}

/// A node's card in the well.
fn node_rect(viewport: &Viewport, node: &DagNode) -> Rect {
    let (x, y) = viewport.to_screen((node.x, node.y));
    let k = viewport.scale();
    Rect {
        x,
        y,
        w: node.width * k,
        h: node.height * k,
    }
}

/// The node whose card covers `local`, a point in the well.
fn node_at(viewport: &Viewport, dag: &WorkflowDag, local: (f32, f32)) -> Option<usize> {
    dag.nodes
        .iter()
        .find(|node| node_rect(viewport, node).contains(local))
        .map(|node| node.index)
}

/// What lies on paths through one node: everything it waits on, everything
/// waiting on it, and the edges between them. An edge from an ancestor
/// straight to a descendant bypasses the node, so it is not on such a path.
#[derive(Debug, PartialEq)]
struct PathHighlight {
    nodes: Vec<bool>,
    edges: Vec<bool>,
}

fn path_highlight(dag: &WorkflowDag, focus: usize) -> Option<PathHighlight> {
    let node = dag.nodes.get(focus)?;
    let mut upstream = vec![false; dag.nodes.len()];
    let mut downstream = upstream.clone();
    for (marks, others) in [
        (&mut upstream, &node.ancestors),
        (&mut downstream, &node.descendants),
    ] {
        for &index in others.iter().chain([&node.index]) {
            if let Some(mark) = marks.get_mut(index) {
                *mark = true;
            }
        }
    }
    let on = |marks: &[bool], index: usize| marks.get(index).copied().unwrap_or(false);
    let edges = dag
        .edges
        .iter()
        .map(|edge| {
            (on(&upstream, edge.from) && on(&upstream, edge.to))
                || (on(&downstream, edge.from) && on(&downstream, edge.to))
        })
        .collect();
    let nodes = upstream
        .iter()
        .zip(&downstream)
        .map(|(up, down)| *up || *down)
        .collect();
    Some(PathHighlight { nodes, edges })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EdgeTone {
    Normal,
    Failure,
    Running,
    Dimmed,
    Highlight,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct EdgeStroke {
    /// The edge's index in the layout, and so in its routes.
    pub(super) edge: usize,
    pub(super) tone: EdgeTone,
}

fn node_has_failure(node: &DagNode) -> bool {
    node_jobs(node)
        .iter()
        .any(|job| job_state(job).is_failure())
}

fn node_is_in_progress(node: &DagNode) -> bool {
    node_jobs(node)
        .iter()
        .any(|job| job_state(job) == ActionState::InProgress)
}

/// Dominant status of a node for minimap tinting (failure > in-progress > waiting/queued > success).
pub(super) fn node_dominant_state(node: &DagNode) -> ActionState {
    let jobs = node_jobs(node);
    if jobs.iter().any(|job| job_state(job).is_failure()) {
        return ActionState::Failure;
    }
    if jobs
        .iter()
        .any(|job| job_state(job) == ActionState::InProgress)
    {
        return ActionState::InProgress;
    }
    if jobs
        .iter()
        .any(|job| job_state(job) == ActionState::Waiting)
    {
        return ActionState::Waiting;
    }
    if jobs.iter().any(|job| job_state(job) == ActionState::Queued) {
        return ActionState::Queued;
    }
    jobs.first().map(job_state).unwrap_or(ActionState::Neutral)
}

/// Every edge in paint order: resting/dimmed first, semantic failure/running
/// edges next, and the highlighted dependency path last so it lies on top.
fn edge_strokes(dag: &WorkflowDag, highlight: Option<&PathHighlight>) -> Vec<EdgeStroke> {
    let mut strokes: Vec<_> = dag
        .edges
        .iter()
        .enumerate()
        .map(|(index, edge)| {
            let tone = match highlight {
                Some(path) if path.edges.get(index) == Some(&true) => EdgeTone::Highlight,
                Some(_) => EdgeTone::Dimmed,
                None => {
                    let from_failed = dag.nodes.get(edge.from).is_some_and(node_has_failure);
                    let to_running = dag.nodes.get(edge.to).is_some_and(node_is_in_progress);
                    if from_failed {
                        EdgeTone::Failure
                    } else if to_running {
                        EdgeTone::Running
                    } else {
                        EdgeTone::Normal
                    }
                }
            };
            EdgeStroke { edge: index, tone }
        })
        .collect();
    strokes.sort_by_key(|stroke| match stroke.tone {
        EdgeTone::Dimmed | EdgeTone::Normal => 0_u8,
        EdgeTone::Failure | EdgeTone::Running => 1_u8,
        EdgeTone::Highlight => 2_u8,
    });
    strokes
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Port {
    pub(super) at: (f32, f32),
    pub(super) lit: bool,
}

/// The dots where edges meet cards: a node's input when something feeds it,
/// its output when something waits on it. A port is lit when a highlighted
/// edge ends there.
fn ports(dag: &WorkflowDag, highlight: Option<&PathHighlight>) -> Vec<Port> {
    let mut inputs = vec![None; dag.nodes.len()];
    let mut outputs = inputs.clone();
    for (index, edge) in dag.edges.iter().enumerate() {
        let lit = highlight.is_some_and(|path| path.edges.get(index) == Some(&true));
        for (slots, node) in [(&mut inputs, edge.to), (&mut outputs, edge.from)] {
            if let Some(slot) = slots.get_mut(node) {
                *slot = Some(slot.unwrap_or(false) || lit);
            }
        }
    }
    dag.nodes
        .iter()
        .zip(inputs.into_iter().zip(outputs))
        .flat_map(|(node, (input, output))| {
            [
                input.map(|lit| Port {
                    at: node.in_port,
                    lit,
                }),
                output.map(|lit| Port {
                    at: node.out_port,
                    lit,
                }),
            ]
        })
        .flatten()
        .collect()
}

fn job_state(job: &RuntimeJobInput) -> ActionState {
    ActionState::from_api(&job.status, job.conclusion.as_deref())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        })
}

/// How long a job ran, or has run so far while it is live.
fn job_duration(job: &RuntimeJobInput, now: i64) -> Option<i64> {
    if job_state(job).is_active() {
        let started = parse_timestamp(job.started_at.as_deref()?)?;
        Some((now - started).max(0))
    } else {
        duration_between(job.started_at.as_deref(), job.completed_at.as_deref())
    }
}

fn job_tooltip(job: &RuntimeJobInput, now: i64) -> SharedString {
    let state = job_state(job).label();
    let step_suffix = if job_state(job) == ActionState::InProgress && job.steps_total > 0 {
        format!(" · {}/{} steps", job.steps_done, job.steps_total)
    } else {
        String::new()
    };
    match job_duration(job, now) {
        Some(secs) => format!(
            "{}\n{state} · {}{step_suffix}",
            job.name,
            format_duration_secs(secs)
        ),
        None => format!("{}\n{state}{step_suffix}", job.name),
    }
    .into()
}

fn group_tooltip(group_label: &str, count: usize) -> SharedString {
    format!(
        "{group_label} · {count} job{}",
        if count == 1 { "" } else { "s" }
    )
    .into()
}

/// A card's words, formatted once a second at most rather than every frame.
#[derive(Clone, Debug, PartialEq)]
struct JobText {
    name: SharedString,
    duration: Option<SharedString>,
    steps: Option<SharedString>,
    tooltip: SharedString,
}

impl JobText {
    fn new(job: &RuntimeJobInput, now: i64) -> Self {
        let steps = (job_state(job) == ActionState::InProgress && job.steps_total > 0)
            .then(|| format!("{}/{}", job.steps_done, job.steps_total).into());
        Self {
            name: job.name.clone().into(),
            duration: job_duration(job, now).map(|secs| format_duration_secs(secs).into()),
            steps,
            tooltip: job_tooltip(job, now),
        }
    }
}

/// The lit path and what is painted under and over the cards, for one
/// layout and one focused node.
#[derive(Default)]
struct Geometry {
    key: Option<(u64, Option<usize>)>,
    highlight: Option<PathHighlight>,
    strokes: Rc<[EdgeStroke]>,
    ports: Rc<[Port]>,
}

/// Every card's words, for one layout and, while a duration counts up, one
/// second.
#[derive(Default)]
struct CardText {
    key: Option<(u64, Option<i64>)>,
    jobs: HashMap<u64, JobText>,
    /// A matrix tab's tooltip, by node.
    groups: Vec<Option<SharedString>>,
}

/// What a frame derives from the layout, kept across the redraws a turning
/// spinner asks for at display rate. It is all in design pixels, so panning
/// and zooming reuse it too; the painters apply the transform.
#[derive(Default)]
struct RenderCache {
    geometry: Geometry,
    text: CardText,
}

impl RenderCache {
    fn refresh(
        &mut self,
        dag: &WorkflowDag,
        revision: u64,
        focus: Option<usize>,
        now: i64,
        live: bool,
    ) {
        let key = Some((revision, focus));
        if self.geometry.key != key {
            let highlight = focus.and_then(|focus| path_highlight(dag, focus));
            self.geometry = Geometry {
                key,
                strokes: edge_strokes(dag, highlight.as_ref()).into(),
                ports: ports(dag, highlight.as_ref()).into(),
                highlight,
            };
        }
        // Finished and queued jobs read the same at any time.
        let key = Some((revision, live.then_some(now)));
        if self.text.key != key {
            self.text = CardText {
                key,
                jobs: dag
                    .nodes
                    .iter()
                    .flat_map(node_jobs)
                    .map(|job| (job.id, JobText::new(job, now)))
                    .collect(),
                groups: dag
                    .nodes
                    .iter()
                    .map(|node| match &node.kind {
                        DagNodeKind::Single(_) => None,
                        DagNodeKind::Matrix { group_label, jobs } => {
                            Some(group_tooltip(group_label, jobs.len()))
                        }
                    })
                    .collect(),
            };
        }
    }
}

fn node_jobs(node: &DagNode) -> &[RuntimeJobInput] {
    match &node.kind {
        DagNodeKind::Single(job) => std::slice::from_ref(job),
        DagNodeKind::Matrix { jobs, .. } => jobs,
    }
}

fn node_of_job(dag: &WorkflowDag, job_id: u64) -> Option<usize> {
    dag.nodes
        .iter()
        .find(|node| node_jobs(node).iter().any(|job| job.id == job_id))
        .map(|node| node.index)
}

/// Ordered list of all job IDs in visual layout order (column, then y, then leg).
fn ordered_job_ids(dag: &WorkflowDag) -> Vec<u64> {
    let mut nodes: Vec<&DagNode> = dag.nodes.iter().collect();
    nodes.sort_by(|a, b| a.column.cmp(&b.column).then(a.y.total_cmp(&b.y)));
    nodes
        .into_iter()
        .flat_map(node_jobs)
        .map(|job| job.id)
        .collect()
}

/// Whether a duration on the canvas is still counting up.
fn runs_live(dag: &WorkflowDag) -> bool {
    dag.nodes
        .iter()
        .flat_map(node_jobs)
        .any(|job| job_state(job).is_active() && job.started_at.is_some())
}

fn card_colors(palette: FlowPalette, selected: bool, hovered: bool, on_path: bool) -> (Rgba, Rgba) {
    let bg = if selected {
        palette.card_selected_bg
    } else if hovered {
        palette.card_hover_bg
    } else {
        palette.card_bg
    };
    let border = if selected {
        palette.card_selected_border
    } else if hovered || on_path {
        palette.card_hover_border
    } else {
        palette.card_border
    };
    (bg, border)
}

/// Builds the DAG card shadow stack: subtle elevation at rest, lifted
/// `ElevationLevel::Floating` on hover/selection, plus a zero-animation static
/// outer status halo while `state == ActionState::InProgress`.
fn card_shadows(
    theme: AppTheme,
    state: ActionState,
    state_color: Rgba,
    elevated: bool,
) -> Vec<BoxShadow> {
    let mut shadows = elevation_shadows(
        theme,
        if elevated {
            ElevationLevel::Popover
        } else {
            ElevationLevel::Floating
        },
    );
    if state == ActionState::InProgress {
        shadows.push(BoxShadow {
            color: with_alpha(state_color, if theme.is_dark { 0.34 } else { 0.22 }).into(),
            offset: point(px(0.0), px(0.0)),
            blur_radius: px(10.0),
            spread_radius: px(1.5),
            inset: false,
        });
    }
    shadows
}

fn local(position: Point<Pixels>, origin: Point<Pixels>) -> (f32, f32) {
    let offset = position - origin;
    (offset.x.into(), offset.y.into())
}

/// What every card in one frame is drawn with.
#[derive(Clone, Copy)]
struct Frame<'a> {
    theme: AppTheme,
    scale: UiScale,
    palette: FlowPalette,
    viewport: Viewport,
    now: i64,
    path: Option<&'a [bool]>,
    text: &'a CardText,
}

impl Frame<'_> {
    fn on_path(&self, index: usize) -> bool {
        self.path
            .is_some_and(|nodes| nodes.get(index).copied().unwrap_or(false))
    }

    fn text(&self, design_px: f32) -> Pixels {
        self.scale.ui_text(design_px) * self.viewport.zoom
    }

    /// A design length at this frame's zoom and UI scale.
    fn length(&self, design_px: f32) -> Pixels {
        px(design_px * self.viewport.scale())
    }

    /// The job's words from the cache; formatted afresh only for a job the
    /// cache does not know.
    fn job_text(&self, job: &RuntimeJobInput) -> JobText {
        self.text
            .jobs
            .get(&job.id)
            .cloned()
            .unwrap_or_else(|| JobText::new(job, self.now))
    }

    fn meta_readout(&self, text: &JobText) -> Option<Div> {
        if text.duration.is_none() && text.steps.is_none() {
            return None;
        }
        let mut row = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(self.length(5.0))
            .font_family(UI_MONOSPACE_FONT_FAMILY)
            .font_features(tabular_numerals_features(false))
            .text_size(self.text(TypeScale::CAPTION))
            .text_color(self.palette.duration_text);
        if let Some(steps) = &text.steps {
            row = row.child(steps.clone());
        }
        if let Some(duration) = &text.duration {
            row = row.child(duration.clone());
        }
        Some(row)
    }

    /// A state glyph, a truncating name and right-aligned tabular step/duration readouts.
    fn job_content(&self, job: &RuntimeJobInput, text: JobText) -> [Option<AnyElement>; 3] {
        let meta = self.meta_readout(&text).map(IntoElement::into_any_element);
        [
            Some(job_state(job).indicator(
                ("flow-job-state", job.id),
                self.theme,
                STATE_ICON * self.viewport.scale(),
            )),
            Some(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(self.theme.colors.foreground.primary)
                    .child(text.name)
                    .into_any_element(),
            ),
            meta,
        ]
    }

    /// Thin `2px` bottom step-progress bar for in-progress jobs, inset inside
    /// `corner_radius` so it never protrudes past GPUI's squircle corners.
    fn step_progress_bar(
        &self,
        job: &RuntimeJobInput,
        accent: Rgba,
        corner_radius: f32,
    ) -> Option<Div> {
        if job_state(job) != ActionState::InProgress || job.steps_total == 0 {
            return None;
        }
        let fraction = (f32::from(job.steps_done) / f32::from(job.steps_total)).clamp(0.0, 1.0);
        let inset = self.length(corner_radius.max(6.0));
        let mut filled = div()
            .h_full()
            .rounded_full()
            .bg(accent)
            .when(fraction > 0.0, |bar| bar.min_w(px(2.0)));
        filled.style().flex_grow = Some(fraction);
        filled.style().flex_shrink = Some(0.0);
        filled.style().flex_basis = Some(gitcomet_ui_kit::gpui::relative(0.0).into());
        let mut rest = div().h_full();
        rest.style().flex_grow = Some(1.0 - fraction);
        rest.style().flex_shrink = Some(0.0);
        rest.style().flex_basis = Some(gitcomet_ui_kit::gpui::relative(0.0).into());
        Some(
            div()
                .absolute()
                .left(inset)
                .right(inset)
                .bottom(self.length(2.0))
                .h(self.length(STEP_PROGRESS_HEIGHT_PX).max(px(1.5)))
                .rounded_full()
                .flex()
                .bg(with_alpha(
                    accent,
                    if self.theme.is_dark { 0.22 } else { 0.16 },
                ))
                .child(filled)
                .child(rest),
        )
    }
}

/// The workflow graph of one run, as GitHub draws it.
pub struct FlowCanvas {
    dag: WorkflowDag,
    /// How each of the layout's edges runs, in its order.
    routes: Rc<[EdgeRoute]>,
    /// Counts layouts; keys the render cache.
    revision: u64,
    /// Whether a duration on the canvas is counting up.
    live: bool,
    selected_job_id: Option<u64>,
    hovered_node: Option<usize>,
    pub(super) viewport: Viewport,
    /// The pointer's window position while the canvas is dragged.
    pub(super) drag: Option<Point<Pixels>>,
    /// Whether the user is currently dragging inside the bottom-left minimap.
    pub(super) minimap_dragging: bool,
    /// User-toggled minimap collapse state (auto-shows when overflowing unless collapsed).
    minimap_collapsed: bool,
    /// Focus handle enabling keyboard zoom and job stepping when canvas is focused.
    focus_handle: FocusHandle,
    /// The well's window position at its last layout.
    origin: Point<Pixels>,
    /// Repaints once a second while a running job's duration counts up.
    ticker: Option<Task<()>>,
    /// Out of sight: the ticker stays off until the canvas is shown again.
    suspended: bool,
    cache: RenderCache,
}

impl EventEmitter<JobSelected> for FlowCanvas {}

impl FlowCanvas {
    pub fn new(dag: WorkflowDag, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            viewport: Viewport::new((dag.canvas_width, dag.canvas_height)),
            routes: edge_routes(&dag).into(),
            revision: 0,
            live: runs_live(&dag),
            dag,
            selected_job_id: None,
            hovered_node: None,
            drag: None,
            minimap_dragging: false,
            minimap_collapsed: false,
            focus_handle: cx.focus_handle(),
            origin: Point::default(),
            ticker: None,
            suspended: false,
            cache: RenderCache::default(),
        };
        this.sync_ticker(cx);
        this
    }

    /// A new layout of the run. `reset_viewport` refits it; otherwise the
    /// view stays where the user left it, or keeps following the graph if
    /// they never moved it.
    pub fn set_dag(&mut self, dag: WorkflowDag, reset_viewport: bool, cx: &mut Context<Self>) {
        self.minimap_dragging = false;
        self.viewport
            .set_content((dag.canvas_width, dag.canvas_height), reset_viewport);
        if self
            .hovered_node
            .is_some_and(|index| index >= dag.nodes.len())
        {
            self.hovered_node = None;
        }
        self.routes = edge_routes(&dag).into();
        self.live = runs_live(&dag);
        self.dag = dag;
        self.revision = self.revision.wrapping_add(1);
        self.sync_ticker(cx);
        cx.notify();
    }

    /// Stops the once-a-second repaint of live durations at once while the
    /// canvas is out of sight; back in sight, live durations tick again
    /// straight away.
    pub fn set_suspended(&mut self, suspended: bool, cx: &mut Context<Self>) {
        self.suspended = suspended;
        if suspended {
            self.ticker = None;
        } else {
            self.sync_ticker(cx);
            if self.live {
                cx.notify();
            }
        }
    }

    pub fn set_selected_job(&mut self, job_id: Option<u64>, cx: &mut Context<Self>) {
        if self.selected_job_id != job_id {
            self.selected_job_id = job_id;
            cx.notify();
        }
    }

    pub fn zoom_in(&mut self, cx: &mut Context<Self>) {
        self.minimap_dragging = false;
        let center = self.viewport.center();
        if self.viewport.step_zoom(ZoomStep::In, center) {
            cx.notify();
        }
    }

    pub fn zoom_out(&mut self, cx: &mut Context<Self>) {
        self.minimap_dragging = false;
        let center = self.viewport.center();
        if self.viewport.step_zoom(ZoomStep::Out, center) {
            cx.notify();
        }
    }

    pub fn fit_to_viewport(&mut self, cx: &mut Context<Self>) {
        self.minimap_dragging = false;
        self.viewport.fit();
        cx.notify();
    }

    fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        self.minimap_dragging = false;
        let center = self.viewport.center();
        if self.viewport.zoom_to(1.0, center) {
            cx.notify();
        }
    }

    fn toggle_minimap(&mut self, cx: &mut Context<Self>) {
        self.minimap_dragging = false;
        self.minimap_collapsed = !self.minimap_collapsed;
        cx.notify();
    }

    fn on_select_job(&mut self, job_id: u64, _window: &mut Window, cx: &mut Context<Self>) {
        self.selected_job_id = Some(job_id);
        cx.emit(JobSelected { job_id });
        cx.notify();
    }

    fn step_selected_job(&mut self, delta: isize, cx: &mut Context<Self>) -> bool {
        let ids = ordered_job_ids(&self.dag);
        if ids.is_empty() {
            return false;
        }
        let next_idx = match self
            .selected_job_id
            .and_then(|current| ids.iter().position(|&id| id == current))
        {
            Some(idx) => {
                let len = ids.len() as isize;
                ((idx as isize + delta).rem_euclid(len)) as usize
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    ids.len() - 1
                }
            }
        };
        let next_id = ids[next_idx];
        self.selected_job_id = Some(next_id);
        if self.viewport.is_measured()
            && let Some(node) = self.dag.nodes.iter().find(|node| match &node.kind {
                DagNodeKind::Single(job) => job.id == next_id,
                DagNodeKind::Matrix { jobs, .. } => jobs.iter().any(|j| j.id == next_id),
            })
        {
            let rect = node_rect(&self.viewport, node);
            if !rect.overlaps(&self.viewport.bounds()) {
                self.viewport
                    .pan_to_world_center((node.x + node.width * 0.5, node.y + node.height * 0.5));
            }
        }
        cx.emit(JobSelected { job_id: next_id });
        cx.notify();
        true
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        if event.keystroke.modifiers.control
            || event.keystroke.modifiers.platform
            || event.keystroke.modifiers.alt
        {
            return;
        }
        let handled = match event.keystroke.key.as_str() {
            "+" | "=" => {
                self.zoom_in(cx);
                true
            }
            "-" | "_" => {
                self.zoom_out(cx);
                true
            }
            "0" => {
                self.reset_zoom(cx);
                true
            }
            "f" | "F" => {
                self.fit_to_viewport(cx);
                true
            }
            "right" | "down" => self.step_selected_job(1, cx),
            "left" | "up" => self.step_selected_job(-1, cx),
            _ => false,
        };
        if handled {
            cx.stop_propagation();
        }
    }

    fn set_hovered(&mut self, index: usize, hovered: bool, cx: &mut Context<Self>) {
        let next = if hovered {
            Some(index)
        } else if self.hovered_node == Some(index) {
            None
        } else {
            return;
        };
        if self.hovered_node != next {
            self.hovered_node = next;
            cx.notify();
        }
    }

    fn sync_ticker(&mut self, cx: &mut Context<Self>) {
        if self.suspended || !self.live {
            self.ticker = None;
        } else if self.ticker.is_none() {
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

    /// The node whose paths light up: the hovered one, else the selected
    /// job's.
    fn focus(&self) -> Option<usize> {
        self.hovered_node.or_else(|| {
            self.selected_job_id
                .and_then(|job_id| node_of_job(&self.dag, job_id))
        })
    }

    fn render_header(&self, theme: AppTheme, scale: UiScale) -> Div {
        let colors = theme.colors;
        let file = if self.dag.workflow_file_name.is_empty() {
            self.dag
                .workflow_name
                .clone()
                .unwrap_or_else(|| "Workflow".into())
        } else {
            self.dag.workflow_file_name.clone()
        };
        let triggers = (!self.dag.triggers.is_empty()).then(|| {
            div()
                .min_w_0()
                .truncate()
                .child(format!("on: {}", self.dag.triggers.join(", ")))
        });
        let note = (!self.dag.yaml_loaded).then(|| {
            const NOTE: &str = "Showing job list (workflow YAML unavailable)";
            pill(theme, scale, NOTE, colors.foreground.secondary)
                .block()
                .flex_shrink(1.0)
                .min_w_0()
                .truncate()
                .id("flow-yaml-note")
                .debug_selector(|| "flow-yaml-note".into())
                .gitcomet_tooltip(
                    theme,
                    self.dag
                        .parse_warning
                        .clone()
                        .unwrap_or_else(|| NOTE.into())
                        .into(),
                )
        });
        let subtitle = (triggers.is_some() || note.is_some()).then(|| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(colors.foreground.secondary)
                .children(triggers)
                .children(note)
        });
        let title = div()
            .min_w_0()
            .truncate()
            .text_size(theme.ui_text(TypeScale::BODY_SM))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(colors.foreground.primary)
            .child(file);
        div()
            .flex()
            .flex_none()
            .flex_col()
            .gap_0p5()
            .min_w_0()
            .child(title)
            .children(subtitle)
    }

    /// Floating bottom-right HUD pill overlaid on the canvas well.
    fn render_floating_hud(
        &self,
        theme: AppTheme,
        scale: UiScale,
        palette: FlowPalette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let glyph = |path: &'static str| {
            icon(
                path,
                theme.colors.foreground.secondary,
                scale.scale_f32(14.0),
            )
        };
        let zoom = self.viewport.zoom;
        let percent = if self.viewport.is_measured() {
            format!("{}%", (zoom * 100.0).round() as u32)
        } else {
            String::new()
        };
        let hud_bg = composite_over(
            palette.canvas_bg,
            with_alpha(
                theme.colors.surface.raised,
                if theme.is_dark { 0.94 } else { 0.96 },
            ),
        );
        let overflows = self.viewport.overflows();
        let minimap_icon = if self.minimap_collapsed {
            "icons/eye.svg"
        } else {
            "icons/eye_off.svg"
        };
        let minimap_tip = if self.minimap_collapsed {
            "Show minimap"
        } else {
            "Hide minimap"
        };

        div()
            .id("flow-toolbar")
            .debug_selector(|| "flow-toolbar".into())
            .absolute()
            .right(scale.px(12.0))
            .bottom(scale.px(12.0))
            .flex()
            .flex_none()
            .items_center()
            .gap_0p5()
            .p(scale.px(3.0))
            .rounded(scale.px(theme.radii.popover))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(theme.colors.stroke.hairline)
            .bg(hud_bg)
            .shadow(elevation_shadows(theme, ElevationLevel::Popover))
            .cursor(CursorStyle::Arrow)
            .occlude()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_scroll_wheel(|_, _, cx| {
                cx.stop_propagation();
            })
            .when(overflows, |hud| {
                hud.child(
                    Button::new("flow-minimap-toggle", "")
                        .start_slot(glyph(minimap_icon))
                        .style(ButtonStyle::Subtle)
                        .on_click(theme, cx, |this, _, _, cx| this.toggle_minimap(cx))
                        .gitcomet_tooltip(theme, minimap_tip.into()),
                )
            })
            .child(
                Button::new("flow-zoom-out", "")
                    .start_slot(glyph("icons/minus.svg"))
                    .style(ButtonStyle::Subtle)
                    .disabled(zoom <= MIN_ZOOM + ZOOM_EPSILON)
                    .on_click(theme, cx, |this, _, _, cx| this.zoom_out(cx))
                    .gitcomet_tooltip(theme, "Zoom out (-)".into()),
            )
            .child(
                Button::new("flow-zoom-reset", percent)
                    .style(ButtonStyle::Subtle)
                    .on_click(theme, cx, |this, _, _, cx| this.reset_zoom(cx))
                    .min_w(scale.px(52.0))
                    .font_features(tabular_numerals_features(false))
                    .gitcomet_tooltip(theme, "Reset to 100% (0)".into()),
            )
            .child(
                Button::new("flow-zoom-in", "")
                    .start_slot(glyph("icons/plus.svg"))
                    .style(ButtonStyle::Subtle)
                    .disabled(zoom >= MAX_ZOOM - ZOOM_EPSILON)
                    .on_click(theme, cx, |this, _, _, cx| this.zoom_in(cx))
                    .gitcomet_tooltip(theme, "Zoom in (+)".into()),
            )
            .child(
                Button::new("flow-zoom-fit", "Fit")
                    .style(ButtonStyle::Subtle)
                    .on_click(theme, cx, |this, _, _, cx| this.fit_to_viewport(cx))
                    .gitcomet_tooltip(
                        theme,
                        "Fit the graph to the view (F, or double-click the canvas)".into(),
                    ),
            )
            .into_any_element()
    }

    /// Draws from the render cache, which [`Render::render`] has just
    /// brought up to date.
    fn render_well(
        &self,
        theme: AppTheme,
        scale: UiScale,
        palette: FlowPalette,
        now: i64,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ui = scale.scale_f32(1.0);
        let viewport = self.viewport;
        let entity = cx.entity();
        let radius = theme.radii.panel;
        let natural = (self.dag.canvas_height + 2.0 * FIT_MARGIN) * ui;
        let natural = natural.clamp(WELL_MIN_HEIGHT * ui, WELL_MAX_HEIGHT * ui);

        let geometry = &self.cache.geometry;
        let routes = self.routes.clone();
        let strokes = geometry.strokes.clone();
        let ports = geometry.ports.clone();

        let measure = entity.clone();
        let listen = entity;
        let ground = canvas(
            move |bounds, window, cx| {
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                let size = (f32::from(bounds.size.width), f32::from(bounds.size.height));
                let stale = measure.update(cx, |this, _| {
                    this.origin = bounds.origin;
                    this.viewport.measure(size, ui)
                });
                // A notify while drawing is dropped; the next frame redraws
                // the cards at the measured transform.
                if stale {
                    window.request_animation_frame();
                }
                hitbox
            },
            move |bounds, hitbox, window, _| {
                paint_grid(bounds, viewport, palette.canvas_grid_dot, radius, window);
                if viewport.is_measured() {
                    paint_edges(bounds, viewport, &routes, &strokes, palette, window);
                }
                listen_to_pointer(listen, hitbox, window);
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        let frame = Frame {
            theme,
            scale,
            palette,
            viewport,
            now,
            path: geometry
                .highlight
                .as_ref()
                .map(|path| path.nodes.as_slice()),
            text: &self.cache.text,
        };
        let cards: Vec<AnyElement> = if viewport.is_measured() {
            self.dag
                .nodes
                .iter()
                .filter(|node| node_rect(&viewport, node).overlaps(&viewport.bounds()))
                .map(|node| self.render_node(node, &frame, cx))
                .collect()
        } else {
            Vec::new()
        };
        let empty = self.dag.nodes.is_empty().then(|| {
            div()
                .absolute()
                .top_0()
                .left_0()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_size(theme.ui_text(TypeScale::BODY_SM))
                .text_color(theme.colors.foreground.secondary)
                .child("No jobs in this run yet")
        });
        let show_minimap =
            viewport.is_measured() && viewport.overflows() && !self.minimap_collapsed;
        let minimap =
            show_minimap.then(|| render_minimap(&self.dag, viewport, theme, scale, palette, cx));
        let hud = self.render_floating_hud(theme, scale, palette, cx);

        div()
            .id("flow-canvas-well")
            .debug_selector(|| "flow-canvas-well".into())
            .track_focus(&self.focus_handle)
            .relative()
            .w_full()
            .min_w_0()
            .flex_grow_1()
            .flex_basis(px(natural))
            .min_h(px(WELL_MIN_HEIGHT * ui))
            .overflow_hidden()
            .rounded(px(radius))
            .rounded_smoothing_ios()
            .bg(palette.canvas_bg)
            .cursor(if self.drag.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            })
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                this.on_key_down(event, cx);
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    let at = local(event.position, this.origin);
                    if node_at(&this.viewport, &this.dag, at).is_some() {
                        return;
                    }
                    if event.click_count >= 2 {
                        this.drag = None;
                        this.viewport.fit();
                    } else {
                        this.drag = Some(event.position);
                    }
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
                if is_zoom_wheel(&event.modifiers) {
                    return;
                }
                let delta = event.delta.pixel_delta(window.line_height());
                let (dx, dy) = if event.modifiers.shift && delta.x == px(0.0) {
                    (delta.y, px(0.0))
                } else {
                    (delta.x, delta.y)
                };
                if this.viewport.wheel_pan(dx.into(), dy.into()) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .child(ground)
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .children(cards),
            )
            .when(viewport.is_measured(), |well| {
                well.child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, (), window, _| {
                            paint_ports(bounds, viewport, &ports, palette, window);
                        },
                    )
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full(),
                )
            })
            .children(empty)
            // The rim goes under the floating overlays and above panned cards.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .rounded(px(radius))
                    .rounded_smoothing_ios()
                    .border_1()
                    .border_color(theme.colors.stroke.default),
            )
            .children(minimap)
            .child(hud)
            .into_any_element()
    }

    fn render_node(&self, node: &DagNode, frame: &Frame, cx: &mut Context<Self>) -> AnyElement {
        match &node.kind {
            DagNodeKind::Single(job) => self.render_single(node, job, frame, cx),
            DagNodeKind::Matrix { group_label, jobs } => {
                self.render_matrix(node, group_label, jobs, frame, cx)
            }
        }
    }

    fn render_single(
        &self,
        node: &DagNode,
        job: &RuntimeJobInput,
        frame: &Frame,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let rect = node_rect(&frame.viewport, node);
        let index = node.index;
        let job_id = job.id;
        let selected = self.selected_job_id == Some(job_id);
        let hovered = self.hovered_node == Some(index);
        let state = job_state(job);
        let (_, state_color, _) = state.look(frame.theme);
        let (bg, border) = card_colors(frame.palette, selected, hovered, frame.on_path(index));
        let text = frame.job_text(job);
        let tooltip = text.tooltip.clone();
        let shadows = card_shadows(frame.theme, state, state_color, selected || hovered);
        let accent_bar = div()
            .absolute()
            .left(frame.length(3.0))
            .top(frame.length(6.0))
            .bottom(frame.length(6.0))
            .w(frame.length(CARD_ACCENT_BAR_PX).max(px(2.0)))
            .rounded_full()
            .bg(state_color);
        let progress = frame.step_progress_bar(job, state_color, frame.theme.radii.panel);

        div()
            .id(("flow-node", index))
            .debug_selector(|| format!("flow-node-{index}"))
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px(rect.w))
            .h(px(rect.h))
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(frame.length(CARD_GAP))
            .pl(frame.length(CARD_PAD_X + 2.0))
            .pr(frame.length(CARD_PAD_X))
            .rounded(frame.length(frame.theme.radii.panel))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(border)
            .bg(bg)
            .shadow(shadows)
            .cursor_pointer()
            .text_size(frame.text(TypeScale::BODY_SM))
            .child(accent_bar)
            .children(frame.job_content(job, text).into_iter().flatten())
            .children(progress)
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.set_hovered(index, *hovered, cx);
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.on_select_job(job_id, window, cx);
            }))
            .gitcomet_tooltip(frame.theme, tooltip)
            .into_any_element()
    }

    /// A matrix as GitHub draws one: a folder tab naming the group, fused to
    /// the top-left of a tray holding one row per leg.
    fn render_matrix(
        &self,
        node: &DagNode,
        group_label: &str,
        jobs: &[RuntimeJobInput],
        frame: &Frame,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Frame {
            theme,
            palette,
            viewport,
            ..
        } = *frame;
        let rect = node_rect(&viewport, node);
        let k = viewport.scale();
        let index = node.index;
        let header = FlowMetrics::MATRIX_HEADER_HEIGHT * k;
        // The tray's 1px rim sits inside its padding, so the first leg's
        // centre lands on the node's ports.
        let pad = (FlowMetrics::MATRIX_PAD_V * k - 1.0).max(0.0);
        let radius = frame.length(theme.radii.panel);
        let hovered = self.hovered_node == Some(index);
        let border = if hovered || frame.on_path(index) {
            palette.card_hover_border
        } else {
            palette.matrix_border
        };
        let dominant = node_dominant_state(node);
        let (_, dominant_color, _) = dominant.look(theme);
        let tray_shadows = card_shadows(theme, dominant, dominant_color, hovered);
        let rows: Vec<_> = jobs
            .iter()
            .map(|job| self.render_matrix_row(job, frame, cx))
            .collect();
        let tray = div()
            .absolute()
            .left_0()
            .top(px(header))
            .w_full()
            .h(px(rect.h - header))
            .flex()
            .flex_col()
            .pt(px(pad))
            .pb(px(pad))
            .rounded(radius)
            .rounded_tl(px(0.0))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(border)
            .bg(palette.matrix_bg)
            .shadow(tray_shadows)
            .children(rows);
        // One pixel taller than the header, the tab covers the tray's rim
        // beneath it, so the two read as one shape.
        let tab = div()
            .id(("flow-matrix-tab", index))
            .absolute()
            .left_0()
            .top_0()
            .h(px(header + 1.0))
            .max_w(px(rect.w * 0.85))
            .flex()
            .items_center()
            .px(frame.length(MATRIX_TAB_PAD_X))
            .rounded_t(radius)
            .rounded_smoothing_ios()
            .border_t_1()
            .border_l_1()
            .border_r_1()
            .border_color(border)
            .bg(palette.matrix_tab_bg)
            .text_size(frame.text(TypeScale::CAPTION))
            .font_weight(FontWeight::MEDIUM)
            .text_color(palette.matrix_tab_text)
            .child(div().min_w_0().truncate().child(group_label.to_owned()))
            .gitcomet_tooltip(
                theme,
                frame
                    .text
                    .groups
                    .get(index)
                    .cloned()
                    .flatten()
                    .unwrap_or_else(|| group_tooltip(group_label, jobs.len())),
            );
        div()
            .id(("flow-node", index))
            .debug_selector(|| format!("flow-node-{index}"))
            .absolute()
            .left(px(rect.x))
            .top(px(rect.y))
            .w(px(rect.w))
            .h(px(rect.h))
            .cursor(CursorStyle::Arrow)
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.set_hovered(index, *hovered, cx);
            }))
            .child(tray)
            .child(tab)
            .into_any_element()
    }

    fn render_matrix_row(
        &self,
        job: &RuntimeJobInput,
        frame: &Frame,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let job_id = job.id;
        let selected = self.selected_job_id == Some(job_id);
        let palette = frame.palette;
        let state = job_state(job);
        let (_, state_color, _) = state.look(frame.theme);
        let text = frame.job_text(job);
        let tooltip = text.tooltip.clone();
        let accent_bar = div()
            .absolute()
            .left(frame.length(3.0))
            .top(frame.length(4.0))
            .bottom(frame.length(4.0))
            .w(frame.length(CARD_ACCENT_BAR_PX).max(px(2.0)))
            .rounded_full()
            .bg(state_color);
        let progress = frame.step_progress_bar(job, state_color, frame.theme.radii.row);

        div()
            .id(("flow-job", job_id))
            .debug_selector(|| format!("flow-job-{job_id}"))
            .relative()
            .overflow_hidden()
            .flex_none()
            .h(frame.length(FlowMetrics::MATRIX_ROW_HEIGHT))
            .mx(frame.length(MATRIX_ROW_INSET))
            .flex()
            .items_center()
            .gap(frame.length(CARD_GAP))
            .pl(frame.length(CARD_PAD_X - MATRIX_ROW_INSET + 5.0))
            .pr(frame.length(CARD_PAD_X - MATRIX_ROW_INSET))
            .rounded(frame.length(frame.theme.radii.row))
            .rounded_smoothing_ios()
            .border_1()
            .map(|row| {
                if selected {
                    row.border_color(palette.card_selected_border)
                        .bg(palette.card_selected_bg)
                } else {
                    row.border_color(transparent_black())
                        .hover_style(|style| style.bg(palette.card_hover_bg))
                }
            })
            .cursor_pointer()
            .text_size(frame.text(TypeScale::BODY_SM))
            .child(accent_bar)
            .children(frame.job_content(job, text).into_iter().flatten())
            .children(progress)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.on_select_job(job_id, window, cx);
            }))
            .gitcomet_tooltip(frame.theme, tooltip)
            .into_any_element()
    }
}

impl Render for FlowCanvas {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = window_theme(window, cx);
        let scale = UiScale::current(cx);
        let palette = FlowPalette::for_theme(theme);
        let now = now_secs();
        let focus = self.focus();
        self.cache
            .refresh(&self.dag, self.revision, focus, now, self.live);
        div()
            .flex()
            .flex_col()
            .w_full()
            .h_full()
            .min_w_0()
            .gap(scale.px(10.0))
            .p(scale.px(12.0))
            .rounded(px(theme.radii.panel))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(theme.colors.stroke.default)
            .bg(palette.card_bg)
            .child(self.render_header(theme, scale))
            .child(self.render_well(theme, scale, palette, now, cx))
    }
}

/// Smooth continuous wheel/pinch zoom round the pointer, and a drag that holds
/// on outside the well until the button comes up.
fn listen_to_pointer(entity: Entity<FlowCanvas>, hitbox: Hitbox, window: &mut Window) {
    let zoom = entity.clone();
    on_zoom_wheel(window, hitbox, move |event, _, cx| {
        let Some(factor) = continuous_zoom_factor(event) else {
            return;
        };
        zoom.update(cx, |this, cx| {
            this.minimap_dragging = false;
            let anchor = local(event.position, this.origin);
            if this.viewport.zoom_by_factor(factor, anchor) {
                cx.notify();
            }
        });
    });
    let drag = entity.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
        if phase != DispatchPhase::Bubble {
            return;
        }
        drag.update(cx, |this, cx| {
            let Some(last) = this.drag else {
                return;
            };
            if event.dragging() {
                let delta = event.position - last;
                this.drag = Some(event.position);
                // Pinned against an edge, the graph stays put: no redraw.
                if this.viewport.pan_by(delta.x.into(), delta.y.into()) {
                    cx.notify();
                }
            } else {
                this.drag = None;
                cx.notify();
            }
        });
    });
    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
        if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
            entity.update(cx, |this, cx| {
                let cleared_drag = this.drag.take().is_some();
                this.minimap_dragging = false;
                if cleared_drag {
                    cx.notify();
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::minimap::MinimapProjection;
    use super::paint::{
        DETOUR_GAP, GRID_MIN_SPACING, GRID_SPACING, LOOP_MAX_BEND, circle_path, circle_segments,
        design_rect, edge_controls, free_lanes, grid_spacing, route_edge,
    };
    use super::*;
    use crate::actions::workflow_graph::{LayoutConfig, build_workflow_dag};
    use gitcomet_ui_kit::gpui::{Modifiers, TestAppContext, VisualTestContext, size};
    use gitcomet_ui_kit::test_support::refresh_and_draw;
    use std::cell::RefCell;
    use std::rc::Rc;

    const WORKFLOW: &str = r#"
name: Pull Request Checks
on: pull_request
jobs:
  setup:
    runs-on: ubuntu-latest
  lint:
    needs: setup
  test:
    needs: setup
    strategy:
      matrix:
        shard: [1, 2, 3]
  deploy:
    needs: [lint, test, setup]
"#;

    fn job(id: u64, name: &str) -> RuntimeJobInput {
        RuntimeJobInput {
            id,
            name: name.into(),
            status: "completed".into(),
            conclusion: Some("success".into()),
            started_at: Some("2026-11-28T22:11:27Z".into()),
            completed_at: Some("2026-11-28T22:12:31Z".into()),
            html_url: format!("https://github.com/owner/repo/actions/runs/1/job/{id}"),
            steps_done: 0,
            steps_total: 0,
        }
    }

    /// setup(0) → lint(1), test matrix(2) → deploy(3), plus setup → deploy.
    fn sample_dag() -> WorkflowDag {
        let names = [
            "setup", "lint", "test (1)", "test (2)", "test (3)", "deploy",
        ];
        let jobs: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(index, name)| job(index as u64 + 1, name))
            .collect();
        build_workflow_dag(
            Some(WORKFLOW),
            ".github/workflows/pull-request-checks.yml",
            &jobs,
            LayoutConfig::default(),
        )
    }

    fn empty_dag() -> WorkflowDag {
        build_workflow_dag(None, "", &[], LayoutConfig::default())
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-3
    }

    fn measured(content: (f32, f32), size: (f32, f32), ui: f32) -> Viewport {
        let mut viewport = Viewport::new(content);
        assert!(viewport.measure(size, ui));
        viewport
    }

    #[test]
    fn sample_dag_has_the_expected_shape() {
        let dag = sample_dag();
        assert_eq!(dag.nodes.len(), 4);
        assert!(matches!(dag.nodes[2].kind, DagNodeKind::Matrix { .. }));
        let edges: Vec<_> = dag.edges.iter().map(|edge| (edge.from, edge.to)).collect();
        assert_eq!(edges, [(0, 1), (0, 2), (0, 3), (1, 3), (2, 3)]);
    }

    #[test]
    fn fit_shrinks_a_wide_graph_into_the_well_and_centres_it() {
        let viewport = measured((1608.0, 400.0), (1000.0, 300.0), 1.0);
        let expected =
            ((1000.0 - 2.0 * FIT_MARGIN) / 1608.0).min((300.0 - 2.0 * FIT_MARGIN) / 400.0);
        assert!(close(viewport.zoom, expected));
        assert!(viewport.auto_fit);
        let (width, height) = viewport.extent();
        assert!(width <= 1000.0 - 2.0 * FIT_MARGIN + 1e-3);
        assert!(height <= 300.0 - 2.0 * FIT_MARGIN + 1e-3);
        assert!(close(viewport.pan.0, 1000.0 - width - viewport.pan.0));
        assert!(close(viewport.pan.1, 300.0 - height - viewport.pan.1));
    }

    #[test]
    fn fit_keeps_small_graphs_at_100_percent_and_huge_ones_at_the_floor() {
        let small = measured((300.0, 116.0), (1200.0, 400.0), 1.0);
        assert_eq!(small.zoom, FIT_MAX_ZOOM);
        assert!(close(small.pan.0, (1200.0 - 300.0) / 2.0));
        assert!(!small.overflows());

        let huge = measured((20_000.0, 9_000.0), (800.0, 300.0), 1.0);
        assert_eq!(huge.zoom, MIN_ZOOM);
        assert!(huge.overflows());
        // Centred even though it overflows, and still in reach.
        let (width, _) = huge.extent();
        assert!(close(huge.pan.0, (800.0 - width) / 2.0));
        let mut clamped = huge;
        clamped.clamp();
        assert_eq!(clamped.pan, huge.pan);
    }

    #[test]
    fn fit_follows_the_ui_scale() {
        let plain = measured((1608.0, 400.0), (1000.0, 300.0), 1.0);
        let large = measured((1608.0, 400.0), (1000.0, 300.0), 1.5);
        // The graph fills the same screen space either way.
        assert!(close(
            large.scale(),
            plain.scale() * ((1000.0 - 36.0) / (1000.0 - 24.0))
        ));
        let (width, height) = large.extent();
        assert!(width <= 1000.0 && height <= 300.0);
        // Small graphs grow with the UI, as everything else does.
        let small = measured((300.0, 116.0), (1200.0, 400.0), 1.5);
        assert_eq!(small.zoom, 1.0);
        assert!(close(small.extent().0, 450.0));
    }

    #[test]
    fn zoom_is_clamped_steps_through_stops_and_keeps_the_anchor_still() {
        let mut viewport = measured((1608.0, 400.0), (1000.0, 300.0), 1.25);
        let anchor = (412.0, 133.0);
        let world = viewport.to_world(anchor);
        assert!(viewport.zoom_to(0.9, anchor));
        let after = viewport.to_screen(world);
        assert!(close(after.0, anchor.0) && close(after.1, anchor.1));
        assert!(!viewport.auto_fit);

        // Continuous pinch zoom keeps anchor pinned too.
        let world2 = viewport.to_world(anchor);
        assert!(viewport.zoom_by_factor(1.13, anchor));
        let after2 = viewport.to_screen(world2);
        assert!(close(after2.0, anchor.0) && close(after2.1, anchor.1));

        assert!(viewport.zoom_to(9.0, anchor));
        assert_eq!(viewport.zoom, MAX_ZOOM);
        assert!(!viewport.step_zoom(ZoomStep::In, anchor));
        assert!(viewport.zoom_to(0.01, anchor));
        assert_eq!(viewport.zoom, MIN_ZOOM);
        assert!(!viewport.step_zoom(ZoomStep::Out, anchor));

        assert_eq!(next_zoom(0.73, ZoomStep::In), 0.75);
        assert_eq!(next_zoom(0.73, ZoomStep::Out), 0.6);
        assert_eq!(next_zoom(1.0, ZoomStep::In), 1.1);
        assert_eq!(next_zoom(1.0, ZoomStep::Out), 0.9);
        assert_eq!(next_zoom(1.9, ZoomStep::In), MAX_ZOOM);
        assert_eq!(next_zoom(0.45, ZoomStep::Out), MIN_ZOOM);
        assert!(ZOOM_STEPS.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(ZOOM_STEPS[0], MIN_ZOOM);
        assert_eq!(ZOOM_STEPS[ZOOM_STEPS.len() - 1], MAX_ZOOM);
    }

    #[test]
    fn panning_stays_in_reach_and_the_wheel_only_pans_overflowing_axes() {
        let mut viewport = measured((300.0, 116.0), (1200.0, 400.0), 1.0);
        assert!(viewport.pan_by(-10_000.0, 10_000.0));
        assert_eq!(viewport.pan, (0.0, 400.0 - 116.0));
        assert!(!viewport.auto_fit);
        assert!(!viewport.wheel_pan(0.0, -40.0));

        let mut viewport = measured((1608.0, 400.0), (600.0, 200.0), 1.0);
        assert!(viewport.zoom_to(2.0, viewport.center()));
        let (width, height) = viewport.extent();
        assert!(viewport.wheel_pan(-40.0, -40.0));
        assert!(viewport.pan_by(-1e6, -1e6));
        assert!(close(viewport.pan.0, 600.0 - width));
        assert!(close(viewport.pan.1, 200.0 - height));
        assert!(viewport.pan_by(1e6, 1e6));
        assert_eq!(viewport.pan, (0.0, 0.0));
        assert!(!viewport.pan_by(5.0, 5.0));
    }

    #[test]
    fn the_wheel_lets_go_at_the_graphs_edge() {
        let mut viewport = measured((1608.0, 400.0), (600.0, 200.0), 1.0);
        assert!(viewport.zoom_to(2.0, viewport.center()));
        viewport.pan_by(1e6, 1e6);
        assert_eq!(viewport.pan, (0.0, 0.0));
        assert!(!viewport.wheel_pan(0.0, 40.0));
        assert!(!viewport.wheel_pan(40.0, 40.0));
        assert!(viewport.wheel_pan(0.0, -40.0));
        viewport.pan_by(-1e6, -1e6);
        assert!(!viewport.wheel_pan(0.0, -40.0));
        assert!(!viewport.wheel_pan(-40.0, -40.0));
        assert!(viewport.wheel_pan(0.0, 40.0));
    }

    #[test]
    fn minimap_projection_round_trips_and_pans_viewport_to_target() {
        let mut viewport = measured((2000.0, 800.0), (500.0, 250.0), 1.0);
        assert!(viewport.zoom_to(1.5, viewport.center()));
        assert!(viewport.overflows());
        let proj = MinimapProjection::compute(viewport.content, (152.0, 92.0), 8.0);
        let world = (1400.0, 600.0);
        let local = proj.to_local(world);
        let round = proj.to_world(local);
        assert!(close(round.0, world.0) && close(round.1, world.1));

        let lens = proj.lens_rect(viewport);
        assert!(lens.w >= 8.0 && lens.h >= 8.0);
        assert!(viewport.pan_to_world_center(world));
        let centered = viewport.to_world(viewport.center());
        assert!((centered.0 - world.0).abs() < 2.0);
    }

    #[test]
    fn resizing_refits_until_the_user_takes_over() {
        let mut viewport = measured((1608.0, 400.0), (1000.0, 300.0), 1.0);
        assert!(!viewport.measure((1000.0, 300.0), 1.0));
        assert!(viewport.measure((1400.0, 420.0), 1.0));
        let refit = measured((1608.0, 400.0), (1400.0, 420.0), 1.0);
        assert_eq!(viewport, refit);

        assert!(viewport.zoom_to(1.5, (100.0, 100.0)));
        let center = viewport.to_world(viewport.center());
        assert!(viewport.measure((1100.0, 400.0), 1.0));
        let kept = viewport.to_world(viewport.center());
        assert!(close(center.0, kept.0) && close(center.1, kept.1));
        assert_eq!(viewport.zoom, 1.5);

        viewport.set_content((1800.0, 400.0), false);
        assert_eq!(viewport.zoom, 1.5);
        viewport.set_content((1800.0, 400.0), true);
        assert!(viewport.auto_fit);
        assert_eq!(viewport, measured((1800.0, 400.0), (1100.0, 400.0), 1.0));
    }

    #[test]
    fn ports_sit_on_card_borders_at_every_zoom_and_scale() {
        let dag = sample_dag();
        for (zoom, ui, pan) in [
            (1.0, 1.0, (0.0, 0.0)),
            (0.4, 0.8, (13.5, -7.25)),
            (1.75, 1.5, (-212.0, 31.0)),
        ] {
            let viewport = Viewport {
                zoom,
                pan,
                size: (900.0, 400.0),
                ui,
                content: (dag.canvas_width, dag.canvas_height),
                auto_fit: false,
            };
            let k = viewport.scale();
            for node in &dag.nodes {
                let rect = node_rect(&viewport, node);
                let (in_x, in_y) = viewport.to_screen(node.in_port);
                let (out_x, out_y) = viewport.to_screen(node.out_port);
                assert!(close(in_x, rect.x), "{}", node.title);
                assert!(close(out_x, rect.x + rect.w), "{}", node.title);
                assert!(close(in_y, out_y));
                let expected = match node.kind {
                    DagNodeKind::Single(_) => rect.y + rect.h / 2.0,
                    DagNodeKind::Matrix { .. } => {
                        rect.y
                            + (FlowMetrics::MATRIX_HEADER_HEIGHT
                                + FlowMetrics::MATRIX_PAD_V
                                + FlowMetrics::MATRIX_ROW_HEIGHT / 2.0)
                                * k
                    }
                };
                assert!(close(in_y, expected), "{}", node.title);
            }
            for edge in &dag.edges {
                let from = node_rect(&viewport, &dag.nodes[edge.from]);
                let to = node_rect(&viewport, &dag.nodes[edge.to]);
                assert!(close(viewport.to_screen(edge.from_port).0, from.x + from.w));
                assert!(close(viewport.to_screen(edge.to_port).0, to.x));
            }
        }
    }

    #[test]
    fn hovering_lights_the_paths_through_a_node_and_dims_the_rest() {
        let dag = sample_dag();
        let path = path_highlight(&dag, 1).unwrap();
        assert_eq!(path.edges, [true, false, false, true, false]);
        assert_eq!(path.nodes, [true, true, false, true]);
        let path = path_highlight(&dag, 2).unwrap();
        assert_eq!(path.edges, [false, true, false, false, true]);
        assert!(
            path_highlight(&dag, 0)
                .unwrap()
                .edges
                .iter()
                .all(|&lit| lit)
        );
        assert_eq!(path_highlight(&dag, 9), None);

        let strokes = edge_strokes(&dag, path_highlight(&dag, 1).as_ref());
        let tones: Vec<_> = strokes.iter().map(|stroke| stroke.tone).collect();
        use EdgeTone::*;
        assert_eq!(tones, [Dimmed, Dimmed, Dimmed, Highlight, Highlight]);
        assert!(
            edge_strokes(&dag, None)
                .iter()
                .all(|stroke| stroke.tone == Normal)
        );

        assert_eq!(node_of_job(&dag, 4), Some(2));
        assert_eq!(node_of_job(&dag, 6), Some(3));
        assert_eq!(node_of_job(&dag, 99), None);
    }

    #[test]
    fn semantic_edges_tint_failure_sources_and_running_targets_while_highlight_stays_on_top() {
        let mut dag = sample_dag();
        // Node 1 (lint) fails -> edge 1->3 (index 3) is Failure.
        if let DagNodeKind::Single(ref mut j) = dag.nodes[1].kind {
            j.conclusion = Some("failure".into());
        }
        // Node 3 (deploy) is in progress -> incoming edges from non-failed sources (0->3, 2->3) are Running.
        if let DagNodeKind::Single(ref mut j) = dag.nodes[3].kind {
            j.status = "in_progress".into();
            j.conclusion = None;
            j.steps_done = 3;
            j.steps_total = 8;
        }
        let strokes = edge_strokes(&dag, None);
        let tone_of = |edge_idx: usize| {
            strokes
                .iter()
                .find(|s| s.edge == edge_idx)
                .expect("edge stroke")
                .tone
        };
        assert_eq!(tone_of(0), EdgeTone::Normal); // setup -> lint
        assert_eq!(tone_of(1), EdgeTone::Normal); // setup -> test
        assert_eq!(tone_of(2), EdgeTone::Running); // setup -> deploy
        assert_eq!(tone_of(3), EdgeTone::Failure); // lint (failed) -> deploy
        assert_eq!(tone_of(4), EdgeTone::Running); // test -> deploy

        // With focus on lint (node 1), highlighted path paints last on top.
        let lit = edge_strokes(&dag, path_highlight(&dag, 1).as_ref());
        assert_eq!(lit.last().unwrap().tone, EdgeTone::Highlight);
    }

    #[test]
    fn ports_go_only_where_edges_meet_and_light_with_the_path() {
        let dag = sample_dag();
        let all = ports(&dag, None);
        let expected = [
            dag.nodes[0].out_port,
            dag.nodes[1].in_port,
            dag.nodes[1].out_port,
            dag.nodes[2].in_port,
            dag.nodes[2].out_port,
            dag.nodes[3].in_port,
        ];
        assert_eq!(all.iter().map(|port| port.at).collect::<Vec<_>>(), expected);
        assert!(all.iter().all(|port| !port.lit));

        let lit: Vec<_> = ports(&dag, path_highlight(&dag, 1).as_ref())
            .iter()
            .map(|port| port.lit)
            .collect();
        assert_eq!(lit, [true, true, true, false, false, true]);
    }

    #[test]
    fn edges_leave_and_enter_level_with_a_minimum_bend() {
        let [a, b] = edge_controls((100.0, 40.0), (400.0, 160.0), 1.0);
        assert_eq!(a, (250.0, 40.0));
        assert_eq!(b, (250.0, 160.0));
        let [a, b] = edge_controls((100.0, 40.0), (110.0, 90.0), 0.5);
        assert_eq!(a, (116.0, 40.0));
        assert_eq!(b, (94.0, 90.0));
    }

    fn dag_of(yaml: &str, names: &[&str]) -> WorkflowDag {
        let jobs: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(index, name)| job(index as u64 + 1, name))
            .collect();
        build_workflow_dag(Some(yaml), "ci.yml", &jobs, LayoutConfig::default())
    }

    fn route_of(dag: &WorkflowDag, from: usize, to: usize) -> EdgeRoute {
        let edge = dag
            .edges
            .iter()
            .find(|edge| (edge.from, edge.to) == (from, to))
            .expect("the edge is laid out");
        route_edge(dag, edge)
    }

    fn inside(rect: &Rect, (x, y): (f32, f32)) -> bool {
        rect.x < x && x < rect.x + rect.w && rect.y < y && y < rect.y + rect.h
    }

    fn assert_smooth(route: &EdgeRoute) {
        let mut start = route.from;
        let mut heading: Option<(f32, f32)> = None;
        for &[a, b, end] in &route.pieces {
            let out = (a.0 - start.0, a.1 - start.1);
            if let Some(heading) = heading {
                let cross = heading.0 * out.1 - heading.1 * out.0;
                let dot = heading.0 * out.0 + heading.1 * out.1;
                assert!(cross.abs() < 1e-3 && dot > 0.0, "kink at {start:?}");
            }
            heading = Some((end.0 - b.0, end.1 - b.1));
            start = end;
        }
    }

    #[test]
    fn a_skip_edge_detours_round_the_card_it_skips() {
        let dag = dag_of(
            r#"
on: push
jobs:
  a:
    runs-on: ubuntu-latest
  b:
    needs: a
  c:
    needs: [a, b]
"#,
            &["a", "b", "c"],
        );
        let columns: Vec<_> = dag.nodes.iter().map(|node| node.column).collect();
        assert_eq!(columns, [0, 1, 2]);
        let b = &dag.nodes[1];
        assert!(close(dag.nodes[0].out_port.1, b.in_port.1));
        assert!(close(dag.nodes[2].in_port.1, b.in_port.1));

        for (from, to) in [(0, 1), (1, 2)] {
            let route = route_of(&dag, from, to);
            assert_eq!(route.pieces.len(), 1, "{from} → {to}");
            assert_eq!(route, edge_routes(&dag)[if from == 0 { 0 } else { 2 }]);
        }

        let skip = route_of(&dag, 0, 2);
        assert_eq!(skip.from, dag.edges[1].from_port);
        assert_eq!(skip.pieces.last().unwrap()[2], dag.edges[1].to_port);
        assert!(skip.pieces.len() > 1);
        assert_smooth(&skip);
        let card = design_rect(b);
        assert!(!skip.crosses(&[card.grown(DETOUR_GAP - 1.0)]));
        let over_b: Vec<_> = skip
            .samples()
            .into_iter()
            .filter(|&(x, _)| card.x <= x && x <= card.x + card.w)
            .collect();
        assert!(!over_b.is_empty());
        for (_, y) in over_b {
            assert!(
                (y - b.in_port.1).abs() >= b.height / 2.0 + DETOUR_GAP - 0.5,
                "{y} runs too near b's ports at {}",
                b.in_port.1
            );
        }
        assert_eq!(free_lanes(&[]).count(), 0);
    }

    #[test]
    fn the_sample_graphs_long_edge_clears_the_middle_column() {
        let dag = sample_dag();
        let routes = edge_routes(&dag);
        let middle: Vec<_> = dag
            .nodes
            .iter()
            .filter(|node| node.column == 1)
            .map(design_rect)
            .collect();
        assert!(routes[2].pieces.len() > 1);
        assert!(!routes[2].crosses(&middle));
        assert_smooth(&routes[2]);
        for (index, route) in routes.iter().enumerate() {
            assert_eq!(route.from, dag.edges[index].from_port);
            assert_eq!(route.pieces.last().unwrap()[2], dag.edges[index].to_port);
        }
    }

    #[test]
    fn a_backward_edge_loops_below_both_cards() {
        let dag = dag_of(
            r#"
on: push
jobs:
  a:
    needs: b
  b:
    needs: a
"#,
            &["a", "b"],
        );
        let backward = dag
            .edges
            .iter()
            .find(|edge| edge.to_port.0 < edge.from_port.0)
            .expect("a cycle leaves one edge pointing back");
        let (source, target) = (&dag.nodes[backward.from], &dag.nodes[backward.to]);
        let route = route_edge(&dag, backward);
        assert_eq!(route.from, backward.from_port);
        assert_eq!(route.pieces.last().unwrap()[2], backward.to_port);
        assert_smooth(&route);
        let [first_a, _, _] = route.pieces[0];
        assert!(first_a.0 > route.from.0 && close(first_a.1, route.from.1));
        let [_, last_b, last_end] = *route.pieces.last().unwrap();
        assert!(last_b.0 < last_end.0 && close(last_b.1, last_end.1));
        let cards = [design_rect(source), design_rect(target)];
        let samples = route.samples();
        for point in &samples[1..samples.len() - 1] {
            assert!(!cards.iter().any(|card| inside(card, *point)), "{point:?}");
        }
        let lowest = samples.iter().map(|(_, y)| *y).fold(f32::MIN, f32::max);
        let bottom = cards
            .iter()
            .map(|card| card.y + card.h)
            .fold(f32::MIN, f32::max);
        assert!(lowest >= bottom + DETOUR_GAP - 0.5);
        assert!(route.bounds.x + route.bounds.w <= backward.from_port.0 + LOOP_MAX_BEND);
        assert!(route.bounds.x >= backward.to_port.0 - LOOP_MAX_BEND);
    }

    #[test]
    fn the_render_cache_survives_redraws_and_follows_focus_and_time() {
        let mut dag = sample_dag();
        let start = parse_timestamp("2026-11-28T22:11:27Z").unwrap();
        let mut cache = RenderCache::default();
        cache.refresh(&dag, 0, None, start, false);
        let strokes = cache.geometry.strokes.clone();
        let setup = cache.text.jobs[&1].clone();
        cache.refresh(&dag, 0, None, start + 1, false);
        assert!(Rc::ptr_eq(&strokes, &cache.geometry.strokes));
        assert_eq!(cache.text.jobs[&1], setup);
        assert_eq!(cache.text.key, Some((0, None)));
        assert_eq!(
            cache.text.groups[2].as_deref(),
            Some("Matrix: test · 3 jobs")
        );
        cache.refresh(&dag, 0, Some(1), start, false);
        assert!(!Rc::ptr_eq(&strokes, &cache.geometry.strokes));
        assert!(cache.geometry.highlight.is_some());
        let lit = cache.geometry.strokes.clone();
        cache.refresh(&dag, 1, Some(1), start, false);
        assert!(!Rc::ptr_eq(&lit, &cache.geometry.strokes));

        let mut running = job(1, "setup");
        running.status = "in_progress".into();
        running.conclusion = None;
        running.completed_at = None;
        running.steps_done = 2;
        running.steps_total = 5;
        dag.nodes[0].kind = DagNodeKind::Single(running);
        cache.refresh(&dag, 2, None, start + 75, true);
        assert_eq!(cache.text.jobs[&1].duration.as_deref(), Some("1m 15s"));
        assert_eq!(cache.text.jobs[&1].steps.as_deref(), Some("2/5"));
        let strokes = cache.geometry.strokes.clone();
        cache.refresh(&dag, 2, None, start + 76, true);
        assert_eq!(cache.text.jobs[&1].duration.as_deref(), Some("1m 16s"));
        assert_eq!(
            &*cache.text.jobs[&1].tooltip,
            "setup\nIn progress · 1m 16s · 2/5 steps"
        );
        assert!(Rc::ptr_eq(&strokes, &cache.geometry.strokes));
    }

    #[test]
    fn circles_are_four_true_quarter_arcs() {
        let center = (10.0, -4.0);
        let r = 4.5;
        let segments = circle_segments(center, r);
        let mut from = (center.0 + r, center.1);
        for [to, a, b] in segments {
            let at = |t: f32| {
                let u = 1.0 - t;
                let mix = |p: f32, q: f32, s: f32, e: f32| {
                    u * u * u * p + 3.0 * u * u * t * q + 3.0 * u * t * t * s + t * t * t * e
                };
                (mix(from.0, a.0, b.0, to.0), mix(from.1, a.1, b.1, to.1))
            };
            for step in 0..=8 {
                let (x, y) = at(step as f32 / 8.0);
                let distance = (x - center.0).hypot(y - center.1);
                assert!((distance - r).abs() < r * 3e-4, "{distance}");
            }
            from = to;
        }
        assert_eq!(from, (center.0 + r, center.1));
        assert!(circle_path(point(px(0.0), px(0.0)), 0.0).is_none());
    }

    #[test]
    fn grid_thins_out_instead_of_turning_to_noise() {
        assert_eq!(grid_spacing(1.0, 1.0), GRID_SPACING);
        for zoom in ZOOM_STEPS {
            for ui in [0.8, 1.0, 2.0] {
                let spacing = grid_spacing(zoom * ui, ui);
                assert!(spacing >= GRID_MIN_SPACING * ui, "{zoom} {ui}");
                let doublings = (spacing / (GRID_SPACING * zoom * ui)).log2();
                assert!(close(doublings, doublings.round()), "{zoom} {ui}");
            }
        }
        assert_eq!(grid_spacing(0.0, 1.0), GRID_MIN_SPACING);
    }

    #[test]
    fn durations_count_up_while_a_job_runs() {
        let start = parse_timestamp("2026-11-28T22:11:27Z").unwrap();
        let mut running = job(1, "build");
        running.status = "in_progress".into();
        running.conclusion = None;
        running.completed_at = None;
        assert_eq!(job_duration(&running, start + 75), Some(75));
        assert_eq!(job_duration(&running, start - 5), Some(0));
        assert_eq!(
            &*job_tooltip(&running, start + 75),
            "build\nIn progress · 1m 15s"
        );

        let done = job(2, "test");
        assert_eq!(job_duration(&done, start + 9_999), Some(64));
        assert_eq!(&*job_tooltip(&done, 0), "test\nSuccess · 1m 4s");

        let mut queued = running.clone();
        queued.status = "queued".into();
        queued.started_at = None;
        assert_eq!(job_duration(&queued, start), None);
        assert_eq!(&*job_tooltip(&queued, start), "build\nQueued");

        let mut dag = sample_dag();
        assert!(!runs_live(&dag));
        dag.nodes[0].kind = DagNodeKind::Single(running);
        assert!(runs_live(&dag));
    }

    #[test]
    fn an_empty_graph_is_safe_everywhere() {
        let dag = empty_dag();
        assert!(dag.nodes.is_empty() && dag.edges.is_empty());
        let mut viewport = measured((dag.canvas_width, dag.canvas_height), (800.0, 300.0), 1.0);
        assert_eq!(viewport.zoom, FIT_MAX_ZOOM);
        assert_eq!(node_at(&viewport, &dag, (400.0, 150.0)), None);
        assert_eq!(path_highlight(&dag, 0), None);
        assert!(edge_strokes(&dag, None).is_empty());
        assert!(ports(&dag, None).is_empty());
        assert!(!runs_live(&dag));
        viewport.set_content((0.0, 0.0), true);
        assert!(viewport.zoom.is_finite() && viewport.pan.0.is_finite());
        let mut unmeasured = Viewport::new((0.0, 0.0));
        unmeasured.fit();
        assert_eq!(unmeasured.zoom, 1.0);
        assert!(!unmeasured.zoom_to(1.0, (0.0, 0.0)));
    }

    #[test]
    fn hit_testing_finds_cards_but_not_the_gaps_between_them() {
        let dag = sample_dag();
        let viewport = measured((dag.canvas_width, dag.canvas_height), (1200.0, 500.0), 1.0);
        for node in &dag.nodes {
            let rect = node_rect(&viewport, node);
            let center = (rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
            assert_eq!(node_at(&viewport, &dag, center), Some(node.index));
        }
        let gap = viewport.to_screen((
            dag.nodes[0].x + dag.nodes[0].width + FlowMetrics::COLUMN_GAP / 2.0,
            dag.nodes[0].y,
        ));
        assert_eq!(node_at(&viewport, &dag, gap), None);
    }

    fn draw(cx: &mut VisualTestContext) {
        for _ in 0..3 {
            refresh_and_draw(cx);
            cx.update(|window, app| {
                window.simulate_next_frame(app);
            });
        }
        refresh_and_draw(cx);
    }

    #[gpui::test]
    fn cards_line_up_with_ports_and_clicks_select_jobs(cx: &mut TestAppContext) {
        let dag = sample_dag();
        let (view, cx) = cx.add_window_view({
            let dag = dag.clone();
            move |_, cx| FlowCanvas::new(dag, cx)
        });
        draw(cx);
        let well = cx.debug_bounds("flow-canvas-well").unwrap();
        let viewport = cx.update(|_, app| view.read(app).viewport);
        assert!(viewport.is_measured() && viewport.auto_fit);
        let to_well = |at: (f32, f32)| {
            let (x, y) = viewport.to_screen(at);
            (x + f32::from(well.left()), y + f32::from(well.top()))
        };
        for (index, selector) in ["flow-node-0", "flow-node-1", "flow-node-2", "flow-node-3"]
            .into_iter()
            .enumerate()
        {
            let card = cx.debug_bounds(selector).unwrap();
            let node = &dag.nodes[index];
            let (in_x, port_y) = to_well(node.in_port);
            let (out_x, _) = to_well(node.out_port);
            assert!((f32::from(card.left()) - in_x).abs() <= 1.0, "{selector}");
            assert!((f32::from(card.right()) - out_x).abs() <= 1.0, "{selector}");
            assert!(well.contains(&card.origin), "{selector} is in view");
            if index != 2 {
                assert!(
                    (f32::from(card.center().y) - port_y).abs() <= 1.0,
                    "{selector}"
                );
            }
        }
        let first_leg = cx.debug_bounds("flow-job-3").unwrap();
        let (_, port_y) = to_well(dag.nodes[2].in_port);
        assert!((f32::from(first_leg.center().y) - port_y).abs() <= 1.0);

        let picked = Rc::new(RefCell::new(Vec::new()));
        cx.update({
            let picked = picked.clone();
            |_, app| {
                app.subscribe(&view, move |_, event: &JobSelected, _| {
                    picked.borrow_mut().push(event.job_id);
                })
                .detach();
            }
        });
        let lint = cx.debug_bounds("flow-node-1").unwrap().center();
        cx.simulate_click(lint, Modifiers::default());
        let leg = cx.debug_bounds("flow-job-4").unwrap().center();
        cx.simulate_click(leg, Modifiers::default());
        assert_eq!(*picked.borrow(), [2, 4]);
        cx.update(|_, app| {
            let canvas = view.read(app);
            assert_eq!(canvas.selected_job_id, Some(4));
            assert_eq!(canvas.viewport, viewport);
        });
    }

    #[gpui::test]
    fn dragging_empty_canvas_pans_and_fit_restores(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| FlowCanvas::new(sample_dag(), cx));
        draw(cx);
        let well = cx.debug_bounds("flow-canvas-well").unwrap();
        let fitted = cx.update(|_, app| view.read(app).viewport);
        let start = well.origin + point(px(6.0), px(6.0));
        let end = start + point(px(-20.0), px(10.0));
        cx.simulate_mouse_move(start, None, Modifiers::default());
        cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.update(|_, app| {
            let canvas = view.read(app);
            assert!(canvas.drag.is_none());
            assert!(!canvas.viewport.auto_fit);
            assert!(close(canvas.viewport.pan.0, fitted.pan.0 - 20.0));
            assert!(close(canvas.viewport.pan.1, fitted.pan.1 + 10.0));
        });
        view.update_in(cx, |canvas, _, cx| {
            canvas.zoom_in(cx);
            assert!(canvas.viewport.zoom > fitted.zoom);
            canvas.zoom_out(cx);
            canvas.zoom_out(cx);
            assert!(canvas.viewport.zoom < fitted.zoom);
            canvas.fit_to_viewport(cx);
            assert_eq!(canvas.viewport, fitted);
        });
    }

    #[gpui::test]
    fn keyboard_shortcuts_zoom_and_step_jobs_when_focused(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| FlowCanvas::new(sample_dag(), cx));
        draw(cx);
        let well = cx.debug_bounds("flow-canvas-well").unwrap();
        let fitted = cx.update(|_, app| view.read(app).viewport);
        // Click empty corner to focus the canvas well.
        cx.simulate_click(well.origin + point(px(6.0), px(6.0)), Modifiers::default());
        draw(cx);

        cx.simulate_keystrokes("+");
        assert!(cx.update(|_, app| view.read(app).viewport.zoom > fitted.zoom));
        cx.simulate_keystrokes("f");
        assert!(cx.update(|_, app| close(view.read(app).viewport.zoom, fitted.zoom)));
        cx.simulate_keystrokes("right");
        assert_eq!(cx.update(|_, app| view.read(app).selected_job_id), Some(1));
        cx.simulate_keystrokes("right");
        assert_eq!(cx.update(|_, app| view.read(app).selected_job_id), Some(2));
        cx.simulate_keystrokes("left");
        assert_eq!(cx.update(|_, app| view.read(app).selected_job_id), Some(1));
    }

    #[gpui::test]
    fn suspending_stops_the_live_ticker_until_shown_again(cx: &mut TestAppContext) {
        let mut live = sample_dag();
        let mut running = job(1, "setup");
        running.status = "in_progress".into();
        running.conclusion = None;
        running.completed_at = None;
        live.nodes[0].kind = DagNodeKind::Single(running);
        let (view, cx) = cx.add_window_view({
            let live = live.clone();
            move |_, cx| FlowCanvas::new(live, cx)
        });
        let ticking =
            |cx: &mut VisualTestContext| view.read_with(cx, |canvas, _| canvas.ticker.is_some());
        assert!(ticking(cx));
        view.update_in(cx, |canvas, _, cx| canvas.set_suspended(true, cx));
        assert!(!ticking(cx));
        view.update_in(cx, |canvas, _, cx| canvas.set_dag(live.clone(), false, cx));
        assert!(!ticking(cx));
        view.update_in(cx, |canvas, _, cx| canvas.set_suspended(false, cx));
        assert!(ticking(cx));
        view.update_in(cx, |canvas, _, cx| {
            canvas.set_dag(sample_dag(), false, cx);
            canvas.set_suspended(true, cx);
            canvas.set_suspended(false, cx);
        });
        assert!(!ticking(cx));
    }

    #[gpui::test]
    fn empty_and_yaml_less_graphs_render(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, cx| FlowCanvas::new(empty_dag(), cx));
        draw(cx);
        assert!(cx.update(|_, app| view.read(app).viewport.is_measured()));
        let jobs = [job(1, "build"), job(2, "test")];
        let listed = build_workflow_dag(None, "ci.yml", &jobs, LayoutConfig::default());
        assert!(!listed.yaml_loaded);
        view.update_in(cx, |canvas, _, cx| {
            canvas.set_dag(listed, true, cx);
            canvas.set_selected_job(Some(2), cx);
        });
        draw(cx);
        assert!(cx.debug_bounds("flow-node-1").is_some());
    }

    #[gpui::test]
    fn floating_hud_stays_inside_well_and_yaml_note_truncates_on_narrow_pane(
        cx: &mut TestAppContext,
    ) {
        let jobs = [job(1, "build"), job(2, "test")];
        let listed = build_workflow_dag(
            None,
            ".github/workflows/a-rather-long-workflow-file-name.yml",
            &jobs,
            LayoutConfig::default(),
        );
        let (view, cx) = cx.add_window_view(move |_, cx| FlowCanvas::new(listed, cx));
        for width in [400.0, 320.0] {
            cx.simulate_resize(size(px(width), px(600.0)));
            draw(cx);
            let well = cx.debug_bounds("flow-canvas-well").unwrap();
            let note = cx.debug_bounds("flow-yaml-note").unwrap();
            let toolbar = cx.debug_bounds("flow-toolbar").unwrap();
            assert!(note.size.width > px(0.0), "{width}");
            assert!(note.right() <= well.right() + px(1.0), "{width}");
            assert!(toolbar.right() <= well.right(), "{width}");
            assert!(toolbar.bottom() <= well.bottom(), "{width}");
        }

        // Zooming in past the well reveals the collapsible bottom-left minimap.
        view.update_in(cx, |canvas, _, cx| {
            canvas.zoom_in(cx);
            canvas.zoom_in(cx);
            canvas.zoom_in(cx);
        });
        draw(cx);
        if cx.update(|_, app| view.read(app).viewport.overflows()) {
            assert!(cx.debug_bounds("flow-minimap").is_some());
            view.update_in(cx, |canvas, _, cx| canvas.toggle_minimap(cx));
            draw(cx);
            assert!(cx.debug_bounds("flow-minimap").is_none());
        }
    }

    #[test]
    fn viewport_zoom_to_rejects_non_finite_values() {
        let mut vp = Viewport::new((800.0, 400.0));
        vp.measure((400.0, 300.0), 1.0);
        let before = vp;
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(!vp.zoom_to(bad, (200.0, 150.0)));
            assert_eq!(vp, before);
        }
    }

    #[gpui::test]
    fn minimap_drag_flag_clears_on_state_changes_and_keyboard_stepping_pans_offscreen_jobs(
        cx: &mut TestAppContext,
    ) {
        let jobs = [
            job(1, "stage-1"),
            job(2, "stage-2"),
            job(3, "stage-3"),
            job(4, "stage-4"),
        ];
        let yaml = "jobs:\n  stage-1:\n    runs-on: ubuntu-latest\n  stage-2:\n    needs: stage-1\n    runs-on: ubuntu-latest\n  stage-3:\n    needs: stage-2\n    runs-on: ubuntu-latest\n  stage-4:\n    needs: stage-3\n    runs-on: ubuntu-latest\n";
        let dag = build_workflow_dag(Some(yaml), "ci.yml", &jobs, LayoutConfig::default());
        let (view, cx) = cx.add_window_view({
            let dag = dag.clone();
            move |_, cx| FlowCanvas::new(dag, cx)
        });
        cx.simulate_resize(size(px(360.0), px(360.0)));
        draw(cx);

        // State changes must always clear minimap_dragging so unmounting/zooming cannot strand it.
        view.update_in(cx, |canvas, _, cx| {
            canvas.minimap_dragging = true;
            canvas.toggle_minimap(cx);
            assert!(!canvas.minimap_dragging);

            canvas.minimap_dragging = true;
            canvas.zoom_in(cx);
            assert!(!canvas.minimap_dragging);

            canvas.minimap_dragging = true;
            canvas.fit_to_viewport(cx);
            assert!(!canvas.minimap_dragging);

            canvas.minimap_dragging = true;
            canvas.set_dag(dag.clone(), false, cx);
            assert!(!canvas.minimap_dragging);
        });

        // Zoom in on the first job so the last job is off-screen right, then step backwards to it.
        view.update_in(cx, |canvas, _, cx| {
            canvas.viewport.zoom_to(1.5, (0.0, 0.0));
            canvas
                .viewport
                .pan_to_world_center((canvas.dag.nodes[0].x, canvas.dag.nodes[0].y));
            let last_node = canvas.dag.nodes.last().unwrap();
            let last_rect = node_rect(&canvas.viewport, last_node);
            assert!(
                !last_rect.overlaps(&canvas.viewport.bounds()),
                "last node should start off-screen when zoomed in on first node"
            );
            canvas.set_selected_job(Some(1), cx);
            assert!(canvas.step_selected_job(-1, cx));
            assert_eq!(canvas.selected_job_id, Some(4));
            let after_rect = node_rect(&canvas.viewport, canvas.dag.nodes.last().unwrap());
            assert!(
                after_rect.overlaps(&canvas.viewport.bounds()),
                "keyboard stepping to an off-screen job must pan it into view"
            );
        });
    }
}
