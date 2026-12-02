//! Row rendering, ANSI/search highlight slicing, theme ink caching, and
//! panel chrome helpers for [`super::JobLogView`].

use super::search::{Matcher, VisualRow, char_cells};
use super::{
    ANNOTATION_ROW_HEIGHT, ICON_CHEVRON_DOWN, ICON_CHEVRON_RIGHT, ICON_COPY, ICON_ERROR,
    ICON_WARNING, JobLogView, MAX_DRAWN_BYTES, MONO_ADVANCE,
};
use crate::actions::api::JobAnnotation;
use crate::actions::logs::{
    AnsiColor, AnsiStyle, LogAnnotationKind, ParsedJobLog, ParsedLogLine, StyledSpan,
};
use crate::actions::style::{self, FlowPalette};
use crate::ui;
use gitcomet_ui_kit::appearance::TypeScale;
use gitcomet_ui_kit::bundled_fonts::UI_MONOSPACE_FONT_FAMILY;
use gitcomet_ui_kit::components::{
    InteractiveRowExt, InteractiveRowState, InteractiveRowStyle, control_height,
};
use gitcomet_ui_kit::font_preferences::tabular_numerals_features;
use gitcomet_ui_kit::gpui::prelude::*;
use gitcomet_ui_kit::gpui::{
    AnyElement, Context, Div, FontStyle, FontWeight, HighlightStyle, Hsla, MouseButton,
    MouseDownEvent, Pixels, Rgba, ScrollHandle, SharedString, Stateful, StyledText, UnderlineStyle,
    div, px,
};
use gitcomet_ui_kit::theme::{AppTheme, WCAG_AA_TEXT, composite_over, readable_on, with_alpha};
use gitcomet_ui_kit::tooltip::GitCometTooltipExt as _;
use gitcomet_ui_kit::ui_scale::UiScale;
use rustc_hash::FxHashMap;
use std::ops::Range;

/// Distinct ANSI colours kept lifted before the cache starts over.
const MAX_CACHED_COLORS: usize = 4_096;

/// How bad an annotation is, worst first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Level {
    Failure,
    Warning,
    Notice,
}

impl Level {
    pub(super) fn of(annotation: &JobAnnotation) -> Self {
        let level = annotation.annotation_level.trim();
        if level.eq_ignore_ascii_case("failure") {
            Self::Failure
        } else if level.eq_ignore_ascii_case("warning") {
            Self::Warning
        } else {
            Self::Notice
        }
    }

    pub(super) fn look(
        self,
        theme: AppTheme,
        palette: &FlowPalette,
    ) -> (&'static str, Rgba, &'static str) {
        match self {
            Self::Failure => (ICON_ERROR, palette.log_error_border, "Error"),
            Self::Warning => (ICON_WARNING, palette.log_warning_border, "Warning"),
            Self::Notice => (
                ui::ICON_COMMENT,
                theme.colors.status.info.foreground,
                "Notice",
            ),
        }
    }
}

/// Monospace cells `text` takes: two for East Asian wide characters and
/// emoji, four for a tab, one for the rest.
pub(super) fn cells(text: &str) -> usize {
    if text.is_ascii() && !text.contains('\t') {
        return text.len();
    }
    text.chars().map(char_cells).sum()
}

/// A drawn logical line's text and styling, kept in the 1,024-row LRU so
/// repaints restyle nothing.
pub(super) struct CachedRow {
    pub(super) text: SharedString,
    pub(super) highlights: Vec<(Range<usize>, HighlightStyle)>,
    pub(super) number: SharedString,
    pub(super) timestamp: Option<SharedString>,
    pub(super) elided: Option<SharedString>,
    /// Styled as the current search match.
    pub(super) active: bool,
}

impl CachedRow {
    pub(super) fn new(
        line: &ParsedLogLine,
        matcher: Option<&Matcher>,
        active: bool,
        ink: &mut LogInk,
    ) -> Self {
        let drawn = line.plain.floor_char_boundary(MAX_DRAWN_BYTES);
        let text = &line.plain[..drawn];
        let ranges = matcher
            .map(|matcher| matcher.ranges(text))
            .unwrap_or_default();
        let base = ink.line_color(line.annotation);
        let match_style = ink.match_style(active);
        let highlights = line_highlights(
            &line.spans,
            drawn,
            &ranges,
            |style| ink.highlight(style, base),
            match_style,
        );
        let elided = line.plain.len() - drawn;
        Self {
            text: text.to_owned().into(),
            highlights,
            number: (line.index + 1).to_string().into(),
            timestamp: line.timestamp.clone().map(SharedString::from),
            elided: (elided > 0).then(|| format!("… {elided} more bytes").into()),
            active,
        }
    }
}

/// Clips and rebases full-line ANSI + search highlights onto a wrapped visual
/// slice `slice_range`, preserving every highlight cleanly across wrap breaks.
pub(super) fn slice_highlights(
    highlights: &[(Range<usize>, HighlightStyle)],
    slice_range: Range<usize>,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut out = Vec::new();
    let start = slice_range.start;
    let end = slice_range.end;
    if start >= end {
        return out;
    }
    for (range, style) in highlights {
        if range.end <= start {
            continue;
        }
        if range.start >= end {
            break;
        }
        let clipped_start = range.start.max(start) - start;
        let clipped_end = range.end.min(end) - start;
        if clipped_start < clipped_end {
            out.push((clipped_start..clipped_end, *style));
        }
    }
    out
}

/// Geometry of a log row, from the log font.
pub(super) struct RowMetrics {
    pub(super) font: Pixels,
    pub(super) height: Pixels,
    /// One monospace cell's advance.
    pub(super) cell: f32,
    pub(super) line_numbers: Pixels,
    pub(super) timestamp: Pixels,
    /// One fold level, and the chevron slot every row keeps so text lines up
    /// under its group's title.
    pub(super) indent: Pixels,
    pub(super) accent: Pixels,
}

impl RowMetrics {
    pub(super) fn new(scale: UiScale, lines: usize, timestamps: bool) -> Self {
        let font = scale.ui_text(TypeScale::CAPTION);
        let size = f32::from(font);
        let cell = size * MONO_ADVANCE;
        let cells_px = |count: usize| px((cell * count as f32).ceil());
        let digits = lines.max(1).ilog10() as usize + 1;
        Self {
            font,
            height: px((size * 1.6).round()),
            cell,
            line_numbers: cells_px(digits.max(3)) + scale.px(20.0),
            timestamp: if timestamps {
                cells_px("00:00:00.000".len()) + scale.px(12.0)
            } else {
                px(0.0)
            },
            indent: px((size * 1.25).round()),
            accent: scale.px(2.0),
        }
    }

    /// Fixed gutter width before text content begins.
    pub(super) fn fixed_gutter_px(&self) -> f32 {
        f32::from(self.accent + self.line_numbers + self.timestamp + self.indent * 2.5)
    }

    /// A row `cells` wide (its [`ParsedLog::widths`], which count the fold
    /// slot, label and elision): the gutters, then the cells, then the half
    /// slot and trailing padding the cells leave out.
    pub(super) fn row_width(&self, cells_count: u16) -> Pixels {
        self.accent
            + self.line_numbers
            + self.timestamp
            + self.indent * 1.5
            + px((self.cell * f32::from(cells_count)).ceil())
    }
}

/// One visual row of the log, ready to draw.
pub(super) struct LogRow<'a> {
    pub(super) line: &'a ParsedLogLine,
    pub(super) styled: &'a CachedRow,
    pub(super) position: usize,
    pub(super) visual: Option<VisualRow>,
    pub(super) folded: bool,
    pub(super) selected: bool,
    pub(super) timestamps: bool,
    /// When `None` (wrapped mode), the row fills the viewport width without
    /// horizontal overflow.
    pub(super) width: Option<Pixels>,
    /// Right inset (from the row's right edge) that pins the hover quick-copy
    /// button inside the visible viewport even when `width` exceeds it.
    pub(super) quick_copy_right: Pixels,
}

/// Computes the right inset from the row's right edge so a floating action pill
/// stays pinned `margin` inside the visible viewport regardless of horizontal
/// overflow or horizontal scroll offset.
pub(super) fn quick_copy_right_inset(
    row_min_width: Option<Pixels>,
    viewport_width: Pixels,
    scroll_offset_x: Pixels,
    margin: Pixels,
) -> Pixels {
    match row_min_width {
        Some(min_w) if viewport_width > px(0.0) => {
            let scroll_x = (-scroll_offset_x).max(px(0.0));
            let row_w = min_w.max(viewport_width + scroll_x);
            let visible_right = (scroll_x + viewport_width).min(row_w);
            (row_w - visible_right + margin).max(margin)
        }
        _ => margin,
    }
}

impl LogRow<'_> {
    pub(super) fn render(
        self,
        ink: &mut LogInk,
        metrics: &RowMetrics,
        theme: AppTheme,
        scale: UiScale,
        cx: &mut Context<JobLogView>,
    ) -> AnyElement {
        let palette = ink.palette;
        let (line, styled) = (self.line, self.styled);
        let continuation = self.visual.is_some_and(|v| v.continuation);
        let show_elided = self.visual.is_none_or(|v| v.is_last);
        let header = (!continuation).then_some(line.group_header_id).flatten();
        let is_error = line.annotation == Some(LogAnnotationKind::Error);

        let (base_fill, mut accent) = match line.annotation {
            Some(LogAnnotationKind::Error) => {
                (Some(palette.log_error_bg), Some(palette.log_error_border))
            }
            Some(LogAnnotationKind::Warning) => (
                Some(palette.log_warning_bg),
                Some(palette.log_warning_border),
            ),
            _ if line.group_header_id.is_some() => (Some(palette.log_group_bg), None),
            _ => (None, None),
        };
        let fill = if self.selected {
            accent = Some(theme.colors.interaction.selected_indicator);
            Some(composite_over(
                base_fill.unwrap_or(palette.log_bg),
                theme.colors.interaction.selected_background,
            ))
        } else {
            base_fill
        };
        let row_surface = fill.unwrap_or(palette.log_bg);
        let text_color = ink.line_color(line.annotation);

        let text = match self.visual {
            Some(v) => {
                let range = v.byte_range();
                let slice_text: SharedString = styled
                    .text
                    .get(range.clone())
                    .unwrap_or_default()
                    .to_owned()
                    .into();
                let highlights = slice_highlights(&styled.highlights, range);
                StyledText::new(slice_text).with_highlights(highlights)
            }
            None => StyledText::new(styled.text.clone())
                .with_highlights(styled.highlights.iter().cloned()),
        };

        let chevron = header.map(|_| {
            ui::icon(
                if self.folded {
                    ICON_CHEVRON_RIGHT
                } else {
                    ICON_CHEVRON_DOWN
                },
                palette.log_gutter_text,
                f32::from(metrics.font),
            )
        });

        let line_index = line.index;
        let row_group: SharedString = format!("gh-log-row-{}", self.position).into();
        let quick_copy = (is_error && !continuation).then(|| {
            // Opaque composited hover fill so underlying log text never bleeds through.
            let button_bg = composite_over(row_surface, theme.colors.surface.raised);
            let button_hover_bg = composite_over(button_bg, theme.colors.interaction.hover_overlay);
            div()
                .id(("gh-job-log-quick-copy", self.position))
                .absolute()
                .right(self.quick_copy_right)
                .top(scale.px(1.0))
                .bottom(scale.px(1.0))
                .px(scale.px(6.0))
                .flex()
                .items_center()
                .gap_1()
                .rounded(px(theme.radii.row))
                .border_1()
                .border_color(theme.colors.stroke.hairline)
                .bg(button_bg)
                .cursor_pointer()
                .invisible()
                .group_hover_style(row_group.clone(), |style| style.visible())
                .hover_style(|style| style.bg(button_hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.copy_single_line(line_index, cx);
                    cx.stop_propagation();
                }))
                .child(ui::icon(
                    ICON_COPY,
                    theme.colors.foreground.primary,
                    scale.scale_f32(11.0),
                ))
                .gitcomet_tooltip(theme, "Copy error line".into())
        });

        let content = div()
            .h_full()
            .flex()
            .flex_none()
            .items_center()
            .child(
                div()
                    .w(metrics.accent)
                    .h_full()
                    .flex_none()
                    .when_some(accent, |bar, color| bar.bg(color)),
            )
            .child(
                div()
                    .w(metrics.line_numbers)
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr(metrics.indent * 0.5)
                    .bg(palette.log_gutter_bg)
                    .font_features(tabular_numerals_features(false))
                    .text_color(palette.log_gutter_text)
                    .when(!continuation, |cell| cell.child(styled.number.clone())),
            )
            .when(self.timestamps, |row| {
                row.child(
                    div()
                        .w(metrics.timestamp)
                        .flex_none()
                        .pl(metrics.indent * 0.5)
                        .font_features(tabular_numerals_features(false))
                        .text_color(palette.log_gutter_text)
                        .when(!continuation, |cell| {
                            cell.children(styled.timestamp.clone())
                        }),
                )
            })
            .child(
                div()
                    .w(metrics.indent * (line.group_depth as f32 + 1.0) + metrics.indent * 0.5)
                    .h_full()
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .children(chevron),
            )
            .children(
                (!continuation)
                    .then(|| line.annotation.and_then(annotation_label))
                    .flatten()
                    .map(|label| {
                        div()
                            .flex_none()
                            .mr(metrics.indent * 0.5)
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(label)
                    }),
            )
            .child(
                div()
                    .flex_none()
                    .pr(metrics.indent)
                    .when(header.is_some(), |text| {
                        text.font_weight(FontWeight::MEDIUM)
                    })
                    .child(text),
            )
            .children(
                show_elided
                    .then(|| styled.elided.clone())
                    .flatten()
                    .map(|elided| {
                        div()
                            .flex_none()
                            .pr(metrics.indent)
                            .text_color(palette.log_gutter_text)
                            .child(elided)
                    }),
            );

        let mut row = div()
            .id(("gh-job-log-row", self.position))
            .group(row_group)
            .relative()
            .h(metrics.height)
            .w_full()
            .when_some(self.width, |row, width| row.min_w(width))
            .flex()
            .whitespace_nowrap()
            .text_color(text_color)
            .when_some(fill, |row, fill| row.bg(fill))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.open_line_context_menu(line_index, event.position, window, cx);
                    cx.stop_propagation();
                }),
            )
            .child(content)
            .children(quick_copy);

        match header {
            Some(id) => row
                .cursor_pointer()
                .interactive_row(
                    InteractiveRowStyle::new(theme, palette.log_group_bg).flat(),
                    InteractiveRowState::default(),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_line(line_index, window, cx);
                    this.toggle_group(id, cx);
                }))
                .into_any_element(),
            None => {
                row = row.on_click(cx.listener(move |this, _, window, cx| {
                    this.select_line(line_index, window, cx);
                }));
                row.into_any_element()
            }
        }
    }
}

/// Theme-derived log colours, rebuilt when the theme changes. ANSI colours
/// are lifted to AA once each and kept, since rows repaint every frame.
pub(super) struct LogInk {
    pub(super) theme: AppTheme,
    pub(super) palette: FlowPalette,
    pub(super) text: Rgba,
    pub(super) match_text: Rgba,
    pub(super) active_match_text: Rgba,
    ansi: FxHashMap<u32, Rgba>,
}

impl LogInk {
    pub(super) fn new(theme: AppTheme) -> Self {
        let palette = FlowPalette::for_theme(theme);
        let rows = [
            palette.log_bg,
            palette.log_group_bg,
            palette.log_error_bg,
            palette.log_warning_bg,
        ];
        let ink = theme.colors.editor.foreground;
        let text = rows
            .iter()
            .fold(ink, |color, row| readable_on(color, *row, WCAG_AA_TEXT));
        Self {
            theme,
            palette,
            text,
            match_text: readable_on(ink, palette.log_match_bg, WCAG_AA_TEXT),
            active_match_text: readable_on(ink, palette.log_active_match_bg, WCAG_AA_TEXT),
            ansi: FxHashMap::default(),
        }
    }

    fn color(&mut self, color: AnsiColor) -> Option<Rgba> {
        let key = match color {
            AnsiColor::Default => return None,
            AnsiColor::Named(index) => 1 << 24 | u32::from(index),
            AnsiColor::Indexed(index) => 2 << 24 | u32::from(index),
            AnsiColor::Rgb(r, g, b) => {
                3 << 24 | u32::from(r) << 16 | u32::from(g) << 8 | u32::from(b)
            }
        };
        if let Some(found) = self.ansi.get(&key) {
            return Some(*found);
        }
        let theme = self.theme;
        let lifted = match color {
            AnsiColor::Named(index) => style::ansi_named_color(theme, index),
            AnsiColor::Indexed(index) => style::ansi_indexed_color(theme, index),
            AnsiColor::Rgb(r, g, b) => style::ansi_rgb_color(theme, r, g, b),
            AnsiColor::Default => return None,
        };
        if self.ansi.len() >= MAX_CACHED_COLORS {
            self.ansi.clear();
        }
        self.ansi.insert(key, lifted);
        Some(lifted)
    }

    /// A line's own ink: workflow commands read in their status hue, as on
    /// GitHub, and everything else in the editor's.
    pub(super) fn line_color(&mut self, annotation: Option<LogAnnotationKind>) -> Rgba {
        let named = match annotation {
            Some(LogAnnotationKind::Error) => 1,
            Some(LogAnnotationKind::Warning) => 3,
            Some(LogAnnotationKind::Debug) => 5,
            Some(LogAnnotationKind::Notice) | None => return self.text,
        };
        self.color(AnsiColor::Named(named)).unwrap_or(self.text)
    }

    /// An ANSI style's ink and background wash. Over a wash, the tool's ink
    /// (or the row's `base` ink) is lifted again to read at AA on it.
    pub(super) fn ansi_ink(
        &mut self,
        style: &AnsiStyle,
        base: Rgba,
    ) -> (Option<Rgba>, Option<Rgba>) {
        let wash = self
            .color(style.bg)
            .map(|color| composite_over(self.palette.log_bg, with_alpha(color, 0.3)));
        let ink = self.color(style.fg);
        let ink = match wash {
            Some(wash) => Some(readable_on(ink.unwrap_or(base), wash, WCAG_AA_TEXT)),
            None => ink,
        };
        (ink, wash)
    }

    /// The highlight for an ANSI style on a row inked `base`; `None` for
    /// plain text, which takes the row's colour.
    pub(super) fn highlight(&mut self, style: &AnsiStyle, base: Rgba) -> Option<HighlightStyle> {
        if *style == AnsiStyle::default() {
            return None;
        }
        let (ink, wash) = self.ansi_ink(style, base);
        Some(HighlightStyle {
            color: ink.map(hsla),
            background_color: wash.map(hsla),
            font_weight: style.bold.then_some(FontWeight::BOLD),
            font_style: style.italic.then_some(FontStyle::Italic),
            underline: style.underline.then(|| UnderlineStyle {
                thickness: px(1.0),
                ..UnderlineStyle::default()
            }),
            fade_out: style.dim.then_some(0.35),
            ..HighlightStyle::default()
        })
    }

    /// Search matches in the theme's own high-contrast ink over the match
    /// fill, whatever colour the tool printed them in.
    pub(super) fn match_style(&self, active: bool) -> HighlightStyle {
        let (text, fill) = if active {
            (self.active_match_text, self.palette.log_active_match_bg)
        } else {
            (self.match_text, self.palette.log_match_bg)
        };
        HighlightStyle {
            color: Some(hsla(text)),
            background_color: Some(hsla(fill)),
            ..HighlightStyle::default()
        }
    }
}

/// `color` as the HSL that text highlights take.
pub(super) fn hsla(color: Rgba) -> Hsla {
    let [red, green, blue] = [color.red, color.green, color.blue].map(|c| c.clamp(0.0, 1.0));
    let (max, min) = (red.max(green).max(blue), red.min(green).min(blue));
    let lightness = (max + min) / 2.0;
    let chroma = max - min;
    if chroma <= f32::EPSILON {
        return Hsla::new(0.0, 0.0, lightness, color.alpha);
    }
    let saturation = chroma / (1.0 - (2.0 * lightness - 1.0).abs());
    let hue = if max == red {
        ((green - blue) / chroma).rem_euclid(6.0)
    } else if max == green {
        (blue - red) / chroma + 2.0
    } else {
        (red - green) / chroma + 4.0
    };
    Hsla::new(hue * 60.0, saturation.min(1.0), lightness, color.alpha)
}

/// The word GitHub prints before a workflow command's message.
pub(super) fn annotation_label(kind: LogAnnotationKind) -> Option<&'static str> {
    match kind {
        LogAnnotationKind::Error => Some("Error:"),
        LogAnnotationKind::Warning => Some("Warning:"),
        LogAnnotationKind::Notice => Some("Notice:"),
        LogAnnotationKind::Debug => None,
    }
}

/// A panel's title row's height: its tallest control with room around it.
pub(super) fn panel_header_height(scale: UiScale) -> Pixels {
    control_height(scale) + scale.px(8.0)
}

/// A steps or annotations panel. Where the window is short it shrinks, down
/// to its title row, before the log pane gives up its least height.
pub(super) fn panel(scale: UiScale) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_shrink_1()
        .min_h(panel_header_height(scale) + px(1.0))
        .overflow_hidden()
}

/// A panel's title row: a chevron that folds it and its name.
pub(super) fn panel_header(
    id: &'static str,
    theme: AppTheme,
    scale: UiScale,
    open: bool,
    title: &'static str,
) -> Stateful<Div> {
    let quiet = theme.colors.foreground.secondary;
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .px_3()
        .h(panel_header_height(scale))
        .cursor_pointer()
        .child(ui::icon(
            if open {
                ICON_CHEVRON_DOWN
            } else {
                ICON_CHEVRON_RIGHT
            },
            quiet,
            scale.scale_f32(12.0),
        ))
        .child(
            div()
                .font_weight(FontWeight::SEMIBOLD)
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(quiet)
                .child(title),
        )
}

/// Rows in a list `height` tall that scrolls past it, and shrinks with its
/// panel on a short window.
pub(super) fn capped_list(
    id: &'static str,
    scroll: &ScrollHandle,
    theme: AppTheme,
    height: Pixels,
    rows: Vec<AnyElement>,
) -> Div {
    div()
        .flex_shrink_1()
        .min_h(px(0.0))
        .h(height)
        .child(ui::scrollable(
            id,
            scroll,
            theme,
            div().flex().flex_col().children(rows),
        ))
}

pub(super) fn annotation_row(
    index: usize,
    annotation: &JobAnnotation,
    theme: AppTheme,
    scale: UiScale,
    palette: &FlowPalette,
) -> AnyElement {
    let (glyph, color, label) = Level::of(annotation).look(theme, palette);
    let quiet = theme.colors.foreground.secondary;
    let title = annotation
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .unwrap_or(label)
        .to_string();
    let message = annotation.message.trim().to_string();
    let location = if annotation.path.is_empty() {
        None
    } else {
        Some(format!("{}:{}", annotation.path, annotation.start_line))
    };
    div()
        .id(("gh-job-annotation", index))
        .relative()
        .w_full()
        .h(scale.px(ANNOTATION_ROW_HEIGHT))
        .flex()
        .flex_none()
        .flex_col()
        .justify_center()
        .gap_0p5()
        .pl(scale.px(14.0))
        .pr_3()
        .bg(composite_over(
            theme.colors.surface.canvas,
            with_alpha(color, if theme.is_dark { 0.07 } else { 0.05 }),
        ))
        .border_b_1()
        .border_color(theme.colors.stroke.subtle)
        .child(
            div()
                .absolute()
                .left_0()
                .top_0()
                .bottom_0()
                .w(scale.px(2.0))
                .bg(color),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .min_w_0()
                .child(ui::icon(glyph, color, scale.scale_f32(13.0)))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(div().flex_1())
                .children(location.map(|location| {
                    div()
                        .flex_none()
                        .max_w(scale.px(360.0))
                        .truncate()
                        .font_family(UI_MONOSPACE_FONT_FAMILY)
                        .text_size(theme.ui_text(TypeScale::CAPTION))
                        .text_color(quiet)
                        .child(location)
                })),
        )
        .child(
            div()
                .pl(scale.px(21.0))
                .min_w_0()
                .truncate()
                .text_size(theme.ui_text(TypeScale::CAPTION))
                .text_color(quiet)
                .child(message.clone()),
        )
        .when(!message.is_empty(), |row| {
            row.gitcomet_tooltip(theme, message.into())
        })
        .into_any_element()
}

/// A runner label, as GitHub sets them.
pub(super) fn chip(theme: AppTheme, text: String) -> Div {
    div()
        .flex_none()
        .px_1p5()
        .rounded(px(theme.radii.row))
        .border_1()
        .border_color(theme.colors.stroke.subtle)
        .bg(theme.colors.surface.input)
        .font_family(UI_MONOSPACE_FONT_FAMILY)
        .text_size(theme.ui_text(TypeScale::CAPTION))
        .text_color(theme.colors.foreground.secondary)
        .child(text)
}

/// A calm tinted strip: what to know, and what to do about it.
pub(super) fn banner(
    theme: AppTheme,
    tone: Rgba,
    glyph: AnyElement,
    text: SharedString,
    action: Option<Stateful<Div>>,
) -> Div {
    let (fill, edge) = if theme.is_dark {
        (0.1, 0.35)
    } else {
        (0.07, 0.3)
    };
    div()
        .flex()
        .flex_none()
        .flex_wrap()
        .items_center()
        .gap_2()
        .mx_3()
        .mt_2()
        .mb_1()
        .px_3()
        .py_2()
        .rounded(px(theme.radii.panel))
        .border_1()
        .border_color(with_alpha(tone, edge))
        .bg(composite_over(
            theme.colors.surface.canvas,
            with_alpha(tone, fill),
        ))
        .child(glyph)
        .child(
            div()
                .flex_1()
                .min_w(px(160.0))
                .text_color(theme.colors.foreground.primary)
                .child(text),
        )
        .children(action)
}

/// The width in monospace cells of the widest of the `visible` lines.
pub(super) fn widest_cells(visible: &[usize], widths: &[u16]) -> u16 {
    visible
        .iter()
        .filter_map(|&line| widths.get(line).copied())
        .max()
        .unwrap_or(0)
}

/// `lines` as text, one per line, each after its timestamp when asked.
pub(super) fn lines_text(log: &ParsedJobLog, lines: &[usize], timestamps: bool) -> String {
    let mut text = String::new();
    for (count, line) in lines
        .iter()
        .filter_map(|&index| log.lines.get(index))
        .enumerate()
    {
        if count != 0 {
            text.push('\n');
        }
        if timestamps && let Some(timestamp) = &line.timestamp {
            text.push_str(timestamp);
            text.push(' ');
        }
        text.push_str(&line.plain);
    }
    text
}

/// A line's highlights for [`StyledText`]: its ANSI runs (`resolve` gives
/// `None` for plain text), split where search matches begin and end, with
/// `match_style` laid over the matched parts. Only the first `drawn` bytes
/// count. Ranges come out sorted and disjoint, as `StyledText` needs.
pub(super) fn line_highlights(
    spans: &[StyledSpan],
    drawn: usize,
    matches: &[Range<usize>],
    mut resolve: impl FnMut(&AnsiStyle) -> Option<HighlightStyle>,
    match_style: HighlightStyle,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut highlights = Vec::new();
    let mut push = |range: Range<usize>, style: Option<HighlightStyle>| {
        if let Some(style) = style.filter(|_| !range.is_empty()) {
            highlights.push((range, style));
        }
    };
    let mut next_match = 0;
    let mut offset = 0;
    for span in spans {
        let start = offset;
        offset += span.text.len();
        let end = offset.min(drawn);
        if start >= end {
            if start >= drawn {
                break;
            }
            continue;
        }
        let base = resolve(&span.style);
        let matched = HighlightStyle {
            font_weight: base.and_then(|base| base.font_weight),
            font_style: base.and_then(|base| base.font_style),
            underline: base.and_then(|base| base.underline),
            ..match_style
        };
        let mut cursor = start;
        while cursor < end {
            while matches
                .get(next_match)
                .is_some_and(|range| range.end <= cursor)
            {
                next_match += 1;
            }
            match matches.get(next_match) {
                Some(range) if range.start < end => {
                    let match_start = range.start.max(cursor);
                    let match_end = range.end.min(end);
                    push(cursor..match_start, base);
                    push(match_start..match_end, Some(matched));
                    cursor = match_end;
                }
                _ => {
                    push(cursor..end, base);
                    cursor = end;
                }
            }
        }
    }
    highlights
}
