//! Edge routing and GPU painting helpers for [`super::FlowCanvas`].

use super::{EdgeStroke, EdgeTone, Port, Rect, Viewport};
use crate::actions::style::{FlowMetrics, FlowPalette};
use crate::actions::workflow_graph::{DagEdge, DagNode, WorkflowDag};
use gitcomet_ui_kit::gpui::{
    Bounds, Corners, PaintQuad, Path, PathBuilder, Pixels, Point, Rgba, Window, point, px, size,
};
use gitcomet_ui_kit::theme::with_alpha;

/// The dot grid's pitch in the graph's design pixels.
pub(super) const GRID_SPACING: f32 = 20.0;
/// Dots never crowd closer than this on screen; zoomed far out the grid
/// skips to every second (fourth, …) dot instead.
pub(super) const GRID_MIN_SPACING: f32 = 14.0;
const GRID_DOT_RADIUS: f32 = 0.9;
/// Edges leave and enter cards level, bending at least this far out.
const EDGE_MIN_BEND: f32 = 32.0;
/// A detour runs this far off the cards it passes: midway into the gap
/// between two stacked cards.
pub(super) const DETOUR_GAP: f32 = FlowMetrics::ROW_GAP / 2.0;
/// A straight edge passing nearer a card than this detours round it.
const EDGE_CLEARANCE: f32 = 4.0;
/// The widest a backward edge's loop bends out past its card, before the
/// three-quarter bulge of a cubic: about 30 design pixels.
pub(super) const LOOP_MAX_BEND: f32 = 40.0;
/// Points sampled along each cubic piece of an edge to test it against cards.
const ROUTE_SAMPLES: usize = 24;
/// A highlighted edge's glow: its colour at a quarter alpha, three strokes wide.
const GLOW_ALPHA: f32 = 0.25;
const GLOW_WIDTH: f32 = 3.0;
/// The halo past a highlighted port's dot.
const PORT_HALO: f32 = 2.5;
/// A resting port's ring, as a share of its radius.
const PORT_RING: f32 = 0.34;
/// `4/3 (√2 − 1)`: control distance of a cubic quarter circle, per radius.
const CIRCLE_K: f32 = 0.552_284_7;

/// The two control points of a level-tangent cubic from `from` to `to`; `k`
/// is the scale the points are drawn at (1 in design pixels).
pub(super) fn edge_controls(from: (f32, f32), to: (f32, f32), k: f32) -> [(f32, f32); 2] {
    let dx = ((to.0 - from.0).abs() * 0.5).max(EDGE_MIN_BEND * k);
    [(from.0 + dx, from.1), (to.0 - dx, to.1)]
}

/// A level-tangent cubic piece from `from` to `to`, in design pixels.
fn level_piece(from: (f32, f32), to: (f32, f32)) -> [(f32, f32); 3] {
    let [a, b] = edge_controls(from, to, 1.0);
    [a, b, to]
}

/// A straight piece, as a cubic so a route is one kind of piece.
fn line_piece(from: (f32, f32), to: (f32, f32)) -> [(f32, f32); 3] {
    let lerp = |t: f32| (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t);
    [lerp(1.0 / 3.0), lerp(2.0 / 3.0), to]
}

fn cubic_at(
    start: (f32, f32),
    a: (f32, f32),
    b: (f32, f32),
    end: (f32, f32),
    t: f32,
) -> (f32, f32) {
    let u = 1.0 - t;
    let mix = |p: f32, q: f32, r: f32, s: f32| {
        u * u * u * p + 3.0 * u * u * t * q + 3.0 * u * t * t * r + t * t * t * s
    };
    (mix(start.0, a.0, b.0, end.0), mix(start.1, a.1, b.1, end.1))
}

/// Whether the segment from `a` to `b` meets `rect` (Liang–Barsky).
fn segment_hits(a: (f32, f32), b: (f32, f32), rect: &Rect) -> bool {
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let (mut enter, mut leave) = (0.0_f32, 1.0_f32);
    for (p, q) in [
        (-dx, a.0 - rect.x),
        (dx, rect.x + rect.w - a.0),
        (-dy, a.1 - rect.y),
        (dy, rect.y + rect.h - a.1),
    ] {
        if p == 0.0 {
            if q < 0.0 {
                return false;
            }
        } else if p < 0.0 {
            enter = enter.max(q / p);
        } else {
            leave = leave.min(q / p);
        }
        if enter > leave {
            return false;
        }
    }
    true
}

/// A card's box in design pixels.
pub(super) fn design_rect(node: &DagNode) -> Rect {
    Rect {
        x: node.x,
        y: node.y,
        w: node.width,
        h: node.height,
    }
}

/// One edge's course in design pixels: where it starts, then cubic pieces,
/// each `[control_a, control_b, to]`, level wherever two pieces meet.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct EdgeRoute {
    pub(super) from: (f32, f32),
    pub(super) pieces: Vec<[(f32, f32); 3]>,
    /// The box round every point and control, for culling.
    pub(super) bounds: Rect,
}

impl EdgeRoute {
    fn new(from: (f32, f32), pieces: Vec<[(f32, f32); 3]>) -> Self {
        let points: Vec<_> = std::iter::once(from)
            .chain(pieces.iter().flatten().copied())
            .collect();
        Self {
            from,
            bounds: Rect::around(&points, 0.0),
            pieces,
        }
    }

    /// Points along the route, its ends included.
    pub(super) fn samples(&self) -> Vec<(f32, f32)> {
        let mut points = vec![self.from];
        let mut start = self.from;
        for &[a, b, end] in &self.pieces {
            points.extend(
                (1..=ROUTE_SAMPLES)
                    .map(|step| cubic_at(start, a, b, end, step as f32 / ROUTE_SAMPLES as f32)),
            );
            start = end;
        }
        points
    }

    pub(super) fn crosses(&self, rects: &[Rect]) -> bool {
        self.samples().windows(2).any(|pair| {
            rects
                .iter()
                .any(|rect| segment_hits(pair[0], pair[1], rect))
        })
    }
}

/// Lanes a detour can run level along past `cards`: midway into a gap
/// between two stacked cards, or clear above or below them all, never nearer
/// any card than [`DETOUR_GAP`].
pub(super) fn free_lanes(cards: &[Rect]) -> impl Iterator<Item = f32> + '_ {
    let clear = DETOUR_GAP - 0.5;
    cards
        .iter()
        .flat_map(|card| [card.y - DETOUR_GAP, card.y + card.h + DETOUR_GAP])
        .filter(move |&lane| {
            cards
                .iter()
                .all(|card| lane <= card.y - clear || lane >= card.y + card.h + clear)
        })
}

/// How every edge of the layout runs, in its order.
pub(super) fn edge_routes(dag: &WorkflowDag) -> Vec<EdgeRoute> {
    dag.edges.iter().map(|edge| route_edge(dag, edge)).collect()
}

/// Most edges run straight from port to port. One that would cut through a
/// card in a column it skips detours above or below the cards there, and
/// one that runs backward (a `needs` cycle) loops out of its source and
/// back into its target below both cards.
pub(super) fn route_edge(dag: &WorkflowDag, edge: &DagEdge) -> EdgeRoute {
    let (from, to) = (edge.from_port, edge.to_port);
    let direct = || EdgeRoute::new(from, vec![level_piece(from, to)]);
    let (Some(source), Some(target)) = (dag.nodes.get(edge.from), dag.nodes.get(edge.to)) else {
        return direct();
    };
    if to.0 < from.0 {
        return loop_route(dag, source, target, from, to);
    }
    let skipped: Vec<_> = dag
        .nodes
        .iter()
        .filter(|node| source.column < node.column && node.column < target.column)
        .map(design_rect)
        .collect();
    let route = direct();
    let near: Vec<_> = skipped
        .iter()
        .map(|card| card.grown(EDGE_CLEARANCE))
        .collect();
    if !route.crosses(&near) {
        return route;
    }
    let cost = |lane: f32| (lane - from.1).abs() + (lane - to.1).abs();
    let Some(lane) =
        free_lanes(&skipped).min_by(|a, b| cost(*a).total_cmp(&cost(*b)).then(a.total_cmp(b)))
    else {
        return route;
    };
    let left = skipped
        .iter()
        .map(|card| card.x)
        .fold(f32::INFINITY, f32::min);
    let right = skipped
        .iter()
        .map(|card| card.x + card.w)
        .fold(f32::NEG_INFINITY, f32::max);
    EdgeRoute::new(
        from,
        vec![
            level_piece(from, (left, lane)),
            line_piece((left, lane), (right, lane)),
            level_piece((right, lane), to),
        ],
    )
}

/// A backward edge: out of its source to the right, down and back under the
/// cards it spans, then up into its target from the left.
fn loop_route(
    dag: &WorkflowDag,
    source: &DagNode,
    target: &DagNode,
    from: (f32, f32),
    to: (f32, f32),
) -> EdgeRoute {
    let spanned: Vec<_> = dag
        .nodes
        .iter()
        .filter(|node| node.x <= from.0 && node.x + node.width >= to.0)
        .map(design_rect)
        .collect();
    let floor = (source.y + source.height).max(target.y + target.height) + DETOUR_GAP;
    let lane = free_lanes(&spanned)
        .filter(|&lane| lane >= floor - 0.5)
        .min_by(f32::total_cmp)
        .unwrap_or(floor);
    let bend = |y: f32| ((lane - y) * 2.0 / 3.0).clamp(EDGE_MIN_BEND, LOOP_MAX_BEND);
    let (out, back) = (bend(from.1), bend(to.1));
    EdgeRoute::new(
        from,
        vec![
            [(from.0 + out, from.1), (from.0 + out, lane), (from.0, lane)],
            line_piece((from.0, lane), (to.0, lane)),
            [(to.0 - back, lane), (to.0 - back, to.1), to],
        ],
    )
}

/// The dot grid's pitch on screen: the layout's own, doubled until the dots
/// sit at least [`GRID_MIN_SPACING`] apart.
pub(super) fn grid_spacing(k: f32, ui: f32) -> f32 {
    let least = GRID_MIN_SPACING * ui;
    let mut spacing = GRID_SPACING * k;
    if !spacing.is_finite() || spacing <= 0.0 {
        return least;
    }
    while spacing < least {
        spacing *= 2.0;
    }
    spacing
}

/// A circle as four cubic quarter arcs, starting and ending at its
/// rightmost point: each `(to, control_a, control_b)`.
pub(super) fn circle_segments((x, y): (f32, f32), r: f32) -> [[(f32, f32); 3]; 4] {
    let c = r * CIRCLE_K;
    [
        [(x, y + r), (x + r, y + c), (x + c, y + r)],
        [(x - r, y), (x - c, y + r), (x - r, y + c)],
        [(x, y - r), (x - r, y - c), (x - c, y - r)],
        [(x + r, y), (x + c, y - r), (x + r, y - c)],
    ]
}

pub(super) fn circle_path(center: Point<Pixels>, r: f32) -> Option<Path<Pixels>> {
    if !r.is_finite() || r <= 0.0 {
        return None;
    }
    let at = |(x, y): (f32, f32)| point(px(x), px(y));
    let center = (f32::from(center.x), f32::from(center.y));
    let mut path = PathBuilder::fill();
    path.move_to(at((center.0 + r, center.1)));
    for [to, a, b] in circle_segments(center, r) {
        path.cubic_bezier_to(at(to), at(a), at(b));
    }
    path.close();
    path.build().ok()
}

fn fill_circle(window: &mut Window, center: Point<Pixels>, r: f32, color: Rgba) {
    if let Some(path) = circle_path(center, r) {
        window.paint_path(path, color);
    }
}

/// Dots that pan and scale with the graph, thinned out zoomed far out, and
/// kept off the well's rounded corners.
pub(super) fn paint_grid(
    bounds: Bounds<Pixels>,
    viewport: Viewport,
    color: Rgba,
    corner: f32,
    window: &mut Window,
) {
    let spacing = grid_spacing(viewport.scale(), viewport.ui);
    let r = GRID_DOT_RADIUS * viewport.ui;
    let corner = corner * viewport.ui;
    let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let mut y = viewport.pan.1.rem_euclid(spacing);
    while y < height {
        let mut x = viewport.pan.0.rem_euclid(spacing);
        while x < width {
            let in_corner =
                (x < corner || x > width - corner) && (y < corner || y > height - corner);
            if !in_corner {
                let center = window.pixel_snap_point(bounds.origin + point(px(x), px(y)));
                let dot = Bounds::new(center - point(px(r), px(r)), size(px(2.0 * r), px(2.0 * r)));
                window.paint_quad(
                    PaintQuad::new(dot)
                        .background(color)
                        .corner_radii(Corners::all(px(r))),
                );
            }
            x += spacing;
        }
        y += spacing;
    }
}

pub(super) fn paint_edges(
    bounds: Bounds<Pixels>,
    viewport: Viewport,
    routes: &[EdgeRoute],
    strokes: &[EdgeStroke],
    palette: FlowPalette,
    window: &mut Window,
) {
    let k = viewport.scale();
    let hairline = 1.0 / window.scale_factor().max(1.0);
    let base = (FlowMetrics::EDGE_STROKE * k).max(hairline);
    let lit = (FlowMetrics::EDGE_HIGHLIGHT_STROKE * k).max(hairline);
    let view = viewport.bounds();
    let at = |design: (f32, f32)| {
        let (x, y) = viewport.to_screen(design);
        bounds.origin + point(px(x), px(y))
    };
    for stroke in strokes {
        let Some(route) = routes.get(stroke.edge) else {
            continue;
        };
        let (x, y) = viewport.to_screen((route.bounds.x, route.bounds.y));
        let reach = Rect {
            x,
            y,
            w: route.bounds.w * k,
            h: route.bounds.h * k,
        };
        if !reach.grown(lit * GLOW_WIDTH).overlaps(&view) {
            continue;
        }
        let mut paint = |width: f32, color: Rgba| {
            let mut path = PathBuilder::stroke(px(width));
            path.move_to(at(route.from));
            for &[a, b, end] in &route.pieces {
                path.cubic_bezier_to(at(end), at(a), at(b));
            }
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        };
        match stroke.tone {
            EdgeTone::Normal => paint(base, palette.edge_default),
            EdgeTone::Failure => paint(base, palette.edge_failure),
            EdgeTone::Running => paint(base, palette.edge_running),
            EdgeTone::Dimmed => paint(base, palette.edge_dimmed),
            EdgeTone::Highlight => {
                paint(
                    lit * GLOW_WIDTH,
                    with_alpha(palette.edge_highlight, GLOW_ALPHA),
                );
                paint(lit, palette.edge_highlight);
            }
        }
    }
}

pub(super) fn paint_ports(
    bounds: Bounds<Pixels>,
    viewport: Viewport,
    ports: &[Port],
    palette: FlowPalette,
    window: &mut Window,
) {
    let k = viewport.scale();
    let hairline = 1.0 / window.scale_factor().max(1.0);
    let r = (FlowMetrics::PORT_RADIUS * k).max(3.0 * hairline);
    let ring = (r * PORT_RING).max(hairline);
    let halo = r + PORT_HALO * k;
    let view = viewport.bounds();
    for port in ports {
        let (x, y) = viewport.to_screen(port.at);
        if !Rect::around(&[(x, y)], halo).overlaps(&view) {
            continue;
        }
        let center = window.pixel_snap_point(bounds.origin + point(px(x), px(y)));
        if port.lit {
            fill_circle(window, center, halo, palette.port_highlight_ring);
            fill_circle(window, center, r, palette.port_highlight_fill);
        } else {
            fill_circle(window, center, r, palette.port_ring);
            fill_circle(window, center, r - ring, palette.port_fill);
        }
    }
}
