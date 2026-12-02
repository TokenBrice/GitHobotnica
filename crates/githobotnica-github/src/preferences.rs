//! Persisted GitHub extension preferences shared by History annotations,
//! Settings, and pull request merge dialogs.

use crate::api::MergeMethod;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

const PREFERENCES_FILE: &str = "preferences.json";
const LEGACY_HISTORY_FILE: &str = "history.json";

fn default_true() -> bool {
    true
}

fn default_merge_method() -> MergeMethod {
    MergeMethod::Squash
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitHubPreferences {
    #[serde(default = "default_true")]
    pub show_pr_badges: bool,
    #[serde(default = "default_true")]
    pub show_ci_marks: bool,
    #[serde(default = "default_true")]
    pub show_commit_previews: bool,
    #[serde(default)]
    pub always_show_avatars: bool,
    #[serde(default = "default_merge_method")]
    pub default_merge_method: MergeMethod,
}

impl Default for GitHubPreferences {
    fn default() -> Self {
        Self {
            show_pr_badges: true,
            show_ci_marks: true,
            show_commit_previews: true,
            always_show_avatars: false,
            default_merge_method: MergeMethod::Squash,
        }
    }
}

impl GitHubPreferences {
    /// Whether History rows look different between `self` and `other`.
    pub fn history_changed(self, other: Self) -> bool {
        self.show_pr_badges != other.show_pr_badges
            || self.show_ci_marks != other.show_ci_marks
            || self.show_commit_previews != other.show_commit_previews
            || self.always_show_avatars != other.always_show_avatars
    }
}

#[derive(Clone)]
pub struct PreferencesStore {
    values: Arc<RwLock<GitHubPreferences>>,
    write_lock: Arc<Mutex<()>>,
    path: Option<PathBuf>,
}

impl PreferencesStore {
    pub fn load(path: Option<PathBuf>, legacy_history_path: Option<&Path>) -> Self {
        let loaded = path
            .as_deref()
            .and_then(read_preferences)
            .or_else(|| legacy_history_path.and_then(read_legacy_history))
            .unwrap_or_default();
        Self {
            values: Arc::new(RwLock::new(loaded)),
            write_lock: Arc::new(Mutex::new(())),
            path,
        }
    }

    pub fn get(&self) -> GitHubPreferences {
        *self
            .values
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Applies `edit`, persists if anything changed, and returns
    /// `(changed, history_changed)`.
    pub fn update(&self, edit: impl FnOnce(&mut GitHubPreferences)) -> (bool, bool) {
        let (changed, history_changed) = {
            let mut guard = self
                .values
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let before = *guard;
            edit(&mut guard);
            let after = *guard;
            (before != after, before.history_changed(after))
        };
        if !changed {
            return (false, false);
        }
        if let Some(path) = &self.path {
            let _write_guard = self
                .write_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let latest = self.get();
            if let Err(error) = write_preferences(path, latest) {
                log::warn!("Could not save GitHub preferences: {error}");
            }
        }
        (true, history_changed)
    }
}

static STORE: OnceLock<PreferencesStore> = OnceLock::new();

pub fn store() -> PreferencesStore {
    STORE
        .get_or_init(|| {
            let dir = gitcomet_extension_api::storage::storage_dir(&crate::extension_id());
            let path = dir.as_ref().map(|dir| dir.join(PREFERENCES_FILE));
            let legacy = dir.as_ref().map(|dir| dir.join(LEGACY_HISTORY_FILE));
            PreferencesStore::load(path, legacy.as_deref())
        })
        .clone()
}

pub fn current() -> GitHubPreferences {
    store().get()
}

pub fn update(edit: impl FnOnce(&mut GitHubPreferences)) -> bool {
    let (changed, history_changed) = store().update(edit);
    if history_changed {
        crate::commit_details::CommitDetails::new().redraw();
    }
    changed
}

fn read_preferences(path: &Path) -> Option<GitHubPreferences> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn read_legacy_history(path: &Path) -> Option<GitHubPreferences> {
    let bytes = std::fs::read(path).ok()?;
    let value: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let always_show_avatars = value.get("always_show_avatars")?.as_bool()?;
    Some(GitHubPreferences {
        always_show_avatars,
        ..GitHubPreferences::default()
    })
}

fn write_preferences(path: &Path, preferences: GitHubPreferences) -> std::io::Result<()> {
    static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec_pretty(&preferences)?;
    let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(PREFERENCES_FILE);
    let tmp = path.with_file_name(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    if let Err(error) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preferences_round_trip_and_default_gracefully() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extension").join(PREFERENCES_FILE);
        let store = PreferencesStore::load(Some(path.clone()), None);
        assert_eq!(store.get(), GitHubPreferences::default());

        let (changed, history_changed) = store.update(|prefs| {
            prefs.show_pr_badges = false;
            prefs.show_ci_marks = false;
            prefs.show_commit_previews = false;
            prefs.always_show_avatars = true;
            prefs.default_merge_method = MergeMethod::Rebase;
        });
        assert!(changed);
        assert!(history_changed);

        let reloaded = PreferencesStore::load(Some(path.clone()), None);
        assert_eq!(reloaded.get(), store.get());

        // Merge method change alone does not trigger a History redraw.
        let (changed, history_changed) = reloaded.update(|prefs| {
            prefs.default_merge_method = MergeMethod::Merge;
        });
        assert!(changed);
        assert!(!history_changed);

        // Corrupt JSON falls back safely to defaults.
        std::fs::write(&path, b"{not json").unwrap();
        assert_eq!(
            PreferencesStore::load(Some(path), None).get(),
            GitHubPreferences::default()
        );
    }

    #[test]
    fn legacy_history_json_migrates_always_show_avatars() {
        let dir = tempfile::tempdir().unwrap();
        let legacy = dir.path().join(LEGACY_HISTORY_FILE);
        let path = dir.path().join(PREFERENCES_FILE);
        std::fs::write(&legacy, br#"{"always_show_avatars": true}"#).unwrap();

        let store = PreferencesStore::load(Some(path), Some(&legacy));
        assert!(store.get().always_show_avatars);
        assert!(store.get().show_pr_badges);
        assert!(store.get().show_ci_marks);
        assert!(store.get().show_commit_previews);
        assert_eq!(store.get().default_merge_method, MergeMethod::Squash);
    }
}
