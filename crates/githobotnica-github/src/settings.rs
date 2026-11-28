//! The GitHub page in Settings: which account is used, and how it was found.

use crate::github::{Account, GitHub, github};
use crate::ui;
use gitcomet_extension_api::SettingsPageContext;
use gitcomet_ui_kit::components::Button;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{Context, Entity, FontWeight, Subscription, Window, div};

pub struct AccountSettings {
    context: SettingsPageContext,
    github: Entity<GitHub>,
    _github: Subscription,
}

impl AccountSettings {
    pub fn new(context: SettingsPageContext, cx: &mut Context<Self>) -> Self {
        let github = github(cx);
        let observe = cx.observe(&github, |_, _, cx| cx.notify());
        Self {
            context,
            github,
            _github: observe,
        }
    }
}

impl Render for AccountSettings {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.context.host.theme(cx);
        let status = match &self.github.read(cx).account {
            Account::Checking => "Looking for a GitHub login…".to_string(),
            Account::SignedIn { login, source, .. } => {
                format!(
                    "Signed in as {login}, with the token from {}.",
                    source.describe()
                )
            }
            Account::SignedOut(reason) => reason.clone(),
        };
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .text_size(theme.ui_text(13.0))
            .text_color(theme.colors.foreground.primary)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("GitHub account"),
            )
            .child(status)
            .child(ui::muted(
                theme,
                "GitHobotnica uses the login you already have: the GH_TOKEN or GITHUB_TOKEN \
                 environment variable, the GitHub CLI (gh auth login), or a github.com \
                 password stored by Git's credential helper, in that order. It stores no \
                 token of its own.",
            ))
            .child(
                div()
                    .flex()
                    .child(Button::new("gh-settings-check", "Check again").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| this.github.update(cx, |github, cx| github.check(cx)),
                    )),
            )
    }
}
