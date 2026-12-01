use super::*;

fn push_entry(
    items: &mut Vec<ContextMenuItem>,
    debug_selectors: &mut FxHashMap<usize, SharedString>,
    debug_selector: &'static str,
    icon: &'static str,
    label: &'static str,
    disabled: bool,
    action: ActionBarOverflowAction,
) {
    let ix = items.len();
    items.push(ContextMenuItem::Entry {
        label: label.into(),
        icon: Some(icon.into()),
        shortcut: None,
        disabled,
        action: Box::new(ContextMenuAction::ActionBarOverflow(action)),
    });
    debug_selectors.insert(ix, debug_selector.into());
}

/// Priority overflow menu for secondary ActionBar controls when narrow windows
/// cannot fit their full text labels inline.
pub(super) fn model(
    this: &PopoverHost,
    include_branch: bool,
    include_stash: bool,
    include_terminal: bool,
    terminal_label: &'static str,
) -> ContextMenuModel {
    let active_repo = this.active_repo();
    let has_repo = active_repo.is_some();
    let can_stash = active_repo.is_some_and(|repo| {
        !repo.is_bare()
            && (repo
                .worktree_status_entries()
                .is_some_and(|entries| !entries.is_empty())
                || repo
                    .staged_status_entries()
                    .is_some_and(|entries| !entries.is_empty()))
    });

    let mut items = Vec::with_capacity(3);
    let mut debug_selectors = FxHashMap::with_capacity_and_hasher(3, Default::default());

    if include_branch {
        push_entry(
            &mut items,
            &mut debug_selectors,
            "action_bar_overflow_branch",
            "icons/git_branch.svg",
            "Create Branch…",
            !has_repo,
            ActionBarOverflowAction::CreateBranch,
        );
    }
    if include_stash {
        push_entry(
            &mut items,
            &mut debug_selectors,
            "action_bar_overflow_stash",
            crate::view::icons::STASH_ICON_PATH,
            "Create Stash…",
            !can_stash,
            ActionBarOverflowAction::CreateStash,
        );
    }
    if include_terminal {
        push_entry(
            &mut items,
            &mut debug_selectors,
            "action_bar_overflow_terminal",
            "icons/terminal.svg",
            terminal_label,
            !has_repo,
            ActionBarOverflowAction::ToggleTerminal,
        );
    }

    ContextMenuModel::new(items).with_entry_debug_selectors(debug_selectors)
}

pub(super) fn activate(
    this: &mut PopoverHost,
    action: ActionBarOverflowAction,
    window: &mut Window,
    cx: &mut gpui::Context<PopoverHost>,
) {
    match action {
        ActionBarOverflowAction::CreateBranch => {
            let Some(repo) = this.active_repo() else {
                this.close_popover_and_restore_focus(window, cx);
                return;
            };
            let repo_id = repo.id;
            let target = match &repo.head_branch {
                Loadable::Ready(head) => head.clone(),
                _ => "HEAD".to_string(),
            };
            let Some(anchor) = this.popover_anchor.clone() else {
                this.close_popover_and_restore_focus(window, cx);
                return;
            };
            this.open_popover(
                PopoverKind::CreateBranchFromRefPrompt {
                    repo_id,
                    target,
                    source_selectable: true,
                    name_prefix: String::new(),
                },
                anchor,
                window,
                cx,
            );
        }
        ActionBarOverflowAction::CreateStash => {
            let Some(anchor) = this.popover_anchor.clone() else {
                this.close_popover_and_restore_focus(window, cx);
                return;
            };
            this.open_popover(PopoverKind::StashPrompt, anchor, window, cx);
        }
        ActionBarOverflowAction::ToggleTerminal => {
            this.close_popover_and_restore_focus(window, cx);
            let _ = this.root_view.update(cx, |root, cx| {
                root.activate_terminal_button_for_active_repo(window, cx);
            });
        }
    }
}
