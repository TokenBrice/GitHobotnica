use super::*;
use crate::kit::click::PointerClickExt as _;
use gitcomet_ui_kit::text_layout::TextLayoutExt as _;
use rustc_hash::FxHasher;

fn diff_text_empty_space_surface(
    view: Entity<DiffRenderer>,
    region: DiffTextRegion,
) -> gpui::Stateful<gpui::Div> {
    let left_view = view.clone();
    let right_view = view;
    div()
        .id(("diff_text_empty_space", usize::from(region.order())))
        .debug_selector(move || format!("diff_text_empty_space_{region:?}"))
        .cursor(CursorStyle::IBeam)
        .on_mouse_down(MouseButton::Left, move |event, window, cx| {
            crate::press_gesture::claim_press(cx);
            cx.stop_propagation();
            let focus = left_view.read(cx).diff_panel_focus_handle.clone();
            window.focus(&focus, cx);
            left_view.update(cx, |this, cx| {
                this.handle_diff_text_empty_space_mouse_down(region, event.position, window, cx);
                cx.notify();
            });
        })
        .on_pointer_click(MouseButton::Right, move |event, window, cx| {
            crate::press_gesture::claim_press(cx);
            cx.stop_propagation();
            let focus = right_view.read(cx).diff_panel_focus_handle.clone();
            window.focus(&focus, cx);
            right_view.update(cx, |this, cx| {
                this.open_diff_editor_context_menu_at_eof(region, event.position, window, cx);
                cx.notify();
            });
        })
}

fn diff_text_trailing_space_height(
    viewport_height: Pixels,
    scroll_y: Pixels,
    item_height: Pixels,
    item_count: usize,
) -> Pixels {
    (viewport_height - scroll_y - item_height * item_count).max(px(0.0))
}

/// Adds the interactive text area after the final item of a short virtualized
/// document. Decorations are laid out from the list's scrolled content origin,
/// so the surface counteracts horizontal scrolling and is clipped by the list's
/// own content mask and padding.
pub(super) struct DiffTextEmptySpaceDecoration {
    pub(super) view: Entity<DiffRenderer>,
    pub(super) region: DiffTextRegion,
}

impl gpui::UniformListDecoration for DiffTextEmptySpaceDecoration {
    fn compute(
        &self,
        _visible_range: Range<usize>,
        bounds: Bounds<Pixels>,
        scroll_offset: Point<Pixels>,
        item_height: Pixels,
        item_count: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let trailing_height = diff_text_trailing_space_height(
            bounds.size.height,
            scroll_offset.y,
            item_height,
            item_count,
        );
        let sticky_header = self.view.update(cx, |this, cx| {
            this.sticky_patch_file_header_overlay(
                self.region,
                bounds,
                scroll_offset,
                item_height,
                item_count,
                cx,
            )
        });
        if trailing_height <= px(0.0) && sticky_header.is_none() {
            return div().into_any_element();
        }

        div()
            .relative()
            .size_full()
            .when(trailing_height > px(0.0), |el| {
                el.child(
                    diff_text_empty_space_surface(self.view.clone(), self.region)
                        .absolute()
                        .left(-scroll_offset.x)
                        .top(item_height * item_count)
                        .w(bounds.size.width)
                        .h(trailing_height),
                )
            })
            .children(sticky_header)
            .into_any_element()
    }
}

impl DiffRenderer {
    fn patch_row_src_ix_for_visible_ix(&self, visible_ix: usize) -> Option<usize> {
        let mapped_ix = self.diff_mapped_ix_for_visible_ix(visible_ix)?;
        match self.diff_view {
            DiffViewMode::Inline => Some(mapped_ix),
            DiffViewMode::Split => match self.patch_diff_split_row(mapped_ix)? {
                PatchSplitRow::Raw { src_ix, .. } => Some(src_ix),
                PatchSplitRow::Aligned {
                    old_src_ix,
                    new_src_ix,
                    ..
                } => old_src_ix.or(new_src_ix),
            },
        }
    }

    pub(in crate::view) fn sticky_patch_file_header_overlay(
        &self,
        region: DiffTextRegion,
        bounds: Bounds<Pixels>,
        scroll_offset: Point<Pixels>,
        item_height: Pixels,
        item_count: usize,
        cx: &mut gpui::Context<Self>,
    ) -> Option<AnyElement> {
        if self.is_file_diff_view_active()
            || self.is_file_preview_active()
            || self.diff_file_header_src_indices.len() < 2
            || item_count == 0
            || item_height <= px(0.0)
        {
            return None;
        }
        let scrolled = -scroll_offset.y;
        if scrolled <= px(0.0) {
            return None;
        }

        let first_visible =
            ((scrolled / item_height).floor() as usize).min(item_count.saturating_sub(1));
        let first_src_ix = self.patch_row_src_ix_for_visible_ix(first_visible)?;
        let after = self
            .diff_file_header_src_indices
            .partition_point(|&header_src_ix| header_src_ix <= first_src_ix);
        let active_header_src_ix = after
            .checked_sub(1)
            .map(|ix| self.diff_file_header_src_indices[ix])?;
        let next_header_src_ix = self.diff_file_header_src_indices.get(after).copied();

        let theme = self.theme;
        let ui_scale_percent = crate::ui_scale::UiScale::current(cx).percent();
        let header_h =
            crate::view::panes::diff::helpers::presentation::diff_file_header_height_for_ui_scale(
                theme,
                ui_scale_percent,
            );

        // Smooth push-up when the next file header approaches the top edge.
        let mut top = scrolled;
        if let Some(next_src) = next_header_src_ix {
            let max_lookahead = ((header_h / item_height).ceil() as usize).clamp(1, 3);
            for offset in 1..=max_lookahead {
                let candidate_visible = first_visible.saturating_add(offset);
                if candidate_visible >= item_count {
                    break;
                }
                if self.patch_row_src_ix_for_visible_ix(candidate_visible) == Some(next_src) {
                    let next_top = item_height * candidate_visible as f32 - scrolled;
                    if next_top < header_h {
                        top -= header_h - next_top;
                    }
                    break;
                }
            }
        }

        let file_label = self
            .diff_header_display_cache
            .get(&active_header_src_ix)
            .cloned()
            .or_else(|| {
                self.patch_diff_row(active_header_src_ix)
                    .map(|line| SharedString::from(line.text.as_ref().to_string()))
            })?;
        let file_stat = self
            .diff_file_stats
            .get(active_header_src_ix)
            .copied()
            .flatten();
        let region_tag = match region {
            DiffTextRegion::Inline => "inline",
            DiffTextRegion::SplitLeft => "split_left",
            DiffTextRegion::SplitRight => "split_right",
        };
        let selector = format!("diff_sticky_file_header_{region_tag}");
        let file_label_for_selector = file_label.clone();

        Some(
            div()
                .id(("diff_sticky_file_header", usize::from(region.order())))
                .debug_selector(move || selector.clone())
                .absolute()
                .left(-scroll_offset.x)
                .top(top)
                .w(bounds.size.width)
                .h(header_h)
                .block_mouse_except_scroll()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px_2()
                .bg(crate::theme::content_header_bg(theme))
                .border_b_1()
                .border_color(theme.colors.stroke.default)
                .shadow(gitcomet_ui_kit::elevation::elevation_shadows(
                    theme,
                    gitcomet_ui_kit::elevation::ElevationLevel::Control,
                ))
                .text_size(theme.ui_text(14.0))
                .font_weight(FontWeight::BOLD)
                .text_color(theme.colors.foreground.primary)
                .child(
                    div()
                        .debug_selector(move || {
                            format!("diff_sticky_file_header_label_{file_label_for_selector}")
                        })
                        .flex_1()
                        .min_w(px(0.0))
                        .line_clamp(1)
                        .whitespace_nowrap()
                        .child(file_label),
                )
                .when(file_stat.is_some_and(|(a, r)| a > 0 || r > 0), |el| {
                    let (a, r) = file_stat.unwrap_or_default();
                    el.child(components::diff_stat(theme, ui_scale_percent, a, r))
                })
                .into_any_element(),
        )
    }
}

/// Fills the remainder of a naturally laid-out document column. The caller
/// places this immediately after the complete body, so pictures and other
/// non-text blocks remain outside the hit area.
pub(super) fn flowing_diff_text_empty_space(
    view: Entity<DiffRenderer>,
    region: DiffTextRegion,
) -> AnyElement {
    diff_text_empty_space_surface(view, region)
        .w_full()
        .min_h(px(0.0))
        .flex_1()
        .into_any_element()
}

/// A zero-length source has no row from which a uniform-list decoration could
/// be measured. Keep its empty-state presentation, but make the document
/// viewport itself behave as the sole EOF position.
pub(super) fn empty_diff_text_document(
    view: Entity<DiffRenderer>,
    region: DiffTextRegion,
    child: AnyElement,
) -> AnyElement {
    div()
        .relative()
        // This wrapper is also used as one side of the split Markdown
        // preview. It must participate in that row's flex sizing instead of
        // advertising a 100%-wide flex basis and squeezing out the document
        // on the other side.
        .flex_1()
        .min_w(px(0.0))
        .h_full()
        .min_h(px(0.0))
        .child(child)
        .child(
            diff_text_empty_space_surface(view, region)
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
        )
        .into_any_element()
}

pub(super) struct DiffTextSelectionTracker {
    pub(super) view: crate::view::markdown_interaction::MarkdownInteraction,
}

impl IntoElement for DiffTextSelectionTracker {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for DiffTextSelectionTracker {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = px(0.0).into();
        style.size.height = px(0.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let view_for_move = self.view.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if phase != gpui::DispatchPhase::Bubble {
                return;
            }
            view_for_move.selection_move(event.position, cx);
        });

        let view_for_up = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase != gpui::DispatchPhase::Bubble {
                return;
            }
            if event.button != MouseButton::Left {
                return;
            }
            view_for_up.selection_end(cx);
        });
    }
}

/// Split: zero-size element that ends a conflict row-drag on mouse-up
/// anywhere in the window (per-row handlers cover extend inside the columns).
pub(super) struct ConflictRowSelectionTracker {
    pub(super) view: Entity<DiffRenderer>,
}

impl IntoElement for ConflictRowSelectionTracker {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for ConflictRowSelectionTracker {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = px(0.0).into();
        style.size.height = px(0.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let selecting = self
            .view
            .read(cx)
            .conflict_resolver
            .row_selection
            .is_some_and(|selection| selection.selecting);
        if !selecting {
            return;
        }

        let view_for_up = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase != gpui::DispatchPhase::Bubble {
                return;
            }
            if event.button != MouseButton::Left {
                return;
            }
            view_for_up.update(cx, |this, cx| {
                this.conflict_resolver_end_row_selection(cx);
            });
        });
    }
}

pub(super) struct DiffTextSelectionOverlay {
    pub(super) view: Entity<DiffRenderer>,
    pub(super) visible_ix: usize,
    pub(super) region: DiffTextRegion,
    pub(super) text: SharedString,
}

impl IntoElement for DiffTextSelectionOverlay {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for DiffTextSelectionOverlay {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        use std::hash::{Hash, Hasher};

        let selection = self
            .view
            .read(cx)
            .diff_text_local_selection_range(self.visible_ix, self.region);

        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());

        let mut hasher = FxHasher::default();
        self.text.as_ref().hash(&mut hasher);
        font_size.hash(&mut hasher);
        let layout_key = hasher.finish();

        let (x0, x1, shaped) = match self.view.read(cx).diff_text_layout_cache.get(&layout_key) {
            Some(entry) => {
                let layout = &entry.layout;
                let x0 = selection
                    .as_ref()
                    .map(|r| layout.x_for_index(r.start.min(self.text.len())));
                let x1 = selection
                    .as_ref()
                    .map(|r| layout.x_for_index(r.end.min(self.text.len())));
                (x0, x1, None)
            }
            None => {
                let run = TextRun {
                    len: self.text.len(),
                    font: style.font(),
                    color: style.color,
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                    letter_spacing: style.letter_spacing,
                };
                let layout = window
                    .text_system()
                    .shape_line(self.text.clone(), font_size, &[run]);
                let x0 = selection
                    .as_ref()
                    .map(|r| layout.x_for_index(r.start.min(self.text.len())));
                let x1 = selection
                    .as_ref()
                    .map(|r| layout.x_for_index(r.end.min(self.text.len())));
                (x0, x1, Some(layout))
            }
        };

        if let (Some(x0), Some(x1)) = (x0, x1)
            && x1 > x0
        {
            let color = self.view.read(cx).diff_text_selection_color();
            window.paint_quad(
                PaintQuad::new(Bounds::from_corners(
                    point(bounds.left() + x0, bounds.top()),
                    point(bounds.left() + x1, bounds.bottom()),
                ))
                .background(color),
            );
        }

        let (source_visible_ix, visual_range) = self
            .view
            .read(cx)
            .diff_text_visual_source_range_for_region(self.visible_ix, self.region);
        let hitbox = DiffTextHitbox {
            atomic: false,
            bounds,
            layout_key,
            source_visible_ix,
            text_start_offset: visual_range.start,
            text_len: self.text.len(),
            offset_map: None,
            painted_text: self.text.clone(),
            streamed_ascii_monospace_cell_width: None,
            wrapped: None,
            cells: Vec::new(),
        };

        let visible_ix = self.visible_ix;
        let region = self.region;
        let view = self.view.clone();
        view.update(cx, |this, _cx| {
            this.set_diff_text_hitbox(visible_ix, region, hitbox);
            this.touch_diff_text_layout_cache(layout_key, shaped);
        });
    }
}

#[cfg(test)]
mod empty_space_tests {
    use super::*;

    #[test]
    fn trailing_space_is_only_the_unused_viewport_height() {
        assert_eq!(
            diff_text_trailing_space_height(px(400.0), px(0.0), px(20.0), 2),
            px(360.0)
        );
        assert_eq!(
            diff_text_trailing_space_height(px(400.0), px(0.0), px(20.0), 20),
            px(0.0)
        );
        assert_eq!(
            diff_text_trailing_space_height(px(400.0), px(-600.0), px(20.0), 50),
            px(0.0)
        );
    }
}
