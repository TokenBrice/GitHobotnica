//! One activity monitor per window. It starts only when Activity is opened.
//! All local reads use the Git pool. Remote reads are batched by repository.
mod local;
mod navigation;
mod remote;
mod view;

use crate::api::{CheckOutcome, RepoRef};
use crate::github::{CancellableTask, GitHub, IoPool, github, spawn_work_cancellable};
use crate::hobotnica::Handoffs;
use crate::remotes::github_remotes;
use crate::util::auth_session;
use gitcomet_extension_api::{
    RepositoryHandle, RepositoryViewContext, ShellEvent, StateSubscription, WindowHost,
};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    App, Context, Entity, FocusHandle, Global, Subscription, Task, UniformListScrollHandle,
    WeakEntity, Window, WindowId,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Windows(HashMap<WindowId, WindowState>);
impl Global for Windows {}

#[derive(Default)]
struct WindowState {
    pending: Option<(RepositoryHandle, navigation::Destination)>,
    monitor: Option<WeakEntity<Activity>>,
}

pub(super) fn event(host: &WindowHost, event: &ShellEvent, cx: &mut App) {
    match event {
        ShellEvent::StateChanged => {
            navigation::resume(host, cx);
            return;
        }
        ShellEvent::WindowClosed => {
            cx.default_global::<Windows>().0.remove(&host.id());
            return;
        }
        ShellEvent::RepositoryOpened(_)
        | ShellEvent::RepositoryHandoff(_, _)
        | ShellEvent::ActiveRepositoryChanged(Some(_)) => {}
        ShellEvent::RepositoryClosed(repo) => {
            if let Some(state) = cx.default_global::<Windows>().0.get_mut(&host.id())
                && state.pending.as_ref().is_some_and(|(h, _)| h == repo)
            {
                state.pending = None;
            }
        }
        ShellEvent::MainViewChanged | ShellEvent::ActiveRepositoryChanged(None) => {}
        _ => return,
    }
    if let ShellEvent::ActiveRepositoryChanged(active) = event {
        navigation::activated(host, active.as_ref(), cx);
    }
    if let Some(board) = monitor(host.id(), cx) {
        board.update(cx, |board, cx| {
            if matches!(
                event,
                ShellEvent::MainViewChanged | ShellEvent::ActiveRepositoryChanged(_)
            ) {
                board.visible = false;
                if !board.watch {
                    board.stop();
                }
            } else {
                board.changed(cx);
            }
        });
    }
}

fn monitor(id: WindowId, cx: &App) -> Option<Entity<Activity>> {
    cx.try_global::<Windows>()?
        .0
        .get(&id)?
        .monitor
        .as_ref()?
        .upgrade()
}

pub(super) fn show(host: &WindowHost, repository: &RepositoryHandle, cx: &mut App) {
    let id = crate::extension_id()
        .contribution("activity")
        .expect("valid view id");
    let _ = host.navigate(
        repository,
        gitcomet_extension_api::ViewTarget::Extension(id),
        cx,
    );
}

pub(super) fn open(
    context: RepositoryViewContext,
    window: &mut Window,
    cx: &mut App,
) -> Entity<Activity> {
    let id = context.window.id();
    if let Some(existing) = monitor(id, cx) {
        return existing;
    }
    let board = cx.new(|cx| Activity::new(context.window, window, cx));
    cx.default_global::<Windows>()
        .0
        .entry(id)
        .or_default()
        .monitor = Some(board.downgrade());
    board
}

pub(super) use view::Bar;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Target(RepoRef, String);

struct Row {
    handle: RepositoryHandle,
    tip: local::Tip,
    target: Option<Target>,
    thread: Option<String>,
}

impl Row {
    fn new(handle: RepositoryHandle, tip: local::Tip, cx: &App) -> Self {
        let target = tip
            .remote
            .as_ref()
            .map(|(r, b)| Target(r.repo.clone(), b.clone()));
        let thread = cx
            .try_global::<Handoffs>()
            .and_then(|all| all.0.get(&handle))
            .filter(|h| h.branch.as_deref() == Some(&tip.branch))
            .and_then(|h| h.thread_id.clone());
        Self {
            handle,
            tip,
            target,
            thread,
        }
    }
}

#[derive(Default)]
struct Reading {
    last: Option<Instant>,
    snapshot: Option<remote::Snapshot>,
    error: Option<String>,
}

impl Reading {
    fn needed(&self, now: Instant, active: bool) -> bool {
        let seconds = if !active {
            120
        } else if self.error.is_some() {
            90
        } else if self
            .snapshot
            .as_ref()
            .is_some_and(|s| s.checks == Some(CheckOutcome::Pending))
        {
            20
        } else {
            60
        };
        self.last
            .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(seconds))
    }

    fn checks(&self) -> Option<CheckOutcome> {
        self.error
            .is_none()
            .then(|| self.snapshot.as_ref()?.checks)
            .flatten()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Filter {
    #[default]
    All,
    Failed,
    Running,
    Changed,
    Different,
}

type RowId = (RepositoryHandle, String);
#[derive(Default)]
struct Seen {
    local: HashMap<RowId, String>,
    remote: HashMap<Target, Option<String>>,
    changed: HashSet<RowId>,
    initialized: bool,
}

impl Seen {
    fn observe(&mut self, rows: &[Row], readings: &HashMap<Target, Reading>) {
        let mut current = HashSet::new();
        for row in rows {
            let key = (row.handle.clone(), row.tip.branch.clone());
            current.insert(key.clone());
            let before = self.local.insert(key.clone(), row.tip.oid.clone());
            if self.initialized && before.as_ref() != Some(&row.tip.oid) {
                self.changed.insert(key.clone());
            }
            if let Some(target) = &row.target
                && let Some(reading) = readings.get(target)
                && reading.last.is_some()
                && reading.error.is_none()
            {
                let head = reading.snapshot.as_ref().map(|s| s.oid.clone());
                if self
                    .remote
                    .insert(target.clone(), head.clone())
                    .is_some_and(|old| old != head)
                {
                    self.changed.insert(key);
                }
            }
        }
        self.initialized |= !rows.is_empty();
        self.local.retain(|key, _| current.contains(key));
        self.changed.retain(|key| current.contains(key));
        self.remote.retain(|key, _| readings.contains_key(key));
    }
}

struct Batch {
    repo: RepoRef,
    branches: Vec<String>,
}

pub(super) struct Activity {
    host: WindowHost,
    github: Entity<GitHub>,
    session: Option<u64>,
    active: bool,
    visible: bool,
    watch: bool,
    filter: Filter,
    rows: Vec<Row>,
    filtered: Vec<usize>,
    seen: Seen,
    readings: HashMap<Target, Reading>,
    warnings: Vec<String>,
    limited: bool,
    last_local: Option<Instant>,
    focus: FocusHandle,
    scroll: UniformListScrollHandle,
    scan: Option<Task<()>>,
    read: Option<CancellableTask>,
    batches: VecDeque<Batch>,
    timer: Option<Task<()>>,
    dirty: bool,
    _state: Option<StateSubscription>,
    _account: Subscription,
    _activation: Subscription,
}

impl Activity {
    fn new(host: WindowHost, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let github = github(cx);
        let session = auth_session(github.read(cx));
        let account = cx.observe(&github, |this, github, cx| {
            let session = auth_session(github.read(cx));
            if this.session != session {
                this.stop();
                this.session = session;
                this.readings.clear();
                this.seen = Seen::default();
                this.refilter();
                this.refresh(true, cx);
            }
            cx.notify();
        });
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            this.active = window.is_window_active();
            if this.active
                && this
                    .last_local
                    .is_none_or(|t| t.elapsed() >= Duration::from_secs(5))
            {
                this.refresh(true, cx);
            }
        });
        let weak = cx.weak_entity();
        let state = host
            .observe_selected(
                |state| {
                    state
                        .repos
                        .iter()
                        .map(|r| {
                            (
                                r.id,
                                r.lifetime(),
                                r.branches_rev,
                                r.remotes_rev,
                                r.remote_branches_rev,
                                r.worktrees_rev,
                                r.head_commit.clone(),
                            )
                        })
                        .collect::<Vec<_>>()
                },
                move |_, _, cx| {
                    let _ = weak.update(cx, |this, cx| this.changed(cx));
                },
                cx,
            )
            .ok();
        Self {
            host,
            github,
            session,
            active: window.is_window_active(),
            visible: false,
            watch: false,
            filter: Filter::All,
            rows: vec![],
            filtered: vec![],
            seen: Seen::default(),
            readings: HashMap::new(),
            warnings: vec![],
            limited: false,
            last_local: None,
            focus: cx.focus_handle(),
            scroll: UniformListScrollHandle::new(),
            scan: None,
            read: None,
            batches: VecDeque::new(),
            timer: None,
            dirty: false,
            _state: state,
            _account: account,
            _activation: activation,
        }
    }

    fn busy(&self) -> bool {
        self.scan.is_some() || self.read.is_some()
    }

    fn stop(&mut self) {
        self.timer = None;
        self.scan = None;
        self.read = None;
        self.batches.clear();
        self.dirty = false;
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        if !self.visible && !self.watch {
            return;
        }
        if self.busy() {
            self.dirty = true;
        } else {
            self.schedule(1, cx);
        }
    }

    fn schedule(&mut self, seconds: u64, cx: &mut Context<Self>) {
        self.timer = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(seconds))
                .await;
            let _ = this.update(cx, |this, cx| this.refresh(false, cx));
        }));
    }

    fn refresh(&mut self, force: bool, cx: &mut Context<Self>) {
        if (!self.visible && !self.watch) || self.busy() {
            return;
        }
        self.timer = None;
        let Ok(state) = self.host.state(cx) else {
            return;
        };
        let Ok(handles) = self.host.open_repositories(cx) else {
            return;
        };
        let mut seen = HashSet::new();
        let mut inputs = Vec::new();
        for handle in &handles {
            let Some(repo) = state
                .repos
                .iter()
                .find(|r| r.id == handle.repo_id() && r.lifetime() == handle.lifetime())
            else {
                continue;
            };
            let key = repo
                .common_dir
                .as_deref()
                .unwrap_or(handle.workdir())
                .to_owned();
            if !seen.insert(key) {
                continue;
            }
            inputs.push((handle.clone(), github_remotes(&state, repo.id)));
        }
        self.scan = Some(cx.spawn(async move |this, cx| {
            let mut results = Vec::new();
            for (handle, remotes) in inputs {
                let path = handle.workdir().to_owned();
                let result = IoPool::Git
                    .run(cx.background_executor(), move || {
                        local::read(&path, &remotes)
                    })
                    .await;
                results.push((handle, result));
            }
            let _ = this.update(cx, |this, cx| {
                this.scan = None;
                let mut rows = Vec::new();
                this.warnings.clear();
                this.limited = false;
                for (handle, result) in results {
                    if this.host.check(&handle, cx).is_err() {
                        continue;
                    }
                    match result {
                        Ok((tips, limited)) => {
                            this.limited |= limited;
                            for tip in tips {
                                let owner = handles
                                    .iter()
                                    .find(|h| {
                                        Some(h.workdir()) == tip.checkout.as_deref()
                                            && this.host.check(h, cx).is_ok()
                                    })
                                    .unwrap_or(&handle);
                                rows.push(Row::new(owner.clone(), tip, cx));
                            }
                        }
                        Err(error) => this
                            .warnings
                            .push(format!("{} · {error}", handle.workdir().display())),
                    }
                }
                rows.sort_by_key(|r| std::cmp::Reverse(r.tip.timestamp));
                this.rows = rows;
                this.last_local = Some(Instant::now());
                this.queue(force, cx);
                this.finish_update(cx);
                this.next_batch(cx);
            });
        }));
        cx.notify();
    }

    fn queue(&mut self, force: bool, cx: &App) {
        let now = Instant::now();
        let client = self.github.read(cx).client();
        let mut keys = HashSet::new();
        for row in &self.rows {
            let Some(target) = &row.target else {
                continue;
            };
            if !keys.insert(target.clone()) {
                continue;
            }
            let Some(client) = &client else {
                continue;
            };
            if !client.supports(&target.0) {
                continue;
            }
            let changed = self
                .seen
                .local
                .get(&(row.handle.clone(), row.tip.branch.clone()))
                .is_some_and(|oid| oid != &row.tip.oid);
            let entry = self.readings.entry(target.clone()).or_default();
            if !force && !changed && !entry.needed(now, self.active && self.visible) {
                continue;
            }
            if let Some(batch) = self
                .batches
                .iter_mut()
                .find(|batch| batch.repo == target.0 && batch.branches.len() < local::LIMIT)
            {
                batch.branches.push(target.1.clone());
            } else {
                self.batches.push_back(Batch {
                    repo: target.0.clone(),
                    branches: vec![target.1.clone()],
                });
            }
        }
        self.readings.retain(|k, _| keys.contains(k));
    }

    fn next_batch(&mut self, cx: &mut Context<Self>) {
        if let Some(client) = self.github.read(cx).client()
            && !client.background_paused()
            && let Some(Batch { repo, branches }) = self.batches.pop_front()
        {
            let session = client.session();
            let request = repo.clone();
            let names = branches.clone();
            self.read = Some(spawn_work_cancellable(
                cx,
                move |cancel| remote::fetch(&client.with_cancel(cancel), &request, &names),
                move |this, mut result, cx| {
                    this.read = None;
                    if auth_session(this.github.read(cx)) != Some(session) {
                        return;
                    }
                    let mut alerts = Vec::new();
                    for branch in branches {
                        let target = Target(repo.clone(), branch);
                        let Some(reading) = this.readings.get_mut(&target) else {
                            continue;
                        };
                        reading.last = Some(Instant::now());
                        match &mut result {
                            Ok(map) => {
                                let next = map.remove(&target.1);
                                if let Some(message) =
                                    transition(&target, reading.snapshot.as_ref(), next.as_ref())
                                {
                                    alerts.push((
                                        next.as_ref().and_then(|s| s.checks)
                                            == Some(CheckOutcome::Failed),
                                        message,
                                    ));
                                }
                                reading.snapshot = next;
                                reading.error = None;
                            }
                            Err(err) => reading.error = Some(err.to_string()),
                        }
                    }
                    alerts.sort_by_key(|(failed, _)| !*failed);
                    if let Some((failed, first)) = alerts.first() {
                        let label = if alerts.len() == 1 {
                            first.clone()
                        } else {
                            format!("{first} · {} more updates", alerts.len() - 1)
                        };
                        let kind = if *failed {
                            gitcomet_extension_api::NotificationKind::Error
                        } else {
                            gitcomet_extension_api::NotificationKind::Success
                        };
                        let _ = this.host.toast(kind, label, Vec::new(), cx);
                    }
                    this.finish_update(cx);
                    this.next_batch(cx);
                },
            ));
        } else {
            self.batches.clear();
            let seconds = if std::mem::take(&mut self.dirty) {
                1
            } else if self.visible && self.active {
                20
            } else {
                120
            };
            self.schedule(seconds, cx);
        }
        cx.notify();
    }

    fn finish_update(&mut self, cx: &mut Context<Self>) {
        self.seen.observe(&self.rows, &self.readings);
        self.refilter();
        cx.notify();
    }

    fn reading(&self, row: &Row) -> Option<&Reading> {
        self.readings.get(row.target.as_ref()?)
    }

    fn is_new(&self, row: &Row) -> bool {
        self.seen
            .changed
            .contains(&(row.handle.clone(), row.tip.branch.clone()))
    }

    fn matches(&self, row: &Row, filter: Filter) -> bool {
        let data = self.reading(row);
        match filter {
            Filter::All => true,
            Filter::Changed => self.is_new(row),
            Filter::Failed => data.and_then(Reading::checks) == Some(CheckOutcome::Failed),
            Filter::Running => data.and_then(Reading::checks) == Some(CheckOutcome::Pending),
            Filter::Different => data.is_some_and(|r| {
                r.last.is_some()
                    && r.error.is_none()
                    && r.snapshot.as_ref().is_none_or(|s| s.oid != row.tip.oid)
            }),
        }
    }

    fn refilter(&mut self) {
        self.filtered = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(i, r)| self.matches(r, self.filter).then_some(i))
            .collect();
    }
}

fn transition(
    target: &Target,
    old: Option<&remote::Snapshot>,
    new: Option<&remote::Snapshot>,
) -> Option<String> {
    let (old, new) = (old?, new?);
    if old.oid == new.oid && old.checks == new.checks {
        return None;
    }
    let outcome = match new.checks {
        Some(CheckOutcome::Failed) => "Checks failed",
        Some(CheckOutcome::Passed)
            if old.oid == new.oid
                && matches!(
                    old.checks,
                    Some(CheckOutcome::Pending | CheckOutcome::Failed)
                ) =>
        {
            "Checks passed"
        }
        _ => return None,
    };
    Some(format!("{outcome} · {} / {}", target.0.slug(), target.1))
}

#[cfg(test)]
mod tests;

pub(super) fn thread_url(id: &str) -> Option<String> {
    if id.starts_with('-')
        || id.trim().is_empty()
        || id.chars().count() > 512
        || id.chars().any(char::is_control)
        || matches!(id, "." | "..")
    {
        return None;
    }
    let mut url = url::Url::parse("hobotnica://thread").ok()?;
    url.path_segments_mut().ok()?.push(id);
    Some(url.into())
}
