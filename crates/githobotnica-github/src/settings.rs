//! The GitHub page in Settings: account hero and sign-in helper, detected
//! remotes, read-only visual API rate-limit meters, and persisted History &
//! merge preferences.

use crate::api::{MergeMethod, RateLimit, RateLimitSnapshot};
use crate::github::{Account, GitHub, github};
use crate::preferences::{self, GitHubPreferences};
use crate::remotes::{GitHubRemote, configured_host, github_remotes};
use crate::ui;
use gitcomet_extension_api::{HostError, NotificationKind, SettingsPageContext};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::clipboard::{self, CopySource};
use gitcomet_ui_kit::components::{
    Badge, BadgeTone, Banner, BannerTone, Button, ButtonStyle, MonoChip, Segment, SegmentedControl,
    progress_bar, settings_card, settings_card_with_action, settings_detail_container,
    settings_info_row, settings_toggle_row,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    Context, Entity, FontWeight, Rgba, SharedString, Stateful, Subscription, Window, div,
};
use gitcomet_ui_kit::theme::{AppTheme, with_alpha};
use gitcomet_ui_kit::ui_scale::UiScale;
use std::time::{SystemTime, UNIX_EPOCH};

const MERGE_METHODS: [(MergeMethod, &str); 3] = [
    (MergeMethod::Squash, "Squash"),
    (MergeMethod::Merge, "Merge"),
    (MergeMethod::Rebase, "Rebase"),
];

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

/// Returns `(remaining_fraction, bar_fill_color)` for a rate limit bucket:
/// green (`>= 20%`), amber (`5%..20%`), red (`< 5%`).
fn rate_limit_meter(limit: Option<&RateLimit>, theme: AppTheme) -> (f32, Rgba) {
    let Some(limit) = limit else {
        return (0.0, theme.colors.foreground.secondary);
    };
    if limit.limit == 0 {
        return (0.0, theme.colors.status.danger.foreground);
    }
    let fraction = (limit.remaining as f32 / limit.limit as f32).clamp(0.0, 1.0);
    let color = if fraction >= 0.20 {
        theme.colors.status.success.foreground
    } else if fraction >= 0.05 {
        theme.colors.status.warning.foreground
    } else {
        theme.colors.status.danger.foreground
    };
    (fraction, color)
}

fn sign_in_command() -> String {
    match configured_host() {
        Some(host) if host != "github.com" => format!("gh auth login --hostname {host}"),
        _ => "gh auth login".to_string(),
    }
}

pub struct AccountSettings {
    context: SettingsPageContext,
    github: Entity<GitHub>,
    _github: Subscription,
    prefs: GitHubPreferences,
}

impl AccountSettings {
    pub fn new(context: SettingsPageContext, cx: &mut Context<Self>) -> Self {
        let github = github(cx);
        let observe = cx.observe(&github, |_, _, cx| cx.notify());
        Self {
            context,
            github,
            _github: observe,
            prefs: preferences::current(),
        }
    }

    fn update_prefs(&mut self, edit: impl FnOnce(&mut GitHubPreferences), cx: &mut Context<Self>) {
        preferences::update(edit);
        self.prefs = preferences::current();
        cx.notify();
    }

    fn open_sign_in_terminal(&mut self, command: String, cx: &mut Context<Self>) {
        let target = match self.context.host.active_repository(cx) {
            Ok(Some(repo)) => Some((self.context.host.clone(), repo)),
            _ => crate::github::active_main_repository(cx),
        };
        if let Some((host, repo)) = target {
            match host.open_terminal_with_command(&repo, repo.workdir(), &command, cx) {
                Ok(()) => return,
                Err(HostError::Unsupported) => {
                    clipboard::write_text(cx, command.clone(), CopySource::Extension);
                    match host.open_terminal(&repo, repo.workdir(), cx) {
                        Ok(()) => {
                            let _ = self.context.host.notify(
                                format!("Copied `{command}` — paste it in your terminal, then click Check again."),
                                cx,
                            );
                            return;
                        }
                        Err(HostError::WindowClosed) => {
                            crate::github::unregister_main_window(host.id(), cx);
                        }
                        Err(_) => {}
                    }
                }
                Err(HostError::WindowClosed) => {
                    crate::github::unregister_main_window(host.id(), cx);
                }
                Err(_) => {}
            }
        }
        clipboard::write_text(cx, command.clone(), CopySource::Extension);
        let _ = self.context.host.notify(
            format!("Copied `{command}` — run it in your terminal, then click Check again."),
            cx,
        );
    }

    fn active_remotes(&self, cx: &mut Context<Self>) -> Option<Vec<GitHubRemote>> {
        if let Ok(Some(repo)) = self.context.host.active_repository(cx)
            && let Ok(state) = self.context.host.state(cx)
        {
            return Some(github_remotes(&state, repo.repo_id()));
        }
        let (host, repo) = crate::github::active_main_repository(cx)?;
        match host.state(cx) {
            Ok(state) => Some(github_remotes(&state, repo.repo_id())),
            Err(HostError::WindowClosed) => {
                crate::github::unregister_main_window(host.id(), cx);
                None
            }
            Err(_) => None,
        }
    }
}

fn rate_limit_row(
    id: &'static str,
    label: &'static str,
    limit: Option<&RateLimit>,
    now: u64,
    theme: AppTheme,
    scale: UiScale,
) -> Stateful<gitcomet_ui_kit::gpui::Div> {
    let summary = limit.map_or_else(
        || "Not used yet".to_string(),
        |limit| describe_limit(limit, now),
    );
    let (fraction, fill) = rate_limit_meter(limit, theme);
    div()
        .id(id)
        .w_full()
        .flex()
        .flex_col()
        .gap_1p5()
        .px_2()
        .py_2()
        .border_b_1()
        .border_color(theme.colors.stroke.hairline)
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.colors.foreground.primary)
                        .child(label),
                )
                .child(
                    ui::tabular_div()
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(theme.colors.foreground.secondary)
                        .child(summary),
                ),
        )
        .child(progress_bar(theme, scale, fraction, fill))
}

impl Render for AccountSettings {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.context.host.theme(cx);
        let scale = UiScale::current(cx);
        let account = self.github.read(cx).account.clone();
        let checking = matches!(account, Account::Checking);
        let login_cmd = sign_in_command();

        let (avatar, heading, badge, subtitle, problem, signed_out) = match &account {
            Account::Checking => (
                div()
                    .size(scale.px(36.0))
                    .rounded_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(with_alpha(theme.colors.status.warning.foreground, 0.14))
                    .child(gitcomet_ui_kit::icons::svg_spinner(
                        "gh-settings-checking-spinner",
                        theme.colors.status.warning.foreground,
                        scale.px(16.0),
                    )),
                "Checking GitHub account…".to_string(),
                Badge::new("Checking…")
                    .tone(BadgeTone::Warning)
                    .render(theme, scale),
                "Looking for an existing GitHub token".to_string(),
                None,
                false,
            ),
            Account::SignedIn {
                login,
                avatar_url,
                source,
                ..
            } => (
                ui::avatar_for_login(
                    &self.context.host,
                    theme,
                    scale.px(36.0),
                    login,
                    avatar_url.as_deref(),
                    cx,
                ),
                format!("@{login}"),
                Badge::new("Signed in")
                    .tone(BadgeTone::Success)
                    .render(theme, scale),
                sentence(&source.describe()),
                None,
                false,
            ),
            Account::SignedOut(reason) => (
                div()
                    .size(scale.px(36.0))
                    .rounded_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(theme.colors.surface.raised)
                    .border_1()
                    .border_color(theme.colors.stroke.hairline)
                    .child(ui::icon(
                        ui::ICON_PULL,
                        theme.colors.foreground.secondary,
                        scale.scale_f32(16.0),
                    )),
                "Not signed in".to_string(),
                Badge::new("Signed out")
                    .tone(BadgeTone::Danger)
                    .render(theme, scale),
                "Authenticate via GitHub CLI or environment token".to_string(),
                Some(reason.clone()),
                true,
            ),
        };

        let check_button = Button::new("gh-settings-check", "Check again")
            .disabled(checking)
            .busy(checking)
            .on_click(theme, cx, |this, _, _, cx| {
                this.github.update(cx, |github, cx| github.check(cx))
            });

        let account_hero = div()
            .id("gh-settings-hero")
            .flex()
            .items_center()
            .gap_3()
            .p_2p5()
            .child(avatar)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(theme.ui_text(TypeScale::BODY))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.colors.foreground.primary)
                                    .truncate()
                                    .child(heading),
                            )
                            .child(badge),
                    )
                    .child(ui::muted(theme, subtitle)),
            );

        let sign_in_box = signed_out.then(|| {
            let copy_cmd = login_cmd.clone();
            let term_cmd = login_cmd.clone();
            div()
                .flex()
                .flex_col()
                .gap_2()
                .p_2()
                .children(
                    problem.clone().map(|reason| {
                        Banner::new(BannerTone::Warning, reason).render(theme, scale)
                    }),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(MonoChip::new(login_cmd.clone()).render(theme, scale))
                        .child(Button::new("gh-settings-copy-login", "Copy").on_click(
                            theme,
                            cx,
                            move |this, _, _, cx| {
                                clipboard::write_text(cx, copy_cmd.clone(), CopySource::Extension);
                                let _ = this.context.host.toast(
                                    NotificationKind::Success,
                                    "Copied login command",
                                    Vec::new(),
                                    cx,
                                );
                            },
                        ))
                        .child(
                            Button::new("gh-settings-open-terminal", "Open terminal to sign in")
                                .style(ButtonStyle::Accent)
                                .on_click(theme, cx, move |this, _, _, cx| {
                                    this.open_sign_in_terminal(term_cmd.clone(), cx);
                                }),
                        ),
                )
        });

        let account_card =
            settings_card_with_action("gh-settings-account", "Account", check_button, theme)
                .child(
                    settings_detail_container("gh-settings-account-rows", theme)
                        .child(account_hero)
                        .children(sign_in_box),
                )
                .child(div().px_2().py_1().child(ui::muted(
                    theme,
                    "GitHobotnica uses the login you already have: the GH_TOKEN or \
                         GITHUB_TOKEN environment variable, the GitHub CLI (gh auth login), \
                         or a github.com password stored by Git's credential helper, in \
                         that order. It stores no token of its own.",
                )));

        // Detected Remotes card
        let signed_in_client = match &account {
            Account::SignedIn { client, .. } => Some(client),
            _ => None,
        };
        let remotes_body = match self.active_remotes(cx) {
            Some(remotes) if !remotes.is_empty() => {
                let len = remotes.len();
                let mut rows = settings_detail_container("gh-settings-remotes-rows", theme);
                for (ix, remote) in remotes.into_iter().enumerate() {
                    let status_badge = match signed_in_client {
                        Some(client) if client.supports(&remote.repo) => {
                            Badge::new("Connected").tone(BadgeTone::Success)
                        }
                        Some(_) => Badge::new("Different host").tone(BadgeTone::Warning),
                        None => Badge::new("Signed out").tone(BadgeTone::Neutral),
                    };
                    rows = rows.child(
                        div()
                            .id(("gh-settings-remote", ix))
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_2()
                            .py_1p5()
                            .when(ix + 1 < len, |row| {
                                row.border_b_1().border_color(theme.colors.stroke.hairline)
                            })
                            .child(MonoChip::new(remote.remote).render(theme, scale))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.colors.foreground.primary)
                                            .truncate()
                                            .child(remote.repo.slug()),
                                    )
                                    .child(ui::muted(theme, remote.repo.host)),
                            )
                            .child(status_badge.render(theme, scale)),
                    );
                }
                rows.into_any_element()
            }
            Some(_) => div()
                .px_2()
                .py_1p5()
                .child(ui::muted(
                    theme,
                    "No GitHub remotes detected in the active repository.",
                ))
                .into_any_element(),
            None => div()
                .px_2()
                .py_1p5()
                .child(ui::muted(
                    theme,
                    "Open a repository window to inspect its detected GitHub remotes.",
                ))
                .into_any_element(),
        };
        let remotes_card =
            settings_card("gh-settings-remotes", "Detected remotes", theme).child(remotes_body);

        // API Rate Limits & Diagnostics card (strictly read-only cached snapshot)
        let snapshot = match &account {
            Account::SignedIn { client, .. } => client.rate_limit_snapshot(),
            _ => RateLimitSnapshot::default(),
        };
        let now = now();
        let paused = snapshot
            .cooldown_until
            .filter(|until| *until > now)
            .map(|until| {
                format!(
                    "Background requests paused for {} min after a secondary rate limit.",
                    until.saturating_sub(now).div_ceil(60)
                )
            });
        let diagnostics = settings_card("gh-settings-diagnostics", "API rate limits", theme)
            .children(paused.map(|message| {
                div()
                    .px_1()
                    .pb_1()
                    .child(Banner::new(BannerTone::Warning, message).render(theme, scale))
            }))
            .child(
                settings_detail_container("gh-settings-diagnostics-rows", theme)
                    .child(rate_limit_row(
                        "gh-settings-graphql",
                        "GraphQL API",
                        snapshot.resources.get("graphql"),
                        now,
                        theme,
                        scale,
                    ))
                    .child(rate_limit_row(
                        "gh-settings-rest",
                        "REST API",
                        snapshot.resources.get("core"),
                        now,
                        theme,
                        scale,
                    ))
                    .child(settings_info_row(
                        "gh-settings-error",
                        "Last error",
                        problem.unwrap_or_else(|| "None".to_string()),
                        theme,
                    )),
            );

        // Preferences card
        let mut merge_control = SegmentedControl::new("gh-settings-merge-method");
        for (method, label) in MERGE_METHODS {
            merge_control = merge_control.segment(
                Segment::new(
                    SharedString::from(format!("gh-settings-merge-{method:?}")),
                    label,
                )
                .selected(self.prefs.default_merge_method == method),
            );
        }
        let merge_control = merge_control.render(theme, scale, cx, |this, index, _, cx| {
            if let Some((method, _)) = MERGE_METHODS.get(index) {
                let method = *method;
                this.update_prefs(|prefs| prefs.default_merge_method = method, cx);
            }
        });

        let preferences_card = settings_card("gh-settings-history", "Preferences", theme)
            .child(
                settings_toggle_row(
                    "gh-settings-pr-badges",
                    "Show PR badges in History",
                    self.prefs.show_pr_badges,
                    theme,
                    scale,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.update_prefs(|prefs| prefs.show_pr_badges = !prefs.show_pr_badges, cx);
                })),
            )
            .child(
                settings_toggle_row(
                    "gh-settings-ci-marks",
                    "Show CI check marks in History",
                    self.prefs.show_ci_marks,
                    theme,
                    scale,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.update_prefs(|prefs| prefs.show_ci_marks = !prefs.show_ci_marks, cx);
                })),
            )
            .child(
                settings_toggle_row(
                    "gh-settings-commit-previews",
                    "Show commit-body previews in History",
                    self.prefs.show_commit_previews,
                    theme,
                    scale,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.update_prefs(
                        |prefs| prefs.show_commit_previews = !prefs.show_commit_previews,
                        cx,
                    );
                })),
            )
            .child(
                settings_toggle_row(
                    "gh-settings-avatars",
                    "Always show History avatars on every row",
                    self.prefs.always_show_avatars,
                    theme,
                    scale,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.update_prefs(
                        |prefs| prefs.always_show_avatars = !prefs.always_show_avatars,
                        cx,
                    );
                })),
            )
            .child(
                div()
                    .id("gh-settings-default-merge")
                    .w_full()
                    .px_2()
                    .py_2()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(theme.ui_text(14.0))
                                    .text_color(theme.colors.foreground.primary)
                                    .child("Default pull request merge method"),
                            )
                            .child(ui::muted(
                                theme,
                                "Pre-selected when allowed by the repository.",
                            )),
                    )
                    .child(div().flex_none().child(merge_control)),
            );

        div()
            .flex()
            .flex_col()
            .gap_4()
            .text_size(theme.ui_text(TypeScale::BODY_SM))
            .text_color(theme.colors.foreground.primary)
            .child(account_card)
            .child(remotes_card)
            .child(diagnostics)
            .child(preferences_card)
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
    fn rate_limit_meter_uses_semantic_thresholds() {
        let theme = AppTheme::gitcomet_dark();
        let (frac, color) = rate_limit_meter(None, theme);
        assert_eq!(frac, 0.0);
        assert_eq!(color, theme.colors.foreground.secondary);

        let (frac, color) = rate_limit_meter(
            Some(&RateLimit {
                remaining: 4000,
                limit: 5000,
                reset_at: 0,
            }),
            theme,
        );
        assert!((frac - 0.8).abs() < 1e-6);
        assert_eq!(color, theme.colors.status.success.foreground);

        let (frac, color) = rate_limit_meter(
            Some(&RateLimit {
                remaining: 500,
                limit: 5000,
                reset_at: 0,
            }),
            theme,
        );
        assert!((frac - 0.1).abs() < 1e-6);
        assert_eq!(color, theme.colors.status.warning.foreground);

        let (frac, color) = rate_limit_meter(
            Some(&RateLimit {
                remaining: 100,
                limit: 5000,
                reset_at: 0,
            }),
            theme,
        );
        assert!((frac - 0.02).abs() < 1e-6);
        assert_eq!(color, theme.colors.status.danger.foreground);
    }

    #[test]
    fn token_sources_start_a_sentence() {
        assert_eq!(sentence("the GitHub CLI (gh)"), "The GitHub CLI (gh)");
    }

    #[gpui::test]
    fn standalone_settings_uses_open_main_window_for_remotes_and_terminal(
        cx: &mut gpui::TestAppContext,
    ) {
        use gitcomet_core::domain::{Remote, RepoSpec};
        use gitcomet_extension_api::fake_host::{FakeWindowHost, HostRequest};
        use gitcomet_extension_api::{ShellEvent, WindowExtension};
        use gitcomet_state::model::{AppState, Loadable, RepoState};
        use gitcomet_ui_kit::gpui::WindowId;
        use std::path::PathBuf;
        use std::sync::Arc;

        // Seed signed-out account so `AccountSettings::new` does not spawn real auth I/O.
        cx.update(|app| {
            GitHub::seed_account(Account::SignedOut("Signed out".into()), app);
        });

        let main = FakeWindowHost::new(WindowId::from(10));
        let repo_handle = main.open_repository(PathBuf::from("/tmp/settings-main-repo"));
        let mut repo_state = RepoState::new_opening(
            repo_handle.repo_id(),
            RepoSpec {
                workdir: PathBuf::from("/tmp/settings-main-repo"),
            },
        );
        repo_state.remotes = Loadable::Ready(Arc::new(vec![Remote {
            name: "origin".into(),
            url: Some("https://github.com/octo/repo.git".into()),
            default_branch: None,
        }]));
        let mut state = AppState::default();
        state.repos.push(repo_state);
        state.active_repo = Some(repo_handle.repo_id());
        cx.update(|app| {
            main.set_state(Arc::new(state), app);
            crate::github::register_main_window(main.host(), app);
        });

        // Standalone Settings window host has no active repository of its own.
        let settings_host = FakeWindowHost::new(WindowId::from(11));
        let view = cx.new(|cx| {
            AccountSettings::new(
                SettingsPageContext::new(settings_host.host(), AppTheme::gitcomet_dark()),
                cx,
            )
        });

        // Detected remotes resolve from the open main window.
        let remotes = view.update(cx, |this, cx| this.active_remotes(cx));
        let remotes = remotes.expect("main window remotes");
        assert_eq!(remotes.len(), 1);
        assert_eq!(remotes[0].repo.slug(), "octo/repo");

        // Sign-in terminal opens in the open main window instead of falling back to clipboard.
        view.update(cx, |this, cx| {
            this.open_sign_in_terminal("gh auth login".into(), cx);
        });
        assert!(
            main.requests().iter().any(|req| matches!(
                req,
                HostRequest::OpenTerminal {
                    command: Some(cmd),
                    ..
                } if cmd == "gh auth login"
            )),
            "expected main window terminal request, got {:?}",
            main.requests()
        );
        assert!(settings_host.requests().is_empty());

        // After WindowClosed, standalone Settings prunes it and falls back cleanly.
        cx.update(|app| {
            crate::GitHubWindow.on_event(&ShellEvent::WindowClosed, &main.host(), app);
        });
        let remotes_after_close = view.update(cx, |this, cx| this.active_remotes(cx));
        assert!(remotes_after_close.is_none());
        view.update(cx, |this, cx| {
            this.open_sign_in_terminal("gh auth login".into(), cx);
        });
        assert!(
            settings_host
                .requests()
                .iter()
                .any(|req| matches!(req, HostRequest::Notify(_))),
            "expected fallback notify on settings host after main window closed"
        );
    }
}
