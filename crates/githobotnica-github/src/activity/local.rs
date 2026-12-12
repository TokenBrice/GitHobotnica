//! A single read per clone, including checked-out branches in linked worktrees.
//! Remote-tracking refs alone are not proof that a push reached GitHub.
use crate::git::{bounded_output_with_limit, git, is_oid};
use crate::remotes::GitHubRemote;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub(super) const LIMIT: usize = 20;
const MAX_OUTPUT: u64 = 2 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Tip {
    pub branch: String,
    pub oid: String,
    pub subject: String,
    pub author: String,
    pub timestamp: i64,
    pub checkout: Option<PathBuf>,
    pub remote: Option<(GitHubRemote, String)>,
}

fn destination(
    remotes: &[GitHubRemote],
    branch: &str,
    upstream: &str,
    tracked: &str,
    push: &str,
    pushed: &str,
) -> Option<(GitHubRemote, String)> {
    let named = |name: &str| remotes.iter().find(|remote| remote.remote == name);
    let remote = if !push.is_empty() {
        named(push)?
    } else if !upstream.is_empty() {
        named(upstream)?
    } else {
        named("origin").or_else(|| remotes.first().filter(|_| remotes.len() == 1))?
    };
    let remote_branch = pushed
        .strip_prefix("refs/heads/")
        .or_else(|| {
            (remote.remote == upstream)
                .then(|| tracked.strip_prefix("refs/heads/"))
                .flatten()
        })
        .unwrap_or(branch);
    Some((remote.clone(), remote_branch.to_owned()))
}

pub(super) fn read(path: &Path, remotes: &[GitHubRemote]) -> Result<(Vec<Tip>, bool), String> {
    let mut cmd = git(path);
    cmd.env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["for-each-ref", "--sort=-committerdate", "--sort=-worktreepath", "--sort=-HEAD",
            &format!("--count={}", LIMIT + 1),
            "--format=%(refname:strip=2)%00%(objectname)%00%(subject)%00%(authorname)%00%(committerdate:unix)%00%(worktreepath)%00%(upstream:remotename)%00%(upstream:remoteref)%00%(push:remotename)%00%(push:remoteref)%00",
            "refs/heads/"]);
    let output = bounded_output_with_limit(cmd, None, Duration::from_secs(8), MAX_OUTPUT + 1)
        .map_err(|_| "Could not read local branches")?;
    if output.stdout.len() as u64 > MAX_OUTPUT {
        return Err("Local branch metadata exceeded 2 MiB".into());
    }
    if !output.status.success() {
        return Err("Could not read local branches".into());
    }
    let raw = String::from_utf8_lossy(&output.stdout);
    let mut fields = raw.split_terminator('\0');
    let mut tips = Vec::new();
    while let Some(record) = fields.next() {
        let branch = record.strip_prefix('\n').unwrap_or(record);
        if branch.is_empty() {
            break;
        }
        let mut next = || fields.next().ok_or("Incomplete Git branch data");
        let oid = next()?;
        let subject = next()?;
        let author = next()?;
        let timestamp = next()?;
        let path = next()?;
        let remote = destination(remotes, branch, next()?, next()?, next()?, next()?);
        if !is_oid(oid) {
            continue;
        }
        tips.push(Tip {
            branch: branch.to_owned(),
            oid: oid.to_owned(),
            subject: subject.chars().take(512).collect(),
            author: author.chars().take(128).collect(),
            timestamp: timestamp.parse().unwrap_or(0),
            checkout: (!path.is_empty()).then(|| PathBuf::from(path)),
            remote,
        });
    }
    let limited = tips.len() > LIMIT;
    tips.truncate(LIMIT);
    Ok((tips, limited))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::RepoRef;
    use crate::bare_remote_tests::git;

    fn named(name: &str) -> GitHubRemote {
        GitHubRemote {
            remote: name.to_owned(),
            repo: RepoRef::new(name, "test"),
            default_branch: None,
        }
    }

    #[test]
    fn fork_push_override_does_not_reuse_the_pull_branch() {
        let remotes = [named("upstream"), named("origin")];
        let get = |push| destination(&remotes, "feature", "upstream", "refs/heads/main", push, "");
        assert_eq!(get("origin"), Some((named("origin"), "feature".into())));
        assert_eq!(get(""), Some((named("upstream"), "main".into())));
        assert_eq!(get("elsewhere"), None);
        assert_eq!(
            destination(&remotes, "agent", "", "", "", ""),
            Some((named("origin"), "agent".into()))
        );
    }

    #[test]
    fn reads_linked_worktrees_and_actual_git_push_remote_without_fetching() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        git(p, &["init", "-b", "main"]);
        git(p, &["commit", "--allow-empty", "-m", "first"]);
        git(
            p,
            &[
                "remote",
                "add",
                "upstream",
                "https://github.com/example/test.git",
            ],
        );
        git(
            p,
            &["remote", "add", "origin", "https://github.com/me/test.git"],
        );
        git(p, &["worktree", "add", "-b", "agent/feature", "linked"]);
        git(p, &["config", "branch.agent/feature.remote", "upstream"]);
        git(
            p,
            &["config", "branch.agent/feature.merge", "refs/heads/main"],
        );
        git(p, &["config", "branch.agent/feature.pushRemote", "origin"]);
        let (tips, limited) = read(p, &[named("upstream"), named("origin")]).unwrap();
        assert_eq!(tips.len(), 2);
        assert!(!limited);
        let linked = tips.iter().find(|t| t.branch == "agent/feature").unwrap();
        assert_eq!(linked.subject, "first");
        assert!(linked.checkout.as_ref().unwrap().ends_with("linked"));
        assert_eq!(
            linked.remote,
            Some((named("origin"), "agent/feature".into()))
        );
    }
}
