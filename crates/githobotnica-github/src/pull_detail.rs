//! One pull request: its conversation, its changes with review threads in
//! the diff, and its checks.

use crate::api::{CheckOutcome, Client, PullDetail, PullPage, login};
use crate::files::FilesView;
use crate::git::PullRevision;
use crate::github::{
    CancellableTask, GitHub, github, spawn_git_work, spawn_work, spawn_work_cancellable,
};
use crate::pulls::PullsView;
use crate::remotes::GitHubRemote;
use crate::ui::{self, Load};
use crate::util::{ago, auth_session};
use gitcomet_extension_api::{MarkdownView, NotificationKind, RepositoryViewContext};
use gitcomet_state::msg::Msg;
use gitcomet_ui_kit::components::{Button, ButtonStyle, TextInput};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Context, Entity, FontWeight, SharedString, Subscription, WeakEntity, Window,
    div, px,
};
use gitcomet_ui_kit::theme::AppTheme;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Conversation,
    Files,
    Checks,
}

/// A comment or a review in the conversation.
struct Entry {
    who: String,
    when: String,
    /// The review's state, for a review.
    review: Option<String>,
    body: Option<MarkdownView>,
}

pub struct PullDetailView {
    context: RepositoryViewContext,
    github: Entity<GitHub>,
    remote: GitHubRemote,
    number: u64,
    page: Load<PullPage>,
    request: u64,
    read_task: Option<CancellableTask>,
    resume_read: bool,
    session: Option<u64>,
    _github: Subscription,
    tab: Tab,
    description: Option<MarkdownView>,
    timeline: Vec<Entry>,
    composer: Entity<TextInput>,
    files: Option<Entity<FilesView>>,
    busy: Option<SharedString>,
    error: Option<SharedString>,
    owner: WeakEntity<PullsView>,
}

impl PullDetailView {
    pub fn new(
        context: RepositoryViewContext,
        remote: GitHubRemote,
        number: u64,
        owner: WeakEntity<PullsView>,
        cx: &mut Context<Self>,
    ) -> Self {
        let github = github(cx);
        let session = auth_session(github.read(cx));
        let observe = cx.observe(&github, |this, _, cx| this.account_changed(cx));
        let mut this = Self {
            context,
            github,
            session,
            _github: observe,
            remote,
            number,
            page: Load::Idle,
            request: 0,
            read_task: None,
            resume_read: false,
            tab: Tab::Conversation,
            description: None,
            timeline: Vec::new(),
            composer: ui::text_input("Leave a comment", true, cx),
            files: None,
            busy: None,
            error: None,
            owner,
        };
        this.load(cx);
        this
    }

    fn pull(&self) -> Option<&PullDetail> {
        self.page.ready()?.pull_request.as_ref()
    }

    fn client(&self, cx: &App) -> Option<Client> {
        self.github
            .read(cx)
            .client()
            .filter(|client| Some(client.session()) == self.session)
    }

    fn account_changed(&mut self, cx: &mut Context<Self>) {
        let session = auth_session(self.github.read(cx));
        if self.session != session {
            self.session = session;
            self.request += 1;
            self.page = Load::Idle;
            self.description = None;
            self.timeline.clear();
            self.files = None;
            self.busy = None;
            self.error = None;
            self.tab = Tab::Conversation;
            ui::set_input(&self.composer, "", cx);
            self.load(cx);
        }
        cx.notify();
    }

    /// Reloads the pull request, and the list beside it when `with_list`.
    pub fn reload(&mut self, with_list: bool, cx: &mut Context<Self>) {
        if let Some(client) = self.client(cx) {
            client.invalidate_pull(&self.remote.repo, self.number);
        }
        self.load(cx);
        if with_list {
            let _ = self.owner.update(cx, |list, cx| list.load(cx));
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.read_task = None;
        self.resume_read = false;
        let Some(client) = self.client(cx) else {
            return;
        };
        self.request += 1;
        let request = self.request;
        let repo = self.remote.repo.clone();
        let number = self.number;
        if self.page.ready().is_none() {
            if let Some(page) = client.cached_pull(&repo, number) {
                self.loaded(page, cx);
            } else {
                self.page = Load::Loading;
            }
        }
        cx.notify();
        self.read_task = Some(spawn_work_cancellable(
            cx,
            move |cancel| client.with_cancel(cancel).pull(&repo, number),
            move |this, result, cx| {
                this.read_task = None;
                if this.request != request || this.client(cx).is_none() {
                    return;
                }
                match result {
                    Ok(page) => this.loaded(page, cx),
                    Err(error) if this.page.ready().is_none() => {
                        this.page = Load::Failed(error.to_string().into())
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            },
        ));
    }

    pub(crate) fn suspend_read(&mut self) {
        self.resume_read |= self.read_task.take().is_some();
    }

    fn loaded(&mut self, page: PullPage, cx: &mut Context<Self>) {
        let Some(pull) = page.pull_request.as_ref() else {
            self.page = Load::Failed(format!("Pull request #{} was not found", self.number).into());
            return;
        };
        let window = self.context.window.clone();
        self.description = ui::markdown(&window, &pull.body, cx);
        let mut timeline: Vec<Entry> = pull
            .comments
            .iter()
            .map(|comment| Entry {
                who: login(&comment.author).to_string(),
                when: comment.created_at.clone(),
                review: None,
                body: ui::markdown(&window, &comment.body, cx),
            })
            .collect();
        for review in pull.reviews.iter() {
            let Some(when) = review.submitted_at.clone() else {
                continue;
            };
            let has_body = !review.body.trim().is_empty();
            if !has_body && review.state == "COMMENTED" {
                // Only inline comments: they show in the diff.
                continue;
            }
            timeline.push(Entry {
                who: login(&review.author).to_string(),
                when,
                review: Some(review.state.clone()),
                body: if has_body {
                    ui::markdown(&window, &review.body, cx)
                } else {
                    None
                },
            });
        }
        timeline.sort_by(|a, b| a.when.cmp(&b.when));
        self.timeline = timeline;
        if let Some(files) = &self.files {
            let threads = pull.review_threads.iter().cloned().collect();
            let revision = PullRevision::from(pull);
            files.update(cx, |files, cx| files.set_pull(revision, threads, cx));
        }
        self.page = Load::Ready(page);
    }

    fn show_tab(&mut self, tab: Tab, cx: &mut Context<Self>) {
        if self.tab != tab {
            self.suspend_read();
        }
        self.tab = tab;
        let _ = self
            .owner
            .update(cx, |list, cx| list.set_list_hidden(tab == Tab::Files, cx));
        if tab == Tab::Files
            && self.files.is_none()
            && let Some(pull) = self.pull()
        {
            let threads = pull.review_threads.iter().cloned().collect();
            let revision = PullRevision::from(pull);
            let context = self.context.clone();
            let remote = self.remote.clone();
            let number = self.number;
            let owner = cx.weak_entity();
            self.files =
                Some(cx.new(|cx| {
                    FilesView::new(context, remote, number, revision, threads, owner, cx)
                }));
        }
        cx.notify();
    }

    fn comment(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let body = ui::input_text(&self.composer, cx);
        let Some(client) = self.client(cx) else {
            return;
        };
        if body.is_empty() {
            return;
        }
        let repo = self.remote.repo.clone();
        let number = self.number;
        let session = client.session();
        self.busy = Some("Commenting…".into());
        self.error = None;
        cx.notify();
        spawn_work(
            cx,
            move || client.comment(&repo, number, &body),
            move |this, result, cx| {
                if auth_session(this.github.read(cx)) != Some(session) {
                    return;
                }
                this.busy = None;
                match result {
                    Ok(_) => {
                        ui::set_input(&this.composer, "", cx);
                        this.reload(true, cx);
                    }
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            },
        );
    }

    /// Checks the pull request out: its own branch, tracking it, when it
    /// lives in this repository; `pr/<number>` from GitHub's pull ref for a
    /// fork. Switches with Git, then has the host reload the repository.
    fn checkout(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(pull) = self.pull().cloned() else {
            return;
        };
        let Some(client) = self.client(cx) else {
            return;
        };
        let repo_id = self.context.repository.repo_id();
        let workdir = self.context.repository.workdir().to_path_buf();
        let remote = self.remote.clone();
        let number = self.number;
        let session = client.session();
        self.busy = Some("Fetching the pull request…".into());
        self.error = None;
        cx.notify();
        spawn_git_work(
            cx,
            move || {
                let branch = if pull.is_cross_repository {
                    let commits = crate::github::fetch_pull(
                        &workdir,
                        &remote,
                        number,
                        &PullRevision::from(&pull),
                        client.token(),
                    )?;
                    let branch = format!("pr/{number}");
                    crate::git::switch_to(&workdir, &branch, &commits.head, None)?;
                    branch
                } else {
                    let branch = pull.head_ref_name.clone();
                    crate::git::fetch_branch(&workdir, &remote.remote, &branch)?;
                    let start = format!("refs/remotes/{}/{branch}", remote.remote);
                    crate::git::switch_to(
                        &workdir,
                        &branch,
                        &start,
                        Some((&remote.remote, &branch)),
                    )?;
                    branch
                };
                Ok::<_, String>(branch)
            },
            move |this, result, cx| {
                if auth_session(this.github.read(cx)) != Some(session) {
                    return;
                }
                this.busy = None;
                match result {
                    Ok(branch) => {
                        let _ = this
                            .context
                            .window
                            .dispatch(Msg::ReloadRepo { repo_id }, cx);
                        let _ = this.context.window.toast(
                            NotificationKind::Success,
                            format!("Checked out {branch}"),
                            Vec::new(),
                            cx,
                        );
                    }
                    Err(error) => this.error = Some(error.into()),
                }
                cx.notify();
            },
        );
    }

    fn open_review(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.client(cx).is_none() {
            return;
        }
        let Some(pull) = self.pull() else {
            return;
        };
        let head = pull.head_ref_oid.clone();
        if !self.review_is_current(&head, cx) {
            self.error = Some("Wait for the current pull request comparison to load.".into());
            cx.notify();
            return;
        }
        crate::dialogs::open_review(
            &self.context.window,
            self.remote.repo.clone(),
            self.number,
            head,
            self.files.as_ref().map(Entity::downgrade),
            cx.weak_entity(),
            cx,
        );
    }

    pub fn review_is_current(&self, head: &str, cx: &App) -> bool {
        self.client(cx).is_some()
            && self.pull().is_some_and(|pull| pull.head_ref_oid == head)
            && self
                .files
                .as_ref()
                .is_none_or(|files| files.read(cx).head() == Some(head))
    }

    fn open_merge(&mut self, cx: &mut Context<Self>) {
        if self.busy.is_some() || self.client(cx).is_none() {
            return;
        }
        let (Some(page), Some(pull)) = (self.page.ready(), self.pull()) else {
            return;
        };
        crate::dialogs::open_merge(
            &self.context.window,
            self.remote.repo.clone(),
            page.merge_methods(),
            pull,
            cx.weak_entity(),
            cx,
        );
    }

    /// Called once a review is submitted.
    pub fn reviewed(&mut self, cx: &mut Context<Self>) {
        let _ = self.context.window.toast(
            NotificationKind::Success,
            format!("Review submitted on #{}", self.number),
            Vec::new(),
            cx,
        );
        self.reload(true, cx);
    }

    fn header(
        &self,
        page: &PullPage,
        pull: &PullDetail,
        theme: AppTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (_, state_color, state_label) = ui::pull_state(theme, &pull.state, pull.is_draft);
        let secondary = theme.colors.foreground.secondary;
        let commits = pull.commit_count.total_count;
        let head = match (&pull.head_repository_owner, pull.is_cross_repository) {
            (Some(owner), true) => format!("{}:{}", owner.login, pull.head_ref_name),
            _ => pull.head_ref_name.clone(),
        };
        let summary = format!(
            "{} wants to merge {commits} commit{} into {} from {head}",
            login(&pull.author),
            if commits == 1 { "" } else { "s" },
            pull.base_ref_name,
        );
        let reviewers = pull.requested_reviewers();
        let url = pull.url.clone();
        let can_merge = pull.is_open() && !pull.is_draft && page.can_write();
        let conflicting = pull.is_open() && pull.mergeable == "CONFLICTING";
        let status = theme.colors.status;
        div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .child(
                div()
                    .text_size(theme.ui_text(17.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(format!("{} #{}", pull.title, pull.number)),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .text_size(theme.ui_text(12.0))
                    .text_color(secondary)
                    .child(ui::pill(theme, state_label, state_color))
                    .child(summary)
                    .child(
                        div()
                            .text_color(status.success.foreground)
                            .child(format!("+{}", pull.additions)),
                    )
                    .child(
                        div()
                            .text_color(status.danger.foreground)
                            .child(format!("−{}", pull.deletions)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .text_size(theme.ui_text(12.0))
                    .text_color(secondary)
                    .children(
                        pull.review_decision
                            .as_deref()
                            .and_then(|decision| ui::review_decision(theme, decision)),
                    )
                    .when(!reviewers.is_empty(), |row| {
                        row.child(format!("Waiting on {}", reviewers.join(", ")))
                    })
                    .children(pull.checks().map(|checks| {
                        let outcome = CheckOutcome::of_rollup(&checks.state);
                        let (_, color, label) = ui::check_look(theme, outcome);
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_color(color)
                            .child(ui::checks_icon(theme, outcome, 12.0))
                            .child(label)
                    }))
                    .when(conflicting, |row| {
                        row.child(
                            div()
                                .text_color(status.danger.foreground)
                                .child("Conflicts with the base branch"),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .child(Button::new("gh-pull-open-web", "Open on GitHub").on_click(
                        theme,
                        cx,
                        move |this, _, _, cx| {
                            crate::util::open_https_url(&this.context.window, &url, cx);
                        },
                    ))
                    .child(
                        Button::new("gh-pull-checkout", "Check out")
                            .disabled(self.busy.is_some() || pull.merged)
                            .on_click(theme, cx, |this, _, _, cx| this.checkout(cx)),
                    )
                    .when(pull.is_open(), |row| {
                        row.child(Button::new("gh-pull-review", "Review…").on_click(
                            theme,
                            cx,
                            |this, _, _, cx| this.open_review(cx),
                        ))
                    })
                    .when(can_merge, |row| {
                        row.child(
                            Button::new("gh-pull-merge", "Merge…")
                                .style(ButtonStyle::Filled)
                                .on_click(theme, cx, |this, _, _, cx| this.open_merge(cx)),
                        )
                    })
                    .child(Button::new("gh-pull-refresh", "Refresh").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| this.reload(true, cx),
                    )),
            )
            .children(self.busy.clone().map(|busy| ui::muted(theme, busy)))
            .children(self.error.clone().map(|error| ui::error_text(theme, error)))
            .into_any_element()
    }

    fn tabs(&self, pull: &PullDetail, theme: AppTheme, cx: &mut Context<Self>) -> AnyElement {
        let checks = pull
            .checks()
            .map_or(0, |checks| checks.contexts.iter().count());
        let tabs = [
            (
                Tab::Conversation,
                format!("Conversation ({})", self.timeline.len()),
            ),
            (
                Tab::Files,
                format!("Files changed ({})", pull.changed_files),
            ),
            (Tab::Checks, format!("Checks ({checks})")),
        ];
        div()
            .flex()
            .gap_1()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.colors.stroke.subtle)
            .children(tabs.into_iter().map(|(tab, label)| {
                Button::new(SharedString::from(format!("gh-pull-tab-{tab:?}")), label)
                    .selected(self.tab == tab)
                    .on_click(theme, cx, move |this, _, _, cx| this.show_tab(tab, cx))
            }))
            .into_any_element()
    }

    fn conversation(
        &self,
        pull: &PullDetail,
        theme: AppTheme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let status = theme.colors.status;
        let description = ui::card(theme)
            .child(ui::muted(
                theme,
                format!(
                    "{} opened this {}",
                    login(&pull.author),
                    ago(&pull.created_at)
                ),
            ))
            .children(self.description.as_ref().map(MarkdownView::view));
        let entries = self.timeline.iter().map(|entry| {
            let review = entry.review.as_deref().map(|state| match state {
                "APPROVED" => ("approved these changes", status.success.foreground),
                "CHANGES_REQUESTED" => ("requested changes", status.danger.foreground),
                "DISMISSED" => ("had a review dismissed", theme.colors.foreground.secondary),
                _ => ("reviewed", theme.colors.foreground.secondary),
            });
            ui::card(theme)
                .child(
                    div()
                        .flex()
                        .gap_1()
                        .text_size(theme.ui_text(11.0))
                        .text_color(theme.colors.foreground.secondary)
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.colors.foreground.primary)
                                .child(entry.who.clone()),
                        )
                        .children(review.map(|(what, color)| div().text_color(color).child(what)))
                        .child(format!("· {}", ago(&entry.when))),
                )
                .children(entry.body.as_ref().map(MarkdownView::view))
        });
        let composer = ui::card(theme).child(self.composer.clone()).child(
            div().flex().justify_end().child(
                Button::new("gh-pull-comment", "Comment")
                    .style(ButtonStyle::Filled)
                    .disabled(self.busy.is_some())
                    .on_click(theme, cx, |this, _, _, cx| this.comment(cx)),
            ),
        );
        div()
            .id("gh-pull-conversation")
            .size_full()
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_3()
                    .max_w(px(960.0))
                    .child(description)
                    .children(entries)
                    .when(pull.is_open(), |column| column.child(composer)),
            )
            .into_any_element()
    }

    fn checks(&self, pull: &PullDetail, theme: AppTheme, cx: &mut Context<Self>) -> AnyElement {
        let Some(checks) = pull.checks() else {
            return ui::empty(theme, "No checks ran on the latest commit.").into_any_element();
        };
        let rows: Vec<AnyElement> = checks
            .contexts
            .iter()
            .enumerate()
            .map(|(index, check)| {
                let url = check.url().map(str::to_string);
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.colors.stroke.subtle)
                    .child(ui::checks_icon(theme, check.outcome(), 14.0))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(check.name().to_string()),
                    )
                    .child(ui::muted(theme, check.detail()))
                    .children(url.map(|url| {
                        Button::new(SharedString::from(format!("gh-check-{index}")), "Details")
                            .on_click(theme, cx, move |this, _, _, cx| {
                                crate::util::open_https_url(&this.context.window, &url, cx);
                            })
                    }))
                    .into_any_element()
            })
            .collect();
        div()
            .id("gh-pull-checks")
            .size_full()
            .overflow_y_scroll()
            .children(rows)
            .into_any_element()
    }
}

impl Render for PullDetailView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.resume_read {
            self.resume_read = false;
            cx.defer_in(window, |this, _, cx| this.load(cx));
        }
        let theme = self.context.window.theme(cx);
        let root = div()
            .id("gh-pull-detail")
            .size_full()
            .flex()
            .flex_col()
            .text_color(theme.colors.foreground.primary);
        if self.session != auth_session(self.github.read(cx)) {
            return root.child(ui::empty(theme, "Loading pull request…"));
        }
        let page = match &self.page {
            Load::Idle | Load::Loading => {
                return root.child(ui::empty(theme, "Loading pull request…"));
            }
            Load::Failed(error) => {
                return root.child(div().p_3().child(ui::error_text(theme, error.clone())));
            }
            Load::Ready(page) => page.clone(),
        };
        let Some(pull) = page.pull_request.clone() else {
            return root.child(ui::empty(theme, "Pull request not found."));
        };
        let body = match self.tab {
            Tab::Conversation => self.conversation(&pull, theme, cx),
            Tab::Files => match &self.files {
                Some(files) => div().size_full().child(files.clone()).into_any_element(),
                None => ui::empty(theme, "Loading…").into_any_element(),
            },
            Tab::Checks => self.checks(&pull, theme, cx),
        };
        root.child(self.header(&page, &pull, theme, cx))
            .child(self.tabs(&pull, theme, cx))
            .child(div().flex_1().min_h_0().child(body))
    }
}
