//! The few Git commands the extension runs itself. All of them block, and
//! none of them prompts: a remote that needs a password just fails.

use crate::api::RepoRef;
use std::path::Path;
use std::process::{Command, Stdio};

fn git(workdir: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .current_dir(workdir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::null());
    command
}

fn run(mut command: Command) -> Result<String, String> {
    let output = command
        .output()
        .map_err(|error| format!("Could not run git: {error}"))?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).trim().to_string());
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

/// Passes the API token to Git for github.com over HTTPS, through the
/// environment rather than the command line, which other users can read.
fn with_token(command: &mut Command, token: &str) {
    let credentials = crate::util::base64(format!("x-access-token:{token}").as_bytes());
    command
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.https://github.com/.extraheader")
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("AUTHORIZATION: basic {credentials}"),
        );
}

/// Where pull request `number`'s head is fetched; `refs/pull` is hidden from History.
pub fn pull_head_ref(number: u64) -> String {
    format!("refs/pull/{number}/head")
}

fn pull_base_ref(number: u64) -> String {
    format!("refs/pull/{number}/base")
}

/// The commits a pull request compares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PullCommits {
    pub merge_base: String,
    pub head: String,
}

/// Fetches pull request `number` and its base from `repo`, and finds where
/// the head left the base, which is what GitHub's "Files changed" compares.
/// The base is its branch, or `base_oid` once that branch is deleted.
pub fn fetch_pull(
    workdir: &Path,
    repo: &RepoRef,
    number: u64,
    base_branch: &str,
    base_oid: &str,
    token: &str,
) -> Result<PullCommits, String> {
    let fetch = |base: String| {
        let mut command = git(workdir);
        with_token(&mut command, token);
        command
            .args(["fetch", "--quiet", "--no-tags"])
            .arg(format!("https://github.com/{}.git", repo.slug()))
            .arg(format!(
                "+refs/pull/{number}/head:{}",
                pull_head_ref(number)
            ))
            .arg(format!("+{base}:{}", pull_base_ref(number)));
        run(command)
    };
    fetch(format!("refs/heads/{base_branch}")).or_else(|_| fetch(base_oid.to_string()))?;
    let head = rev_parse(workdir, &pull_head_ref(number))?;
    let mut command = git(workdir);
    command.args(["merge-base", &pull_base_ref(number), &head]);
    let merge_base = run(command)?;
    Ok(PullCommits { merge_base, head })
}

/// Fetches `branch` from `remote` into its remote-tracking branch.
pub fn fetch_branch(workdir: &Path, remote: &str, branch: &str) -> Result<(), String> {
    let mut command = git(workdir);
    command
        .args(["fetch", "--quiet", "--no-tags", remote])
        .arg(format!(
            "+refs/heads/{branch}:refs/remotes/{remote}/{branch}"
        ));
    run(command).map(drop)
}

/// Pushes `local` to `remote`'s `branch` and makes that its upstream.
pub fn push_branch(workdir: &Path, remote: &str, local: &str, branch: &str) -> Result<(), String> {
    let mut command = git(workdir);
    command
        .args(["push", "--quiet", "--set-upstream", remote])
        .arg(format!("refs/heads/{local}:refs/heads/{branch}"));
    run(command).map(drop)
}

/// Switches to `branch`, first creating it at `start` when it does not
/// exist, with `upstream` (remote, branch there) as its upstream. The upstream is
/// written to the config rather than with `--track`, which refuses (after
/// touching the index) when the remote's fetch refspec does not cover the branch.
pub fn switch_to(
    workdir: &Path,
    branch: &str,
    start: &str,
    upstream: Option<(&str, &str)>,
) -> Result<(), String> {
    if rev_parse(workdir, &format!("refs/heads/{branch}")).is_ok() {
        let mut command = git(workdir);
        command.args(["switch", branch]);
        return run(command).map(drop);
    }
    let mut command = git(workdir);
    command.args(["switch", "--no-track", "-c", branch, start]);
    run(command)?;
    if let Some((remote, remote_branch)) = upstream {
        for (key, value) in [
            (format!("branch.{branch}.remote"), remote.to_string()),
            (
                format!("branch.{branch}.merge"),
                format!("refs/heads/{remote_branch}"),
            ),
        ] {
            let mut command = git(workdir);
            command.args(["config", &key, &value]);
            run(command)?;
        }
    }
    Ok(())
}

pub fn rev_parse(workdir: &Path, revision: &str) -> Result<String, String> {
    let mut command = git(workdir);
    command
        .args(["rev-parse", "--verify", "--quiet"])
        .arg(format!("{revision}^{{commit}}"));
    run(command).map_err(|_| format!("{revision} is not in this clone"))
}

/// A commit's author email and message body, by full id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitDetail {
    pub id: String,
    pub email: String,
    pub body: String,
}

/// The author emails (mailmap applied) and bodies of `ids`.
pub fn commit_details(workdir: &Path, ids: &[String]) -> Result<Vec<CommitDetail>, String> {
    let mut details = Vec::new();
    for chunk in ids.chunks(200) {
        let mut command = git(workdir);
        command
            .args([
                "show",
                "--no-patch",
                "--no-notes",
                "--format=%H%x1f%aE%x1f%b%x1e",
            ])
            .args(chunk);
        let output = run(command)?;
        details.extend(output.split('\u{1e}').filter_map(|entry| {
            let mut fields = entry.trim_start_matches('\n').splitn(3, '\u{1f}');
            Some(CommitDetail {
                id: fields.next()?.trim().to_string(),
                email: fields.next()?.trim().to_lowercase(),
                body: fields.next().unwrap_or_default().trim().to_string(),
            })
        }));
    }
    Ok(details)
}

/// The subjects and bodies of the commits in `base..head`, oldest first.
pub fn commits_between(workdir: &Path, base: &str, head: &str) -> Vec<(String, String)> {
    let mut command = git(workdir);
    command
        .args(["log", "--reverse", "--format=%s%x1f%b%x1e"])
        .arg(format!("{base}..{head}"));
    let Ok(log) = run(command) else {
        return Vec::new();
    };
    log.split('\u{1e}')
        .filter_map(|entry| {
            let (subject, body) = entry.trim().split_once('\u{1f}')?;
            Some((subject.trim().to_string(), body.trim().to_string()))
        })
        .collect()
}
