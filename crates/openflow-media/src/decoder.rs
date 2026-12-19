use anyhow::{anyhow, Context, Result};
use image::imageops::FilterType;
use image::GenericImageView;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// Images larger than this on either axis are downscaled on decode so the
/// preview compositor never works with multi-megapixel sources.
const MAX_DECODE_DIM: u32 = 2048;
const CACHE_LIMIT: usize = 32;

/// Video frames are decoded at most this wide for the software preview. Full
/// resolution frames would cost far too much memory in the per-frame cache.
const VIDEO_PREVIEW_WIDTH: u32 = 640;
const VIDEO_HQ_MAX_DIM: u32 = 2048;
/// Roughly a minute of 30 fps preview footage at 640 px. Playback keeps a
/// window ahead of the playhead warm, so the cache needs to hold more than a
/// couple of seconds of frames.
const VIDEO_CACHE_LIMIT: usize = 64;

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub width: u32,
    pub height: u32,
    pub duration: f64,
    pub fps: f64,
}

#[derive(Debug, Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

struct CacheEntry {
    modified: Option<SystemTime>,
    image: Arc<DecodedImage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct VideoCacheKey {
    path: PathBuf,
    /// Mapped **source** timestamp, not timeline time. Callers apply the
    /// layer's speed before asking for a frame, so the speed is already baked
    /// into this key and two layers sharing a source frame can share the cache
    /// entry.
    time_ms: i64,
    width: u32,
}

struct VideoCacheEntry {
    /// Monotonic access stamp used to evict the least-recently-used frame.
    last_used: u64,
    image: Arc<DecodedImage>,
}

static IMAGE_CACHE: OnceLock<Mutex<HashMap<PathBuf, CacheEntry>>> = OnceLock::new();
static VIDEO_CACHE: OnceLock<Mutex<HashMap<VideoCacheKey, VideoCacheEntry>>> = OnceLock::new();
static VIDEO_CACHE_CLOCK: AtomicU64 = AtomicU64::new(0);
static PROBE_CACHE: OnceLock<Mutex<HashMap<PathBuf, MediaInfo>>> = OnceLock::new();

fn extension_lower(path: &Path) -> Option<String> {
    path.extension()
        .map(|e| e.to_string_lossy().to_lowercase())
}

pub fn is_image_path(path: &Path) -> bool {
    matches!(
        extension_lower(path).as_deref(),
        Some("png")
            | Some("jpg")
            | Some("jpeg")
            | Some("webp")
            | Some("bmp")
            | Some("gif")
            | Some("tif")
            | Some("tiff")
    )
}

pub fn is_video_path(path: &Path) -> bool {
    matches!(
        extension_lower(path).as_deref(),
        Some("mp4") | Some("mov") | Some("mkv") | Some("m4v")
    )
}

/// Probe basic media metadata. Images report their true dimensions; videos are
/// inspected by the native MP4/MOV/MKV demuxers. Anything else falls back to a
/// 1080p/10s placeholder so importing still works.
pub fn probe(path: &Path) -> Result<MediaInfo> {
    if is_image_path(path) {
        let (width, height) = image::image_dimensions(path)
            .with_context(|| format!("failed to read image dimensions: {}", path.display()))?;
        return Ok(MediaInfo {
            width,
            height,
            duration: 5.0,
            fps: 0.0,
        });
    }

    if is_video_path(path) {
        if let Ok(info) = probe_video(path) {
            return Ok(info);
        }
    }

    Ok(MediaInfo {
        width: 1920,
        height: 1080,
        duration: 10.0,
        fps: 30.0,
    })
}

/// Decode an image file to RGBA8, with an mtime-aware in-memory cache so the
/// compositor does not re-decode on every frame.
pub fn decode_image(path: &Path) -> Result<Arc<DecodedImage>> {
    let modified = std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok();

    let cache = IMAGE_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(entry) = guard.get(path) {
            if entry.modified == modified {
                return Ok(entry.image.clone());
            }
        }
    }

    let mut img = image::open(path)
        .with_context(|| format!("failed to decode image: {}", path.display()))?;

    let (width, height) = img.dimensions();
    if width > MAX_DECODE_DIM || height > MAX_DECODE_DIM {
        img = img.resize(MAX_DECODE_DIM, MAX_DECODE_DIM, FilterType::Triangle);
    }

    let rgba = img.to_rgba8();
    let decoded = Arc::new(DecodedImage {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
    });

    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= CACHE_LIMIT {
            // Evict an arbitrary entry that is not the one being refreshed.
            if let Some(key) = guard.keys().find(|k| k.as_path() != path).cloned() {
                guard.remove(&key);
            }
        }
        guard.insert(
            path.to_path_buf(),
            CacheEntry {
                modified,
                image: decoded.clone(),
            },
        );
    }

    Ok(decoded)
}

/// Extract a single video frame at `time` seconds and return it as RGBA8.
/// Frames are downscaled to `VIDEO_PREVIEW_WIDTH` (or `max_width` if smaller)
/// and cached, so scrubbing does not re-run decode work for a frame we already
/// have. Media Foundation is tried first; the bundled software decoders cover
/// machines without the OS codec (H.264 and HEVC).
pub fn decode_video_frame(
    path: &Path,
    time: f64,
    max_width: u32,
) -> Result<Arc<DecodedImage>> {
    let target_width = max_width.min(VIDEO_PREVIEW_WIDTH).max(1);
    let key = VideoCacheKey {
        path: path.to_path_buf(),
        time_ms: (time * 1000.0).round() as i64,
        width: target_width,
    };

    if let Some(frame) = video_cache_get(&key) {
        return Ok(frame);
    }

    let frame = decode_video_frame_uncached(path, time, target_width)?;
    video_cache_insert(key, frame.clone());
    Ok(frame)
}

/// Decode a single preview video frame without touching any cache.
///
/// This is the decode half of [`decode_video_frame`], split out so the bounded
/// preview cache in `openflow-gpu` can own caching without duplicating the
/// decoder selection. Width is clamped to `VIDEO_PREVIEW_WIDTH` so callers can
/// never allocate a full-resolution frame here; use [`decode_video_frame_hq`]
/// for export.
pub fn decode_video_frame_uncached(
    path: &Path,
    time: f64,
    max_width: u32,
) -> Result<Arc<DecodedImage>> {
    let target_width = max_width.min(VIDEO_PREVIEW_WIDTH).max(1);

    #[cfg(windows)]
    if let Ok(image) = crate::mf::decode_frame(path, time, target_width) {
        return Ok(Arc::new(image));
    }

    #[cfg(windows)]
    if let Ok(image) = crate::native::decode_frame(path, time, target_width) {
        return Ok(Arc::new(image));
    }

    Err(anyhow!(
        "no decoder could read {} at {time:.3}s (supported: H.264/HEVC in MP4, MOV or MKV)",
        path.display()
    ))
}

/// Extract a single video frame at up to `VIDEO_HQ_MAX_DIM` wide without
/// caching. Used by the exporter, where output resolution matters more than
/// repeated scrubbing and frames are never revisited.
pub fn decode_video_frame_hq(
    path: &Path,
    time: f64,
    max_width: u32,
) -> Result<Arc<DecodedImage>> {
    let target_width = max_width.min(VIDEO_HQ_MAX_DIM).max(1);

    #[cfg(windows)]
    if let Ok(image) = crate::mf::decode_frame(path, time, target_width) {
        return Ok(Arc::new(image));
    }

    #[cfg(windows)]
    if let Ok(image) = crate::native::decode_frame(path, time, target_width) {
        return Ok(Arc::new(image));
    }

    Err(anyhow!(
        "no decoder could read {} at {time:.3}s (supported: H.264/HEVC in MP4, MOV or MKV)",
        path.display()
    ))
}

fn video_cache_insert(key: VideoCacheKey, frame: Arc<DecodedImage>) {
    let tick = VIDEO_CACHE_CLOCK.fetch_add(1, Ordering::Relaxed) + 1;
    if let Ok(mut cache) = VIDEO_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        if cache.len() >= VIDEO_CACHE_LIMIT {
            // Evict the least-recently-used frame. The old code dropped an
            // arbitrary key, which could throw away the frame the playhead was
            // about to show while keeping a stale one from a previous clip.
            let oldest = cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone());
            if let Some(oldest) = oldest {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            key,
            VideoCacheEntry {
                last_used: tick,
                image: frame,
            },
        );
    }
}

fn video_cache_get(key: &VideoCacheKey) -> Option<Arc<DecodedImage>> {
    let tick = VIDEO_CACHE_CLOCK.fetch_add(1, Ordering::Relaxed) + 1;
    let mut cache = VIDEO_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .ok()?;
    let entry = cache.get_mut(key)?;
    entry.last_used = tick;
    Some(entry.image.clone())
}

/// Drop every cached preview frame.
///
/// Called when the active project changes so footage from the previous project
/// (or from a path that has since been relinked) cannot be shown again.
pub fn clear_preview_cache() {
    if let Some(cache) = VIDEO_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.clear();
        }
    }
    if let Some(cache) = IMAGE_CACHE.get() {
        if let Ok(mut guard) = cache.lock() {
            guard.clear();
        }
    }
}

fn probe_video(path: &Path) -> Result<MediaInfo> {
    if let Ok(cache) = PROBE_CACHE
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
    {
        if let Some(info) = cache.get(path) {
            return Ok(info.clone());
        }
    }

    #[cfg(windows)]
    if let Some(info) = crate::native::probe(path) {
        if let Ok(mut cache) = PROBE_CACHE
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
        {
            cache.insert(path.to_path_buf(), info.clone());
        }
        return Ok(info);
    }

    Err(anyhow!(
        "could not read video metadata from {} (supported: H.264/HEVC in MP4, MOV or MKV)",
        path.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_png_roundtrip() {
        let dir = std::env::temp_dir().join("openflow_media_test");
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("roundtrip.png");

        let img = image::RgbaImage::from_pixel(4, 3, image::Rgba([255, 0, 0, 255]));
        img.save(&path).expect("write test png");

        let decoded = decode_image(&path).expect("decode");
        assert_eq!(decoded.width, 4);
        assert_eq!(decoded.height, 3);
        assert_eq!(&decoded.rgba[0..4], &[255, 0, 0, 255]);
    }

    #[test]
    fn classifies_extensions() {
        assert!(is_image_path(Path::new("shot.PNG")));
        assert!(is_image_path(Path::new("photo.jpeg")));
        assert!(is_video_path(Path::new("clip.MP4")));
        assert!(is_video_path(Path::new("clip.mkv")));
        assert!(!is_video_path(Path::new("clip.webm")));
        assert!(!is_video_path(Path::new("clip.png")));
    }
}
