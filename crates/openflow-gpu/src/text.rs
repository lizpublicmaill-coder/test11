//! Real text rasterization for `Text` layers.
//!
//! The compositor historically drew three placeholder bars for every text
//! layer. This module gives it real glyphs: it discovers a system font,
//! lays out multi-line text, and rasterizes a straight-alpha RGBA block that
//! the compositor blends like any other RGBA image.
//!
//! Styling is baked into the rasterized block so preview and export share the
//! exact same pixels:
//!   * multi-line layout with an optional line-height multiplier
//!   * left / centre / right alignment within the layer box
//!   * synthetic bold (horizontal smearing) and italic (shear)
//!   * fill, outline, and a blurred drop shadow
//!
//! Font discovery order:
//!   1. `OPENFLOW_FONT` environment variable (path to a .ttf/.otf)
//!   2. The requested family, when it can be mapped to a system font
//!   3. `<exe dir>/resources/Inter.ttf` (if a future bundle ships one)
//!   4. Common Windows system fonts (Segoe UI, Arial, Tahoma, Verdana)
//!   5. DejaVu / Liberation fonts (Linux dev machines)
//!
//! When no font can be loaded the compositor falls back to the old
//! placeholder rendering, so text layers never break the preview.

use crate::text_wrap::wrap_paragraphs;
use ab_glyph::{point, Font, FontRef, PxScale, ScaleFont};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const SQRT_2: f32 = std::f32::consts::SQRT_2;

/// Horizontal alignment of a text block inside its layer box.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

impl TextAlign {
    /// Parse a stored alignment string. Unknown values keep the legacy
    /// centred layout.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|value| value.trim().to_ascii_lowercase()).as_deref() {
            Some("left") => TextAlign::Left,
            Some("right") => TextAlign::Right,
            _ => TextAlign::Center,
        }
    }

    fn key(self) -> u8 {
        match self {
            TextAlign::Left => 0,
            TextAlign::Center => 1,
            TextAlign::Right => 2,
        }
    }
}

/// A fully rendered text block as straight-alpha RGBA.
pub struct TextImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// Width of the aligned text block (before padding), in mask pixels.
    /// The compositor uses this to position left/right aligned text.
    pub block_width: f32,
    /// Transparent padding baked around the block, in mask pixels.
    pub pad: u32,
}

/// Everything needed to rasterize one text block.
pub struct TextOptions<'a> {
    pub text: &'a str,
    pub family: Option<&'a str>,
    /// Font size in mask pixels.
    pub px: f32,
    pub align: TextAlign,
    /// `None` keeps the font's natural line spacing so projects written before
    /// the line-height field existed render unchanged.
    pub line_height: Option<f64>,
    /// Extra advance between glyphs in mask pixels.
    pub letter_spacing: f32,
    /// Wrap long lines to `box_width` instead of letting them run off frame.
    pub wrap: bool,
    pub bold: bool,
    pub italic: bool,
    /// Layer box width in mask pixels, used for left/right alignment and wrapping.
    pub box_width: f32,
    pub fill: (u8, u8, u8),
    /// Outline colour and radius in mask pixels.
    pub stroke: Option<((u8, u8, u8), f32)>,
    /// Shadow colour, blur radius, and x/y offset in mask pixels.
    pub shadow: Option<((u8, u8, u8), f32, f32, f32)>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct CacheKey {
    text: String,
    px: u32,
    family: String,
    align: u8,
    /// 0 means "natural line spacing".
    line_height_milli: u32,
    /// Tracking in hundredths of a mask pixel; 0 means natural advance.
    letter_spacing_hundredths: i32,
    wrap: bool,
    bold: bool,
    italic: bool,
    box_width: u32,
    fill: [u8; 3],
    stroke: Option<([u8; 3], u32)>,
    shadow: Option<([u8; 3], u32, i32, i32)>,
}

struct Params {
    px: f32,
    line_height: Option<f32>,
    letter_spacing: f32,
    wrap: bool,
    bold: bool,
    italic: bool,
    box_width: f32,
    align: TextAlign,
    fill: [u8; 3],
    stroke: Option<([u8; 3], f32)>,
    shadow: Option<([u8; 3], f32, i32, i32)>,
}

/// Rasterize `opts` into a reusable RGBA block.
///
/// Results are cached by every parameter that affects the output, so the
/// preview can call this once per frame without re-rasterizing unchanged text.
pub fn render_text(opts: &TextOptions) -> Option<Arc<TextImage>> {
    if opts.text.trim().is_empty() {
        return None;
    }
    let px = opts.px.clamp(4.0, 512.0);
    // Quantise continuous parameters so the cache key matches the values
    // used to rasterize.
    let line_height = opts.line_height.map(|value| {
        let clamped = value.clamp(0.5, 4.0);
        ((clamped * 1000.0).round() / 1000.0) as f32
    });
    let box_width = (opts.box_width.max(0.0) * 10.0).round() / 10.0;
    // Tracking is clamped to a sane band and quantised so the cache key is
    // stable across float noise from the layer transform.
    let letter_spacing =
        ((opts.letter_spacing.clamp(-64.0, 256.0) * 100.0).round() / 100.0).max(-64.0);
    let stroke = opts
        .stroke
        .map(|(color, radius)| ([color.0, color.1, color.2], (radius * 4.0).round() / 4.0))
        .filter(|(_, radius)| *radius > 0.0);
    let shadow = opts
        .shadow
        .map(|(color, blur, dx, dy)| {
            (
                [color.0, color.1, color.2],
                blur.round().max(0.0),
                dx.round() as i32,
                dy.round() as i32,
            )
        })
        .filter(|(_, blur, dx, dy)| *blur > 0.0 || *dx != 0 || *dy != 0);

    let params = Params {
        px,
        line_height,
        letter_spacing,
        wrap: opts.wrap,
        bold: opts.bold,
        italic: opts.italic,
        box_width,
        align: opts.align,
        fill: [opts.fill.0, opts.fill.1, opts.fill.2],
        stroke,
        shadow,
    };

    let key = CacheKey {
        text: opts.text.to_string(),
        px: px.round().max(1.0) as u32,
        family: opts
            .family
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase(),
        align: params.align.key(),
        line_height_milli: line_height
            .map(|value| (value * 1000.0).round() as u32)
            .unwrap_or(0),
        letter_spacing_hundredths: (params.letter_spacing * 100.0).round() as i32,
        wrap: params.wrap,
        bold: params.bold,
        italic: params.italic,
        box_width: (params.box_width * 10.0).round() as u32,
        fill: params.fill,
        stroke: params
            .stroke
            .map(|(color, radius)| (color, (radius * 4.0).round() as u32)),
        shadow: params
            .shadow
            .map(|(color, blur, dx, dy)| (color, blur.round().max(0.0) as u32, dx, dy)),
    };

    if let Ok(map) = cache().lock() {
        if let Some(hit) = map.get(&key) {
            return Some(hit.clone());
        }
    }

    let image = Arc::new(build_image(opts.text, opts.family, &params)?);
    if let Ok(mut map) = cache().lock() {
        if map.len() >= 16 {
            map.clear();
        }
        map.insert(key, image.clone());
    }
    Some(image)
}

fn cache() -> &'static Mutex<HashMap<CacheKey, Arc<TextImage>>> {
    static CACHE: OnceLock<Mutex<HashMap<CacheKey, Arc<TextImage>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn build_image(text: &str, family: Option<&str>, params: &Params) -> Option<TextImage> {
    let bytes = font_bytes_for(family)?;
    let font = FontRef::try_from_slice(bytes).ok()?;
    let px_scale = PxScale::from(params.px);
    let scaled = font.as_scaled(px_scale);

    let ascent = scaled.ascent();
    let descent = scaled.descent();
    let line_gap = scaled.line_gap();
    let natural_line = (ascent - descent + line_gap).max(params.px * 1.15);

    let spacing = params.letter_spacing;
    let measure = |line: &str| -> f32 {
        let mut width = 0.0_f32;
        let mut prev: Option<ab_glyph::GlyphId> = None;
        for ch in line.chars() {
            let id = font.glyph_id(ch);
            if let Some(previous) = prev {
                width += scaled.kern(previous, id);
            }
            width += scaled.h_advance(id) + spacing;
            prev = Some(id);
        }
        width
    };
    // Wrapping is opt-in: without it a long title keeps its historical
    // single-line layout, so existing projects rasterize byte-for-byte.
    let lines: Vec<String> = if params.wrap && params.box_width > 0.0 {
        wrap_paragraphs(text, params.box_width, &measure)
    } else {
        text.split('\n')
            .map(|line| line.trim_end_matches('\r').to_string())
            .collect()
    };
    let widths: Vec<f32> = lines.iter().map(|line| measure(line.as_str())).collect();
    let max_width = widths.iter().cloned().fold(0.0_f32, f32::max);
    if max_width <= 0.0 {
        return None;
    }

    let shear = if params.italic { 0.2 } else { 0.0 };
    let bold_shift = if params.bold {
        (params.px * 0.035).clamp(0.75, 2.5)
    } else {
        0.0
    };
    let stroke_radius = params.stroke.map(|(_, radius)| radius).unwrap_or(0.0);
    let shadow_extra = params
        .shadow
        .map(|(_, blur, dx, dy)| blur + (dx.abs().max(dy.abs())) as f32)
        .unwrap_or(0.0);

    // Padding covers the glyph overhang, the outline, the blurred shadow, and
    // the italic shear so nothing is clipped.
    let mut pad = (params.px * 0.15).ceil().max(2.0);
    pad += stroke_radius.max(shadow_extra);
    pad += bold_shift;
    if params.italic {
        pad += shear * params.px;
    }
    pad = pad.ceil();

    let advance = match params.line_height {
        Some(multiplier) => (params.px * multiplier).max(1.0),
        None => natural_line,
    };
    // Left/right alignment uses the layer box; centre keeps the historical
    // "fit the glyphs" width so old projects render identically.
    let block_width = match params.align {
        TextAlign::Center => max_width,
        TextAlign::Left | TextAlign::Right => max_width.max(params.box_width),
    };

    let width = ((block_width + pad * 2.0).ceil() as u32).max(1);
    let height_lines = if params.line_height.is_some() {
        advance * lines.len() as f32
    } else {
        natural_line * lines.len() as f32
    };
    let height = ((height_lines + pad * 2.0).ceil() as u32).max(1);
    // Guard against absurd allocations (e.g. a huge single line at 512 px).
    if width as u64 * height as u64 > 12_000_000 {
        return None;
    }

    let mut coverage = vec![0u8; width as usize * height as usize];
    for (line_index, line) in lines.iter().enumerate() {
        let baseline = pad + ascent + line_index as f32 * advance;
        let line_width = widths[line_index];
        let pen_start = match params.align {
            TextAlign::Left => pad,
            TextAlign::Center => pad + (block_width - line_width) * 0.5,
            TextAlign::Right => pad + block_width - line_width,
        };
        let mut pen_x = pen_start;
        let mut prev: Option<ab_glyph::GlyphId> = None;
        for ch in line.chars() {
            let id = font.glyph_id(ch);
            if let Some(previous) = prev {
                pen_x += scaled.kern(previous, id);
            }
            prev = Some(id);

            if ch != ' ' {
                let glyph = id.with_scale_and_position(px_scale, point(pen_x, baseline));
                if let Some(outlined) = font.outline_glyph(glyph) {
                    let bounds = outlined.px_bounds();
                    outlined.draw(|gx, gy, cov| {
                        let value = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
                        if value == 0 {
                            return;
                        }
                        // Preserve the original integer placement when the
                        // glyph is neither sheared nor bolded.
                        let base_x = if shear > 0.0 {
                            let y = bounds.min.y + gy as f32;
                            (bounds.min.x + gx as f32 + shear * (baseline - y)).round() as i64
                        } else {
                            bounds.min.x as i64 + gx as i64
                        };
                        let y = bounds.min.y as i64 + gy as i64;
                        let copies = if bold_shift > 0.0 { 2 } else { 1 };
                        for copy in 0..copies {
                            let x = base_x + (bold_shift * copy as f32).round() as i64;
                            if x < 0 || y < 0 || x >= width as i64 || y >= height as i64 {
                                continue;
                            }
                            let index = y as usize * width as usize + x as usize;
                            if value > coverage[index] {
                                coverage[index] = value;
                            }
                        }
                    });
                }
            }
            pen_x += scaled.h_advance(id) + spacing;
        }
    }

    let pixel_count = width as usize * height as usize;
    // Without outline or shadow the output is exactly the old tinted mask,
    // byte for byte, which keeps pre-styling projects pixel-identical.
    if params.stroke.is_none() && params.shadow.is_none() {
        let mut rgba = Vec::with_capacity(pixel_count * 4);
        for &cov in &coverage {
            rgba.push(params.fill[0]);
            rgba.push(params.fill[1]);
            rgba.push(params.fill[2]);
            rgba.push(cov);
        }
        return Some(TextImage {
            width,
            height,
            rgba,
            block_width,
            pad: pad as u32,
        });
    }

    let w = width as usize;
    let h = height as usize;
    let mut rgba = vec![0u8; pixel_count * 4];
    if let Some((color, blur, dx, dy)) = params.shadow {
        let silhouette = if blur > 0.0 {
            blur_coverage(&coverage, w, h, blur)
        } else {
            coverage.clone()
        };
        paint(&mut rgba, w, h, &silhouette, color, dx, dy);
    }
    if let Some((color, radius)) = params.stroke {
        let expanded = expand_coverage(&coverage, w, h, radius);
        paint(&mut rgba, w, h, &expanded, color, 0, 0);
    }
    paint(&mut rgba, w, h, &coverage, params.fill, 0, 0);

    Some(TextImage {
        width,
        height,
        rgba,
        block_width,
        pad: pad as u32,
    })
}

// ─────────────────────────────────────────────────────────────────────────────
// Font discovery
// ─────────────────────────────────────────────────────────────────────────────

fn font_cache() -> &'static Mutex<HashMap<String, Option<&'static [u8]>>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<&'static [u8]>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Loaded font bytes, leaked once per family for the lifetime of the process.
fn font_bytes_for(family: Option<&str>) -> Option<&'static [u8]> {
    let key = family.unwrap_or("").trim().to_ascii_lowercase();
    if let Ok(map) = font_cache().lock() {
        if let Some(entry) = map.get(&key) {
            return *entry;
        }
    }

    let loaded: Option<&'static [u8]> = resolve_font_path(family).and_then(|path| {
        std::fs::read(&path).ok().map(|bytes| {
            let leaked: &'static [u8] = Box::leak(bytes.into_boxed_slice());
            leaked
        })
    });

    if let Ok(mut map) = font_cache().lock() {
        map.insert(key, loaded);
    }
    loaded
}

fn resolve_font_path(family: Option<&str>) -> Option<PathBuf> {
    if let Ok(custom) = std::env::var("OPENFLOW_FONT") {
        let path = PathBuf::from(custom);
        if path.exists() {
            return Some(path);
        }
    }

    // Prefer the explicitly requested family when we can map it.
    if let Some(family) = family {
        if let Some(names) = family_files(family) {
            for name in names {
                if let Some(path) = find_font(name) {
                    return Some(path);
                }
            }
        }
    }

    if let Some(path) = bundled_font() {
        return Some(path);
    }

    for name in ["segoeui.ttf", "arial.ttf", "tahoma.ttf", "verdana.ttf"] {
        if let Some(path) = find_font(name) {
            return Some(path);
        }
    }

    let linux = [
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
    ];
    linux
        .into_iter()
        .map(PathBuf::from)
        .find(|path| path.exists())
}

fn bundled_font() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    [
        dir.join("resources").join("Inter.ttf"),
        dir.join("Inter.ttf"),
    ]
    .into_iter()
    .find(|path| path.exists())
}

const SEGOE_FILES: &[&str] = &["segoeui.ttf", "DejaVuSans.ttf"];
const ARIAL_FILES: &[&str] = &[
    "arial.ttf",
    "LiberationSans-Regular.ttf",
    "DejaVuSans.ttf",
];
const GEORGIA_FILES: &[&str] = &[
    "georgia.ttf",
    "DejaVuSerif.ttf",
    "LiberationSerif-Regular.ttf",
];
const VERDANA_FILES: &[&str] = &["verdana.ttf", "DejaVuSans.ttf"];
const TIMES_FILES: &[&str] = &[
    "times.ttf",
    "LiberationSerif-Regular.ttf",
    "DejaVuSerif.ttf",
];
const COURIER_FILES: &[&str] = &[
    "cour.ttf",
    "LiberationMono-Regular.ttf",
    "DejaVuSansMono.ttf",
];
const CONSOLAS_FILES: &[&str] = &["consola.ttf", "DejaVuSansMono.ttf"];
const IMPACT_FILES: &[&str] = &["impact.ttf", "DejaVuSans-Bold.ttf"];

fn family_files(family: &str) -> Option<&'static [&'static str]> {
    match family.trim().to_ascii_lowercase().as_str() {
        "segoe ui" | "segoe" => Some(SEGOE_FILES),
        "arial" => Some(ARIAL_FILES),
        "georgia" => Some(GEORGIA_FILES),
        "verdana" => Some(VERDANA_FILES),
        "times new roman" | "times" => Some(TIMES_FILES),
        "courier new" | "courier" => Some(COURIER_FILES),
        "consolas" => Some(CONSOLAS_FILES),
        "impact" => Some(IMPACT_FILES),
        _ => None,
    }
}

fn find_font(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(windir) = std::env::var("WINDIR") {
        dirs.push(PathBuf::from(windir).join("Fonts"));
    }
    dirs.push(PathBuf::from(r"C:\Windows\Fonts"));
    for dir in [
        "/usr/share/fonts/truetype",
        "/usr/share/fonts/truetype/dejavu",
        "/usr/share/fonts/truetype/liberation",
        "/usr/share/fonts/truetype/liberation2",
        "/usr/share/fonts/TTF",
        "/Library/Fonts",
        "/System/Library/Fonts",
        "/System/Library/Fonts/Supplemental",
    ] {
        dirs.push(PathBuf::from(dir));
    }
    dirs.into_iter()
        .map(|dir| dir.join(name))
        .find(|path| path.exists())
}

// ─────────────────────────────────────────────────────────────────────────────
// Coverage post-processing
// ─────────────────────────────────────────────────────────────────────────────

/// Expand a coverage mask by `radius` pixels using a chamfer distance
/// transform. The result includes the original glyphs, so it can be painted
/// underneath the fill as an outline.
fn expand_coverage(src: &[u8], w: usize, h: usize, radius: f32) -> Vec<u8> {
    if radius <= 0.0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let len = w * h;
    let mut dist = vec![f32::INFINITY; len];
    for (index, &value) in src.iter().enumerate() {
        if value >= 128 {
            dist[index] = 0.0;
        }
    }

    // Forward chamfer pass.
    for y in 0..h {
        for x in 0..w {
            let index = y * w + x;
            let mut d = dist[index];
            if x > 0 {
                d = d.min(dist[index - 1] + 1.0);
            }
            if y > 0 {
                d = d.min(dist[index - w] + 1.0);
                if x > 0 {
                    d = d.min(dist[index - w - 1] + SQRT_2);
                }
                if x + 1 < w {
                    d = d.min(dist[index - w + 1] + SQRT_2);
                }
            }
            dist[index] = d;
        }
    }

    // Backward chamfer pass.
    for y in (0..h).rev() {
        for x in (0..w).rev() {
            let index = y * w + x;
            let mut d = dist[index];
            if x + 1 < w {
                d = d.min(dist[index + 1] + 1.0);
            }
            if y + 1 < h {
                d = d.min(dist[index + w] + 1.0);
                if x > 0 {
                    d = d.min(dist[index + w - 1] + SQRT_2);
                }
                if x + 1 < w {
                    d = d.min(dist[index + w + 1] + SQRT_2);
                }
            }
            dist[index] = d;
        }
    }

    let mut out = vec![0u8; len];
    for index in 0..len {
        let coverage = ((radius + 0.5 - dist[index]).clamp(0.0, 1.0) * 255.0).round() as u8;
        out[index] = coverage.max(src[index]);
    }
    out
}

/// Cheap Gaussian approximation: one separable box blur pass. Used for the
/// drop shadow, where a soft silhouette is enough.
fn blur_coverage(src: &[u8], w: usize, h: usize, radius: f32) -> Vec<u8> {
    let radius = radius.round().max(0.0) as usize;
    if radius == 0 || w == 0 || h == 0 {
        return src.to_vec();
    }
    let horizontal = box_blur_horizontal(src, w, h, radius);
    box_blur_vertical(&horizontal, w, h, radius)
}

fn box_blur_horizontal(src: &[u8], w: usize, h: usize, radius: usize) -> Vec<u8> {
    let mut out = vec![0u8; src.len()];
    let mut prefix = vec![0u32; w + 1];
    for y in 0..h {
        let row = y * w;
        prefix[0] = 0;
        for x in 0..w {
            prefix[x + 1] = prefix[x] + src[row + x] as u32;
        }
        for x in 0..w {
            let start = x.saturating_sub(radius);
            let end = (x + radius + 1).min(w);
            let sum = prefix[end] - prefix[start];
            out[row + x] = (sum / (end - start) as u32) as u8;
        }
    }
    out
}

fn box_blur_vertical(src: &[u8], w: usize, h: usize, radius: usize) -> Vec<u8> {
    let mut out = vec![0u8; src.len()];
    let mut prefix = vec![0u32; h + 1];
    for x in 0..w {
        prefix[0] = 0;
        for y in 0..h {
            prefix[y + 1] = prefix[y] + src[y * w + x] as u32;
        }
        for y in 0..h {
            let start = y.saturating_sub(radius);
            let end = (y + radius + 1).min(h);
            let sum = prefix[end] - prefix[start];
            out[y * w + x] = (sum / (end - start) as u32) as u8;
        }
    }
    out
}

/// Source-over a tinted coverage mask onto a straight-alpha RGBA canvas.
fn paint(
    canvas: &mut [u8],
    w: usize,
    h: usize,
    coverage: &[u8],
    color: [u8; 3],
    dx: i32,
    dy: i32,
) {
    for y in 0..h {
        let target_y = y as i32 + dy;
        if target_y < 0 || target_y >= h as i32 {
            continue;
        }
        let src_row = y * w;
        let dst_row = target_y as usize * w;
        for x in 0..w {
            let alpha = coverage[src_row + x];
            if alpha == 0 {
                continue;
            }
            let target_x = x as i32 + dx;
            if target_x < 0 || target_x >= w as i32 {
                continue;
            }
            let offset = (dst_row + target_x as usize) * 4;
            blend_over(canvas, offset, color, alpha);
        }
    }
}

fn blend_over(dst: &mut [u8], offset: usize, color: [u8; 3], alpha: u8) {
    if alpha == 0 {
        return;
    }
    let src_alpha = alpha as f32 / 255.0;
    let dst_alpha = dst[offset + 3] as f32 / 255.0;
    let out_alpha = src_alpha + dst_alpha * (1.0 - src_alpha);
    if out_alpha <= 0.0 {
        return;
    }
    for channel in 0..3 {
        let src = color[channel] as f32 / 255.0;
        let dst_value = dst[offset + channel] as f32 / 255.0;
        let value = (src * src_alpha + dst_value * dst_alpha * (1.0 - src_alpha)) / out_alpha;
        dst[offset + channel] = (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    dst[offset + 3] = (out_alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
}
