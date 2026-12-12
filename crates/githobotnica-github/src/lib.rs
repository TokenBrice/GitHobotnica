//! GitHub in GitHobotnica: pull requests with review in the diff, checks,
//! and issues, built on GitComet's public extension API only.

pub mod actions;
mod activity;
pub mod api;
pub mod auth;
mod commit_details;
mod dialogs;
mod files;
mod git;
mod github;
mod hobotnica;
mod issues;
mod preferences;
mod pull_detail;
mod pulls;
pub mod remotes;
mod review_drafts;
mod router;
mod search_list;
mod settings;
mod status;
mod ui;
mod util;

use gitcomet_extension_api::{
    CommandContext, CommandDescriptor, Extension, ExtensionId, NotificationKind, PanelArea,
    PanelContentPolicy, RefMenuContext, RefMenuItemDescriptor, RefMenuTarget, Registrar,
    RepositoryViewDescriptor, SettingsPageDescriptor, ShellEvent, StatusItemDescriptor,
    WindowExtension, WindowHost,
};
use gitcomet_ui_kit::clipboard::{CopySource, write_text};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{App, Window};
use search_list::ListActions;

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
        host: WindowHost,
        _: &mut Window,
        cx: &mut App,
    ) -> Option<Box<dyn WindowExtension>> {
        github::register_main_window(host, cx);
        Some(Box::new(GitHubWindow))
    }

    fn review_context_action(
        &self,
    ) -> Option<(&'static str, gitcomet_extension_api::ReviewContextHandler)> {
        Some((hobotnica::SEND_LABEL, hobotnica::send_selection))
    }

    fn register(&self, registrar: &mut Registrar) {
        registrar
            .repository_view(
                "pulls",
                RepositoryViewDescriptor::new(
                    "Pull requests",
                    ui::ICON_PULL,
                    |context, window, cx| {
                        cx.new(|cx| pulls::PullsView::new(context, window, cx))
                            .into()
                    },
                )
                .with_focus::<pulls::PullsView>()
                .with_navigation(router::pulls_navigation())
                .with_action_bar(|context, _, cx| {
                    cx.new(|cx| ListActions::<pulls::PullsView>::new(context, cx))
                        .into()
                })
                .with_panel_content(PanelArea::Sidebar, PanelContentPolicy::CollapsedByDefault)
                .with_panel_content(PanelArea::Details, PanelContentPolicy::CollapsedByDefault),
            )
            .repository_view(
                "issues",
                RepositoryViewDescriptor::new("Issues", ui::ICON_ISSUE, |context, window, cx| {
                    cx.new(|cx| issues::IssuesView::new(context, window, cx))
                        .into()
                })
                .with_focus::<issues::IssuesView>()
                .with_navigation(router::issues_navigation())
                .with_action_bar(|context, _, cx| {
                    cx.new(|cx| ListActions::<issues::IssuesView>::new(context, cx))
                        .into()
                })
                .with_panel_content(PanelArea::Sidebar, PanelContentPolicy::CollapsedByDefault)
                .with_panel_content(PanelArea::Details, PanelContentPolicy::CollapsedByDefault),
            )
            .repository_view(
                "actions",
                RepositoryViewDescriptor::new(
                    "Actions",
                    ui::ICON_ACTIONS,
                    |context, window, cx| {
                        cx.new(|cx| actions::view::ActionsView::new(context, window, cx))
                            .into()
                    },
                )
                .with_focus::<actions::view::ActionsView>()
                .with_navigation(router::actions_navigation())
                .with_action_bar(|context, _, cx| {
                    cx.new(|cx| ListActions::<actions::view::ActionsView>::new(context, cx))
                        .into()
                })
                .with_panel_content(PanelArea::Sidebar, PanelContentPolicy::CollapsedByDefault)
                .with_panel_content(PanelArea::Details, PanelContentPolicy::CollapsedByDefault),
            )
            .repository_view(
                "activity",
                RepositoryViewDescriptor::new(
                    "Activity",
                    "icons/lightning.svg",
                    |context, window, cx| activity::open(context, window, cx).into(),
                )
                .with_focus::<activity::Activity>()
                .with_action_bar(|context, _, cx| {
                    cx.new(|cx| activity::Bar::new(context, cx)).into()
                })
                .with_panel_content(PanelArea::Sidebar, PanelContentPolicy::CollapsedByDefault)
                .with_panel_content(PanelArea::Details, PanelContentPolicy::CollapsedByDefault),
            )
            .command(
                "show-activity",
                CommandDescriptor::new("Show Activity", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        activity::show(&context.window, repository, cx);
                    }
                })
                .with_keywords("agents activity monitor branches pushes checks ci worktrees")
                .requiring_repository(),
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
                .with_keywords(
                    "github account token login gh pull request rate limit merge history badges",
                ),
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
                "open-branch-pull",
                CommandDescriptor::new(
                    "Open Current Branch's Pull Request",
                    "GitHub",
                    |context, _, cx| {
                        if let Some(repository) = &context.repository {
                            router::show_branch_pull(&context.window, repository, cx);
                        }
                    },
                )
                .with_keywords("github pr pull request branch current head")
                .requiring_repository(),
            )
            .command(
                "show-actions",
                CommandDescriptor::new("Show Actions", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        router::show_actions(&context.window, repository, cx);
                    }
                })
                .with_keywords("github actions ci workflows runs logs")
                .requiring_repository(),
            )
            .command(
                "go-to-pull",
                CommandDescriptor::new("Go to Pull Request…", "GitHub", |context, window, cx| {
                    if let Some(repository) = &context.repository {
                        router::go_to_pull(&context.window, window, repository, cx);
                    }
                })
                .with_keywords("github pr pull request switch find jump")
                .requiring_repository(),
            )
            .command(
                "refresh-pulls",
                CommandDescriptor::new("Refresh Pull Requests", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        router::refresh_pulls(&context.window, repository, cx);
                    }
                })
                .with_keywords("github pr pull requests reload update")
                .requiring_repository(),
            )
            .command(
                "refresh-issues",
                CommandDescriptor::new("Refresh Issues", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        router::refresh_issues(&context.window, repository, cx);
                    }
                })
                .with_keywords("github issues reload update")
                .requiring_repository(),
            )
            .key_binding("secondary-alt-p", "show-pulls", None)
            .key_binding("secondary-alt-i", "show-issues", None)
            .key_binding("secondary-alt-a", "show-actions", None)
            .command(
                "refresh-actions",
                CommandDescriptor::new("Refresh Actions", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        router::refresh_actions(&context.window, repository, cx);
                    }
                })
                .requiring_repository(),
            )
            .command(
                "dispatch-workflow",
                CommandDescriptor::new("Run GitHub Workflow…", "GitHub", |context, _, cx| {
                    if let Some(repository) = &context.repository {
                        router::dispatch_workflow(&context.window, repository, cx);
                    }
                })
                .with_keywords("github actions workflow dispatch trigger run")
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
            )
            .ref_menu_item(
                "open-ref-on-github",
                RefMenuItemDescriptor::new("Open on GitHub", |context, _, cx| {
                    match ref_url(&context, false, cx) {
                        Ok(url) => util::open_https_url(&context.window, &url, cx),
                        Err(error) => {
                            let _ = context.window.report_error(error, Vec::new(), cx);
                        }
                    }
                })
                .with_icon("icons/link.svg"),
            )
            .ref_menu_item(
                "copy-permalink",
                RefMenuItemDescriptor::new(
                    "Copy GitHub Permalink",
                    |context, _, cx| match ref_url(&context, true, cx) {
                        Ok(url) => {
                            write_text(cx, url, CopySource::Extension);
                            let _ = context.window.toast(
                                NotificationKind::Success,
                                "Copied the GitHub permalink",
                                Vec::new(),
                                cx,
                            );
                        }
                        Err(error) => {
                            let _ = context.window.report_error(error, Vec::new(), cx);
                        }
                    },
                )
                .with_icon("icons/copy.svg"),
            );
        registrar.close_guard("unsent-review", files::close_guard());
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
        activity::event(host, event, cx);
        commit_details::history_event(event, host, cx);
        match event {
            ShellEvent::WindowClosed => {
                github::unregister_main_window(host.id(), cx);
                hobotnica::forget(host.id(), None, cx);
                commit_details::CommitDetails::new().close_window(host.id());
                router::close_window(host.id(), cx);
                review_drafts::close_window(host.id(), cx);
                status::close_window(host.id(), cx);
            }
            ShellEvent::RepositoryOpened(_) => {
                github::touch_main_window(host, cx);
            }
            ShellEvent::RepositoryClosed(repository) => {
                hobotnica::forget(host.id(), Some(repository), cx);
                commit_details::CommitDetails::new()
                    .close_repository(host.id(), repository.workdir());
                router::close_repository(repository, cx);
            }
            ShellEvent::RepositoryHandoff(repository, handoff) => {
                github::touch_main_window(host, cx);
                cx.default_global::<hobotnica::Handoffs>()
                    .0
                    .insert(repository.clone(), handoff.clone());
                commit_details::CommitDetails::new().redraw();
                if let Some(number) = handoff.pr {
                    router::show_pull(
                        host,
                        repository,
                        router::Open {
                            remote: None,
                            number,
                        },
                        cx,
                    );
                }
            }
            ShellEvent::ActiveRepositoryChanged(active) => {
                github::touch_main_window(host, cx);
                router::suspend_reads(host.id(), active.as_ref(), cx)
            }
            ShellEvent::ThemeChanged => commit_details::CommitDetails::new().redraw(),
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

/// Where a branch or commit lives on GitHub. A permalink names the commit,
/// so it keeps pointing at the same code after the branch moves.
fn ref_url(context: &RefMenuContext, permalink: bool, cx: &App) -> Result<String, &'static str> {
    const NO_REMOTE: &str = "This repository has no GitHub remote.";
    let state = context.window.state(cx).map_err(|_| NO_REMOTE)?;
    let repo_id = context.repository.repo_id();
    let remotes = remotes::github_remotes(&state, repo_id);
    let repo = state.repos.iter().find(|repo| repo.id == repo_id);
    let (remote, branch, commit) = match &context.target {
        RefMenuTarget::Commit { id } => (remotes.first(), None, Some(id.as_ref().to_string())),
        RefMenuTarget::RemoteBranch { remote, branch } => {
            let target = repo
                .and_then(|repo| repo.remote_branches.ready())
                .and_then(|branches| {
                    branches
                        .iter()
                        .find(|found| &found.remote == remote && &found.name == branch)
                })
                .map(|found| found.target.as_ref().to_string());
            let remote = remotes.iter().find(|candidate| &candidate.remote == remote);
            if remote.is_none() {
                return Err("This branch's remote is not on GitHub.");
            }
            (remote, Some(branch.clone()), target)
        }
        RefMenuTarget::LocalBranch { name } => {
            let local = repo
                .and_then(|repo| repo.branches.ready())
                .and_then(|branches| branches.iter().find(|found| &found.name == name));
            let upstream = local.and_then(|local| local.upstream.as_ref());
            let remote = upstream
                .and_then(|upstream| {
                    remotes
                        .iter()
                        .find(|remote| remote.remote == upstream.remote)
                })
                .or(remotes.first());
            let branch = upstream.map_or_else(|| name.clone(), |upstream| upstream.branch.clone());
            (
                remote,
                Some(branch),
                local.map(|local| local.target.as_ref().to_string()),
            )
        }
        _ => return Err("GitHub cannot show this."),
    };
    let remote = remote.ok_or(NO_REMOTE)?;
    let mut url = url::Url::parse(&remote.repo.web_url()).map_err(|_| NO_REMOTE)?;
    {
        let mut path = url.path_segments_mut().map_err(|_| NO_REMOTE)?;
        match (branch, commit) {
            (Some(branch), _) if !permalink => {
                path.push("tree");
                path.extend(branch.split('/'));
            }
            (_, Some(commit)) => {
                path.push("commit");
                path.push(&commit);
            }
            _ => return Err("Its commit is not known yet."),
        }
    }
    Ok(url.into())
}

#[cfg(test)]
mod registration_tests {
    use super::*;
    use gitcomet_extension_api::{PanelArea, PanelContentPolicy, Registry};

    #[test]
    fn github_views_collapse_surrounding_panels_by_default() {
        let registered =
            Registry::build(vec![Box::new(GitHubExtension)]).expect("GitHubExtension registers");
        for local_id in ["pulls", "issues", "actions", "activity"] {
            let expected_id = extension_id().contribution(local_id).unwrap();
            let (_, view) = registered
                .repository_views()
                .iter()
                .find(|(id, _)| *id == expected_id)
                .unwrap_or_else(|| panic!("missing repository view {local_id}"));
            assert_eq!(
                view.panel_content(PanelArea::Sidebar),
                PanelContentPolicy::CollapsedByDefault,
                "{local_id} should hide sidebar by default"
            );
            assert_eq!(
                view.panel_content(PanelArea::Details),
                PanelContentPolicy::CollapsedByDefault,
                "{local_id} should hide details panel by default"
            );
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/bare_remote.rs"]
mod bare_remote_tests;

#[cfg(test)]
#[path = "../tests/support/fake_host.rs"]
mod fake_host_tests;
