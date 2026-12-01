//! History avatars have their own bounded CPU, disk, and texture lifetime.

#![allow(
    clippy::disallowed_methods,
    reason = "avatar disk I/O runs on dedicated workers"
)]

use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer, images::Image};
use gpui::{App, Global, RenderImage, SharedString};
use image::{ImageReader, RgbaImage};
use lru::LruCache;
use rustc_hash::FxHashSet;
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::fmt::Write as _;
use std::io::{Cursor, Read, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

const READY_CAPACITY: NonZeroUsize = NonZeroUsize::new(512).unwrap();
const WORKERS: usize = 6;
const SIDE: u32 = 48;
const AVATAR_BYTES: usize = (SIDE * SIDE * 4) as usize;
const RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const DISK_LIMIT: u64 = 64 * 1024 * 1024;
const DISK_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const ERROR_TTL: Duration = Duration::from_secs(60);
const REDRAW_DELAY: Duration = Duration::from_millis(60);

type Completion = (SharedString, Option<Arc<RenderImage>>);

struct AvatarCache {
    ready: LruCache<SharedString, Arc<RenderImage>>,
    failed: LruCache<SharedString, Instant>,
    pending: FxHashSet<SharedString>,
    queue_full: bool,
    requests: smol::channel::Sender<SharedString>,
    _completions: Option<gpui::Task<()>>,
}

struct HistoryAvatars(RefCell<AvatarCache>);
impl Global for HistoryAvatars {}

impl AvatarCache {
    fn new(cx: &App) -> Self {
        let (requests, jobs) = smol::channel::bounded::<SharedString>(128);
        let (complete, results) = smol::channel::bounded::<Completion>(128);
        let disk = cache_directory().map(|root| Arc::new(DiskCache::new(root)));
        for _ in 0..WORKERS {
            let (jobs, complete, disk) = (jobs.clone(), complete.clone(), disk.clone());
            let worker = std::thread::Builder::new()
                .name("history-avatar".into())
                .spawn(move || {
                    let agent: ureq::Agent = ureq::Agent::config_builder()
                        .https_only(true)
                        .timeout_global(Some(Duration::from_secs(15)))
                        .user_agent("HistoryAvatar/1")
                        .build()
                        .into();
                    let mut resizer = Resizer::new();
                    while let Ok(uri) = jobs.recv_blocking() {
                        let image = load(&uri, &agent, disk.as_deref(), &mut resizer);
                        if complete.send_blocking((uri, image)).is_err() {
                            break;
                        }
                    }
                });
            if let Err(error) = worker {
                log::warn!("could not start history avatar worker: {error}");
            }
        }
        let executor = cx.background_executor().clone();
        let completions = cx.spawn(async move |cx| {
            while let Ok(first) = results.recv().await {
                executor.timer(REDRAW_DELAY).await;
                cx.update(|cx| {
                    let mut evicted = Vec::new();
                    let mut ready = false;
                    let mut cache = cx.global::<HistoryAvatars>().0.borrow_mut();
                    for (uri, image) in std::iter::once(first)
                        .chain((0..results.len()).filter_map(|_| results.try_recv().ok()))
                    {
                        cache.pending.remove(&uri);
                        if let Some(image) = image {
                            ready = true;
                            if let Some((_, image)) = cache.ready.push(uri, image) {
                                evicted.push(image);
                            }
                        } else {
                            cache.failed.put(uri, Instant::now() + ERROR_TTL);
                        }
                    }
                    ready |= std::mem::take(&mut cache.queue_full);
                    drop(cache);
                    for image in evicted {
                        cx.drop_image(image, None);
                    }
                    if ready {
                        cx.refresh_windows();
                    }
                });
            }
        });
        Self {
            ready: LruCache::new(READY_CAPACITY),
            failed: LruCache::new(READY_CAPACITY),
            pending: FxHashSet::default(),
            queue_full: false,
            requests,
            _completions: Some(completions),
        }
    }

    fn get(
        &mut self,
        uri: &SharedString,
        now: impl FnOnce() -> Instant,
    ) -> Option<Arc<RenderImage>> {
        if let Some(image) = self.ready.get(uri) {
            return Some(Arc::clone(image));
        }
        if self.failed.get(uri).is_some_and(|retry| now() < *retry) || self.pending.contains(uri) {
            return None;
        }
        match self.requests.try_send(uri.clone()) {
            Ok(()) => {
                self.pending.insert(uri.clone());
            }
            Err(smol::channel::TrySendError::Full(_)) => self.queue_full = true,
            Err(smol::channel::TrySendError::Closed(_)) => {}
        }
        None
    }
}

pub(crate) fn image(uri: &SharedString, cx: &mut App) -> Option<Arc<RenderImage>> {
    if !cx.has_global::<HistoryAvatars>() {
        let cache = AvatarCache::new(cx);
        cx.set_global(HistoryAvatars(RefCell::new(cache)));
    }
    cx.global::<HistoryAvatars>()
        .0
        .borrow_mut()
        .get(uri, Instant::now)
}

fn is_valid_avatar_uri(uri: &str) -> bool {
    url::Url::parse(uri).is_ok_and(|parsed| {
        parsed.scheme() == "https" && parsed.username().is_empty() && parsed.password().is_none()
    })
}

/// Read-only `&App` entry point for `WindowHost::avatar_image`: returns a
/// cached texture if ready, and lazily initializes the bounded worker pool to
/// fetch valid `https://` URIs (triggering `cx.refresh_windows()` on decode).
pub(crate) fn image_ref(uri: &SharedString, cx: &App) -> Option<Arc<RenderImage>> {
    if !is_valid_avatar_uri(uri.as_ref()) {
        return None;
    }
    if let Some(cache) = cx.try_global::<HistoryAvatars>() {
        return cache.0.borrow_mut().get(uri, Instant::now);
    }
    let uri = uri.clone();
    cx.spawn(async move |cx| {
        cx.update(|cx| {
            let _ = image(&uri, cx);
        });
    })
    .detach();
    None
}

#[cfg(test)]
pub(crate) fn insert_for_test(uri: &str, image: Arc<RenderImage>, cx: &mut App) {
    if !cx.has_global::<HistoryAvatars>() {
        let (requests, _jobs) = smol::channel::bounded::<SharedString>(128);
        let cache = AvatarCache {
            ready: LruCache::new(READY_CAPACITY),
            failed: LruCache::new(READY_CAPACITY),
            pending: FxHashSet::default(),
            queue_full: false,
            requests,
            _completions: None,
        };
        cx.set_global(HistoryAvatars(RefCell::new(cache)));
    }
    let mut cache = cx.global::<HistoryAvatars>().0.borrow_mut();
    let uri = SharedString::from(uri.to_owned());
    cache.pending.remove(&uri);
    cache.ready.put(uri, image);
}

fn load(
    uri: &str,
    agent: &ureq::Agent,
    disk: Option<&DiskCache>,
    resizer: &mut Resizer,
) -> Option<Arc<RenderImage>> {
    let mut key = None;
    if let Some(disk) = disk {
        let mut name = String::with_capacity(64);
        for byte in Sha256::digest(uri) {
            write!(name, "{byte:02x}").expect("writing to a String");
        }
        let path = disk.root.join(name);
        if let Some(pixels) = read_cached(&path, SystemTime::now()) {
            return Some(render_image(pixels));
        }
        key = Some(path);
    }
    if !is_valid_avatar_uri(uri) {
        return None;
    }
    let uri = url::Url::parse(uri).ok()?;
    let mut response = agent.get(uri.as_str()).call().ok()?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(RESPONSE_BYTES)
        .read_to_vec()
        .ok()?;
    let pixels = resize(&bytes, resizer)?;
    if let Some((disk, path)) = disk.zip(key) {
        let _ = disk.write(&path, &pixels);
    }
    Some(render_image(pixels))
}

fn resize(bytes: &[u8], resizer: &mut Resizer) -> Option<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    // The static GIF/WebP decoder reads the first image, even for animations.
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(2048);
    limits.max_image_height = Some(2048);
    limits.max_alloc = Some(32 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?.into_rgba8();
    let (width, height) = image.dimensions();
    let source = Image::from_vec_u8(width, height, image.into_raw(), PixelType::U8x4).ok()?;
    let mut destination = Image::new(SIDE, SIDE, PixelType::U8x4);
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .fit_into_destination(None);
    resizer.resize(&source, &mut destination, &options).ok()?;
    let mut bgra = destination.into_vec();
    for pixel in bgra.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Some(bgra)
}

fn render_image(pixels: Vec<u8>) -> Arc<RenderImage> {
    let image = RgbaImage::from_raw(SIDE, SIDE, pixels).expect("avatar has fixed dimensions");
    Arc::new(RenderImage::new(smallvec::smallvec![image::Frame::new(
        image
    )]))
}

fn cache_directory() -> Option<PathBuf> {
    let root = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| std::env::home_dir().map(|home| home.join(".cache")))?;
    Some(
        root.join(gitcomet_core::identity::current().executable_name())
            .join("avatars"),
    )
}

fn expired(modified: SystemTime, now: SystemTime) -> bool {
    now.duration_since(modified)
        .is_ok_and(|age| age >= DISK_TTL)
}

fn read_cached(path: &Path, now: SystemTime) -> Option<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file()
        || metadata.len() != AVATAR_BYTES as u64
        || expired(metadata.modified().ok()?, now)
    {
        return None;
    }
    let mut pixels = Vec::with_capacity(AVATAR_BYTES);
    std::fs::File::open(path)
        .ok()?
        .take(AVATAR_BYTES as u64 + 1)
        .read_to_end(&mut pixels)
        .ok()?;
    (pixels.len() == AVATAR_BYTES).then_some(pixels)
}

struct DiskCache {
    root: PathBuf,
    size: Mutex<Option<u64>>,
}

impl DiskCache {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            size: Mutex::new(None),
        }
    }

    fn write(&self, path: &Path, pixels: &[u8]) -> std::io::Result<()> {
        let mut size = self
            .size
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        gitcomet_core::fs_utils::ensure_private_dir(&self.root)?;
        let mut total = match *size {
            Some(total) if total + pixels.len() as u64 <= DISK_LIMIT => total,
            _ => self.prune(SystemTime::now(), DISK_LIMIT * 9 / 10)?,
        };
        if let Ok(metadata) = std::fs::symlink_metadata(path)
            && metadata.is_file()
        {
            total = total.saturating_sub(metadata.len());
        }
        if total + pixels.len() as u64 <= DISK_LIMIT {
            let mut temporary = tempfile::NamedTempFile::new_in(&self.root)?;
            temporary.write_all(pixels)?;
            temporary.persist(path)?;
            total += pixels.len() as u64;
        }
        *size = Some(total);
        Ok(())
    }

    fn prune(&self, now: SystemTime, target: u64) -> std::io::Result<u64> {
        let mut entries = Vec::new();
        let mut total = 0;
        for entry in std::fs::read_dir(&self.root)?.flatten() {
            let name = entry.file_name();
            let name = name.as_encoded_bytes();
            if name.len() != 64 || !name.iter().all(u8::is_ascii_hexdigit) {
                continue;
            }
            if let Ok(metadata) = entry.metadata()
                && metadata.is_file()
                && let Ok(modified) = metadata.modified()
            {
                let path = entry.path();
                if expired(modified, now) && std::fs::remove_file(&path).is_ok() {
                    continue;
                }
                total += metadata.len();
                entries.push((modified, metadata.len(), path));
            }
        }
        entries.sort_unstable();
        for (_, len, path) in entries {
            if total <= target {
                break;
            }
            if std::fs::remove_file(path).is_ok() {
                total -= len;
            }
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_cache_evicts_the_least_recently_used_texture() {
        let mut ready = LruCache::new(READY_CAPACITY);
        for ix in 0..READY_CAPACITY.get() {
            ready.put(ix, render_image(vec![0; AVATAR_BYTES]));
        }
        ready.get(&0).unwrap();
        let (key, _) = ready
            .push(512, render_image(vec![0; AVATAR_BYTES]))
            .unwrap();
        assert_eq!(key, 1);
        assert_eq!(ready.len(), 512);
    }

    #[test]
    fn avatar_cache_persists_pixels_expires_them_and_prunes_to_budget() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("a".repeat(64));
        let pixels = vec![4; AVATAR_BYTES];
        DiskCache::new(directory.path().to_owned())
            .write(&path, &pixels)
            .unwrap();
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(read_cached(&path, modified), Some(pixels));
        assert!(read_cached(&path, modified + DISK_TTL).is_none());
        let disk = DiskCache::new(directory.path().to_owned());
        assert_eq!(disk.prune(modified, 0).unwrap(), 0);
        assert!(!path.exists());
    }

    #[test]
    fn avatar_cache_resizes_only_the_first_animation_frame_to_bgra() {
        let mut gif = Vec::new();
        let (red, blue) = ([255, 0, 0, 255], [0, 0, 255, 255]);
        image::codecs::gif::GifEncoder::new(&mut gif)
            .encode_frames(
                [red, blue].map(|rgba| {
                    image::Frame::new(RgbaImage::from_pixel(96, 72, image::Rgba(rgba)))
                }),
            )
            .unwrap();
        let pixels = resize(&gif, &mut Resizer::new()).unwrap();
        assert_eq!(pixels.len(), AVATAR_BYTES);
        assert!(pixels.chunks_exact(4).all(|pixel| pixel == blue));
        let image = render_image(pixels);
        assert_eq!((image.size(0).width.0, image.size(0).height.0), (48, 48));
    }

    #[test]
    fn avatar_cache_retries_a_transient_error_without_duplicate_work() {
        let (requests, jobs) = smol::channel::bounded(1);
        let uri: SharedString = "https://example.invalid/avatar".into();
        let now = Instant::now();
        let mut cache = AvatarCache {
            ready: LruCache::new(READY_CAPACITY),
            failed: LruCache::new(READY_CAPACITY),
            pending: FxHashSet::default(),
            queue_full: false,
            requests,
            _completions: None,
        };
        cache.failed.put(uri.clone(), now + ERROR_TTL);
        cache.get(&uri, || now);
        assert!(jobs.is_empty());
        cache.get(&uri, || now + ERROR_TTL);
        assert_eq!(jobs.try_recv().unwrap(), uri);
        cache.get(&uri, || now + ERROR_TTL);
        assert!(jobs.is_empty());
    }

    #[gpui::test]
    fn image_ref_rejects_malformed_and_non_https_uris_without_burning_cache_slots(
        cx: &mut gpui::TestAppContext,
    ) {
        let invalid_uris = [
            "",
            "not a url",
            "http://example.invalid/avatar.png",
            "file:///tmp/avatar.png",
            "https://user:pass@example.invalid/avatar.png",
            "https://user@example.invalid/avatar.png",
        ];

        // Before initialization: invalid URIs return None without creating HistoryAvatars.
        cx.update(|app| {
            for uri in invalid_uris {
                let uri = SharedString::from(uri);
                assert!(image_ref(&uri, app).is_none());
            }
            assert!(!app.has_global::<HistoryAvatars>());
        });
        cx.run_until_parked();
        cx.update(|app| {
            assert!(
                !app.has_global::<HistoryAvatars>(),
                "invalid URIs must not lazily initialize HistoryAvatars"
            );
        });

        // After initialization: invalid URIs are rejected before touching pending/failed slots.
        let (requests, jobs) = smol::channel::bounded::<SharedString>(16);
        cx.update(|app| {
            let cache = AvatarCache {
                ready: LruCache::new(READY_CAPACITY),
                failed: LruCache::new(READY_CAPACITY),
                pending: FxHashSet::default(),
                queue_full: false,
                requests,
                _completions: None,
            };
            app.set_global(HistoryAvatars(RefCell::new(cache)));

            for uri in invalid_uris {
                let uri = SharedString::from(uri);
                assert!(image_ref(&uri, app).is_none());
            }

            let cache = app.global::<HistoryAvatars>().0.borrow();
            assert!(
                cache.pending.is_empty(),
                "invalid URIs must not enqueue pending fetches"
            );
            assert!(
                cache.failed.is_empty(),
                "invalid URIs must not burn failed cache slots"
            );
            assert!(
                jobs.is_empty(),
                "invalid URIs must not dispatch worker jobs"
            );
        });
    }
}
