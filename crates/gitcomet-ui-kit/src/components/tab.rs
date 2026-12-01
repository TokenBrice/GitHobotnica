use super::{ControlInteractionExt, InteractionState, InteractionStyle};
use crate::elevation::{ElevationLevel, elevation_shadows, specular_top_highlight_inset};
use crate::theme::AppTheme;
use gpui::prelude::*;
use gpui::{AnyElement, Div, ElementId, FontWeight, IntoElement, Stateful, div, px};

/// Floating capsule tab height centered inside the 38px title bar. Fixed like
/// the rest of the window chrome (see `chrome::chrome_scale`).
pub(super) const TAB_HEIGHT_PX: f32 = 28.0;

fn active_capsule_shadows(theme: AppTheme) -> Vec<gpui::BoxShadow> {
    let mut shadows = elevation_shadows(theme, ElevationLevel::Control);
    if let Some(rim) = shadows.last_mut() {
        *rim = specular_top_highlight_inset(theme, 1.0);
    }
    shadows
}

pub struct Tab {
    div: Stateful<Div>,
    selected: bool,
    horizontal_padding: Option<gpui::Pixels>,
    natural_width: Option<gpui::Pixels>,
    end_slot: Option<AnyElement>,
    children: Vec<AnyElement>,
}

impl Tab {
    const TAB_VERTICAL_PADDING_PX: f32 = 1.0;
    const TAB_HORIZONTAL_PADDING_PX: f32 = 10.0;
    /// Half the gutter between two neighbouring tabs. Public so anything
    /// painted into that shared gap (the idle-tab separator) tracks it.
    pub const HORIZONTAL_MARGIN_PX: f32 = 3.0;
    /// Tabs shrink no further than this before the strip scrolls. Public so
    /// tests can pin the floor without restating the number.
    pub const MIN_WIDTH_PX: f32 = 126.0;
    /// Vertical room a tab gives its children: its height less top/bottom
    /// padding and its 1px top/bottom capsule borders. Whatever the strip puts
    /// in a tab has to fit in here, so the strip asserts against it at build
    /// time.
    pub const CONTENT_HEIGHT_PX: f32 = TAB_HEIGHT_PX - Self::TAB_VERTICAL_PADDING_PX * 2.0 - 2.0;

    pub fn new(id: impl Into<ElementId>) -> Self {
        let id = id.into();
        Self {
            div: div().id(id.clone()),
            selected: false,
            horizontal_padding: None,
            natural_width: None,
            end_slot: None,
            children: Vec::new(),
        }
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    /// Overrides the default side padding.
    pub fn horizontal_padding(mut self, padding: gpui::Pixels) -> Self {
        self.horizontal_padding = Some(padding);
        self
    }

    /// Lets the layout grow this tab evenly from its minimum width up to its
    /// natural width. Tabs with short labels reach their cap first, leaving
    /// the remaining space for longer labels without a measured-width redraw.
    pub fn responsive_width(mut self, natural_width: gpui::Pixels) -> Self {
        self.natural_width = Some(natural_width);
        self
    }

    /// Natural border-box width for `content_width`, including the tab's
    /// padding and side borders. The trailing action is an overlay and does
    /// not participate in this width.
    pub fn natural_width(
        content_width: gpui::Pixels,
        horizontal_padding: gpui::Pixels,
    ) -> gpui::Pixels {
        let chrome = horizontal_padding * 2.0
            // Left and right borders are physical one-pixel rules.
            + px(2.0);
        (content_width + chrome).max(px(Self::MIN_WIDTH_PX))
    }

    pub fn end_slot(mut self, slot: impl IntoElement) -> Self {
        self.end_slot = Some(slot.into_any_element());
        self
    }

    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }

    pub fn render(self, theme: AppTheme) -> Stateful<Div> {
        let horizontal_padding = self
            .horizontal_padding
            .unwrap_or_else(|| px(Self::TAB_HORIZONTAL_PADDING_PX));
        let text_color = if self.selected {
            theme.colors.foreground.primary
        } else {
            theme.colors.foreground.secondary
        };
        let natural_width = self.natural_width;
        let end_slot = self.end_slot.map(|slot| {
            div()
                .absolute()
                .top(px(Self::TAB_VERTICAL_PADDING_PX))
                .bottom(px(Self::TAB_VERTICAL_PADDING_PX))
                .right(horizontal_padding)
                .flex()
                .items_center()
                .justify_center()
                .child(slot)
        });

        // Floating capsule tab centered in the unified title bar. Every tab
        // reserves a 1px border so switching selection never shifts its label.
        // Active tabs float on `surface.raised` with Control elevation and a
        // quiet hairline border; inactive tabs stay transparent at rest and
        // reveal a soft translucent hover pill.
        let mut base = self
            .div
            .group("tab")
            .h(px(TAB_HEIGHT_PX))
            .min_w(px(Self::MIN_WIDTH_PX))
            .mx(px(Self::HORIZONTAL_MARGIN_PX))
            .px(horizontal_padding)
            .py(px(Self::TAB_VERTICAL_PADDING_PX))
            .relative()
            .flex()
            .items_center()
            .rounded(px(theme.radii.control))
            .rounded_smoothing_ios()
            .border_1()
            .border_color(if self.selected {
                theme.colors.stroke.hairline
            } else {
                gpui::rgba(0x00000000)
            })
            .when(self.selected, |tab| {
                tab.font_weight(FontWeight::MEDIUM)
                    .shadow(active_capsule_shadows(theme))
            })
            .text_color(text_color)
            .block_mouse_except_scroll()
            .children(self.children)
            .children(end_slot);

        if let Some(width) = natural_width {
            // A zero flex basis makes every tab start at the same minimum.
            // Flex max-width then freezes short tabs as soon as they are full
            // and redistributes the remaining room among longer tabs.
            base = base.flex_1().max_w(width);
        }

        let hover_feedback = gpui::StyleRefinement::default()
            .bg(theme.hover_overlay())
            .text_color(theme.colors.foreground.primary);
        let pressed_feedback = gpui::StyleRefinement::default()
            .bg(theme.active_overlay())
            .text_color(theme.colors.foreground.primary);
        let interaction_style = if self.selected {
            let active_text =
                gpui::StyleRefinement::default().text_color(theme.colors.foreground.primary);
            InteractionStyle::new(theme)
                .hover(active_text.clone())
                .pressed(active_text)
                .selection_outline(false)
        } else {
            InteractionStyle::new(theme)
                .hover(hover_feedback)
                .pressed(pressed_feedback)
                .selection_outline(false)
        };
        base = base.control_interaction(
            interaction_style,
            InteractionState::default().selected(self.selected, theme.colors.surface.raised),
        );

        base
    }
}
