//! Register parents before enumerating children; each stable setup walks once.
use super::native_watcher::WatchMode;
use super::*;
use std::collections::VecDeque;

/// Actual planner work, retained across setup retries for operation deltas.
#[cfg(test)]
#[derive(Clone, Copy, Default, Debug, Eq, PartialEq)]
pub(super) struct DiscoveryWork {
    pub metadata_visits: usize,
    pub metadata_reads: usize,
    pub worktree_visits: usize,
    pub worktree_reads: usize,
}

#[derive(Default, Debug)]
pub(super) struct WatchPlan {
    #[cfg(test)]
    pub discovery_work: DiscoveryWork,
    pub dirs: FxHashSet<PathBuf>,
    pub worktree_dirs: FxHashSet<PathBuf>,
    pub boundaries: Vec<PathBuf>,
    pub skipped: Option<usize>,
    pub git_dir_limit: Option<usize>,
    pub failures: usize,
    pub first_failure: Option<(WatchFailureCause, notify::Error)>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum WatchFailureCause {
    DirectoryAccess,
    NativeLimit,
    Registration,
}

impl WatchFailureCause {
    pub fn registration(error: &notify::Error) -> Self {
        match &error.kind {
            notify::ErrorKind::MaxFilesWatch => Self::NativeLimit,
            notify::ErrorKind::Io(error) => {
                if cfg!(target_os = "linux")
                    && (error.kind() == std::io::ErrorKind::StorageFull
                        || error.raw_os_error().is_some_and(|code| {
                            gitcomet_core::error::Error::from(std::io::Error::from_raw_os_error(
                                code,
                            ))
                            .is_file_descriptor_exhaustion()
                        }))
                {
                    Self::NativeLimit
                } else if error.kind() == std::io::ErrorKind::PermissionDenied {
                    Self::DirectoryAccess
                } else {
                    Self::Registration
                }
            }
            _ => Self::Registration,
        }
    }
}

impl WatchPlan {
    pub fn record_failure(&mut self, cause: WatchFailureCause, error: notify::Error) {
        self.failures += 1;
        self.first_failure.get_or_insert((cause, error));
    }

    fn record_directory_error(&mut self, path: &Path, error: std::io::Error) {
        self.record_failure(
            WatchFailureCause::DirectoryAccess,
            notify::Error::io(error).add_path(path.to_path_buf()),
        );
    }

    #[cfg(test)]
    pub fn walk(
        &mut self,
        starts: impl IntoIterator<Item = PathBuf>,
        worktree: bool,
        policy: &PolicySnapshot,
        rules: &mut IgnoreRules,
        inputs: &mut WatchInputs,
        limit: usize,
        visit: impl FnMut(&Path) -> notify::Result<()>,
    ) {
        self.walk_while(
            starts,
            worktree,
            policy,
            rules,
            inputs,
            limit,
            visit,
            || true,
        );
    }

    pub fn walk_while(
        &mut self,
        starts: impl IntoIterator<Item = PathBuf>,
        worktree: bool,
        policy: &PolicySnapshot,
        rules: &mut IgnoreRules,
        inputs: &mut WatchInputs,
        limit: usize,
        mut visit: impl FnMut(&Path) -> notify::Result<()>,
        keep_going: impl Fn() -> bool,
    ) -> bool {
        let mut pending: VecDeque<_> = starts.into_iter().collect();
        let mut visited = FxHashSet::default();
        while let Some(dir) = pending.pop_front() {
            if !keep_going() {
                return false;
            }
            if !visited.insert(dir.clone()) || self.dirs.contains(&dir) {
                continue;
            }
            let class = policy.classify(&dir);
            if matches!(class, PathClass::Cache) {
                continue;
            }
            if worktree && dir != policy.workdir {
                if matches!(class, PathClass::Git { .. } | PathClass::ControlEntry)
                    || dir.file_name().is_some_and(|name| name == ".git")
                {
                    continue;
                }
                if rules.failed && rules.matcher.is_none()
                    || dir
                        .strip_prefix(&policy.workdir)
                        .is_ok_and(|relative| rules.is_ignored_rel(relative, Some(true)))
                {
                    self.boundaries.push(dir);
                    continue;
                }
            }
            let count = if worktree {
                self.worktree_dirs.len()
            } else {
                self.dirs.len() - self.worktree_dirs.len()
            };
            if count >= limit {
                if worktree {
                    self.skipped = Some(count + 1);
                } else {
                    self.git_dir_limit = Some(limit);
                }
                break;
            }
            // This ordering closes the creation gap: an earlier child is found
            // below; a later one generates an event from the registered parent.
            #[cfg(test)]
            if worktree {
                self.discovery_work.worktree_visits += 1;
            } else {
                self.discovery_work.metadata_visits += 1;
            }
            if let Err(error) = visit(&dir) {
                self.record_failure(
                    WatchFailureCause::registration(&error),
                    error.add_path(dir.clone()),
                );
            }
            self.dirs.insert(dir.clone());
            if worktree {
                self.worktree_dirs.insert(dir.clone());
            }
            if !keep_going() {
                return false;
            }
            #[cfg(test)]
            if worktree {
                self.discovery_work.worktree_reads += 1;
            } else {
                self.discovery_work.metadata_reads += 1;
            }
            match fs::read_dir(&dir) {
                Ok(entries) => {
                    let mut children = Vec::new();
                    for entry in entries {
                        if !keep_going() {
                            return false;
                        }
                        match entry {
                            Ok(entry) => {
                                if worktree && entry.file_name() == ".gitignore" {
                                    inputs.add_inputs(vec![entry.path()]);
                                }
                                match entry.file_type() {
                                    Ok(kind) if kind.is_dir() => children.push(entry.path()),
                                    Ok(_) => {}
                                    Err(error) => self.record_directory_error(&entry.path(), error),
                                }
                            }
                            Err(error) => self.record_directory_error(&dir, error),
                        }
                    }
                    children.sort(); // Stable BFS boundaries for native exclusion priority.
                    pending.extend(children);
                }
                Err(error) => self.record_directory_error(&dir, error),
            }
        }
        keep_going()
    }

    pub fn outcome(
        &self,
        rules: &IgnoreRules,
        inputs: &WatchInputs,
        mode: WatchMode,
    ) -> WatchSetupOutcome {
        if rules.failed {
            WatchSetupOutcome::PolicyFailed
        } else if let Some((cause, _)) = &self.first_failure
            && let Some(outcome) = WatchSetupOutcome::diagnosed_failure(*cause)
        {
            outcome
        } else if mode == WatchMode::Shallow
            && let Some(dir_count) = self.skipped
        {
            WatchSetupOutcome::WorktreeSubdirsSkipped { dir_count }
        } else if mode == WatchMode::Shallow
            && let Some(limit) = self.git_dir_limit
        {
            WatchSetupOutcome::MetadataBudgetReached { limit }
        } else {
            // Recursive root watches cover directories beyond the discovery
            // budget. Only per-directory watches lose coverage at that limit.
            WatchSetupOutcome::Watching {
                failed_dirs: self.failures + usize::from(inputs.info.discovery_incomplete),
            }
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn native_exclusions(
    root: &Path,
    policy: &PolicySnapshot,
    boundaries: &[PathBuf],
) -> Vec<PathBuf> {
    let mut caches: Vec<_> = policy
        .cache_roots
        .iter()
        .filter(|path| path.as_path() != root && path.starts_with(root))
        .cloned()
        .collect();
    caches.sort_by_key(|path| (path.components().count(), path.clone()));
    let mut exclusions: Vec<PathBuf> = Vec::new();
    for path in caches.into_iter().chain(boundaries.iter().cloned()) {
        if path == root
            || !path.starts_with(root)
            || exclusions.iter().any(|parent| path.starts_with(parent))
            // A nested Git root may share the worktree's only native stream.
            || policy.git_roots.iter().any(|git| git.starts_with(&path))
        {
            continue;
        }
        // FSEvents exclusions are directories. A missing cache root is still a
        // valid boundary, but index.lock is a file and must only be filtered.
        if path.file_name().is_some_and(|name| name == "index.lock") {
            continue;
        }
        if exclusions.len() == 8 {
            break;
        }
        exclusions.push(path);
    }
    exclusions
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_exclusions_prefer_caches_then_shallowest_boundaries() {
        let root = std::env::temp_dir().join("exclusions");
        let mut policy = PolicySnapshot::default();
        policy.workdir = root.clone();
        policy.cache_roots.extend([
            root.join(".git/objects"),
            root.join(".git/lfs"),
            root.join(".git/index.lock"),
        ]);
        let mut boundaries = vec![root.join("vendor"), root.join("vendor/nested")];
        boundaries.extend((0..20).map(|index| root.join(format!("ignored-{index}"))));
        let paths = native_exclusions(&root, &policy, &boundaries);
        assert_eq!(paths.len(), 8);
        assert!(paths[..2].contains(&root.join(".git/objects")));
        assert!(paths[..2].contains(&root.join(".git/lfs")));
        assert_eq!(paths[2], root.join("vendor"));
        assert!(!paths.contains(&root.join("vendor/nested")));
    }
}
