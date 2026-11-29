//! Which GitHub repositories a local repository's remotes point at.

use crate::api::RepoRef;
use gitcomet_state::model::{AppState, RepoId};

/// A remote on github.com.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubRemote {
    pub remote: String,
    pub repo: RepoRef,
    /// The branch the remote's HEAD names, when known.
    pub default_branch: Option<String>,
}

/// The repository's GitHub remotes, in the order the GitHub CLI prefers them:
/// `upstream`, `github`, `origin`, then the rest by name.
pub fn github_remotes(state: &AppState, repo_id: RepoId) -> Vec<GitHubRemote> {
    let Some(repo) = state.repos.iter().find(|repo| repo.id == repo_id) else {
        return Vec::new();
    };
    let Some(remotes) = repo.remotes.ready() else {
        return Vec::new();
    };
    let mut found: Vec<GitHubRemote> = remotes
        .iter()
        .filter_map(|remote| {
            if remote.name.starts_with('-') {
                return None;
            }
            let repo = parse_github_url(remote.url.as_deref()?)?;
            let default_branch = remote.default_branch.as_ref().map(|branch| {
                branch
                    .strip_prefix(&format!("{}/", remote.name))
                    .unwrap_or(branch)
                    .to_string()
            });
            Some(GitHubRemote {
                remote: remote.name.clone(),
                repo,
                default_branch,
            })
        })
        .collect();
    found.sort_by(|a, b| (rank(&a.remote), &a.remote).cmp(&(rank(&b.remote), &b.remote)));
    found
}

fn rank(remote: &str) -> u8 {
    match remote {
        "upstream" => 0,
        "github" => 1,
        "origin" => 2,
        _ => 3,
    }
}

/// The GitHub repository a remote URL names: HTTPS, SSH, scp-like
/// (`git@github.com:owner/repo.git`) and `git://` forms.
pub fn parse_github_url(url: &str) -> Option<RepoRef> {
    let url = url.trim().split(['?', '#']).next()?;
    if url
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte == b'\\')
    {
        return None;
    }
    let path = match url.split_once("://") {
        Some((scheme, rest)) => {
            if !matches!(
                scheme.to_ascii_lowercase().as_str(),
                "https" | "http" | "ssh" | "git" | "git+ssh"
            ) {
                return None;
            }
            // Validate the authority without letting URL path normalization hide traversal.
            let parsed = url::Url::parse(url).ok()?;
            if !is_github_host(parsed.host_str()?) {
                return None;
            }
            rest.split_once('/')?.1
        }
        None => {
            // scp-like: [user@]host:path
            let (authority, path) = url.split_once(':')?;
            let host = authority.rsplit('@').next()?;
            is_github_host(host).then_some(path)?
        }
    };
    let (owner, name) = path.trim_matches('/').split_once('/')?;
    let name = match name.get(name.len().saturating_sub(4)..) {
        Some(suffix) if suffix.eq_ignore_ascii_case(".git") => &name[..name.len() - 4],
        _ => name,
    };
    if owner.is_empty()
        || !owner
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        || name.is_empty()
        || matches!(name, "." | "..")
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return None;
    }
    Some(RepoRef::new(owner, name))
}

fn is_github_host(host: &str) -> bool {
    matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com" | "www.github.com" | "ssh.github.com"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(url: &str) -> Option<String> {
        parse_github_url(url).map(|repo| repo.slug())
    }

    #[test]
    fn every_url_form_github_hands_out_parses() {
        for url in [
            "https://github.com/octo/hello.git",
            "https://github.com/octo/hello",
            "https://user@github.com/octo/hello/",
            "http://www.github.com/octo/hello.git",
            "git@github.com:octo/hello.git",
            "org-123@github.com:octo/hello",
            "ssh://git@github.com/octo/hello.git",
            "ssh://git@ssh.github.com:443/octo/hello.git",
            "git://github.com/octo/hello.git",
            "git+ssh://git@github.com/octo/hello.GiT?query#fragment",
            "git@github.com:octo/hello.GIT#fragment",
        ] {
            assert_eq!(parsed(url).as_deref(), Some("octo/hello"), "{url}");
        }
    }

    #[test]
    fn other_hosts_and_paths_are_not_github_repositories() {
        for url in [
            "https://gitlab.com/octo/hello.git",
            "git@example.com:octo/hello.git",
            "https://github.com/octo",
            "https://github.com/octo/hello/tree/main",
            "/home/me/src/hello",
            "ftp://github.com/octo/hello",
            "https://github.com:invalid/octo/hello",
            "https://github.com/octo/..",
            "git@github.com:octo/.git",
            "git@github.com:octo/..git",
            "https://github.com/octo/../hello",
            "https://github.com/oct_o/hello",
            "https://github.com/octo/hello%2Fworld",
            "https://github.com/octo/hello\\world",
        ] {
            assert_eq!(parsed(url), None, "{url}");
        }
    }
}
