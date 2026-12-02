use super::*;
use gitcomet_extension_api::{
    HistoryAnnotator, HistoryRowAnnotation, HostedMenuItem, MarkTarget, RepositoryViewContext,
};
use lru::LruCache;
use std::{cell::RefCell, num::NonZeroUsize};

/// A row's merged annotation, and for each edge's marks (leading,
/// trailing) the annotator that drew them, when that annotator offers a
/// menu or left-click handler.
#[derive(Clone, Default)]
pub(in crate::view) struct RowAnnotation {
    pub(in crate::view) annotation: HistoryRowAnnotation,
    pub(in crate::view) mark_menus: [Option<usize>; 2],
    pub(in crate::view) mark_clicks: [Option<usize>; 2],
}

type AnnotationKey = (RepoId, u64, CommitId, usize);
type ProviderAnnotations = LruCache<AnnotationKey, (u64, HistoryRowAnnotation)>;

pub(in crate::view) struct HistoryAnnotations {
    providers: Vec<HistoryAnnotator>,
    cache: RefCell<ProviderAnnotations>,
    headers: FxHashMap<(RepoId, u64), Vec<gpui::AnyView>>,
}
impl HistoryAnnotations {
    pub(super) fn new(
        providers: &[(gitcomet_extension_api::ContributionId, HistoryAnnotator)],
    ) -> Self {
        Self {
            providers: providers
                .iter()
                .map(|(_, provider)| provider.clone())
                .collect(),
            cache: RefCell::new(LruCache::new(NonZeroUsize::new(4_096).unwrap())),
            headers: Default::default(),
        }
    }
}

impl HistoryView {
    /// Clears any active annotation-mark tooltip so live annotation or
    /// preference updates never leave stale tooltip text under a resting pointer.
    pub(in crate::view) fn clear_annotation_mark_hover(&mut self, cx: &mut gpui::Context<Self>) {
        if matches!(
            self.row_hover,
            Some((_, HistoryRowHoverArea::AnnotationMark(_)))
        ) {
            self.update_history_row_hover(None, None, cx);
        }
    }

    /// Drops every cached row annotation, so annotators are asked again in
    /// the window's current theme: their mark colours are picked for it.
    pub(in crate::view) fn invalidate_history_annotations(&mut self, cx: &mut gpui::Context<Self>) {
        if let Some(annotations) = &self.history_annotations {
            annotations.cache.borrow_mut().clear();
            self.clear_annotation_mark_hover(cx);
            cx.notify();
        }
    }

    /// What an annotator is handed about `repo`: the window's host and the
    /// repository's handle.
    fn annotator_context(&self, repo: &RepoState, cx: &App) -> Option<RepositoryViewContext> {
        self.root_view
            .read_with(cx, |root, _cx| {
                let host = root.extension_window.as_ref()?.host();
                let repository = gitcomet_extension_api::RepositoryHandle::new(
                    host.id(),
                    repo.id,
                    repo.lifetime(),
                    repo.spec.workdir.clone(),
                );
                Some(RepositoryViewContext {
                    window: host,
                    repository,
                })
            })
            .ok()
            .flatten()
    }

    /// The menu for `commit`'s marks `target`, from annotator `owner`, the
    /// one [`Self::history_row`] found drew them. Asked only on the
    /// right-click.
    pub(in crate::view) fn history_mark_menu(
        &self,
        repo_id: RepoId,
        commit: &gitcomet_core::domain::Commit,
        target: &MarkTarget,
        owner: usize,
        cx: &App,
    ) -> Vec<HostedMenuItem> {
        let Some(menu) = self
            .history_annotations
            .as_ref()
            .and_then(|providers| providers.providers.get(owner))
            .and_then(|provider| provider.mark_menu.as_ref())
        else {
            return Vec::new();
        };
        let Some(context) = self
            .state
            .repos
            .iter()
            .find(|repo| repo.id == repo_id)
            .and_then(|repo| self.annotator_context(repo, cx))
        else {
            return Vec::new();
        };
        crate::view::perf::extension_dispatch();
        menu(&context, commit, target, cx)
    }

    /// Resolves the left-click handler and repository context for an annotator
    /// mark so the caller can drop its read borrow of `HistoryView` before
    /// running the callback with `&mut App`.
    pub(in crate::view) fn history_mark_click_handler(
        &self,
        repo_id: RepoId,
        owner: usize,
        cx: &App,
    ) -> Option<(
        gitcomet_extension_api::HistoryMarkClick,
        RepositoryViewContext,
    )> {
        let click = self
            .history_annotations
            .as_ref()
            .and_then(|providers| providers.providers.get(owner))
            .and_then(|provider| provider.mark_click.clone())?;
        let context = self
            .state
            .repos
            .iter()
            .find(|repo| repo.id == repo_id)
            .and_then(|repo| self.annotator_context(repo, cx))?;
        Some((click, context))
    }

    /// The row's annotation, merged from every annotator, with who drew each
    /// edge's marks: a later annotator's marks on an edge are drawn instead
    /// of an earlier one's.
    pub(in crate::view) fn history_row(
        &self,
        repo: &RepoState,
        commit: &gitcomet_core::domain::Commit,
        cx: &App,
    ) -> RowAnnotation {
        let Some(providers) = &self.history_annotations else {
            return RowAnnotation::default();
        };
        let mut row = RowAnnotation::default();
        let mut context = None;
        for (ix, provider) in providers.providers.iter().enumerate() {
            let key = (repo.id, repo.lifetime(), commit.id.clone(), ix);
            let revision = provider.signal.revision();
            let cached = cached_annotation(&mut providers.cache.borrow_mut(), &key, revision);
            let next = if let Some(cached) = cached {
                cached
            } else {
                let Some(context) = context.get_or_insert_with(|| self.annotator_context(repo, cx))
                else {
                    break;
                };
                crate::view::perf::extension_dispatch();
                let next = (provider.annotate)(context, commit, cx);
                providers
                    .cache
                    .borrow_mut()
                    .put(key, (revision, next.clone()));
                next
            };
            let menu = provider.mark_menu.is_some().then_some(ix);
            let click = provider.mark_click.is_some().then_some(ix);
            let result = &mut row.annotation;
            result.opacity *= if next.opacity.is_finite() {
                next.opacity.clamp(0.0, 1.0)
            } else {
                1.0
            };
            if !next.leading.is_empty() {
                row.mark_menus[0] = menu;
                row.mark_clicks[0] = click;
                result.leading = next.leading;
            }
            if !next.trailing.is_empty() {
                row.mark_menus[1] = menu;
                row.mark_clicks[1] = click;
                result.trailing = next.trailing;
            }
            result.range = next.range.or(result.range);
            if next.avatar.is_some() {
                result.avatar = next.avatar;
            }
            if next.detail.is_some() {
                result.detail = next.detail;
            }
            result.avatar_on_every_row |= next.avatar_on_every_row;
        }
        row
    }

    pub(in crate::view) fn sync_history_annotations(
        &mut self,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> Vec<gpui::AnyView> {
        let repo = self.active_repo().map(|repo| (repo.id, repo.lifetime()));
        let Some(annotations) = &mut self.history_annotations else {
            return Vec::new();
        };
        annotations.headers.retain(|(id, lifetime), _| {
            self.state
                .repos
                .iter()
                .any(|r| r.id == *id && r.lifetime() == *lifetime)
        });
        let Some(key) = repo else { return Vec::new() };
        if !annotations.headers.contains_key(&key)
            && let Ok(Some(context)) = self.root_view.read_with(cx, |root, _cx| {
                let host = root.extension_window.as_ref()?.host();
                let repo = root
                    .state
                    .repos
                    .iter()
                    .find(|repo| repo.id == key.0 && repo.lifetime() == key.1)?;
                let repository = gitcomet_extension_api::RepositoryHandle::new(
                    host.id(),
                    repo.id,
                    repo.lifetime(),
                    repo.spec.workdir.clone(),
                );
                Some(RepositoryViewContext {
                    window: host,
                    repository,
                })
            })
        {
            let headers = annotations
                .providers
                .iter()
                .filter_map(|provider| provider.scope_header.as_ref())
                .map(|build| build(context.clone(), window, cx))
                .collect();
            annotations.headers.insert(key, headers);
        }
        annotations.headers.get(&key).cloned().unwrap_or_default()
    }
}

fn cached_annotation(
    cache: &mut ProviderAnnotations,
    key: &AnnotationKey,
    revision: u64,
) -> Option<HistoryRowAnnotation> {
    let (cached_revision, annotation) = cache.get(key)?;
    (*cached_revision == revision).then(|| annotation.clone())
}

#[test]
fn annotations_revision_misses_keep_other_repositories_and_providers_cached() {
    let mut cache = LruCache::new(NonZeroUsize::new(3).unwrap());
    let key =
        |repo, lifetime, provider| (RepoId(repo), lifetime, CommitId("commit".into()), provider);
    let a = key(1, 1, 0);
    let b = key(2, 1, 0);
    let c = key(1, 1, 1);
    for key in [&a, &b, &c] {
        cache.put(key.clone(), (0, HistoryRowAnnotation::default()));
    }

    assert!(cached_annotation(&mut cache, &a, 1).is_none());
    cache.put(a.clone(), (1, HistoryRowAnnotation::default()));
    assert!(cached_annotation(&mut cache, &b, 0).is_some());
    assert!(cached_annotation(&mut cache, &c, 0).is_some());
    let reopened = key(1, 2, 0);
    assert!(cached_annotation(&mut cache, &reopened, 1).is_none());
    assert_eq!(
        cache
            .push(reopened, (1, HistoryRowAnnotation::default()))
            .unwrap()
            .0,
        a
    );
}
