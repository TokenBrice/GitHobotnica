//! Merging, submitting a review, opening a pull request, and filing an issue.

use crate::api::{Merge, MergeMethod, NewPull, PullDetail, RepoRef, ReviewEvent};
use crate::files::FilesView;
use crate::github::{GitHub, github, spawn_git_then_api, spawn_git_work, spawn_work};
use crate::pull_detail::PullDetailView;
use crate::remotes::{GitHubRemote, github_remotes};
use crate::router::{self, Open};
use crate::ui;
use crate::util::auth_session;
use gitcomet_extension_api::{
    DialogHandle, HostedAction, NotificationKind, RefMenuContext, RefMenuTarget, RepositoryHandle,
    WindowHost,
};
use gitcomet_state::model::AppState;
use gitcomet_ui_kit::components::{Button, ButtonStyle, TextInput};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{App, Context, Entity, SharedString, WeakEntity, Window, div};
use gitcomet_ui_kit::theme::AppTheme;
use std::cell::RefCell;
use std::rc::Rc;

/// Holds a dialog's handle so the dialog can close itself.
type CloseSlot = Rc<RefCell<Option<DialogHandle>>>;

fn open<V: Render>(
    window: &WindowHost,
    title: &str,
    build: impl FnOnce(CloseSlot, &mut Context<V>) -> V + 'static,
    cx: &mut App,
) {
    let slot: CloseSlot = Rc::default();
    let inner = slot.clone();
    match window.open_dialog(
        title.to_string(),
        move |_, cx| cx.new(|cx| build(inner, cx)).into(),
        cx,
    ) {
        Ok(handle) => *slot.borrow_mut() = Some(handle),
        Err(error) => {
            let _ = window.report_error(error.to_string(), Vec::new(), cx);
        }
    }
}

fn close(slot: &CloseSlot, cx: &mut App) {
    let handle = slot.borrow_mut().take();
    if let Some(handle) = handle {
        handle.close(cx);
    }
}

fn surface(theme: AppTheme) -> gitcomet_ui_kit::gpui::Div {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_3()
        .py_2()
        .text_size(theme.ui_text(13.0))
        .text_color(theme.colors.foreground.primary)
}

fn buttons_row() -> gitcomet_ui_kit::gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_end()
        .gap_1()
}

// Merge ----------------------------------------------------------------------

pub fn open_merge(
    window: &WindowHost,
    repo: RepoRef,
    methods: Vec<MergeMethod>,
    pull: &PullDetail,
    owner: WeakEntity<PullDetailView>,
    cx: &mut App,
) {
    if methods.is_empty() {
        let _ = window.report_error("This repository allows no merge method.", Vec::new(), cx);
        return;
    }
    let host = window.clone();
    let number = pull.number;
    let head = pull.head_ref_oid.clone();
    let title = format!("{} (#{number})", pull.title);
    open(
        window,
        &format!("Merge pull request #{number}"),
        move |close, cx: &mut Context<MergeDialog>| MergeDialog {
            method: if methods.contains(&MergeMethod::Squash) {
                MergeMethod::Squash
            } else {
                methods[0]
            },
            methods,
            title: {
                let input = ui::text_input("Commit title", false, cx);
                ui::set_input(&input, title, cx);
                input
            },
            message: ui::text_input("Commit message (optional)", true, cx),
            window: host,
            session: auth_session(github(cx).read(cx)),
            github: github(cx),
            repo,
            number,
            head,
            busy: false,
            error: None,
            owner,
            close,
        },
        cx,
    );
}

pub struct MergeDialog {
    window: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    repo: RepoRef,
    number: u64,
    head: String,
    methods: Vec<MergeMethod>,
    method: MergeMethod,
    title: Entity<TextInput>,
    message: Entity<TextInput>,
    busy: bool,
    error: Option<SharedString>,
    owner: WeakEntity<PullDetailView>,
    close: CloseSlot,
}

impl MergeDialog {
    fn merge(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.session != auth_session(self.github.read(cx)) {
            self.error = Some("The GitHub account changed. Reopen this dialog to continue.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        let merge = Merge {
            method: self.method,
            title: ui::input_text(&self.title, cx),
            message: ui::input_text(&self.message, cx),
            head_sha: self.head.clone(),
        };
        let repo = self.repo.clone();
        let number = self.number;
        self.busy = true;
        self.error = None;
        cx.notify();
        spawn_work(
            cx,
            move || client.merge_pull(&repo, number, &merge),
            move |this, result, cx| {
                if this.session != auth_session(this.github.read(cx)) {
                    close(&this.close, cx);
                    return;
                }
                match result {
                    Ok(()) => {
                        let _ = this.window.toast(
                            NotificationKind::Success,
                            format!("Merged pull request #{number}"),
                            Vec::new(),
                            cx,
                        );
                        let _ = this.owner.update(cx, |detail, cx| detail.reload(true, cx));
                        close(&this.close, cx);
                    }
                    Err(error) => {
                        this.busy = false;
                        this.error = Some(error.to_string().into());
                        cx.notify();
                    }
                }
            },
        );
    }
}

impl Render for MergeDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let methods =
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(self.methods.clone().into_iter().map(|method| {
                    Button::new(
                        SharedString::from(format!("gh-merge-method-{method:?}")),
                        method.label(),
                    )
                    .selected(method == self.method)
                    .on_click(theme, cx, move |this, _, _, cx| {
                        if this.busy {
                            return;
                        }
                        this.method = method;
                        cx.notify();
                    })
                }));
        surface(theme)
            .child(methods)
            .when(self.method != MergeMethod::Rebase, |column| {
                column
                    .child(ui::field(theme, "Commit title", &self.title))
                    .child(ui::field(theme, "Commit message", &self.message))
            })
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .child(
                buttons_row().child(
                    Button::new("gh-merge-confirm", "Confirm merge")
                        .style(ButtonStyle::Filled)
                        .disabled(self.busy)
                        .on_click(theme, cx, |this, _, _, cx| this.merge(cx)),
                ),
            )
    }
}

// Review ---------------------------------------------------------------------

pub fn open_review(
    window: &WindowHost,
    repo: RepoRef,
    number: u64,
    head: String,
    files: Option<WeakEntity<FilesView>>,
    owner: WeakEntity<PullDetailView>,
    cx: &mut App,
) {
    let host = window.clone();
    open(
        window,
        &format!("Review pull request #{number}"),
        move |close, cx: &mut Context<ReviewDialog>| ReviewDialog {
            body: ui::text_input("Leave a comment", true, cx),
            window: host,
            session: auth_session(github(cx).read(cx)),
            github: github(cx),
            repo,
            number,
            head,
            files,
            busy: false,
            error: None,
            owner,
            close,
        },
        cx,
    );
}

pub struct ReviewDialog {
    window: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    repo: RepoRef,
    number: u64,
    head: String,
    files: Option<WeakEntity<FilesView>>,
    body: Entity<TextInput>,
    busy: bool,
    error: Option<SharedString>,
    owner: WeakEntity<PullDetailView>,
    close: CloseSlot,
}

impl ReviewDialog {
    fn pending(&self, cx: &App) -> Vec<(u64, crate::api::DraftComment)> {
        self.files
            .as_ref()
            .and_then(WeakEntity::upgrade)
            .map(|files| files.read(cx).pending_comments())
            .unwrap_or_default()
    }

    fn submit(&mut self, event: ReviewEvent, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.session != auth_session(self.github.read(cx)) {
            self.error = Some("The GitHub account changed. Reopen this dialog to continue.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        if self
            .owner
            .upgrade()
            .is_none_or(|owner| !owner.read(cx).review_is_current(&self.head, cx))
        {
            self.error = Some("The pull request changed. Reopen the review to submit it.".into());
            cx.notify();
            return;
        }
        let body = ui::input_text(&self.body, cx);
        let comments = self.pending(cx);
        if event == ReviewEvent::Comment && body.is_empty() && comments.is_empty() {
            self.error = Some("Write a comment, or add comments in Files changed first.".into());
            cx.notify();
            return;
        }
        let (submitted, comments): (Vec<_>, Vec<_>) = comments.into_iter().unzip();
        let repo = self.repo.clone();
        let (number, head) = (self.number, self.head.clone());
        self.busy = true;
        self.error = None;
        cx.notify();
        spawn_work(
            cx,
            move || client.submit_review(&repo, number, &head, event, &body, &comments),
            move |this, result, cx| {
                if this.session != auth_session(this.github.read(cx)) {
                    close(&this.close, cx);
                    return;
                }
                match result {
                    Ok(()) => {
                        if let Some(files) = this.files.as_ref().and_then(WeakEntity::upgrade) {
                            files.update(cx, |files, cx| files.clear_pending(&submitted, cx));
                        }
                        let _ = this.owner.update(cx, |detail, cx| detail.reviewed(cx));
                        close(&this.close, cx);
                    }
                    Err(error) => {
                        this.busy = false;
                        this.error = Some(error.to_string().into());
                        cx.notify();
                    }
                }
            },
        );
    }
}

impl Render for ReviewDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let pending = self.pending(cx).len();
        let note = match pending {
            0 => "No line comments yet: add them from Files changed.".to_string(),
            1 => "1 line comment will be submitted with this review.".to_string(),
            n => format!("{n} line comments will be submitted with this review."),
        };
        let button = |id: &'static str, label: &'static str, filled: bool| {
            Button::new(id, label)
                .style(if filled {
                    ButtonStyle::Filled
                } else {
                    ButtonStyle::Outlined
                })
                .disabled(self.busy)
        };
        surface(theme)
            .child(self.body.clone())
            .child(ui::muted(theme, note))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .child(
                buttons_row()
                    .child(
                        button("gh-review-changes", "Request changes", false).on_click(
                            theme,
                            cx,
                            |this, _, _, cx| this.submit(ReviewEvent::RequestChanges, cx),
                        ),
                    )
                    .child(button("gh-review-comment", "Comment", false).on_click(
                        theme,
                        cx,
                        |this, _, _, cx| this.submit(ReviewEvent::Comment, cx),
                    ))
                    .child(button("gh-review-approve", "Approve", true).on_click(
                        theme,
                        cx,
                        |this, _, _, cx| this.submit(ReviewEvent::Approve, cx),
                    )),
            )
    }
}

// Create a pull request ------------------------------------------------------

/// The branch a pull request is opened from.
#[derive(Clone, Debug)]
struct Head {
    /// The local branch, pushed first when `needs_push`.
    local: Option<String>,
    /// Its name on the remote.
    branch: String,
    /// The remote it is on, if it is on one already.
    remote: Option<String>,
    needs_push: bool,
}

fn local_head(state: &AppState, repository: &RepositoryHandle, name: &str) -> Head {
    let branch = state
        .repos
        .iter()
        .find(|repo| repo.id == repository.repo_id())
        .and_then(|repo| repo.branches.ready())
        .and_then(|branches| branches.iter().find(|branch| branch.name == name).cloned());
    let upstream = branch.as_ref().and_then(|branch| branch.upstream.clone());
    let ahead = branch
        .as_ref()
        .and_then(|branch| branch.divergence)
        .is_some_and(|divergence| divergence.ahead > 0);
    Head {
        local: Some(name.to_string()),
        branch: upstream
            .as_ref()
            .map_or_else(|| name.to_string(), |upstream| upstream.branch.clone()),
        needs_push: upstream.is_none() || ahead,
        remote: upstream.map(|upstream| upstream.remote),
    }
}

/// Opens the dialog for the repository's current branch.
pub fn create_pull_for_head(window: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let Ok(state) = window.state(cx) else {
        return;
    };
    let branch = state
        .repos
        .iter()
        .find(|repo| repo.id == repository.repo_id())
        .and_then(|repo| repo.head_branch.ready().cloned());
    match branch {
        Some(branch) if !branch.is_empty() && branch != "HEAD" => {
            let head = local_head(&state, repository, &branch);
            create_pull(window, repository, &state, head, cx);
        }
        _ => {
            let _ = window.report_error(
                "Check out a branch to open a pull request from it.",
                Vec::new(),
                cx,
            );
        }
    }
}

/// Opens the dialog for the branch a branch menu was opened on.
pub fn create_pull_from_ref(context: &RefMenuContext, cx: &mut App) {
    let Ok(state) = context.window.state(cx) else {
        return;
    };
    let head = match &context.target {
        RefMenuTarget::LocalBranch { name } => local_head(&state, &context.repository, name),
        RefMenuTarget::RemoteBranch { remote, branch } => Head {
            local: None,
            branch: branch.clone(),
            remote: Some(remote.clone()),
            needs_push: false,
        },
        _ => return,
    };
    create_pull(&context.window, &context.repository, &state, head, cx);
}

fn create_pull(
    window: &WindowHost,
    repository: &RepositoryHandle,
    state: &AppState,
    head: Head,
    cx: &mut App,
) {
    let remotes = github_remotes(state, repository.repo_id());
    if remotes.is_empty() {
        let _ = window.report_error(
            "This repository has no remote on github.com.",
            Vec::new(),
            cx,
        );
        return;
    }
    // Where the branch goes: its upstream if that is on GitHub, else origin.
    let head_remote = head
        .remote
        .as_ref()
        .and_then(|name| remotes.iter().find(|remote| &remote.remote == name))
        .or_else(|| remotes.iter().find(|remote| remote.remote == "origin"))
        .unwrap_or(&remotes[0])
        .clone();
    // Where it merges: upstream for a fork, else the same repository.
    let targets: Vec<GitHubRemote> = remotes.iter().fold(Vec::new(), |mut targets, remote| {
        if !targets
            .iter()
            .any(|target: &GitHubRemote| target.repo == remote.repo)
        {
            targets.push(remote.clone());
        }
        targets
    });
    let target = targets
        .iter()
        .position(|remote| remote.remote == "upstream")
        .or_else(|| {
            targets
                .iter()
                .position(|remote| remote.repo == head_remote.repo)
        })
        .unwrap_or(0);
    let host = window.clone();
    let repository = repository.clone();
    open(
        window,
        "Open a pull request",
        move |close, cx: &mut Context<CreatePullDialog>| {
            let mut dialog = CreatePullDialog {
                base: ui::text_input("Base branch", false, cx),
                title: ui::text_input("Title", false, cx),
                body: ui::text_input("Description", true, cx),
                window: host,
                session: auth_session(github(cx).read(cx)),
                github: github(cx),
                repository,
                head,
                head_remote,
                targets,
                target,
                draft: false,
                busy: None,
                error: None,
                close,
            };
            dialog.set_target(target, cx);
            dialog.prefill(cx);
            dialog
        },
        cx,
    );
}

pub struct CreatePullDialog {
    window: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    repository: RepositoryHandle,
    head: Head,
    head_remote: GitHubRemote,
    targets: Vec<GitHubRemote>,
    target: usize,
    base: Entity<TextInput>,
    title: Entity<TextInput>,
    body: Entity<TextInput>,
    draft: bool,
    busy: Option<SharedString>,
    error: Option<SharedString>,
    close: CloseSlot,
}

impl CreatePullDialog {
    fn set_target(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        self.target = index;
        let base = self.targets[index]
            .default_branch
            .clone()
            .unwrap_or_else(|| "main".to_string());
        ui::set_input(&self.base, base, cx);
        cx.notify();
    }

    /// Fills the title and description from the branch's commits.
    fn prefill(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let workdir = self.repository.workdir().to_path_buf();
        let target = &self.targets[self.target];
        let base = format!("{}/{}", target.remote, ui::input_text(&self.base, cx));
        let tip = self
            .head
            .local
            .clone()
            .unwrap_or_else(|| format!("{}/{}", self.head_remote.remote, self.head.branch));
        let branch = self.head.branch.clone();
        spawn_git_work(
            cx,
            move || crate::git::commits_between(&workdir, &base, &tip),
            move |this, commits, cx| {
                if this.busy.is_some() {
                    return;
                }
                let (title, body) = match commits.as_slice() {
                    [(subject, body)] => (subject.clone(), body.clone()),
                    commits => (
                        humanize(&branch),
                        commits
                            .iter()
                            .map(|(subject, _)| format!("- {subject}"))
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                };
                if ui::input_text(&this.title, cx).is_empty() {
                    ui::set_input(&this.title, title, cx);
                }
                if ui::input_text(&this.body, cx).is_empty() {
                    ui::set_input(&this.body, body, cx);
                }
            },
        );
    }

    fn head_label(&self) -> String {
        let target = &self.targets[self.target];
        if self.head_remote.repo.owner == target.repo.owner {
            self.head.branch.clone()
        } else {
            format!("{}:{}", self.head_remote.repo.owner, self.head.branch)
        }
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        if self.session != auth_session(self.github.read(cx)) {
            self.error = Some("The GitHub account changed. Reopen this dialog to continue.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        let title = ui::input_text(&self.title, cx);
        let base = ui::input_text(&self.base, cx);
        if title.is_empty() || base.is_empty() {
            self.error = Some("A pull request needs a title and a base branch.".into());
            cx.notify();
            return;
        }
        let target = self.targets[self.target].clone();
        let pull = NewPull {
            title,
            body: ui::input_text(&self.body, cx),
            head: self.head_label(),
            base,
            draft: self.draft,
        };
        if !client.supports(&target.repo) || self.head_remote.repo.host != target.repo.host {
            self.error =
                Some("The pull request base and head must use the signed-in GitHub host.".into());
            cx.notify();
            return;
        }
        let push = self
            .head
            .local
            .clone()
            .filter(|_| self.head.needs_push)
            .map(|local| {
                (
                    self.head_remote.remote.clone(),
                    local,
                    self.head.branch.clone(),
                )
            });
        let workdir = self.repository.workdir().to_path_buf();
        self.busy = Some(if push.is_some() {
            format!("Pushing to {}…", self.head_remote.remote).into()
        } else {
            "Opening the pull request…".into()
        });
        self.error = None;
        cx.notify();
        spawn_git_then_api(
            cx,
            move || {
                if let Some((remote, local, branch)) = push {
                    crate::git::push_branch(&workdir, &remote, &local, &branch)?;
                }
                Ok(())
            },
            move |()| {
                client
                    .create_pull(&target.repo, &pull)
                    .map_err(|error| error.to_string())
            },
            move |this, result, cx| {
                if this.session != auth_session(this.github.read(cx)) {
                    close(&this.close, cx);
                    return;
                }
                match result {
                    Ok(created) => {
                        let url = created.html_url.clone();
                        let window = this.window.clone();
                        let _ = this.window.toast(
                            NotificationKind::Success,
                            format!("Opened pull request #{}", created.number),
                            vec![HostedAction::new("Open on GitHub", move |cx| {
                                crate::util::open_https_url(&window, &url, cx);
                            })],
                            cx,
                        );
                        router::show_pull(
                            &this.window,
                            &this.repository,
                            Open {
                                remote: Some(this.targets[this.target].remote.clone()),
                                number: created.number,
                            },
                            cx,
                        );
                        close(&this.close, cx);
                    }
                    Err(error) => {
                        this.busy = None;
                        this.error = Some(error.into());
                        cx.notify();
                    }
                }
            },
        );
    }
}

/// `fix/login-timeout` → "Fix login timeout".
fn humanize(branch: &str) -> String {
    let name = branch
        .rsplit('/')
        .next()
        .unwrap_or(branch)
        .replace(['-', '_'], " ");
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

impl Render for CreatePullDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        let from = if self.head.needs_push && self.head.local.is_some() {
            format!(
                "From {} — pushed to {} first",
                self.head_label(),
                self.head_remote.remote
            )
        } else {
            format!("From {}", self.head_label())
        };
        let targets = (self.targets.len() > 1).then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .children(self.targets.iter().enumerate().map(|(index, target)| {
                    Button::new(
                        SharedString::from(format!("gh-create-target-{index}")),
                        target.repo.slug(),
                    )
                    .selected(index == self.target)
                    .on_click(theme, cx, move |this, _, _, cx| this.set_target(index, cx))
                }))
        });
        surface(theme)
            .child(ui::muted(theme, from))
            .child(ui::muted(
                theme,
                format!("Into {}", self.targets[self.target].repo.slug()),
            ))
            .children(targets)
            .child(ui::field(theme, "Base branch", &self.base))
            .child(ui::field(theme, "Title", &self.title))
            .child(ui::field(theme, "Description", &self.body))
            .children(self.busy.clone().map(|busy| ui::muted(theme, busy)))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("gh-create-draft", "Draft")
                            .selected(self.draft)
                            .on_click(theme, cx, |this, _, _, cx| {
                                if this.busy.is_some() {
                                    return;
                                }
                                this.draft = !this.draft;
                                cx.notify();
                            }),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("gh-create-confirm", "Create pull request")
                            .style(ButtonStyle::Filled)
                            .disabled(self.busy.is_some())
                            .on_click(theme, cx, |this, _, _, cx| this.create(cx)),
                    ),
            )
    }
}

// New issue ------------------------------------------------------------------

pub fn new_issue(
    window: &WindowHost,
    repository: &RepositoryHandle,
    remote: GitHubRemote,
    cx: &mut App,
) {
    let host = window.clone();
    let repository = repository.clone();
    open(
        window,
        &format!("New issue in {}", remote.repo.slug()),
        move |close, cx: &mut Context<NewIssueDialog>| NewIssueDialog {
            title: ui::text_input("Title", false, cx),
            body: ui::text_input("Description", true, cx),
            window: host,
            session: auth_session(github(cx).read(cx)),
            github: github(cx),
            repository,
            remote,
            busy: false,
            error: None,
            close,
        },
        cx,
    );
}

pub struct NewIssueDialog {
    window: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    repository: RepositoryHandle,
    remote: GitHubRemote,
    title: Entity<TextInput>,
    body: Entity<TextInput>,
    busy: bool,
    error: Option<SharedString>,
    close: CloseSlot,
}

impl NewIssueDialog {
    fn create(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        if self.session != auth_session(self.github.read(cx)) {
            self.error = Some("The GitHub account changed. Reopen this dialog to continue.".into());
            cx.notify();
            return;
        }
        let Some(client) = self.github.read(cx).client() else {
            return;
        };
        let title = ui::input_text(&self.title, cx);
        if title.is_empty() {
            self.error = Some("An issue needs a title.".into());
            cx.notify();
            return;
        }
        let body = ui::input_text(&self.body, cx);
        let repo = self.remote.repo.clone();
        self.busy = true;
        self.error = None;
        cx.notify();
        spawn_work(
            cx,
            move || client.create_issue(&repo, &title, &body),
            |this, result, cx| {
                if this.session != auth_session(this.github.read(cx)) {
                    close(&this.close, cx);
                    return;
                }
                match result {
                    Ok(created) => {
                        let _ = this.window.toast(
                            NotificationKind::Success,
                            format!("Opened issue #{}", created.number),
                            Vec::new(),
                            cx,
                        );
                        router::show_issue(
                            &this.window,
                            &this.repository,
                            Open {
                                remote: Some(this.remote.remote.clone()),
                                number: created.number,
                            },
                            cx,
                        );
                        close(&this.close, cx);
                    }
                    Err(error) => {
                        this.busy = false;
                        this.error = Some(error.to_string().into());
                        cx.notify();
                    }
                }
            },
        );
    }
}

impl Render for NewIssueDialog {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.window.theme(cx);
        surface(theme)
            .child(ui::field(theme, "Title", &self.title))
            .child(ui::field(theme, "Description", &self.body))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .child(
                buttons_row().child(
                    Button::new("gh-issue-create", "Create issue")
                        .style(ButtonStyle::Filled)
                        .disabled(self.busy)
                        .on_click(theme, cx, |this, _, _, cx| this.create(cx)),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn branch_names_become_titles() {
        assert_eq!(super::humanize("fix/login-timeout"), "Login timeout");
        assert_eq!(super::humanize("add_github_reviews"), "Add github reviews");
    }
}
