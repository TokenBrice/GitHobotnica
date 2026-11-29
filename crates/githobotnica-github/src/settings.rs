//! The GitHub page in Settings: which account is used and how it was found,
//! what is left of GitHub's rate limits, and how History shows authors.

use crate::api::{RateLimit, RateLimitSnapshot};
use crate::github::{Account, GitHub, github};
use crate::ui;
use gitcomet_extension_api::SettingsPageContext;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Button, settings_card, settings_detail_container, settings_info_row, settings_toggle_row,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{Context, Entity, Subscription, Window, div};
use gitcomet_ui_kit::ui_scale::UiScale;
use std::time::{SystemTime, UNIX_EPOCH};

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs())
}

/// "4812 of 5000 left · resets in 23 min".
fn describe_limit(limit: &RateLimit, now: u64) -> String {
    let minutes = limit.reset_at.saturating_sub(now).div_ceil(60);
    let reset = match minutes {
        0 => "resets now".to_string(),
        1 => "resets in 1 min".to_string(),
        minutes => format!("resets in {minutes} min"),
    };
    format!("{} of {} left · {reset}", limit.remaining, limit.limit)
}

pub struct AccountSettings {
    context: SettingsPageContext,
    github: Entity<GitHub>,
    _github: Subscription,
    always_show_avatars: bool,
}

impl AccountSettings {
    pub fn new(context: SettingsPageContext, cx: &mut Context<Self>) -> Self {
        let github = github(cx);
        let observe = cx.observe(&github, |_, _, cx| cx.notify());
        Self {
            context,
            github,
            _github: observe,
            always_show_avatars: crate::commit_details::always_show_avatars(),
        }
    }

    /// History keeps the choice and redraws with it.
    fn toggle_avatars(&mut self, cx: &mut Context<Self>) {
        crate::commit_details::set_always_show_avatars(!self.always_show_avatars);
        self.always_show_avatars = crate::commit_details::always_show_avatars();
        cx.notify();
    }
}

impl Render for AccountSettings {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.context.host.theme(cx);
        let scale = UiScale::current(cx);
        let status = theme.colors.status;
        let account = self.github.read(cx).account.clone();
        let (pill, login, source, problem) = match &account {
            Account::Checking => (
                ui::pill(theme, "Checking…", status.warning.foreground),
                "—".to_string(),
                "—".to_string(),
                None,
            ),
            Account::SignedIn { login, source, .. } => (
                ui::pill(theme, "Signed in", status.success.foreground),
                login.clone(),
                sentence(&source.describe()),
                None,
            ),
            Account::SignedOut(reason) => (
                ui::pill(theme, "Signed out", status.danger.foreground),
                "—".to_string(),
                "—".to_string(),
                Some(reason.clone()),
            ),
        };
        let checking = matches!(account, Account::Checking);
        let account_card = settings_card("gh-settings-account", "Account", theme)
            .child(
                settings_detail_container("gh-settings-account-rows", theme)
                    .child(settings_info_row(
                        "gh-settings-status",
                        "Status",
                        pill,
                        theme,
                    ))
                    .child(settings_info_row(
                        "gh-settings-login",
                        "Account",
                        login,
                        theme,
                    ))
                    .child(settings_info_row(
                        "gh-settings-source",
                        "Token source",
                        source,
                        theme,
                    )),
            )
            .child(
                settings_detail_container("gh-settings-auth", theme).child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2()
                        .child(ui::muted(
                            theme,
                            "GitHobotnica uses the login you already have: the GH_TOKEN or \
                             GITHUB_TOKEN environment variable, the GitHub CLI (gh auth login), \
                             or a github.com password stored by Git's credential helper, in \
                             that order. It stores no token of its own.",
                        ))
                        .children(problem.clone().map(|reason| ui::error_text(theme, reason)))
                        .child(
                            div().flex().child(
                                Button::new("gh-settings-check", "Check again")
                                    .disabled(checking)
                                    .busy(checking)
                                    .on_click(theme, cx, |this, _, _, cx| {
                                        this.github.update(cx, |github, cx| github.check(cx))
                                    }),
                            ),
                        ),
                ),
            );
        let snapshot = match &account {
            Account::SignedIn { client, .. } => client.rate_limit_snapshot(),
            _ => RateLimitSnapshot::default(),
        };
        let now = now();
        let limit = |resource: &str| {
            snapshot.resources.get(resource).map_or_else(
                || "Not used yet".to_string(),
                |limit| describe_limit(limit, now),
            )
        };
        let paused = snapshot
            .cooldown_until
            .filter(|until| *until > now)
            .map(|until| {
                format!(
                    "Paused for {} min after a secondary rate limit",
                    until.saturating_sub(now).div_ceil(60)
                )
            });
        let diagnostics = settings_card("gh-settings-diagnostics", "Diagnostics", theme).child(
            settings_detail_container("gh-settings-diagnostics-rows", theme)
                .child(settings_info_row(
                    "gh-settings-graphql",
                    "GraphQL rate limit",
                    limit("graphql"),
                    theme,
                ))
                .child(settings_info_row(
                    "gh-settings-rest",
                    "REST rate limit",
                    limit("core"),
                    theme,
                ))
                .children(paused.map(|paused| {
                    settings_info_row("gh-settings-cooldown", "Requests", paused, theme)
                }))
                .child(settings_info_row(
                    "gh-settings-error",
                    "Last error",
                    problem.unwrap_or_else(|| "None".to_string()),
                    theme,
                )),
        );
        let history = settings_card("gh-settings-history", "History", theme).child(
            settings_toggle_row(
                "gh-settings-avatars",
                "Always show History avatars on every row",
                self.always_show_avatars,
                theme,
                scale,
            )
            .on_click(cx.listener(|this, _, _, cx| this.toggle_avatars(cx))),
        );
        div()
            .flex()
            .flex_col()
            .gap_4()
            .text_size(theme.ui_text(TypeScale::BODY_SM))
            .text_color(theme.colors.foreground.primary)
            .child(account_card)
            .child(diagnostics)
            .child(history)
    }
}

/// "the GitHub CLI (gh)" → "The GitHub CLI (gh)".
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limits_read_as_what_is_left_and_when_it_resets() {
        let limit = RateLimit {
            remaining: 4812,
            limit: 5000,
            reset_at: 1_000 + 23 * 60 - 5,
        };
        assert_eq!(
            describe_limit(&limit, 1_000),
            "4812 of 5000 left · resets in 23 min"
        );
        assert_eq!(
            describe_limit(
                &RateLimit {
                    reset_at: 900,
                    ..limit
                },
                1_000
            ),
            "4812 of 5000 left · resets now"
        );
    }

    #[test]
    fn token_sources_start_a_sentence() {
        assert_eq!(sentence("the GitHub CLI (gh)"), "The GitHub CLI (gh)");
    }
}
