//! Reusable split-pane divider wrapping [`resize_grip`](super::resize_grip)
//! with consistent hit-target sizing, resize cursors, drag-start, and
//! double-click collapse/reset ergonomics.

use super::{ResizeGripAxis, resize_grip};
use crate::theme::AppTheme;
use crate::ui_scale::UiScale;
use gpui::prelude::*;
use gpui::{
    App, CursorStyle, Div, ElementId, MouseButton, MouseDownEvent, Pixels, Rgba, SharedString,
    Stateful, Window, div,
};

const DEFAULT_DIVIDER_THICKNESS_PX: f32 = 6.0;

type DragHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App)>;
type DoubleClickHandler = Box<dyn Fn(&MouseDownEvent, &mut Window, &mut App)>;

pub struct SplitDivider {
    id: ElementId,
    group: SharedString,
    axis: ResizeGripAxis,
    thickness: Option<Pixels>,
    dragging: bool,
    idle_line: Option<Rgba>,
    on_drag_start: Option<DragHandler>,
    on_double_click: Option<DoubleClickHandler>,
}

impl SplitDivider {
    pub fn new(
        id: impl Into<ElementId>,
        group: impl Into<SharedString>,
        axis: ResizeGripAxis,
    ) -> Self {
        Self {
            id: id.into(),
            group: group.into(),
            axis,
            thickness: None,
            dragging: false,
            idle_line: None,
            on_drag_start: None,
            on_double_click: None,
        }
    }

    pub fn thickness(mut self, thickness: Pixels) -> Self {
        self.thickness = Some(thickness);
        self
    }

    pub fn dragging(mut self, dragging: bool) -> Self {
        self.dragging = dragging;
        self
    }

    pub fn idle_line(mut self, color: Option<Rgba>) -> Self {
        self.idle_line = color;
        self
    }

    pub fn on_drag_start(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_drag_start = Some(Box::new(handler));
        self
    }

    pub fn on_double_click(
        mut self,
        handler: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_double_click = Some(Box::new(handler));
        self
    }

    pub fn render(self, theme: AppTheme, scale: impl Into<UiScale>) -> Stateful<Div> {
        let scale = scale.into().with_appearance(theme.metrics);
        let thickness = self
            .thickness
            .unwrap_or_else(|| scale.px(DEFAULT_DIVIDER_THICKNESS_PX));
        let cursor = match self.axis {
            ResizeGripAxis::Vertical => CursorStyle::ResizeLeftRight,
            ResizeGripAxis::Horizontal => CursorStyle::ResizeUpDown,
        };
        let on_drag_start = self.on_drag_start;
        let on_double_click = self.on_double_click;

        let mut divider = div()
            .id(self.id)
            .group(self.group.clone())
            .relative()
            .flex_none()
            .cursor(cursor)
            .when(self.axis == ResizeGripAxis::Vertical, |d| {
                d.w(thickness).h_full()
            })
            .when(self.axis == ResizeGripAxis::Horizontal, |d| {
                d.h(thickness).w_full()
            })
            .child(resize_grip(
                theme,
                scale,
                self.group,
                self.axis,
                self.dragging,
                self.idle_line,
            ));

        if on_drag_start.is_some() || on_double_click.is_some() {
            divider = divider.on_mouse_down(MouseButton::Left, move |event, window, cx| {
                if event.click_count >= 2
                    && let Some(on_double_click) = on_double_click.as_ref()
                {
                    on_double_click(event, window, cx);
                    cx.stop_propagation();
                    return;
                }
                if let Some(on_drag_start) = on_drag_start.as_ref() {
                    on_drag_start(event, window, cx);
                    cx.stop_propagation();
                }
            });
        }

        divider
    }
}
