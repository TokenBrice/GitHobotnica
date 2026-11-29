//! Finds a GitHub token the user already has.

use gitcomet_core::process::background_command;
use std::fmt;
use std::io;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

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

pub struct SecretToken(Secret);

enum Secret {
    Value(Vec<u8>),
    Unavailable(String),
}

impl SecretToken {
    pub(crate) fn new(value: String) -> Self {
        Self(Secret::Value(value.into_bytes()))
    }

    pub(crate) fn expose(&self) -> &str {
        match &self.0 {
            Secret::Value(bytes) => std::str::from_utf8(bytes)
                .expect("token came from a String")
                .trim(),
            Secret::Unavailable(_) => "",
        }
    }

    pub(crate) fn discovery_error(&self) -> Option<&str> {
        match &self.0 {
            Secret::Value(_) => None,
            Secret::Unavailable(error) => Some(error),
        }
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl fmt::Display for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl Drop for SecretToken {
    fn drop(&mut self) {
        if let Secret::Value(bytes) = &mut self.0 {
            bytes.fill(0);
            std::hint::black_box(bytes.as_slice());
        }
    }
}

pub struct Token {
    pub value: SecretToken,
    pub source: TokenSource,
}

/// The first token found in the environment, gh, or Git's stored credentials.
/// Runs commands, so call it off the UI thread.
pub fn discover() -> Option<Token> {
    for name in ["GH_TOKEN", "GITHUB_TOKEN"] {
        if let Ok(value) = std::env::var(name)
            && let Some(value) = clean_token(value)
        {
            return Some(Token {
                value,
                source: TokenSource::Environment(name),
            });
        }
    }
    let mut timed_out = Vec::new();
    for (source, read) in [
        (
            TokenSource::GitHubCli,
            from_gh as fn() -> io::Result<Option<SecretToken>>,
        ),
        (TokenSource::GitCredentials, from_git_credentials),
    ] {
        match read() {
            Ok(Some(value)) => return Some(Token { value, source }),
            Err(error) if error.kind() == io::ErrorKind::TimedOut => timed_out.push(source),
            _ => {}
        }
    }
    // The account check already presents any viewer failure in its sign-in UI.
    timed_out.first().copied().map(|source| {
        let sources = timed_out
            .into_iter()
            .map(TokenSource::describe)
            .collect::<Vec<_>>();
        Token {
            value: SecretToken(Secret::Unavailable(format!(
                "Timed out after 5 seconds waiting for {}.",
                sources.join(" and ")
            ))),
            source,
        }
    })
}

fn clean_token(value: String) -> Option<SecretToken> {
    let token = SecretToken::new(value);
    let value = token.expose();
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_graphic())).then_some(token)
}

fn from_gh() -> io::Result<Option<SecretToken>> {
    let mut command = background_command("gh");
    command
        .env("GH_PROMPT_DISABLED", "1")
        .args(["auth", "token", "--hostname", "github.com"]);
    Ok(credential_output(command, None)?.and_then(clean_token))
}

fn git_credentials_command(workdir: &Path) -> io::Result<Command> {
    let mut command = crate::git::git(workdir);
    command
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_CONFIG")
        // A regular file cannot be a repository, even when TMPDIR points into one.
        .arg("--git-dir")
        .arg(std::env::current_exe()?)
        .args(["credential", "fill"]);
    Ok(command)
}

fn from_git_credentials() -> io::Result<Option<SecretToken>> {
    let command = git_credentials_command(&std::env::temp_dir())?;
    let output = credential_output(command, Some(b"protocol=https\nhost=github.com\n\n"))?;
    Ok(output.and_then(|output| {
        let output = SecretToken::new(output);
        password_of(output.expose()).and_then(|password| clean_token(password.to_string()))
    }))
}

fn credential_output(command: Command, input: Option<&[u8]>) -> io::Result<Option<String>> {
    let output = crate::git::bounded_output(command, input, Duration::from_secs(5))?;
    if !output.status.success() {
        return Ok(None);
    }
    Ok(String::from_utf8(output.stdout).ok())
}

fn password_of(credential: &str) -> Option<&str> {
    credential
        .lines()
        .find_map(|line| line.strip_prefix("password="))
        .filter(|password| !password.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_line_is_the_token() {
        let filled = "protocol=https\nhost=github.com\nusername=octo\npassword=gho_abc\n";
        assert_eq!(password_of(filled), Some("gho_abc"));
        assert_eq!(password_of("protocol=https\n"), None);
    }

    #[cfg(unix)]
    #[test]
    fn repository_credential_helpers_are_ignored() {
        let repo = tempfile::tempdir().unwrap();
        let workdir = repo.path();
        let mut init = crate::git::git(workdir);
        init.arg("init");
        assert!(
            crate::git::bounded_output(init, None, Duration::from_secs(5))
                .unwrap()
                .status
                .success()
        );

        let global_config = workdir.join("empty-global-config");
        std::fs::write(&global_config, "").unwrap();
        let mut configure = crate::git::git(workdir);
        configure.args([
            "config",
            "--local",
            "credential.helper",
            "!f() { echo username=fixture; echo password=fixture; }; f",
        ]);
        assert!(
            crate::git::bounded_output(configure, None, Duration::from_secs(5))
                .unwrap()
                .status
                .success()
        );

        let isolated = |mut command: Command| {
            command
                .env("GIT_CONFIG_GLOBAL", &global_config)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env_remove("GIT_CONFIG_COUNT")
                .env_remove("GIT_CONFIG_PARAMETERS");
            credential_output(command, Some(b"protocol=https\nhost=github.com\n\n")).unwrap()
        };
        let mut local = crate::git::git(workdir);
        local.args(["credential", "fill"]);
        assert_eq!(
            isolated(local).as_deref().and_then(password_of),
            Some("fixture")
        );
        assert!(isolated(git_credentials_command(workdir).unwrap()).is_none());
    }

    #[test]
    fn token_formatting_is_redacted_and_rejects_header_injection() {
        let token = clean_token("  gho_abc\n".into()).unwrap();
        assert_eq!(token.expose(), "gho_abc");
        assert_eq!(token.to_string(), "[redacted]");
        assert_eq!(format!("{token:?}"), "[redacted]");
        assert!(clean_token("x\r\nHeader: x".into()).is_none());
    }
}
