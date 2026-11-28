//! The signed-in GitHub account, shared by every window, and a helper for
//! running blocking API calls off the UI thread.

use crate::api::Client;
use crate::auth::{self, TokenSource};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{App, Context, Entity, Global, Task};

const NO_TOKEN: &str = "No GitHub login found. Run \"gh auth login\" in a terminal, or set GH_TOKEN, then check again.";

#[derive(Clone)]
pub enum Account {
    Checking,
    SignedIn {
        client: Client,
        login: String,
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
    pub fn client(&self) -> Option<Client> {
        match &self.account {
            Account::SignedIn { client, .. } => Some(client.clone()),
            _ => None,
        }
    }

    /// Looks for a token again and asks GitHub who it belongs to.
    pub fn check(&mut self, cx: &mut Context<Self>) {
        self.account = Account::Checking;
        cx.notify();
        self._check = Some(cx.spawn(async move |this, cx| {
            let account = cx
                .background_executor()
                .spawn(async move {
                    let Some(token) = auth::discover() else {
                        return Account::SignedOut(NO_TOKEN.to_string());
                    };
                    let client = Client::new(token.value);
                    match client.viewer() {
                        Ok(login) => Account::SignedIn {
                            client,
                            login,
                            source: token.source,
                        },
                        Err(error) => Account::SignedOut(format!(
                            "The token from {} did not work. {error}",
                            token.source.describe()
                        )),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let ready = matches!(account, Account::SignedIn { .. });
                this.account = account;
                cx.notify();
                if ready {
                    crate::commit_details::account_ready();
                }
            });
        }));
    }
}

/// The signed-in client, if the account was checked already; never starts a check.
pub fn client(cx: &App) -> Option<Client> {
    cx.try_global::<GitHubGlobal>()?.0.read(cx).client()
}

/// Runs `work` on the background executor, then `done` with its result on the
/// UI thread, unless the view is gone by then.
pub fn spawn_work<V: 'static, R: Send + 'static>(
    cx: &mut Context<V>,
    work: impl FnOnce() -> R + Send + 'static,
    done: impl FnOnce(&mut V, R, &mut Context<V>) + 'static,
) {
    cx.spawn(async move |this, cx| {
        let result = cx.background_executor().spawn(async move { work() }).await;
        let _ = this.update(cx, |this, cx| done(this, result, cx));
    })
    .detach();
}
