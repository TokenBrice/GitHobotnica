//! The commit message form: submit gating, submission, and the commit box.

use super::*;
use crate::view::pending_commit::PendingCommit;
use gitcomet_core::services::GitHooks;

pub(super) fn commit_allowed(is_merge_active: bool, staged_count: usize) -> bool {
    staged_count > 0 || is_merge_active
}

/// The commit options a submit carries.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct CommitOptions {
    pub(super) amend: bool,
    pub(super) push_after: bool,
    pub(super) skip_hooks: bool,
}

impl CommitOptions {
    pub(super) fn msg(self, repo_id: RepoId, message: String) -> Msg {
        let hooks = GitHooks::from_skip(self.skip_hooks);
        Msg::Commit {
            repo_id,
            request: gitcomet_state::model::CommitRequest {
                message,
                amend: self.amend,
                push_after_commit: self.push_after,
                hooks,
            },
        }
    }

    /// The commit button's label and tooltip. Skipped hooks show on the button
    /// itself, since the choice outlasts the commit it was made for.
    pub(super) fn button_text(self) -> (&'static str, &'static str) {
        match (self.amend, self.push_after, self.skip_hooks) {
            (false, false, false) => ("Commit", "Commit staged changes"),
            (false, true, false) => ("Commit & Push", "Commit staged changes and push"),
            (true, false, false) => ("Amend", "Amend the previous commit"),
            (true, true, false) => (
                "Amend & Push",
                "Amend the previous commit; published amends require explicit force push with lease",
            ),
            (false, false, true) => (
                "Commit without Hooks",
                "Commit staged changes without running the pre-commit and commit-msg hooks",
            ),
            (false, true, true) => (
                "Commit & Push without Hooks",
                "Commit staged changes and push without running the pre-commit, commit-msg and pre-push hooks",
            ),
            (true, false, true) => (
                "Amend without Hooks",
                "Amend the previous commit without running the pre-commit and commit-msg hooks",
            ),
            (true, true, true) => (
                "Amend & Push without Hooks",
                "Amend the previous commit without running the pre-commit, commit-msg and pre-push hooks; published amends require explicit force push with lease",
            ),
        }
    }
}

impl DetailsPaneView {
    pub(super) fn can_submit_commit(&self, message: &str) -> bool {
        let Some(repo) = self.active_repo() else {
            return false;
        };
        if repo.is_bare()
            || self.pending_commits.contains_key(&repo.id)
            || repo.commit_in_flight > 0
        {
            return false;
        }
        if message.trim().is_empty() {
            return false;
        }
        if self.commit_amend_enabled {
            return amend_allowed(repo);
        }
        let staged_count = repo
            .staged_status_entries()
            .map_or(0, |entries| entries.len());
        let is_merge_active = merge_in_progress(repo);
        commit_allowed(is_merge_active, staged_count)
    }

    fn submit_commit(&mut self, push_after_commit: bool, cx: &mut gpui::Context<Self>) -> bool {
        self.submit_commit_with_options(push_after_commit, None, cx)
    }

    pub(in crate::view) fn submit_commit_with_options(
        &mut self,
        push_after_commit: bool,
        skip_hooks_override: Option<bool>,
        cx: &mut gpui::Context<Self>,
    ) -> bool {
        let Some(repo_id) = self.active_repo_id() else {
            return false;
        };
        let message = self
            .commit_message_input
            .read_with(cx, |input, _| input.text().to_string());
        let mut options = self.commit_options(push_after_commit);
        if let Some(skip_hooks) = skip_hooks_override {
            options.skip_hooks = skip_hooks;
        }
        if !self.can_submit_commit(&message) {
            return false;
        }

        self.pending_commits.insert(
            repo_id,
            PendingCommit::new(
                &self.state,
                repo_id,
                options.amend,
                message.trim().to_string().into(),
            ),
        );
        self.store
            .dispatch(options.msg(repo_id, message.trim().to_string()));
        cx.notify();
        true
    }

    pub(in crate::view) fn commit_submit_menu_state(&self, cx: &App) -> (bool, bool, bool) {
        let message = self
            .commit_message_input
            .read_with(cx, |input, _| input.text().to_string());
        (
            self.commit_amend_enabled,
            self.commit_skip_hooks_enabled,
            self.can_submit_commit(&message),
        )
    }

    fn commit_options(&self, push_after: bool) -> CommitOptions {
        CommitOptions {
            amend: self.commit_amend_enabled,
            push_after,
            skip_hooks: self.commit_skip_hooks_enabled,
        }
    }

    pub(in crate::view) fn handle_commit_submit_shortcut(
        &mut self,
        push_after_commit: bool,
        window: &Window,
        cx: &mut gpui::Context<Self>,
    ) -> bool {
        if !push_after_commit && self.handle_commit_reword_submit_shortcut(window, cx) {
            return true;
        }
        if !self
            .commit_message_input
            .read(cx)
            .focus_handle()
            .is_focused(window)
        {
            return false;
        }

        let _ = self.submit_commit(push_after_commit, cx);
        true
    }

    pub(in crate::view) fn commit_box(&mut self, cx: &mut gpui::Context<Self>) -> gpui::Div {
        let theme = AppTheme::current(cx);
        let ui_scale_percent = crate::ui_scale::current(cx).percent;
        let scaled_px = crate::ui_scale::scaler(ui_scale_percent);
        let commit_in_flight = self
            .active_repo()
            .is_some_and(|repo| repo.commit_in_flight > 0);
        let commit_message_text = self.commit_message_input.read(cx).text().to_string();
        let can_submit_commit = self.can_submit_commit(&commit_message_text);
        let repo_key = self.active_repo_id().map(|id| id.0).unwrap_or(0);
        let subject_len = commit_message_text
            .lines()
            .next()
            .map_or(0, |line| line.chars().count());
        let subject_counter_color = {
            let raw = if subject_len > 72 {
                theme.colors.status.danger.foreground
            } else if subject_len > 50 {
                theme.colors.status.warning.foreground
            } else {
                theme.colors.foreground.secondary
            };
            crate::theme::readable_on(raw, theme.colors.surface.canvas, crate::theme::WCAG_AA_TEXT)
        };
        let accent_icon_color = theme.colors.accent.on_solid;
        let options = self.commit_options(false);
        let amend = options.amend;
        let (commit_label, commit_tooltip) = options.button_text();
        let commit_menu_invoker: SharedString = "commit_submit_menu".into();
        let commit_menu_active = self
            .active_context_menu_invoker
            .as_ref()
            .is_some_and(|id| id.as_ref() == commit_menu_invoker.as_ref());
        let previous_messages_invoker: SharedString = "previous_commit_messages".into();
        let previous_messages_active = self
            .active_context_menu_invoker
            .as_ref()
            .is_some_and(|id| id.as_ref() == previous_messages_invoker.as_ref());
        let menu_selected_bg = components::control_open_background(theme);
        let previous_messages_icon_color = if previous_messages_active {
            theme.colors.accent.foreground
        } else {
            theme.colors.foreground.secondary
        };
        let commit_message = div()
            .id(("commit_message_container", repo_key))
            .w_full()
            .min_w(px(0.0))
            .child(self.commit_message_input.clone());
        let commit_start_slot: components::ButtonSlot = if commit_in_flight {
            components::ButtonSlot::spinner(
                ("commit_spinner", repo_key),
                accent_icon_color,
                scaled_px(14.0),
            )
        } else {
            svg_icon("icons/check.svg", accent_icon_color, scaled_px(14.0))
                .debug_selector(|| "commit_button_icon".to_string())
                .into()
        };
        let commit_main = components::Button::new("commit", commit_label)
            .start_slot(commit_start_slot)
            .style(components::ButtonStyle::Accent)
            .disabled(!can_submit_commit)
            .truncate_label();
        let commit_menu = components::Button::new("commit_submit_menu", "")
            .start_slot(
                svg_icon("icons/chevron_down.svg", accent_icon_color, scaled_px(12.0))
                    .debug_selector(|| "commit_submit_menu_icon".to_string()),
            )
            .style(components::ButtonStyle::Accent)
            .open(commit_menu_active)
            .disabled(!can_submit_commit);
        let commit_submit_split = components::SplitButton::from_buttons(
            commit_main,
            commit_menu,
            cx,
            |button, cx| {
                button
                    .on_click(theme, cx, |this, _e, _w, cx| {
                        let _ = this.submit_commit(false, cx);
                    })
                    .flex_1()
                    .debug_selector(|| "commit_button".to_string())
                    .gitcomet_tooltip_keyed(
                        theme,
                        commit_tooltip.into(),
                        vec![components::secondary_shortcut("Enter").into()],
                    )
            },
            |button, cx| {
                let invoker = commit_menu_invoker.clone();
                button
                    .on_click_with_bounds(theme, cx, move |this, _e, bounds, window, cx| {
                        let Some(repo_id) = this.active_repo_id() else {
                            return;
                        };
                        this.open_popover_at(
                            PopoverKind::CommitSubmitMenu { repo_id }.invoked_by(invoker.clone()),
                            bounds.bottom_left(),
                            window,
                            cx,
                        );
                    })
                    .debug_selector(|| "commit_submit_menu_button".to_string())
                    .gitcomet_tooltip(theme, "More commit actions…".into())
            },
        )
        .style(components::SplitButtonStyle::Accent)
        .disabled(!can_submit_commit)
        .render(theme, ui_scale_percent)
        .w_full()
        .debug_selector(|| "commit_submit_button".to_string());

        let amend_toggle = components::Checkbox::new("commit_amend_toggle", amend)
            .label("Amend previous commit")
            .on_toggle(theme, cx, |this, _next, _w, cx| {
                this.toggle_commit_amend(cx);
            });
        let skip_hooks_toggle =
            components::Checkbox::new("commit_skip_hooks_toggle", options.skip_hooks)
                .label("Skip hooks")
                .on_toggle(theme, cx, |this, _next, _w, cx| {
                    this.toggle_commit_skip_hooks(cx);
                })
                .gitcomet_tooltip(
                    theme,
                    "Skip the pre-commit, commit-msg and pre-push hooks until this window closes"
                        .into(),
                );
        let subject_counter = div()
            .id("commit_subject_counter")
            .debug_selector(|| "commit_subject_counter".to_string())
            .flex_none()
            .text_size(theme.ui_text(11.0))
            .font_weight(FontWeight::MEDIUM)
            .font_features(gitcomet_ui_kit::font_preferences::ui_tabular_font_features())
            .text_color(subject_counter_color)
            .gitcomet_tooltip(
                theme,
                format!("Subject line length ({subject_len} chars — recommended ≤ 50, max 72)")
                    .into(),
            )
            .child(format!("{subject_len}/72"));
        let previous_messages_menu = components::Button::new("previous_commit_messages", "")
            .start_slot(
                svg_icon(
                    "icons/history.svg",
                    previous_messages_icon_color,
                    scaled_px(14.0),
                )
                .debug_selector(|| "previous_commit_messages_icon".to_string()),
            )
            .style(components::ButtonStyle::Subtle)
            .open(previous_messages_active)
            .selected_bg(menu_selected_bg)
            .disabled(self.active_repo_id().is_none())
            .on_click(theme, cx, move |this, e, window, cx| {
                let Some(repo_id) = this.active_repo_id() else {
                    return;
                };

                this.open_popover_at(
                    (PopoverKind::PreviousCommitMessagesMenu { repo_id })
                        .invoked_by(previous_messages_invoker.clone()),
                    e.position(),
                    window,
                    cx,
                );
            })
            .debug_selector(|| "previous_commit_messages_button".to_string())
            .gitcomet_tooltip(theme, "Previous commit messages".into());
        let message_card = div()
            .flex()
            .flex_col()
            .w_full()
            .border_1()
            .border_color(theme.colors.stroke.default)
            .rounded(px(theme.radii.panel))
            .rounded_smoothing_ios()
            .overflow_hidden()
            .child(div().px_3().py_2().child(commit_message));
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(message_card)
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x_2()
                            .gap_y_1()
                            .child(amend_toggle)
                            .child(skip_hooks_toggle),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(subject_counter)
                            .children(self.extension_commit_items.iter().cloned())
                            .child(previous_messages_menu),
                    ),
            )
            .child(commit_submit_split)
    }
}
