//! Git tracking is a local observation. Only Activity compares against GitHub.
use super::*;
use gitcomet_core::domain::{Branch, UpstreamDivergence};
use gitcomet_state::model::RepoState;

#[derive(Default)]
pub(super) struct Delivery {
    branches: Option<Arc<Vec<Branch>>>,
    head: Option<String>,
    current: Option<Branch>,
}

impl Delivery {
    pub(super) fn update(&mut self, repo: &RepoState) -> bool {
        let branch = repo.head_branch.ready();
        let branches = repo.branches.ready();
        if branch == self.head.as_ref()
            && match (&self.branches, branches) {
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                (None, None) => true,
                _ => false,
            }
        {
            return false;
        }
        self.head = branch.cloned();
        self.branches = branches.cloned();
        let next = branch
            .zip(branches)
            .and_then(|(head, branches)| branches.iter().find(|branch| &branch.name == head))
            .cloned();
        let changed = self.current != next;
        self.current = next;
        changed
    }

    pub(super) fn annotate(
        &self,
        mut row: HistoryRowAnnotation,
        context: &RepositoryViewContext,
        id: &CommitId,
        cx: &App,
    ) -> HistoryRowAnnotation {
        let Some(branch) = self.current.as_ref().filter(|b| &b.target == id) else {
            return row;
        };
        let theme = context.window.theme(cx);
        if let Some(url) = linked_thread(context, &branch.name, cx) {
            row = row.with_leading(
                RowMark::new(rgb_to_hsla(theme.colors.accent.foreground))
                    .with_key(url)
                    .with_label("Thread")
                    .with_glyph(RowGlyph::Icon("icons/link.svg".into()))
                    .with_tooltip(format!(
                        "Open the Hobotnica thread linked to {}",
                        branch.name
                    )),
            );
        }
        let (label, tooltip) = match (&branch.upstream, branch.divergence) {
            (Some(upstream), Some(divergence)) => (
                summary(divergence),
                format!(
                    "Compared with {}/{} at last fetch. Open Activity to check GitHub.",
                    upstream.remote, upstream.branch
                ),
            ),
            (None, _) => (
                "No upstream".to_owned(),
                "No tracking branch configured. Open Activity to check GitHub.".to_owned(),
            ),
            _ => return row,
        };
        row.with_leading(
            RowMark::new(rgb_to_hsla(theme.colors.foreground.secondary))
                .with_key("branch-delivery")
                .with_label(label)
                .with_tooltip(tooltip),
        )
    }
}

fn summary(divergence: UpstreamDivergence) -> String {
    match (divergence.ahead, divergence.behind) {
        (0, 0) => "In sync".into(),
        (ahead, 0) => format!("{ahead} ahead"),
        (0, behind) => format!("{behind} behind"),
        (ahead, behind) => format!("↑{ahead} ↓{behind}"),
    }
}

fn linked_thread(context: &RepositoryViewContext, branch: &str, cx: &App) -> Option<String> {
    let handoff = cx
        .try_global::<crate::hobotnica::Handoffs>()?
        .0
        .get(&context.repository)?;
    if handoff.branch.as_deref() != Some(branch) {
        return None;
    }
    crate::activity::thread_url(handoff.thread_id.as_deref()?)
}

pub(super) fn click(
    context: &RepositoryViewContext,
    id: &CommitId,
    target: &MarkTarget,
    cx: &mut App,
) -> bool {
    let host = &context.window;
    if target
        .keys
        .iter()
        .any(|key| key.as_ref() == "branch-delivery")
    {
        crate::activity::show(host, &context.repository, cx);
        return true;
    }
    if !target
        .keys
        .iter()
        .any(|key| key.starts_with("hobotnica://thread/"))
    {
        return false;
    }
    // Never open a URL taken from a rendered mark. Resolve its binding again.
    if host.check(&context.repository, cx).is_ok()
        && let Ok(state) = host.state(cx)
        && let Some(repo) = state
            .repos
            .iter()
            .find(|repo| repo.id == context.repository.repo_id())
        && repo.head_commit_id().as_ref() == Some(id)
        && let Some(branch) = repo.head_branch.ready()
        && let Some(url) = linked_thread(context, branch, cx)
        && target.keys.iter().any(|key| key.as_ref() == url)
    {
        let _ = host.open_url(&url, cx);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn describes_fetched_divergence_without_claiming_a_push() {
        let label = |ahead, behind| summary(UpstreamDivergence { ahead, behind });
        assert_eq!(label(0, 0), "In sync");
        assert_eq!(label(2, 0), "2 ahead");
        assert_eq!(label(0, 1), "1 behind");
        assert_eq!(label(1, 2), "↑1 ↓2");
    }
}
