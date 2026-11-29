//! Workspace storage for pending review comments shared by linked worktrees.

use crate::api::{DraftComment, RepoRef};
use crate::git::PullCommits;
use crate::github::{Account, GitHub};
use gitcomet_extension_api::{HostError, WindowHost};
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{App, Entity, Global, WindowId};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasher, RandomState};

const PENDING_KEY: &str = "pendingReviews";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedComment {
    pub id: u64,
    #[serde(flatten)]
    pub comment: DraftComment,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SavedReview {
    merge_base: String,
    head: String,
    comments: Vec<SavedComment>,
}

impl SavedReview {
    fn matches(&self, commits: &PullCommits) -> bool {
        self.merge_base == commits.merge_base && self.head == commits.head
    }
}

#[derive(Deserialize)]
struct LegacyReview {
    head: String,
    comments: Vec<DraftComment>,
}

#[derive(Clone)]
pub(crate) struct ReviewKey {
    owned: String,
    legacy: String,
}

impl ReviewKey {
    pub fn new(account: &GitHub, repo: &RepoRef, number: u64) -> Option<Self> {
        let Account::SignedIn { client, login, .. } = &account.account else {
            return None;
        };
        if !client.supports(repo) {
            return None;
        }
        let legacy = format!("{}/{}#{number}", repo.host, repo.slug());
        Some(Self {
            owned: format!(
                "{}@{}/{}",
                login.to_ascii_lowercase(),
                client.host(),
                legacy.to_ascii_lowercase()
            ),
            legacy,
        })
    }

    pub fn current(
        &self,
        window: &WindowHost,
        commits: &PullCommits,
        cx: &App,
    ) -> Vec<SavedComment> {
        owned_reviews(&workspace_state(window, cx), &self.owned)
            .into_iter()
            .find(|review| review.matches(commits))
            .map_or_else(Vec::new, |review| review.comments)
    }

    pub fn has_drafts(&self, window: &WindowHost, cx: &App) -> bool {
        !owned_reviews(&workspace_state(window, cx), &self.owned).is_empty()
    }

    /// Older comparisons and drafts from before account ownership can be copied for manual re-entry.
    pub fn recover(&self, window: &WindowHost, commits: Option<&PullCommits>, cx: &App) -> String {
        let state = workspace_state(window, cx);
        let mut text = Vec::new();
        for review in owned_reviews(&state, &self.owned) {
            if commits.is_none_or(|commits| !review.matches(commits)) {
                text.extend(
                    review
                        .comments
                        .into_iter()
                        .map(|saved| recovery_text(&saved.comment, &review.head)),
                );
            }
        }
        if let Some(legacy) = state
            .get(PENDING_KEY)
            .and_then(|reviews| reviews.get(&self.legacy))
            && let Ok(legacy) = serde_json::from_value::<LegacyReview>(legacy.clone())
        {
            text.extend(
                legacy
                    .comments
                    .iter()
                    .map(|comment| recovery_text(comment, &legacy.head)),
            );
        }
        text.join("\n\n")
    }

    pub fn add(
        &self,
        window: &WindowHost,
        commits: &PullCommits,
        comment: DraftComment,
        cx: &mut App,
    ) -> Result<(), String> {
        update_workspace_state(window, cx, |state| {
            // A pending submission can outlive the window's current workspace.
            let id = RandomState::new().hash_one(());
            let mut reviews = owned_reviews(state, &self.owned);
            let saved = SavedComment { id, comment };
            if let Some(review) = reviews.iter_mut().find(|review| review.matches(commits)) {
                review.comments.push(saved);
            } else {
                reviews.push(SavedReview {
                    merge_base: commits.merge_base.clone(),
                    head: commits.head.clone(),
                    comments: vec![saved],
                });
            }
            store_reviews(state, &self.owned, &reviews);
        })?;
        changes(cx).update(cx, |_, cx| cx.notify());
        Ok(())
    }

    pub fn remove(
        &self,
        window: &WindowHost,
        commits: &PullCommits,
        ids: &[u64],
        cx: &mut App,
    ) -> Result<(), String> {
        if ids.is_empty() {
            return Ok(());
        }
        update_workspace_state(window, cx, |state| {
            let mut reviews = owned_reviews(state, &self.owned);
            if let Some(review) = reviews.iter_mut().find(|review| review.matches(commits)) {
                review.comments.retain(|comment| !ids.contains(&comment.id));
            }
            reviews.retain(|review| !review.comments.is_empty());
            store_reviews(state, &self.owned, &reviews);
        })?;
        changes(cx).update(cx, |_, cx| cx.notify());
        Ok(())
    }

    pub fn submitting(&self, changes: &ReviewChanges) -> bool {
        changes.submitting.contains(&self.owned)
    }

    pub fn set_submitting(&self, submitting: bool, cx: &mut App) {
        changes(cx).update(cx, |changes, cx| {
            if submitting {
                changes.submitting.insert(self.owned.clone());
            } else {
                changes.submitting.remove(&self.owned);
            }
            cx.notify();
        });
    }
}

fn recovery_text(comment: &DraftComment, head: &str) -> String {
    let start = comment.start_line.unwrap_or(comment.line);
    let side = if comment.left { "old" } else { "new" };
    format!(
        "{}:{start}–{} ({side}, {head})\n{}",
        comment.path, comment.line, comment.body
    )
}

#[derive(Default)]
pub(crate) struct ReviewChanges {
    submitting: HashSet<String>,
}

struct Changes(Entity<ReviewChanges>);
impl Global for Changes {}

pub(crate) fn changes(cx: &mut App) -> Entity<ReviewChanges> {
    if let Some(changes) = cx.try_global::<Changes>() {
        return changes.0.clone();
    }
    let entity = cx.new(|_| ReviewChanges::default());
    cx.set_global(Changes(entity.clone()));
    entity
}

/// Review drafts in windows that have no workspace are kept for that window's lifetime.
#[derive(Default)]
struct LocalState(HashMap<WindowId, Map<String, Value>>);
impl Global for LocalState {}

pub(crate) fn close_window(window: WindowId, cx: &mut App) {
    if cx.has_global::<LocalState>() {
        cx.global_mut::<LocalState>().0.remove(&window);
    }
}

pub(crate) fn workspace_state(window: &WindowHost, cx: &App) -> Map<String, Value> {
    match window.workspace_state(&crate::extension_id(), cx) {
        Ok(Some(Value::Object(state))) => state,
        Err(HostError::Unsupported) => cx
            .try_global::<LocalState>()
            .and_then(|state| state.0.get(&window.id()).cloned())
            .unwrap_or_default(),
        _ => Map::new(),
    }
}

pub(crate) fn update_workspace_state(
    window: &WindowHost,
    cx: &mut App,
    change: impl FnOnce(&mut Map<String, Value>),
) -> Result<(), String> {
    let extension = crate::extension_id();
    match window.workspace_state(&extension, cx) {
        Ok(value) => {
            let mut state = match value {
                Some(Value::Object(state)) => state,
                _ => Map::new(),
            };
            change(&mut state);
            window
                .set_workspace_state(&extension, Value::Object(state), cx)
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())
        }
        Err(HostError::Unsupported) => {
            change(
                cx.default_global::<LocalState>()
                    .0
                    .entry(window.id())
                    .or_default(),
            );
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

fn owned_reviews(state: &Map<String, Value>, key: &str) -> Vec<SavedReview> {
    state
        .get(PENDING_KEY)
        .and_then(|reviews| reviews.get(key))
        .and_then(|reviews| serde_json::from_value(reviews.clone()).ok())
        .unwrap_or_default()
}

fn store_reviews(state: &mut Map<String, Value>, key: &str, reviews: &[SavedReview]) {
    let entries = state
        .entry(PENDING_KEY)
        .or_insert_with(|| Value::Object(Map::new()));
    if !entries.is_object() {
        *entries = Value::Object(Map::new());
    }
    let entries = entries.as_object_mut().expect("pending reviews object");
    if reviews.is_empty() {
        entries.remove(key);
    } else {
        entries.insert(key.into(), serde_json::json!(reviews));
    }
}
