//! Marks can change between paint, click, and invocation of a menu action.
//! Resolve their keys against the current account, worktree and remote list.

use super::*;

#[derive(Clone, Copy)]
enum Command {
    Pull,
    Actions,
    Web,
    Copy,
}

impl CommitMarks {
    fn target_is_checks(&self, target: &MarkTarget, oid: &str) -> Option<bool> {
        let has = |key: String| {
            target
                .keys
                .iter()
                .any(|candidate| candidate.as_ref() == key)
        };
        if let Some((source, _)) = &self.checks
            && has(source.key("checks", oid))
        {
            return Some(true);
        }
        self.pull
            .as_ref()
            .filter(|pull| has(pull.source.key("pull", pull.number)))
            .map(|_| false)
    }
}

impl CommitDetails {
    fn current_marks(
        &self,
        context: &RepositoryViewContext,
        oid: &str,
        cx: &App,
    ) -> Option<CommitMarks> {
        context.window.check(&context.repository, cx).ok()?;
        let app = context.window.state(cx).ok()?;
        let repo_id = context.repository.repo_id();
        if app.active_repo != Some(repo_id) {
            return None;
        }
        let candidates = freshness::candidates(&app, repo_id);
        let workdir = context.repository.workdir();
        let state = self.lock();
        if state
            .notifiers
            .get(&context.window.id())?
            .visible
            .as_deref()
            != Some(workdir)
            || *state.repos.peek(workdir)?.candidates != candidates
        {
            return None;
        }
        let key = (workdir.to_path_buf(), oid.to_string());
        Some(state.pulls.peek(&key)?.marks.clone())
    }

    pub(super) fn mark_click(
        &self,
        context: &RepositoryViewContext,
        commit: &CommitId,
        target: &MarkTarget,
        cx: &mut App,
    ) {
        if delivery::click(context, commit, target, cx) {
            return;
        }
        let oid = commit.as_ref().to_ascii_lowercase();
        let Some(marks) = self.current_marks(context, &oid, cx) else {
            return;
        };
        match marks.target_is_checks(target, &oid) {
            Some(true) => open_actions(context, &marks, &oid, cx),
            Some(false) => open_pull(context, &marks, cx),
            None => {}
        }
    }

    pub(super) fn mark_menu(
        &self,
        context: &RepositoryViewContext,
        commit: &Commit,
        target: &MarkTarget,
        cx: &App,
    ) -> Vec<HostedMenuItem> {
        let oid = commit.id.as_ref().to_ascii_lowercase();
        let Some(marks) = self.current_marks(context, &oid, cx) else {
            return Vec::new();
        };
        let Some(checks) = marks.target_is_checks(target, &oid) else {
            return Vec::new();
        };
        let session = self.latest_client().map(|client| client.session());
        let action = |label: String, command: Command| {
            let details = self.clone();
            let context = context.clone();
            let marks = marks.clone();
            let oid = oid.clone();
            HostedMenuItem::action(HostedAction::new(label, move |cx| {
                if details.latest_client().map(|client| client.session()) == session
                    && details.current_marks(&context, &oid, cx).as_ref() == Some(&marks)
                {
                    match command {
                        Command::Pull => open_pull(&context, &marks, cx),
                        Command::Actions => open_actions(&context, &marks, &oid, cx),
                        Command::Web => {
                            if let Some(pull) = &marks.pull {
                                util::open_https_url(&context.window, &pull.url, cx);
                            }
                        }
                        Command::Copy => {
                            let source = if checks {
                                marks.actions_source()
                            } else {
                                marks.pull.as_ref().map(|pull| &pull.source)
                            };
                            if let Some(source) = source {
                                let permalink = format!("{}/commit/{oid}", source.repo.web_url());
                                clipboard::write_text(cx, permalink, CopySource::Extension);
                            }
                        }
                    }
                }
            }))
        };
        let mut items = Vec::new();
        if let Some(pull) = &marks.pull {
            items.push(
                action(
                    format!("Open PR #{} in GitHobotnica", pull.number),
                    Command::Pull,
                )
                .with_icon(ui::ICON_PULL),
            );
            items.push(action("Open PR on GitHub".into(), Command::Web));
        }
        items.push(
            action("Copy GitHub Permalink".into(), Command::Copy)
                .with_tooltip("Copies a link to this commit on GitHub"),
        );
        let actions = action("View Actions runs for commit".into(), Command::Actions)
            .with_icon(ui::ICON_ACTIONS);
        if checks {
            items.insert(0, actions);
        } else {
            items.push(actions);
        }
        items
    }
}

fn open_pull(context: &RepositoryViewContext, marks: &CommitMarks, cx: &mut App) {
    if let Some(pull) = &marks.pull {
        router::show_pull(
            &context.window,
            &context.repository,
            Open {
                remote: Some(pull.source.remote.clone()),
                number: pull.number,
            },
            cx,
        );
    }
}

fn open_actions(context: &RepositoryViewContext, marks: &CommitMarks, oid: &str, cx: &mut App) {
    if let Some(source) = marks.actions_source() {
        router::show_commit_actions(
            &context.window,
            &context.repository,
            Some(source.remote.clone()),
            oid.to_string(),
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcomet_extension_api::MarkEdge;

    #[test]
    fn stale_mark_keys_do_not_fall_back_to_a_new_remote_or_commit() {
        let source = Source {
            remote: "origin".into(),
            repo: RepoRef::new("owner", "repo"),
        };
        let mut marks = CommitMarks {
            pull: None,
            checks: Some((source.clone(), CheckOutcome::Passed)),
        };
        let target = MarkTarget::new(MarkEdge::Trailing, 0..1)
            .with_keys([source.key("checks", "abc").into()]);
        assert_eq!(marks.target_is_checks(&target, "abc"), Some(true));
        assert_eq!(marks.target_is_checks(&target, "def"), None);
        marks.checks.as_mut().unwrap().0.repo = RepoRef::new("other", "repo");
        assert_eq!(marks.target_is_checks(&target, "abc"), None);
        marks.checks = None;
        assert_eq!(marks.target_is_checks(&target, "abc"), None);
    }
}
