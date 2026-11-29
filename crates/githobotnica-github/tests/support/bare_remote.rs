use crate::api::RepoRef;
use crate::git::{PullRevision, commits_between, fetch_branch, fetch_pull, switch_to};
use crate::remotes::GitHubRemote;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

pub(super) fn git(at: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(at)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["-c", "protocol.file.allow=always"])
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
        ])
        .args(["-c", "commit.gpgSign=false", "-c", "core.hooksPath="])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

struct BareRemote {
    _dir: TempDir,
    remote: PathBuf,
    source: PathBuf,
    client: PathBuf,
    base: String,
}

impl BareRemote {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        let source = dir.path().join("source");
        let client = dir.path().join("client");
        git(
            dir.path(),
            &[
                "init",
                "--bare",
                "--initial-branch=main",
                remote.to_str().unwrap(),
            ],
        );
        git(
            dir.path(),
            &["init", "--initial-branch=main", source.to_str().unwrap()],
        );
        git(&source, &["commit", "--allow-empty", "-m", "base"]);
        let base = git(&source, &["rev-parse", "HEAD"]);
        git(&source, &["push", remote.to_str().unwrap(), "main"]);
        git(
            dir.path(),
            &["clone", remote.to_str().unwrap(), client.to_str().unwrap()],
        );
        git(&client, &["config", "protocol.https.allow", "never"]);
        git(&client, &["config", "protocol.file.allow", "always"]);
        Self {
            _dir: dir,
            remote,
            source,
            client,
            base,
        }
    }

    fn publish_topic(&self) -> String {
        git(&self.source, &["switch", "-c", "topic"]);
        std::fs::write(self.source.join("change"), "from the remote\n").unwrap();
        git(&self.source, &["add", "change"]);
        git(&self.source, &["commit", "-m", "remote change"]);
        git(
            &self.source,
            &[
                "push",
                self.remote.to_str().unwrap(),
                "topic",
                "HEAD:refs/pull/123/head",
            ],
        );
        git(&self.source, &["rev-parse", "HEAD"])
    }
}

#[test]
fn fetched_topic_fast_forwards_and_diverged_checkout_preserves_local_work() {
    let fixture = BareRemote::new();
    let head = fixture.publish_topic();
    let workdir = &fixture.client;
    git(workdir, &["branch", "topic"]);
    git(workdir, &["switch", "-c", "local-topic"]);
    git(workdir, &["commit", "--allow-empty", "-m", "local work"]);
    let local = git(workdir, &["rev-parse", "HEAD"]);

    fetch_branch(workdir, "origin", "topic").unwrap();
    switch_to(workdir, "topic", "refs/remotes/origin/topic", None).unwrap();
    assert_eq!(git(workdir, &["branch", "--show-current"]), "topic");
    assert_eq!(git(workdir, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        std::fs::read_to_string(workdir.join("change")).unwrap(),
        "from the remote\n"
    );

    let error = switch_to(workdir, "local-topic", "refs/remotes/origin/topic", None).unwrap_err();
    assert!(error.contains("diverged"), "{error}");
    assert_eq!(
        git(workdir, &["rev-parse", "refs/heads/local-topic"]),
        local
    );
    assert_eq!(git(workdir, &["branch", "--show-current"]), "topic");
    assert_eq!(git(workdir, &["rev-parse", "HEAD"]), head);
}

#[test]
fn option_like_names_are_rejected_before_fetch_or_checkout() {
    let fixture = BareRemote::new();
    let workdir = &fixture.client;
    assert!(fetch_branch(workdir, "--upload-pack=invalid", "main").is_err());
    assert!(fetch_branch(workdir, "origin", "--dry-run").is_err());
    assert!(switch_to(workdir, "--detach", &fixture.base, None).is_err());
    assert!(switch_to(workdir, "topic", "--help", None).is_err());
    assert!(commits_between(workdir, "--all", "HEAD").is_empty());
    assert_eq!(git(workdir, &["branch", "--show-current"]), "main");
    assert_eq!(git(workdir, &["rev-parse", "HEAD"]), fixture.base);
}

#[test]
fn fetched_pull_uses_local_commits_after_remote_disappears() {
    let fixture = BareRemote::new();
    let head = fixture.publish_topic();
    let remote = GitHubRemote {
        remote: "origin".into(),
        repo: RepoRef::new("fixture", "project"),
        default_branch: None,
    };
    let revision = PullRevision {
        base_branch: "main".into(),
        base_oid: fixture.base.clone(),
        head_oid: head.clone(),
    };
    let commits = fetch_pull(&fixture.client, &remote, 123, &revision, "fixture-token").unwrap();
    assert_eq!(commits.head, head);
    assert_eq!(commits.merge_base, fixture.base);
    std::fs::rename(&fixture.remote, fixture.remote.with_extension("offline")).unwrap();
    assert_eq!(
        fetch_pull(&fixture.client, &remote, 123, &revision, "fixture-token").unwrap(),
        commits
    );
}

#[test]
fn commit_range_caps_to_newest_hundred_and_keeps_control_characters() {
    let fixture = BareRemote::new();
    let workdir = &fixture.source;
    let body = "A body with \u{1e}record and \u{1f}unit separators.";
    for index in 1..=102 {
        let subject = format!("Change {index:03}");
        if index == 3 {
            git(
                workdir,
                &["commit", "--allow-empty", "-m", &subject, "-m", body],
            );
        } else {
            git(workdir, &["commit", "--allow-empty", "-m", &subject]);
        }
    }
    let entries = commits_between(workdir, &fixture.base, "HEAD");
    assert_eq!(entries.len(), 100);
    assert_eq!(
        entries.first().unwrap(),
        &("Change 003".into(), body.into())
    );
    assert_eq!(
        entries.last().unwrap(),
        &("Change 102".into(), String::new())
    );
}

#[test]
fn review_worktree_preserves_the_original_checkout_when_the_head_changes() {
    let fixture = BareRemote::new();
    let head = fixture.publish_topic();
    let original = fixture.source.with_file_name("review-123");
    git(
        &fixture.source,
        &[
            "worktree",
            "add",
            "--detach",
            original.to_str().unwrap(),
            &fixture.base,
        ],
    );
    assert_eq!(
        crate::git::review_worktree(&fixture.source, original.clone(), &fixture.base).unwrap(),
        (original.clone(), true)
    );

    let (next, reuse) =
        crate::git::review_worktree(&fixture.source, original.clone(), &head).unwrap();
    assert!(!reuse);
    assert_eq!(
        next,
        original.with_file_name(format!("review-123-{}", &head[..12]))
    );
    assert_eq!(git(&original, &["rev-parse", "HEAD"]), fixture.base);
    git(
        &fixture.source,
        &["worktree", "add", "--detach", next.to_str().unwrap(), &head],
    );
    assert_eq!(
        crate::git::review_worktree(&fixture.source, original, &head).unwrap(),
        (next, true)
    );
}
