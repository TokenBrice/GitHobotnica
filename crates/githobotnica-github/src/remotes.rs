//! Which GitHub repositories a local repository's remotes point at.

use gitcomet_state::model::{AppState, RepoId};
use std::sync::OnceLock;

pub use crate::api::RepoRef;

/// A GitHub remote.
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
    let (host, path, ssh) = match url.split_once("://") {
        Some((scheme, rest)) => {
            let scheme = scheme.to_ascii_lowercase();
            if !matches!(
                scheme.as_str(),
                "https" | "http" | "ssh" | "git" | "git+ssh"
            ) {
                return None;
            }
            // Validate the authority without letting URL normalization hide traversal.
            let parsed = url::Url::parse(url).ok()?;
            (
                parsed.host_str()?.to_ascii_lowercase(),
                rest.split_once('/')?.1,
                matches!(scheme.as_str(), "ssh" | "git+ssh"),
            )
        }
        None => {
            let (authority, path) = url.split_once(':')?;
            (
                authority.rsplit('@').next()?.to_ascii_lowercase(),
                path,
                true,
            )
        }
    };
    let host = if ssh {
        ssh_hostname(&host, ssh_config()).unwrap_or(&host)
    } else {
        &host
    };
    let host = github_hostname(host, configured_host().as_deref())?;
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
    Some(RepoRef {
        host,
        owner: owner.into(),
        name: name.into(),
    })
}

pub(crate) fn configured_host() -> Option<String> {
    let host = std::env::var("GH_HOST").ok()?.to_ascii_lowercase();
    valid_hostname(&host).then_some(host)
}

fn valid_hostname(host: &str) -> bool {
    host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

fn github_hostname(host: &str, configured: Option<&str>) -> Option<String> {
    let host = host.to_ascii_lowercase();
    match host.as_str() {
        "github.com" | "www.github.com" | "ssh.github.com" => Some("github.com".to_string()),
        host if valid_hostname(host)
            && (host
                .strip_suffix(".ghe.com")
                .is_some_and(|tenant| !tenant.contains('.'))
                || configured == Some(host)) =>
        {
            Some(host.to_string())
        }
        _ => None,
    }
}

fn ssh_config() -> &'static str {
    static CONFIG: OnceLock<String> = OnceLock::new();
    CONFIG.get_or_init(|| {
        std::env::home_dir()
            .and_then(|home| std::fs::read_to_string(home.join(".ssh/config")).ok())
            .unwrap_or_default()
    })
}

fn ssh_hostname<'a>(alias: &str, config: &'a str) -> Option<&'a str> {
    // shortcut: direct Host blocks are supported, expand if Match or Include aliases are needed.
    let mut matching = true;
    for line in config.lines() {
        let line = line.split('#').next()?.trim();
        let Some((key, value)) = line.split_once(|ch: char| ch == '=' || ch.is_ascii_whitespace())
        else {
            continue;
        };
        let value = value
            .trim_start_matches(|ch: char| ch == '=' || ch.is_ascii_whitespace())
            .trim();
        if key.eq_ignore_ascii_case("Host") {
            let mut positive = false;
            let mut negative = false;
            for pattern in value.split_whitespace().map(|word| word.trim_matches('"')) {
                if let Some(pattern) = pattern.strip_prefix('!') {
                    negative |= host_matches(&pattern.to_ascii_lowercase(), alias);
                } else {
                    positive |= host_matches(&pattern.to_ascii_lowercase(), alias);
                }
            }
            matching = positive && !negative;
        } else if key.eq_ignore_ascii_case("Match") {
            matching = false;
        } else if matching && key.eq_ignore_ascii_case("HostName") {
            let host = value.trim_matches('"');
            if valid_hostname(host) {
                return Some(host);
            }
        }
    }
    None
}

fn host_matches(pattern: &str, host: &str) -> bool {
    let (mut pattern, mut host) = (pattern.as_bytes(), host.as_bytes());
    let mut star = None;
    while let Some((&byte, rest)) = host.split_first() {
        match pattern.split_first() {
            Some((&b'*', suffix)) => {
                star = Some((suffix, host));
                pattern = suffix;
            }
            Some((&expected, suffix)) if expected == byte || expected == b'?' => {
                pattern = suffix;
                host = rest;
            }
            _ => match &mut star {
                Some((suffix, remaining)) if !remaining.is_empty() => {
                    *remaining = &remaining[1..];
                    (pattern, host) = (suffix, remaining);
                }
                _ => return false,
            },
        }
    }
    pattern.iter().all(|byte| *byte == b'*')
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
    fn ssh_aliases_and_enterprise_hosts() {
        let config = "Host !github-private github-*\n HostName github.com\nHost github-private\n HostName=tenant.ghe.com";
        assert_eq!(ssh_hostname("github-work", config), Some("github.com"));
        assert_eq!(
            ssh_hostname("github-private", config),
            Some("tenant.ghe.com")
        );
        assert_eq!(ssh_hostname("elsewhere", config), None);
        let repo = parse_github_url("ssh://tenant@tenant.ghe.com/owner/repo").unwrap();
        assert_eq!(repo.web_root(), "https://tenant.ghe.com");
        assert_eq!(repo.api_root(), "https://api.tenant.ghe.com");
        assert_eq!(
            github_hostname("git.corp.example", Some("git.corp.example")).as_deref(),
            Some("git.corp.example")
        );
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
