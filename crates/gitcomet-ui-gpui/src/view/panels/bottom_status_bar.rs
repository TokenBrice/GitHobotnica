use super::bar_items::{self, BarItemOwner, BarItems, ExtensionBarItem, RelocatedBarItems};
use super::*;
use crate::kit::interaction as controls;
use crate::view::components::{ControlInteractionExt, InteractionState, InteractionStyle};
use crate::view::gitcomet_view_requests::{RootRequest, RootRequests as _};
use crate::view::mod_helpers::TextFormatMenuSection;
use gitcomet_extension_api::{BarItemLocation, BuiltinBarItem};
use rustc_hash::FxHasher;
use std::hash::{Hash, Hasher};

/// Slimmer than the tab-bar slot the bottom bar used to borrow; it hosts the
/// pane collapse toggles, the window's zoom control and the branding strip on
/// one shared centerline, so every saved pixel goes to the content area.
const BOTTOM_STATUS_BAR_HEIGHT_PX: f32 = 26.0;
/// The bar and its chips are chrome like the title bar, so they take the
/// density ramp.
const BOTTOM_STATUS_BAR_COMFORTABLE_HEIGHT_PX: f32 = 34.0;
const BOTTOM_STATUS_BAR_ITEM_HEIGHT_PX: f32 = 18.0;
const BOTTOM_STATUS_BAR_ITEM_COMFORTABLE_HEIGHT_PX: f32 = 26.0;
const PANE_TOGGLE_ICON_SIZE_PX: f32 = 16.0;

/// The bar's height. It is mounted behind a stable cache boundary, which needs
/// the height before the bar renders; the bar draws itself at the same height.
pub(in super::super) fn bottom_status_bar_height<C>(cx: &mut C) -> Pixels
where
    C: std::borrow::BorrowMut<gpui::App>,
{
    crate::ui_scale::UiScale::current(cx).row_height(
        BOTTOM_STATUS_BAR_HEIGHT_PX,
        BOTTOM_STATUS_BAR_COMFORTABLE_HEIGHT_PX,
    )
}

fn sidebar_toggle_icon_path(collapsed: bool) -> &'static str {
    if collapsed {
        "icons/side_panel_left_expand.svg"
    } else {
        "icons/side_panel_left.svg"
    }
}

fn details_toggle_icon_path(collapsed: bool) -> &'static str {
    if collapsed {
        "icons/side_panel_right_expand.svg"
    } else {
        "icons/side_panel_right.svg"
    }
}

/// One box height for every chip and text item, so their glyphs snap to the
/// same pixel row.
fn status_bar_item_height(ui_scale_percent: u32, theme: AppTheme) -> Pixels {
    crate::ui_scale::scaler(ui_scale_percent)(theme.metrics.row_height(
        BOTTOM_STATUS_BAR_ITEM_HEIGHT_PX,
        BOTTOM_STATUS_BAR_ITEM_COMFORTABLE_HEIGHT_PX,
    ))
}

pub(in super::super) struct BottomStatusBarView {
    pub(super) relocated_items: RelocatedBarItems,
    state: Arc<AppState>,
    _ui_model_subscription: gpui::Subscription,
    root_view: WeakEntity<GitCometView>,
    diff_renderer: Option<WeakEntity<DiffRenderer>>,
    _diff_renderer_subscription: Option<gpui::Subscription>,
    diff_footer_fingerprint: u64,
    active_context_menu_invoker: Option<SharedString>,
    minimized_hook_activity_repos: rustc_hash::FxHashSet<RepoId>,
    /// Extension status items in registration order, built once the window
    /// has opened. Empty without extensions.
    extension_items: Vec<ExtensionBarItem>,
    active_view: gitcomet_extension_api::ViewTarget,
    edition_strip: Option<gpui::AnyView>,
    #[cfg(any(test, feature = "benchmarks"))]
    pub(in crate::view) render_count: usize,
}

impl BottomStatusBarView {
    fn diff_telemetry_fingerprint(pane: &DiffRenderer) -> u64 {
        let mut hasher = FxHasher::default();
        let active = pane.uses_host_status_bar_footer() && pane.rendered_diff_target().is_some();
        active.hash(&mut hasher);
        if !active {
            return hasher.finish();
        }
        pane.diff_word_wrap.hash(&mut hasher);
        if let Some(status) = pane.text_format_status() {
            true.hash(&mut hasher);
            status.encoding_label.hash(&mut hasher);
            status.encoding_tooltip.hash(&mut hasher);
            status.encoding_warning.hash(&mut hasher);
            status.line_ending_label.hash(&mut hasher);
            status.line_ending_tooltip.hash(&mut hasher);
            status.editable.hash(&mut hasher);
            status.tab_label.hash(&mut hasher);
            status.tab_tooltip.hash(&mut hasher);
        } else {
            false.hash(&mut hasher);
        }
        let stats = (pane.diff_view == DiffViewMode::Split
            && pane.is_collapsed_diff_projection_active())
        .then(|| pane.collapsed_diff_total_file_stat())
        .flatten();
        stats.hash(&mut hasher);
        hasher.finish()
    }

    pub(in crate::view) fn attach_diff_renderer(
        &mut self,
        diff_renderer: &Entity<DiffRenderer>,
        cx: &mut gpui::Context<Self>,
    ) {
        self.diff_footer_fingerprint = Self::diff_telemetry_fingerprint(diff_renderer.read(cx));
        self.diff_renderer = Some(diff_renderer.downgrade());
        self._diff_renderer_subscription = Some(cx.observe(diff_renderer, |this, pane, cx| {
            let next = Self::diff_telemetry_fingerprint(pane.read(cx));
            if next != this.diff_footer_fingerprint {
                this.diff_footer_fingerprint = next;
                cx.notify();
            }
        }));
    }

    pub(in super::super) fn new(
        ui_model: Entity<AppUiModel>,
        root_view: WeakEntity<GitCometView>,
        cx: &mut gpui::Context<Self>,
    ) -> Self {
        let state = Arc::clone(&ui_model.read(cx).state);
        let subscription = cx.observe(&ui_model, |this, model, cx| {
            let previous_summary = Self::hook_activity_summary(&this.state);
            let next = Arc::clone(&model.read(cx).state);
            let next_summary = Self::hook_activity_summary(&next);
            let filesystem_changed = next.filesystem.pending.len()
                != this.state.filesystem.pending.len()
                || next.filesystem.progress != this.state.filesystem.progress;
            this.state = next;
            if next_summary != previous_summary || filesystem_changed {
                cx.notify();
            }
        });
        Self {
            relocated_items: Vec::new(),
            state,
            _ui_model_subscription: subscription,
            root_view,
            diff_renderer: None,
            _diff_renderer_subscription: None,
            diff_footer_fingerprint: 0,
            active_context_menu_invoker: None,
            minimized_hook_activity_repos: Default::default(),
            extension_items: Vec::new(),
            active_view: gitcomet_extension_api::ViewTarget::History,
            edition_strip: None,
            #[cfg(any(test, feature = "benchmarks"))]
            render_count: 0,
        }
    }

    #[cfg(test)]
    pub(in super::super) fn extension_item_count(&self) -> usize {
        self.extension_items.len()
    }

    pub(in super::super) fn set_extension_items(
        &mut self,
        items: Vec<ExtensionBarItem>,
        cx: &mut gpui::Context<Self>,
    ) {
        self.extension_items = items;
        cx.notify();
    }

    pub(in crate::view) fn set_active_view(
        &mut self,
        view: gitcomet_extension_api::ViewTarget,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.active_view != view {
            self.active_view = view;
            cx.notify();
        }
    }

    pub(in crate::view) fn set_edition_strip(
        &mut self,
        view: Option<gpui::AnyView>,
        cx: &mut gpui::Context<Self>,
    ) {
        self.edition_strip = view;
        cx.notify();
    }

    fn hook_activity_summary(state: &AppState) -> (Option<RepoId>, usize, bool) {
        let repo_id = state.active_repo;
        let (active, warning) = repo_id
            .and_then(|repo_id| state.repos.iter().find(|repo| repo.id == repo_id))
            .map(|repo| {
                (
                    repo.feedback
                        .hook_activity
                        .iter()
                        .filter(|operation| {
                            operation.has_activity_details() && operation.status.is_active()
                        })
                        .count(),
                    repo.feedback.hook_activity.iter().rev().any(|operation| {
                        matches!(
                            operation.status,
                            GitHookOperationStatus::SucceededWithHookFailure
                                | GitHookOperationStatus::Failed
                                | GitHookOperationStatus::TimedOut
                        )
                    }),
                )
            })
            .unwrap_or((0, false));
        (repo_id, active, warning)
    }

    pub(in super::super) fn set_minimized_hook_activity_repos(
        &mut self,
        repos: &rustc_hash::FxHashSet<RepoId>,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.minimized_hook_activity_repos != *repos {
            self.minimized_hook_activity_repos.clone_from(repos);
            cx.notify();
        }
    }

    pub(in super::super) fn set_active_context_menu_invoker(
        &mut self,
        next: Option<SharedString>,
        cx: &mut gpui::Context<Self>,
    ) {
        if self.active_context_menu_invoker == next {
            return;
        }

        self.active_context_menu_invoker = next;
        cx.notify();
    }

    fn open_popover_for_bounds(
        &mut self,
        kind: impl Into<PopoverRequest>,
        anchor_bounds: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let kind: PopoverRequest = kind.into();
        let _ = self.root_view.request(
            RootRequest::OpenPopoverForBounds(kind, anchor_bounds),
            Some(window),
            cx,
        );
    }

    fn open_popover_at(
        &mut self,
        kind: impl Into<PopoverRequest>,
        anchor: Point<Pixels>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let kind: PopoverRequest = kind.into();
        let _ = self
            .root_view
            .request(RootRequest::OpenPopoverAt(kind, anchor), Some(window), cx);
    }

    fn open_popover_centered(
        &mut self,
        kind: impl Into<PopoverRequest>,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) {
        let _ = self.root_view.request(
            RootRequest::OpenPopoverCentered(kind.into()),
            Some(window),
            cx,
        );
    }

    /// Contextual diff telemetry absorbed from `diff_bottom_bar` into the
    /// single unified 26px bottom status bar when a repository diff is active.
    fn render_diff_telemetry(
        &self,
        theme: AppTheme,
        ui_scale_percent: u32,
        cx: &mut gpui::Context<Self>,
    ) -> Option<AnyElement> {
        if self.active_view != gitcomet_extension_api::ViewTarget::History {
            return None;
        }
        let root_shows_workspace = self.root_view.upgrade().is_some_and(|root| {
            let root = root.read(cx);
            renders_full_chrome(root.view_mode)
                && !root.is_home_screen_active()
                && !root.is_startup_repository_loading_screen_active()
                && !root.documents_active
        });
        if !root_shows_workspace {
            return None;
        }
        let diff_renderer = self.diff_renderer.as_ref()?.upgrade()?;
        let (status, wrapped, stats) = {
            let pane = diff_renderer.read(cx);
            if !pane.uses_host_status_bar_footer() || pane.rendered_diff_target().is_none() {
                return None;
            }
            let status = pane.text_format_status();
            let stats = (pane.diff_view == DiffViewMode::Split
                && pane.is_collapsed_diff_projection_active())
            .then(|| pane.collapsed_diff_total_file_stat())
            .flatten();
            if status.is_none() && stats.is_none() {
                return None;
            }
            (status, pane.diff_word_wrap, stats)
        };

        let scaled_px = crate::ui_scale::scaler(ui_scale_percent);
        let item_height = status_bar_item_height(ui_scale_percent, theme);
        let format_strip = status.map(|status| {
            let format_chip = |id: &'static str,
                               label: SharedString,
                               tooltip: SharedString,
                               warning: bool,
                               section: TextFormatMenuSection,
                               cx: &mut gpui::Context<Self>| {
                let invoker: SharedString = id.into();
                let active = self
                    .active_context_menu_invoker
                    .as_ref()
                    .is_some_and(|open| open == &invoker);
                let color = if warning {
                    theme.colors.status.warning.foreground
                } else {
                    theme.colors.foreground.secondary
                };
                div()
                    .id(id)
                    .debug_selector(move || id.to_string())
                    .flex()
                    .items_center()
                    .gap(scaled_px(2.0))
                    .px(scaled_px(4.0))
                    .h(item_height)
                    .rounded(px(theme.radii.row))
                    .rounded_smoothing_ios()
                    .tab_index(0)
                    .control_interaction(
                        InteractionStyle::header(theme),
                        InteractionState::default().open(active),
                    )
                    .child(
                        div()
                            .whitespace_nowrap()
                            .text_size(theme.ui_text(11.0))
                            .text_color(color)
                            .child(if warning {
                                SharedString::from(format!("⚠ {label}"))
                            } else {
                                label
                            }),
                    )
                    .child(svg_icon(
                        "icons/chevron_down.svg",
                        theme.colors.foreground.secondary,
                        scaled_px(9.0),
                    ))
                    .gitcomet_tooltip(theme, tooltip)
                    .on_activate(
                        false,
                        controls::ControlActivation::Action,
                        cx.listener(move |this, e: &ClickEvent, window, cx| {
                            this.open_popover_at(
                                PopoverKind::TextFormatMenu { section }.invoked_by(invoker.clone()),
                                e.position(),
                                window,
                                cx,
                            );
                        }),
                    )
            };

            let encoding = format_chip(
                "text_format_encoding",
                status.encoding_label,
                status.encoding_tooltip,
                status.encoding_warning,
                TextFormatMenuSection::Encoding,
                cx,
            );
            let line_ending = status.line_ending_label.map(|label| {
                format_chip(
                    "text_format_line_ending",
                    label,
                    status.line_ending_tooltip,
                    false,
                    TextFormatMenuSection::LineEnding,
                    cx,
                )
            });
            let tab = format_chip(
                "text_format_tab_size",
                status.tab_label,
                status.tab_tooltip,
                false,
                TextFormatMenuSection::TabSize,
                cx,
            );
            let wrap_color = if wrapped {
                theme.colors.accent.foreground
            } else {
                theme.colors.foreground.secondary
            };
            let wrap_toggle = div()
                .id("bottom_status_bar_diff_wrap")
                .debug_selector(|| "bottom_status_bar_diff_wrap".to_string())
                .flex()
                .items_center()
                .gap(scaled_px(3.0))
                .px(scaled_px(5.0))
                .h(item_height)
                .rounded(px(theme.radii.row))
                .rounded_smoothing_ios()
                .tab_index(0)
                .control_interaction(
                    InteractionStyle::header(theme),
                    InteractionState::default()
                        .selected(wrapped, theme.colors.interaction.selected_background),
                )
                .child(svg_icon(
                    "icons/line_break.svg",
                    wrap_color,
                    scaled_px(11.0),
                ))
                .child(
                    div()
                        .whitespace_nowrap()
                        .text_size(theme.ui_text(11.0))
                        .text_color(wrap_color)
                        .child("Wrap"),
                )
                .gitcomet_tooltip(
                    theme,
                    if wrapped {
                        "Word wrap enabled — click to disable".into()
                    } else {
                        "Word wrap disabled — click to enable".into()
                    },
                )
                .on_activate(
                    false,
                    controls::ControlActivation::Action,
                    cx.listener(move |this, _e: &ClickEvent, _window, cx| {
                        let _ = this.root_view.update(cx, |root, cx| {
                            root.set_diff_word_wrap(!wrapped, cx);
                        });
                    }),
                );

            div()
                .id("text_format_strip")
                .debug_selector(|| "text_format_strip".to_string())
                .flex()
                .flex_none()
                .items_center()
                .gap(scaled_px(4.0))
                .child(encoding)
                .children(line_ending)
                .child(tab)
                .child(wrap_toggle)
        });

        let stats_el = stats.map(|(added, removed)| {
            let mut row = div()
                .flex()
                .flex_none()
                .items_center()
                .gap(scaled_px(5.0))
                .px(scaled_px(4.0))
                .text_size(theme.ui_text(11.0))
                .child(
                    div()
                        .debug_selector(|| "diff_bar_removed_stat".to_string())
                        .text_color(theme.colors.diff.removed.foreground)
                        .child(format!("-{removed}")),
                )
                .child(
                    div()
                        .debug_selector(|| "diff_bar_added_stat".to_string())
                        .text_color(theme.colors.diff.added.foreground)
                        .child(format!("+{added}")),
                );
            row.style().text.font_features =
                Some(crate::font_preferences::tabular_numerals_features(false));
            row
        });

        Some(
            div()
                .id("bottom_status_bar_diff_telemetry")
                .flex()
                .flex_none()
                .items_center()
                .gap(scaled_px(4.0))
                .px(scaled_px(6.0))
                .children(stats_el)
                .children(format_strip)
                .into_any_element(),
        )
    }
}

impl BarItemOwner for BottomStatusBarView {
    fn bar_items(
        &mut self,
        _action_bar: bool,
        window: &mut Window,
        cx: &mut gpui::Context<Self>,
    ) -> BarItems {
        let theme = AppTheme::current(cx);
        let filesystem_pending = self
            .root_view
            .upgrade()
            .is_some_and(|root| root.read(cx).file_operations.has_pending());
        let ui_scale_percent = crate::ui_scale::current(cx).percent;
        let scaled_px = crate::ui_scale::scaler(ui_scale_percent);

        // Zoom is per window, so it lives in the window's own footer. It shows
        // the percent only once this window is zoomed away from the default.
        let zoom_picker_invoker: SharedString = "ui_scale_picker".into();
        let zoom_picker_active = self
            .active_context_menu_invoker
            .as_ref()
            .is_some_and(|id| id.as_ref() == zoom_picker_invoker.as_ref());
        let zoomed = crate::ui_scale::window_override(cx, window.window_handle().window_id());
        let zoom_label = zoomed.map(crate::ui_scale::label).unwrap_or_default();
        let zoom_icon_color = if zoom_picker_active {
            theme.colors.accent.foreground
        } else {
            theme.colors.foreground.secondary
        };
        let zoom_button = components::Button::new("bottom_status_bar_zoom", zoom_label)
            .start_slot(components::ButtonSlot::custom(move |_| {
                div()
                    .debug_selector(|| "bottom_status_bar_zoom_icon".to_string())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(svg_icon(
                        "icons/zoom_in.svg",
                        zoom_icon_color,
                        scaled_px(14.0),
                    ))
            }))
            .style(components::ButtonStyle::Subtle)
            .borderless()
            .no_hover_border()
            .open(zoom_picker_active)
            .selected_bg(components::control_open_background(theme))
            .on_click_with_bounds(theme, cx, move |this, _e, bounds, window, cx| {
                this.open_popover_for_bounds(
                    PopoverKind::UiScalePicker.invoked_by(zoom_picker_invoker.clone()),
                    bounds,
                    window,
                    cx,
                );
            })
            .gitcomet_tooltip(theme, "Zoom this window".into())
            .debug_selector(|| "bottom_status_bar_zoom".to_string());

        // Pane collapse toggles live here (not floating inside the panes) so
        // they share one centerline with the zoom control.
        let (sidebar_collapsed, details_collapsed) = self
            .root_view
            .upgrade()
            .map(|view| {
                let root = view.read(cx);
                (root.sidebar_collapsed, root.details_collapsed)
            })
            .unwrap_or((false, false));

        // These footer toggles convey panel visibility through their icons and
        // tooltips, with ordinary button feedback and no persistent highlight.
        let sidebar_toggle = components::Button::new("sidebar_toggle", "")
            .start_slot(svg_icon(
                sidebar_toggle_icon_path(sidebar_collapsed),
                theme.colors.foreground.secondary,
                scaled_px(PANE_TOGGLE_ICON_SIZE_PX),
            ))
            .style(components::ButtonStyle::Transparent)
            .on_click(theme, cx, |this, _e, _w, cx| {
                let _ = this.root_view.request(RootRequest::ToggleSidebar, None, cx);
            })
            .gitcomet_tooltip(
                theme,
                if sidebar_collapsed {
                    "Show sidebar".into()
                } else {
                    "Hide sidebar".into()
                },
            );

        let details_toggle = components::Button::new("details_toggle", "")
            .start_slot(svg_icon(
                details_toggle_icon_path(details_collapsed),
                theme.colors.foreground.secondary,
                scaled_px(PANE_TOGGLE_ICON_SIZE_PX),
            ))
            .style(components::ButtonStyle::Transparent)
            .on_click(theme, cx, |this, _e, _w, cx| {
                let _ = this.root_view.request(RootRequest::ToggleDetails, None, cx);
            })
            .gitcomet_tooltip(
                theme,
                if details_collapsed {
                    "Show details panel".into()
                } else {
                    "Hide details panel".into()
                },
            );

        let (active_repo_id, active_hook_count, has_hook_warning) =
            Self::hook_activity_summary(&self.state);
        let keep_minimized =
            active_repo_id.is_some_and(|id| self.minimized_hook_activity_repos.contains(&id));
        let activity_icon_color = if active_hook_count > 0 {
            theme.colors.accent.foreground
        } else if has_hook_warning {
            theme.colors.status.warning.foreground
        } else {
            theme.colors.foreground.secondary
        };
        let activity_icon = components::ButtonSlot::custom(move |disabled| {
            let color = |color| theme.disabled_color_if(disabled, color);
            div()
                .flex()
                .items_center()
                .gap(scaled_px(3.0))
                .child(
                    div()
                        .debug_selector(|| "bottom_hook_activity_lightning".to_string())
                        .child(svg_icon(
                            "icons/lightning.svg",
                            color(activity_icon_color),
                            scaled_px(13.0),
                        )),
                )
                .when(active_hook_count > 0, |icon| {
                    icon.child(
                        div()
                            .debug_selector(|| "bottom_hook_activity_running".to_string())
                            .min_w(scaled_px(14.0))
                            .h(scaled_px(14.0))
                            .px(scaled_px(3.0))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(scaled_px(999.0))
                            .bg(color(with_alpha(
                                theme.colors.accent.foreground,
                                if theme.is_dark { 0.24 } else { 0.16 },
                            )))
                            .text_size(theme.ui_text(9.0))
                            .font_weight(FontWeight::BOLD)
                            .text_color(color(theme.colors.accent.foreground))
                            .child(active_hook_count.to_string()),
                    )
                })
                .when(has_hook_warning && active_hook_count == 0, |icon| {
                    icon.debug_selector(|| "bottom_hook_activity_warning".to_string())
                })
        });
        let hook_activity_button = components::Button::new("bottom_hook_activity", "")
            .selected(keep_minimized)
            .start_slot(activity_icon)
            .style(components::ButtonStyle::Subtle)
            .borderless()
            .disabled(active_repo_id.is_none())
            .on_click(theme, cx, move |this, _e, window, cx| {
                let Some(repo_id) = active_repo_id else {
                    return;
                };
                this.open_popover_centered(
                    PopoverKind::HookActivity {
                        repo_id,
                        operation_id: None,
                    },
                    window,
                    cx,
                );
            })
            .gitcomet_tooltip(
                theme,
                if keep_minimized {
                    "Git activity — keep minimized enabled".into()
                } else {
                    "Git activity".into()
                },
            )
            .debug_selector(|| "bottom_hook_activity".to_string());

        // External/community links (Website, Community, Editions) live in the
        // App Menu and Settings → About; the bottom status footer keeps only a
        // quiet release-notes version label (unless an extension provides an
        // edition strip).
        let name = crate::view::product_name();
        let version_label: SharedString =
            format!("v{}", gitcomet_core::identity::current().version()).into();
        let version_link = div()
            .id("bottom_status_bar_version")
            .debug_selector(|| "bottom_status_bar_version".to_string())
            .h(status_bar_item_height(ui_scale_percent, theme))
            .flex()
            .items_center()
            .text_size(theme.ui_text(11.0))
            .line_height(scaled_px(theme.metrics.ui_text(12.0)))
            .text_color(theme.colors.foreground.secondary)
            .tab_index(0)
            .control_interaction(InteractionStyle::link(theme), InteractionState::default())
            .when_some(crate::view::releases_url(), |link, url| {
                link.on_activate(
                    false,
                    controls::ControlActivation::Action,
                    cx.listener(move |_this, _e: &ClickEvent, _window, cx| {
                        cx.stop_propagation();
                        crate::view::platform_open::open_url_later(url, cx);
                    }),
                )
                .gitcomet_tooltip(theme, format!("View {name} releases").into())
            })
            .child(version_label);

        let mut items = BarItems::new(cx);
        items.push(BuiltinBarItem::SidebarToggle, sidebar_toggle);
        if filesystem_pending {
            items.push(
                BuiltinBarItem::FilesystemProgress,
                components::Button::new(
                    "filesystem_progress",
                    self.state
                        .filesystem
                        .progress
                        .as_ref()
                        .map(|progress| {
                            format!(
                                "Files: {}/{} · Cancel",
                                progress.completed_items, progress.total_items
                            )
                        })
                        .unwrap_or_else(|| "Files: waiting · Cancel".into()),
                )
                .borderless()
                .style(components::ButtonStyle::Subtle)
                .on_click(theme, cx, |this, _, _, cx| {
                    let _ =
                        this.root_view
                            .request(RootRequest::CancelFilesystemOperations, None, cx);
                }),
            );
        }
        items.extensions(&self.extension_items, &self.active_view);
        items.push(BuiltinBarItem::DetailsToggle, details_toggle);
        items.push(BuiltinBarItem::HookActivity, hook_activity_button);
        let documents = {
            let (documents_shown, picker_open) = self
                .root_view
                .upgrade()
                .map(|root| {
                    let root = root.read(cx);
                    (root.documents_active, root.document_picker_open(cx))
                })
                .unwrap_or_default();
            components::Button::new("bottom_documents", "")
                .start_slot(svg_icon(
                    "icons/file.svg",
                    theme.colors.foreground.secondary,
                    scaled_px(16.),
                ))
                .selected(documents_shown)
                .open(picker_open)
                .style(components::ButtonStyle::Subtle)
                .borderless()
                .on_click_with_bounds(theme, cx, |this, _, bounds, window, cx| {
                    let _ = this.root_view.request(
                        RootRequest::ToggleDocumentPicker(bounds),
                        Some(window),
                        cx,
                    );
                })
                .gitcomet_tooltip(theme, "Open a file…".into())
                .debug_selector(|| "bottom_documents".into())
        };
        items.push(BuiltinBarItem::Documents, documents);
        items.push(
            BuiltinBarItem::KeyboardShortcuts,
            components::Button::new("bottom_keyboard_shortcuts", "")
                .start_slot(svg_icon(
                    "icons/keyboard.svg",
                    theme.colors.foreground.secondary,
                    scaled_px(16.0),
                ))
                .style(components::ButtonStyle::Subtle)
                .borderless()
                .on_click(theme, cx, |this, _, window, cx| {
                    let _ =
                        this.root_view
                            .request(RootRequest::ToggleShortcutHelp, Some(window), cx);
                })
                .gitcomet_tooltip(theme, "Keyboard shortcuts".into())
                .debug_selector(|| "bottom_keyboard_shortcuts".into()),
        );
        items.push(BuiltinBarItem::Zoom, zoom_button);
        let branding = div()
            .flex()
            .items_center()
            .children(self.edition_strip.clone())
            .when(self.edition_strip.is_none(), |row| {
                row.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(scaled_px(6.0))
                        .pl(scaled_px(4.0))
                        .child(version_link)
                        .when(cfg!(debug_assertions), |row| {
                            row.child(
                                div()
                                    .id("build_dev_badge")
                                    .h(status_bar_item_height(ui_scale_percent, theme))
                                    .flex()
                                    .items_center()
                                    .text_size(theme.ui_text(10.0))
                                    .line_height(scaled_px(theme.metrics.ui_text(12.0)))
                                    .text_color(theme.colors.foreground.secondary)
                                    .child("DEV"),
                            )
                        }),
                )
            });
        items.push(BuiltinBarItem::Branding, branding);
        items
    }
}

impl Render for BottomStatusBarView {
    fn render(&mut self, window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        #[cfg(any(test, feature = "benchmarks"))]
        {
            self.render_count += 1;
        }
        let mut items = self.bar_items(false, window, cx);
        let theme = AppTheme::current(cx);
        let scale = crate::ui_scale::UiScale::current(cx);
        let diff_telemetry = self.render_diff_telemetry(theme, scale.percent(), cx);
        div()
            .id("bottom_status_bar")
            .debug_selector(|| "bottom_status_bar".into())
            .w_full()
            .h(bottom_status_bar_height(cx))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .px_2()
            .bg(theme.colors.surface.chrome)
            .when_some(
                crate::kit::window_chrome::client_frame_corner_rounding(theme, window),
                |d, rounding| {
                    d.when(rounding.bottom_left, |d| d.rounded_bl(rounding.radius))
                        .when(rounding.bottom_right, |d| d.rounded_br(rounding.radius))
                },
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(scale.px(2.0))
                    .h_full()
                    .children(bar_items::placed_views(
                        &self.relocated_items,
                        BarItemLocation::StatusBarStart,
                    ))
                    .children(items.take(BarItemLocation::StatusBarStart)),
            )
            .children(diff_telemetry)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(scale.px(2.0))
                    .h_full()
                    .children(bar_items::placed_views(
                        &self.relocated_items,
                        BarItemLocation::StatusBarEnd,
                    ))
                    .children(items.take(BarItemLocation::StatusBarEnd)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{details_toggle_icon_path, sidebar_toggle_icon_path};

    #[test]
    fn pane_toggle_arrows_only_appear_when_the_panel_is_collapsed() {
        assert_eq!(sidebar_toggle_icon_path(false), "icons/side_panel_left.svg");
        assert_eq!(
            sidebar_toggle_icon_path(true),
            "icons/side_panel_left_expand.svg"
        );
        assert_eq!(
            details_toggle_icon_path(false),
            "icons/side_panel_right.svg"
        );
        assert_eq!(
            details_toggle_icon_path(true),
            "icons/side_panel_right_expand.svg"
        );
    }
}
