use super::*;
use crate::view::panes::diff::services::{DiffCommand, DiffPreference};

fn push_entry(
    items: &mut Vec<ContextMenuItem>,
    debug_selectors: &mut FxHashMap<usize, SharedString>,
    debug_selector: &'static str,
    icon: &'static str,
    label: &'static str,
    shortcut: Option<SharedString>,
    disabled: bool,
    action: DiffToolbarOverflowAction,
) {
    let ix = items.len();
    items.push(ContextMenuItem::Entry {
        label: label.into(),
        icon: Some(icon.into()),
        shortcut,
        disabled,
        action: Box::new(ContextMenuAction::DiffToolbarOverflow(action)),
    });
    debug_selectors.insert(ix, debug_selector.into());
}

/// Priority overflow menu for Diff header toolbar controls when narrow panes
/// cannot fit every control inline without clipping.
pub(super) fn model(
    this: &PopoverHost,
    include_content_mode: bool,
    include_edit: bool,
    include_annotate: bool,
    include_view_toggle: bool,
    cx: &App,
) -> ContextMenuModel {
    let pane = this.diff_renderer.read(cx);
    let diff_view = pane.diff_view;
    let content_mode = pane.diff_content_mode;
    let editing = pane.is_file_editor_active();
    let can_edit = pane.can_edit_current_target();
    let annotate_enabled = pane.annotate_enabled;
    let allow_annotate = pane.store.policy.allow_annotate;
    let alt = crate::kit::components::alt_shortcut;

    let mut items = Vec::with_capacity(8);
    let mut debug_selectors = FxHashMap::with_capacity_and_hasher(8, Default::default());

    if include_view_toggle {
        push_entry(
            &mut items,
            &mut debug_selectors,
            "diff_overflow_inline",
            if diff_view == DiffViewMode::Inline {
                "icons/check.svg"
            } else {
                "icons/diff_inline.svg"
            },
            "Inline diff view",
            Some(alt("I").into()),
            false,
            DiffToolbarOverflowAction::SetDiffView(DiffViewMode::Inline),
        );
        push_entry(
            &mut items,
            &mut debug_selectors,
            "diff_overflow_split",
            if diff_view == DiffViewMode::Split {
                "icons/check.svg"
            } else {
                "icons/diff_split.svg"
            },
            "Split diff view",
            Some(alt("S").into()),
            false,
            DiffToolbarOverflowAction::SetDiffView(DiffViewMode::Split),
        );
    }

    if include_content_mode {
        if !items.is_empty() {
            items.push(ContextMenuItem::Separator);
        }
        push_entry(
            &mut items,
            &mut debug_selectors,
            "diff_overflow_content_full",
            if content_mode == DiffContentMode::Full {
                "icons/check.svg"
            } else {
                "icons/file.svg"
            },
            "Full file",
            None,
            false,
            DiffToolbarOverflowAction::SetDiffContentMode(DiffContentMode::Full),
        );
        push_entry(
            &mut items,
            &mut debug_selectors,
            "diff_overflow_content_collapsed",
            if content_mode == DiffContentMode::Collapsed {
                "icons/check.svg"
            } else {
                "icons/file.svg"
            },
            "Changes only",
            None,
            false,
            DiffToolbarOverflowAction::SetDiffContentMode(DiffContentMode::Collapsed),
        );
    }

    if include_edit || include_annotate {
        if !items.is_empty() {
            items.push(ContextMenuItem::Separator);
        }
        if include_edit {
            push_entry(
                &mut items,
                &mut debug_selectors,
                "diff_overflow_edit",
                "icons/pencil.svg",
                if editing {
                    "Exit edit mode"
                } else {
                    "Edit file"
                },
                Some(alt("E").into()),
                !can_edit && !editing,
                DiffToolbarOverflowAction::ToggleEdit,
            );
        }
        if include_annotate {
            push_entry(
                &mut items,
                &mut debug_selectors,
                "diff_overflow_annotate",
                if annotate_enabled {
                    "icons/check.svg"
                } else {
                    "icons/history.svg"
                },
                if annotate_enabled {
                    "Hide blame annotations"
                } else {
                    "Show blame annotations"
                },
                Some(alt("B").into()),
                !allow_annotate,
                DiffToolbarOverflowAction::ToggleAnnotate,
            );
        }
    }

    ContextMenuModel::new(items).with_entry_debug_selectors(debug_selectors)
}

pub(super) fn activate(
    this: &mut PopoverHost,
    action: DiffToolbarOverflowAction,
    window: &mut Window,
    cx: &mut gpui::Context<PopoverHost>,
) {
    this.close_popover_and_restore_focus(window, cx);
    this.diff_renderer.update(cx, |pane, cx| match action {
        DiffToolbarOverflowAction::SetDiffView(mode) => {
            pane.set_diff_view_mode(mode, cx);
            pane.restore_diff_panel_focus_after_toolbar_action(window, cx);
            if pane.hosted_decor.is_none() {
                pane.commands
                    .defer(DiffCommand::Preference(DiffPreference::Layout(mode)), cx);
            }
            cx.notify();
        }
        DiffToolbarOverflowAction::SetDiffContentMode(mode) => {
            pane.set_diff_content_mode_and_persist(mode, cx);
            pane.restore_diff_panel_focus_after_toolbar_action(window, cx);
            cx.notify();
        }
        DiffToolbarOverflowAction::ToggleEdit => {
            pane.toggle_file_editor(window, cx);
        }
        DiffToolbarOverflowAction::ToggleAnnotate => {
            if !pane.store.policy.allow_annotate {
                return;
            }
            let next = !pane.annotate_enabled;
            pane.set_annotate_enabled(next, cx);
            pane.restore_diff_panel_focus_after_toolbar_action(window, cx);
            if pane.hosted_decor.is_none() {
                pane.commands
                    .defer(DiffCommand::Preference(DiffPreference::Annotate(next)), cx);
            }
            cx.notify();
        }
    });
}
