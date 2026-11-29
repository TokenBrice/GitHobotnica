use super::repository_runtime::RepositoryRuntimes;
use super::worker_channel::StoreWorkerCommand;
use crate::model::{AppState, RepoId, RepoState};
use gitcomet_core::services::GitRepository;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak, mpsc};

pub(super) struct RepositoryTarget<T> {
    pub(super) root: PathBuf,
    pub(super) repository: Option<T>,
    pub(super) parked: bool,
}

struct Subscriber {
    alive: Weak<AtomicBool>,
    sender: mpsc::Sender<StoreWorkerCommand>,
    repositories: Vec<RegisteredRepository>,
}

struct RegisteredRepository {
    id: RepoId,
    lifetime: u64,
    provisional: bool,
    target: RepositoryTarget<Weak<dyn GitRepository>>,
}

impl RegisteredRepository {
    fn same_member(&self, repo: &RepoState) -> bool {
        self.id == repo.id
            && self.lifetime == repo.lifetime()
            && self.provisional == repo.is_provisional_external_drop_open()
            && self.target.root == repo.spec.workdir
    }

    fn same_backend(&self, repo: &RepoState, repos: &RepositoryRuntimes) -> bool {
        self.target.parked == repo.is_backend_parked()
            && match (&self.target.repository, repos.repository(&repo.id)) {
                (Some(registered), Some(current)) => {
                    std::ptr::addr_eq(registered.as_ptr(), Arc::as_ptr(current))
                }
                (None, None) => true,
                _ => false,
            }
    }
}

static STORES: LazyLock<Mutex<HashMap<u64, Subscriber>>> = LazyLock::new(Mutex::default);

pub(super) fn subscribe(
    id: u64,
    alive: Weak<AtomicBool>,
    sender: mpsc::Sender<StoreWorkerCommand>,
) {
    STORES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(
            id,
            Subscriber {
                alive,
                sender,
                repositories: Vec::new(),
            },
        );
}

pub(super) fn unsubscribe(id: u64) {
    STORES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .remove(&id);
}

fn retain_live(stores: &mut HashMap<u64, Subscriber>) {
    stores.retain(|_, subscriber| {
        subscriber
            .alive
            .upgrade()
            .is_some_and(|alive| alive.load(Ordering::Acquire))
    });
}

pub(super) fn subscribers() -> Vec<(u64, mpsc::Sender<StoreWorkerCommand>)> {
    let mut stores = STORES.lock().unwrap_or_else(|error| error.into_inner());
    retain_live(&mut stores);
    stores
        .iter()
        .map(|(id, subscriber)| (*id, subscriber.sender.clone()))
        .collect()
}

pub(super) fn update_repositories(id: u64, state: &mut AppState, repos: &RepositoryRuntimes) {
    let mut stores = STORES.lock().unwrap_or_else(|error| error.into_inner());
    let Some(subscriber) = stores.get_mut(&id) else {
        return;
    };
    let paired = subscriber.repositories.iter().zip(&state.repos);
    let same_members = subscriber.repositories.len() == state.repos.len()
        && paired.clone().all(|(entry, repo)| entry.same_member(repo));
    if same_members
        && paired
            .clone()
            .all(|(entry, repo)| entry.same_backend(repo, repos))
    {
        return;
    }
    if !same_members {
        state.repository_membership_revision = state.repository_membership_revision.wrapping_add(1);
    }
    subscriber.repositories = state
        .repos
        .iter()
        .map(|repo| RegisteredRepository {
            id: repo.id,
            lifetime: repo.lifetime(),
            provisional: repo.is_provisional_external_drop_open(),
            target: RepositoryTarget {
                root: repo.spec.workdir.clone(),
                repository: repos.repository(&repo.id).map(Arc::downgrade),
                parked: repo.is_backend_parked(),
            },
        })
        .collect();
}

pub(super) fn repository_targets() -> Vec<RepositoryTarget<Arc<dyn GitRepository>>> {
    let mut stores = STORES.lock().unwrap_or_else(|error| error.into_inner());
    retain_live(&mut stores);
    stores
        .values()
        .flat_map(|subscriber| &subscriber.repositories)
        .map(|entry| &entry.target)
        .map(|target| RepositoryTarget {
            root: target.root.clone(),
            repository: target.repository.as_ref().and_then(Weak::upgrade),
            parked: target.parked,
        })
        .collect()
}

#[test]
fn repository_registry_rebuilds_only_when_its_projection_changes() {
    use gitcomet_core::domain::RepoSpec;
    use gitcomet_core::services::GitBackend as _;

    let id = u64::MAX;
    let alive = Arc::new(AtomicBool::new(true));
    let (sender, _receiver) = mpsc::channel();
    subscribe(id, Arc::downgrade(&alive), sender);
    let directory = tempfile::tempdir().unwrap();
    let init = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(directory.path())
        .status()
        .unwrap();
    assert!(init.success());
    let mut state = AppState::default();
    state.repos.push(RepoState::new_opening(
        RepoId(1),
        RepoSpec {
            workdir: directory.path().to_owned(),
        },
    ));
    let mut repos = RepositoryRuntimes::default();
    let allocation = || STORES.lock().unwrap()[&id].repositories.as_ptr().addr();

    update_repositories(id, &mut state, &repos);
    let registered = allocation();
    assert_eq!(state.repository_membership_revision, 1);
    state.notifications_seq += 1;
    update_repositories(id, &mut state, &repos);
    assert_eq!(registered, allocation());

    repos.opened(
        RepoId(1),
        state.repos[0].lifetime_id(),
        gitcomet_git_gix::GixBackend.open(directory.path()).unwrap(),
    );
    update_repositories(id, &mut state, &repos);
    let attached = allocation();
    assert_ne!(registered, attached);

    state.repos[0].set_backend_parked_for_test(true);
    update_repositories(id, &mut state, &repos);
    assert_ne!(attached, allocation());
    assert_eq!(state.repository_membership_revision, 1);
    state.repos.clear();
    update_repositories(id, &mut state, &repos);
    assert_eq!(state.repository_membership_revision, 2);
    unsubscribe(id);
}
