//! History caches annotations by provider revision. Only rows actually
//! requested by the host arm the next one-shot wake for their window.

use super::*;
use gitcomet_core::domain::RemoteBranch;
use gitcomet_extension_api::{ShellEvent, WindowHost};
use gitcomet_state::model::{AppState, RepoId};
use gitcomet_ui_kit::gpui::Task;

const TIP_TTL: Duration = Duration::from_secs(5 * 60);
const MIN_WAKE: Duration = Duration::from_secs(5);

pub(super) struct HistoryWindow {
    pub(super) notifier: HostNotifier,
    pub(super) workdirs: HashSet<PathBuf>,
    pub(super) visible: Option<PathBuf>,
    pub(super) refresh: Option<(Instant, Task<()>)>,
    remotes: Option<Arc<Vec<Remote>>>,
    candidates: Arc<Vec<Source>>,
    branches: Option<Arc<Vec<RemoteBranch>>>,
    tips: HashMap<CommitId, Instant>,
    pub(super) delivery: delivery::Delivery,
}

impl HistoryWindow {
    pub(super) fn new(notifier: HostNotifier) -> Self {
        Self {
            notifier,
            workdirs: HashSet::new(),
            visible: None,
            refresh: None,
            remotes: None,
            candidates: Arc::default(),
            branches: None,
            tips: HashMap::new(),
            delivery: delivery::Delivery::default(),
        }
    }

    pub(super) fn show(&mut self, workdir: &Path) {
        if self.visible.as_deref() != Some(workdir) {
            self.hide();
            self.workdirs.insert(workdir.to_path_buf());
            self.visible = Some(workdir.to_path_buf());
        }
    }

    pub(super) fn hide(&mut self) {
        self.visible = None;
        self.refresh = None;
        self.remotes = None;
        self.candidates = Arc::default();
        self.branches = None;
        self.tips.clear();
        self.delivery = delivery::Delivery::default();
    }

    /// Compare two complete observations of the same remote-tracking ref.
    /// Initial loads, newly discovered branches and local checkouts do not
    /// establish that a tip moved. Neither the actor nor the cause is known.
    fn observe(&mut self, branches: &Arc<Vec<RemoteBranch>>, now: Instant) -> bool {
        if self
            .branches
            .as_ref()
            .is_some_and(|old| Arc::ptr_eq(old, branches))
        {
            return false;
        }
        let Some(old) = self.branches.replace(branches.clone()) else {
            return false;
        };
        let previous: HashMap<_, _> = old
            .iter()
            .map(|branch| ((&branch.remote, &branch.name), &branch.target))
            .collect();
        let mut tips = HashMap::new();
        for branch in branches.iter() {
            if !self
                .candidates
                .iter()
                .any(|source| source.remote == branch.remote)
            {
                continue;
            }
            let Some(target) = previous.get(&(&branch.remote, &branch.name)) else {
                continue;
            };
            if *target != &branch.target {
                tips.insert(branch.target.clone(), now + TIP_TTL);
            } else if let Some(&until) = self.tips.get(&branch.target).filter(|&&at| at > now) {
                tips.entry(branch.target.clone()).or_insert(until);
            }
        }
        let changed = self.tips != tips;
        self.tips = tips;
        changed
    }

    pub(super) fn tip_until(&self, id: &CommitId, now: Instant) -> Option<Instant> {
        self.tips.get(id).copied().filter(|at| *at > now)
    }
}

pub(super) fn candidates(app: &AppState, repo_id: RepoId) -> Vec<Source> {
    let mut seen = HashSet::new();
    github_remotes(app, repo_id)
        .into_iter()
        .filter(|remote| seen.insert(remote.repo.clone()))
        .map(|remote| Source {
            remote: remote.remote,
            repo: remote.repo,
        })
        .collect()
}

impl State {
    pub(super) fn visible(&self, workdir: &Path) -> bool {
        self.notifiers
            .values()
            .any(|window| window.visible.as_deref() == Some(workdir))
    }

    pub(super) fn current(&self, workdir: &Path, candidates: &Arc<Vec<Source>>) -> bool {
        self.visible(workdir)
            && self
                .repos
                .peek(workdir)
                .is_some_and(|cached| Arc::ptr_eq(&cached.candidates, candidates))
    }

    pub(super) fn can_query(&self, window: WindowId, workdir: &Path, client: &Client) -> bool {
        let sources = &self.notifiers[&window].candidates;
        sources.iter().any(|source| client.supports(&source.repo))
            && self
                .repos
                .peek(workdir)
                .is_some_and(|cached| cached.candidates == *sources)
    }

    fn set_candidates(&mut self, workdir: &Path, candidates: Arc<Vec<Source>>) -> bool {
        if self
            .repos
            .get(workdir)
            .is_some_and(|cached| cached.candidates == candidates)
        {
            return false;
        }
        // Includes reusing a remote name for a different repository. A new
        // Arc also invalidates in-flight requests, even across A -> B -> A.
        forget_workdir(&mut self.pulls, workdir);
        forget_workdir(&mut self.pull_queue, workdir);
        if self.repos.contains(workdir) {
            self.forget_missing_avatars();
        }
        self.repos.put(workdir.to_path_buf(), Repos { candidates });
        true
    }

    pub(super) fn sync_repo(
        &mut self,
        window_id: WindowId,
        workdir: &Path,
        app: &AppState,
        repo_id: RepoId,
        now: Instant,
    ) -> bool {
        let Some(repo) = app.repos.iter().find(|repo| repo.id == repo_id) else {
            return false;
        };
        let Some(remotes) = repo.remotes.ready() else {
            return false;
        };
        let Some(window) = self.notifiers.get_mut(&window_id) else {
            return false;
        };
        if window.visible.as_deref() != Some(workdir) {
            return false;
        }
        let mut update = None;
        if window
            .remotes
            .as_ref()
            .is_none_or(|old| !Arc::ptr_eq(old, remotes))
            || !self.repos.contains(workdir)
        {
            let sources = Arc::new(candidates(app, repo_id));
            if sources != window.candidates {
                window.branches = None;
                window.tips.clear();
            }
            window.remotes = Some(remotes.clone());
            window.candidates = sources.clone();
            update = Some(sources);
        }
        let delivery_changed = window.delivery.update(repo);
        let tips_changed = !window.candidates.is_empty()
            && repo
                .remote_branches
                .ready()
                .is_some_and(|branches| window.observe(branches, now));
        delivery_changed
            | tips_changed
            | update.is_some_and(|sources| self.set_candidates(workdir, sources))
    }
}

impl CommitDetails {
    pub(super) fn schedule(
        &self,
        id: WindowId,
        window: &mut HistoryWindow,
        at: Instant,
        executor: &BackgroundExecutor,
    ) {
        if window.refresh.as_ref().is_some_and(|(next, _)| *next <= at) {
            return;
        }
        let timer = executor.timer(at.saturating_duration_since(Instant::now()).max(MIN_WAKE));
        let state = Arc::downgrade(&self.state);
        let signal = self.signal.clone();
        let task = executor.spawn(async move {
            timer.await;
            let Some(state) = state.upgrade() else { return };
            let notifier = {
                let mut state = state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let Some(window) = state.notifiers.get_mut(&id) else {
                    return;
                };
                if window.refresh.as_ref().is_none_or(|(next, _)| *next != at) {
                    return;
                }
                window.refresh = None;
                signal.bump();
                window.notifier.clone()
            };
            notifier.notify(Slot::History);
        });
        window.refresh = Some((at, task));
    }

    fn hide(&self, id: WindowId) {
        let mut state = self.lock();
        if let Some(window) = state.notifiers.get_mut(&id)
            && let Some(workdir) = window.visible.take()
        {
            window.hide();
            state.evict(&workdir);
            // Re-entering History must visit the annotator even on a cache hit.
            self.signal.bump();
        }
    }
}

/// Called by the window extension before its normal lifecycle handling.
pub(crate) fn history_event(event: &ShellEvent, host: &WindowHost, cx: &App) {
    let Some(details) = DETAILS.get() else { return };
    match event {
        ShellEvent::ActiveRepositoryChanged(_) | ShellEvent::MainViewChanged => {
            details.hide(host.id());
        }
        ShellEvent::StateChanged => {
            let Ok(app) = host.state(cx) else { return };
            let Some(repo) = app
                .repos
                .iter()
                .find(|repo| Some(repo.id) == app.active_repo)
            else {
                return;
            };
            let changed = details.lock().sync_repo(
                host.id(),
                &repo.spec.workdir,
                &app,
                repo.id,
                Instant::now(),
            );
            if changed {
                details.redraw();
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sources(owner: &str) -> Arc<Vec<Source>> {
        Arc::new(vec![Source {
            remote: "origin".into(),
            repo: RepoRef::new(owner, "repo"),
        }])
    }

    #[test]
    fn changing_remote_candidates_invalidates_settled_and_in_flight_results() {
        let mut state = State::default();
        let path = Path::new("repo");
        let key = (path.to_path_buf(), "sha".to_string());
        let mut window = HistoryWindow::new(HostNotifier::new(|| {}));
        window.show(path);
        state.notifiers.insert(WindowId::from(1), window);
        let original = sources("first");
        assert!(state.set_candidates(path, original.clone()));
        state.pulls.put(
            key.clone(),
            PullLookup::found(CommitMarks::default(), Instant::now()),
        );
        state.pull_queue.put(key.clone(), ());
        assert!(!state.set_candidates(path, sources("first")));
        assert!(state.current(path, &original));
        assert!(state.pulls.contains(&key));
        assert!(state.set_candidates(path, sources("second")));
        assert!(state.pulls.is_empty());
        assert!(state.pull_queue.is_empty());
        assert!(!state.current(path, &original));
        assert!(state.set_candidates(path, sources("first")));
        assert!(!state.current(path, &original));
        assert!(state.set_candidates(path, Arc::default()));
        assert!(!state.current(path, &original));
    }

    #[test]
    fn only_an_observed_move_of_a_known_remote_branch_marks_a_tip() {
        let mut window = HistoryWindow::new(HostNotifier::new(|| {}));
        window.candidates = sources("owner");
        let branch = |remote: &str, name: &str, target: &str| RemoteBranch {
            remote: remote.into(),
            name: name.into(),
            target: CommitId(target.into()),
        };
        let now = Instant::now();
        assert!(!window.observe(
            &Arc::new(vec![
                branch("origin", "main", "a"),
                branch("local", "main", "a")
            ]),
            now
        ));
        assert!(!window.observe(
            &Arc::new(vec![
                branch("origin", "main", "a"),
                branch("origin", "new", "b"),
                branch("local", "main", "c")
            ]),
            now
        ));
        let moved = Arc::new(vec![branch("origin", "main", "d")]);
        assert!(window.observe(&moved, now));
        let tip = &moved[0].target;
        assert_eq!(window.tip_until(tip, now), Some(now + TIP_TTL));
        assert!(!window.observe(&Arc::new(moved.as_ref().clone()), now + MIN_WAKE));
        assert_eq!(window.tip_until(tip, now + TIP_TTL), None);
        assert!(window.observe(&Arc::default(), now + TIP_TTL));
        assert!(window.tips.is_empty());
    }

    #[gpui::test]
    fn refresh_is_coalesced_one_shot_and_cancelled_on_hide_or_close(cx: &mut gpui::TestAppContext) {
        let details = CommitDetails::with_preferences(None);
        let id = WindowId::from(1);
        let notifier = HostNotifier::new(|| {});
        let workdir = Path::new("repo");
        let executor = cx.executor();
        let arm = || {
            let mut state = details.lock();
            let window = state
                .notifiers
                .entry(id)
                .or_insert_with(|| HistoryWindow::new(notifier.clone()));
            window.show(workdir);
            let now = Instant::now();
            for ttl in [MISS_TTL, PENDING_TTL, PULL_TTL] {
                details.schedule(id, window, now + ttl, &executor);
            }
            assert_eq!(window.refresh.as_ref().unwrap().0, now + PENDING_TTL);
        };
        let advance = |by| {
            executor.run_until_parked();
            executor.advance_clock(by);
            executor.run_until_parked();
        };
        arm();
        advance(PENDING_TTL + MIN_WAKE);
        assert_eq!(details.signal.revision(), 1);
        assert_eq!(notifier.take_pending(), Slot::History.mask());
        advance(MISS_TTL * 2);
        assert_eq!(details.signal.revision(), 1);
        arm();
        details
            .lock()
            .pull_queue
            .put((workdir.to_path_buf(), "sha".into()), ());
        details.hide(id);
        let revision = details.signal.revision();
        assert!(details.lock().pull_queue.is_empty());
        advance(MISS_TTL * 2);
        assert_eq!(details.signal.revision(), revision);
        arm();
        details.close_window(id);
        advance(MISS_TTL * 2);
        assert_eq!(details.signal.revision(), revision);
        assert_eq!(notifier.take_pending(), 0);
    }
}
