//! Self-contained `.cube` 3D LUT support.
//!
//! The compositor grades RGBA8 frames on the CPU, so it only needs a small,
//! dependency-free reader for Adobe/Resolve `.cube` files plus a trilinear
//! sampler. [`parse_cube`] turns the text format into a [`Lut3d`], and
//! [`load_cached`] memoises parsed files by canonical path, modification time
//! and length so a grade that names a LUT can re-apply it every frame without
//! re-reading the file.
//!
//! `.cube` data lines are ordered red-fastest, then green, then blue, so entry
//! `(r, g, b)` lives at `r + g * n + b * n * n`. That ordering is the single
//! easiest thing to get wrong, and [`Lut3d::sample`] relies on it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;

/// Smallest accepted `LUT_3D_SIZE`. A 2x2x2 cube still interpolates.
const MIN_SIZE: usize = 2;
/// Largest accepted `LUT_3D_SIZE`. 64^3 entries is 786 KiB of RGB triples,
/// which is already generous for an RGBA8 clip pipeline.
const MAX_SIZE: usize = 64;
/// Maximum number of parsed LUTs kept alive by [`load_cached`].
const CACHE_CAPACITY: usize = 16;

/// A parsed 3D LUT.
///
/// `size` is the cube resolution (`n` in `LUT_3D_SIZE`); the data holds
/// exactly `size^3` RGB triples in red-fastest order.
#[derive(Debug, Clone)]
pub struct Lut3d {
    /// Cube resolution, `2..=64`.
    pub size: usize,
    /// Output triples in `.cube` order: `r + g * n + b * n * n`.
    data: Vec<[f32; 3]>,
    /// Input range mapped onto the cube's `0..1` coordinates, per channel.
    domain_min: [f32; 3],
    domain_max: [f32; 3],
}

impl Lut3d {
    /// Evaluate the LUT at `rgb` with trilinear interpolation.
    ///
    /// Inputs are normalised by the domain range and clamped to `0..=1`
    /// before interpolation, so out-of-range values are treated as the domain
    /// edges instead of wrapping or producing NaNs.
    pub fn sample(&self, rgb: [f32; 3]) -> [f32; 3] {
        let n = self.size;
        let n2 = n * n;
        let max = (n - 1) as f32;

        let mut lo = [0usize; 3];
        let mut hi = [0usize; 3];
        let mut frac = [0.0f32; 3];
        for channel in 0..3 {
            let t = normalize_channel(
                rgb[channel],
                self.domain_min[channel],
                self.domain_max[channel],
            );
            let pos = (t * max).clamp(0.0, max);
            let base = pos.floor();
            let i0 = (base as usize).min(n - 1);
            lo[channel] = i0;
            hi[channel] = (i0 + 1).min(n - 1);
            frac[channel] = (pos - base).clamp(0.0, 1.0);
        }

        // The eight corners of the cell containing the sample.
        let at = |r: usize, g: usize, b: usize| self.data[r + g * n + b * n2];
        let c000 = at(lo[0], lo[1], lo[2]);
        let c100 = at(hi[0], lo[1], lo[2]);
        let c010 = at(lo[0], hi[1], lo[2]);
        let c110 = at(hi[0], hi[1], lo[2]);
        let c001 = at(lo[0], lo[1], hi[2]);
        let c101 = at(hi[0], lo[1], hi[2]);
        let c011 = at(lo[0], hi[1], hi[2]);
        let c111 = at(hi[0], hi[1], hi[2]);

        let mut out = [0.0f32; 3];
        for channel in 0..3 {
            let x00 = lerp(c000[channel], c100[channel], frac[0]);
            let x10 = lerp(c010[channel], c110[channel], frac[0]);
            let x01 = lerp(c001[channel], c101[channel], frac[0]);
            let x11 = lerp(c011[channel], c111[channel], frac[0]);
            let y0 = lerp(x00, x10, frac[1]);
            let y1 = lerp(x01, x11, frac[1]);
            out[channel] = lerp(y0, y1, frac[2]);
        }
        out
    }
}

/// Parse the text of a `.cube` file.
///
/// Understands `LUT_3D_SIZE`, optional `DOMAIN_MIN` / `DOMAIN_MAX`, `TITLE`,
/// comments, blank lines and unknown metadata. `LUT_1D_SIZE` blocks are
/// ignored because this pipeline only grades with 3D LUTs. The returned LUT is
/// rejected unless it has exactly `size^3` finite entries.
pub fn parse_cube(input: &str) -> Result<Lut3d, String> {
    let mut size: Option<usize> = None;
    let mut domain_min = [0.0f32; 3];
    let mut domain_max = [1.0f32; 3];
    let mut data: Vec<[f32; 3]> = Vec::new();

    for (index, raw) in input.lines().enumerate() {
        let line_no = index + 1;
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        let mut tokens = line.split_whitespace();
        let keyword = tokens.next().unwrap_or_default();
        match keyword.to_ascii_uppercase().as_str() {
            "TITLE" => continue,
            "LUT_1D_SIZE" => continue,
            "LUT_3D_SIZE" => {
                let value = tokens
                    .next()
                    .ok_or_else(|| format!("line {line_no}: LUT_3D_SIZE is missing a value"))?;
                let parsed = parse_size(value, line_no)?;
                if let Some(existing) = size {
                    if existing != parsed {
                        return Err(format!(
                            "line {line_no}: conflicting LUT_3D_SIZE {parsed} (already {existing})"
                        ));
                    }
                }
                size = Some(parsed);
                continue;
            }
            "DOMAIN_MIN" => {
                domain_min = parse_triplet(&mut tokens, line_no, "DOMAIN_MIN")?;
                continue;
            }
            "DOMAIN_MAX" => {
                domain_max = parse_triplet(&mut tokens, line_no, "DOMAIN_MAX")?;
                continue;
            }
            _ => {}
        }

        // Data lines start with a number. Anything else is metadata we do not
        // model, which `.cube` files are allowed to contain.
        let Ok(red) = keyword.parse::<f32>() else {
            continue;
        };

        let mut values = [red, 0.0, 0.0];
        for slot in values.iter_mut().skip(1) {
            let token = tokens
                .next()
                .ok_or_else(|| format!("line {line_no}: expected 3 values, found fewer"))?;
            *slot = parse_f32(token, line_no, "LUT data")?;
        }
        if tokens.next().is_some() {
            return Err(format!(
                "line {line_no}: expected exactly 3 values per data line"
            ));
        }
        if let Some(extra) = values.iter().find(|value| !value.is_finite()) {
            return Err(format!("line {line_no}: non-finite LUT value {extra}"));
        }
        data.push(values);
    }

    let size = size.ok_or_else(|| "missing LUT_3D_SIZE".to_string())?;
    let expected = size * size * size;
    if data.len() != expected {
        return Err(format!(
            "expected {expected} entries for LUT_3D_SIZE {size}, found {}",
            data.len()
        ));
    }

    Ok(Lut3d {
        size,
        data,
        domain_min,
        domain_max,
    })
}

/// Cached identity of a LUT file. Including the modification time and length
/// means editing a LUT in place replaces the entry on the next call instead of
/// serving stale colours.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    modified: Option<SystemTime>,
    len: u64,
}

struct CachedLut {
    lut: Arc<Lut3d>,
    used: u64,
}

struct LutCache {
    entries: HashMap<CacheKey, CachedLut>,
    clock: u64,
}

impl LutCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            clock: 0,
        }
    }

    fn tick(&mut self) -> u64 {
        self.clock = self.clock.wrapping_add(1);
        self.clock
    }

    fn get(&mut self, key: &CacheKey) -> Option<Arc<Lut3d>> {
        let used = self.tick();
        let entry = self.entries.get_mut(key)?;
        entry.used = used;
        Some(entry.lut.clone())
    }

    fn insert(&mut self, key: CacheKey, lut: Arc<Lut3d>) {
        if self.entries.len() >= CACHE_CAPACITY && !self.entries.contains_key(&key) {
            self.evict_oldest();
        }
        let used = self.tick();
        self.entries.insert(key, CachedLut { lut, used });
    }

    fn evict_oldest(&mut self) {
        let oldest = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(key, _)| key.clone());
        if let Some(key) = oldest {
            self.entries.remove(&key);
        }
    }
}

static LUT_CACHE: OnceLock<Mutex<LutCache>> = OnceLock::new();

fn cache() -> &'static Mutex<LutCache> {
    LUT_CACHE.get_or_init(|| Mutex::new(LutCache::new()))
}

/// Load a `.cube` file through a bounded, mtime-aware cache.
///
/// Returns `None` when the file cannot be read or does not parse; callers
/// treat that as "no grade" rather than an error so a broken LUT reference in
/// a project cannot stop playback.
pub fn load_cached(path: &str) -> Option<Arc<Lut3d>> {
    let requested = Path::new(path);
    let canonical = std::fs::canonicalize(requested).unwrap_or_else(|_| requested.to_path_buf());
    let metadata = std::fs::metadata(&canonical).ok()?;
    let key = CacheKey {
        path: canonical,
        modified: metadata.modified().ok(),
        len: metadata.len(),
    };

    if let Ok(mut guard) = cache().lock() {
        if let Some(lut) = guard.get(&key) {
            return Some(lut);
        }
    }

    let text = std::fs::read_to_string(&key.path).ok()?;
    let lut = Arc::new(parse_cube(&text).ok()?);
    if let Ok(mut guard) = cache().lock() {
        guard.insert(key, lut.clone());
    }
    Some(lut)
}

/// Apply `lut` to an RGBA8 buffer in place.
///
/// `amount` blends the graded colour with the original (`0.0` leaves the
/// buffer untouched, `1.0` is the full LUT). Alpha bytes are never modified.
/// A trailing partial pixel is left alone.
pub fn apply_rgba(buf: &mut [u8], amount: f32, lut: &Lut3d) {
    let amount = if amount.is_finite() {
        amount.clamp(0.0, 1.0)
    } else {
        0.0
    };
    if amount <= 0.0 {
        return;
    }

    for pixel in buf.chunks_exact_mut(4) {
        let src = [
            pixel[0] as f32 / 255.0,
            pixel[1] as f32 / 255.0,
            pixel[2] as f32 / 255.0,
        ];
        let graded = lut.sample(src);
        for channel in 0..3 {
            let blended = src[channel] + (graded[channel] - src[channel]) * amount;
            pixel[channel] = (blended * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// Map one channel from domain space onto `0..=1`, clamped and NaN-safe.
fn normalize_channel(value: f32, min: f32, max: f32) -> f32 {
    if !value.is_finite() {
        return 0.0;
    }
    let span = max - min;
    if !span.is_finite() || span <= 0.0 {
        return 0.0;
    }
    ((value - min) / span).clamp(0.0, 1.0)
}

fn parse_size(token: &str, line_no: usize) -> Result<usize, String> {
    let size = token
        .parse::<usize>()
        .map_err(|_| format!("line {line_no}: LUT_3D_SIZE must be an integer, got {token:?}"))?;
    if !(MIN_SIZE..=MAX_SIZE).contains(&size) {
        return Err(format!(
            "line {line_no}: LUT_3D_SIZE must be between {MIN_SIZE} and {MAX_SIZE}, got {size}"
        ));
    }
    Ok(size)
}

fn parse_f32(token: &str, line_no: usize, what: &str) -> Result<f32, String> {
    let value = token
        .parse::<f32>()
        .map_err(|_| format!("line {line_no}: {what} value {token:?} is not a number"))?;
    if !value.is_finite() {
        return Err(format!(
            "line {line_no}: {what} value {token:?} is not finite"
        ));
    }
    Ok(value)
}

fn parse_triplet<'a>(
    tokens: &mut impl Iterator<Item = &'a str>,
    line_no: usize,
    directive: &str,
) -> Result<[f32; 3], String> {
    let mut values = [0.0f32; 3];
    for slot in values.iter_mut() {
        let token = tokens
            .next()
            .ok_or_else(|| format!("line {line_no}: {directive} needs 3 values"))?;
        *slot = parse_f32(token, line_no, directive)?;
    }
    if tokens.next().is_some() {
        return Err(format!(
            "line {line_no}: {directive} needs exactly 3 values"
        ));
    }
    Ok(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build an `n^3` identity cube: output equals input at every node.
    fn identity_cube(n: usize) -> String {
        let scale = (n - 1) as f32;
        let mut text = format!("# generated\nTITLE \"identity {n}\"\nLUT_3D_SIZE {n}\n");
        for blue in 0..n {
            for green in 0..n {
                for red in 0..n {
                    text.push_str(&format!(
                        "{:.6} {:.6} {:.6}\n",
                        red as f32 / scale,
                        green as f32 / scale,
                        blue as f32 / scale
                    ));
                }
            }
        }
        text
    }

    fn assert_close(actual: [f32; 3], expected: [f32; 3]) {
        for channel in 0..3 {
            assert!(
                (actual[channel] - expected[channel]).abs() <= 1e-5,
                "channel {channel}: expected {}, got {}",
                expected[channel],
                actual[channel]
            );
        }
    }

    #[test]
    fn parses_identity_cube() {
        let lut = parse_cube(&identity_cube(2)).expect("identity cube should parse");
        assert_eq!(lut.size, 2);
        assert_eq!(lut.data.len(), 8);
        assert_close(lut.sample([0.0, 0.0, 0.0]), [0.0, 0.0, 0.0]);
        assert_close(lut.sample([1.0, 1.0, 1.0]), [1.0, 1.0, 1.0]);
        assert_close(lut.sample([0.25, 0.5, 0.75]), [0.25, 0.5, 0.75]);
    }

    #[test]
    fn rejects_malformed_size_and_data() {
        let too_small = parse_cube("LUT_3D_SIZE 1\n").unwrap_err();
        assert!(too_small.contains("between 2 and 64"), "{too_small}");

        let too_large = parse_cube("LUT_3D_SIZE 65\n").unwrap_err();
        assert!(too_large.contains("between 2 and 64"), "{too_large}");

        let missing = parse_cube("0 0 0\n").unwrap_err();
        assert!(missing.contains("LUT_3D_SIZE"), "{missing}");

        let short = parse_cube("LUT_3D_SIZE 2\n0 0 0\n0 0 1\n").unwrap_err();
        assert!(short.contains("expected 8 entries"), "{short}");

        let nan = parse_cube("LUT_3D_SIZE 2\nNaN 0 0\n").unwrap_err();
        assert!(nan.contains("finite"), "{nan}");

        let domain = parse_cube("LUT_3D_SIZE 2\nDOMAIN_MAX 1 1\n").unwrap_err();
        assert!(domain.contains("DOMAIN_MAX"), "{domain}");
    }

    #[test]
    fn trilinear_midpoint_averages_corners() {
        // Red is 1 only in the white corner of a 2x2x2 cube, so the midpoint
        // must land on 1/8 through trilinear interpolation.
        let mut text = String::from("LUT_3D_SIZE 2\n");
        for index in 0..8 {
            let value = if index == 7 { 1.0 } else { 0.0 };
            text.push_str(&format!("{value} 0 0\n"));
        }
        let lut = parse_cube(&text).expect("single-corner cube should parse");
        assert_close(lut.sample([0.5, 0.5, 0.5]), [0.125, 0.0, 0.0]);
        assert_close(lut.sample([0.5, 0.0, 0.0]), [0.0, 0.0, 0.0]);
        assert_close(lut.sample([1.0, 1.0, 1.0]), [1.0, 0.0, 0.0]);
    }

    #[test]
    fn amount_zero_leaves_bytes_unchanged() {
        let lut =
            parse_cube("LUT_3D_SIZE 2\n1 0 0\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n0 0 0\n")
                .expect("cube should parse");
        let original = [10u8, 20, 30, 40, 200, 100, 50, 255, 1, 2, 3, 0];
        let mut buffer = original;
        apply_rgba(&mut buffer, 0.0, &lut);
        assert_eq!(buffer, original);
    }

    #[test]
    fn data_is_red_fastest_then_green_then_blue() {
        // Encode the file position in red so sampling each unit corner proves
        // the index is r + g*n + b*n*n.
        let mut text = String::from("LUT_3D_SIZE 2\n");
        for index in 0..8 {
            text.push_str(&format!("{} 0 0\n", index as f32 / 8.0));
        }
        let lut = parse_cube(&text).expect("ordering cube should parse");
        assert_close(lut.sample([0.0, 0.0, 0.0]), [0.0, 0.0, 0.0]);
        assert_close(lut.sample([1.0, 0.0, 0.0]), [0.125, 0.0, 0.0]);
        assert_close(lut.sample([0.0, 1.0, 0.0]), [0.25, 0.0, 0.0]);
        assert_close(lut.sample([0.0, 0.0, 1.0]), [0.5, 0.0, 0.0]);
    }

    #[test]
    fn domain_range_is_normalised_before_sampling() {
        // With a -1..1 domain, input 0.0 maps to the cube's centre, so a cube
        // whose red channel is the red node index grades 0.0 to 0.5.
        let mut text = String::from("LUT_3D_SIZE 2\nDOMAIN_MIN -1 -1 -1\nDOMAIN_MAX 1 1 1\n");
        for _blue in 0..2 {
            for _green in 0..2 {
                text.push_str("0 0 0\n");
                text.push_str("1 0 0\n");
            }
        }
        let lut = parse_cube(&text).expect("domain cube should parse");
        assert_close(lut.sample([0.0, 0.0, 0.0]), [0.5, 0.0, 0.0]);
        assert_close(lut.sample([-1.0, 0.0, 0.0]), [0.0, 0.0, 0.0]);
        // Out-of-domain input clamps to the nearest node.
        assert_close(lut.sample([-4.0, 0.0, 0.0]), [0.0, 0.0, 0.0]);
        assert_close(lut.sample([4.0, 0.0, 0.0]), [1.0, 0.0, 0.0]);
    }
}
