//! Settings search index, category/row filtering, and quick-jump results card.

use super::*;
use crate::kit::interaction::{self as controls, ControlInteractionExt as _};

/// One searchable setting row indexed across the 16 built-in settings pages.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SettingsSearchEntry {
    pub(super) category: SettingsCategory,
    pub(super) title: &'static str,
    pub(super) description: &'static str,
    pub(super) keywords: &'static str,
}

impl SettingsSearchEntry {
    fn matches(&self, normalized_query: &str) -> bool {
        if normalized_query.is_empty() {
            return true;
        }
        let haystack = format!(
            "{} {} {} {}",
            self.category.label(),
            self.title,
            self.description,
            self.keywords
        )
        .to_ascii_lowercase();
        if haystack.contains(normalized_query) {
            return true;
        }
        let mut tokens = normalized_query.split_whitespace().peekable();
        tokens.peek().is_some() && tokens.all(|token| haystack.contains(token))
    }
}

pub(super) const SETTINGS_SEARCH_INDEX: &[SettingsSearchEntry] = &[
    // General
    SettingsSearchEntry {
        category: SettingsCategory::General,
        title: "External code editor",
        description: "Choose the editor launched from repository and file actions",
        keywords: "editor ide vscode cursor zed",
    },
    SettingsSearchEntry {
        category: SettingsCategory::General,
        title: "Date format & timezone",
        description: "Configure timestamp formatting and local or UTC timezone display",
        keywords: "date time timezone clock",
    },
    SettingsSearchEntry {
        category: SettingsCategory::General,
        title: "Command line integration",
        description: "Open repositories and windows from the terminal CLI",
        keywords: "cli shell path integrations",
    },
    // Appearance
    SettingsSearchEntry {
        category: SettingsCategory::Appearance,
        title: "Theme",
        description: "Select automatic, dark, light, or custom colour schemes",
        keywords: "color colour dark light palette custom themes",
    },
    SettingsSearchEntry {
        category: SettingsCategory::Appearance,
        title: "UI density",
        description: "Switch between Compact, Comfortable, and Spacious spacing",
        keywords: "density spacing compact comfortable spacious",
    },
    SettingsSearchEntry {
        category: SettingsCategory::Appearance,
        title: "Motion",
        description: "Control transitions and animations (System, Full, or Reduced)",
        keywords: "animation animations reduced motion transitions spring 240hz",
    },
    SettingsSearchEntry {
        category: SettingsCategory::Appearance,
        title: "Smooth mouse-wheel scrolling",
        description: "Add critically-damped inertia to notched mouse wheels without affecting trackpads",
        keywords: "smooth scroll wheel inertia trackpad scrolling",
    },
    SettingsSearchEntry {
        category: SettingsCategory::Appearance,
        title: "Default UI scale",
        description: "Set the default zoom level for new windows",
        keywords: "zoom scale dpi hidpi",
    },
    SettingsSearchEntry {
        category: SettingsCategory::Appearance,
        title: "Typography & fonts",
        description: "Choose UI font, editor monospace font, ligatures, and font sizes",
        keywords: "font family size ligatures markdown preview",
    },
    SettingsSearchEntry {
        category: SettingsCategory::Appearance,
        title: "Window controls",
        description: "Configure title bar minimize/maximize buttons and tiling behavior",
        keywords: "title bar titlebar csd wayland tiling",
    },
    // Workspaces
    SettingsSearchEntry {
        category: SettingsCategory::Workspaces,
        title: "Workspace groups",
        description: "Rename workspaces, assign title bar tint colours, and theme overrides",
        keywords: "workspace window group color tint override",
    },
    // Security / Privacy
    SettingsSearchEntry {
        category: SettingsCategory::SecurityPrivacy,
        title: "Allowed remote protocols",
        description: "Restrict which Git remote URL protocols may be fetched or cloned",
        keywords: "https ssh git file ftp ftps transport",
    },
    SettingsSearchEntry {
        category: SettingsCategory::SecurityPrivacy,
        title: "Remote markdown images",
        description: "Control loading of external HTTP/HTTPS images in Markdown previews",
        keywords: "images tracking pixels privacy",
    },
    SettingsSearchEntry {
        category: SettingsCategory::SecurityPrivacy,
        title: "Automatic update checks",
        description: "Check for new releases automatically on startup",
        keywords: "updates startup release",
    },
    // Terminal
    SettingsSearchEntry {
        category: SettingsCategory::Terminal,
        title: "Terminal button & external terminal",
        description: "Configure integrated vs external terminal program and arguments",
        keywords: "shell console external terminal status bar",
    },
    // Change tracking
    SettingsSearchEntry {
        category: SettingsCategory::ChangeTracking,
        title: "Untracked files & file list layout",
        description: "Choose combined or split untracked sections, flat/tree/group layout, and sorting",
        keywords: "staging unstaged tree flat groups sort open next file",
    },
    // Diff
    SettingsSearchEntry {
        category: SettingsCategory::Diff,
        title: "Diff engine & view mode",
        description: "Switch between line-by-line or structural difftastic and split or inline view",
        keywords: "difftastic structural split inline unified collapsed full",
    },
    SettingsSearchEntry {
        category: SettingsCategory::Diff,
        title: "Word wrap, whitespace & line numbers",
        description: "Toggle diff word wrap, whitespace display, tab width, and scroll sync",
        keywords: "wrap whitespace tab size scroll sync line numbers",
    },
    // File editing
    SettingsSearchEntry {
        category: SettingsCategory::FileEditing,
        title: "Auto-save file edits",
        description: "Save edits automatically when working in the inline file editor",
        keywords: "autosave save editor",
    },
    // Git log
    SettingsSearchEntry {
        category: SettingsCategory::GitLog,
        title: "History columns & graph",
        description: "Configure default history mode, graph gradient, author, date, SHA, and tags",
        keywords: "graph gradient relative dates sha author tags columns",
    },
    SettingsSearchEntry {
        category: SettingsCategory::GitLog,
        title: "Commit signature verification & hidden refs",
        description: "Verify GPG/SSH commit signatures and hide internal ref namespaces",
        keywords: "signatures verify signing hidden refs namespaces checkpoints notes",
    },
    // Remotes
    SettingsSearchEntry {
        category: SettingsCategory::Remotes,
        title: "Automatic fetch & pruning",
        description: "Schedule background fetches, prune deleted remote branches, and fetch tags",
        keywords: "auto fetch interval prune remote tags background",
    },
    // Large files
    SettingsSearchEntry {
        category: SettingsCategory::LargeFiles,
        title: "Git LFS & git-annex",
        description: "Configure Git LFS and git-annex pull/push sync behavior",
        keywords: "lfs annex synced adjusted branches",
    },
    // Tags
    SettingsSearchEntry {
        category: SettingsCategory::Tags,
        title: "Default tag type",
        description: "Choose lightweight or annotated tags by default",
        keywords: "lightweight annotated tag",
    },
    // Maintenance
    SettingsSearchEntry {
        category: SettingsCategory::Maintenance,
        title: "Repository maintenance recommendations",
        description: "Prompt for garbage collection and pack optimization when repos grow",
        keywords: "gc repack loose objects optimize housekeeping",
    },
    // Executables
    SettingsSearchEntry {
        category: SettingsCategory::GitExecutable,
        title: "Git & signing executables",
        description: "Use system PATH or custom binaries for Git, GPG, and ssh-keygen",
        keywords: "git path custom binary gpg gnupg ssh-keygen",
    },
    // Environment
    SettingsSearchEntry {
        category: SettingsCategory::Environment,
        title: "System & graphics environment",
        description: "Inspect build version, OS, GPU renderer, Wayland/X11, and hardware info",
        keywords: "build os cpu memory gpu driver renderer wayland x11",
    },
    // Links
    SettingsSearchEntry {
        category: SettingsCategory::Links,
        title: "Website, community & licenses",
        description: "Open product website, community links, documentation, release notes, and third-party licenses",
        keywords: "website community discord docs theme guide github license open source releases editions",
    },
];

/// Returns all individual setting rows matching `query`, or an empty list when
/// `query` is blank.
pub(super) fn matching_setting_entries(query: &str) -> Vec<&'static SettingsSearchEntry> {
    let normalized = query.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Vec::new();
    }
    SETTINGS_SEARCH_INDEX
        .iter()
        .filter(|entry| entry.matches(&normalized))
        .collect()
}

impl SettingsCategory {
    /// Lowercase text (title plus the labels of the settings on the page) used
    /// to decide whether a category matches the nav search query.
    pub(super) fn search_haystack(self) -> &'static str {
        match self {
            Self::General => {
                "general date format external code editor date timezone \
                 command line cli open repository window integrations"
            }
            Self::Appearance => {
                "appearance theme themes color colour scheme dark light automatic custom \
                 interface default ui scale zoom density compact comfortable spacious \
                 motion animation animations reduced motion window controls \
                 title bar minimize maximize tiling typography ui font editor font ligatures \
                 font size markdown preview"
            }
            Self::Workspaces => {
                "workspaces workspace window group rename name title bar color colour theme \
                 override delete open repositories"
            }
            Self::SecurityPrivacy => {
                "security privacy allowed remote protocols https http ssh git file ftp ftps \
                 git+ssh ssh+git remote markdown images load image tracking pixels updates \
                 automatically check updates startup"
            }
            Self::Terminal => "terminal external terminal button opens status bar",
            Self::ChangeTracking => {
                "change tracking untracked files open next file automatically stage unstage discard last change"
            }
            Self::Diff => {
                "diff engine difftastic structural line by line mode scroll sync show whitespace changes reveal whitespace characters \
                 word wrap show line numbers unified split"
            }
            Self::FileEditing => {
                "file editing edit file auto save autosave save automatically editor"
            }
            Self::GitLog => {
                "git log default history mode history columns relative dates show tags graph gradient fade glow \
                 author sha files tab follows selected commit browse repository file browsing start exit \
                 verify commit signatures verification signing key trust hidden refs namespaces \
                 checkpoints pull requests notes agent tools"
            }
            Self::Remotes => {
                "remotes remote fetch pull prune deleted branches automatically automatic fetch auto fetch background interval minutes ghost \
                 automatically fetch tags remote tags"
            }
            Self::LargeFiles => {
                "large files git lfs git-annex annex synced branches adjusted branch pull push \
                 sync content"
            }
            Self::Tags => "tags default tag type lightweight annotated",
            Self::Maintenance => {
                "maintenance recommend repository gc garbage collection repack pack packs \
                 loose objects optimize optimise housekeeping"
            }
            Self::GitExecutable => {
                "executables git executable custom path system path version gpg gnupg \
                 openpgp x.509 ssh-keygen openssh commit signature verification verified trust key guide"
            }
            Self::Environment => {
                "environment build operating system app version cpu memory gpu graphics driver renderer hardware software kernel wayland x11"
            }
            Self::Links => {
                "links website community discord release notes releases theme guide github license open source licenses professional edition \
                 upgrade waitlist"
            }
        }
    }

    pub(super) fn matches_query(self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return true;
        }
        #[cfg(target_os = "windows")]
        if self == Self::General
            && "graphics renderer directx 11 directx 12 dx11 dx12 compatibility".contains(&query)
        {
            return true;
        }
        if self == Self::General
            && gitcomet_core::identity::current()
                .executable_name()
                .to_ascii_lowercase()
                .contains(query.as_str())
        {
            return true;
        }
        self.search_haystack().contains(query.as_str())
            || SETTINGS_SEARCH_INDEX
                .iter()
                .any(|entry| entry.category == self && entry.matches(&query))
            || (matches!(self, Self::Appearance) && theme_names_match(&query))
    }
}

/// Theme names come from the theme list, so custom and newly bundled themes
/// are found too. Keys match as well, for names with accents ("frappe").
fn theme_names_match(query: &str) -> bool {
    crate::theme::available_themes().iter().any(|option| {
        option.label.to_lowercase().contains(query) || option.key.replace('_', " ").contains(query)
    })
}

impl SettingsWindowView {
    pub(super) fn clear_search(&mut self, cx: &mut gpui::Context<Self>) {
        if self.search_query.is_empty() {
            return;
        }
        self.search_query.clear();
        self.search_input.update(cx, |input, cx| {
            input.set_text("", cx);
        });
        cx.notify();
    }

    pub(super) fn focus_search(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) {
        self.current_view = SettingsView::Root;
        let focus = self.search_input.read(cx).focus_handle();
        self.search_input.update(cx, |input, cx| {
            input.select_all_text(window, cx);
        });
        window.focus(&focus, cx);
        cx.notify();
    }

    pub(super) fn has_any_search_match(&self) -> bool {
        let query = self.search_query.trim();
        if query.is_empty() {
            return true;
        }
        SettingsCategory::ALL
            .iter()
            .any(|category| category.matches_query(query))
            || self
                .extension_pages
                .iter()
                .any(|(_, page)| extension_pages::page_matches_query(page, query))
    }

    /// Renders either the quick-jump matching rows card or a clean empty-search
    /// state with a one-click clear CTA when the query matches nothing.
    pub(super) fn render_search_results_panel(
        &self,
        active_category: SettingsCategory,
        theme: AppTheme,
        cx: &mut gpui::Context<Self>,
    ) -> Option<AnyElement> {
        let query = self.search_query.trim();
        if query.is_empty() {
            return None;
        }
        let scale = self.row_scale(theme);
        if !self.has_any_search_match() {
            return Some(
                components::settings_card(
                    "settings_window_search_empty",
                    "No matching settings",
                    theme,
                )
                .child(
                    div()
                        .px_2()
                        .py_2()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(
                            div()
                                .text_size(theme.ui_text(13.0))
                                .text_color(theme.colors.foreground.secondary)
                                .child(format!("No settings matched \"{query}\".")),
                        )
                        .child(
                            div().flex().child(
                                components::Button::new(
                                    "settings_window_search_empty_clear",
                                    "Clear search",
                                )
                                .style(components::ButtonStyle::Outlined)
                                .on_click(
                                    theme,
                                    cx,
                                    |this, _, _, cx| {
                                        this.clear_search(cx);
                                    },
                                ),
                            ),
                        ),
                )
                .into_any_element(),
            );
        }

        let entries = matching_setting_entries(query);
        if entries.is_empty() {
            return None;
        }
        let last_index = entries.len().saturating_sub(1);
        let mut card = components::settings_card(
            "settings_window_search_results",
            format!("Matching settings ({})", entries.len()),
            theme,
        );
        for (ix, entry) in entries.into_iter().enumerate() {
            let category = entry.category;
            let is_active = self.extension_page.is_none() && category == active_category;
            let row = div()
                .id(("settings_search_result", ix))
                .debug_selector(move || format!("settings_search_result_{ix}"))
                .w_full()
                .px_2()
                .py_2()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .rounded(px(theme.radii.row))
                .rounded_smoothing_ios()
                .when(ix < last_index, |row| {
                    row.border_b_1()
                        .border_color(components::settings_row_separator_color(theme))
                })
                .control_interaction(
                    controls::InteractionStyle::new(theme).selection_outline(false),
                    controls::InteractionState::default()
                        .selected(is_active, theme.colors.interaction.selected_background),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_size(theme.ui_text(13.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.colors.foreground.primary)
                                .child(entry.title),
                        )
                        .child(
                            div()
                                .text_size(theme.ui_text(12.0))
                                .text_color(theme.colors.foreground.secondary)
                                .line_clamp(1)
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .child(entry.description),
                        ),
                )
                .child(
                    components::Badge::new(category.label())
                        .tone(components::BadgeTone::Neutral)
                        .render(theme, scale),
                )
                .on_activate(
                    false,
                    controls::ControlActivation::Action,
                    cx.listener(move |this, _, _, cx| {
                        this.select_category(category, cx);
                    }),
                );
            card = card.child(row);
        }
        Some(card.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_index_covers_every_settings_category() {
        for &category in SettingsCategory::ALL {
            assert!(
                SETTINGS_SEARCH_INDEX
                    .iter()
                    .any(|entry| entry.category == category),
                "missing search index entry for {category:?}"
            );
        }
    }

    #[test]
    fn matching_setting_entries_filters_by_title_description_and_category() {
        assert!(matching_setting_entries("").is_empty());
        assert!(matching_setting_entries("   ").is_empty());

        let motion = matching_setting_entries("reduced motion");
        assert!(
            motion
                .iter()
                .any(|entry| entry.category == SettingsCategory::Appearance
                    && entry.title == "Motion"),
            "expected Motion row for 'reduced motion': {motion:?}"
        );

        let wrap = matching_setting_entries("word wrap");
        assert!(
            wrap.iter()
                .any(|entry| entry.category == SettingsCategory::Diff),
            "expected Diff entry for 'word wrap': {wrap:?}"
        );

        let none = matching_setting_entries("zzzz_nonexistent_setting_xyz");
        assert!(none.is_empty());
    }
}
