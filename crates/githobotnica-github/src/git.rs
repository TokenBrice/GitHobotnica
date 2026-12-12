//! The blocking, non-interactive Git commands the extension runs itself.

use crate::api::PullDetail;
use crate::remotes::GitHubRemote;
use process_wrap::std::*;
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub(crate) fn git(workdir: &Path) -> Command {
    let mut command = gitcomet_core::process::git_command();
    command
        .current_dir(workdir)
        .args(["-c", "core.askPass="])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .env("GIT_ASKPASS", "")
        .env_remove("GIT_CURL_VERBOSE")
        .env_remove("GIT_TRACE_CURL")
        .env_remove("GIT_TRACE_CURL_NO_DATA");
    if std::env::var_os("GIT_SSH_COMMAND").is_none()
        && std::env::var_os("GIT_SSH").is_none()
        && !has_ssh_command(workdir)
    {
        command.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    command
}

fn has_ssh_command(workdir: &Path) -> bool {
    type ConfigCache = Mutex<HashMap<PathBuf, Arc<OnceLock<Option<OsString>>>>>;
    static COMMANDS: OnceLock<ConfigCache> = OnceLock::new();
    // Git can apply repository and worktree configuration to core.sshCommand.
    let value = COMMANDS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap()
        .entry(workdir.to_owned())
        .or_default()
        .clone();
    value
        .get_or_init(|| {
            let mut command = gitcomet_core::process::git_command();
            command
                .current_dir(workdir)
                .args(["config", "--get", "core.sshCommand"]);
            let output = bounded_output(command, None, Duration::from_secs(5)).ok()?;
            output.status.success().then(|| {
                OsString::from(
                    String::from_utf8_lossy(&output.stdout).trim_end_matches(['\r', '\n']),
                )
            })
        })
        .is_some()
}

pub(crate) fn bounded_output(
    command: Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<Output> {
    bounded_output_with_limit(command, input, timeout, u64::MAX)
}

pub(crate) fn bounded_output_with_limit(
    mut command: Command,
    input: Option<&[u8]>,
    timeout: Duration,
    limit: u64,
) -> io::Result<Output> {
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut command = CommandWrap::from(command);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command
            .wrap(CreationFlags(CREATE_NO_WINDOW))
            .wrap(JobObject);
    }
    #[cfg(unix)]
    command.wrap(ProcessGroup::leader());
    let deadline = Instant::now() + timeout;
    let mut child = command.spawn()?;
    drop(command);
    let stdout = drain(child.stdout().take(), limit);
    let stderr = drain(child.stderr().take(), limit);
    let result = (|| {
        if let Some(input) = input {
            child
                .stdin()
                .take()
                .expect("piped stdin")
                .write_all(input)?;
        }
        let mut status = None;
        loop {
            if Instant::now() >= deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if status.is_none() {
                status = child.try_wait()?;
            }
            if let Some(status) = status
                && stdout.is_finished()
                && stderr.is_finished()
            {
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(5));
        }
    })();
    match result {
        Ok(status) => Ok(Output {
            status,
            stdout: stdout
                .join()
                .map_err(|_| io::Error::other("stdout reader failed"))??,
            stderr: stderr
                .join()
                .map_err(|_| io::Error::other("stderr reader failed"))??,
        }),
        Err(error) => {
            // A descendant can keep the pipes open after the Git process exits.
            let _ = child.start_kill();
            let _ = child.wait();
            Err(error)
        }
    }
}

fn drain(pipe: Option<impl Read + Send + 'static>, limit: u64) -> JoinHandle<io::Result<Vec<u8>>> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            pipe.take(limit).read_to_end(&mut bytes)?;
        }
        Ok(bytes)
    })
}

fn output(command: Command, operation: &str, seconds: u64) -> Result<Output, String> {
    bounded_output(command, None, Duration::from_secs(seconds)).map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            format!("git {operation} timed out after {seconds} seconds")
        } else {
            format!("Could not run git {operation}: {error}")
        }
    })
}

fn checked(output: Output) -> Result<String, String> {
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with("hint:"))
        .collect::<Vec<_>>()
        .join(" ");
    Err(if message.is_empty() {
        format!("git failed ({})", output.status)
    } else {
        message
    })
}

fn run(command: Command, operation: &str, seconds: u64) -> Result<String, String> {
    checked(output(command, operation, seconds)?)
}

fn valid_ref(name: &str) -> bool {
    !name.starts_with('-') && gix_validate::reference::name_partial(name.as_bytes().into()).is_ok()
}

fn validate_ref(name: &str) -> Result<(), String> {
    if valid_ref(name) {
        Ok(())
    } else {
        Err(format!("Invalid Git ref name: {name:?}"))
    }
}

fn validate_remote(name: &str) -> Result<(), String> {
    validate_ref(name)?;
    // An unconfigured remote argument would otherwise act as a URL or path.
    if name == "." || name.starts_with('/') {
        return Err(format!("Invalid Git remote name: {name:?}"));
    }
    Ok(())
}

pub(crate) fn is_oid(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(crate) const MAX_COMMIT_FILE_BYTES: u64 = 2 * 1024 * 1024;

pub(crate) fn validate_commit_file(sha: &str, path: &str) -> Result<(), String> {
    if !is_oid(sha) {
        return Err("Invalid Git commit ID".into());
    }
    if path.is_empty()
        || path.contains('\\')
        || path.chars().any(char::is_control)
        || path.split('/').any(|component| component == ".")
        || Path::new(path)
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!("Invalid Git file path: {path:?}"));
    }
    Ok(())
}

/// Reads a UTF-8 blob at a commit that is already available locally.
pub fn file_at_commit(workdir: &Path, sha: &str, path: &str) -> Result<Option<String>, String> {
    validate_commit_file(sha, path)?;
    let expression = format!("{sha}:{path}");
    let read = |args: &[&str], input: Option<&[u8]>, limit| {
        let mut command = git(workdir);
        command
            .env("GIT_NO_LAZY_FETCH", "1")
            .args(["--no-pager", "--no-replace-objects"])
            .args(args);
        bounded_output_with_limit(command, input, Duration::from_secs(15), limit)
            .map_err(|error| format!("Could not read Git file: {error}"))
    };
    // Check the type and size before asking Git to materialize the object.
    let object = read(
        &["cat-file", "--batch-check=%(objecttype) %(objectsize)"],
        Some(format!("{expression}\n").as_bytes()),
        1024,
    )?;
    let blob_size = str::from_utf8(&object.stdout)
        .ok()
        .and_then(|info| info.strip_prefix("blob ")?.trim_end().parse::<u64>().ok());
    if !object.status.success() || !blob_size.is_some_and(|size| size <= MAX_COMMIT_FILE_BYTES) {
        return Ok(None);
    }
    let output = read(
        &[
            "show",
            "--no-textconv",
            "--end-of-options",
            &expression,
            "--",
        ],
        None,
        MAX_COMMIT_FILE_BYTES + 1,
    )?;
    if !output.status.success() || output.stdout.len() as u64 > MAX_COMMIT_FILE_BYTES {
        return Ok(None);
    }
    Ok(String::from_utf8(output.stdout).ok())
}

/// Passes the token only to the HTTPS fallback on github.com. Git needs an
/// empty entry to clear earlier headers before it adds the credential.
fn with_token(command: &mut Command, credentials: &str) {
    let count = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|count| count.parse::<u32>().ok())
        .map(u64::from)
        .unwrap_or(0);
    for (index, value) in [
        (count, String::new()),
        (count + 1, format!("AUTHORIZATION: basic {credentials}")),
    ] {
        command
            .env(
                format!("GIT_CONFIG_KEY_{index}"),
                "http.https://github.com/.extraheader",
            )
            .env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
    command.env("GIT_CONFIG_COUNT", (count + 2).to_string());
}

fn scrub(mut message: String, secrets: &[&str]) -> String {
    for secret in secrets.iter().filter(|secret| !secret.is_empty()) {
        message = message.replace(secret, "[redacted]");
    }
    message
}

/// Where the pull request refs are fetched; `refs/pull` is hidden from History.
fn pull_ref(number: u64, side: &str) -> String {
    format!("refs/pull/{number}/{side}")
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullRevision {
    pub base_branch: String,
    pub base_oid: String,
    pub head_oid: String,
}

impl From<&PullDetail> for PullRevision {
    fn from(pull: &PullDetail) -> Self {
        Self {
            base_branch: pull.base_ref_name.clone(),
            base_oid: pull.base_ref_oid.clone(),
            head_oid: pull.head_ref_oid.clone(),
        }
    }
}

/// The commits a pull request compares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullCommits {
    pub merge_base: String,
    pub head: String,
}

type RepoLocks = HashMap<(PathBuf, Option<u64>), Weak<Mutex<()>>>;

fn repo_lock(workdir: &Path, pull: Option<u64>) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<RepoLocks>> = OnceLock::new();
    // Linked worktrees share the pull refs and their lock files.
    let mut command = git(workdir);
    command.args(["rev-parse", "--path-format=absolute", "--git-common-dir"]);
    let shared_dir = run(command, "rev-parse", 15)
        .ok()
        .and_then(|path| {
            Path::new(path.trim_end_matches(['\r', '\n']))
                .canonicalize()
                .ok()
        })
        .or_else(|| workdir.canonicalize().ok())
        .unwrap_or_else(|| workdir.to_path_buf());
    let mut locks = LOCKS
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    locks.retain(|_, lock| lock.strong_count() != 0);
    let entry = locks.entry((shared_dir, pull)).or_default();
    if let Some(lock) = entry.upgrade() {
        return lock;
    }
    let lock = Arc::new(Mutex::new(()));
    *entry = Arc::downgrade(&lock);
    lock
}

/// Fetches the commits named by the pull request and compares their merge base.
pub fn fetch_pull(
    workdir: &Path,
    remote: &GitHubRemote,
    number: u64,
    revision: &PullRevision,
    token: &str,
) -> Result<PullCommits, String> {
    let PullRevision {
        base_branch,
        base_oid,
        head_oid,
    } = revision;
    validate_ref(base_branch)?;
    validate_remote(&remote.remote)?;
    if !is_oid(head_oid) || !is_oid(base_oid) {
        return Err("GitHub returned an invalid pull request commit ID".into());
    }
    let have_commits =
        || rev_parse(workdir, head_oid).is_ok() && rev_parse(workdir, base_oid).is_ok();
    if !have_commits() {
        let lock = repo_lock(workdir, Some(number));
        let _guard = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !have_commits() {
            let https = format!("https://github.com/{}.git", remote.repo.slug());
            let base_ref = format!("refs/heads/{base_branch}");
            let basic = crate::auth::SecretToken::new(format!("x-access-token:{token}"));
            let credentials =
                crate::auth::SecretToken::new(crate::util::base64(basic.expose().as_bytes()));
            let fetch = |source: &str, authenticated: bool| {
                let run_fetch = |base: &str| {
                    let mut command = git(workdir);
                    if authenticated {
                        with_token(&mut command, credentials.expose());
                    }
                    command
                        .args([
                            "fetch",
                            "--quiet",
                            "--no-tags",
                            "--atomic",
                            "--no-recurse-submodules",
                            "--no-write-fetch-head",
                            "--",
                            source,
                        ])
                        .arg(format!("+{0}:{0}", pull_ref(number, "head")))
                        .arg(format!("+{base}:{}", pull_ref(number, "base")));
                    let output = output(command, "fetch", 60).map_err(|error| (error, false))?;
                    let missing =
                        missing_remote_ref(&String::from_utf8_lossy(&output.stderr), &base_ref);
                    checked(output)
                        .map(drop)
                        .map_err(|error| (scrub(error, &[credentials.expose(), token]), missing))
                };
                match run_fetch(&base_ref) {
                    Err((_, true)) => run_fetch(base_oid),
                    result => result,
                }
                .map_err(|(error, _)| error)
            };
            let mut configured = git(workdir);
            configured.args(["remote", "get-url", "--", &remote.remote]);
            match run(configured, "remote get-url", 15)
                .map_err(|error| scrub(error, &[credentials.expose(), token]))
            {
                Ok(_) => {
                    if let Err(local) = fetch(&remote.remote, false) {
                        fetch(&https, true).map_err(|https| {
                            format!("Remote {}: {local}. GitHub HTTPS: {https}", remote.remote)
                        })?;
                    }
                }
                Err(_) => fetch(&https, true)?,
            }
            if !have_commits() {
                return Err(
                    "The fetched commits differ from the pull request. Refresh it and try again."
                        .into(),
                );
            }
        }
    }
    let mut command = git(workdir);
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["merge-base", base_oid, head_oid]);
    let merge_base = run(command, "merge-base", 15)?.trim().to_string();
    Ok(PullCommits {
        merge_base,
        head: head_oid.clone(),
    })
}

fn missing_remote_ref(error: &str, reference: &str) -> bool {
    let missing = format!("fatal: couldn't find remote ref {reference}");
    error.lines().any(|line| line.trim() == missing)
}

/// Fetches `branch` from `remote` into its remote-tracking branch.
pub fn fetch_branch(workdir: &Path, remote: &str, branch: &str) -> Result<(), String> {
    validate_remote(remote)?;
    validate_ref(branch)?;
    let mut command = git(workdir);
    command
        .args([
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--",
            remote,
        ])
        .arg(format!(
            "+refs/heads/{branch}:refs/remotes/{remote}/{branch}"
        ));
    run(command, "fetch", 60).map(drop)
}

/// Pushes `local` to `remote`'s `branch` and makes that its upstream.
pub fn push_branch(workdir: &Path, remote: &str, local: &str, branch: &str) -> Result<(), String> {
    validate_remote(remote)?;
    validate_ref(local)?;
    validate_ref(branch)?;
    let mut command = git(workdir);
    command
        .args(["push", "--quiet", "--set-upstream", "--", remote])
        .arg(format!("refs/heads/{local}:refs/heads/{branch}"));
    run(command, "push", 60).map(drop)
}

/// Switches to `branch`, creating it or fast-forwarding it to `start`.
pub fn switch_to(
    workdir: &Path,
    branch: &str,
    start: &str,
    upstream: Option<(&str, &str)>,
) -> Result<(), String> {
    validate_ref(branch)?;
    if let Some((remote, remote_branch)) = upstream {
        validate_remote(remote)?;
        validate_ref(remote_branch)?;
    }
    let lock = repo_lock(workdir, None);
    let _guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let start = rev_parse(workdir, start)?;
    let branch_ref = format!("refs/heads/{branch}");
    if let Ok(current) = rev_parse(workdir, &branch_ref) {
        if current != start {
            let mut ancestry = git(workdir);
            ancestry.args(["merge-base", "--is-ancestor", &current, &start]);
            let result = output(ancestry, "merge-base", 15)?;
            if result.status.code() == Some(1) {
                return Err(format!(
                    "Branch {branch} has local commits or has diverged from the pull request head. Keep or rename the local branch, then check out the pull request again."
                ));
            }
            checked(result)?;
            let mut active = git(workdir);
            active.args(["symbolic-ref", "--quiet", "HEAD"]);
            if run(active, "symbolic-ref", 15).is_ok_and(|active| active.trim() == branch_ref) {
                let mut command = git(workdir);
                command.args(["merge", "--ff-only", "--no-overwrite-ignore", "--", &start]);
                return run(command, "merge", 15).map(drop);
            }
            let mut command = git(workdir);
            command.args(["branch", "-f", "--", branch, &start]);
            run(command, "branch", 15)?;
        }
        let mut command = git(workdir);
        command.args([
            "switch",
            "--no-guess",
            "--no-overwrite-ignore",
            "--",
            branch,
        ]);
        return run(command, "switch", 15).map(drop);
    }

    let mut command = git(workdir);
    command.args([
        "switch",
        "--no-track",
        "--no-overwrite-ignore",
        "-c",
        branch,
        "--",
        &start,
    ]);
    run(command, "switch", 15)?;
    // --track rejects remotes whose fetch refspec omits this branch.
    if let Some((remote, remote_branch)) = upstream {
        for (key, value) in [
            (format!("branch.{branch}.remote"), remote.to_string()),
            (
                format!("branch.{branch}.merge"),
                format!("refs/heads/{remote_branch}"),
            ),
        ] {
            let mut command = git(workdir);
            command.args(["config", "--", &key, &value]);
            run(command, "config", 15)?;
        }
    }
    Ok(())
}

/// Choose a review checkout without touching an existing worktree.
pub(crate) fn review_worktree(
    workdir: &Path,
    path: PathBuf,
    head: &str,
) -> Result<(PathBuf, bool), String> {
    let mut command = git(workdir);
    command.args(["worktree", "list", "--porcelain", "-z"]);
    let listed = run(command, "worktree list", 15)?;
    let parent = path.parent().ok_or("No parent for the review worktree")?;
    let name = path
        .file_name()
        .ok_or("No name for the review worktree")?
        .to_string_lossy();
    let suffix = head.get(..12).ok_or("Invalid pull request head")?;
    for index in 0.. {
        let candidate = match index {
            0 => path.clone(),
            1 => parent.join(format!("{name}-{suffix}")),
            _ => parent.join(format!("{name}-{suffix}-{index}")),
        };
        let registered = listed.split('\0').any(|line| {
            line.strip_prefix("worktree ")
                .is_some_and(|path| Path::new(path) == candidate)
        });
        match candidate.symlink_metadata() {
            Ok(metadata) => {
                if registered
                    && metadata.is_dir()
                    && rev_parse(&candidate, "HEAD").is_ok_and(|oid| oid == head)
                {
                    return Ok((candidate, true));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !registered {
                    return Ok((candidate, false));
                }
            }
            Err(error) => {
                return Err(format!(
                    "Could not inspect {}: {error}",
                    candidate.display()
                ));
            }
        }
    }
    unreachable!("worktree suffixes are unbounded")
}

fn rev_parse(workdir: &Path, revision: &str) -> Result<String, String> {
    validate_ref(revision)?;
    let mut command = git(workdir);
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{revision}^{{commit}}"));
    let oid = run(command, "rev-parse", 15).unwrap_or_default();
    let oid = oid.trim();
    if is_oid(oid) {
        Ok(oid.to_string())
    } else {
        Err(format!("{revision} is not in this clone"))
    }
}

/// A commit's author email and message body, by full ID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitDetail {
    pub id: String,
    pub email: String,
    pub body: String,
}

/// The author emails and bodies of `ids`.
pub fn commit_details(workdir: &Path, ids: &[String]) -> Result<Vec<CommitDetail>, String> {
    if !ids.iter().all(|id| is_oid(id)) {
        return Err("Invalid Git commit ID".into());
    }
    let mut details = Vec::new();
    for chunk in ids.chunks(200) {
        let mut command = git(workdir);
        command
            .env("GIT_NO_LAZY_FETCH", "1")
            .args([
                "log",
                "--no-walk=unsorted",
                "-z",
                "--no-notes",
                "--no-show-signature",
                "--format=%H%x00%ae%x00%b",
                "--end-of-options",
            ])
            .args(chunk)
            .arg("--");
        let log = run(command, "log", 15)?;
        let mut fields = log.split('\0');
        while let (Some(id), Some(email), Some(body)) =
            (fields.next(), fields.next(), fields.next())
        {
            if is_oid(id) {
                details.push(CommitDetail {
                    id: id.to_ascii_lowercase(),
                    email: email.trim().to_lowercase(),
                    body: body.trim().to_string(),
                });
            }
        }
    }
    Ok(details)
}

/// The subjects and bodies of up to 100 commits in `base..head`, oldest first.
pub fn commits_between(workdir: &Path, base: &str, head: &str) -> Vec<(String, String)> {
    if !valid_ref(base) || !valid_ref(head) {
        return Vec::new();
    }
    let mut command = git(workdir);
    command
        .args([
            "log",
            "--reverse",
            "--max-count=100",
            "-z",
            "--no-notes",
            "--no-show-signature",
            "--format=%s%x00%b",
            "--end-of-options",
        ])
        .arg(format!("{base}..{head}"))
        .arg("--");
    let Ok(log) = run(command, "log", 15) else {
        return Vec::new();
    };
    let mut fields = log.split('\0');
    std::iter::from_fn(|| {
        Some((
            fields.next()?.trim().to_string(),
            fields.next()?.trim().to_string(),
        ))
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_git(workdir: &Path, args: &[&str]) -> String {
        let mut command = git(workdir);
        command
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.com",
                "-c",
                "commit.gpgSign=false",
                "-c",
                "core.hooksPath=",
            ])
            .args(args);
        run(command, args[0], 15).unwrap().trim().to_string()
    }

    #[test]
    fn validates_git_refs_and_full_oids() {
        for name in [
            "topic",
            "topic/one",
            "refs/remotes/origin/topic",
            "release-1.2",
        ] {
            assert!(valid_ref(name), "{name}");
        }
        for name in [
            "",
            "-o",
            "foo..bar",
            "refs/heads/.",
            "foo@{1}",
            "main~1",
            "foo:bar",
            "foo.lock",
            "foo\nbar",
        ] {
            assert!(!valid_ref(name), "{name:?}");
        }
        assert!(validate_remote("origin").is_ok());
        assert!(validate_remote("--upload-pack").is_err());
        for len in [40, 64] {
            assert!(is_oid(&"aB1f".repeat(len / 4)));
            assert!(!is_oid(&"x".repeat(len)));
        }
        assert!(!is_oid(&"1".repeat(39)));
        assert!(!is_oid(&"1".repeat(65)));
    }

    #[test]
    fn reads_only_committed_blobs_within_the_file_limit() {
        let repo = tempfile::tempdir().unwrap();
        let workdir = repo.path();
        run_git(workdir, &["init", "--initial-branch=main"]);
        std::fs::create_dir(workdir.join("workflows")).unwrap();
        let workflow = "workflows/ci..nightly.yml";
        std::fs::write(workdir.join(workflow), "name: CI\n").unwrap();
        std::fs::write(workdir.join("binary"), [0xff]).unwrap();
        let at_limit = "x".repeat(MAX_COMMIT_FILE_BYTES as usize);
        std::fs::write(workdir.join("at-limit"), &at_limit).unwrap();
        std::fs::write(workdir.join("over-limit"), format!("{at_limit}x")).unwrap();
        run_git(workdir, &["add", "."]);
        run_git(workdir, &["commit", "-m", "workflows"]);
        let sha = run_git(workdir, &["rev-parse", "HEAD"]);
        std::fs::write(workdir.join(workflow), "name: uncommitted\n").unwrap();

        assert_eq!(
            file_at_commit(workdir, &sha, workflow).unwrap().as_deref(),
            Some("name: CI\n")
        );
        assert_eq!(
            file_at_commit(workdir, &sha, "at-limit").unwrap(),
            Some(at_limit)
        );
        for path in ["missing.yml", "workflows", "over-limit", "binary"] {
            assert_eq!(file_at_commit(workdir, &sha, path).unwrap(), None, "{path}");
        }
        for path in ["../secret", "/abs", "workflows\\ci..nightly.yml"] {
            assert!(file_at_commit(workdir, &sha, path).is_err(), "{path:?}");
        }
        assert_eq!(
            file_at_commit(workdir, &"1".repeat(sha.len()), workflow).unwrap(),
            None
        );
    }

    #[test]
    fn retries_an_oid_only_for_the_missing_base_ref() {
        let reference = "refs/heads/base";
        assert!(missing_remote_ref(
            "warning: example\nfatal: couldn't find remote ref refs/heads/base",
            reference
        ));
        assert_eq!(
            scrub("token and Basic dG9rZW4=".into(), &["dG9rZW4=", "token"]),
            "[redacted] and Basic [redacted]"
        );
        assert!(!missing_remote_ref(
            "fatal: couldn't find remote ref refs/heads/base-other",
            reference
        ));
        assert!(!missing_remote_ref(
            "fatal: could not read Username for 'https://github.com'",
            reference
        ));
    }

    #[test]
    fn switch_fast_forwards_active_and_inactive_branches_and_preserves_local_commits() {
        let repo = tempfile::tempdir().unwrap();
        let workdir = repo.path();
        run_git(workdir, &["init", "--initial-branch=main"]);
        run_git(workdir, &["commit", "--allow-empty", "-m", "root"]);
        let root = run_git(workdir, &["rev-parse", "HEAD"]);
        run_git(workdir, &["commit", "--allow-empty", "-m", "first"]);
        let first = run_git(workdir, &["rev-parse", "HEAD"]);
        run_git(workdir, &["commit", "--allow-empty", "-m", "second"]);
        let second = run_git(workdir, &["rev-parse", "HEAD"]);

        switch_to(workdir, "topic", &root, Some(("origin", "upstream-topic"))).unwrap();
        assert_eq!(
            run_git(workdir, &["config", "branch.topic.merge"]),
            "refs/heads/upstream-topic"
        );
        assert_eq!(run_git(workdir, &["rev-parse", "HEAD"]), root);

        switch_to(workdir, "topic", &first, None).unwrap();
        assert_eq!(run_git(workdir, &["rev-parse", "HEAD"]), first);
        run_git(workdir, &["switch", "main"]);

        switch_to(workdir, "topic", &second, None).unwrap();
        assert_eq!(run_git(workdir, &["branch", "--show-current"]), "topic");
        assert_eq!(run_git(workdir, &["rev-parse", "HEAD"]), second);

        let ahead = switch_to(workdir, "topic", &first, None).unwrap_err();
        assert!(ahead.contains("local commits"), "{ahead}");
        run_git(workdir, &["switch", "-c", "diverged", &first]);
        run_git(workdir, &["commit", "--allow-empty", "-m", "local work"]);
        let local = run_git(workdir, &["rev-parse", "HEAD"]);
        run_git(workdir, &["switch", "main"]);
        let diverged = switch_to(workdir, "diverged", &second, None).unwrap_err();
        assert!(diverged.contains("diverged"), "{diverged}");
        assert_eq!(
            run_git(workdir, &["rev-parse", "refs/heads/diverged"]),
            local
        );
        assert_eq!(run_git(workdir, &["branch", "--show-current"]), "main");
    }

    #[test]
    fn log_preserves_control_characters_and_empty_commit_bodies() {
        let repo = tempfile::tempdir().unwrap();
        let workdir = repo.path();
        run_git(workdir, &["init", "--initial-branch=main"]);
        run_git(workdir, &["commit", "--allow-empty", "-m", "root"]);
        let root = run_git(workdir, &["rev-parse", "HEAD"]);
        let body = "body \u{1e} one \u{1f} two";
        run_git(
            workdir,
            &["commit", "--allow-empty", "-m", "subject", "-m", body],
        );
        let with_body = run_git(workdir, &["rev-parse", "HEAD"]);
        run_git(workdir, &["commit", "--allow-empty", "-m", "empty body"]);
        let head = run_git(workdir, &["rev-parse", "HEAD"]);

        let details = commit_details(workdir, &[head.clone(), with_body]).unwrap();
        assert_eq!(details.len(), 2);
        assert_eq!(details[0].body, "");
        assert_eq!(details[1].body, body);
        assert_eq!(
            commits_between(workdir, &root, &head),
            vec![
                ("subject".into(), body.into()),
                ("empty body".into(), "".into())
            ]
        );
    }

    #[test]
    fn fetch_uses_configured_remote_and_skips_network_for_local_commits() {
        let upstream = tempfile::tempdir().unwrap();
        let upstream = upstream.path();
        run_git(upstream, &["init", "--initial-branch=main"]);
        run_git(upstream, &["commit", "--allow-empty", "-m", "base"]);
        let base = run_git(upstream, &["rev-parse", "HEAD"]);
        run_git(upstream, &["switch", "-c", "topic"]);
        run_git(upstream, &["commit", "--allow-empty", "-m", "head"]);
        let head = run_git(upstream, &["rev-parse", "HEAD"]);
        run_git(upstream, &["update-ref", "refs/pull/1/head", &head]);

        let repo = tempfile::tempdir().unwrap();
        let workdir = repo.path();
        run_git(workdir, &["init"]);
        run_git(
            workdir,
            &["remote", "add", "local", upstream.to_str().unwrap()],
        );
        let remote = GitHubRemote {
            remote: "local".into(),
            repo: crate::api::RepoRef::new("fixture", "repo"),
            default_branch: None,
        };
        // A deleted base branch exercises the exact-OID fallback on the local remote.
        let revisions = PullRevision {
            base_branch: "gone".into(),
            base_oid: base.clone(),
            head_oid: head.clone(),
        };
        let expected = PullCommits {
            merge_base: base,
            head,
        };
        thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    assert_eq!(
                        fetch_pull(workdir, &remote, 1, &revisions, "test").unwrap(),
                        expected
                    );
                });
            }
        });
        run_git(workdir, &["remote", "remove", "local"]);
        assert_eq!(
            fetch_pull(workdir, &remote, 1, &revisions, "test").unwrap(),
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_descendants_that_inherit_the_output_pipes() {
        let temp = tempfile::tempdir().unwrap();
        let marker = temp.path().join("child-completed");
        let mut command = gitcomet_core::process::background_command("sh");
        command
            .args(["-c", "(sleep 1; touch \"$1\") &", "fixture"])
            .arg(&marker);
        let error = bounded_output(command, None, Duration::from_millis(50)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        thread::sleep(Duration::from_secs(1));
        assert!(!marker.exists());
    }
}
