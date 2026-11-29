//! GitHub in GitHobotnica: pull requests with review in the diff, checks,
//! and issues, built on GitComet's public extension API only.

pub mod api;
pub mod auth;
mod commit_details;
mod dialogs;
mod files;
mod git;
mod github;
mod issues;
mod pull_detail;
mod pulls;
pub mod remotes;
mod router;
mod settings;
mod status;
mod ui;
mod util;

use gitcomet_extension_api::{
    CommandContext, CommandDescriptor, Extension, ExtensionId, RefMenuItemDescriptor, Registrar,
    RepositoryViewDescriptor, SettingsPageDescriptor, ShellEvent, StatusItemDescriptor,
    WindowExtension, WindowHost,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{App, Window};

pub const EXTENSION_ID: &str = "dev.githobotnica.github";

pub fn extension_id() -> ExtensionId {
    ExtensionId::new(EXTENSION_ID).expect("the extension id is valid")
}

/// Everything GitHub, registered with the host.
pub struct GitHubExtension;

impl Extension for GitHubExtension {
    fn id(&self) -> ExtensionId {
        extension_id()
    }

    fn window_opened(
        &self,
        _: WindowHost,
        _: &mut Window,
        _: &mut App,
    ) -> Option<Box<dyn WindowExtension>> {
        Some(Box::new(GitHubWindow))
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar
            .repository_view(
                "pulls",
                RepositoryViewDescriptor::new("Pull requests", ui::ICON_PULL, |context, _, cx| {
                    cx.new(|cx| pulls::PullsView::new(context, cx)).into()
                }),
            )
            .repository_view(
                "issues",
                RepositoryViewDescriptor::new("Issues", ui::ICON_ISSUE, |context, _, cx| {
                    cx.new(|cx| issues::IssuesView::new(context, cx)).into()
                }),
            )
            .status_item(
                "branch-pull",
                StatusItemDescriptor::new(|host, window, cx| {
                    cx.new(|cx| status::BranchStatus::new(host, window, cx))
                        .into()
                }),
            )
            .settings_page(
                "account",
                SettingsPageDescriptor::new("GitHub", ui::ICON_PULL, |context, _, cx| {
                    cx.new(|cx| settings::AccountSettings::new(context, cx))
                        .into()
                })
                .with_keywords("github account token login gh pull request"),
            )
            .command(
                "show-pulls",
                CommandDescriptor::new("Show Pull Requests", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        router::show_pulls(&context.window, repository, cx);
                    }
                })
                .with_keywords("github pr pull requests review")
                .requiring_repository(),
            )
            .command(
                "show-issues",
                CommandDescriptor::new("Show Issues", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        router::show_issues(&context.window, repository, cx);
                    }
                })
                .with_keywords("github issues bugs")
                .requiring_repository(),
            )
            .command(
                "create-pull",
                CommandDescriptor::new("Create Pull Request…", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        dialogs::create_pull_for_head(&context.window, repository, cx);
                    }
                })
                .with_keywords("github pr open new pull request")
                .requiring_repository(),
            )
            .command(
                "open-on-github",
                CommandDescriptor::new("Open Repository on GitHub", "GitHub", open_on_github)
                    .with_keywords("github browser web")
                    .requiring_repository(),
            )
            .ref_menu_item(
                "create-pull",
                RefMenuItemDescriptor::new("Create pull request…", |context, _, cx| {
                    dialogs::create_pull_from_ref(&context, cx);
                })
                .with_icon(ui::ICON_PULL)
                .branches_only(),
            );
        registrar.history_annotator(
            "commit-details",
            commit_details::CommitDetails::new().annotator(),
        );
        for (path, bytes) in ui::ASSETS {
            registrar.asset(path, bytes);
        }
    }
}

struct GitHubWindow;

impl WindowExtension for GitHubWindow {
    fn on_event(&mut self, event: &ShellEvent, host: &WindowHost, cx: &mut App) {
        match event {
            ShellEvent::WindowClosed => {
                commit_details::CommitDetails::new().close_window(host.id());
                router::close_window(host.id(), cx);
                status::close_window(host.id(), cx);
            }
            ShellEvent::RepositoryClosed(repository) => {
                commit_details::CommitDetails::new()
                    .close_repository(host.id(), repository.workdir());
                router::close_repository(repository, cx);
            }
            ShellEvent::ActiveRepositoryChanged(active) => {
                router::suspend_reads(host.id(), active.as_ref(), cx)
            }
            ShellEvent::MainViewChanged => router::suspend_reads(host.id(), None, cx),
            _ => {}
        }
    }
}

fn open_on_github(context: CommandContext, _: &mut Window, cx: &mut App) {
    let Some(repository) = &context.repository else {
        return;
    };
    let Ok(state) = context.window.state(cx) else {
        return;
    };
    match remotes::github_remotes(&state, repository.repo_id()).first() {
        Some(remote) => {
            let _ = context.window.open_url(&remote.repo.web_url(), cx);
        }
        None => {
            let _ = context.window.report_error(
                "This repository has no GitHub remote.",
                Vec::new(),
                cx,
            );
        }
    }
}
