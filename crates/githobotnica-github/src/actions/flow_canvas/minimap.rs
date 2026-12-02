//! Collapsible bottom-left GPU minimap for [`super::FlowCanvas`].
//!
//! Renders miniature status-tinted job rectangles and a translucent viewport
//! lens with click-and-drag pan support whenever the graph overflows its well.

use super::{FlowCanvas, Rect, Viewport, node_dominant_state};
use crate::actions::style::FlowPalette;
use crate::actions::workflow_graph::WorkflowDag;
use gitcomet_ui_kit::elevation::{ElevationLevel, elevation_shadows};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, Bounds, Context, Corners, CursorStyle, DispatchPhase, Edges, Entity,
    HitboxBehavior, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels,
    Point, Rgba, Window, canvas, div, point, px, size,
};
use gitcomet_ui_kit::theme::{AppTheme, composite_over, with_alpha};
use gitcomet_ui_kit::ui_scale::UiScale;
use std::rc::Rc;

const MINIMAP_WIDTH: f32 = 152.0;
const MINIMAP_HEIGHT: f32 = 92.0;
const MINIMAP_PAD: f32 = 8.0;

#[derive(Clone, Copy, Debug)]
struct MinimapNode {
    rect: Rect,
    color: Rgba,
}

/// World-to-minimap projection for a given graph extent and canvas bounds.
#[derive(Clone, Copy, Debug)]
pub(super) struct MinimapProjection {
    pub(super) scale: f32,
    pub(super) offset: (f32, f32),
}

impl MinimapProjection {
    pub(super) fn compute(content: (f32, f32), inner_size: (f32, f32), pad: f32) -> Self {
        let avail_w = (inner_size.0 - 2.0 * pad).max(1.0);
        let avail_h = (inner_size.1 - 2.0 * pad).max(1.0);
        let content_w = content.0.max(1.0);
        let content_h = content.1.max(1.0);
        let scale = (avail_w / content_w).min(avail_h / content_h);
        let drawn_w = content_w * scale;
        let drawn_h = content_h * scale;
        Self {
            scale,
            offset: (
                pad + (avail_w - drawn_w) * 0.5,
                pad + (avail_h - drawn_h) * 0.5,
            ),
        }
    }

    pub(super) fn to_local(self, world: (f32, f32)) -> (f32, f32) {
        (
            self.offset.0 + world.0 * self.scale,
            self.offset.1 + world.1 * self.scale,
        )
    }

    pub(super) fn to_world(self, local: (f32, f32)) -> (f32, f32) {
        let s = self.scale.max(f32::EPSILON);
        ((local.0 - self.offset.0) / s, (local.1 - self.offset.1) / s)
    }

    pub(super) fn lens_rect(self, viewport: Viewport) -> Rect {
        let top_left = viewport.to_world((0.0, 0.0));
        let bottom_right = viewport.to_world(viewport.size);
        let x0 = top_left.0.clamp(0.0, viewport.content.0);
        let y0 = top_left.1.clamp(0.0, viewport.content.1);
        let x1 = bottom_right.0.clamp(0.0, viewport.content.0);
        let y1 = bottom_right.1.clamp(0.0, viewport.content.1);
        let p0 = self.to_local((x0, y0));
        let p1 = self.to_local((x1, y1));
        Rect {
            x: p0.0,
            y: p0.1,
            w: (p1.0 - p0.0).max(8.0),
            h: (p1.1 - p0.1).max(8.0),
        }
    }
}

fn collect_nodes(dag: &WorkflowDag, theme: AppTheme) -> Rc<[MinimapNode]> {
    dag.nodes
        .iter()
        .map(|node| {
            let state = node_dominant_state(node);
            let (_, color, _) = state.look(theme);
            MinimapNode {
                rect: Rect {
                    x: node.x,
                    y: node.y,
                    w: node.width,
                    h: node.height,
                },
                color,
            }
        })
        .collect::<Vec<_>>()
        .into()
}

pub(super) fn render_minimap(
    dag: &WorkflowDag,
    viewport: Viewport,
    theme: AppTheme,
    scale: UiScale,
    palette: FlowPalette,
    cx: &mut Context<FlowCanvas>,
) -> AnyElement {
    let nodes = collect_nodes(dag, theme);
    let entity = cx.entity();
    let surface_bg = composite_over(
        palette.canvas_bg,
        with_alpha(
            theme.colors.surface.raised,
            if theme.is_dark { 0.94 } else { 0.96 },
        ),
    );
    let pad = scale.scale_f32(MINIMAP_PAD);
    let lens_fill = with_alpha(
        theme.colors.accent.solid,
        if theme.is_dark { 0.18 } else { 0.14 },
    );
    let lens_border = with_alpha(
        theme.colors.accent.foreground,
        if theme.is_dark { 0.85 } else { 0.78 },
    );

    let paint_entity = entity.clone();
    let minimap_canvas = canvas(
        move |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::BlockMouse),
        move |bounds: Bounds<Pixels>, hitbox, window: &mut Window, _| {
            let inner = (f32::from(bounds.size.width), f32::from(bounds.size.height));
            let proj = MinimapProjection::compute(viewport.content, inner, pad);
            for node in nodes.iter() {
                let (x, y) = proj.to_local((node.rect.x, node.rect.y));
                let w = (node.rect.w * proj.scale).max(3.0);
                let h = (node.rect.h * proj.scale).max(2.5);
                let quad_bounds =
                    Bounds::new(bounds.origin + point(px(x), px(y)), size(px(w), px(h)));
                window.paint_quad(
                    PaintQuad::new(quad_bounds)
                        .background(with_alpha(
                            node.color,
                            if theme.is_dark { 0.85 } else { 0.80 },
                        ))
                        .corner_radii(Corners::all(px(1.5))),
                );
            }

            let lens = proj.lens_rect(viewport);
            let lens_bounds = Bounds::new(
                bounds.origin + point(px(lens.x), px(lens.y)),
                size(px(lens.w), px(lens.h)),
            );
            window.paint_quad(
                PaintQuad::new(lens_bounds)
                    .background(lens_fill)
                    .border_color(lens_border)
                    .border_widths(Edges::all(px(1.0)))
                    .corner_radii(Corners::all(px(2.0))),
            );

            attach_minimap_pointer(paint_entity, hitbox, bounds, proj, window);
        },
    )
    .size_full();

    div()
        .id("flow-minimap")
        .debug_selector(|| "flow-minimap".into())
        .absolute()
        .left(scale.px(12.0))
        .bottom(scale.px(12.0))
        .w(scale.px(MINIMAP_WIDTH))
        .h(scale.px(MINIMAP_HEIGHT))
        .rounded(scale.px(theme.radii.popover))
        .rounded_smoothing_ios()
        .border_1()
        .border_color(theme.colors.stroke.hairline)
        .bg(surface_bg)
        .shadow(elevation_shadows(theme, ElevationLevel::Popover))
        .overflow_hidden()
        .cursor(CursorStyle::Crosshair)
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_scroll_wheel(|_, _, cx| {
            cx.stop_propagation();
        })
        .child(minimap_canvas)
        .into_any_element()
}

fn pan_for_position(
    entity: &Entity<FlowCanvas>,
    position: Point<Pixels>,
    bounds: Bounds<Pixels>,
    proj: MinimapProjection,
    cx: &mut gitcomet_ui_kit::gpui::App,
) {
    let local = (
        f32::from(position.x - bounds.origin.x),
        f32::from(position.y - bounds.origin.y),
    );
    let world = proj.to_world(local);
    entity.update(cx, |this, cx| {
        if this.viewport.pan_to_world_center(world) {
            cx.notify();
        }
    });
}

fn attach_minimap_pointer(
    entity: Entity<FlowCanvas>,
    hitbox: gitcomet_ui_kit::gpui::Hitbox,
    bounds: Bounds<Pixels>,
    proj: MinimapProjection,
    window: &mut Window,
) {
    let down_entity = entity.clone();
    window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
        if phase != DispatchPhase::Bubble
            || event.button != MouseButton::Left
            || !hitbox.is_hovered(window)
        {
            return;
        }
        down_entity.update(cx, |this, _| {
            this.drag = None;
            this.minimap_dragging = true;
        });
        pan_for_position(&down_entity, event.position, bounds, proj, cx);
        cx.stop_propagation();
    });

    let move_entity = entity.clone();
    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
        if phase != DispatchPhase::Bubble {
            return;
        }
        let active = move_entity.read(cx).minimap_dragging;
        if !active {
            return;
        }
        if event.dragging() {
            pan_for_position(&move_entity, event.position, bounds, proj, cx);
            cx.stop_propagation();
        } else {
            move_entity.update(cx, |this, _| {
                this.minimap_dragging = false;
            });
        }
    });

    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
        if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
            entity.update(cx, |this, _| {
                this.minimap_dragging = false;
            });
        }
    });
}
