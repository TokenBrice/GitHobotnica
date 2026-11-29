//! What an extension's row annotation adds to a commit row: the author's
//! picture, in their graph node or the Author column's disc, and the detail
//! text after the summary.

use super::*;
use crate::view::rows::{history_node, history_shapes};
use gitcomet_extension_api::HistoryRowAnnotation;
use gpui::{DevicePixels, RenderImage};

/// Whether History shows an author's picture on every row that has one. Off,
/// the default, a run of one author's commits keeps its dots as it does
/// without pictures: the picture shows where the run starts, on ref tips and
/// on the selected row, never the same face stacked down consecutive rows.
#[derive(Clone, Copy, Default)]
struct HistoryAvatarsOnEveryRow(bool);

impl gpui::Global for HistoryAvatarsOnEveryRow {}

pub(in crate::view) fn history_avatars_on_every_row(cx: &App) -> bool {
    cx.try_global::<HistoryAvatarsOnEveryRow>()
        .is_some_and(|every_row| every_row.0)
}

/// Rows read the setting while they paint, so every window redraws.
#[allow(dead_code, reason = "the toggle in Settings -> GitHub sets it")]
pub(in crate::view) fn set_history_avatars_on_every_row(every_row: bool, cx: &mut App) {
    cx.set_global(HistoryAvatarsOnEveryRow(every_row));
    cx.refresh_windows();
}

/// Whether a row inside an author's run keeps its full disc for a picture:
/// History's own setting asks for it, or an annotator does for its row.
pub(super) fn avatar_keeps_full_disc(annotation: &HistoryRowAnnotation, cx: &App) -> bool {
    annotation.avatar.is_some()
        && (history_avatars_on_every_row(cx) || annotation.avatar_on_every_row)
}

/// The loaded picture a graph node shows, with the node. Merge and stash nodes
/// keep their icons, and a dot shows none until it has grown past half way.
pub(super) fn graph_avatar(
    annotation: &HistoryRowAnnotation,
    node: Option<Bounds<Pixels>>,
    icon_node: bool,
    initials_reveal: f32,
    cx: &mut App,
) -> Option<(Arc<RenderImage>, Bounds<Pixels>)> {
    if icon_node || initials_reveal <= 0.5 {
        return None;
    }
    let node = node?;
    Some((
        crate::avatar_cache::image(annotation.avatar.as_ref()?, cx)?,
        node,
    ))
}

/// Where a picture lands so it covers `disc` without stretching: a square one
/// fills it, a wider or taller one keeps its proportions and overflows the disc
/// along its long side, centred, for `paint_image` to crop.
fn avatar_cover_bounds(disc: Bounds<Pixels>, image: gpui::Size<DevicePixels>) -> Bounds<Pixels> {
    let (width, height) = (image.width.0 as f32, image.height.0 as f32);
    if width <= 0.0 || height <= 0.0 || width == height {
        return disc;
    }
    let fill = (f32::from(disc.size.width) / width).max(f32::from(disc.size.height) / height);
    let cover = size(px(width * fill), px(height * fill));
    let center = disc.center();
    Bounds::new(
        point(center.x - cover.width * 0.5, center.y - cover.height * 0.5),
        cover,
    )
}

/// An author's picture in their disc, `inset` inside its edge, over an opaque
/// backdrop so nothing beneath shows through a transparent picture. Picture
/// and `rim` take the backdrop's snapped bounds: the unsnapped ones can land a
/// device pixel off it and leave a crescent of backdrop showing at 1x.
fn paint_history_avatar(
    disc: Bounds<Pixels>,
    image: Arc<RenderImage>,
    inset: Pixels,
    backdrop: gpui::Rgba,
    rim: Option<gpui::Rgba>,
    window: &mut Window,
) {
    let side = disc.size.width.min(disc.size.height) - inset * 2.0;
    if side <= px(0.0) {
        return;
    }
    let center = disc.center();
    let bounds = Bounds::new(
        point(center.x - side * 0.5, center.y - side * 0.5),
        size(side, side),
    );
    let snapped = history_shapes::paint_disc(bounds, backdrop, window);
    let radius = snapped.size.width * 0.5;
    let cover = avatar_cover_bounds(snapped, image.size(0));
    let _ = window.paint_image(
        snapped,
        cover,
        gpui::Corners::all(radius),
        0.0,
        image,
        0,
        false,
    );
    if let Some(rim) = rim {
        history_shapes::paint_rounded_rect(
            snapped,
            radius,
            gpui::rgba(0x00000000),
            history_shapes::device_px(px(1.0), window.scale_factor()),
            rim,
            window,
        );
    }
}

/// The author's picture inside their graph node, within its lane ring.
pub(super) fn paint_graph_avatar_overlay(
    (image, node): (Arc<RenderImage>, Bounds<Pixels>),
    graph_bounds: Bounds<Pixels>,
    scale: ui_scale::UiScale,
    backdrop: gpui::Rgba,
    window: &mut Window,
) {
    let ring = history_node::ring_width(scale, window.scale_factor());
    window.with_content_mask(
        Some(ContentMask {
            bounds: graph_bounds,
            ..Default::default()
        }),
        |window| paint_history_avatar(node, image, ring, backdrop, None, window),
    );
}

/// The Author column's disc, there while the graph and its nodes are hidden:
/// the author's picture once it loads, with a quiet rim so a dark or light one
/// keeps its edge on any row; their initials until then, or if it cannot.
pub(super) fn paint_author_avatar_overlay(
    theme: AppTheme,
    disc: Bounds<Pixels>,
    author: &HistoryAuthorVm,
    avatar: Option<&SharedString>,
    backdrop: gpui::Rgba,
    window: &mut Window,
    cx: &mut App,
) {
    if let Some(image) = avatar.and_then(|uri| crate::avatar_cache::image(uri, cx)) {
        let rim = with_alpha(theme.colors.stroke.subtle, 0.5);
        paint_history_avatar(disc, image, px(0.0), backdrop, Some(rim), window);
        return;
    }
    let scale = ui_scale::UiScale::from_window(window).with_appearance(theme.metrics);
    let identity_color = components::author_color(theme, author.as_ref());
    let painted = history_shapes::paint_disc(disc, with_alpha(identity_color, 0.22), window);
    paint_author_initials(
        painted,
        author,
        scale.ui_text(components::AVATAR_FONT_PX),
        disc.size.width,
        identity_color,
        1.0,
        window,
    );
}

/// The widest a commit's detail runs, in design px, so a wide row stays a
/// subject with a note after it rather than a ticker of its whole message.
const COMMIT_DETAIL_MAX_PX: f32 = 640.0;
/// Leads the detail, so the subject and the body never read as one sentence.
const COMMIT_DETAIL_SEPARATOR: &str = "— ";

/// The detail's opacity, a notch below the summary's colour for the row's
/// relation to the selection.
fn detail_text_alpha(related_to_selection: Option<bool>) -> f32 {
    if related_to_selection == Some(false) {
        0.55
    } else {
        0.72
    }
}

/// An annotator's detail, quieter, after the summary that ends at
/// `summary_end` and in the width it leaves of `bounds`, behind a dash and at
/// most [`COMMIT_DETAIL_MAX_PX`] wide; nothing when that is too narrow to
/// read.
#[allow(clippy::too_many_arguments)]
pub(super) fn paint_commit_detail_text(
    theme: AppTheme,
    detail: Option<&SharedString>,
    related_to_selection: Option<bool>,
    bounds: Bounds<Pixels>,
    summary_end: gpui::Point<Pixels>,
    style: &gpui::TextStyle,
    font: Pixels,
    line_height: Pixels,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(detail) = detail else {
        return;
    };
    let left = summary_end.x + font * 0.75;
    let available = bounds.right() - left;
    if available <= font * 4.0 {
        return;
    }
    let color = with_alpha(
        theme.colors.foreground.secondary,
        detail_text_alpha(related_to_selection),
    );
    let separator: SharedString = COMMIT_DETAIL_SEPARATOR.into();
    let separator = shape_truncated_line_cached(
        window,
        style,
        font,
        &separator,
        fx_hash_str(COMMIT_DETAIL_SEPARATOR),
        // Fits in less than the width checked above, and one width keeps it
        // one cache entry for every row.
        font * 4.0,
        with_alpha(color, color.alpha * 0.8),
        None,
    );
    let detail_left = left + separator.width;
    let max_width = (bounds.right() - detail_left)
        .min(ui_scale::UiScale::from_window(window).px(COMMIT_DETAIL_MAX_PX));
    let line = shape_truncated_line_cached(
        window,
        style,
        font,
        detail,
        fx_hash_str(detail),
        max_width,
        color,
        None,
    );
    window.with_content_mask(
        Some(ContentMask {
            bounds,
            ..Default::default()
        }),
        |window| {
            for (line, x) in [(separator, left), (line, detail_left)] {
                let _ = line.paint(
                    point(x, summary_end.y),
                    line_height,
                    gpui::TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disc() -> Bounds<Pixels> {
        Bounds::new(point(px(10.0), px(20.0)), size(px(20.0), px(20.0)))
    }

    #[test]
    fn a_square_picture_fills_its_disc() {
        assert_eq!(
            avatar_cover_bounds(disc(), size(DevicePixels(460), DevicePixels(460))),
            disc()
        );
        assert_eq!(
            avatar_cover_bounds(disc(), size(DevicePixels(0), DevicePixels(0))),
            disc(),
            "an empty picture leaves the disc as it is"
        );
    }

    #[test]
    fn a_non_square_picture_keeps_its_proportions_and_covers_the_disc() {
        for (width, height) in [(400, 200), (120, 360), (64, 63)] {
            let cover =
                avatar_cover_bounds(disc(), size(DevicePixels(width), DevicePixels(height)));
            let ratio = f32::from(cover.size.width) / f32::from(cover.size.height);
            assert!(
                (ratio - width as f32 / height as f32).abs() < 1e-4,
                "{width}x{height} stretched to {cover:?}"
            );
            assert!(
                cover.size.width >= disc().size.width && cover.size.height >= disc().size.height,
                "{width}x{height} leaves part of the disc uncovered: {cover:?}"
            );
            let short_side = cover.size.width.min(cover.size.height);
            assert!((f32::from(short_side) - 20.0).abs() < 1e-3, "{cover:?}");
            assert!(
                (f32::from(cover.center().x - disc().center().x)).abs() < 1e-3
                    && (f32::from(cover.center().y - disc().center().y)).abs() < 1e-3,
                "{width}x{height} is cropped off centre: {cover:?}"
            );
        }
    }

    #[gpui::test]
    fn pictures_on_every_row_is_off_until_set(cx: &mut gpui::TestAppContext) {
        let mut annotation = HistoryRowAnnotation::default();
        annotation.avatar = Some("https://example.invalid/a.png".into());
        cx.update(|cx| {
            assert!(!history_avatars_on_every_row(cx));
            assert!(
                !avatar_keeps_full_disc(&annotation, cx),
                "an author's run collapses to dots by default"
            );
            set_history_avatars_on_every_row(true, cx);
            assert!(avatar_keeps_full_disc(&annotation, cx));
            assert!(
                !avatar_keeps_full_disc(&HistoryRowAnnotation::default(), cx),
                "a row without a picture keeps collapsing"
            );
            set_history_avatars_on_every_row(false, cx);
            assert!(!avatar_keeps_full_disc(&annotation, cx));
            assert!(
                avatar_keeps_full_disc(&annotation.clone().with_avatar_on_every_row(true), cx),
                "an annotator can ask for its row's picture"
            );
            assert!(
                !avatar_keeps_full_disc(
                    &HistoryRowAnnotation::default().with_avatar_on_every_row(true),
                    cx
                ),
                "asking without a picture keeps the dot"
            );
        });
    }

    #[test]
    fn detail_text_sits_a_notch_below_the_summary() {
        assert_eq!(detail_text_alpha(Some(false)), 0.55);
        assert_eq!(detail_text_alpha(Some(true)), 0.72);
        assert_eq!(detail_text_alpha(None), 0.72);
    }

    struct AvatarPaintView {
        image: Arc<RenderImage>,
        disc: Bounds<Pixels>,
        inset: Pixels,
        rim: Option<gpui::Rgba>,
    }

    impl Render for AvatarPaintView {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            let (image, disc, inset, rim) = (self.image.clone(), self.disc, self.inset, self.rim);
            gpui::canvas(
                |_, _, _| (),
                move |_, (), window, _| {
                    paint_history_avatar(
                        disc,
                        image.clone(),
                        inset,
                        gpui::rgba(0x101010ff),
                        rim,
                        window,
                    )
                },
            )
            .size_full()
        }
    }

    /// The backdrop is what showed as a crescent beside the picture. Picture
    /// and rim are painted at the bounds `paint_disc` returns, so the rim
    /// landing exactly on the backdrop, on whole device pixels, at every
    /// scale is what keeps the picture flush with it.
    #[gpui::test]
    fn the_rim_and_backdrop_share_one_snapped_disc(cx: &mut gpui::TestAppContext) {
        let image = Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
            image::RgbaImage::new(48, 32)
        )]));
        let rim = gpui::rgba(0xabcdefff);
        let (view, cx) = cx.add_window_view(|_, _| AvatarPaintView {
            image,
            disc: Bounds::new(point(px(40.3), px(20.45)), size(px(21.43), px(21.43))),
            inset: px(1.5),
            rim: Some(rim),
        });
        for scale_factor in [1.0, 1.25, 1.5, 2.0] {
            let quads = cx.update(|window, app| {
                window.set_scale_factor(scale_factor);
                view.update(app, |_, cx| cx.notify());
                let _ = window.draw(app);
                window.painted_quads()
            });
            let [backdrop, ring] = quads.as_slice() else {
                panic!("{scale_factor}x: expected backdrop and rim, got {quads:?}");
            };
            assert_eq!(backdrop.bounds, ring.bounds, "{scale_factor}x");
            assert_eq!(backdrop.border_widths.top.0, 0.0, "{scale_factor}x");
            // Scene quads are in device pixels.
            for edge in [
                ring.bounds.origin.x.0,
                ring.bounds.origin.y.0,
                ring.bounds.size.width.0,
                ring.bounds.size.height.0,
            ] {
                assert!(
                    (edge - edge.round()).abs() < 1e-3,
                    "{scale_factor}x: {edge} is off the device-pixel grid"
                );
            }
            assert_eq!(
                ring.border_widths.top.0,
                if scale_factor < 1.5 { 1.0 } else { 2.0 },
                "{scale_factor}x: the rim is one whole-pixel line"
            );
        }
    }
}
