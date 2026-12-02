//! Manual workflow dispatch with inputs from the selected ref's workflow YAML.

use super::api::Workflow;
use super::workflow_graph::{
    DispatchInput, DispatchInputKind, ParsedWorkflow, parse_workflow_yaml,
};
use crate::api::{Client, RepoRef};
use crate::dialogs::spawn_detached;
use crate::git;
use crate::github::{GitHub, IoPool, github};
use crate::remotes::GitHubRemote;
use crate::ui::{self, Load};
use crate::util::auth_session;
use gitcomet_core::branch_name::is_valid_ref_name;
use gitcomet_extension_api::{
    DialogHandle, DialogOptions, HostedAction, HostedMenuItem, NotificationKind,
    RepositoryViewContext, WindowHost,
};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Banner, BannerTone, Button, ButtonStyle, Scrollbar, ScrollbarAxis, TextInput,
    settings_disabled_toggle_row, settings_toggle_row,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyView, App, BackgroundExecutor, Context, Div, Entity, Pixels, Point, ScrollHandle,
    SharedString, Subscription, Task, Window, div, point, px,
};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::{
    TextInputChanged, TextInputSecondarySubmit, restrict_scroll_to_vertical_axis,
};
use serde_json::{Map, Value};
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

/// Opens the workflow form and refreshes its caller when GitHub accepts a dispatch.
pub fn open_dispatch_dialog(
    context: &RepositoryViewContext,
    remote: GitHubRemote,
    workflows: Vec<Workflow>,
    initial_workflow_id: Option<u64>,
    default_ref: String,
    on_dispatched: impl Fn(Option<u64>, &mut App) + 'static,
    cx: &mut App,
) {
    let selected = workflows
        .iter()
        .position(|workflow| Some(workflow.id) == initial_workflow_id)
        .or_else(|| {
            workflows
                .iter()
                .position(|workflow| workflow.state == "active")
        })
        .or_else(|| (!workflows.is_empty()).then_some(0));
    let close: CloseSlot = Rc::default();
    let dialog_close = close.clone();
    let dialog_context = context.clone();
    present_dialog(
        &context.window,
        &close,
        move |window, cx| {
            let view = cx.new(|cx| {
                DispatchDialog::new(
                    dialog_context,
                    remote,
                    workflows,
                    selected,
                    default_ref,
                    Rc::new(on_dispatched),
                    dialog_close,
                    cx,
                )
            });
            mount_dialog(view, window, cx)
        },
        cx,
    );
}

fn mount_dialog(dialog: Entity<DispatchDialog>, window: &mut Window, cx: &mut App) -> AnyView {
    let focus = dialog.read(cx).git_ref.read(cx).focus_handle();
    window.defer(cx, move |window, cx| window.focus(&focus, cx));
    dialog.into()
}

type CloseSlot = Rc<RefCell<Option<DialogHandle>>>;
type DispatchCallback = Rc<dyn Fn(Option<u64>, &mut App)>;

fn present_dialog(
    host: &WindowHost,
    close: &CloseSlot,
    content: impl FnOnce(&mut Window, &mut App) -> AnyView + 'static,
    cx: &mut App,
) {
    match host.open_dialog_with_options(
        DialogOptions::new("Run workflow").with_custom_footer(true),
        content,
        cx,
    ) {
        Ok(handle) => *close.borrow_mut() = Some(handle),
        Err(error) => {
            let _ = host.report_error(error.to_string(), Vec::new(), cx);
        }
    }
}

fn close_dialog(slot: &CloseSlot, cx: &mut App) {
    let handle = slot.borrow_mut().take();
    if let Some(handle) = handle {
        handle.close(cx);
    }
}

fn subscribe_submit(input: &Entity<TextInput>, cx: &mut Context<DispatchDialog>) -> Subscription {
    input.update(cx, |input, cx| {
        input.set_submit_on_secondary_enter(true, cx)
    });
    cx.subscribe(input, |this, _, _: &TextInputSecondarySubmit, cx| {
        this.submit(cx)
    })
}

#[derive(Debug, PartialEq, Eq)]
enum WorkflowSource {
    GitHub,
    Local(String),
}

impl WorkflowSource {
    fn label(&self) -> String {
        match self {
            Self::GitHub => "GitHub".into(),
            Self::Local(sha) => format!("Local @ {}", &sha[..7]),
        }
    }
}

struct DispatchDialog {
    context: RepositoryViewContext,
    remote: GitHubRemote,
    workflows: Vec<Workflow>,
    selected: Option<usize>,
    github: Entity<GitHub>,
    session: Option<u64>,
    git_ref: Entity<TextInput>,
    requested_ref: String,
    _subscriptions: [Subscription; 3],
    form: Load<Option<Vec<DispatchField>>>,
    source: Option<WorkflowSource>,
    load_task: Option<Task<()>>,
    scroll: ScrollHandle,
    busy: bool,
    error: Option<SharedString>,
    on_dispatched: DispatchCallback,
    close: CloseSlot,
}

impl DispatchDialog {
    #[allow(clippy::too_many_arguments)]
    fn new(
        context: RepositoryViewContext,
        remote: GitHubRemote,
        workflows: Vec<Workflow>,
        selected: Option<usize>,
        default_ref: String,
        on_dispatched: DispatchCallback,
        close: CloseSlot,
        cx: &mut Context<Self>,
    ) -> Self {
        let github = github(cx);
        let git_ref = ui::text_input("Branch or tag", false, cx);
        ui::set_input(&git_ref, default_ref, cx);
        let mut dialog = Self {
            context,
            remote,
            workflows,
            selected,
            session: auth_session(github.read(cx)),
            _subscriptions: [
                cx.observe(&github, |_, _, cx| cx.notify()),
                cx.subscribe(&git_ref, |this: &mut Self, _, _: &TextInputChanged, cx| {
                    if this.requested_ref != ui::input_text(&this.git_ref, cx) {
                        this.load_workflow(true, cx);
                    }
                }),
                subscribe_submit(&git_ref, cx),
            ],
            github,
            git_ref,
            requested_ref: String::new(),
            form: Load::Idle,
            source: None,
            load_task: None,
            scroll: ScrollHandle::new(),
            busy: false,
            error: None,
            on_dispatched,
            close,
        };
        dialog.load_workflow(false, cx);
        dialog
    }

    fn client(&self, cx: &App) -> Result<Client, &'static str> {
        let github = self.github.read(cx);
        if auth_session(github) != self.session {
            return Err("The GitHub account changed. Reopen this dialog to continue.");
        }
        github
            .client()
            .filter(|client| client.supports(&self.remote.repo))
            .ok_or("Sign in to the repository's GitHub host to run a workflow.")
    }

    fn load_workflow(&mut self, debounce: bool, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.load_task = None;
        self.error = None;
        self.form = Load::Idle;
        self.source = None;
        self.requested_ref = ui::input_text(&self.git_ref, cx);
        cx.notify();
        let Some(index) = self.selected else { return };
        if self.requested_ref.is_empty() {
            return;
        }
        let git_ref = self.requested_ref.clone();
        let qualified = if git_ref.starts_with("refs/") {
            git_ref.clone()
        } else {
            format!("refs/heads/{git_ref}")
        };
        if !is_valid_ref_name(&qualified)
            || !(qualified.starts_with("refs/heads/") || qualified.starts_with("refs/tags/"))
        {
            self.form = Load::Failed("Enter a valid branch or tag name.".into());
            return;
        }
        let client = match self.client(cx) {
            Ok(client) => client,
            Err(error) => {
                self.form = Load::Failed(error.into());
                return;
            }
        };
        self.form = Load::Loading;
        let workdir = self.context.repository.workdir().to_owned();
        let remote = self.remote.clone();
        let path = self.workflows[index].path.clone();
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            if debounce {
                executor.timer(Duration::from_millis(350)).await;
            }
            let yaml =
                load_workflow_yaml(client, remote, workdir, git_ref, qualified, path, &executor)
                    .await;
            let parsed = IoPool::Api
                .run(&executor, move || {
                    yaml.and_then(|(yaml, source)| {
                        parse_workflow_yaml(&yaml)
                            .map(|parsed| (parsed, source))
                            .map_err(|error| format!("Could not parse the workflow YAML: {error}"))
                    })
                })
                .await;
            let _ = this.update(cx, |this, cx| this.loaded(parsed, cx));
        }));
    }

    fn loaded(
        &mut self,
        parsed: Result<(ParsedWorkflow, WorkflowSource), String>,
        cx: &mut Context<Self>,
    ) {
        self.form = match parsed {
            Ok((parsed, source)) => {
                self.source = Some(source);
                Load::Ready(parsed.has_workflow_dispatch.then(|| {
                    parsed
                        .dispatch_inputs
                        .into_iter()
                        .map(|input| DispatchField::new(input, cx))
                        .collect()
                }))
            }
            Err(error) => Load::Failed(error.into()),
        };
        cx.notify();
    }

    fn payload(&self, cx: &App) -> Result<Map<String, Value>, String> {
        let Some(Some(fields)) = self.form.ready() else {
            return Ok(Map::new());
        };
        input_payload(fields.iter().map(|field| (&field.input, field.value(cx))))
    }

    fn can_submit(&self, cx: &App) -> bool {
        !self.busy
            && matches!(self.form, Load::Ready(Some(_)))
            && self
                .selected
                .is_some_and(|index| self.workflows[index].state == "active")
            && self.requested_ref == ui::input_text(&self.git_ref, cx)
            && self.client(cx).is_ok()
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if !self.can_submit(cx) {
            return;
        }
        let (Some(index), Ok(inputs), Ok(client)) =
            (self.selected, self.payload(cx), self.client(cx))
        else {
            return;
        };
        self.busy = true;
        self.error = None;
        self.set_read_only(true, cx);
        cx.notify();

        let repo = self.remote.repo.clone();
        let git_ref = self.requested_ref.clone();
        let workflow = &self.workflows[index];
        let id = workflow.id.to_string();
        let message = format!("Dispatched {} on {git_ref}", workflow.name);
        let host = self.context.window.clone();
        let on_dispatched = self.on_dispatched.clone();
        let close = self.close.clone();
        let (github, session, dialog) = (self.github.clone(), self.session, cx.weak_entity());
        spawn_detached(
            cx,
            move || client.dispatch_workflow_with_details(&repo, &id, &git_ref, &inputs),
            move |result, cx| {
                if auth_session(github.read(cx)) != session {
                    close_dialog(&close, cx);
                    return;
                }
                match result {
                    Ok(run_id) => {
                        let _ = host.toast(NotificationKind::Success, message, Vec::new(), cx);
                        on_dispatched(run_id, cx);
                        close_dialog(&close, cx);
                    }
                    Err(error) => {
                        let message: SharedString = error.to_string().into();
                        if dialog
                            .update(cx, |this, cx| {
                                this.busy = false;
                                this.error = Some(message.clone());
                                this.set_read_only(false, cx);
                                cx.notify();
                            })
                            .is_err()
                        {
                            let _ = host.report_error(message, Vec::new(), cx);
                        }
                    }
                }
            },
        );
    }

    fn set_read_only(&self, read_only: bool, cx: &mut App) {
        self.git_ref
            .update(cx, |input, cx| input.set_read_only(read_only, cx));
        if let Some(Some(fields)) = self.form.ready() {
            for field in fields {
                if let InputControl::Text { input, .. } = &field.control {
                    input.update(cx, |input, cx| input.set_read_only(read_only, cx));
                }
            }
        }
    }

    fn open_workflow_menu(&mut self, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        let dialog = cx.weak_entity();
        let items: Vec<HostedMenuItem> = self
            .workflows
            .iter()
            .enumerate()
            .map(|(index, workflow)| {
                let dialog = dialog.clone();
                let label = format!("{}  ·  {}", workflow.name, workflow.path);
                let item = HostedMenuItem::action(HostedAction::new(label, move |cx| {
                    let _ = dialog.update(cx, |this, cx| {
                        if this.selected != Some(index) {
                            this.selected = Some(index);
                            this.load_workflow(false, cx);
                        }
                        cx.notify();
                    });
                }));
                if self.selected == Some(index) {
                    item.with_icon("icons/check.svg")
                } else {
                    item
                }
            })
            .collect();
        if let Err(error) = self.context.window.open_menu(anchor, items, cx) {
            let _ = self
                .context
                .window
                .report_error(error.to_string(), Vec::new(), cx);
        }
    }

    fn open_choice_menu(
        &mut self,
        field_index: usize,
        options: Vec<String>,
        current: String,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let dialog = cx.weak_entity();
        let items: Vec<HostedMenuItem> = options
            .into_iter()
            .map(|option| {
                let dialog = dialog.clone();
                let selected = option == current;
                let value = option.clone();
                let item = HostedMenuItem::action(HostedAction::new(option, move |cx| {
                    let _ = dialog.update(cx, |this, cx| {
                        if let Load::Ready(Some(fields)) = &mut this.form
                            && let Some(field) = fields.get_mut(field_index)
                            && let InputControl::Choice(slot) = &mut field.control
                        {
                            slot.clone_from(&value);
                        }
                        cx.notify();
                    });
                }));
                if selected {
                    item.with_icon("icons/check.svg")
                } else {
                    item
                }
            })
            .collect();
        if let Err(error) = self.context.window.open_menu(anchor, items, cx) {
            let _ = self
                .context
                .window
                .report_error(error.to_string(), Vec::new(), cx);
        }
    }

    fn branches(&self, cx: &App) -> Vec<(String, String)> {
        let Ok(state) = self.context.window.state(cx) else {
            return Vec::new();
        };
        let Some(repo) = state
            .repos
            .iter()
            .find(|repo| repo.id == self.context.repository.repo_id())
        else {
            return Vec::new();
        };
        let mut branches = Vec::new();
        if let Some(local) = repo.branches.ready() {
            branches.extend(
                local
                    .iter()
                    .map(|branch| (branch.name.clone(), branch.name.clone())),
            );
        }
        if let Some(remote) = repo.remote_branches.ready() {
            branches.extend(
                remote
                    .iter()
                    .filter(|branch| branch.remote == self.remote.remote)
                    .map(|branch| {
                        (
                            format!("{}/{}", branch.remote, branch.name),
                            branch.name.clone(),
                        )
                    }),
            );
        }
        branches.sort();
        branches.dedup();
        branches
    }

    fn branch_menu(&mut self, anchor: Point<Pixels>, cx: &mut Context<Self>) {
        let mut items: Vec<_> = self
            .branches(cx)
            .into_iter()
            .map(|(label, branch)| {
                let selected = self.requested_ref == branch;
                let dialog = cx.weak_entity();
                let item = HostedMenuItem::action(HostedAction::new(label, move |cx| {
                    let _ = dialog.update(cx, |this, cx| {
                        ui::set_input(&this.git_ref, branch.clone(), cx);
                    });
                }));
                if selected {
                    item.with_icon("icons/check.svg")
                } else {
                    item
                }
            })
            .collect();
        if items.is_empty() {
            items.push(HostedMenuItem::Header(
                "No branches are available in this clone.".into(),
            ));
        }
        // Layered host overlays render menus directly above the active dialog.
        if let Err(error) = self.context.window.open_menu(anchor, items, cx) {
            let _ = self
                .context
                .window
                .report_error(error.to_string(), Vec::new(), cx);
        }
        cx.notify();
    }
}

fn local_workflow(
    workdir: &Path,
    remote: &str,
    qualified: &str,
    allow_tag_fallback: bool,
    path: &str,
) -> Option<(String, WorkflowSource)> {
    let mut candidates = vec![qualified.to_owned()];
    if let Some(branch) = qualified.strip_prefix("refs/heads/") {
        candidates.insert(0, format!("refs/remotes/{remote}/{branch}"));
        if allow_tag_fallback {
            candidates.push(format!("refs/tags/{branch}"));
        }
    }
    let oid = candidates.into_iter().find_map(|reference| {
        let mut command = git::git(workdir);
        command
            .env("GIT_NO_LAZY_FETCH", "1")
            .args([
                "--no-replace-objects",
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
            ])
            .arg(format!("{reference}^{{commit}}"));
        let output = git::bounded_output(command, None, Duration::from_secs(15)).ok()?;
        let oid = std::str::from_utf8(&output.stdout).ok()?.trim();
        (output.status.success() && git::is_oid(oid)).then(|| oid.to_owned())
    })?;
    let yaml = git::file_at_commit(workdir, &oid, path).ok().flatten()?;
    Some((yaml, WorkflowSource::Local(oid)))
}

fn workflow_commit(
    client: &Client,
    repo: &RepoRef,
    git_ref: &str,
) -> Result<Option<String>, String> {
    let reference = git_ref.strip_prefix("refs/").unwrap_or(git_ref);
    match client.resolve_commit_sha(repo, reference) {
        Ok(Some(sha)) => Ok(Some(sha)),
        Ok(None) => Err(format!("Could not find {git_ref} on GitHub.")),
        // shortcut: ApiError is textual, switch to a typed transport error when it carries one.
        Err(error) if error.0.starts_with("Could not reach GitHub:") => Ok(None),
        Err(error) => Err(format!("Could not resolve {git_ref} on GitHub: {error}")),
    }
}

async fn load_workflow_yaml(
    client: Client,
    remote: GitHubRemote,
    workdir: PathBuf,
    git_ref: String,
    qualified: String,
    path: String,
    executor: &BackgroundExecutor,
) -> Result<(String, WorkflowSource), String> {
    let (lookup_client, repo, reference) = (client.clone(), remote.repo.clone(), git_ref.clone());
    let sha = IoPool::Api
        .run(executor, move || {
            workflow_commit(&lookup_client, &repo, &reference)
        })
        .await?;
    let Some(sha) = sha else {
        let missing =
            format!("GitHub is unreachable and {path} is unavailable locally on {git_ref}.");
        return IoPool::Git
            .run(executor, move || {
                local_workflow(
                    &workdir,
                    &remote.remote,
                    &qualified,
                    !git_ref.starts_with("refs/"),
                    &path,
                )
                .ok_or(missing)
            })
            .await;
    };
    let (local_sha, local_path) = (sha.clone(), path.clone());
    let local = IoPool::Git
        .run(executor, move || {
            git::file_at_commit(&workdir, &local_sha, &local_path)
                .ok()
                .flatten()
        })
        .await;
    let yaml = match local {
        Some(yaml) => yaml,
        None => {
            IoPool::Api
                .run(executor, move || {
                    client
                        .workflow_file_at_sha(&remote.repo, &path, &sha)
                        .map_err(|error| format!("Could not load the workflow YAML: {error}"))?
                        .ok_or_else(|| format!("Could not find {path} on {git_ref}."))
                })
                .await?
        }
    };
    Ok((yaml, WorkflowSource::GitHub))
}

struct DispatchField {
    input: DispatchInput,
    control: InputControl,
}

enum InputControl {
    Text {
        input: Entity<TextInput>,
        _subscriptions: [Subscription; 2],
    },
    Boolean(bool),
    Choice(String),
}

impl DispatchField {
    fn new(input: DispatchInput, cx: &mut Context<DispatchDialog>) -> Self {
        let default = input.default.as_deref();
        let control = match &input.kind {
            DispatchInputKind::Boolean => InputControl::Boolean(default == Some("true")),
            DispatchInputKind::Choice(options) => InputControl::Choice(
                options
                    .iter()
                    .find(|option| Some(option.as_str()) == default)
                    .or_else(|| options.first())
                    .cloned()
                    .unwrap_or_default(),
            ),
            DispatchInputKind::String
            | DispatchInputKind::Number
            | DispatchInputKind::Environment => {
                let text = ui::text_input(&input.name, false, cx);
                ui::set_input(&text, default.unwrap_or_default().to_owned(), cx);
                let subscriptions = [
                    cx.subscribe(&text, |_, _, _: &TextInputChanged, cx| cx.notify()),
                    subscribe_submit(&text, cx),
                ];
                InputControl::Text {
                    input: text,
                    _subscriptions: subscriptions,
                }
            }
        };
        Self { input, control }
    }

    fn value<'a>(&'a self, cx: &'a App) -> &'a str {
        match &self.control {
            InputControl::Text { input, .. } => input.read(cx).text(),
            InputControl::Boolean(true) => "true",
            InputControl::Boolean(false) => "false",
            InputControl::Choice(value) => value,
        }
    }
}

fn input_payload<'a>(
    fields: impl IntoIterator<Item = (&'a DispatchInput, &'a str)>,
) -> Result<Map<String, Value>, String> {
    let mut inputs = Map::new();
    for (input, value) in fields {
        let name = &input.name;
        let value = if input.kind == DispatchInputKind::Number {
            value.trim()
        } else {
            value
        };
        if value.is_empty() {
            if input.required {
                return Err(format!("Enter a value for {name}."));
            }
            continue;
        }
        match &input.kind {
            DispatchInputKind::Number if !value.parse::<f64>().is_ok_and(f64::is_finite) => {
                return Err(format!("Enter a valid number for {name}."));
            }
            DispatchInputKind::Choice(options) if !options.iter().any(|choice| choice == value) => {
                return Err(format!("Choose an option for {name}."));
            }
            _ => {}
        }
        inputs.insert(name.clone(), Value::String(value.to_owned()));
    }
    Ok(inputs)
}

impl Render for DispatchDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let workflow = self.selected.map(|index| &self.workflows[index]);
        let workflow_label = workflow.map_or("Select workflow", |workflow| workflow.name.as_str());
        let mut body = div()
            .flex()
            .flex_col()
            .gap_3()
            .p(scale.px(3.0))
            .py_2()
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .gap_1()
                    .child(ui::muted(theme, "Workflow"))
                    .child(
                        Button::new("gh-dispatch-workflow", workflow_label)
                            .truncate_label()
                            .disabled(self.busy || self.workflows.is_empty())
                            .start_slot(ui::icon(
                                ui::ICON_ACTIONS,
                                theme.colors.foreground.primary,
                                scale.scale_f32(14.0),
                            ))
                            .end_slot(ui::icon(
                                "icons/chevron_down.svg",
                                theme.colors.foreground.secondary,
                                scale.scale_f32(12.0),
                            ))
                            .on_click_with_bounds(theme, cx, |this, _, bounds, _, cx| {
                                this.open_workflow_menu(point(bounds.left(), bounds.bottom()), cx);
                            })
                            .max_w_full(),
                    )
                    .when_some(workflow, |parent, workflow| {
                        parent.child(ui::muted(theme, workflow.path.clone()).w_full().truncate())
                    }),
            );
        body = body.child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(ui::muted(theme, "Git ref"))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(self.git_ref.clone()))
                        .child(
                            Button::new("gh-dispatch-branches", "Branches")
                                .disabled(self.busy)
                                .end_slot(ui::icon(
                                    "icons/chevron_down.svg",
                                    theme.colors.foreground.secondary,
                                    scale.scale_f32(12.0),
                                ))
                                .on_click_with_bounds(theme, cx, |this, _, bounds, _, cx| {
                                    this.branch_menu(point(bounds.left(), bounds.bottom()), cx);
                                }),
                        ),
                ),
        );
        if let Some(source) = &self.source {
            body = body.child(
                div().flex().child(
                    ui::muted(theme, source.label())
                        .px_2()
                        .rounded(px(theme.radii.row))
                        .border_1()
                        .border_color(theme.colors.stroke.hairline),
                ),
            );
        }

        let validation = self.payload(cx);
        let can_submit = self.can_submit(cx) && validation.is_ok();
        match &self.form {
            Load::Idle => {
                let notice = if workflow.is_none() {
                    "No workflows are available."
                } else {
                    "Enter a branch or tag to load the workflow inputs."
                };
                body = body.child(ui::muted(theme, notice));
            }
            Load::Loading => body = body.child(ui::muted(theme, "Loading workflow inputs…")),
            Load::Failed(error) => {
                body =
                    body.child(Banner::new(BannerTone::Danger, error.clone()).render(theme, scale))
            }
            Load::Ready(None) => {
                body = body.child(ui::muted(
                    theme,
                    "This workflow does not declare a workflow_dispatch trigger on this ref.",
                ))
            }
            Load::Ready(Some(fields)) => {
                body = body.children(
                    fields
                        .iter()
                        .enumerate()
                        .map(|(index, field)| self.render_field(index, field, theme, scale, cx)),
                );
                if let Err(error) = validation {
                    body = body.child(ui::error_text(theme, error));
                }
            }
        }
        if workflow.is_some_and(|workflow| workflow.state != "active") {
            body = body.child(ui::muted(theme, "This workflow is disabled on GitHub."));
        }
        if self.session != auth_session(self.github.read(cx)) {
            body = body.child(
                Banner::new(
                    BannerTone::Danger,
                    "The GitHub account changed. Reopen this dialog to continue.",
                )
                .render(theme, scale),
            );
        }
        if let Some(error) = &self.error {
            body = body.child(Banner::new(BannerTone::Danger, error.clone()).render(theme, scale));
        }

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .text_size(theme.ui_text(TypeScale::BODY_SM))
            .text_color(theme.colors.foreground.primary)
            .child(
                div()
                    .relative()
                    .child(restrict_scroll_to_vertical_axis(
                        div()
                            .id("gh-dispatch-body")
                            .debug_selector(|| "gh-dispatch-body".into())
                            .max_h(scale.px(420.0).min(
                                (window.viewport_size().height - scale.px(140.0)).max(px(0.0)),
                            ))
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll)
                            .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
                            .child(body),
                    ))
                    .child(
                        Scrollbar::new("gh-dispatch-scrollbar", self.scroll.clone())
                            .auto_hide()
                            .render(theme),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .pt_2()
                    .pb_1()
                    .border_t_1()
                    .border_color(theme.colors.stroke.hairline)
                    .child(Button::new("gh-dispatch-cancel", "Cancel").on_click(
                        theme,
                        cx,
                        |this, _, _, cx| close_dialog(&this.close, cx),
                    ))
                    .child(
                        Button::new("gh-dispatch-run", "Run workflow")
                            .style(ButtonStyle::Accent)
                            .busy(self.busy)
                            .disabled(!can_submit)
                            .on_click(theme, cx, |this, _, _, cx| this.submit(cx)),
                    ),
            )
    }
}

impl DispatchDialog {
    fn render_field(
        &self,
        index: usize,
        field: &DispatchField,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<Self>,
    ) -> Div {
        let label = format!(
            "{}{}",
            field.input.name,
            if field.input.required { " *" } else { "" }
        );
        let mut row = div().w_full().min_w_0().flex().flex_col().gap_1();
        let id = format!("gh-dispatch-input-{index}");
        match (&field.control, &field.input.kind) {
            (InputControl::Text { input, .. }, _) => {
                row = row.child(ui::muted(theme, label)).child(input.clone());
            }
            (InputControl::Boolean(value), _) => {
                let toggle = if self.busy {
                    settings_disabled_toggle_row(id, label, *value, theme, scale)
                } else {
                    settings_toggle_row(id, label, *value, theme, scale).on_click(cx.listener(
                        move |this, _, _, cx| {
                            if let Load::Ready(Some(fields)) = &mut this.form
                                && let Some(field) = fields.get_mut(index)
                                && let InputControl::Boolean(value) = &mut field.control
                            {
                                *value = !*value;
                                cx.notify();
                            }
                        },
                    ))
                };
                row = row.child(toggle);
            }
            (InputControl::Choice(value), DispatchInputKind::Choice(options)) => {
                let choice = if value.is_empty() {
                    "Choose an option"
                } else {
                    value
                };
                let options = options.clone();
                let current = value.clone();
                row = row.child(ui::muted(theme, label)).child(
                    div().w_full().min_w_0().flex().items_start().child(
                        Button::new(id, choice)
                            .truncate_label()
                            .disabled(self.busy)
                            .end_slot(ui::icon(
                                "icons/chevron_down.svg",
                                theme.colors.foreground.secondary,
                                scale.scale_f32(12.0),
                            ))
                            .on_click_with_bounds(theme, cx, move |this, _, bounds, _, cx| {
                                this.open_choice_menu(
                                    index,
                                    options.clone(),
                                    current.clone(),
                                    point(bounds.left(), bounds.bottom()),
                                    cx,
                                );
                            })
                            .max_w_full(),
                    ),
                );
            }
            (InputControl::Choice(_), _) => unreachable!("choice controls have choice options"),
        }
        row.when_some(field.input.description.as_ref(), |row, description| {
            row.child(ui::muted(theme, description.clone()))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{SecretToken, TokenSource};
    use crate::github::Account;
    use gitcomet_extension_api::fake_host::{FakeWindowHost, HostRequest};
    use serde_json::json;
    use std::cell::Cell;
    use ureq::http::{Request, Response};
    use ureq::middleware::MiddlewareNext;
    use ureq::{Body, SendBody};

    const WORKFLOW_PATH: &str = ".github/workflows/ci.yml";
    const REMOTE_SHA: &str = "aabbccddeeaabbccddeeaabbccddeeaabbccddee";
    const REMOTE_YAML: &str =
        "on:\n  workflow_dispatch:\n    inputs:\n      label:\n        default: fresh\njobs: {}\n";
    const LOCAL_YAML: &str =
        "on:\n  workflow_dispatch:\n    inputs:\n      label:\n        default: stale\njobs: {}\n";

    fn remote() -> GitHubRemote {
        GitHubRemote {
            remote: "origin".into(),
            repo: RepoRef::new("octo", "repo"),
            default_branch: None,
        }
    }

    fn mock_client(
        respond: impl Fn(Request<SendBody<'_>>) -> Result<Response<Body>, ureq::Error>
        + Send
        + Sync
        + 'static,
    ) -> Client {
        let agent = ureq::Agent::config_builder()
            .middleware(
                move |request: Request<SendBody<'_>>, _: MiddlewareNext<'_>| respond(request),
            )
            .build()
            .into();
        Client::new(SecretToken::new("test-token".into())).with_test_agent(agent)
    }

    fn response(status: u16, body: impl Into<Vec<u8>>) -> Response<Body> {
        Response::builder()
            .status(status)
            .body(Body::builder().data(body))
            .unwrap()
    }

    fn fixture_repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = git::git(dir.path()).args(args).output().unwrap();
            assert!(
                output.status.success(),
                "{args:?}: {:?}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        std::fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
        std::fs::write(dir.path().join(WORKFLOW_PATH), LOCAL_YAML).unwrap();
        git(&["add", WORKFLOW_PATH]);
        git(&[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--no-gpg-sign",
            "-m",
            "workflow",
        ]);
        git(&["update-ref", "refs/remotes/origin/main", "HEAD"]);
        let sha = git(&["rev-parse", "HEAD"]);
        (dir, sha)
    }

    #[gpui::test]
    async fn workflow_schema_uses_the_remote_sha_and_only_falls_back_when_offline(
        cx: &mut gpui::TestAppContext,
    ) {
        let (dir, local_sha) = fixture_repo();
        let executor = cx.executor();
        executor.allow_parking();
        let load = |client| {
            load_workflow_yaml(
                client,
                remote(),
                dir.path().to_owned(),
                "main".into(),
                "refs/heads/main".into(),
                WORKFLOW_PATH.into(),
                &executor,
            )
        };

        let client = mock_client(|request| {
            Ok(match request.uri().path() {
                "/repos/octo/repo/commits/main" => {
                    response(200, json!({"sha": REMOTE_SHA}).to_string())
                }
                "/graphql" => {
                    let request: Value =
                        serde_json::from_reader(request.into_body().into_reader()).unwrap();
                    assert_eq!(
                        request["variables"]["expr"],
                        format!("{REMOTE_SHA}:{WORKFLOW_PATH}")
                    );
                    let blob = json!({"text": REMOTE_YAML, "isBinary": false, "byteSize": REMOTE_YAML.len()});
                    response(
                        200,
                        json!({"data": {"repository": {"object": blob}}}).to_string(),
                    )
                }
                path => panic!("unexpected request {path}"),
            })
        });
        let (yaml, source) = load(client).await.unwrap();
        assert_eq!(
            parse_workflow_yaml(&yaml).unwrap().dispatch_inputs[0]
                .default
                .as_deref(),
            Some("fresh")
        );
        assert_eq!(source.label(), "GitHub");

        let client = mock_client(|request| {
            Ok(match request.uri().path() {
                "/repos/octo/repo/commits/main" => {
                    response(200, json!({"sha": REMOTE_SHA}).to_string())
                }
                "/graphql" => response(200, r#"{"data":{"repository":{"object":null}}}"#),
                path => panic!("unexpected request {path}"),
            })
        });
        assert!(load(client).await.is_err());

        let sha = local_sha.clone();
        let client = mock_client(move |request| {
            assert_eq!(request.uri().path(), "/repos/octo/repo/commits/main");
            Ok(response(200, json!({"sha": sha}).to_string()))
        });
        assert_eq!(
            load(client).await.unwrap(),
            (LOCAL_YAML.into(), WorkflowSource::GitHub)
        );

        let client = mock_client(|_| {
            Err(ureq::Error::Io(
                std::io::ErrorKind::ConnectionRefused.into(),
            ))
        });
        let (yaml, source) = load(client).await.unwrap();
        assert_eq!(yaml, LOCAL_YAML);
        assert_eq!(source.label(), format!("Local @ {}", &local_sha[..7]));
        for status in [404, 403] {
            let client = mock_client(move |request| {
                assert_eq!(request.uri().path(), "/repos/octo/repo/commits/main");
                Ok(response(status, ""))
            });
            assert!(load(client).await.is_err());
        }
    }

    #[gpui::test]
    async fn branch_menu_restores_form_and_dispatch_forwards_run_id(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        let fake = FakeWindowHost::new(gpui::WindowId::from(7));
        let repository = fake.open_repository("/fixture/project");
        let dispatched = Rc::new(Cell::new(None));
        let callback = dispatched.clone();
        let signal = cx.update(|cx| cx.new(|_| ()));
        let completion = signal.clone();
        let dialog = cx.update(|cx| {
            let client = mock_client(|request| {
                assert_eq!(request.method(), "POST");
                assert_eq!(
                    request.uri().path(),
                    "/repos/octo/repo/actions/workflows/7/dispatches"
                );
                let request: Value =
                    serde_json::from_reader(request.into_body().into_reader()).unwrap();
                assert_eq!(request, json!({"ref": "main", "return_run_details": true}));
                Ok(response(200, r#"{"workflow_run_id":76}"#))
            });
            GitHub::seed_account(
                Account::SignedIn {
                    client,
                    login: "octo".into(),
                    avatar_url: None,
                    source: TokenSource::GitHubCli,
                },
                cx,
            );
            cx.new(|cx| {
                DispatchDialog::new(
                    RepositoryViewContext {
                        window: fake.host(),
                        repository,
                    },
                    remote(),
                    vec![Workflow {
                        id: 7,
                        name: "CI".into(),
                        path: WORKFLOW_PATH.into(),
                        state: "active".into(),
                        html_url: String::new(),
                    }],
                    None,
                    "main".into(),
                    Rc::new(move |id, cx| {
                        callback.set(Some(id));
                        completion.update(cx, |_, cx| cx.notify());
                    }),
                    Rc::default(),
                    cx,
                )
            })
        });
        cx.update(|cx| {
            dialog.update(cx, |dialog, cx| {
                dialog.selected = Some(0);
                dialog.form = Load::Ready(Some(vec![]));
                dialog.branch_menu(point(px(0.0), px(0.0)), cx);
            });
            assert!(matches!(
                fake.requests().last(),
                Some(HostRequest::Menu { items: 1 })
            ));
            fake.close_menus(cx);
            // Layered menus sit above the dialog without closing or remounting it.
            assert!(
                !fake
                    .requests()
                    .iter()
                    .any(|request| matches!(request, HostRequest::CustomFooterDialog { .. }))
            );
            dialog.update(cx, |dialog, cx| dialog.submit(cx));
        });
        cx.condition(&signal, |_, _| dispatched.get().is_some())
            .await;
        assert_eq!(dispatched.get(), Some(Some(76)));
    }

    #[gpui::test]
    fn long_picker_labels_and_form_body_fit_a_short_dialog(cx: &mut gpui::TestAppContext) {
        struct DialogFrame(Entity<DispatchDialog>);
        impl Render for DialogFrame {
            fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
                div().w(px(440.0)).child(self.0.clone())
            }
        }

        let fake = FakeWindowHost::new(gpui::WindowId::from(7));
        let repository = fake.open_repository("/fixture/project");
        let (_, window) = cx.add_window_view(|_, cx| {
            GitHub::seed_account(Account::SignedOut("fixture".into()), cx);
            let long_name = "workflow".repeat(80);
            let dialog = cx.new(|cx| {
                let mut dialog = DispatchDialog::new(
                    RepositoryViewContext {
                        window: fake.host(),
                        repository,
                    },
                    remote(),
                    vec![Workflow {
                        id: 1,
                        name: long_name.clone(),
                        path: WORKFLOW_PATH.into(),
                        state: "active".into(),
                        html_url: String::new(),
                    }],
                    Some(0),
                    "main".into(),
                    Rc::new(|_, _| {}),
                    Rc::default(),
                    cx,
                );
                dialog.form = Load::Ready(Some(
                    (0..12)
                        .map(|index| {
                            DispatchField::new(
                                input(
                                    &format!("choice{index}"),
                                    DispatchInputKind::Choice(vec![long_name.clone()]),
                                    true,
                                ),
                                cx,
                            )
                        })
                        .collect(),
                ));
                dialog
            });
            DialogFrame(dialog)
        });
        window.simulate_resize(gpui::size(px(600.0), px(360.0)));
        window.run_until_parked();
        gitcomet_ui_kit::test_support::refresh_and_draw(window);
        let body = window.debug_bounds("gh-dispatch-body").unwrap();
        assert!(body.size.height <= px(220.0));
        for id in ["gh-dispatch-workflow", "gh-dispatch-input-0"] {
            let bounds = window.debug_bounds(id).unwrap();
            assert!(bounds.right() <= body.right(), "{id}: {bounds:?}");
        }
    }

    fn input(name: &str, kind: DispatchInputKind, required: bool) -> DispatchInput {
        DispatchInput {
            name: name.into(),
            description: None,
            required,
            default: None,
            kind,
        }
    }

    #[test]
    fn serializes_typed_values_as_strings_and_omits_empty_optional_inputs() {
        let label = input("label", DispatchInputKind::String, true);
        let dry_run = input("dry_run", DispatchInputKind::Boolean, false);
        let confirm = input("confirm", DispatchInputKind::Boolean, true);
        let mode = input(
            "mode",
            DispatchInputKind::Choice(vec!["fast".into(), "safe".into()]),
            true,
        );
        let count = input("count", DispatchInputKind::Number, true);
        let environment = input("environment", DispatchInputKind::Environment, false);
        let note = input("note", DispatchInputKind::String, false);
        let values = input_payload([
            (&label, "  release candidate  "),
            (&dry_run, "false"),
            (&confirm, "true"),
            (&mode, "safe"),
            (&count, " 2.50 "),
            (&environment, ""),
            (&note, ""),
        ])
        .unwrap();
        assert_eq!(
            Value::Object(values),
            json!({
                "label": "  release candidate  ", "dry_run": "false", "confirm": "true", "mode": "safe", "count": "2.50"
            })
        );
    }

    #[test]
    fn rejects_missing_required_inputs_and_invalid_numbers_or_choices() {
        let required = input("label", DispatchInputKind::String, true);
        assert_eq!(
            input_payload([(&required, "")]).unwrap_err(),
            "Enter a value for label."
        );
        let count = input("count", DispatchInputKind::Number, false);
        for value in ["two", "NaN", "inf", "1e1000"] {
            assert_eq!(
                input_payload([(&count, value)]).unwrap_err(),
                "Enter a valid number for count."
            );
        }
        let mode = input("mode", DispatchInputKind::Choice(vec!["safe".into()]), true);
        assert_eq!(
            input_payload([(&mode, "unknown")]).unwrap_err(),
            "Choose an option for mode."
        );
    }
}
