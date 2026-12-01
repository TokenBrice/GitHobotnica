use super::*;

fn push_entry(
    items: &mut Vec<ContextMenuItem>,
    debug_selectors: &mut FxHashMap<usize, SharedString>,
    debug_selector: &'static str,
    icon: &'static str,
    label: &'static str,
    shortcut: Option<SharedString>,
    disabled: bool,
    action: CommitSubmitMenuAction,
) {
    let ix = items.len();
    items.push(ContextMenuItem::Entry {
        label: label.into(),
        icon: Some(icon.into()),
        shortcut,
        disabled,
        action: Box::new(ContextMenuAction::CommitSubmitMenu(action)),
    });
    debug_selectors.insert(ix, debug_selector.into());
}

/// Secondary commit actions anchored to the Commit split button dropdown.
pub(super) fn model(this: &PopoverHost, cx: &App) -> ContextMenuModel {
    let (amend, skip_hooks, can_submit) = this
        .details_pane
        .read_with(cx, |pane, cx| pane.commit_submit_menu_state(cx));

    let push_label = match (amend, skip_hooks) {
        (false, false) => "Commit & Push",
        (true, false) => "Amend & Push",
        (false, true) => "Commit & Push without Hooks",
        (true, true) => "Amend & Push without Hooks",
    };
    let no_hooks_label = if amend {
        "Amend without Hooks"
    } else {
        "Commit without Hooks"
    };
    let push_no_hooks_label = if amend {
        "Amend & Push without Hooks"
    } else {
        "Commit & Push without Hooks"
    };

    let mut items = Vec::with_capacity(3);
    let mut debug_selectors = FxHashMap::with_capacity_and_hasher(3, Default::default());

    push_entry(
        &mut items,
        &mut debug_selectors,
        "commit_menu_commit_and_push",
        "icons/arrow_up.svg",
        push_label,
        Some(components::secondary_shortcut("Shift+Enter").into()),
        !can_submit,
        CommitSubmitMenuAction::Push,
    );
    if !skip_hooks {
        push_entry(
            &mut items,
            &mut debug_selectors,
            "commit_menu_commit_no_hooks",
            "icons/check.svg",
            no_hooks_label,
            None,
            !can_submit,
            CommitSubmitMenuAction::WithoutHooks,
        );
        push_entry(
            &mut items,
            &mut debug_selectors,
            "commit_menu_commit_and_push_no_hooks",
            "icons/arrow_up.svg",
            push_no_hooks_label,
            None,
            !can_submit,
            CommitSubmitMenuAction::PushWithoutHooks,
        );
    }

    ContextMenuModel::new(items).with_entry_debug_selectors(debug_selectors)
}

pub(super) fn activate(
    this: &mut PopoverHost,
    action: CommitSubmitMenuAction,
    window: &mut Window,
    cx: &mut gpui::Context<PopoverHost>,
) {
    this.close_popover_and_restore_focus(window, cx);
    let (push_after, skip_hooks_override) = match action {
        CommitSubmitMenuAction::Push => (true, None),
        CommitSubmitMenuAction::WithoutHooks => (false, Some(true)),
        CommitSubmitMenuAction::PushWithoutHooks => (true, Some(true)),
    };
    this.details_pane.update(cx, |pane, cx| {
        let _ = pane.submit_commit_with_options(push_after, skip_hooks_override, cx);
    });
}
