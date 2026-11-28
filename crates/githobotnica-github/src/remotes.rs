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
    let url = url.trim();
    let path = match url.split_once("://") {
        Some((_, rest)) => {
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit('@').next()?;
            let host = host.split(':').next()?;
            is_github_host(host).then_some(path)?
        }
        None => {
            // scp-like: [user@]host:path
            let (authority, path) = url.split_once(':')?;
            let host = authority.rsplit('@').next()?;
            is_github_host(host).then_some(path)?
        }
    };
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let name = parts.next()?;
    if parts.next().is_some() || owner.is_empty() || name.is_empty() {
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
        ] {
            assert_eq!(parsed(url), None, "{url}");
        }
    }
}
