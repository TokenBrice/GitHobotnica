//! A dialog whose body an extension supplies. The host owns the frame, the
//! Close button (unless the extension draws its own footer), Escape,
//! click-away, and focus restoration.

use super::*;
use crate::kit::click::PointerClickExt as _;
use std::cell::{Cell, RefCell};

/// The open extension dialog's title and content.
pub(in crate::view) struct ExtensionDialog {
    pub(super) id: u64,
    pub(super) title: SharedString,
    pub(super) content: Option<gpui::AnyView>,
    /// The content ends in its own `[Cancel] … [Primary]` row, so the host
    /// leaves out its Close bar.
    pub(super) custom_footer: bool,
    pub(super) menu: Option<ContextMenuModel>,
    /// Told when the dialog goes, with it.
    pub(super) on_closed: Option<OnClosed>,
}

type OverlayMenuRowExtents = Rc<RefCell<Vec<Option<(Pixels, Pixels)>>>>;

/// A transient hosted dropdown/context menu floating **above** an active hosted
/// dialog so opening a menu inside a dialog never closes or replaces the dialog.
pub(super) struct HostedOverlayMenu {
    pub(super) id: u64,
    pub(super) model: ContextMenuModel,
    pub(super) anchor: Point<Pixels>,
    pub(super) _on_closed: Option<OnClosed>,
    pub(super) focus_handle: FocusHandle,
    pub(super) previous_focus: Option<FocusHandle>,
    pub(super) selected_ix: Option<usize>,
    pub(super) scroll: ScrollHandle,
    pub(super) placement: Rc<RefCell<crate::kit::menu_placement::MenuPlacementState>>,
    pub(super) arrows: menu_layer::MenuArrows,
    pub(super) rows: OverlayMenuRowExtents,
    pub(super) revealed: Cell<Option<usize>>,
}

/// What an extension runs once its menu closes, however it closes: chosen
/// from, dismissed, replaced by another popover, or gone with its window.
/// It runs on the app's next turn after the dialog holding it is dropped,
/// never inside the update that dropped it.
pub(in crate::view) struct OnClosed {
    run: Option<gitcomet_extension_api::OnMenuClosed>,
    cx: gpui::AsyncApp,
}

impl OnClosed {
    pub(in crate::view) fn new(run: gitcomet_extension_api::OnMenuClosed, cx: &App) -> Self {
        Self {
            run: Some(run),
            cx: cx.to_async(),
        }
    }
}

impl Drop for OnClosed {
    fn drop(&mut self) {
        if let Some(run) = self.run.take() {
            let cx = self.cx.clone();
            self.cx
                .foreground_executor()
                .spawn(async move { cx.update(run) })
                .detach();
        }
    }
}

pub(super) fn panel(
    this: &mut PopoverHost,
    dialog_id: u64,
    cx: &mut gpui::Context<PopoverHost>,
) -> gpui::Div {
    let theme = AppTheme::current(cx);
    let Some(dialog) = this
        .extension_dialog
        .as_ref()
        .filter(|dialog| dialog.id == dialog_id)
    else {
        return div();
    };
    let title = dialog.title.clone();
    let Some(content) = dialog.content.clone() else {
        return div();
    };
    let body = div()
        .id("extension_dialog_content")
        .debug_selector(|| "extension_dialog_content".to_string())
        .px_2()
        .py_1()
        .child(content);
    if dialog.custom_footer {
        // ConfirmDialog's frame without its footer: one row of buttons, the
        // extension's.
        let ui_scale = popover_ui_scale(cx);
        return div()
            .flex()
            .flex_col()
            .min_w(DIALOG_440_WIDTH.preferred_px(ui_scale))
            .max_w(DIALOG_440_WIDTH.max_px(ui_scale))
            .child(popover_title(theme, title))
            .child(popover_rule(theme))
            .child(body);
    }
    ConfirmDialog::new(title, DIALOG_440_WIDTH)
        .section(body)
        .render(
            theme,
            div(),
            components::Button::new("extension_dialog_close", "Close").on_click(
                theme,
                cx,
                |this, _e, window, cx| {
                    this.close_popover_and_restore_focus(window, cx);
                },
            ),
            cx,
        )
}

impl PopoverHost {
    pub(in crate::view) fn close_for_gate(
        &mut self,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self
            .popover
            .as_ref()
            .is_some_and(|kind| !kind.survives_gate())
        {
            self.close_popover_and_restore_focus(window, cx);
        }
    }

    /// [`Self::open_extension_dialog_with_footer`] with the host's footer.
    #[cfg(test)]
    pub(in crate::view) fn open_extension_dialog(
        &mut self,
        dialog_id: u64,
        title: SharedString,
        content: gpui::AnyView,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.open_extension_dialog_with_footer(dialog_id, title, content, false, window, cx);
    }

    /// [`Self::open_extension_dialog`]; with `custom_footer`, the content's
    /// own footer replaces the host's Close bar.
    pub(in crate::view) fn open_extension_dialog_with_footer(
        &mut self,
        dialog_id: u64,
        title: SharedString,
        content: gpui::AnyView,
        custom_footer: bool,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        self.extension_dialog = Some(ExtensionDialog {
            id: dialog_id,
            title,
            content: Some(content),
            custom_footer,
            menu: None,
            on_closed: None,
        });
        self.open_popover_centered(
            PopoverKind::Hosted {
                id: dialog_id,
                menu: false,
            },
            window,
            cx,
        );
    }

    pub(in crate::view) fn open_hosted_menu(
        &mut self,
        id: u64,
        items: Vec<gitcomet_extension_api::HostedMenuItem>,
        anchor: Point<Pixels>,
        on_closed: Option<OnClosed>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if matches!(self.popover, Some(PopoverKind::Hosted { menu: false, .. }))
            && self.extension_dialog.is_some()
        {
            let previous_focus = self
                .hosted_overlay_menu
                .take()
                .and_then(|existing| existing.previous_focus)
                .or_else(|| window.focused(cx));
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle, cx);
            self.hosted_overlay_menu = Some(HostedOverlayMenu {
                id,
                model: hosted_menu_model(items),
                anchor,
                _on_closed: on_closed,
                focus_handle,
                previous_focus,
                selected_ix: None,
                scroll: ScrollHandle::new(),
                placement: Default::default(),
                arrows: Default::default(),
                rows: Default::default(),
                revealed: Cell::new(None),
            });
            cx.notify();
            return;
        }
        self.set_hosted_menu(id, items);
        if let Some(dialog) = &mut self.extension_dialog {
            dialog.on_closed = on_closed;
        }
        self.open_popover_at(PopoverKind::Hosted { id, menu: true }, anchor, window, cx);
    }

    pub(super) fn close_hosted_overlay_menu_and_restore_focus(
        &mut self,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let Some(menu) = self.hosted_overlay_menu.take() else {
            return;
        };
        if let Some(focus) = menu.previous_focus {
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    /// Holds `items` as hosted menu `id`, for a `PopoverKind::Hosted` menu
    /// the caller opens where it belongs.
    pub(in crate::view) fn set_hosted_menu(
        &mut self,
        id: u64,
        items: Vec<gitcomet_extension_api::HostedMenuItem>,
    ) {
        self.extension_dialog = Some(ExtensionDialog {
            id,
            title: "".into(),
            content: None,
            custom_footer: false,
            menu: Some(hosted_menu_model(items)),
            on_closed: None,
        });
    }

    pub(in crate::view) fn reanchor_hosted(
        &mut self,
        id: u64,
        anchor: Point<Pixels>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if let Some(kind @ PopoverKind::Hosted { id: current, .. }) = self.popover.clone()
            && id == current
        {
            self.open_popover_at(kind, anchor, window, cx);
        }
    }

    /// Closes dialog or layered overlay menu `dialog_id` if it is still showing.
    pub(in crate::view) fn close_extension_dialog(
        &mut self,
        dialog_id: u64,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        if self
            .hosted_overlay_menu
            .as_ref()
            .is_some_and(|menu| menu.id == dialog_id)
        {
            self.close_hosted_overlay_menu_and_restore_focus(window, cx);
            return;
        }
        if matches!(self.popover, Some(PopoverKind::Hosted { id, .. }) if id == dialog_id) {
            self.close_popover_and_restore_focus(window, cx);
        }
    }
}

fn hosted_menu_model(items: Vec<gitcomet_extension_api::HostedMenuItem>) -> ContextMenuModel {
    use gitcomet_extension_api::HostedMenuItem;
    let mut entries = Vec::with_capacity(items.len());
    let mut tooltips = FxHashMap::default();
    for item in items {
        let entry = match item {
            HostedMenuItem::Action {
                action,
                icon,
                disabled,
                tooltip,
                ..
            } => {
                if let Some(tooltip) = tooltip {
                    tooltips.insert(entries.len(), tooltip);
                }
                ContextMenuItem::Entry {
                    label: action.label().clone(),
                    icon,
                    shortcut: None,
                    disabled,
                    action: Box::new(ContextMenuAction::Hosted(action)),
                }
            }
            HostedMenuItem::Header(label) => ContextMenuItem::Header(label.into()),
            HostedMenuItem::Separator => ContextMenuItem::Separator,
            _ => continue,
        };
        entries.push(entry);
    }
    ContextMenuModel::new(entries).with_entry_tooltips(tooltips)
}

fn enabled_hosted_actions(model: &ContextMenuModel) -> Vec<gitcomet_extension_api::HostedAction> {
    model
        .items
        .iter()
        .filter_map(|item| match item {
            ContextMenuItem::Entry {
                action,
                disabled: false,
                ..
            } => match action.as_ref() {
                ContextMenuAction::Hosted(hosted) => Some(hosted.clone()),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn activate_overlay_action(
    this: &mut PopoverHost,
    action: gitcomet_extension_api::HostedAction,
    window: &mut Window,
    cx: &mut gpui::Context<PopoverHost>,
) {
    this.close_hosted_overlay_menu_and_restore_focus(window, cx);
    action.invoke(cx);
}

fn track_pointer_for_tooltips(
    this: &mut PopoverHost,
    e: &MouseMoveEvent,
    _window: &mut Window,
    cx: &mut gpui::Context<PopoverHost>,
) {
    let _ = this
        .tooltip_host
        .update(cx, |host, cx| host.on_mouse_moved(e.position, cx));
}

/// Floating hosted menu painted above an open hosted dialog.
pub(super) fn overlay_menu_layer(
    this: &PopoverHost,
    window: &Window,
    cx: &mut gpui::Context<PopoverHost>,
) -> Option<gpui::AnyElement> {
    let menu = this.hosted_overlay_menu.as_ref()?;
    let theme = AppTheme::current(cx);
    let ui_scale = super::popover_ui_scale(cx);
    let ui_scale_percent = ui_scale.percent();
    let selected_index = menu.selected_ix;

    let mut list = div()
        .flex()
        .flex_col()
        .min_w(DEFAULT_CONTEXT_MENU_WIDTH.min_px(ui_scale))
        .max_w(DEFAULT_CONTEXT_MENU_WIDTH.max_px(ui_scale))
        .p(crate::ui_scale::design_px_from_percent(
            4.0,
            ui_scale_percent,
        ));
    let reserve_icon_column = menu
        .model
        .items
        .iter()
        .any(|item| matches!(item, ContextMenuItem::Entry { icon: Some(_), .. }));

    let mut nav_ix = 0usize;
    let mut child_nav: Vec<Option<usize>> = Vec::new();
    for (ix, item) in menu.model.items.iter().enumerate() {
        let nav_target = matches!(
            item,
            ContextMenuItem::Entry {
                disabled: false,
                ..
            }
        );
        if !matches!(item, ContextMenuItem::Segmented { .. }) {
            child_nav.push(nav_target.then_some(nav_ix));
        }
        match item {
            ContextMenuItem::Separator => {
                list = list.child(components::context_menu_separator(theme, ui_scale_percent));
            }
            ContextMenuItem::Header(text) => {
                list = list.child(components::context_menu_header(
                    theme,
                    ui_scale_percent,
                    text.clone(),
                    Some(this.tooltip_host.clone()),
                    cx,
                ));
            }
            ContextMenuItem::Description(text) | ContextMenuItem::Label(text) => {
                list = list.child(components::context_menu_label(
                    theme,
                    ui_scale_percent,
                    text.clone(),
                    Some(this.tooltip_host.clone()),
                    cx,
                ));
            }
            ContextMenuItem::Entry {
                label,
                icon,
                action,
                disabled,
                ..
            } => {
                let selected = !disabled && selected_index == Some(nav_ix);
                if !disabled {
                    nav_ix += 1;
                }
                let (icon_slot, tone) = crate::view::menu_presentation::entry_presentation(
                    label.as_ref(),
                    icon.clone(),
                    reserve_icon_column,
                );
                let hosted_action = match action.as_ref() {
                    ContextMenuAction::Hosted(hosted) => Some(hosted.clone()),
                    _ => None,
                };
                let tooltip = menu.model.entry_tooltips.get(&ix).cloned();
                let mut row = components::ContextMenuEntry::new(
                    ("hosted_overlay_menu_entry", ix),
                    components::ContextMenuText::new(label.clone()),
                )
                .icon(icon_slot)
                .tone(tone)
                .disabled(*disabled)
                .selected(selected)
                .on_select(theme, ui_scale_percent, cx, move |this, _e, window, cx| {
                    if let Some(action) = hosted_action.clone() {
                        activate_overlay_action(this, action, window, cx);
                    } else {
                        this.close_hosted_overlay_menu_and_restore_focus(window, cx);
                    }
                })
                .debug_selector(move || format!("hosted_overlay_menu_entry_{ix}"));
                if let Some(tooltip) = tooltip {
                    row = row.gitcomet_tooltip(theme, tooltip);
                }
                list = list.child(row);
            }
            ContextMenuItem::Segmented { .. } => {}
        }
    }

    let scroll = menu.scroll.clone();
    let placement = menu.placement.clone();
    let now = cx.background_executor().now();
    menu.arrows.drive(&scroll, window, ui_scale, now);
    if selected_index.is_some() {
        placement.borrow_mut().latch();
    }
    let rows = menu.rows.clone();
    rows.borrow_mut().resize(nav_ix, None);
    if menu.revealed.replace(selected_index) != selected_index
        && let Some((top, height)) = selected_index
            .and_then(|nav| rows.borrow().get(nav).copied())
            .flatten()
    {
        let offset = scroll.offset();
        let target = crate::kit::menu_placement::reveal_scroll(
            top,
            top + height,
            scroll.bounds().size.height,
            scroll.max_offset().y,
            -offset.y,
            ui_scale.px(components::MENU_SCROLL_ARROW_HEIGHT_PX),
        );
        scroll.set_offset(gpui::point(offset.x, -target));
    }
    let list = list.on_children_prepainted(context_menu::record_row_extents(
        rows,
        scroll.clone(),
        move |child| child_nav.get(child).copied().flatten(),
    ));

    let request = crate::kit::menu_placement::MenuRequest {
        anchor: crate::kit::menu_placement::MenuAnchor::Point(menu.anchor),
        prefer_below: true,
        prefer_right: true,
        gap: gpui::px(4.0),
    };
    let limits = super::menu_layer::menu_limits(
        window,
        crate::ui_scale::design_px_from_percent(16.0, ui_scale_percent),
    );
    let content_max_h =
        (placement.borrow().height_cap(&request, limits) - gpui::px(2.0)).max(gpui::px(0.0));
    let latch_on_wheel = placement.clone();
    let area = crate::view::restrict_scroll_to_vertical_axis(
        div()
            .id("hosted_overlay_menu_scroll")
            .debug_selector(|| "hosted_overlay_menu_scroll".to_string())
            .min_h(gpui::px(0.0))
            .max_h(content_max_h)
            .track_scroll(&scroll)
            .overflow_y_scroll()
            .on_scroll_wheel(move |_e, _w, _cx| latch_on_wheel.borrow_mut().latch()),
    )
    .child(list);
    let up = menu.arrows.arrow(
        components::MenuScrollDirection::Up,
        &scroll,
        &placement,
        "hosted_overlay_menu_scroll",
        theme,
        ui_scale,
        cx,
    );
    let down = menu.arrows.arrow(
        components::MenuScrollDirection::Down,
        &scroll,
        &placement,
        "hosted_overlay_menu_scroll",
        theme,
        ui_scale,
        cx,
    );
    let list = super::menu_layer::scroll_area_with_arrows(area, up, down);
    let latch_on_press = placement.clone();
    let latch_on_move = placement.clone();
    let focus_handle = menu.focus_handle.clone();

    let dismiss_menu = cx.listener(|this, _e: &MouseDownEvent, window, cx| {
        cx.stop_propagation();
        this.close_hosted_overlay_menu_and_restore_focus(window, cx);
    });

    Some(
        div()
            .absolute()
            .top_0()
            .left_0()
            .size_full()
            .child(
                div()
                    .id("hosted_overlay_menu_scrim")
                    .debug_selector(|| "hosted_overlay_menu_scrim".to_string())
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .bg(gpui::rgba(0x00000000))
                    .occlude()
                    .on_mouse_move(cx.listener(track_pointer_for_tooltips))
                    .on_any_pointer_click(dismiss_menu),
            )
            .child(crate::kit::menu_placement::menu_placement(
                placement,
                request,
                limits,
                components::popover_surface(theme)
                    .id("hosted_overlay_menu")
                    .debug_selector(|| "hosted_overlay_menu".to_string())
                    .track_focus(&focus_handle)
                    .key_context(focus_order::key_context("ContextMenu", true))
                    .on_action(cx.listener(
                        |this, _: &crate::view::PopoverPromptDismiss, window, cx| {
                            this.close_hosted_overlay_menu_and_restore_focus(window, cx);
                            cx.stop_propagation();
                        },
                    ))
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                        match event.keystroke.key.as_str() {
                            "escape" => {
                                this.close_hosted_overlay_menu_and_restore_focus(window, cx);
                                cx.stop_propagation();
                            }
                            "enter" | "space" => {
                                let action = this.hosted_overlay_menu.as_ref().and_then(|m| {
                                    let ix = m.selected_ix?;
                                    enabled_hosted_actions(&m.model).into_iter().nth(ix)
                                });
                                if let Some(action) = action {
                                    activate_overlay_action(this, action, window, cx);
                                }
                                cx.stop_propagation();
                            }
                            key @ ("up" | "down" | "home" | "end" | "tab")
                                if key != "tab"
                                    || (!event.keystroke.modifiers.control
                                        && !event.keystroke.modifiers.platform
                                        && !event.keystroke.modifiers.alt) =>
                            {
                                if let Some(menu) = this.hosted_overlay_menu.as_mut() {
                                    let count = enabled_hosted_actions(&menu.model).len();
                                    if count > 0 {
                                        let next = match key {
                                            "home" => 0,
                                            "end" => count - 1,
                                            _ if key == "up"
                                                || (key == "tab"
                                                    && event.keystroke.modifiers.shift) =>
                                            {
                                                menu.selected_ix
                                                    .map_or(count - 1, |ix| ix.saturating_sub(1))
                                            }
                                            _ => menu
                                                .selected_ix
                                                .map_or(0, |ix| (ix + 1).min(count - 1)),
                                        };
                                        menu.selected_ix = Some(next);
                                        cx.notify();
                                    }
                                }
                                cx.stop_propagation();
                            }
                            _ => {}
                        }
                    }))
                    .occlude()
                    .on_any_mouse_down(move |_e, _w, cx| {
                        latch_on_press.borrow_mut().latch();
                        cx.stop_propagation();
                    })
                    .on_mouse_move(move |_e, _w, _cx| latch_on_move.borrow_mut().latch())
                    .on_mouse_move(cx.listener(track_pointer_for_tooltips))
                    .child(components::context_menu(theme, list)),
            ))
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A dialog that draws its own `[Cancel] … [Primary]` row gets no second
    /// one from the host.
    #[gpui::test]
    fn a_custom_footer_dialog_leaves_out_the_host_close_bar(cx: &mut gpui::TestAppContext) {
        let (store, events) =
            AppStore::new_test(std::sync::Arc::new(crate::view::test_support::TestBackend));
        let (view, cx) =
            cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));
        for (dialog_id, custom_footer) in [(1, false), (2, true)] {
            cx.update(|window, app| {
                let content: gpui::AnyView = app.new(|_| gpui::Empty).into();
                view.update(app, |this, cx| {
                    this.popover_host.update(cx, |host, cx| {
                        host.open_extension_dialog_with_footer(
                            dialog_id,
                            "Form".into(),
                            content,
                            custom_footer,
                            window,
                            cx,
                        );
                    });
                });
            });
            cx.run_until_parked();
            cx.update(|window, app| {
                let _ = window.draw(app);
            });
            assert!(cx.debug_bounds("extension_dialog_content").is_some());
            assert_eq!(
                cx.debug_bounds("extension_dialog_close").is_some(),
                !custom_footer,
                "custom_footer: {custom_footer}"
            );
        }
    }

    struct DialogWithFocusableTrigger {
        trigger_focus: FocusHandle,
    }

    impl Render for DialogWithFocusableTrigger {
        fn render(
            &mut self,
            _window: &mut Window,
            _cx: &mut gpui::Context<Self>,
        ) -> impl IntoElement {
            div()
                .id("dialog_branch_trigger")
                .debug_selector(|| "dialog_branch_trigger".to_string())
                .track_focus(&self.trigger_focus)
                .h(px(28.0))
                .child("Branch: main")
        }
    }

    #[gpui::test]
    fn opening_a_hosted_menu_over_an_open_dialog_layers_above_it_and_escape_restores_focus(
        cx: &mut gpui::TestAppContext,
    ) {
        cx.update(|cx| {
            cx.bind_keys([gpui::KeyBinding::new(
                "escape",
                crate::view::PopoverPromptDismiss,
                Some("PopoverPrompt"),
            )]);
        });
        let (store, events) =
            AppStore::new_test(std::sync::Arc::new(crate::view::test_support::TestBackend));
        let (view, cx) =
            cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));

        let trigger_focus = cx.update(|window, app| {
            let content = app.new(|cx| DialogWithFocusableTrigger {
                trigger_focus: cx.focus_handle(),
            });
            let focus = content.read(app).trigger_focus.clone();
            let any_content: gpui::AnyView = content.into();
            view.update(app, |this, cx| {
                this.popover_host.update(cx, |host, cx| {
                    host.open_extension_dialog(10, "Dispatch".into(), any_content, window, cx);
                });
            });
            focus
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
            window.focus(&trigger_focus, app);
            let _ = window.draw(app);
            assert!(
                trigger_focus.is_focused(window),
                "dialog trigger should hold focus before opening menu"
            );
        });

        let picked = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let closed = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let picked_for_action = std::rc::Rc::clone(&picked);
        let closed_for_menu = std::rc::Rc::clone(&closed);

        cx.update(|window, app| {
            let on_closed = OnClosed::new(
                Box::new(move |_| {
                    closed_for_menu.set(closed_for_menu.get() + 1);
                }),
                app,
            );
            view.update(app, |this, cx| {
                this.popover_host.update(cx, |host, cx| {
                    host.open_hosted_menu(
                        11,
                        vec![gitcomet_extension_api::HostedMenuItem::action(
                            gitcomet_extension_api::HostedAction::new("release", move |_| {
                                picked_for_action.set(picked_for_action.get() + 1);
                            }),
                        )],
                        point(px(120.0), px(120.0)),
                        Some(on_closed),
                        window,
                        cx,
                    );
                });
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
        });

        // Both the underlying dialog AND the floating menu layer must be mounted.
        assert!(
            cx.debug_bounds("extension_dialog_content").is_some(),
            "opening a menu must keep the hosted dialog mounted"
        );
        assert!(
            cx.debug_bounds("hosted_overlay_menu").is_some(),
            "menu must render in the overlay layer above the dialog"
        );
        assert!(
            cx.debug_bounds("hosted_overlay_menu_entry_0").is_some(),
            "menu entries must be painted"
        );

        // Escape dismisses ONLY the top menu layer and restores focus to the dialog control.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
            assert!(
                trigger_focus.is_focused(window),
                "Escape on overlay menu must restore keyboard focus to the dialog trigger"
            );
        });
        assert!(
            cx.debug_bounds("hosted_overlay_menu").is_none(),
            "Escape must dismiss the overlay menu"
        );
        assert!(
            cx.debug_bounds("extension_dialog_content").is_some(),
            "Escape on overlay menu must NOT close the underlying dialog"
        );
        assert_eq!(closed.get(), 1, "on_closed must fire when menu dismisses");

        // Re-open menu and activate entry: invokes action, closes menu, keeps dialog open.
        let picked_again = std::rc::Rc::clone(&picked);
        cx.update(|window, app| {
            view.update(app, |this, cx| {
                this.popover_host.update(cx, |host, cx| {
                    host.open_hosted_menu(
                        12,
                        vec![gitcomet_extension_api::HostedMenuItem::action(
                            gitcomet_extension_api::HostedAction::new("main", move |_| {
                                picked_again.set(picked_again.get() + 1);
                            }),
                        )],
                        point(px(120.0), px(120.0)),
                        None,
                        window,
                        cx,
                    );
                });
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
        });
        let entry = cx
            .debug_bounds("hosted_overlay_menu_entry_0")
            .expect("menu entry drawn");
        cx.simulate_click(entry.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
        });
        assert_eq!(picked.get(), 1);
        assert!(cx.debug_bounds("hosted_overlay_menu").is_none());
        assert!(cx.debug_bounds("extension_dialog_content").is_some());

        // (a) Clicking hosted_overlay_menu_scrim dismisses ONLY the menu (keeping
        // the dialog open), restores focus, and fires on_closed exactly once.
        let scrim_closed = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let scrim_closed_cb = std::rc::Rc::clone(&scrim_closed);
        cx.update(|window, app| {
            let on_closed = OnClosed::new(
                Box::new(move |_| {
                    scrim_closed_cb.set(scrim_closed_cb.get() + 1);
                }),
                app,
            );
            view.update(app, |this, cx| {
                this.popover_host.update(cx, |host, cx| {
                    host.open_hosted_menu(
                        13,
                        vec![
                            gitcomet_extension_api::HostedMenuItem::action(
                                gitcomet_extension_api::HostedAction::new("first", |_| {}),
                            ),
                            gitcomet_extension_api::HostedMenuItem::action(
                                gitcomet_extension_api::HostedAction::new("second", |_| {}),
                            ),
                        ],
                        point(px(120.0), px(120.0)),
                        Some(on_closed),
                        window,
                        cx,
                    );
                });
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
        });

        // Ctrl+Tab must NOT navigate the overlay menu, while plain Tab does.
        cx.simulate_keystrokes("ctrl-tab");
        cx.run_until_parked();
        cx.update(|_, app| {
            let selected = view
                .read(app)
                .popover_host
                .read(app)
                .hosted_overlay_menu
                .as_ref()
                .and_then(|menu| menu.selected_ix);
            assert_eq!(
                selected, None,
                "Ctrl+Tab must be ignored by overlay menu navigation"
            );
        });
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        cx.update(|_, app| {
            let selected = view
                .read(app)
                .popover_host
                .read(app)
                .hosted_overlay_menu
                .as_ref()
                .and_then(|menu| menu.selected_ix);
            assert_eq!(selected, Some(0), "plain Tab should select the first entry");
        });

        let scrim = cx
            .debug_bounds("hosted_overlay_menu_scrim")
            .expect("overlay menu scrim drawn");
        let menu_bounds = cx
            .debug_bounds("hosted_overlay_menu")
            .expect("overlay menu drawn");
        let scrim_point = point(scrim.left() + px(4.0), scrim.top() + px(4.0));
        assert!(
            !menu_bounds.contains(&scrim_point),
            "scrim click point {scrim_point:?} must lie outside menu {menu_bounds:?}"
        );
        cx.simulate_click(scrim_point, gpui::Modifiers::default());
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
            assert!(
                trigger_focus.is_focused(window),
                "clicking overlay menu scrim must restore focus to the dialog trigger"
            );
        });
        assert!(
            cx.debug_bounds("hosted_overlay_menu").is_none(),
            "clicking overlay menu scrim must dismiss the menu"
        );
        assert!(
            cx.debug_bounds("extension_dialog_content").is_some(),
            "clicking overlay menu scrim must keep the underlying dialog open"
        );
        assert_eq!(
            scrim_closed.get(),
            1,
            "scrim click dismissal must fire on_closed exactly once"
        );

        // (b) A second Escape (now that only the dialog remains) closes the underlying dialog.
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
        });
        assert!(
            cx.debug_bounds("extension_dialog_content").is_none(),
            "a second Escape must close the underlying dialog"
        );

        // (c) Closing the underlying dialog while an overlay menu is open fires on_closed once.
        let dialog_closed = std::rc::Rc::new(std::cell::Cell::new(0usize));
        let dialog_closed_cb = std::rc::Rc::clone(&dialog_closed);
        cx.update(|window, app| {
            let content: gpui::AnyView = app.new(|_| gpui::Empty).into();
            let on_closed = OnClosed::new(
                Box::new(move |_| {
                    dialog_closed_cb.set(dialog_closed_cb.get() + 1);
                }),
                app,
            );
            view.update(app, |this, cx| {
                this.popover_host.update(cx, |host, cx| {
                    host.open_extension_dialog(20, "Outer".into(), content, window, cx);
                    host.open_hosted_menu(
                        21,
                        vec![gitcomet_extension_api::HostedMenuItem::action(
                            gitcomet_extension_api::HostedAction::new("item", |_| {}),
                        )],
                        point(px(120.0), px(120.0)),
                        Some(on_closed),
                        window,
                        cx,
                    );
                });
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
        });
        assert!(cx.debug_bounds("extension_dialog_content").is_some());
        assert!(cx.debug_bounds("hosted_overlay_menu").is_some());

        cx.update(|window, app| {
            view.update(app, |this, cx| {
                this.popover_host.update(cx, |host, cx| {
                    host.close_extension_dialog(20, window, cx);
                });
            });
        });
        cx.run_until_parked();
        cx.update(|window, app| {
            let _ = window.draw(app);
        });
        assert!(
            cx.debug_bounds("hosted_overlay_menu").is_none(),
            "closing the underlying dialog must also tear down its overlay menu"
        );
        assert!(
            cx.debug_bounds("extension_dialog_content").is_none(),
            "closing the underlying dialog must dismiss the dialog"
        );
        assert_eq!(
            dialog_closed.get(),
            1,
            "closing the underlying dialog with an open overlay menu must fire on_closed exactly once"
        );
    }

    #[gpui::test]
    fn window_host_avatar_image_returns_cached_texture_and_falls_back_gracefully(
        cx: &mut gpui::TestAppContext,
    ) {
        use gitcomet_extension_api::{Extension, ExtensionId, Registry, WindowHost};
        use std::cell::RefCell;
        use std::rc::Rc;

        let captured: Rc<RefCell<Option<WindowHost>>> = Rc::default();
        struct CaptureHost(Rc<RefCell<Option<WindowHost>>>);
        impl Extension for CaptureHost {
            fn id(&self) -> ExtensionId {
                ExtensionId::new("test.avatar_probe").unwrap()
            }
            fn register(&self, _: &mut gitcomet_extension_api::Registrar) {}
            fn window_opened(
                &self,
                window: WindowHost,
                _gpui_window: &mut Window,
                _cx: &mut App,
            ) -> Option<Box<dyn gitcomet_extension_api::WindowExtension>> {
                *self.0.borrow_mut() = Some(window);
                None
            }
        }

        let captured_for_ext = Rc::clone(&captured);
        cx.update(|cx| {
            crate::view::extension_host::install(
                Registry::build(vec![Box::new(CaptureHost(captured_for_ext))]).unwrap(),
                cx,
            );
        });

        let (store, events) =
            AppStore::new_test(std::sync::Arc::new(crate::view::test_support::TestBackend));
        let (view, cx) =
            cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));
        cx.update(|_window, app| crate::view::extension_host::window_opened(&view, app));
        cx.run_until_parked();

        let host = captured
            .borrow()
            .clone()
            .expect("extension should receive WindowHost");
        let cached_uri = "https://avatars.example.test/octocat.png";
        let image = std::sync::Arc::new(gpui::RenderImage::new(smallvec::smallvec![
            image::Frame::new(image::RgbaImage::new(2, 2))
        ]));

        cx.update(|_window, app| {
            assert!(
                host.avatar_image("", app).is_none(),
                "empty URI must fall back to None"
            );
            assert!(
                host.avatar_image("invalid://not-https", app).is_none(),
                "uncached URI must fall back gracefully to None"
            );
            crate::avatar_cache::insert_for_test(cached_uri, std::sync::Arc::clone(&image), app);
            let fetched = host
                .avatar_image(cached_uri, app)
                .expect("cached avatar must be returned");
            assert!(std::sync::Arc::ptr_eq(&fetched, &image));
        });
    }

    #[gpui::test]
    fn hosted_dialog_preserves_synchronous_initial_focus_inside_content(
        cx: &mut gpui::TestAppContext,
    ) {
        let (store, events) =
            AppStore::new_test(std::sync::Arc::new(crate::view::test_support::TestBackend));
        let (view, cx) =
            cx.add_window_view(|window, cx| GitCometView::new(store, events, None, window, cx));

        struct SynchronousFocusContent {
            focus_handle: gpui::FocusHandle,
        }

        impl Render for SynchronousFocusContent {
            fn render(
                &mut self,
                _window: &mut Window,
                _cx: &mut gpui::Context<Self>,
            ) -> impl IntoElement {
                div()
                    .id("sync_focus_input")
                    .track_focus(&self.focus_handle)
                    .child("Ref or refspec")
            }
        }

        let input_focus: std::rc::Rc<std::cell::RefCell<Option<gpui::FocusHandle>>> =
            std::rc::Rc::new(std::cell::RefCell::new(None));
        let capture = std::rc::Rc::clone(&input_focus);
        cx.update(|window, app| {
            view.update(app, |this, cx| {
                this.open_extension_dialog_with_footer(
                    31,
                    "Fetch ref".into(),
                    Box::new(move |window, cx| {
                        let entity = cx.new(|cx| SynchronousFocusContent {
                            focus_handle: cx.focus_handle(),
                        });
                        let handle = entity.read(cx).focus_handle.clone();
                        window.focus(&handle, cx);
                        *capture.borrow_mut() = Some(handle);
                        entity.into()
                    }),
                    true,
                    window,
                    cx,
                );
            });
            let handle = input_focus
                .borrow()
                .clone()
                .expect("dialog content should create focus handle");
            assert!(
                handle.is_focused(window),
                "open_extension_dialog_with_footer must not clobber synchronous content focus"
            );
        });
    }
}
