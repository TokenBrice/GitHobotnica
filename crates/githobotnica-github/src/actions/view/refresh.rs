//! Poll the head of the list and rotate through live runs outside that page.

use super::{
    Client, RepoRef, WorkflowRun, WorkflowRunFilter, WorkflowRunsPage, sort_runs, state_of,
};
use std::collections::HashSet;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const TARGET_LIMIT: usize = 3;
const DISPATCH: Duration = Duration::from_secs(4);
const LIVE: Duration = Duration::from_secs(15);
const IDLE: Duration = Duration::from_secs(60);
const RESUME: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct Refresh {
    checked: Option<SystemTime>,
    attempted: Option<SystemTime>,
    failures: u8,
    pub(super) after: Option<u64>,
}

impl Refresh {
    pub(super) fn finished(&mut self, success: bool) {
        self.attempted = Some(SystemTime::now());
        if success {
            self.checked = self.attempted;
            self.failures = 0;
        } else {
            self.failures = self.failures.saturating_add(1);
        }
    }

    pub(super) fn interval(&self, dispatch: bool, live: bool, paused: bool) -> Duration {
        if paused {
            return IDLE;
        }
        if self.failures > 0 {
            return LIVE * (1 << self.failures.min(4));
        }
        if dispatch {
            DISPATCH
        } else if live {
            LIVE
        } else {
            IDLE
        }
    }

    pub(super) fn due_on_resume(&self) -> bool {
        self.attempted
            .and_then(|at| at.elapsed().ok())
            .is_none_or(|elapsed| elapsed >= RESUME)
    }

    pub(super) fn label(&self) -> Option<String> {
        let seconds = self.checked?.duration_since(UNIX_EPOCH).ok()?.as_secs();
        Some(format!(
            "Last checked {:02}:{:02}:{:02} UTC",
            seconds / 3600 % 24,
            seconds / 60 % 60,
            seconds % 60
        ))
    }
}

#[derive(Default)]
pub(super) struct Targets {
    next_page: u32,
    active: Vec<u64>,
    after: Option<u64>,
    // A commit's check suites can include PR merge runs absent from the REST list.
    linked: Vec<WorkflowRun>,
    known_commit_ids: HashSet<u64>,
}

impl Targets {
    pub(super) fn new(
        loaded: Option<&WorkflowRunsPage>,
        detail: Option<u64>,
        after: Option<u64>,
        commit: Option<&str>,
    ) -> Self {
        let Some(loaded) = loaded else {
            return Self::default();
        };
        let mut targets = Self {
            next_page: loaded.next_page,
            after,
            ..Self::default()
        };
        for run in &loaded.runs {
            if Some(run.id) != detail && state_of(run).is_active() {
                targets.active.push(run.id);
            }
            if let Some(sha) = commit {
                targets.known_commit_ids.insert(run.id);
                if !run.head_sha.eq_ignore_ascii_case(sha) {
                    targets.linked.push(run.clone());
                }
            }
        }
        targets
    }

    pub(super) fn update(
        mut self,
        client: &Client,
        repo: &RepoRef,
        filter: &WorkflowRunFilter,
        fresh: &mut WorkflowRunsPage,
        background: bool,
    ) -> Option<u64> {
        let deeper = fresh.has_more && self.next_page > fresh.next_page;
        let check_links = background && filter.head_sha.is_some();
        if !check_links && (!deeper || self.active.is_empty()) {
            return self.after;
        }
        let direct: HashSet<_> = fresh.runs.iter().map(|run| run.id).collect();
        // Reuse linked summaries, including when the check-suites query fails.
        // Newly discovered links share the same budget as deeper live rows.
        let linked: HashSet<_> = self.linked.iter().map(|run| run.id).collect();
        let mut candidates = Vec::new();
        if background && let Some(sha) = filter.head_sha.as_deref() {
            fresh.runs.extend(
                self.linked
                    .into_iter()
                    .filter(|run| !direct.contains(&run.id)),
            );
            if !client.background_paused()
                && !client.cancelled()
                && let Ok(ids) = client.commit_workflow_run_ids(repo, sha)
            {
                candidates.extend(
                    ids.into_iter()
                        .filter(|id| !direct.contains(id) && !self.known_commit_ids.contains(id)),
                );
            }
        }
        candidates.extend(
            self.active.into_iter().filter(|id| {
                !direct.contains(id) && (deeper || (background && linked.contains(id)))
            }),
        );
        candidates.sort_unstable();
        candidates.dedup();
        if let Some(after) = self.after {
            let start = candidates.partition_point(|&id| id <= after);
            candidates.rotate_left(start);
        }
        for id in candidates.into_iter().take(TARGET_LIMIT) {
            if client.cancelled() || client.background_paused() {
                break;
            }
            // Advance on errors too so an inaccessible run cannot starve its neighbours.
            self.after = Some(id);
            if let Ok(run) = client.workflow_run(repo, id)
                && run.id == id
                && (self.known_commit_ids.contains(&id) || matches_filter(&run, filter))
            {
                if let Some(row) = fresh.runs.iter_mut().find(|row| row.id == id) {
                    *row = run;
                } else {
                    fresh.runs.push(run);
                }
            }
        }
        if check_links {
            sort_runs(&mut fresh.runs);
        }
        self.after
    }
}

pub(super) fn matches_filter(run: &WorkflowRun, filter: &WorkflowRunFilter) -> bool {
    filter.workflow_id.is_none_or(|id| run.workflow_id == id)
        && filter
            .event
            .as_ref()
            .is_none_or(|event| run.event == *event)
        && filter
            .status
            .as_ref()
            .is_none_or(|status| run.conclusion.as_ref() == Some(status))
}

// GitHub timestamps have second precision. A terminal result can therefore
// have the same timestamp as an earlier in-progress response.
pub(super) fn at_least_as_new(run: &WorkflowRun, old: &WorkflowRun) -> bool {
    (run.run_attempt, &run.updated_at, !state_of(run).is_active())
        >= (old.run_attempt, &old.updated_at, !state_of(old).is_active())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cadence_follows_activity_and_backs_off_until_success() {
        let mut refresh = Refresh::default();
        assert!(refresh.due_on_resume());
        assert_eq!(refresh.interval(false, false, false), IDLE);
        assert_eq!(refresh.interval(false, true, false), LIVE);
        assert_eq!(refresh.interval(true, true, false), DISPATCH);
        assert_eq!(refresh.interval(true, true, true), IDLE);
        refresh.finished(true);
        assert!(!refresh.due_on_resume());
        let checked = refresh.label().unwrap();
        for _ in 0..10 {
            refresh.finished(false);
        }
        assert_eq!(refresh.label().unwrap(), checked);
        assert_eq!(refresh.interval(false, true, false), LIVE * 16);
        refresh.attempted = Some(SystemTime::now() - RESUME);
        assert!(refresh.due_on_resume());
        refresh.finished(true);
        assert_eq!(refresh.interval(false, true, false), LIVE);
    }

    #[test]
    fn last_check_is_an_absolute_time_even_when_the_list_stops_repainting() {
        let mut refresh = Refresh::default();
        assert_eq!(refresh.label(), None);
        refresh.checked = Some(UNIX_EPOCH + Duration::from_secs(90_061));
        assert_eq!(
            refresh.label().as_deref(),
            Some("Last checked 01:01:01 UTC")
        );
    }
}
