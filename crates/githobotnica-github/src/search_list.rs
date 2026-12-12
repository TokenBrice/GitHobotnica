//! What the Pull requests and Issues lists share: pages that reload without
//! blanking, a search field that filters as you type and searches GitHub on
//! Enter, keyboard selection and history, a virtualized list with its
//! scrollbar, the footer that loads more, a resizable pane, its saved state,
//! and the views' action bar.

use crate::api::{self, IssueSummary, Page, PullSummary, login};
use crate::github::{CancellableTask, github, spawn_work_cancellable};
use crate::ui::{self, Load};
use crate::util::auth_session;
use gitcomet_extension_api::{RepositoryHandle, RepositoryViewContext, SettingsTarget};
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::components::{
    Button, ButtonSlot, ButtonStyle, ROW_HIGHLIGHT_INSET_PX, ResizeGripAxis, SplitDivider,
    TextInput, TextInputOptions, inline_icon_button, shortcut_keys_compact, skeleton_shimmer,
};
use gitcomet_ui_kit::font_preferences::ui_tabular_font_features;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, App, Context, Div, DragMoveEvent, DragMoveRefresh, Entity, FocusHandle, Keystroke,
    MouseButton, MouseDownEvent, Pixels, ScrollStrategy, SharedString, Stateful, Subscription,
    UniformListScrollHandle, WeakEntity, Window, div, px, relative, uniform_list,
};
use gitcomet_ui_kit::interaction::focus_outline;
use gitcomet_ui_kit::smooth_scroll::{SmoothScrollAxis, SmoothScrollElement};
use gitcomet_ui_kit::theme::AppTheme;
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use gitcomet_ui_kit::window_focus::keyboard_focus_shown;
use gitcomet_ui_kit::{Scrollbar, ScrollbarAxis, restrict_scroll_to_vertical_axis};
use serde::{Deserialize, Serialize};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

/// A list refreshes itself when its window comes back after this long.
const STALE_AFTER: Duration = Duration::from_secs(60);
/// Pane widths in design pixels.
const PANE_MIN: f32 = 300.0;
const PANE_DEFAULT: f32 = 420.0;
const PANE_MAX: f32 = 640.0;
/// Steps kept for Back and Forward.
const HISTORY: usize = 50;
/// Repositories whose list state a workspace keeps.
const SAVED_REPOSITORIES: usize = 32;

/// A row of a list: what selection keys on and what the search matches.
pub trait Listed {
    fn number(&self) -> u64;
    /// Whether the row matches `needle`, lowercased: its number, title,
    /// author, and the like.
    fn matches(&self, needle: &str) -> bool;
}

fn matches_any<'a>(number: u64, needle: &str, fields: impl IntoIterator<Item = &'a str>) -> bool {
    let digits = needle.strip_prefix('#').unwrap_or(needle);
    (!digits.is_empty() && number.to_string().starts_with(digits))
        || fields
            .into_iter()
            .any(|field| field.to_lowercase().contains(needle))
}

impl Listed for PullSummary {
    fn number(&self) -> u64 {
        self.number
    }

    fn matches(&self, needle: &str) -> bool {
        matches_any(
            self.number,
            needle,
            [
                self.title.as_str(),
                login(&self.author),
                self.head_ref_name.as_str(),
            ],
        )
    }
}

impl Listed for IssueSummary {
    fn number(&self) -> u64 {
        self.number
    }

    fn matches(&self, needle: &str) -> bool {
        matches_any(
            self.number,
            needle,
            [self.title.as_str(), login(&self.author)]
                .into_iter()
                .chain(self.labels.iter().map(|label| label.name.as_str())),
        )
    }
}

/// A list page fetch: given a cancel flag, the committed search, and the
/// cursor of the page to load.
pub type Fetch<T> =
    Box<dyn FnOnce(Arc<AtomicBool>, Option<String>, Option<String>) -> api::Result<Page<T>> + Send>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Retry {
    Reload,
    More,
}

/// How far a key moves the keyboard's row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    By(isize),
    Page(isize),
    First,
    Last,
}

/// What a key pressed on the list (not in a field) asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListKey {
    Step(Step),
    Open,
    Escape,
    Search,
    Refresh,
    TogglePane,
}

/// The list's keys: Up/k, Down/j, Page Up/Down, Home, End, Enter, Escape,
/// `/`, `r` or F5, and `[`.
pub fn list_key(keystroke: &Keystroke) -> Option<ListKey> {
    let modifiers = keystroke.modifiers;
    if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
        return None;
    }
    // Some layouts type `/` with Shift.
    if keystroke.key == "/" || keystroke.key_char.as_deref() == Some("/") {
        return Some(ListKey::Search);
    }
    if modifiers.shift {
        return None;
    }
    Some(match keystroke.key.as_str() {
        "up" | "k" => ListKey::Step(Step::By(-1)),
        "down" | "j" => ListKey::Step(Step::By(1)),
        "pageup" => ListKey::Step(Step::Page(-1)),
        "pagedown" => ListKey::Step(Step::Page(1)),
        "home" => ListKey::Step(Step::First),
        "end" => ListKey::Step(Step::Last),
        "enter" => ListKey::Open,
        "escape" => ListKey::Escape,
        "r" | "f5" => ListKey::Refresh,
        "[" => ListKey::TogglePane,
        _ => return None,
    })
}

/// What a key in the search field asks of its view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchAction {
    None,
    /// The committed search changed: load the list again.
    Reload,
    Open(u64),
    /// Escape in an empty field: back to the list.
    Leave,
}

/// Optional client-side filter predicate for [`SearchList`].
pub type RowFilter<T> = Rc<dyn Fn(&T) -> bool>;

/// One list's rows, search, selection, and pane.
pub struct SearchList<T> {
    pub list: Load<Page<T>>,
    /// A reload in flight while the loaded rows stay up.
    refreshing: bool,
    loading_more: bool,
    /// Prevents queuing duplicate deferred auto-pagination calls across frames
    /// before `load_more` sets `loading_more = true`.
    auto_load_queued: bool,
    /// A reload or next page that failed while rows were up.
    error: Option<(SharedString, Retry)>,
    request: u64,
    read_task: Option<CancellableTask>,
    resume_read: bool,
    /// The account session the rows belong to.
    pub session: Option<u64>,
    loaded_at: Option<Instant>,
    /// The search GitHub ran, once Enter committed it.
    query: Option<String>,
    pub search: Entity<TextInput>,
    /// The field's text, as last seen.
    text: String,
    /// Filters loaded rows as the user types, lowercased.
    needle: String,
    /// Optional client-side filter predicate (e.g., Drafts / Failing CI chips).
    extra_filter: Option<RowFilter<T>>,
    /// Indices into the page of the rows shown.
    visible: Vec<usize>,
    scroll: UniformListScrollHandle,
    row_height: Pixels,
    /// The row the keyboard is on.
    pub cursor: Option<u64>,
    /// The row shown beside the list.
    pub selected: Option<u64>,
    back: Vec<u64>,
    forward: Vec<u64>,
    /// The list pane's width in design pixels, and a drag resizing it.
    width: f32,
    resize: Option<(Pixels, f32)>,
    pub hidden: bool,
    /// The window came back: refresh on the next frame if stale.
    pub check_stale: bool,
    /// Focus the search field on the next frame.
    pub focus_search: bool,
}

impl<T: Listed + Send + 'static> SearchList<T> {
    pub fn new(placeholder: &'static str, cx: &mut App) -> Self {
        let options = TextInputOptions {
            placeholder: placeholder.into(),
            leading_icon: Some(ui::ICON_SEARCH),
            ..TextInputOptions::default()
        };
        Self {
            list: Load::Idle,
            refreshing: false,
            loading_more: false,
            auto_load_queued: false,
            error: None,
            request: 0,
            read_task: None,
            resume_read: false,
            session: None,
            loaded_at: None,
            query: None,
            search: cx.new(|cx| TextInput::new_inert(options, cx)),
            text: String::new(),
            needle: String::new(),
            extra_filter: None,
            visible: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            row_height: px(0.0),
            cursor: None,
            selected: None,
            back: Vec::new(),
            forward: Vec::new(),
            width: PANE_DEFAULT,
            resize: None,
            hidden: false,
            check_stale: false,
            focus_search: false,
        }
    }

    /// Loads the first page again. With `keep_rows`, loaded rows stay up
    /// under a spinner until the new ones land; a failure then keeps them.
    /// `done` runs once a result is applied.
    pub fn reload<V: 'static>(
        &mut self,
        keep_rows: bool,
        session: Option<u64>,
        fetch: Option<Fetch<T>>,
        access: fn(&mut V) -> &mut Self,
        done: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) {
        self.session = session;
        self.read_task = None;
        self.resume_read = false;
        self.request += 1;
        self.loading_more = false;
        self.auto_load_queued = false;
        self.error = None;
        let Some(fetch) = fetch else {
            self.list = Load::Idle;
            self.refreshing = false;
            self.refilter();
            cx.notify();
            return;
        };
        self.refreshing = keep_rows && self.list.ready().is_some();
        if !self.refreshing {
            self.list = Load::Loading;
            self.refilter();
        }
        let request = self.request;
        let query = self.query.clone();
        cx.notify();
        self.read_task = Some(spawn_work_cancellable(
            cx,
            move |cancel| fetch(cancel, query, None),
            move |view, result, cx| {
                let session = auth_session(github(cx).read(cx));
                let list = access(view);
                if list.request != request {
                    return;
                }
                list.read_task = None;
                list.refreshing = false;
                if list.session != session {
                    return;
                }
                match result {
                    Ok(page) => {
                        list.list = Load::Ready(page);
                        list.loaded_at = Some(Instant::now());
                    }
                    Err(error) if list.list.ready().is_some() => {
                        list.error = Some((error.to_string().into(), Retry::Reload));
                    }
                    Err(error) => list.list = Load::Failed(error.to_string().into()),
                }
                list.refilter();
                if list.query.is_some() || list.cursor.is_some() {
                    list.cursor = list.cursor_or_first();
                }
                done(view, cx);
                cx.notify();
            },
        ));
    }

    /// Appends the next page; a failure keeps the loaded rows.
    pub fn load_more<V: 'static>(
        &mut self,
        session: Option<u64>,
        fetch: Option<Fetch<T>>,
        access: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        self.auto_load_queued = false;
        if self.loading_more || self.refreshing || self.session != session {
            return;
        }
        let next = self.list.ready().and_then(|page| page.next.clone());
        let (Some(fetch), Some(next)) = (fetch, next) else {
            return;
        };
        self.loading_more = true;
        self.error = None;
        let request = self.request;
        let query = self.query.clone();
        cx.notify();
        self.read_task = Some(spawn_work_cancellable(
            cx,
            move |cancel| fetch(cancel, query, Some(next)),
            move |view, result, cx| {
                let session = auth_session(github(cx).read(cx));
                let list = access(view);
                if list.request != request {
                    return;
                }
                list.read_task = None;
                list.loading_more = false;
                if list.session != session {
                    return;
                }
                match (result, &mut list.list) {
                    (Ok(more), Load::Ready(page)) => {
                        let empty = more.items.is_empty();
                        page.append(more);
                        if empty {
                            page.next = None;
                        }
                    }
                    (Err(error), _) => {
                        list.error = Some((error.to_string().into(), Retry::More));
                    }
                    _ => {}
                }
                list.refilter();
                cx.notify();
            },
        ));
    }

    /// Stops a read while the view is hidden; [`Self::take_resume`] says
    /// whether to start it again.
    pub fn suspend(&mut self) {
        if self.read_task.take().is_some() {
            self.resume_read = matches!(self.list, Load::Loading) || self.refreshing;
            self.loading_more = false;
            self.auto_load_queued = false;
            self.refreshing = false;
        }
    }

    pub fn take_resume(&mut self) -> bool {
        std::mem::take(&mut self.resume_read)
    }

    /// Whether the window coming back should refresh the list.
    pub fn take_stale(&mut self) -> bool {
        std::mem::take(&mut self.check_stale)
            && self.read_task.is_none()
            && self
                .loaded_at
                .is_some_and(|loaded| loaded.elapsed() >= STALE_AFTER)
    }

    pub fn busy(&self) -> bool {
        self.refreshing || self.loading_more || matches!(self.list, Load::Loading)
    }

    pub fn items(&self) -> &[T] {
        self.list.ready().map_or(&[], |page| page.items.as_slice())
    }

    pub fn total_count(&self) -> Option<u64> {
        self.list.ready().map(|page| page.total)
    }

    /// Sets an optional client-side predicate (such as quick-filter chips) and
    /// immediately recomputes the visible indices.
    pub fn set_extra_filter(&mut self, filter: Option<RowFilter<T>>) {
        self.extra_filter = filter;
        self.auto_load_queued = false;
        self.refilter();
    }

    /// Whether rendering `range` nears the bottom of the loaded rows and should
    /// fetch the next page automatically. Strictly guards against error,
    /// rate-limit, and client-filter loops by refusing to auto-trigger when
    /// `self.error.is_some()`, `self.needle` is non-empty, or `self.extra_filter`
    /// is active (manual "Load more" in the footer still works while filtered).
    pub fn should_auto_load_more(&self, range: &Range<usize>) -> bool {
        !self.loading_more
            && !self.refreshing
            && !self.auto_load_queued
            && self.error.is_none()
            && self.needle.is_empty()
            && self.extra_filter.is_none()
            && self.list.ready().is_some_and(|page| page.next.is_some())
            && !self.visible.is_empty()
            && range.end.saturating_add(6) >= self.visible.len()
    }

    /// Marks an auto-pagination fetch as queued so consecutive frames do not
    /// schedule duplicate deferred loads before `load_more` runs.
    pub fn mark_auto_load_queued(&mut self) {
        self.auto_load_queued = true;
    }

    /// Whether `number` is newer than every loaded row: one just created.
    pub fn is_newer(&self, number: u64) -> bool {
        self.list.ready().is_some() && self.items().iter().all(|item| item.number() < number)
    }

    /// The `index`th row shown.
    pub fn row(&self, index: usize) -> Option<&T> {
        self.items().get(*self.visible.get(index)?)
    }

    fn position(&self, number: u64) -> Option<usize> {
        (0..self.visible.len()).find(|index| self.row(*index).map(Listed::number) == Some(number))
    }

    fn refilter(&mut self) {
        let needle = &self.needle;
        let extra = self.extra_filter.as_deref();
        self.visible.clear();
        if let Load::Ready(page) = &self.list {
            self.visible.extend(
                page.items
                    .iter()
                    .enumerate()
                    .filter(|(_, item)| {
                        (needle.is_empty() || item.matches(needle))
                            && extra.is_none_or(|pred| pred(item))
                    })
                    .map(|(index, _)| index),
            );
        }
    }

    /// The text the rows are filtered by: none once GitHub ran it.
    fn sync_needle(&mut self) -> bool {
        let trimmed = self.text.trim();
        let needle = if self.query.as_deref() == Some(trimmed) {
            String::new()
        } else {
            trimmed.to_lowercase()
        };
        if needle == self.needle {
            return false;
        }
        self.needle = needle;
        self.auto_load_queued = false;
        self.refilter();
        true
    }

    /// Moves the keyboard's row; it starts from the selected one.
    pub fn move_cursor(&mut self, step: Step) -> Option<u64> {
        let len = self.visible.len();
        if len == 0 {
            return None;
        }
        let last = len as isize - 1;
        let current = self
            .cursor
            .or(self.selected)
            .and_then(|number| self.position(number))
            .map(|index| index as isize);
        let page = {
            let state = self.scroll.0.borrow();
            let viewport = state.base_handle.bounds().size.height;
            if self.row_height > px(0.0) {
                ((viewport / self.row_height).floor() as isize - 1).max(1)
            } else {
                10
            }
        };
        let target = match (step, current) {
            (Step::First, _) => 0,
            (Step::Last, _) => last,
            (Step::By(delta), Some(index)) => index + delta,
            (Step::Page(delta), Some(index)) => index + delta * page,
            (Step::By(delta) | Step::Page(delta), None) => {
                if delta >= 0 {
                    0
                } else {
                    last
                }
            }
        }
        .clamp(0, last) as usize;
        let number = self.row(target)?.number();
        self.cursor = Some(number);
        self.scroll.scroll_to_item(target, ScrollStrategy::Nearest);
        Some(number)
    }

    /// The row Enter opens: the keyboard's, else the first shown.
    pub fn cursor_or_first(&self) -> Option<u64> {
        self.cursor
            .filter(|number| self.position(*number).is_some())
            .or_else(|| self.row(0).map(Listed::number))
    }

    /// Shows `number`, remembering the row it replaces for Back when
    /// `record`. False when it was shown already.
    pub fn select(&mut self, number: u64, record: bool) -> bool {
        self.cursor = Some(number);
        if let Some(index) = self.position(number) {
            self.scroll.scroll_to_item(index, ScrollStrategy::Nearest);
        }
        if self.selected == Some(number) {
            return false;
        }
        if record && let Some(previous) = self.selected {
            self.back.push(previous);
            if self.back.len() > HISTORY {
                self.back.remove(0);
            }
            self.forward.clear();
        }
        self.selected = Some(number);
        true
    }

    /// Forgets the selection and its history, for another remote or account.
    pub fn deselect(&mut self) {
        self.selected = None;
        self.cursor = None;
        self.back.clear();
        self.forward.clear();
    }

    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }

    pub fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }

    /// The row Back returns to, moving the shown one onto Forward.
    pub fn back(&mut self) -> Option<u64> {
        let number = self.back.pop()?;
        self.forward.extend(self.selected);
        Some(number)
    }

    pub fn forward(&mut self) -> Option<u64> {
        let number = self.forward.pop()?;
        self.back.extend(self.selected);
        Some(number)
    }

    pub fn has_text(&self) -> bool {
        !self.text.trim().is_empty()
    }

    /// Puts `text` in the field as the committed search.
    pub fn set_query(&mut self, text: String, cx: &mut App) {
        ui::set_input(&self.search, text.clone(), cx);
        self.query = Some(text.clone()).filter(|text| !text.is_empty());
        self.text = text;
        self.sync_needle();
    }

    /// Empties the field; true when GitHub's results must go too.
    pub fn clear_search(&mut self, cx: &mut App) -> bool {
        ui::set_input(&self.search, "", cx);
        self.text.clear();
        let had_query = self.query.take().is_some();
        self.sync_needle();
        had_query
    }

    /// Arrow keys in the search field move the same cursor as list keys.
    pub fn cursor_visible(&self, list: &FocusHandle, window: &Window, cx: &App) -> bool {
        keyboard_focus_shown()
            && (list.is_focused(window) || self.search.read(cx).focus_handle().is_focused(window))
    }

    pub fn focus_search_now(&self, window: &mut Window, cx: &mut App) {
        let focus = self.search.read(cx).focus_handle();
        window.focus(&focus, cx);
    }

    /// Answers the search field after it changed or took a key.
    pub fn search_event(&mut self, cx: &mut App) -> SearchAction {
        let (enter, escape, up, down) = self.search.update(cx, |input, _| {
            let keys = (
                input.take_enter_pressed(),
                input.take_escape_pressed(),
                input.take_arrow_up_pressed(),
                input.take_arrow_down_pressed(),
            );
            input.clear_transient_key_presses();
            keys
        });
        // The field also notifies for caret blinks and selection moves.
        let text = self.search.read(cx).text();
        if text != self.text {
            self.text = text.to_string();
            if self.text.trim().is_empty() && self.query.take().is_some() {
                self.sync_needle();
                return SearchAction::Reload;
            }
            if self.sync_needle() {
                self.cursor = self.row(0).map(Listed::number);
                self.scroll.scroll_to_item(0, ScrollStrategy::Top);
            }
        }
        if escape {
            if self.has_text() {
                return if self.clear_search(cx) {
                    SearchAction::Reload
                } else {
                    SearchAction::None
                };
            }
            return SearchAction::Leave;
        }
        if enter {
            let text = self.text.trim().to_string();
            let query = Some(text).filter(|text| !text.is_empty());
            if query != self.query {
                self.query = query;
                self.sync_needle();
                return SearchAction::Reload;
            }
            return self
                .cursor_or_first()
                .map_or(SearchAction::None, SearchAction::Open);
        }
        if up || down {
            self.move_cursor(Step::By(if up { -1 } else { 1 }));
        }
        SearchAction::None
    }

    pub fn width(&self, scale: UiScale) -> Pixels {
        scale.px(self.width)
    }

    pub fn design_width(&self) -> f32 {
        self.width
    }

    pub fn set_width(&mut self, width: f32) {
        self.width = width.clamp(PANE_MIN, PANE_MAX);
    }

    /// Clearable full-width search bar with a trailing `×` clear button when
    /// text is present and a compact `/` shortcut keycap hint when empty.
    /// Keeps >= 3px outer padding so the text input's 2.5px focus halo is never
    /// clipped by an ancestor container.
    pub fn search_bar<V: 'static>(
        &self,
        clear_id: &'static str,
        theme: AppTheme,
        scale: UiScale,
        on_clear: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) -> AnyElement {
        let has_text = self.has_text();
        let trailing: AnyElement = if has_text {
            inline_icon_button(
                clear_id,
                theme,
                scale.px(20.0),
                "icons/close.svg",
                scale.px(12.0),
                theme.colors.foreground.secondary,
                true,
            )
            .on_click(cx.listener(move |view, _, _, cx| on_clear(view, cx)))
            .gitcomet_tooltip(theme, "Clear search (Esc)".into())
            .into_any_element()
        } else {
            shortcut_keys_compact("/", theme.colors.foreground.secondary, scale).into_any_element()
        };
        div()
            .w_full()
            .flex()
            .items_center()
            .gap_1()
            .p(scale.px(3.0))
            .child(div().flex_1().min_w_0().child(self.search.clone()))
            .child(div().flex_none().child(trailing))
            .into_any_element()
    }

    /// The draggable split between the list and what it shows, backed by the
    /// shared `SplitDivider`. Double-clicking resets to the default pane width.
    pub fn divider<V: 'static>(
        &self,
        id: &'static str,
        theme: AppTheme,
        scale: UiScale,
        access: fn(&mut V) -> &mut Self,
        ended: fn(&mut V, &mut Context<V>),
        cx: &mut Context<V>,
    ) -> AnyElement {
        let end = move |view: &mut V, cx: &mut Context<V>| {
            if access(view).resize.take().is_some() {
                ended(view, cx);
                cx.notify();
            }
        };
        SplitDivider::new(id, id, ResizeGripAxis::Vertical)
            .thickness(scale.px(6.0))
            .dragging(self.resize.is_some())
            .idle_line(Some(theme.colors.stroke.hairline))
            .on_drag_start(cx.listener(move |view, event: &MouseDownEvent, _, cx| {
                gitcomet_ui_kit::press_gesture::claim_press(cx);
                let list = access(view);
                list.resize = Some((event.position.x, list.width));
                cx.notify();
            }))
            .on_double_click(cx.listener(move |view, _, _, cx| {
                let list = access(view);
                list.resize = None;
                list.set_width(PANE_DEFAULT);
                ended(view, cx);
                cx.notify();
            }))
            .render(theme, scale)
            .on_drag(PaneResize, |_, _, _, cx| cx.new(|_| DragGhost))
            .drag_move_refresh(DragMoveRefresh::Preview)
            .on_drag_move(
                cx.listener(move |view, event: &DragMoveEvent<PaneResize>, _, cx| {
                    let list = access(view);
                    let Some((start, width)) = list.resize else {
                        return;
                    };
                    let moved = scale.design_units_from_pixels(event.event.position.x - start);
                    let before = list.width;
                    list.set_width(width + moved);
                    if list.width != before {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |view, _, _, cx| end(view, cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(move |view, _, _, cx| end(view, cx)),
            )
            .into_any_element()
    }

    /// A spinner beside the title while anything loads.
    pub fn busy_indicator(
        &self,
        id: &'static str,
        theme: AppTheme,
        scale: UiScale,
    ) -> Option<AnyElement> {
        self.busy().then(|| {
            gitcomet_ui_kit::icons::svg_spinner(
                id,
                theme.colors.foreground.secondary,
                scale.px(14.0),
            )
            .into_any_element()
        })
    }

    /// The list area: placeholder rows while loading, the failure with a
    /// retry, the rows (with guarded auto-pagination near the end), or why
    /// there are none.
    #[allow(clippy::too_many_arguments)]
    pub fn content<V: 'static>(
        &mut self,
        id: &'static str,
        noun: &'static str,
        row_height: Pixels,
        theme: AppTheme,
        scale: UiScale,
        window: &Window,
        cx: &mut Context<V>,
        access: fn(&mut V) -> &mut Self,
        rows: impl Fn(&mut V, Range<usize>, &mut Window, &mut Context<V>) -> Vec<AnyElement> + 'static,
        more: fn(&mut V, &mut Context<V>),
        reload: fn(&mut V, &mut Context<V>),
    ) -> AnyElement {
        self.row_height = row_height;
        let page = match &self.list {
            Load::Idle | Load::Loading => {
                return placeholder_rows(theme, scale, row_height, window, cx);
            }
            Load::Failed(error) => {
                return ui::error_state(
                    theme,
                    scale,
                    error.clone(),
                    cx.listener(move |view, _, _, cx| reload(view, cx)),
                )
                .into_any_element();
            }
            Load::Ready(page) => page,
        };
        if page.items.is_empty() {
            let text = match &self.query {
                Some(query) => format!("No {noun} match “{query}”."),
                None => format!("No {noun} here."),
            };
            return ui::empty(theme, text).into_any_element();
        }
        let footer = self.footer(noun, theme, scale, cx, more, reload);
        let body = if self.visible.is_empty() {
            let msg = if self.has_text() {
                format!(
                    "Nothing loaded matches “{}”. Press Enter to search GitHub.",
                    self.text.trim()
                )
            } else {
                format!("No loaded {noun} match the active quick filters.")
            };
            ui::empty(theme, msg).into_any_element()
        } else {
            let list = uniform_list(
                id,
                self.visible.len(),
                cx.processor(move |view, range: Range<usize>, window, cx| {
                    let list = access(view);
                    if list.should_auto_load_more(&range) {
                        list.mark_auto_load_queued();
                        cx.defer_in(window, move |view, _, cx| more(view, cx));
                    }
                    rows(view, range, window, cx)
                }),
            )
            .size_full()
            .pt(scale.px(2.0))
            .pr(Scrollbar::gutter(ScrollbarAxis::Vertical))
            .track_scroll(&self.scroll);
            let list = SmoothScrollElement::wrap_uniform_list(
                SharedString::from(format!("{id}-smooth")),
                SmoothScrollAxis::Vertical,
                &self.scroll,
                restrict_scroll_to_vertical_axis(list),
            );
            div()
                .relative()
                .size_full()
                .child(list)
                .child(
                    Scrollbar::new(
                        SharedString::from(format!("{id}-scrollbar")),
                        self.scroll.clone(),
                    )
                    .auto_hide()
                    .render(theme),
                )
                .into_any_element()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(div().flex_1().min_h(px(0.0)).child(body))
            .child(footer)
            .into_any_element()
    }

    /// How much of the list is loaded, and a way to load more or retry.
    fn footer<V: 'static>(
        &self,
        noun: &'static str,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<V>,
        more: fn(&mut V, &mut Context<V>),
        reload: fn(&mut V, &mut Context<V>),
    ) -> AnyElement {
        let Some(page) = self.list.ready() else {
            return div().into_any_element();
        };
        let shown = page.items.len();
        let mut summary = format!("{shown} of {} {noun}", page.total);
        if !self.needle.is_empty() || self.extra_filter.is_some() {
            summary.push_str(&format!(" · {} shown", self.visible.len()));
        }
        let row = div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_t_1()
            .border_color(theme.colors.stroke.hairline)
            .text_size(theme.ui_text(TypeScale::CAPTION))
            .text_color(theme.colors.foreground.secondary)
            .font_features(ui_tabular_font_features())
            .child(div().min_w(px(0.0)).truncate().child(summary));
        let action = if let Some((error, retry)) = &self.error {
            let retry = *retry;
            div()
                .flex()
                .min_w(px(0.0))
                .items_center()
                .gap_2()
                .child(
                    div()
                        .id("gh-list-error")
                        .min_w(px(0.0))
                        .truncate()
                        .text_color(theme.colors.status.danger.foreground)
                        .child(error.clone())
                        .gitcomet_tooltip(theme, error.clone()),
                )
                .child(Button::new("gh-list-retry", "Retry").on_click(
                    theme,
                    cx,
                    move |view, _, _, cx| match retry {
                        Retry::More => more(view, cx),
                        Retry::Reload => reload(view, cx),
                    },
                ))
                .into_any_element()
        } else if page.next.is_some() {
            let button = if self.loading_more {
                Button::new("gh-list-more", "Loading…").start_slot(ButtonSlot::spinner(
                    "gh-list-more-spinner",
                    theme.colors.foreground.secondary,
                    scale.px(12.0),
                ))
            } else {
                Button::new("gh-list-more", "Load more")
            };
            button
                .disabled(self.loading_more || self.refreshing)
                .on_click(theme, cx, move |view, _, _, cx| more(view, cx))
                .into_any_element()
        } else if (shown as u64) < page.total {
            div()
                .flex_none()
                .child("GitHub lists the first 1000 only")
                .into_any_element()
        } else {
            div().into_any_element()
        };
        row.child(action).into_any_element()
    }
}

/// Structured avatar + 2-line shimmer skeleton rows matching row anatomy.
pub fn placeholder_rows(
    theme: AppTheme,
    scale: UiScale,
    row_height: Pixels,
    window: &Window,
    cx: &App,
) -> AnyElement {
    div()
        .size_full()
        .overflow_hidden()
        .flex()
        .flex_col()
        .px(scale.px(ROW_HIGHLIGHT_INSET_PX))
        .pt(scale.px(2.0))
        .children((0usize..10).map(|index| {
            let avatar = scale.px(18.0);
            div()
                .h(row_height)
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .px(scale.px(10.0))
                .child(
                    div()
                        .size(avatar)
                        .flex_none()
                        .rounded(avatar * 0.5)
                        .overflow_hidden()
                        .child(skeleton_shimmer(
                            ("gh-skel-avatar", index),
                            theme,
                            window,
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap(scale.px(6.0))
                        .child(
                            div()
                                .h(scale.px(11.0))
                                .w(relative(0.58 + (index % 3) as f32 * 0.11))
                                .child(skeleton_shimmer(
                                    ("gh-skel-title", index),
                                    theme,
                                    window,
                                    cx,
                                )),
                        )
                        .child(
                            div()
                                .h(scale.px(8.0))
                                .w(relative(0.36 + (index % 2) as f32 * 0.12))
                                .child(skeleton_shimmer(
                                    ("gh-skel-meta", index),
                                    theme,
                                    window,
                                    cx,
                                )),
                        ),
                )
        }))
        .into_any_element()
}

/// The selected row's leading accent, inset cleanly from the left edge so it
/// never collides with the 2px inset keyboard focus ring.
pub fn selection_bar(theme: AppTheme, scale: UiScale) -> AnyElement {
    div()
        .absolute()
        .left(scale.px(3.0))
        .top(scale.px(7.0))
        .bottom(scale.px(7.0))
        .w(scale.px(2.0))
        .rounded(scale.px(1.0))
        .bg(theme.colors.accent.foreground)
        .into_any_element()
}

/// Applies unified keyboard focus ring and inset left selection bar styling so
/// the focus ring never clips or collides with `selection_bar`.
pub fn apply_row_focus_and_selection(
    row: Stateful<Div>,
    selected: bool,
    focused_cursor: bool,
    theme: AppTheme,
    scale: UiScale,
) -> Stateful<Div> {
    row.when(focused_cursor, |row| {
        row.shadow(vec![focus_outline(theme.colors.interaction.focus_ring)])
    })
    .when(selected, |row| row.child(selection_bar(theme, scale)))
}

/// A row's comment count, formatted with tabular numerals.
pub fn comment_chip(theme: AppTheme, scale: UiScale, count: u64) -> AnyElement {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_0p5()
        .font_features(ui_tabular_font_features())
        .child(ui::icon(
            ui::ICON_COMMENT,
            theme.colors.foreground.secondary,
            scale.scale_f32(12.0),
        ))
        .child(count.to_string())
        .into_any_element()
}

/// The hidden list's stand-in: a sleek 28px vertical icon rail with expand
/// chevron, search shortcut button, and an active filter indicator.
pub fn collapsed_pane<V: 'static>(
    id: &'static str,
    theme: AppTheme,
    scale: UiScale,
    active_filter: Option<SharedString>,
    cx: &mut Context<V>,
    show: fn(&mut V, &mut Context<V>),
    focus_search: fn(&mut V, &mut Context<V>),
) -> AnyElement {
    let search_id: SharedString = format!("{id}-search").into();
    let filter_id: SharedString = format!("{id}-filter-dot").into();
    div()
        .flex_none()
        .w(scale.px(28.0))
        .h_full()
        .py_1p5()
        .flex()
        .flex_col()
        .items_center()
        .gap_1p5()
        .bg(theme.colors.surface.panel)
        .border_r_1()
        .border_color(theme.colors.stroke.hairline)
        .child(
            inline_icon_button(
                id,
                theme,
                scale.px(22.0),
                "icons/chevron_right.svg",
                scale.px(13.0),
                theme.colors.foreground.secondary,
                true,
            )
            .on_click(cx.listener(move |view, _, _, cx| show(view, cx)))
            .gitcomet_tooltip(theme, "Show list ([)".into()),
        )
        .child(
            inline_icon_button(
                search_id,
                theme,
                scale.px(22.0),
                ui::ICON_SEARCH,
                scale.px(13.0),
                theme.colors.foreground.secondary,
                true,
            )
            .on_click(cx.listener(move |view, _, _, cx| focus_search(view, cx)))
            .gitcomet_tooltip(theme, "Search list (/)".into()),
        )
        .when_some(active_filter, |rail, label| {
            rail.child(
                div()
                    .id(filter_id)
                    .size(scale.px(6.0))
                    .rounded(scale.px(3.0))
                    .bg(theme.colors.accent.foreground)
                    .gitcomet_tooltip(theme, format!("Active filter: {label}").into()),
            )
        })
        .into_any_element()
}

/// What a list shows while no account is signed in: why, and the ways to
/// sign in.
pub fn signed_out<V: 'static>(
    context: &RepositoryViewContext,
    reason: String,
    theme: AppTheme,
    scale: UiScale,
    cx: &mut Context<V>,
) -> AnyElement {
    let account = github(cx);
    let window = context.window.clone();
    let card = ui::signed_out_card(
        theme,
        scale,
        move |_, _, cx| account.update(cx, |account, cx| account.check(cx)),
        move |_, _, cx| {
            let _ = window
                .open_settings_at(SettingsTarget::Extension(crate::router::settings_id()), cx);
        },
    );
    // The card already says how to sign in with no login at all.
    let reason = (!reason.starts_with("No GitHub login found.")).then(|| ui::muted(theme, reason));
    div().p_3().child(card.children(reason)).into_any_element()
}

/// Marks a drag of the list's divider.
pub struct PaneResize;

struct DragGhost;

impl Render for DragGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.0))
    }
}

/// A list view's state worth keeping in the workspace, per repository.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct SavedList {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<f32>,
}

fn repository_key(context: &RepositoryViewContext) -> String {
    context.repository.workdir().to_string_lossy().into_owned()
}

/// What `view` (`pulls` or `issues`) saved for this repository.
pub fn saved(context: &RepositoryViewContext, view: &str, cx: &App) -> SavedList {
    context
        .window
        .workspace_state(&crate::extension_id(), cx)
        .ok()
        .flatten()
        .and_then(|state| {
            let saved = state
                .get("lists")?
                .get(repository_key(context))?
                .get(view)?;
            serde_json::from_value(saved.clone()).ok()
        })
        .unwrap_or_default()
}

/// Saves `list` for `view`, keeping whatever else the workspace holds.
pub fn save(context: &RepositoryViewContext, view: &str, list: &SavedList, cx: &mut App) {
    let extension = crate::extension_id();
    let Ok(value) = serde_json::to_value(list) else {
        return;
    };
    let mut state = context
        .window
        .workspace_state(&extension, cx)
        .ok()
        .flatten()
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    let key = repository_key(context);
    let lists = state
        .as_object_mut()
        .expect("the state is an object")
        .entry("lists")
        .or_insert_with(|| serde_json::json!({}));
    if !lists.is_object() {
        *lists = serde_json::json!({});
    }
    let lists = lists.as_object_mut().expect("lists is an object");
    while lists.len() >= SAVED_REPOSITORIES && !lists.contains_key(&key) {
        let Some(oldest) = lists.keys().next().cloned() else {
            break;
        };
        lists.remove(&oldest);
    }
    let entry = lists.entry(key).or_insert_with(|| serde_json::json!({}));
    if !entry.is_object() {
        *entry = serde_json::json!({});
    }
    entry
        .as_object_mut()
        .expect("the entry is an object")
        .insert(view.to_string(), value);
    let _ = context.window.set_workspace_state(&extension, state, cx);
}

/// What the action bar shows for a list view.
pub struct ListStatus {
    pub busy: bool,
    pub can_create: bool,
    /// Whether the list is hidden; `None` while there is nothing to hide
    /// it beside.
    pub list_hidden: Option<bool>,
    pub web_url: Option<String>,
}

/// A list view the action bar drives.
pub trait ListHost: Render + Sized {
    const ID: &'static str;
    const NEW_LABEL: &'static str;
    const REFRESH_TOOLTIP: &'static str;
    fn find(repository: &RepositoryHandle, cx: &App) -> Option<Entity<Self>>;
    fn status(&self) -> ListStatus;
    fn create(&mut self, cx: &mut Context<Self>);
    fn refresh(&mut self, cx: &mut Context<Self>);
    fn toggle_list(&mut self, cx: &mut Context<Self>);
}

/// The action bar while a list view is selected: create, refresh, show or
/// hide the list, and open the list on GitHub.
pub struct ListActions<V: 'static> {
    context: RepositoryViewContext,
    view: Option<WeakEntity<V>>,
    _observe: Option<Subscription>,
}

impl<V: ListHost> ListActions<V> {
    pub fn new(context: RepositoryViewContext, cx: &mut Context<Self>) -> Self {
        let view = V::find(&context.repository, cx);
        let observe = view
            .as_ref()
            .map(|view| cx.observe(view, |_, _, cx| cx.notify()));
        Self {
            context,
            view: view.map(|view| view.downgrade()),
            _observe: observe,
        }
    }

    fn with_view(&self, cx: &mut Context<Self>, run: impl FnOnce(&mut V, &mut Context<V>)) {
        if let Some(view) = self.view.as_ref().and_then(WeakEntity::upgrade) {
            view.update(cx, run);
        }
    }
}

impl<V: ListHost> Render for ListActions<V> {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.context.window.theme(cx);
        let scale = UiScale::current(cx);
        let root = div().id(V::ID).flex().items_center().gap_1();
        let Some(view) = self.view.as_ref().and_then(WeakEntity::upgrade) else {
            return root;
        };
        let status = view.read(cx).status();
        let secondary = theme.colors.foreground.secondary;
        root.child(
            Button::new(SharedString::from(format!("{}-new", V::ID)), V::NEW_LABEL)
                .style(ButtonStyle::Filled)
                .disabled(!status.can_create)
                .on_click(theme, cx, |this, _, _, cx| this.with_view(cx, V::create)),
        )
        .child(
            Button::new(SharedString::from(format!("{}-refresh", V::ID)), "Refresh")
                .start_slot(if status.busy {
                    ButtonSlot::spinner(
                        SharedString::from(format!("{}-refresh-spinner", V::ID)),
                        secondary,
                        scale.px(12.0),
                    )
                } else {
                    ui::icon("icons/refresh.svg", secondary, scale.scale_f32(12.0)).into()
                })
                .on_click(theme, cx, |this, _, _, cx| this.with_view(cx, V::refresh))
                .gitcomet_tooltip(theme, V::REFRESH_TOOLTIP.into()),
        )
        .when_some(status.list_hidden, |row, hidden| {
            row.child(
                Button::new(
                    SharedString::from(format!("{}-toggle-list", V::ID)),
                    if hidden { "Show list" } else { "Hide list" },
                )
                .on_click(theme, cx, |this, _, _, cx| {
                    this.with_view(cx, V::toggle_list)
                })
                .gitcomet_tooltip(theme, "Show or hide the list ([)".into()),
            )
        })
        .when_some(status.web_url, |row, url| {
            row.child(
                Button::new(
                    SharedString::from(format!("{}-web", V::ID)),
                    "Open on GitHub",
                )
                .on_click(theme, cx, move |this, _, _, cx| {
                    crate::util::open_https_url(&this.context.window, &url, cx);
                }),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gitcomet_ui_kit::gpui::Modifiers;

    fn key(key: &str, modifiers: Modifiers) -> Keystroke {
        Keystroke {
            modifiers,
            key: key.into(),
            key_char: None,
        }
    }

    #[test]
    fn list_keys_ignore_chords() {
        let plain = Modifiers::default();
        assert_eq!(list_key(&key("j", plain)), Some(ListKey::Step(Step::By(1))));
        assert_eq!(
            list_key(&key("up", plain)),
            Some(ListKey::Step(Step::By(-1)))
        );
        assert_eq!(list_key(&key("r", plain)), Some(ListKey::Refresh));
        assert_eq!(list_key(&key("f5", plain)), Some(ListKey::Refresh));
        assert_eq!(list_key(&key("[", plain)), Some(ListKey::TogglePane));
        assert_eq!(list_key(&key("/", plain)), Some(ListKey::Search));
        assert_eq!(list_key(&key("j", Modifiers::shift())), None);
        assert_eq!(list_key(&key("r", Modifiers::control())), None);
        assert_eq!(list_key(&key("x", plain)), None);
    }

    #[test]
    fn numbers_match_by_prefix_and_text_case_insensitively() {
        assert!(matches_any(1234, "#12", ["Title"]));
        assert!(matches_any(1234, "12", ["Title"]));
        assert!(matches_any(1234, "itl", ["Title"]));
        assert!(!matches_any(1234, "#9", ["Title"]));
        assert!(!matches_any(1234, "zzz", ["Title"]));
    }

    struct Dummy(u64);
    impl Listed for Dummy {
        fn number(&self) -> u64 {
            self.0
        }
        fn matches(&self, needle: &str) -> bool {
            self.0.to_string().contains(needle)
        }
    }

    #[gpui::test]
    fn search_navigation_opens_the_highlighted_match(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            let mut list = SearchList::<Dummy>::new("Search", cx);
            list.list = Load::Ready(Page::for_test(
                vec![Dummy(12), Dummy(8), Dummy(21)],
                3,
                None,
            ));
            ui::set_input(&list.search, "1", cx);
            assert_eq!(list.search_event(cx), SearchAction::None);
            assert_eq!(list.cursor, Some(12));
            assert_eq!(list.move_cursor(Step::By(1)), Some(21));
            assert_eq!(list.cursor_or_first(), Some(21));
            assert_eq!(list.move_cursor(Step::By(-1)), Some(12));
        });
    }

    #[gpui::test]
    fn auto_pagination_guards_against_error_and_in_flight_loops(cx: &mut gpui::TestAppContext) {
        struct Holder(SearchList<Dummy>);

        let holder = cx.new(|cx| {
            let mut list = SearchList::<Dummy>::new("Search", cx);
            list.list = Load::Ready(Page::for_test(
                (1..=20).map(Dummy).collect(),
                50,
                Some("cursor-2".into()),
            ));
            list.refilter();
            Holder(list)
        });

        holder.update(cx, |holder, cx| {
            let list = &mut holder.0;
            assert!(!list.should_auto_load_more(&(0..10)));
            assert!(list.should_auto_load_more(&(8..14)));
            assert!(list.should_auto_load_more(&(14..20)));

            // Queued guard prevents duplicate triggers on consecutive frames.
            list.mark_auto_load_queued();
            assert!(!list.should_auto_load_more(&(14..20)));

            // An early return from `load_more` must clear `auto_load_queued` so
            // pagination cannot wedge.
            list.load_more(Some(999), None, |h: &mut Holder| &mut h.0, cx);
            assert!(!list.auto_load_queued);
            assert!(list.should_auto_load_more(&(14..20)));

            // Active client-side needle blocks auto-load and clears queued state.
            list.mark_auto_load_queued();
            list.text = "1".to_string();
            assert!(list.sync_needle());
            assert!(!list.auto_load_queued);
            assert!(!list.should_auto_load_more(&(0..list.visible.len())));
            list.text.clear();
            assert!(list.sync_needle());
            assert!(list.should_auto_load_more(&(14..20)));

            // Active client-side extra_filter blocks auto-load and clears queued state.
            list.mark_auto_load_queued();
            list.set_extra_filter(Some(Rc::new(|item: &Dummy| item.0.is_multiple_of(2))));
            assert!(!list.auto_load_queued);
            assert!(!list.should_auto_load_more(&(0..list.visible.len())));
            list.set_extra_filter(None);
            assert!(list.should_auto_load_more(&(14..20)));

            // Error guard strictly blocks automatic retry loops until manual Retry.
            list.error = Some(("Rate limit exceeded".into(), Retry::More));
            assert!(!list.should_auto_load_more(&(14..20)));
            list.error = None;

            // Loading guard prevents overlapping requests.
            list.loading_more = true;
            assert!(!list.should_auto_load_more(&(14..20)));
        });
    }
}
