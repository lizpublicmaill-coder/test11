//! Bounded preview-frame cache used by the compositor and the decode-ahead
//! thread.
//!
//! The software compositor used to rely on a small entry-count LRU inside
//! `openflow-media` for decoded video frames. That cache had no byte budget,
//! so a project with several 640 px video layers could hold an unpredictable
//! amount of RAM, and it had no notion of the playback window, so stale frames
//! from earlier in the timeline survived until they happened to be evicted.
//!
//! [`PreviewFrameCache`] fixes both: entries are keyed by
//! `(media path, media offset, target width, frame index)`, bounded by both an
//! entry count and a byte budget, and can be trimmed to the frames around the
//! playhead. It is a plain `Mutex<HashMap<..>>` so it is safe to use from the
//! render thread and the prefetch thread at the same time; all operations are
//! O(n) at worst and every insert re-checks both bounds, so the cache can never
//! grow without limit.
//!
//! The public entry point used by the compositor is
//! [`decode_preview_video_frame`], which checks the cache first and only falls
//! through to a real decode on a miss. Images are not stored here: their
//! existing mtime-aware cache already keys on the file and never accumulates
//! frames.

use openflow_media::DecodedImage;
use serde::Serialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

/// Width the preview compositor decodes video at. Mirrors the decoder's
/// internal preview cap so cache keys line up with what the compositor asks
/// for.
pub const PREVIEW_WIDTH: u32 = 640;

/// Sentinel frame index for entries that are not tied to a timeline frame and
/// must never be dropped by [`PreviewFrameCache::retain_window`]. Currently
/// unused by the video path (images stay in `openflow-media`), but keeping the
/// rule explicit makes the window logic safe to reuse.
pub const UNWINDOWED_FRAME: u32 = u32::MAX;

const DEFAULT_CAPACITY: usize = 120;
const DEFAULT_MAX_BYTES: usize = 96 * 1024 * 1024;

/// Identity of a cached decoded frame.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct FrameKey {
    /// Source media file.
    pub path: PathBuf,
    /// Layer in-point in the source, in milliseconds. Keeping it in the key
    /// makes invalidation predictable when a clip is retimed, even though two
    /// layers showing the same source frame at the same offset still share an
    /// entry.
    pub media_offset_ms: i64,
    /// Decode target width. Draft previews and full previews can coexist.
    pub width: u32,
    /// Source frame number (`source_time * fps`). Used by the playback window
    /// trim; `UNWINDOWED_FRAME` opts an entry out of trimming.
    pub frame_index: u32,
}

/// Snapshot of cache counters. Cheap to clone and serialisable for the
/// diagnostic command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheStats {
    pub entries: usize,
    pub bytes: usize,
    pub capacity: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub inserts: u64,
    pub evictions: u64,
    pub window_drops: u64,
}

struct Entry {
    image: Arc<DecodedImage>,
    /// `image.rgba.len()` is the only large allocation in a frame; width and
    /// height add a few bytes, which the small constant below accounts for.
    weight: usize,
    last_used: u64,
}

/// Thread-agnostic cache. The global instance is wrapped in a `Mutex`.
pub struct PreviewFrameCache {
    capacity: usize,
    max_bytes: usize,
    bytes: usize,
    clock: u64,
    entries: HashMap<FrameKey, Entry>,
    hits: u64,
    misses: u64,
    inserts: u64,
    evictions: u64,
    window_drops: u64,
}

impl PreviewFrameCache {
    /// Create a cache bounded by `capacity` entries and `max_bytes` of pixel
    /// data. A zero budget disables the cache instead of allowing unbounded
    /// growth.
    pub fn new(capacity: usize, max_bytes: usize) -> Self {
        Self {
            capacity,
            max_bytes,
            bytes: 0,
            clock: 0,
            entries: HashMap::new(),
            hits: 0,
            misses: 0,
            inserts: 0,
            evictions: 0,
            window_drops: 0,
        }
    }

    /// Build the cache from `OPENFLOW_PREVIEW_CACHE_FRAMES` /
    /// `OPENFLOW_PREVIEW_CACHE_MB`, with conservative defaults and clamps so a
    /// typo cannot disable the editor or request gigabytes of RAM.
    pub fn from_env() -> Self {
        let capacity = env_usize("OPENFLOW_PREVIEW_CACHE_FRAMES", DEFAULT_CAPACITY, 8, 2048);
        let megabytes = env_usize(
            "OPENFLOW_PREVIEW_CACHE_MB",
            DEFAULT_MAX_BYTES / (1024 * 1024),
            8,
            1024,
        );
        Self::new(capacity, megabytes.saturating_mul(1024 * 1024))
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Look up a frame and mark it as most recently used.
    pub fn get(&mut self, key: &FrameKey) -> Option<Arc<DecodedImage>> {
        self.clock = self.clock.wrapping_add(1);
        let tick = self.clock;
        match self.entries.get_mut(key) {
            Some(entry) => {
                entry.last_used = tick;
                self.hits = self.hits.saturating_add(1);
                Some(entry.image.clone())
            }
            None => {
                self.misses = self.misses.saturating_add(1);
                None
            }
        }
    }

    /// Insert a frame, evicting least-recently-used entries until both the
    /// entry and byte bounds hold. Returns `false` when the frame alone is
    /// larger than the byte budget (nothing is stored).
    pub fn insert(&mut self, key: FrameKey, image: Arc<DecodedImage>) -> bool {
        if self.capacity == 0 || self.max_bytes == 0 {
            return false;
        }
        let weight = image.rgba.len().saturating_add(32);
        if weight > self.max_bytes {
            return false;
        }

        if let Some(previous) = self.entries.remove(&key) {
            self.bytes = self.bytes.saturating_sub(previous.weight);
        }
        while self.entries.len() >= self.capacity
            || self.bytes.saturating_add(weight) > self.max_bytes
        {
            if !self.evict_lru() {
                break;
            }
        }
        if self.entries.len() >= self.capacity
            || self.bytes.saturating_add(weight) > self.max_bytes
        {
            return false;
        }

        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            key,
            Entry {
                image,
                weight,
                last_used: self.clock,
            },
        );
        self.bytes = self.bytes.saturating_add(weight);
        self.inserts = self.inserts.saturating_add(1);
        true
    }

    /// Drop every frame for `path` whose frame index is outside
    /// `center ± radius`. Entries marked [`UNWINDOWED_FRAME`], other media, and
    /// other width variants of the same media are left alone. Returns the
    /// number of frames removed.
    pub fn retain_window(&mut self, path: &Path, center: u32, radius: u32) -> usize {
        let low = center.saturating_sub(radius);
        let high = center.saturating_add(radius);
        let mut dropped = 0usize;
        let mut removed_bytes = 0usize;
        self.entries.retain(|key, entry| {
            let keep = key.path != path
                || key.frame_index == UNWINDOWED_FRAME
                || (key.frame_index >= low && key.frame_index <= high);
            if !keep {
                dropped += 1;
                removed_bytes = removed_bytes.saturating_add(entry.weight);
            }
            keep
        });
        self.bytes = self.bytes.saturating_sub(removed_bytes);
        self.window_drops = self.window_drops.saturating_add(dropped as u64);
        dropped
    }

    /// Remove every cached frame. Counters are preserved so diagnostics keep
    /// reporting lifetime hit/miss ratios.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.bytes = 0;
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            entries: self.entries.len(),
            bytes: self.bytes,
            capacity: self.capacity,
            max_bytes: self.max_bytes,
            hits: self.hits,
            misses: self.misses,
            inserts: self.inserts,
            evictions: self.evictions,
            window_drops: self.window_drops,
        }
    }

    fn evict_lru(&mut self) -> bool {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone());
        match oldest {
            Some(key) => {
                if let Some(entry) = self.entries.remove(&key) {
                    self.bytes = self.bytes.saturating_sub(entry.weight);
                }
                self.evictions = self.evictions.saturating_add(1);
                true
            }
            None => false,
        }
    }
}

static PREVIEW_CACHE: OnceLock<Mutex<PreviewFrameCache>> = OnceLock::new();

fn cache() -> &'static Mutex<PreviewFrameCache> {
    PREVIEW_CACHE.get_or_init(|| Mutex::new(PreviewFrameCache::from_env()))
}

fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .map(|value| value.clamp(min, max))
        .unwrap_or(default)
}

/// Convert a source timestamp to the frame number used in cache keys.
pub fn frame_index_for(source_time: f64, fps: f64) -> u32 {
    if !source_time.is_finite() || source_time <= 0.0 {
        return 0;
    }
    let fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
    (source_time * fps).round().clamp(0.0, u32::MAX as f64) as u32
}

fn media_offset_ms(media_offset: f64) -> i64 {
    if !media_offset.is_finite() || media_offset <= 0.0 {
        0
    } else {
        (media_offset * 1000.0).round().clamp(0.0, i64::MAX as f64) as i64
    }
}

/// Decode a preview video frame through the bounded cache.
///
/// `source_time` is the source timestamp (already mapped through the layer's
/// in-point and speed by the caller), `media_offset` is the layer in-point and
/// `fps` is the project frame rate. Returns `None` when no decoder can read the
/// frame, matching the compositor's existing "draw a placeholder" behaviour.
pub fn decode_preview_video_frame(
    path: &Path,
    source_time: f64,
    max_width: u32,
    media_offset: f64,
    fps: f64,
) -> Option<Arc<DecodedImage>> {
    let width = max_width.min(PREVIEW_WIDTH).max(1);
    let key = FrameKey {
        path: path.to_path_buf(),
        media_offset_ms: media_offset_ms(media_offset),
        width,
        frame_index: frame_index_for(source_time, fps),
    };

    if let Ok(mut guard) = cache().lock() {
        if let Some(frame) = guard.get(&key) {
            return Some(frame);
        }
    }

    let frame = openflow_media::decode_video_frame_uncached(path, source_time, width).ok()?;
    if let Ok(mut guard) = cache().lock() {
        guard.insert(key, frame.clone());
    }
    Some(frame)
}

/// Trim the cached frames of the given media to a playback window. Called by
/// the prefetch thread so frames far behind/ahead of the playhead do not pin
/// memory.
pub fn trim_windows(entries: &[(PathBuf, u32)], radius: u32) {
    if entries.is_empty() {
        return;
    }
    if let Ok(mut guard) = cache().lock() {
        for (path, center) in entries {
            guard.retain_window(path, *center, radius);
        }
    }
}

/// Clear every decoded preview frame. Called when the active project changes.
pub fn clear() {
    if let Ok(mut guard) = cache().lock() {
        guard.clear();
    }
}

pub fn global_stats() -> CacheStats {
    match cache().lock() {
        Ok(guard) => guard.stats(),
        Err(_) => CacheStats::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32) -> Arc<DecodedImage> {
        Arc::new(DecodedImage {
            width,
            height,
            rgba: vec![0u8; (width as usize) * (height as usize) * 4],
        })
    }

    fn key(frame: u32) -> FrameKey {
        FrameKey {
            path: PathBuf::from("clip.mp4"),
            media_offset_ms: 0,
            width: 640,
            frame_index: frame,
        }
    }

    #[test]
    fn hit_and_miss_metrics_track_lookups() {
        let mut cache = PreviewFrameCache::new(4, 1 << 20);
        assert!(cache.get(&key(1)).is_none());
        assert!(cache.insert(key(1), image(4, 4)));
        assert!(cache.get(&key(1)).is_some());
        let stats = cache.stats();
        assert_eq!(stats.hits, 1);
        assert_eq!(stats.misses, 1);
        assert_eq!(stats.inserts, 1);
    }

    #[test]
    fn evicts_least_recently_used_when_capacity_is_reached() {
        let mut cache = PreviewFrameCache::new(2, 1 << 20);
        assert!(cache.insert(key(1), image(2, 2)));
        assert!(cache.insert(key(2), image(2, 2)));
        assert!(cache.get(&key(1)).is_some());
        assert!(cache.insert(key(3), image(2, 2)));

        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key(1)).is_some(), "recently used entry survives");
        assert!(cache.get(&key(2)).is_none(), "oldest entry is evicted");
        assert!(cache.get(&key(3)).is_some());
    }

    #[test]
    fn evicts_by_byte_budget_as_well_as_entry_count() {
        // 8 KiB budget, each 32x32 frame is 4 KiB + 32 bytes.
        let mut cache = PreviewFrameCache::new(32, 8 * 1024);
        assert!(cache.insert(key(1), image(32, 32)));
        assert!(cache.insert(key(2), image(32, 32)));
        assert!(cache.bytes() <= 8 * 1024);
        assert_eq!(cache.len(), 1, "second insert must evict the first");

        // A frame larger than the whole budget is rejected outright.
        let mut tiny = PreviewFrameCache::new(8, 1024);
        assert!(!tiny.insert(key(1), image(64, 64)));
        assert!(tiny.is_empty());
    }

    #[test]
    fn window_trim_drops_only_matching_media_outside_the_radius() {
        let mut cache = PreviewFrameCache::new(32, 1 << 24);
        for frame in 0..10 {
            assert!(cache.insert(key(frame), image(2, 2)));
        }
        let mut other = key(0);
        other.path = PathBuf::from("other.mp4");
        assert!(cache.insert(other, image(2, 2)));
        let mut central = key(0);
        central.frame_index = UNWINDOWED_FRAME;
        assert!(cache.insert(central, image(2, 2)));

        let dropped = cache.retain_window(Path::new("clip.mp4"), 5, 2);
        assert_eq!(dropped, 7, "frames 0..=2 and 8..=9 are outside 3..=7");
        assert_eq!(cache.len(), 4);
        assert!(cache.get(&key(3)).is_some());
        assert!(cache.get(&key(7)).is_some());
        assert!(cache.get(&key(2)).is_none());
        assert!(cache.get(&other).is_some(), "other media is untouched");
        assert!(cache.get(&central).is_some(), "unwindowed entry survives");
    }

    #[test]
    fn repeated_inserts_never_exceed_bounds() {
        let mut cache = PreviewFrameCache::new(5, 64 * 1024);
        for frame in 0..500 {
            let _ = cache.insert(key(frame), image(32, 32));
            let stats = cache.stats();
            assert!(stats.entries <= 5);
            assert!(stats.bytes <= stats.max_bytes);
        }
    }

    #[test]
    fn reinserting_the_same_key_replaces_without_double_counting() {
        let mut cache = PreviewFrameCache::new(4, 1 << 20);
        assert!(cache.insert(key(1), image(4, 4)));
        let first = cache.bytes();
        assert!(cache.insert(key(1), image(4, 4)));
        assert_eq!(cache.bytes(), first);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.stats().inserts, 2);
    }

    #[test]
    fn frame_index_uses_fps_and_handles_bad_input() {
        assert_eq!(frame_index_for(1.0, 30.0), 30);
        assert_eq!(frame_index_for(0.5, 24.0), 12);
        assert_eq!(frame_index_for(-1.0, 30.0), 0);
        assert_eq!(frame_index_for(f64::NAN, 30.0), 0);
        assert_eq!(frame_index_for(1.0, 0.0), 30, "falls back to 30 fps");
    }

    #[test]
    fn zero_budget_disables_the_cache() {
        let mut cache = PreviewFrameCache::new(0, 0);
        assert!(!cache.insert(key(1), image(2, 2)));
        assert!(cache.is_empty());
    }
}
