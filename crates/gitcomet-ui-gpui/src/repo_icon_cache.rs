//! Background discovery and bounded texture cache for repository icons.
//!
//! Resolves repository icons using the same convention as Hobotnica:
//! `hobotnica.json` / `t3.json` (`iconPath`) first, then well-known favicon/logo
//! paths, then `<link rel="icon">` declarations in HTML/root entrypoints. All
//! filesystem reads and image/SVG rasterization happen on dedicated worker
//! threads; UI callers only hit an in-memory cache.

#![allow(
    clippy::disallowed_methods,
    reason = "repository icon discovery and reads run on dedicated workers"
)]

use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image};
use gpui::{App, Global, RenderImage};
use image::{ImageReader, RgbaImage};
use lru::LruCache;
use rustc_hash::FxHashSet;
use std::cell::RefCell;
use std::io::{Cursor, Read};
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

const READY_CAPACITY: NonZeroUsize = NonZeroUsize::new(128).unwrap();
const MISSING_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const WORKERS: usize = 2;
/// Raster edge in device pixels (crisp at 18px up to ~2.5x display scale).
const SIDE: u32 = 48;
const MAX_PROJECT_FILE_BYTES: u64 = 64 * 1024;
const MAX_SOURCE_SCAN_BYTES: u64 = 128 * 1024;
const MAX_ICON_BYTES: u64 = 2 * 1024 * 1024;
const MISSING_TTL: Duration = Duration::from_secs(60);
const REDRAW_DELAY: Duration = Duration::from_millis(25);

const PROJECT_FILE_NAMES: &[&str] = &["hobotnica.json", "t3.json"];

const FAVICON_CANDIDATES: &[&str] = &[
    "favicon.svg",
    "favicon.ico",
    "favicon.png",
    "public/favicon.svg",
    "public/favicon.ico",
    "public/favicon.png",
    "app/favicon.ico",
    "app/favicon.png",
    "app/icon.svg",
    "app/icon.png",
    "app/icon.ico",
    "src/favicon.ico",
    "src/favicon.svg",
    "src/app/favicon.ico",
    "src/app/icon.svg",
    "src/app/icon.png",
    "assets/icon.svg",
    "assets/icon.png",
    "assets/logo.svg",
    "assets/logo.png",
    ".idea/icon.svg",
];

const ICON_SOURCE_FILES: &[&str] = &[
    "index.html",
    "public/index.html",
    "app/routes/__root.tsx",
    "src/routes/__root.tsx",
    "app/root.tsx",
    "src/root.tsx",
    "src/index.html",
];

const FALLBACK_CANDIDATES: &[&str] = &["web/favicon.png"];

const SUPPORTED_EXTENSIONS: &[&str] = &[".svg", ".png", ".ico", ".webp", ".jpg", ".jpeg", ".gif"];

type Completion = (PathBuf, Option<Arc<RenderImage>>);

static SHARED_READY: OnceLock<Mutex<LruCache<PathBuf, Arc<RenderImage>>>> = OnceLock::new();
static GENERATION: AtomicU64 = AtomicU64::new(0);

fn shared_ready() -> &'static Mutex<LruCache<PathBuf, Arc<RenderImage>>> {
    SHARED_READY.get_or_init(|| Mutex::new(LruCache::new(READY_CAPACITY)))
}

struct RepoIconLoaderState {
    missing: LruCache<PathBuf, Instant>,
    pending: FxHashSet<PathBuf>,
    queue_full: bool,
    requests: smol::channel::Sender<PathBuf>,
    _completions: Option<gpui::Task<()>>,
}

struct RepoIconLoader(RefCell<RepoIconLoaderState>);
impl Global for RepoIconLoader {}

impl RepoIconLoaderState {
    fn new(cx: &App) -> Self {
        let (requests, jobs) = smol::channel::bounded::<PathBuf>(64);
        let (complete, results) = smol::channel::bounded::<Completion>(64);
        for _ in 0..WORKERS {
            let (jobs, complete) = (jobs.clone(), complete.clone());
            let worker = std::thread::Builder::new()
                .name("repo-icon".into())
                .spawn(move || {
                    let mut resizer = Resizer::new();
                    while let Ok(workdir) = jobs.recv_blocking() {
                        let image = load_repo_icon(&workdir, &mut resizer);
                        if complete.send_blocking((workdir, image)).is_err() {
                            break;
                        }
                    }
                });
            if let Err(error) = worker {
                log::warn!("could not start repo icon worker: {error}");
            }
        }
        let executor = cx.background_executor().clone();
        let completions = cx.spawn(async move |cx| {
            while let Ok(first) = results.recv().await {
                executor.timer(REDRAW_DELAY).await;
                cx.update(|cx| {
                    let mut evicted = Vec::new();
                    let mut changed = false;
                    let mut state = cx.global::<RepoIconLoader>().0.borrow_mut();
                    let mut ready = shared_ready()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    for (workdir, image) in std::iter::once(first)
                        .chain((0..results.len()).filter_map(|_| results.try_recv().ok()))
                    {
                        state.pending.remove(&workdir);
                        if let Some(image) = image {
                            changed = true;
                            state.missing.pop(&workdir);
                            if let Some((_, old)) = ready.push(workdir, image) {
                                evicted.push(old);
                            }
                        } else {
                            state.missing.put(workdir, Instant::now() + MISSING_TTL);
                        }
                    }
                    let retry_queued = std::mem::take(&mut state.queue_full);
                    drop(ready);
                    drop(state);
                    for image in evicted {
                        cx.drop_image(image, None);
                    }
                    if changed {
                        GENERATION.fetch_add(1, Ordering::Relaxed);
                        cx.refresh_windows();
                    } else if retry_queued {
                        cx.refresh_windows();
                    }
                });
            }
        });
        Self {
            missing: LruCache::new(MISSING_CAPACITY),
            pending: FxHashSet::default(),
            queue_full: false,
            requests,
            _completions: Some(completions),
        }
    }

    fn enqueue(&mut self, workdir: &Path, now: Instant) {
        if self.missing.get(workdir).is_some_and(|retry| now < *retry)
            || self.pending.contains(workdir)
        {
            return;
        }
        let path = workdir.to_path_buf();
        match self.requests.try_send(path.clone()) {
            Ok(()) => {
                self.pending.insert(path);
            }
            Err(smol::channel::TrySendError::Full(_)) => self.queue_full = true,
            Err(smol::channel::TrySendError::Closed(_)) => {}
        }
    }
}

/// Monotonic generation bumped whenever a new repository icon finishes loading.
pub(crate) fn generation() -> u64 {
    GENERATION.load(Ordering::Relaxed)
}

/// Reads an already-cached icon without scheduling background work or needing `App`.
pub(crate) fn peek_image(workdir: &Path) -> Option<Arc<RenderImage>> {
    if !crate::ui_runtime::current().uses_background_compute() {
        return None;
    }
    shared_ready()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(workdir)
        .map(Arc::clone)
}

/// Returns the cached icon for `workdir`, or queues a background lookup if none
/// is cached yet.
pub(crate) fn image(workdir: &Path, cx: &mut App) -> Option<Arc<RenderImage>> {
    if !crate::ui_runtime::current().uses_background_compute() {
        return None;
    }
    if let Some(image) = peek_image(workdir) {
        return Some(image);
    }
    ensure_loader(cx);
    cx.global::<RepoIconLoader>()
        .0
        .borrow_mut()
        .enqueue(workdir, Instant::now());
    None
}

/// Queues background icon lookups for a batch of repository paths (e.g. when a
/// repository picker opens).
pub(crate) fn warm<'a>(workdirs: impl IntoIterator<Item = &'a Path>, cx: &mut App) {
    if !crate::ui_runtime::current().uses_background_compute() {
        return;
    }
    let now = Instant::now();
    let ready = shared_ready()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let missing: Vec<&Path> = workdirs
        .into_iter()
        .filter(|path| ready.peek(*path).is_none())
        .collect();
    drop(ready);
    if missing.is_empty() {
        return;
    }
    ensure_loader(cx);
    let mut loader = cx.global::<RepoIconLoader>().0.borrow_mut();
    for path in missing {
        loader.enqueue(path, now);
    }
}

fn ensure_loader(cx: &mut App) {
    if !cx.has_global::<RepoIconLoader>() {
        let loader = RepoIconLoaderState::new(cx);
        cx.set_global(RepoIconLoader(RefCell::new(loader)));
    }
}

fn load_repo_icon(workdir: &Path, resizer: &mut Resizer) -> Option<Arc<RenderImage>> {
    let icon_path = resolve_icon_path(workdir)?;
    let pixels = load_icon_pixels(&icon_path, resizer)?;
    Some(render_image(pixels))
}

fn render_image(bgra: Vec<u8>) -> Arc<RenderImage> {
    let image = RgbaImage::from_raw(SIDE, SIDE, bgra).expect("repo icon has fixed dimensions");
    Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
        image
    )]))
}

fn is_supported_icon_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    SUPPORTED_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

fn read_bounded(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > max_bytes {
        return None;
    }
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::with_capacity(metadata.len().min(max_bytes) as usize);
    file.take(max_bytes + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= max_bytes && !bytes.is_empty()).then_some(bytes)
}

/// Resolves a relative candidate path strictly inside `canonical_root`,
/// rejecting path traversal and symlinks that escape the repository.
fn resolve_confined_file(canonical_root: &Path, relative: &str) -> Option<PathBuf> {
    let trimmed = relative.trim();
    if trimmed.is_empty()
        || trimmed.len() > 512
        || trimmed.contains('\0')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return None;
    }
    let rel_path = Path::new(trimmed);
    if rel_path.is_absolute() {
        return None;
    }
    let mut normalized = PathBuf::new();
    for component in rel_path.components() {
        match component {
            Component::Normal(segment) => normalized.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if normalized.as_os_str().is_empty() {
        return None;
    }
    let joined = canonical_root.join(&normalized);
    let canonical = std::fs::canonicalize(&joined).ok()?;
    if !canonical.starts_with(canonical_root) {
        return None;
    }
    let metadata = std::fs::metadata(&canonical).ok()?;
    metadata.is_file().then_some(canonical)
}

fn project_file_icon_path(canonical_root: &Path) -> Option<PathBuf> {
    for name in PROJECT_FILE_NAMES {
        let Some(file) = resolve_confined_file(canonical_root, name) else {
            continue;
        };
        let Some(bytes) = read_bounded(&file, MAX_PROJECT_FILE_BYTES) else {
            continue;
        };
        let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            continue;
        };
        let Some(icon_path) = value.get("iconPath").and_then(serde_json::Value::as_str) else {
            continue;
        };
        if let Some(resolved) = resolve_confined_file(canonical_root, icon_path)
            && is_supported_icon_path(&resolved)
        {
            return Some(resolved);
        }
    }
    None
}

/// Resolves the icon asset path for `workdir` using Hobotnica's priority order:
/// 1. `hobotnica.json` / `t3.json` `iconPath`
/// 2. Well-known favicon/logo paths
/// 3. `<link rel="icon" href="...">` in HTML/root entrypoints
/// 4. Fallback (`web/favicon.png`)
pub(crate) fn resolve_icon_path(workdir: &Path) -> Option<PathBuf> {
    let canonical_root = std::fs::canonicalize(workdir).ok()?;
    if !canonical_root.is_dir() {
        return None;
    }

    if let Some(declared) = project_file_icon_path(&canonical_root) {
        return Some(declared);
    }

    for candidate in FAVICON_CANDIDATES {
        if let Some(found) = resolve_confined_file(&canonical_root, candidate)
            && is_supported_icon_path(&found)
        {
            return Some(found);
        }
    }

    for source in ICON_SOURCE_FILES {
        let Some(source_path) = resolve_confined_file(&canonical_root, source) else {
            continue;
        };
        let Some(bytes) = read_bounded(&source_path, MAX_SOURCE_SCAN_BYTES) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        for href in extract_icon_hrefs(&text) {
            let clean = href.trim().trim_start_matches('/');
            if clean.is_empty() || is_external_or_data_href(href.trim()) {
                continue;
            }
            for candidate in [format!("public/{clean}"), clean.to_string()] {
                if let Some(found) = resolve_confined_file(&canonical_root, &candidate)
                    && is_supported_icon_path(&found)
                {
                    return Some(found);
                }
            }
        }
    }

    for candidate in FALLBACK_CANDIDATES {
        if let Some(found) = resolve_confined_file(&canonical_root, candidate)
            && is_supported_icon_path(&found)
        {
            return Some(found);
        }
    }

    None
}

fn is_external_or_data_href(href: &str) -> bool {
    if href.starts_with("//") {
        return true;
    }
    if let Some((scheme, _)) = href.split_once(':') {
        return !scheme.is_empty()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
    }
    false
}

/// Lightweight parser for `<link ... rel="...icon..." href="...">` tags in
/// HTML/TSX root entrypoints.
fn extract_icon_hrefs(source: &str) -> Vec<String> {
    let mut hrefs = Vec::new();
    let lower = source.to_ascii_lowercase();
    let mut cursor = 0;
    while let Some(rel_start) = lower[cursor..].find("<link") {
        let start = cursor + rel_start;
        let after_tag = start + "<link".len();
        if let Some(next) = lower.as_bytes().get(after_tag)
            && !next.is_ascii_whitespace()
            && *next != b'>'
            && *next != b'/'
        {
            cursor = after_tag;
            continue;
        }
        let Some(rel_end) = source[after_tag..].find('>') else {
            break;
        };
        let tag = &source[after_tag..after_tag + rel_end];
        cursor = after_tag + rel_end + 1;
        let attrs = parse_html_attributes(tag);
        let is_icon = attrs.iter().any(|(name, value, _)| {
            name.eq_ignore_ascii_case("rel")
                && value
                    .split_ascii_whitespace()
                    .any(|token| token.eq_ignore_ascii_case("icon"))
        });
        if !is_icon {
            continue;
        }
        if let Some((_, href, quoted)) = attrs
            .iter()
            .find(|(name, _, _)| name.eq_ignore_ascii_case("href"))
        {
            if !quoted && href.starts_with('{') {
                continue;
            }
            let path = href.split(['?', '#']).next().unwrap_or_default().trim();
            if !path.is_empty() {
                hrefs.push(path.to_string());
            }
        }
    }
    hrefs
}

fn parse_html_attributes(tag: &str) -> Vec<(String, String, bool)> {
    let mut attrs = Vec::new();
    let bytes = tag.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && !matches!(bytes[i], b'=' | b'/' | b'>')
        {
            i += 1;
        }
        if i == name_start {
            i += 1;
            continue;
        }
        let name = tag[name_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            attrs.push((name, String::new(), false));
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let (value, quoted) = if matches!(bytes[i], b'"' | b'\'') {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let val = tag[val_start..i].to_string();
            if i < bytes.len() {
                i += 1;
            }
            (val, true)
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                i += 1;
            }
            (tag[val_start..i].to_string(), false)
        };
        attrs.push((name, value, quoted));
    }
    attrs
}

/// Reads and rasterizes an SVG or raster icon file into a `SIDE x SIDE`
/// straight-BGRA pixel buffer ready for [`gpui::RenderImage`].
pub(crate) fn load_icon_pixels(path: &Path, resizer: &mut Resizer) -> Option<Vec<u8>> {
    let bytes = read_bounded(path, MAX_ICON_BYTES)?;
    let is_svg = path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svg"));
    if is_svg {
        rasterize_svg_bgra(&bytes)
    } else {
        rasterize_bitmap_bgra(&bytes, resizer)
    }
}

fn rasterize_svg_bgra(bytes: &[u8]) -> Option<Vec<u8>> {
    let tree = gitcomet_ui_media::image_preview::svg::parse(bytes).ok()?;
    let size = tree.size();
    let (w, h) = (size.width(), size.height());
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return None;
    }
    let side = SIDE as f32;
    let scale = (side / w).min(side / h);
    let tx = (side - w * scale) * 0.5;
    let ty = (side - h * scale) * 0.5;

    let mut pixmap = resvg::tiny_skia::Pixmap::new(SIDE, SIDE)?;
    let transform = resvg::tiny_skia::Transform::from_row(scale, 0.0, 0.0, scale, tx, ty);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let mut bgra = Vec::with_capacity((SIDE * SIDE * 4) as usize);
    for pixel in pixmap.pixels() {
        let straight = pixel.demultiply();
        bgra.extend_from_slice(&[
            straight.blue(),
            straight.green(),
            straight.red(),
            straight.alpha(),
        ]);
    }
    Some(bgra)
}

fn rasterize_bitmap_bgra(bytes: &[u8], resizer: &mut Resizer) -> Option<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);

    let rgba = reader.decode().ok()?.into_rgba8();
    let (src_w, src_h) = rgba.dimensions();
    if src_w == 0 || src_h == 0 {
        return None;
    }

    let side = SIDE as f32;
    let scale = (side / src_w as f32).min(side / src_h as f32);
    let dst_w = ((src_w as f32 * scale).round() as u32).clamp(1, SIDE);
    let dst_h = ((src_h as f32 * scale).round() as u32).clamp(1, SIDE);

    let source = Image::from_vec_u8(src_w, src_h, rgba.into_raw(), PixelType::U8x4).ok()?;
    let mut resized = Image::new(dst_w, dst_h, PixelType::U8x4);
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3));
    resizer.resize(&source, &mut resized, &options).ok()?;

    let mut canvas = vec![0u8; (SIDE * SIDE * 4) as usize];
    let offset_x = ((SIDE - dst_w) / 2) as usize;
    let offset_y = ((SIDE - dst_h) / 2) as usize;
    let src_bytes = resized.buffer();
    let dst_w_usize = dst_w as usize;
    let side_usize = SIDE as usize;

    for y in 0..dst_h as usize {
        for x in 0..dst_w_usize {
            let src_idx = (y * dst_w_usize + x) * 4;
            let dst_idx = ((offset_y + y) * side_usize + (offset_x + x)) * 4;
            // RGBA -> BGRA for GPUI RenderImage.
            canvas[dst_idx] = src_bytes[src_idx + 2];
            canvas[dst_idx + 1] = src_bytes[src_idx + 1];
            canvas[dst_idx + 2] = src_bytes[src_idx];
            canvas[dst_idx + 3] = src_bytes[src_idx + 3];
        }
    }
    Some(canvas)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIMPLE_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 32 32"><rect width="32" height="32" rx="6" fill="#F59E0B"/></svg>"##;

    #[test]
    fn hobotnica_json_icon_path_beats_well_known_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let brand = dir.path().join("brand");
        std::fs::create_dir_all(&brand).unwrap();
        std::fs::write(brand.join("custom.svg"), SIMPLE_SVG).unwrap();
        std::fs::write(dir.path().join("favicon.svg"), SIMPLE_SVG).unwrap();
        std::fs::write(
            dir.path().join("hobotnica.json"),
            r#"{"iconPath": "brand/custom.svg"}"#,
        )
        .unwrap();

        let resolved = resolve_icon_path(dir.path()).unwrap();
        assert_eq!(
            resolved,
            std::fs::canonicalize(brand.join("custom.svg")).unwrap()
        );
    }

    #[test]
    fn t3_json_fallback_and_well_known_candidates_resolve() {
        let dir = tempfile::tempdir().unwrap();
        let public = dir.path().join("public");
        std::fs::create_dir_all(&public).unwrap();
        std::fs::write(public.join("favicon.svg"), SIMPLE_SVG).unwrap();

        assert_eq!(
            resolve_icon_path(dir.path()).unwrap(),
            std::fs::canonicalize(public.join("favicon.svg")).unwrap()
        );

        let alt = dir.path().join("alt");
        std::fs::create_dir_all(&alt).unwrap();
        std::fs::write(alt.join("logo.svg"), SIMPLE_SVG).unwrap();
        std::fs::write(
            dir.path().join("t3.json"),
            r#"{"iconPath": "alt/logo.svg"}"#,
        )
        .unwrap();

        assert_eq!(
            resolve_icon_path(dir.path()).unwrap(),
            std::fs::canonicalize(alt.join("logo.svg")).unwrap()
        );
    }

    #[test]
    fn html_link_icon_resolves_and_ignores_external_or_data_uris() {
        let dir = tempfile::tempdir().unwrap();
        let public = dir.path().join("public/brand");
        std::fs::create_dir_all(&public).unwrap();
        std::fs::write(public.join("mark.svg"), SIMPLE_SVG).unwrap();
        std::fs::write(
            dir.path().join("index.html"),
            r#"<html><head>
                <link rel="icon" href="data:image/svg+xml,<svg/>">
                <link rel="icon" href="https://example.com/icon.png">
                <link rel="shortcut icon" href="/brand/mark.svg?v=2">
            </head></html>"#,
        )
        .unwrap();

        assert_eq!(
            resolve_icon_path(dir.path()).unwrap(),
            std::fs::canonicalize(public.join("mark.svg")).unwrap()
        );
    }

    #[test]
    fn rejects_traversal_and_escaping_symlinks() {
        let parent = tempfile::tempdir().unwrap();
        let repo = parent.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let secret = parent.path().join("outside.svg");
        std::fs::write(&secret, SIMPLE_SVG).unwrap();

        std::fs::write(
            repo.join("hobotnica.json"),
            r#"{"iconPath": "../outside.svg"}"#,
        )
        .unwrap();
        assert!(resolve_icon_path(&repo).is_none());

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&secret, repo.join("favicon.svg")).unwrap();
            assert!(resolve_icon_path(&repo).is_none());
        }
    }

    #[test]
    fn svg_and_non_square_png_rasterize_to_centered_bgra() {
        let dir = tempfile::tempdir().unwrap();
        let svg_path = dir.path().join("favicon.svg");
        std::fs::write(&svg_path, SIMPLE_SVG).unwrap();
        let mut resizer = Resizer::new();

        let svg_bgra = load_icon_pixels(&svg_path, &mut resizer).unwrap();
        assert_eq!(svg_bgra.len(), (SIDE * SIDE * 4) as usize);
        // Center pixel of #F59E0B (R=0xF5, G=0x9E, B=0x0B) in BGRA.
        let mid = ((SIDE / 2) * SIDE + (SIDE / 2)) as usize * 4;
        assert_eq!(&svg_bgra[mid..mid + 4], &[0x0B, 0x9E, 0xF5, 0xFF]);

        // Non-square 40x20 red PNG should aspect-fit to 48x24 with transparent top/bottom bars.
        let png_path = dir.path().join("wide.png");
        let img = RgbaImage::from_pixel(40, 20, image::Rgba([255, 0, 0, 255]));
        img.save(&png_path).unwrap();

        let png_bgra = load_icon_pixels(&png_path, &mut resizer).unwrap();
        assert_eq!(png_bgra.len(), (SIDE * SIDE * 4) as usize);
        // Top-left corner sits in the transparent letterbox band.
        assert_eq!(png_bgra[3], 0);
        // Center pixel is pure red in BGRA: [0, 0, 255, 255].
        assert_eq!(&png_bgra[mid..mid + 4], &[0, 0, 255, 255]);
    }

    #[test]
    fn resolves_githobotnica_repo_icon_end_to_end() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap();
        let resolved = resolve_icon_path(root).expect("githobotnica hobotnica.json icon resolves");
        assert!(resolved.ends_with("crates/githobotnica/assets/logo.svg"));
        let pixels = load_icon_pixels(&resolved, &mut Resizer::new()).unwrap();
        assert_eq!(pixels.len(), (SIDE * SIDE * 4) as usize);
        assert!(pixels.chunks_exact(4).any(|p| p[3] > 0));
    }
}
