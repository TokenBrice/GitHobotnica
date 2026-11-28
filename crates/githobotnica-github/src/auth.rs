//! Finds a GitHub token the user already has: there is no sign-in of our own.

use std::io::Write;
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenSource {
    Environment(&'static str),
    GitHubCli,
    GitCredentials,
}

impl TokenSource {
    pub fn describe(self) -> String {
        match self {
            Self::Environment(name) => format!("the {name} environment variable"),
            Self::GitHubCli => "the GitHub CLI (gh)".to_string(),
            Self::GitCredentials => "Git's credential helper".to_string(),
        }
    }
}

pub struct Token {
    pub value: String,
    pub source: TokenSource,
}

/// The first token found: `GH_TOKEN`, `GITHUB_TOKEN`, the GitHub CLI's
/// login, then Git's stored credentials for github.com. Runs commands, so call
/// it off the UI thread.
pub fn discover() -> Option<Token> {
    for name in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(value) = std::env::var(name)
            && !value.trim().is_empty()
        {
            return Some(Token {
                value: value.trim().to_string(),
                source: TokenSource::Environment(name),
            });
        }
    }
    if let Some(value) = from_gh() {
        return Some(Token {
            value,
            source: TokenSource::GitHubCli,
        });
    }
    from_git_credentials().map(|value| Token {
        value,
        source: TokenSource::GitCredentials,
    })
}

fn from_gh() -> Option<String> {
    let output = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let token = String::from_utf8(output.stdout).ok()?.trim().to_string();
    (!token.is_empty()).then_some(token)
}

fn from_git_credentials() -> Option<String> {
    let mut child = Command::new("git")
        .args(["credential", "fill"])
        // Never prompt: a helper with nothing stored should just say no.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GCM_INTERACTIVE", "never")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    child
        .stdin
        .take()?
        .write_all(b"protocol=https\nhost=github.com\n\n")
        .ok()?;
    let output = child.wait_with_output().ok()?;
    if !output.status.success() {
        return None;
    }
    password_of(&String::from_utf8(output.stdout).ok()?)
}

fn password_of(credential: &str) -> Option<String> {
    credential
        .lines()
        .find_map(|line| line.strip_prefix("password="))
        .map(str::to_string)
        .filter(|password| !password.is_empty())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_password_line_is_the_token() {
        let filled = "protocol=https\nhost=github.com\nusername=octo\npassword=gho_abc\n";
        assert_eq!(super::password_of(filled).as_deref(), Some("gho_abc"));
        assert_eq!(super::password_of("protocol=https\n"), None);
    }
}
