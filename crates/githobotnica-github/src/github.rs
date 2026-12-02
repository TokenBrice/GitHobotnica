//! The signed-in GitHub account, shared by every window, and a helper for
//! running blocking API calls off the UI thread.

use crate::api::Client;
use crate::auth::{self, SecretToken, Token, TokenSource};
use gitcomet_core::identity::WindowKind;
use gitcomet_extension_api::{HostError, RepositoryHandle, WindowHost};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{App, BackgroundExecutor, Context, Entity, Global, Task, WindowId};
use std::future::poll_fn;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::task::{Poll, Waker};
use std::time::Duration;

const NO_TOKEN: &str = "No GitHub login found. Run \"gh auth login\" in a terminal, or set GH_TOKEN, then check again.";

#[derive(Clone)]
pub enum Account {
    Checking,
    SignedIn {
        client: Client,
        login: String,
        avatar_url: Option<String>,
        source: TokenSource,
    },
    SignedOut(String),
}

pub struct GitHub {
    pub account: Account,
    _check: Option<Task<()>>,
}

struct GitHubGlobal(Entity<GitHub>);

impl Global for GitHubGlobal {}

#[derive(Default)]
struct OpenMainWindows(Vec<WindowHost>);

impl Global for OpenMainWindows {}

/// Registers an open main repository window so standalone Settings windows can
/// inspect detected remotes and open a sign-in terminal in it.
pub(crate) fn register_main_window(host: WindowHost, cx: &mut App) {
    if host.kind() != WindowKind::Main {
        return;
    }
    let windows = &mut cx.default_global::<OpenMainWindows>().0;
    windows.retain(|existing| existing.id() != host.id());
    windows.push(host);
}

/// Promotes `host` to the most recently active open main window.
pub(crate) fn touch_main_window(host: &WindowHost, cx: &mut App) {
    if host.kind() != WindowKind::Main {
        return;
    }
    let windows = &mut cx.default_global::<OpenMainWindows>().0;
    windows.retain(|existing| existing.id() != host.id());
    windows.push(host.clone());
}

/// Removes a closed window from the open main window registry.
pub(crate) fn unregister_main_window(window_id: WindowId, cx: &mut App) {
    if cx.has_global::<OpenMainWindows>() {
        cx.global_mut::<OpenMainWindows>()
            .0
            .retain(|existing| existing.id() != window_id);
    }
}

/// Returns the most recently active open main `WindowHost` with an active
/// repository, pruning any handles that report `HostError::WindowClosed`.
pub(crate) fn active_main_repository(cx: &mut App) -> Option<(WindowHost, RepositoryHandle)> {
    if !cx.has_global::<OpenMainWindows>() {
        return None;
    }
    let hosts = cx.global::<OpenMainWindows>().0.clone();
    let mut closed = Vec::new();
    let mut found = None;
    for host in hosts.into_iter().rev() {
        match host.active_repository(cx) {
            Ok(Some(repo)) => {
                found = Some((host, repo));
                break;
            }
            Ok(None) => {}
            Err(HostError::WindowClosed) => closed.push(host.id()),
            Err(_) => {}
        }
    }
    if !closed.is_empty() {
        cx.global_mut::<OpenMainWindows>()
            .0
            .retain(|existing| !closed.contains(&existing.id()));
    }
    found
}

/// The account, checked on first use.
pub fn github(cx: &mut App) -> Entity<GitHub> {
    if let Some(global) = cx.try_global::<GitHubGlobal>() {
        return global.0.clone();
    }
    let entity = cx.new(|cx| {
        let mut github = GitHub {
            account: Account::Checking,
            _check: None,
        };
        github.check(cx);
        github
    });
    cx.set_global(GitHubGlobal(entity.clone()));
    entity
}

impl GitHub {
    #[cfg(test)]
    pub(crate) fn seed_account(account: Account, cx: &mut App) -> Entity<Self> {
        let entity = cx.new(|_| Self {
            account,
            _check: None,
        });
        cx.set_global(GitHubGlobal(entity.clone()));
        entity
    }

    pub fn client(&self) -> Option<Client> {
        match &self.account {
            Account::SignedIn { client, .. } => Some(client.clone()),
            _ => None,
        }
    }

    /// Looks for a token again and asks GitHub who it belongs to.
    pub fn check(&mut self, cx: &mut Context<Self>) {
        self.account = Account::Checking;
        crate::commit_details::account_changed(None);
        cx.notify();
        self._check = Some(cx.spawn(async move |this, cx| {
            let executor = cx.background_executor().clone();
            let (host, token) = IoPool::Git.run(&executor, discover_account).await;
            let account = match token {
                Some(token) => IoPool::Api.run(&executor, move || {
                    let client = Client::for_host(token.value, host);
                    match client.viewer_actor() {
                        Ok(viewer) => Account::SignedIn {
                            client,
                            login: viewer.login,
                            avatar_url: viewer.avatar_url,
                            source: token.source,
                        },
                        Err(error) => Account::SignedOut(format!(
                            "The token from {} did not work. {error}",
                            token.source.describe()
                        )),
                    }
                }).await,
                None if host == "github.com" => Account::SignedOut(NO_TOKEN.to_string()),
                None => Account::SignedOut(format!(
                    "No GitHub login found for {host}. Run \"gh auth login --hostname {host}\" in a terminal, or set GH_ENTERPRISE_TOKEN.",
                )),
            };
            let _ = this.update(cx, |this, cx| {
                this.account = account;
                crate::commit_details::account_changed(this.client());
                cx.notify();
            });
        }));
    }
}

fn discover_account() -> (String, Option<Token>) {
    let host = crate::remotes::configured_host().unwrap_or_else(|| "github.com".into());
    if host == "github.com" {
        return (host, auth::discover());
    }
    // Enterprise tokens are scoped to the explicitly configured host.
    let token = ["GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN"]
        .into_iter()
        .find_map(|name| {
            let value = SecretToken::new(std::env::var(name).ok()?);
            valid_token(&value).then_some(Token {
                value,
                source: TokenSource::Environment(name),
            })
        })
        .or_else(|| {
            let mut command = gitcomet_core::process::background_command("gh");
            command
                .env("GH_PROMPT_DISABLED", "1")
                .args(["auth", "token", "--hostname", &host]);
            let output = crate::git::bounded_output(command, None, Duration::from_secs(5)).ok()?;
            if !output.status.success() {
                return None;
            }
            let value = SecretToken::new(String::from_utf8(output.stdout).ok()?);
            valid_token(&value).then_some(Token {
                value,
                source: TokenSource::GitHubCli,
            })
        });
    (host, token)
}

fn valid_token(token: &SecretToken) -> bool {
    !token.expose().is_empty() && token.expose().bytes().all(|byte| byte.is_ascii_graphic())
}

type Job = Box<dyn FnOnce() + Send>;

#[derive(Clone, Copy)]
pub(crate) enum IoPool {
    Api,
    Git,
}

impl IoPool {
    fn sender(self) -> &'static mpsc::SyncSender<Job> {
        static API: OnceLock<mpsc::SyncSender<Job>> = OnceLock::new();
        static GIT: OnceLock<mpsc::SyncSender<Job>> = OnceLock::new();
        let (pool, name, workers) = match self {
            Self::Api => (&API, "github-api", 6),
            Self::Git => (&GIT, "github-git", 4),
        };
        pool.get_or_init(|| {
            let (sender, receiver) = mpsc::sync_channel::<Job>(32);
            let receiver = Arc::new(Mutex::new(receiver));
            for worker in 0..workers {
                let receiver = receiver.clone();
                std::thread::Builder::new()
                    .name(format!("{name}-{worker}"))
                    .spawn(move || {
                        loop {
                            let next = receiver.lock().unwrap().recv();
                            let Ok(job) = next else { break };
                            job();
                        }
                    })
                    .expect("start GitHub I/O worker");
            }
            sender
        })
    }

    pub(crate) async fn run<R: Send + 'static>(
        self,
        executor: &BackgroundExecutor,
        work: impl FnOnce() -> R + Send + 'static,
    ) -> R {
        let result = Arc::new(Mutex::new((None, None::<Waker>)));
        let sink = result.clone();
        let mut job: Job = Box::new(move || {
            let value = catch_unwind(AssertUnwindSafe(work));
            let wake = {
                let mut sink = sink.lock().unwrap();
                sink.0 = Some(value);
                sink.1.take()
            };
            if let Some(wake) = wake {
                wake.wake();
            }
        });
        loop {
            match self.sender().try_send(job) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Full(queued)) => {
                    job = queued;
                    executor.timer(Duration::from_millis(25)).await;
                }
                Err(mpsc::TrySendError::Disconnected(_)) => panic!("GitHub I/O pool closed"),
            }
        }
        match poll_fn(|cx| {
            let mut result = result.lock().unwrap();
            if let Some(value) = result.0.take() {
                Poll::Ready(value)
            } else {
                result.1 = Some(cx.waker().clone());
                Poll::Pending
            }
        })
        .await
        {
            Ok(value) => value,
            Err(panic) => resume_unwind(panic),
        }
    }
}

pub(crate) struct CancellableTask {
    _task: Task<()>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for CancellableTask {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn spawn_work_cancellable<V: 'static, R: Send + 'static>(
    cx: &mut Context<V>,
    work: impl FnOnce(Arc<AtomicBool>) -> R + Send + 'static,
    done: impl FnOnce(&mut V, R, &mut Context<V>) + 'static,
) -> CancellableTask {
    let cancelled = Arc::new(AtomicBool::new(false));
    let flag = cancelled.clone();
    let task = cx.spawn(async move |this, cx| {
        let result = IoPool::Api
            .run(cx.background_executor(), move || {
                (!flag.load(Ordering::Relaxed)).then(|| work(flag))
            })
            .await;
        if let Some(result) = result {
            let _ = this.update(cx, |this, cx| done(this, result, cx));
        }
    });
    CancellableTask {
        _task: task,
        cancelled,
    }
}

/// Runs actions to completion even if their initiating view closes.
pub fn spawn_work<V: 'static, R: Send + 'static>(
    cx: &mut Context<V>,
    work: impl FnOnce() -> R + Send + 'static,
    done: impl FnOnce(&mut V, R, &mut Context<V>) + 'static,
) {
    spawn_on(IoPool::Api, cx, work, done);
}

pub fn spawn_git_work<V: 'static, R: Send + 'static>(
    cx: &mut Context<V>,
    work: impl FnOnce() -> R + Send + 'static,
    done: impl FnOnce(&mut V, R, &mut Context<V>) + 'static,
) {
    spawn_on(IoPool::Git, cx, work, done);
}

pub(crate) fn spawn_git_then_api<T: Send + 'static, R: Send + 'static, E: Send + 'static>(
    cx: &App,
    git: impl FnOnce() -> Result<T, E> + Send + 'static,
    api: impl FnOnce(T) -> Result<R, E> + Send + 'static,
    done: impl FnOnce(Result<R, E>, &mut App) + 'static,
) {
    cx.spawn(async move |cx| {
        let executor = cx.background_executor();
        let result = match IoPool::Git.run(executor, git).await {
            Ok(value) => IoPool::Api.run(executor, move || api(value)).await,
            Err(error) => Err(error),
        };
        cx.update(|cx| done(result, cx));
    })
    .detach();
}

fn spawn_on<V: 'static, R: Send + 'static>(
    pool: IoPool,
    cx: &mut Context<V>,
    work: impl FnOnce() -> R + Send + 'static,
    done: impl FnOnce(&mut V, R, &mut Context<V>) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let result = pool.run(cx.background_executor(), work).await;
        let _ = this.update(cx, |this, cx| done(this, result, cx));
    })
    .detach();
}

/// Fetches enterprise pull refs through the configured remote's Git authentication.
pub(crate) fn fetch_pull(
    workdir: &std::path::Path,
    remote: &crate::remotes::GitHubRemote,
    number: u64,
    revision: &crate::git::PullRevision,
    token: &str,
) -> Result<crate::git::PullCommits, String> {
    if remote.repo.host == "github.com" {
        return crate::git::fetch_pull(workdir, remote, number, revision, token);
    }
    use crate::git::{PullCommits, bounded_output, git, is_oid};

    if !is_oid(&revision.base_oid) || !is_oid(&revision.head_oid) {
        return Err("GitHub returned an invalid pull request commit ID".into());
    }
    let merge_base = || {
        let mut command = git(workdir);
        command.env("GIT_NO_LAZY_FETCH", "1").args([
            "merge-base",
            &revision.base_oid,
            &revision.head_oid,
        ]);
        let output = bounded_output(command, None, Duration::from_secs(15)).ok()?;
        let merge_base = String::from_utf8(output.stdout).ok()?.trim().to_owned();
        (output.status.success() && is_oid(&merge_base)).then_some(PullCommits {
            merge_base,
            head: revision.head_oid.clone(),
        })
    };
    if let Some(commits) = merge_base() {
        return Ok(commits);
    }

    let mut configured = git(workdir);
    configured.args(["remote", "get-url", "--", &remote.remote]);
    let output = bounded_output(configured, None, Duration::from_secs(15))
        .map_err(|error| format!("Could not read the Git remote: {error}"))?;
    let url = std::str::from_utf8(&output.stdout)
        .unwrap_or_default()
        .trim();
    if !output.status.success()
        || crate::remotes::parse_github_url(url).as_ref() != Some(&remote.repo)
    {
        return Err(
            "The configured Git remote changed. Refresh the pull request and try again.".into(),
        );
    }
    let head = format!("refs/pull/{number}/head");
    let base = format!("refs/heads/{}", revision.base_branch);
    if gix_validate::reference::name_partial(base.as_bytes().into()).is_err() {
        return Err("GitHub returned an invalid pull request base branch".into());
    }
    for base in [&base, &revision.base_oid] {
        let mut command = git(workdir);
        command.args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--",
            &remote.remote,
            &head,
            base,
        ]);
        if bounded_output(command, None, Duration::from_secs(60))
            .is_ok_and(|output| output.status.success())
            && let Some(commits) = merge_base()
        {
            return Ok(commits);
        }
    }
    Err(format!(
        "Could not fetch the pull request commits from {}.",
        remote.repo.host
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn io_pools_run_on_dedicated_threads() {
        for (pool, prefix) in [(IoPool::Api, "github-api-"), (IoPool::Git, "github-git-")] {
            let (send, receive) = mpsc::channel();
            let queued = pool.sender().try_send(Box::new(move || {
                send.send(std::thread::current().name().unwrap().to_string())
                    .unwrap();
            }));
            assert!(queued.is_ok());
            assert!(
                receive
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .starts_with(prefix)
            );
        }
    }

    #[test]
    fn dropping_a_view_task_cancels_its_work() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let task = CancellableTask {
            _task: Task::ready(()),
            cancelled: cancelled.clone(),
        };
        drop(task);
        assert!(cancelled.load(Ordering::Relaxed));
    }
}
