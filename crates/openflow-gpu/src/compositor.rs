use anyhow::Result;
use openflow_core::animation::{ease, evaluate_keyframe};
use openflow_core::{
    cross_dissolve_coverage, dissolve_partner, ActiveEffect, BlendMode, Layer, LayerType, Point,
    Precomp, Project, TransitionEdge, TransitionSpec, MAX_PRECOMP_DEPTH,
};
use std::io::Write;
use std::path::{Path, PathBuf};
use uuid::Uuid;

use crate::preview_cache;

// ─────────────────────────────────────────────────────────────────────────────
// Frame entry point
// ─────────────────────────────────────────────────────────────────────────────

/// A composited RGBA8 frame at preview or export resolution.
pub struct RenderedFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Render a single frame at `time_seconds` and return a base64 PNG data URL.
///
/// The frame buffer is RGBA8. Layers are drawn back-to-front, then project
/// effects are applied as full-frame passes, then the result is PNG-encoded.
pub fn render_frame(project: &Project, time_seconds: f64) -> Result<String> {
    render_frame_scaled(project, time_seconds, None)
}

/// Render a frame, optionally downscaling so its width does not exceed
/// `max_width` pixels. The viewer uses a smaller preview to keep playback
/// responsive; exports can pass `None` for full composition resolution.
pub fn render_frame_scaled(
    project: &Project,
    time_seconds: f64,
    max_width: Option<u32>,
) -> Result<String> {
    // Preview footage is decoded at 640 px wide and reused from the frame
    // cache. Export callers ask for a larger media width instead.
    let frame = render_frame_rgba(project, time_seconds, max_width, 640)?;
    // Drop cached frames that have fallen outside the playback window so a
    // long scrub cannot pin memory on stale frames. Cheap: one pass over the
    // active video layers and a guarded lock inside `trim_windows`.
    trim_preview_window(project, &project.layers, time_seconds);
    let png = encode_png(&frame.rgba, frame.width, frame.height)?;
    Ok(format!("data:image/png;base64,{}", base64_encode(&png)))
}

/// Frames of slack kept either side of the playhead in the preview cache.
const PREVIEW_TRIM_RADIUS: u32 = 24;

/// Trim the bounded preview cache to the video layers under the playhead.
///
/// Called after each preview render so stale frames far from the current
/// position are dropped instead of lingering until LRU eviction. `layers` and
/// `time_seconds` are the composition that was rendered and its local time, so
/// previewing a pre-comp trims the pre-comp's layers. The trim is a no-op when
/// the cache has not been initialised yet or its lock is poisoned
/// (`trim_windows` guards both), so it can never fail a render.
fn trim_preview_window(project: &Project, layers: &[Layer], time_seconds: f64) {
    let fps = project.composition.fps;
    let mut windows: Vec<(PathBuf, u32)> = Vec::new();
    let mut stack: Vec<Uuid> = Vec::new();
    collect_video_windows(
        project,
        layers,
        time_seconds,
        fps,
        0,
        &mut stack,
        &mut windows,
    );
    if !windows.is_empty() {
        preview_cache::trim_windows(&windows, PREVIEW_TRIM_RADIUS);
    }
}

/// Collect `(media path, source frame)` for every active video layer.
///
/// Mirrors the renderer's visibility/window rules and recurses into pre-comps
/// with the same source-time mapping, so the frames that were just decoded are
/// exactly the ones the window trim keeps.
#[allow(clippy::too_many_arguments)]
fn collect_video_windows(
    project: &Project,
    layers: &[Layer],
    time_seconds: f64,
    fps: f64,
    depth: usize,
    stack: &mut Vec<Uuid>,
    out: &mut Vec<(PathBuf, u32)>,
) {
    if depth > MAX_PRECOMP_DEPTH {
        return;
    }
    for layer in layers {
        if !layer.visible || !layer.enabled {
            continue;
        }
        if time_seconds < layer.start_time || time_seconds > layer.start_time + layer.duration {
            continue;
        }
        let elapsed = time_seconds - layer.start_time;
        match layer.layer_type {
            LayerType::Video => {
                if let Some(raw) = layer.media_path.as_deref() {
                    let source = layer.source_time_from_local(elapsed);
                    out.push((
                        PathBuf::from(raw),
                        preview_cache::frame_index_for(source, fps),
                    ));
                }
            }
            LayerType::Precomp => {
                if let Some(id) = layer.precomp_id {
                    if let Some(precomp) = project.precomp(id) {
                        if depth < MAX_PRECOMP_DEPTH && !stack.contains(&id) {
                            stack.push(id);
                            let inner_time = layer.source_time_from_local(elapsed);
                            collect_video_windows(
                                project,
                                &precomp.layers,
                                inner_time,
                                fps,
                                depth + 1,
                                stack,
                                out,
                            );
                            stack.pop();
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

/// Render a frame and return the PNG file bytes (used by frame export).
pub fn render_frame_png(
    project: &Project,
    time_seconds: f64,
    max_width: Option<u32>,
) -> Result<Vec<u8>> {
    let media_width = max_width.unwrap_or(project.composition.width.max(1));
    let frame = render_frame_rgba(project, time_seconds, max_width, media_width)?;
    encode_png(&frame.rgba, frame.width, frame.height)
}

/// Render a frame of any composition (main or a pre-comp) as PNG bytes.
///
/// Frame export uses this so saving a still while a pre-comp is open captures
/// that pre-comp, not the main composition at the same time.
pub fn render_comp_frame_png(
    project: &Project,
    comp_id: Option<Uuid>,
    time_seconds: f64,
    max_width: Option<u32>,
) -> Result<Vec<u8>> {
    let media_width = max_width.unwrap_or_else(|| match comp_id.and_then(|id| project.precomp(id)) {
        Some(precomp) => precomp.width.max(1),
        None => project.composition.width.max(1),
    });
    let frame = render_comp_frame_rgba(project, comp_id, time_seconds, max_width, media_width)?;
    encode_png(&frame.rgba, frame.width, frame.height)
}

/// Render a frame of any composition (main or a pre-comp) as a base64 PNG
/// data URL.
pub fn render_comp_frame_scaled(
    project: &Project,
    comp_id: Option<Uuid>,
    time_seconds: f64,
    max_width: Option<u32>,
) -> Result<String> {
    let frame = render_comp_frame_rgba(project, comp_id, time_seconds, max_width, 640)?;
    let layers = comp_id
        .and_then(|id| project.precomp(id))
        .map(|precomp| precomp.layers.as_slice())
        .unwrap_or(project.layers.as_slice());
    trim_preview_window(project, layers, time_seconds);
    let png = encode_png(&frame.rgba, frame.width, frame.height)?;
    Ok(format!("data:image/png;base64,{}", base64_encode(&png)))
}

/// Composite one frame into a raw RGBA buffer.
///
/// `max_width` limits the output size; `media_width` is the resolution that
/// video layers are decoded at. Previews pass 640 so frames stay cacheable,
/// while exports pass the output width for full-detail footage.
pub fn render_frame_rgba(
    project: &Project,
    time_seconds: f64,
    max_width: Option<u32>,
    media_width: u32,
) -> Result<RenderedFrame> {
    render_comp_frame_rgba(project, None, time_seconds, max_width, media_width)
}

/// Composite one frame of `comp_id` (or the main composition when `None`).
///
/// A pre-comp uses its own dimensions and layer list; its background is
/// transparent unless `background_color` is a valid hex colour. Project
/// effects are replaced by the pre-comp's own effects.
pub fn render_comp_frame_rgba(
    project: &Project,
    comp_id: Option<Uuid>,
    time_seconds: f64,
    max_width: Option<u32>,
    media_width: u32,
) -> Result<RenderedFrame> {
    let precomp = comp_id.and_then(|id| project.precomp(id));
    let (base_w, base_h, layers, effects, background) = match precomp {
        Some(precomp) => (
            precomp.width.max(1) as f64,
            precomp.height.max(1) as f64,
            precomp.layers.as_slice(),
            precomp.effects.as_slice(),
            precomp.background_color.as_deref(),
        ),
        None => (
            project.composition.width.max(1) as f64,
            project.composition.height.max(1) as f64,
            project.layers.as_slice(),
            project.effects.as_slice(),
            Some(project.composition.background_color.as_str()),
        ),
    };

    let scale = match max_width {
        Some(mw) if mw > 0 => (mw as f64 / base_w).min(1.0),
        _ => 1.0,
    };
    let w = ((base_w * scale).round() as usize).max(1);
    let h = ((base_h * scale).round() as usize).max(1);
    let mut buf: Vec<u8> = vec![0u8; w * h * 4];

    if precomp.is_some() {
        // Nested comps are transparent by default so they composite cleanly
        // over the parent's backdrop.
        if let Some((r, g, b)) = background.and_then(hex_color) {
            fill_rect(
                &mut buf,
                w,
                h,
                0,
                0,
                w as isize - 1,
                h as isize - 1,
                (to_u8(r), to_u8(g), to_u8(b)),
                255,
            );
        }
    } else {
        fill_background(&mut buf, w, h, project);
    }

    let mut stack: Vec<Uuid> = Vec::new();
    render_layers_into(
        &mut buf,
        w,
        h,
        layers,
        base_w,
        base_h,
        time_seconds,
        project,
        media_width,
        0,
        &mut stack,
    )?;

    for effect in effects {
        if effect.enabled {
            apply_effect_pass_for_comp(&mut buf, w, h, effect, layers, time_seconds);
        }
    }

    Ok(RenderedFrame {
        width: w as u32,
        height: h as u32,
        rgba: buf,
    })
}

/// Draw a list of layers back-to-front into `buf`.
///
/// `comp_w`/`comp_h` describe the composition the layers belong to, which may
/// be a pre-comp canvas smaller than the main composition. `depth`/`stack`
/// carry the pre-comp recursion state.
#[allow(clippy::too_many_arguments)]
fn render_layers_into(
    mut buf: &mut [u8],
    w: usize,
    h: usize,
    layers: &[Layer],
    comp_w: f64,
    comp_h: f64,
    time_seconds: f64,
    project: &Project,
    media_width: u32,
    depth: usize,
    stack: &mut Vec<Uuid>,
) -> Result<()> {
    // Last layer in the list is drawn last (front-most).
    for (index, layer) in layers.iter().enumerate() {
        if !layer.visible || !layer.enabled {
            continue;
        }
        if time_seconds < layer.start_time
            || time_seconds > layer.start_time + layer.duration
        {
            continue;
        }
        let elapsed = time_seconds - layer.start_time;
        // ── Cross-clip dissolve ───────────────────────────────────────────────
        // A `fade` edge blends the clip with whatever is already in the frame
        // buffer. When a visual layer from lower in the list (behind this one)
        // covers the clip's start (in edge) or end (out edge) instant, that
        // backdrop contains the overlapping clip, so ramping this clip's alpha
        // reads as a cross-dissolve instead of a fade to the project background.
        // `dissolve_partner` owns the overlap/visual/fade decision; all other
        // transition kinds keep their single-clip behaviour. Dissolves are only
        // possible when the transitioned clip is above its partner: see the
        // `dissolve_partner` docs for that limitation.
        let in_dissolve = dissolve_partner(layer, TransitionEdge::In, &layers[..index]).is_some();
        let out_dissolve =
            dissolve_partner(layer, TransitionEdge::Out, &layers[..index]).is_some();
        let has_effects = layer.effects.iter().any(|effect| effect.enabled);
        let has_transition =
            layer.transition_in.is_some() || layer.transition_out.is_some();
        let is_normal_blend = matches!(layer.blend_mode, BlendMode::Normal);
        // A mask must clip the layer's alpha after drawing (and after its
        // effects), so masked layers always use the isolated buffer. Clip
        // transitions also need that buffer to modify the finished layer.
        let has_mask = layer.mask.as_ref().is_some_and(|mask| mask.enabled);
        if has_effects || !is_normal_blend || has_mask || has_transition {
            // Render the layer in isolation on a transparent full-canvas
            // buffer, run its effect passes there, then composite the result
            // into the frame. This keeps layer effects from touching other
            // layers while still giving them the same full-frame pass
            // behaviour as project effects.
            //
            // Non-Normal blend modes and transitions use the same isolated
            // buffer: the layer and its effects are rendered exactly once,
            // then the finished buffer is blended against the backdrop. Normal
            // layers without effects/transitions keep the direct-draw fast
            // path, which is byte-identical to the pre-blend implementation.
            let mut layer_buf = vec![0u8; w * h * 4];
            let mut ctx = RenderContext {
                project,
                media_width,
                depth,
                stack: &mut *stack,
            };
            draw_layer(
                &mut layer_buf,
                w,
                h,
                layer,
                elapsed,
                comp_w,
                comp_h,
                &mut ctx,
            );
            apply_layer_effects(&mut layer_buf, w, h, layer, elapsed);
            // Mask before the transition: effect blur must not smear outside
            // the mask, and the transition then reveals what remains.
            apply_layer_mask(&mut layer_buf, w, h, layer, elapsed, comp_w, comp_h);
            apply_transitions(
                &mut layer_buf,
                w,
                h,
                layer,
                elapsed,
                in_dissolve,
                out_dissolve,
            );
            composite_layer_buffer_blend(&mut buf, &layer_buf, &layer.blend_mode);
        } else {
            let mut ctx = RenderContext {
                project,
                media_width,
                depth,
                stack: &mut *stack,
            };
            draw_layer(
                &mut buf,
                w,
                h,
                layer,
                elapsed,
                comp_w,
                comp_h,
                &mut ctx,
            );
        }
    }

    Ok(())
}

/// Shared state threaded through the recursive layer renderer.
struct RenderContext<'a> {
    project: &'a Project,
    media_width: u32,
    depth: usize,
    stack: &'a mut Vec<Uuid>,
}

// ─────────────────────────────────────────────────────────────────────────────
// Background
// ─────────────────────────────────────────────────────────────────────────────

fn fill_background(buf: &mut [u8], w: usize, h: usize, project: &Project) {
    if let Some((r, g, b)) = hex_color(&project.composition.background_color) {
        let (r, g, b) = (to_u8(r), to_u8(g), to_u8(b));
        fill_rect(buf, w, h, 0, 0, w as isize - 1, h as isize - 1, (r, g, b), 255);
    } else {
        // Subtle vertical gradient fallback.
        for y in 0..h {
            let t = if h > 1 { y as f64 / (h - 1) as f64 } else { 0.0 };
            let r = lerp(0.055, 0.030, t);
            let g = lerp(0.065, 0.038, t);
            let b = lerp(0.085, 0.050, t);
            let row = y * w * 4;
            for x in 0..w {
                let o = row + x * 4;
                buf[o] = to_u8(r);
                buf[o + 1] = to_u8(g);
                buf[o + 2] = to_u8(b);
                buf[o + 3] = 255;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Layer drawing
// ─────────────────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn draw_layer(
    buf: &mut [u8],
    w: usize,
    h: usize,
    layer: &Layer,
    elapsed: f64,
    comp_w: f64,
    comp_h: f64,
    ctx: &mut RenderContext,
) {
    let pos = evaluate_keyframe(&layer.animation.position, elapsed)
        .unwrap_or(Point { x: layer.x, y: layer.y });
    let scale = evaluate_keyframe(&layer.animation.scale, elapsed)
        .unwrap_or(Point { x: 100.0, y: 100.0 });
    let rot_deg = evaluate_keyframe(&layer.animation.rotation, elapsed)
        .unwrap_or(layer.rotation_z);
    let opacity = evaluate_keyframe(&layer.animation.opacity, elapsed).unwrap_or(100.0);

    let alpha = (opacity.clamp(0.0, 100.0) / 100.0 * 255.0).round() as u8;
    if alpha == 0 {
        return;
    }

    let sx = (scale.x / 100.0).clamp(0.0, 100.0);
    let sy = (scale.y / 100.0).clamp(0.0, 100.0);

    // Composition coords -> pixel coords.
    let cx = pos.x * w as f64 / comp_w;
    let cy = pos.y * h as f64 / comp_h;
    let half_w = layer.width * sx * w as f64 / comp_w / 2.0;
    let half_h = layer.height * sy * h as f64 / comp_h / 2.0;
    if half_w <= 0.0 || half_h <= 0.0 {
        return;
    }
    let angle = rot_deg.to_radians();

    let fill = layer
        .fill
        .as_deref()
        .and_then(hex_color)
        .unwrap_or((0.30, 0.55, 0.95));
    let text_color = layer
        .color
        .as_deref()
        .and_then(hex_color)
        .unwrap_or((1.0, 1.0, 1.0));

    match layer.layer_type {
        LayerType::Shape => {
            let rgb = (to_u8(fill.0), to_u8(fill.1), to_u8(fill.2));
            match shape_kind(layer.shape_type.as_deref()) {
                ShapeKind::Rectangle => fill_rotated_rect(
                    buf,
                    w,
                    h,
                    cx,
                    cy,
                    half_w,
                    half_h,
                    angle,
                    rgb,
                    alpha,
                ),
                kind => fill_rotated_shape(
                    buf,
                    w,
                    h,
                    cx,
                    cy,
                    half_w,
                    half_h,
                    angle,
                    rgb,
                    alpha,
                    kind,
                ),
            }
        }
        LayerType::Text => {
            // Render real glyphs when a system font is available. Text is
            // rasterized at the layer's effective on-screen size (font size
            // scaled by layer scale and output resolution) so exported
            // frames stay sharp at any composition size. Styling (alignment,
            // weight, outline, shadow) is baked into the RGBA block so the
            // preview and export share exactly the same pixels.
            let content = layer.text_content.as_deref().unwrap_or("");
            let base_px = layer.font_size.unwrap_or(72.0).max(4.0);
            let resolution = h as f64 / comp_h;
            let px = (base_px * sy * resolution) as f32;
            // Widths inside the mask are at the vertical resolution; the
            // horizontal stretch is applied when the block is drawn.
            let box_width = (layer.width * sy * resolution).max(0.0) as f32;
            let fill_rgb = (
                to_u8(text_color.0),
                to_u8(text_color.1),
                to_u8(text_color.2),
            );

            let stroke_width = layer.stroke_width.unwrap_or(0.0).max(0.0) * sy * resolution;
            let stroke = if stroke_width > 0.0 {
                let color = layer
                    .stroke_color
                    .as_deref()
                    .and_then(hex_color)
                    .unwrap_or((0.0, 0.0, 0.0));
                Some((
                    (to_u8(color.0), to_u8(color.1), to_u8(color.2)),
                    stroke_width as f32,
                ))
            } else {
                None
            };

            let shadow_blur = layer.shadow_blur.unwrap_or(0.0).max(0.0) * sy * resolution;
            let (shadow_dx, shadow_dy) = layer
                .shadow_offset
                .as_ref()
                .map(|offset| (offset.x * sy * resolution, offset.y * sy * resolution))
                .unwrap_or((0.0, 0.0));
            let shadow_color = layer
                .shadow_color
                .as_deref()
                .and_then(hex_color)
                .unwrap_or((0.0, 0.0, 0.0));
            let shadow = if shadow_blur > 0.0 || shadow_dx != 0.0 || shadow_dy != 0.0 {
                Some((
                    (
                        to_u8(shadow_color.0),
                        to_u8(shadow_color.1),
                        to_u8(shadow_color.2),
                    ),
                    shadow_blur as f32,
                    shadow_dx as f32,
                    shadow_dy as f32,
                ))
            } else {
                None
            };

            let align = crate::text::TextAlign::parse(layer.text_align.as_deref());
            let options = crate::text::TextOptions {
                text: content,
                family: layer.font_family.as_deref(),
                px,
                align,
                line_height: layer.line_height,
                letter_spacing: (layer.letter_spacing * sy * resolution) as f32,
                wrap: layer.text_wrap,
                bold: layer.bold,
                italic: layer.italic,
                box_width,
                fill: fill_rgb,
                stroke,
                shadow,
            };

            let drew_text = match crate::text::render_text(&options) {
                Some(image) => {
                    // The mask is rasterized at the scaled height, so only
                    // the X/Y scale ratio still needs applying.
                    let stretch_x = sx / sy.max(0.0001);
                    // Left/right alignment is relative to the layer box. The
                    // mask is centred on the layer, so shift it by the
                    // difference between the aligned block and the box.
                    let block_width = image.block_width as f64;
                    let delta = match align {
                        crate::text::TextAlign::Left => {
                            (block_width - box_width as f64) * stretch_x / 2.0
                        }
                        crate::text::TextAlign::Right => {
                            (box_width as f64 - block_width) * stretch_x / 2.0
                        }
                        crate::text::TextAlign::Center => 0.0,
                    };
                    draw_rgba_block(
                        buf,
                        w,
                        h,
                        cx + delta,
                        cy,
                        image.width as f64 * stretch_x / 2.0,
                        image.height as f64 / 2.0,
                        angle,
                        alpha,
                        image.width,
                        image.height,
                        &image.rgba,
                    );
                    true
                }
                None => false,
            };

            if !drew_text {
                // Fallback placeholder when no font is available (or the
                // layer has no text yet): panel + three text bars.
                fill_rotated_rect(
                    buf,
                    w,
                    h,
                    cx,
                    cy,
                    half_w,
                    half_h,
                    angle,
                    (to_u8(fill.0), to_u8(fill.1), to_u8(fill.2)),
                    (alpha as f64 * 0.22) as u8,
                );
                draw_text_bars(
                    buf,
                    w,
                    h,
                    cx,
                    cy,
                    half_w,
                    half_h,
                    angle,
                    (to_u8(text_color.0), to_u8(text_color.1), to_u8(text_color.2)),
                    alpha,
                );
            }
        }
        LayerType::Video | LayerType::Image => {
            let is_video = matches!(layer.layer_type, LayerType::Video);
            // Video playback starts at the layer's source in point and advances
            // `speed` source seconds per timeline second.
            let source_time = layer.source_time_from_local(elapsed);
            let media_width = ctx.media_width;
            let fps = ctx.project.composition.fps;
            let decoded = layer.media_path.as_deref().map(Path::new).and_then(|p| {
                if is_video {
                    if media_width > 704 {
                        // Export asks for a larger media width; HQ frames are
                        // never revisited, so they bypass the preview cache.
                        openflow_media::decode_video_frame_hq(p, source_time, media_width).ok()
                    } else {
                        // Preview frames go through the bounded frame cache.
                        // On a miss/error fall back to the legacy decoder so a
                        // cache problem can never blank the frame.
                        preview_cache::decode_preview_video_frame(
                            p,
                            source_time,
                            media_width,
                            layer.media_offset,
                            fps,
                        )
                        .or_else(|| openflow_media::decode_video_frame(p, source_time, 640).ok())
                    }
                } else if openflow_media::is_image_path(p) {
                    openflow_media::decode_image(p).ok()
                } else {
                    None
                }
            });

            match decoded {
                Some(image) => draw_image_block(
                    buf, w, h, cx, cy, half_w, half_h, angle, alpha, &image,
                ),
                None => draw_media_block(
                    buf, w, h, cx, cy, half_w, half_h, angle, alpha, is_video,
                ),
            }
        }
        LayerType::Precomp => {
            // Resolve the referenced composition. A missing reference, a
            // cycle, or excessive nesting draws a placeholder instead of
            // recursing.
            let Some(precomp_id) = layer.precomp_id else {
                draw_dashed_outline(buf, w, h, cx, cy, half_w, half_h, angle, alpha);
                return;
            };
            let Some(precomp) = ctx.project.precomp(precomp_id) else {
                draw_dashed_outline(buf, w, h, cx, cy, half_w, half_h, angle, alpha);
                return;
            };
            if ctx.depth >= MAX_PRECOMP_DEPTH || ctx.stack.contains(&precomp_id) {
                draw_dashed_outline(buf, w, h, cx, cy, half_w, half_h, angle, alpha);
                return;
            }

            // Inner playback time uses the same source mapping as media
            // layers (media offset + speed, clamped to the layer duration).
            let inner_time = layer.source_time_from_local(elapsed);
            // Render the pre-comp at the parent's pixel density so nested
            // footage keeps the same detail as the outer frame.
            let scale = if comp_w > 0.0 { w as f64 / comp_w } else { 1.0 };
            let inner_w = ((precomp.width.max(1) as f64 * scale).round() as usize)
                .clamp(1, 4096);
            let inner_h = ((precomp.height.max(1) as f64 * scale).round() as usize)
                .clamp(1, 4096);

            let project = ctx.project;
            let media_width = ctx.media_width;
            let child_depth = ctx.depth + 1;
            ctx.stack.push(precomp_id);
            let rendered = render_precomp_rgba(
                project,
                precomp,
                inner_time,
                inner_w,
                inner_h,
                media_width,
                child_depth,
                &mut *ctx.stack,
            );
            ctx.stack.pop();

            match rendered {
                Ok(inner) => draw_rgba_block(
                    buf,
                    w,
                    h,
                    cx,
                    cy,
                    half_w,
                    half_h,
                    angle,
                    alpha,
                    inner.width,
                    inner.height,
                    &inner.rgba,
                ),
                Err(_) => {
                    draw_dashed_outline(buf, w, h, cx, cy, half_w, half_h, angle, alpha);
                }
            }
        }
        LayerType::Null | LayerType::Audio => {
            draw_dashed_outline(buf, w, h, cx, cy, half_w, half_h, angle, alpha);
        }
    }
}

/// Render a pre-comp into a transparent buffer at the requested resolution.
///
/// `depth` and `stack` are forwarded to the recursive layer renderer so cycles
/// and excessive nesting are stopped before drawing.
#[allow(clippy::too_many_arguments)]
fn render_precomp_rgba(
    project: &Project,
    precomp: &Precomp,
    time_seconds: f64,
    w: usize,
    h: usize,
    media_width: u32,
    depth: usize,
    stack: &mut Vec<Uuid>,
) -> Result<RenderedFrame> {
    let mut buf: Vec<u8> = vec![0u8; w * h * 4];
    if let Some((r, g, b)) = precomp.background_color.as_deref().and_then(hex_color) {
        fill_rect(
            &mut buf,
            w,
            h,
            0,
            0,
            w as isize - 1,
            h as isize - 1,
            (to_u8(r), to_u8(g), to_u8(b)),
            255,
        );
    }

    render_layers_into(
        &mut buf,
        w,
        h,
        &precomp.layers,
        precomp.width.max(1) as f64,
        precomp.height.max(1) as f64,
        time_seconds,
        project,
        media_width,
        depth,
        stack,
    )?;

    for effect in &precomp.effects {
        if effect.enabled {
            apply_effect_pass_for_comp(&mut buf, w, h, effect, &precomp.layers, time_seconds);
        }
    }

    Ok(RenderedFrame {
        width: w as u32,
        height: h as u32,
        rgba: buf,
    })
}

/// Multiply a layer buffer's alpha by the layer's mask coverage.
///
/// Coverage is evaluated in output-pixel space so feather widths stay in
/// composition pixels regardless of preview scaling. The mask inherits the
/// layer's animated position/scale/rotation, then applies its own rotation
/// around its centre. A degenerate mask (zero width or height) covers nothing
/// unless inverted.
fn apply_layer_mask(
    buf: &mut [u8],
    w: usize,
    h: usize,
    layer: &Layer,
    elapsed: f64,
    comp_w: f64,
    comp_h: f64,
) {
    let mask = match layer.mask.as_ref() {
        Some(mask) if mask.enabled => mask,
        _ => return,
    };

    // Match `draw_layer`'s transform so the mask follows the same animated
    // position, scale and rotation as the pixels it clips.
    let pos = evaluate_keyframe(&layer.animation.position, elapsed)
        .unwrap_or(Point { x: layer.x, y: layer.y });
    let scale = evaluate_keyframe(&layer.animation.scale, elapsed)
        .unwrap_or(Point { x: 100.0, y: 100.0 });
    let rot_deg = evaluate_keyframe(&layer.animation.rotation, elapsed)
        .unwrap_or(layer.rotation_z);

    let sx = (scale.x / 100.0).clamp(0.0, 100.0);
    let sy = (scale.y / 100.0).clamp(0.0, 100.0);

    let cx = pos.x * w as f64 / comp_w;
    let cy = pos.y * h as f64 / comp_h;
    let half_w = layer.width * sx * w as f64 / comp_w / 2.0;
    let half_h = layer.height * sy * h as f64 / comp_h / 2.0;
    if half_w <= 0.0 || half_h <= 0.0 {
        return;
    }

    let (sin, cos) = rot_deg.to_radians().sin_cos();
    let (mask_sin, mask_cos) = mask.rotation.to_radians().sin_cos();

    // Mask centre relative to the layer centre, in layer-local pixels.
    let mask_cx = (mask.x.clamp(0.0, 1.0) - 0.5) * 2.0 * half_w;
    let mask_cy = (mask.y.clamp(0.0, 1.0) - 0.5) * 2.0 * half_h;
    // Fractional width/height become pixel half extents of the layer box.
    let mask_hw = mask.w.max(0.0) * half_w;
    let mask_hh = mask.h.max(0.0) * half_h;

    let opacity = mask.opacity.clamp(0.0, 1.0);
    if opacity <= 0.0 {
        for pixel in buf.chunks_exact_mut(4) {
            pixel[3] = 0;
        }
        return;
    }

    let ellipse = mask.kind.trim().eq_ignore_ascii_case("ellipse");
    // Feather is authored in composition pixels; convert it to output pixels
    // and keep at least one pixel so hard edges stay anti-aliased.
    let resolution = h as f64 / comp_h;
    let band = (mask.feather.max(0.0) * resolution).max(1.0);
    let degenerate = mask_hw <= 0.0 || mask_hh <= 0.0;

    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let o = (row + x) * 4;
            let alpha = buf[o + 3];
            if alpha == 0 {
                continue;
            }

            // Canvas -> layer-local, using the layer's rotation.
            let dx = x as f64 + 0.5 - cx;
            let dy = y as f64 + 0.5 - cy;
            let lx = dx * cos + dy * sin;
            let ly = -dx * sin + dy * cos;

            // Layer-local -> mask-local, around the mask centre.
            let mx = lx - mask_cx;
            let my = ly - mask_cy;
            let rx = mx * mask_cos + my * mask_sin;
            let ry = -mx * mask_sin + my * mask_cos;

            // Signed distance (negative inside) in output pixels.
            let sdf = if degenerate {
                f64::INFINITY
            } else if ellipse {
                let nx = rx / mask_hw;
                let ny = ry / mask_hh;
                ((nx * nx + ny * ny).sqrt() - 1.0) * mask_hw.min(mask_hh)
            } else {
                (rx.abs() - mask_hw).max(ry.abs() - mask_hh)
            };

            let mut coverage = smoothstep_range(-band / 2.0, band / 2.0, -sdf);
            if mask.inverted {
                coverage = 1.0 - coverage;
            }
            let factor = coverage * opacity;
            if factor >= 1.0 {
                continue;
            }
            buf[o + 3] = (alpha as f64 * factor).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Hermite smoothstep, clamped to `0..=1` outside the edges. Named distinctly
/// from the single-argument `smoothstep` used by the effect passes.
fn smoothstep_range(edge0: f64, edge1: f64, value: f64) -> f64 {
    if edge1 <= edge0 {
        return if value < edge0 { 0.0 } else { 1.0 };
    }
    let t = ((value - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Composite a straight-alpha RGBA8 layer buffer over the destination frame.
///
/// `blend_pixel` uses straight (non-premultiplied) source-over maths, matching
/// the buffers produced by `draw_layer`, so alpha edges from text, footage and
/// shapes composite correctly. Effect passes may still leave colour fringes on
/// transparent pixels because they average straight-alpha channels
/// independently; those fringes are hidden by the alpha channel here.
fn composite_layer_buffer(dst: &mut [u8], src: &[u8]) {
    let pixels = dst.len().min(src.len()) / 4;
    for pixel in 0..pixels {
        let o = pixel * 4;
        let alpha = src[o + 3];
        if alpha != 0 {
            blend_pixel(dst, o, src[o], src[o + 1], src[o + 2], alpha);
        }
    }
}

/// Alpha-blend a single pixel into an RGBA8 buffer.
#[inline]
fn blend_pixel(buf: &mut [u8], idx: usize, r: u8, g: u8, b: u8, a: u8) {
    if a == 0 {
        return;
    }
    if a == 255 {
        buf[idx] = r;
        buf[idx + 1] = g;
        buf[idx + 2] = b;
        buf[idx + 3] = 255;
        return;
    }
    let sa = a as f64 / 255.0;
    let da = buf[idx + 3] as f64 / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        return;
    }
    let mix = |s: u8, d: u8| -> u8 {
        let v = (s as f64 * sa + d as f64 * da * (1.0 - sa)) / out_a;
        v.round().clamp(0.0, 255.0) as u8
    };
    buf[idx] = mix(r, buf[idx]);
    buf[idx + 1] = mix(g, buf[idx + 1]);
    buf[idx + 2] = mix(b, buf[idx + 2]);
    buf[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
}

// ─────────────────────────────────────────────────────────────────────────────
// Clip transitions
// ─────────────────────────────────────────────────────────────────────────────

/// Transition kinds understood by the compositor.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TransitionKind {
    Fade,
    DipToBlack,
    WipeLeft,
    WipeRight,
    WipeUp,
    WipeDown,
    Iris,
}

/// Parse a transition kind. Unknown/missing values fall back to `fade` so a
/// hand-edited project still renders.
fn transition_kind(raw: &str) -> TransitionKind {
    match raw.trim().to_ascii_lowercase().as_str() {
        "diptoblack" => TransitionKind::DipToBlack,
        "wipeleft" => TransitionKind::WipeLeft,
        "wiperight" => TransitionKind::WipeRight,
        "wipeup" => TransitionKind::WipeUp,
        "wipedown" => TransitionKind::WipeDown,
        "iris" => TransitionKind::Iris,
        // "fade" and any unknown value.
        _ => TransitionKind::Fade,
    }
}

/// Apply the layer's in and out transitions to an isolated straight-alpha
/// buffer.
///
/// Each edge is evaluated with its own kind, duration and easing. Alpha-based
/// effects (fade, wipes, iris) compose multiplicatively, so when both edges
/// overlap the result matches the `min(in_p, out_p)` coverage described by the
/// data model. Transitions with no spec are skipped, keeping the fast path
/// untouched for projects that never use them.
///
/// `in_dissolve`/`out_dissolve` report that an overlapping visual clip was
/// found behind this layer for that edge (see [`dissolve_partner`]). A fade
/// edge with a partner is a cross-dissolve: the incoming layer ramps from
/// transparent to opaque over the partner already in the frame, and the
/// outgoing layer ramps the other way. No extra blend pass is needed because
/// the alpha ramp is applied during the isolated-buffer composite. Edges
/// without a partner keep the historical fade-to-background behaviour.
fn apply_transitions(
    buf: &mut [u8],
    w: usize,
    h: usize,
    layer: &Layer,
    elapsed: f64,
    in_dissolve: bool,
    out_dissolve: bool,
) {
    if let Some(spec) = layer.transition_in.as_ref() {
        let progress = layer.transition_progress(elapsed, TransitionEdge::In);
        apply_transition_pass(buf, w, h, spec, progress, in_dissolve);
    }
    if let Some(spec) = layer.transition_out.as_ref() {
        let progress = layer.transition_progress(elapsed, TransitionEdge::Out);
        apply_transition_pass(buf, w, h, spec, progress, out_dissolve);
    }
}

/// Run one transition over the layer buffer.
///
/// `progress` is the raw `0..=1` edge progress; easing is applied here so both
/// edges can use different curves. At full progress the pass is the identity
/// and returns without touching a pixel. `dissolve` only affects fade edges and
/// documents that the alpha ramp blends against an overlapping clip.
fn apply_transition_pass(
    buf: &mut [u8],
    w: usize,
    h: usize,
    spec: &TransitionSpec,
    progress: f64,
    dissolve: bool,
) {
    let p = ease(progress.clamp(0.0, 1.0), &spec.easing_type());
    if p >= 1.0 {
        return;
    }

    match transition_kind(&spec.kind) {
        TransitionKind::Fade => {
            // With a partner this is a cross-dissolve: `1.0 - p` of the
            // overlapping clip shows through. Without one it fades to the
            // composition background. `cross_dissolve_coverage` also guards
            // against non-finite progress.
            let coverage = if dissolve {
                cross_dissolve_coverage(p)
            } else {
                p
            };
            for pix in buf.chunks_exact_mut(4) {
                pix[3] = (pix[3] as f64 * coverage).round().clamp(0.0, 255.0) as u8;
            }
        }
        TransitionKind::DipToBlack => {
            // `p` is the reveal coverage, so the clip is fully black at the
            // start of an in edge and at the end of an out edge. Colour is
            // darkened instead of alpha, which keeps the clip opaque over the
            // backdrop while it dips through black.
            for pix in buf.chunks_exact_mut(4) {
                if pix[3] == 0 {
                    continue;
                }
                pix[0] = (pix[0] as f64 * p).round().clamp(0.0, 255.0) as u8;
                pix[1] = (pix[1] as f64 * p).round().clamp(0.0, 255.0) as u8;
                pix[2] = (pix[2] as f64 * p).round().clamp(0.0, 255.0) as u8;
            }
        }
        TransitionKind::WipeLeft
        | TransitionKind::WipeRight
        | TransitionKind::WipeUp
        | TransitionKind::WipeDown => apply_wipe(buf, w, h, p, transition_kind(&spec.kind)),
        TransitionKind::Iris => apply_iris(buf, w, h, p),
    }
}

/// Reveal a linear gradient band along one edge.
///
/// `p` is the fraction of the frame covered by the wipe. The soft edge is 2% of
/// the wipe axis with a 1.5 px minimum, which keeps the front smooth even on
/// tiny previews.
fn apply_wipe(
    buf: &mut [u8],
    w: usize,
    h: usize,
    p: f64,
    kind: TransitionKind,
) {
    let horizontal = matches!(kind, TransitionKind::WipeLeft | TransitionKind::WipeRight);
    let reversed = matches!(kind, TransitionKind::WipeLeft | TransitionKind::WipeUp);
    let extent = if horizontal { w } else { h } as f64;
    let soft = (0.02 * extent).max(1.5);
    let front = p.clamp(0.0, 1.0) * (extent + soft);

    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let o = (row + x) * 4;
            let alpha = buf[o + 3];
            if alpha == 0 {
                continue;
            }
            let coord = if horizontal {
                x as f64 + 0.5
            } else {
                y as f64 + 0.5
            };
            let coord = if reversed { extent - coord } else { coord };
            let coverage = smoothstep((front - coord) / soft);
            buf[o + 3] = (alpha as f64 * coverage).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Reveal from the centre outwards with a feathered circular edge.
fn apply_iris(buf: &mut [u8], w: usize, h: usize, p: f64) {
    let cx = w as f64 / 2.0;
    let cy = h as f64 / 2.0;
    let max_r = (cx * cx + cy * cy).sqrt();
    let feather = (0.02 * w.min(h) as f64).max(1.5);
    let reveal = p.clamp(0.0, 1.0) * (max_r + feather);

    for y in 0..h {
        let dy = y as f64 + 0.5 - cy;
        let row = y * w;
        for x in 0..w {
            let o = (row + x) * 4;
            let alpha = buf[o + 3];
            if alpha == 0 {
                continue;
            }
            let dx = x as f64 + 0.5 - cx;
            let dist = (dx * dx + dy * dy).sqrt();
            let coverage = smoothstep((reveal - dist) / feather);
            buf[o + 3] = (alpha as f64 * coverage).round().clamp(0.0, 255.0) as u8;
        }
    }
}


/// Composite an isolated straight-alpha RGBA8 layer buffer into `dst` using a
/// W3C/PDF blend mode.
///
/// `Normal` delegates to the existing source-over path so normal rendering is
/// unchanged. Every other mode uses the standard group compositing formula:
///
/// ```text
/// Cs = source colour, Cb = backdrop colour   (straight, 0..1)
/// as = source alpha,  ab = backdrop alpha
/// B  = blend(Cb, Cs)
/// Co = as*(1-ab)*Cs + as*ab*B + (1-as)*ab*Cb   (premultiplied result)
/// ao = as + ab*(1-as)
/// out = Co / ao
/// ```
///
/// The weighted `Co` is accumulated in premultiplied space; the final divide by
/// `ao` converts back to the straight-alpha buffers used everywhere else.
fn composite_layer_buffer_blend(dst: &mut [u8], src: &[u8], mode: &BlendMode) {
    if matches!(mode, BlendMode::Normal) {
        composite_layer_buffer(dst, src);
        return;
    }

    let pixels = dst.len().min(src.len()) / 4;
    for pixel in 0..pixels {
        let o = pixel * 4;
        let sa = src[o + 3] as f64 / 255.0;
        if sa <= 0.0 {
            continue;
        }
        let ab = dst[o + 3] as f64 / 255.0;
        let ao = sa + ab * (1.0 - sa);
        if ao <= 0.0 {
            continue;
        }

        let cs = [
            src[o] as f64 / 255.0,
            src[o + 1] as f64 / 255.0,
            src[o + 2] as f64 / 255.0,
        ];
        let cb = [
            dst[o] as f64 / 255.0,
            dst[o + 1] as f64 / 255.0,
            dst[o + 2] as f64 / 255.0,
        ];
        let blended = blend_rgb(mode, cb, cs);

        for channel in 0..3 {
            let co = sa * (1.0 - ab) * cs[channel]
                + sa * ab * blended[channel]
                + (1.0 - sa) * ab * cb[channel];
            let value = (co / ao).clamp(0.0, 1.0);
            dst[o + channel] = (value * 255.0).round() as u8;
        }
        dst[o + 3] = (ao * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

/// Apply a W3C blend function to one RGB triplet (all channels in 0..1).
fn blend_rgb(mode: &BlendMode, cb: [f64; 3], cs: [f64; 3]) -> [f64; 3] {
    match mode {
        BlendMode::Normal => cs,
        BlendMode::Hue => set_lum(set_sat(cs, saturation(cb)), luminance(cb)),
        BlendMode::Saturation => set_lum(set_sat(cb, saturation(cs)), luminance(cb)),
        BlendMode::Color => set_lum(cs, luminance(cb)),
        BlendMode::Luminosity => set_lum(cb, luminance(cs)),
        _ => [
            blend_channel(mode, cb[0], cs[0]),
            blend_channel(mode, cb[1], cs[1]),
            blend_channel(mode, cb[2], cs[2]),
        ],
    }
}

/// Separable blend functions from the W3C compositing spec.
fn blend_channel(mode: &BlendMode, cb: f64, cs: f64) -> f64 {
    match mode {
        BlendMode::Multiply => cb * cs,
        BlendMode::Screen => cb + cs - cb * cs,
        BlendMode::Overlay => {
            if cb <= 0.5 {
                2.0 * cb * cs
            } else {
                1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)
            }
        }
        BlendMode::Darken => cb.min(cs),
        BlendMode::Lighten => cb.max(cs),
        BlendMode::ColorDodge => {
            if cb <= 0.0 {
                0.0
            } else if cs >= 1.0 {
                1.0
            } else {
                (cb / (1.0 - cs)).min(1.0)
            }
        }
        BlendMode::ColorBurn => {
            if cb >= 1.0 {
                1.0
            } else if cs <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - cb) / cs).min(1.0)
            }
        }
        BlendMode::HardLight => {
            if cs <= 0.5 {
                2.0 * cb * cs
            } else {
                1.0 - 2.0 * (1.0 - cb) * (1.0 - cs)
            }
        }
        BlendMode::SoftLight => {
            if cs <= 0.5 {
                cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb)
            } else {
                let d = if cb <= 0.25 {
                    ((16.0 * cb - 12.0) * cb + 4.0) * cb
                } else {
                    cb.sqrt()
                };
                cb + (2.0 * cs - 1.0) * (d - cb)
            }
        }
        BlendMode::Difference => (cb - cs).abs(),
        BlendMode::Exclusion => cb + cs - 2.0 * cb * cs,
        // Normal and the non-separable modes never reach this helper.
        _ => cs,
    }
}

/// W3C luminosity: Rec.601 weighted luminance.
fn luminance(c: [f64; 3]) -> f64 {
    0.3 * c[0] + 0.59 * c[1] + 0.11 * c[2]
}

/// W3C saturation: max channel minus min channel.
fn saturation(c: [f64; 3]) -> f64 {
    let max = c[0].max(c[1]).max(c[2]);
    let min = c[0].min(c[1]).min(c[2]);
    max - min
}

/// Replace the luminance of `c` while keeping its hue/saturation, then clip
/// the result back into gamut (W3C `SetLum`).
fn set_lum(c: [f64; 3], l: f64) -> [f64; 3] {
    let d = l - luminance(c);
    clip_color([c[0] + d, c[1] + d, c[2] + d])
}

/// Replace the saturation of `c` while keeping luminance, following the W3C
/// `SetSat` procedure (the channel ordering is preserved).
fn set_sat(c: [f64; 3], s: f64) -> [f64; 3] {
    let mut order = [0usize, 1, 2];
    order.sort_by(|&a, &b| c[a].partial_cmp(&c[b]).unwrap_or(std::cmp::Ordering::Equal));
    let (min_i, mid_i, max_i) = (order[0], order[1], order[2]);
    let mut out = c;
    if c[max_i] > c[min_i] {
        out[mid_i] = (c[mid_i] - c[min_i]) * s / (c[max_i] - c[min_i]);
        out[max_i] = s;
    } else {
        // A neutral colour has no saturation range; W3C zeroes all channels.
        out[mid_i] = 0.0;
        out[max_i] = 0.0;
    }
    out[min_i] = 0.0;
    out
}

/// Clip an out-of-gamut colour back into the unit cube while preserving its
/// luminance (W3C `ClipColor`).
fn clip_color(c: [f64; 3]) -> [f64; 3] {
    let l = luminance(c);
    let n = c[0].min(c[1]).min(c[2]);
    let x = c[0].max(c[1]).max(c[2]);
    let mut out = c;
    if n < 0.0 {
        let denom = l - n;
        if denom > 0.0 {
            for channel in out.iter_mut() {
                *channel = l + ((*channel - l) * l) / denom;
            }
        }
    }
    if x > 1.0 {
        let denom = x - l;
        if denom > 0.0 {
            for channel in out.iter_mut() {
                *channel = l + ((*channel - l) * (1.0 - l)) / denom;
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn fill_rect(
    buf: &mut [u8],
    w: usize,
    h: usize,
    x0: isize,
    y0: isize,
    x1: isize,
    y1: isize,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if alpha == 0 {
        return;
    }
    let x0 = x0.max(0) as usize;
    let y0 = y0.max(0) as usize;
    let x1 = x1.min(w as isize - 1).max(-1);
    let y1 = y1.min(h as isize - 1).max(-1);
    if x1 < 0 || y1 < 0 {
        return;
    }
    for y in y0..=y1 as usize {
        let row = y * w;
        for x in x0..=x1 as usize {
            blend_pixel(buf, (row + x) * 4, rgb.0, rgb.1, rgb.2, alpha);
        }
    }
}

/// Fill a rotated rectangle centred at (cx, cy) with half extents (hw, hh).
#[allow(clippy::too_many_arguments)]
fn fill_rotated_rect(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f64,
    cy: f64,
    hw: f64,
    hh: f64,
    angle: f64,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    if alpha == 0 || hw <= 0.0 || hh <= 0.0 {
        return;
    }
    let (sin, cos) = angle.sin_cos();
    let radius = (hw * hw + hh * hh).sqrt().ceil() + 1.0;
    let x0 = (cx - radius).floor().max(0.0) as usize;
    let x1 = (cx + radius).ceil().min(w as f64 - 1.0).max(0.0) as usize;
    let y0 = (cy - radius).floor().max(0.0) as usize;
    let y1 = (cy + radius).ceil().min(h as f64 - 1.0).max(0.0) as usize;
    if x0 > x1 || y0 > y1 {
        return;
    }
    for y in y0..=y1 {
        let row = y * w;
        for x in x0..=x1 {
            let dx = x as f64 + 0.5 - cx;
            let dy = y as f64 + 0.5 - cy;
            let lx = dx * cos + dy * sin;
            let ly = -dx * sin + dy * cos;
            if lx.abs() <= hw && ly.abs() <= hh {
                blend_pixel(buf, (row + x) * 4, rgb.0, rgb.1, rgb.2, alpha);
            }
        }
    }
}

/// Shape primitives supported by a Shape layer. Unknown/missing values fall
/// back to `Rectangle`, matching the historical default.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ShapeKind {
    Rectangle,
    Ellipse,
    Triangle,
    Star,
}

fn shape_kind(raw: Option<&str>) -> ShapeKind {
    match raw.map(|value| value.trim().to_ascii_lowercase()).as_deref() {
        Some("ellipse") => ShapeKind::Ellipse,
        Some("triangle") => ShapeKind::Triangle,
        Some("star") => ShapeKind::Star,
        // "rectangle" and any unknown value use the historical rectangle.
        _ => ShapeKind::Rectangle,
    }
}

/// Fill an anti-aliased rotated primitive. The layer's rectangle bounds become
/// the primitive's local bounding box, so rotation, scale, fill and opacity all
/// work exactly as they do for rectangles.
#[allow(clippy::too_many_arguments)]
fn fill_rotated_shape(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f64,
    cy: f64,
    hw: f64,
    hh: f64,
    angle: f64,
    rgb: (u8, u8, u8),
    alpha: u8,
    kind: ShapeKind,
) {
    if alpha == 0 || hw <= 0.0 || hh <= 0.0 || kind == ShapeKind::Rectangle {
        return;
    }
    let (sin, cos) = angle.sin_cos();
    let radius = (hw * hw + hh * hh).sqrt().ceil() + 1.0;
    let x0 = (cx - radius).floor().max(0.0) as usize;
    let x1 = (cx + radius).ceil().min(w as f64 - 1.0).max(0.0) as usize;
    let y0 = (cy - radius).floor().max(0.0) as usize;
    let y1 = (cy + radius).ceil().min(h as f64 - 1.0).max(0.0) as usize;
    if x0 > x1 || y0 > y1 {
        return;
    }

    let star = if kind == ShapeKind::Star {
        Some(star_vertices())
    } else {
        None
    };

    // 2x2 supersampling gives cheap coverage anti-aliasing on every primitive.
    const OFFSETS: [(f64, f64); 4] = [
        (0.25, 0.25),
        (0.75, 0.25),
        (0.25, 0.75),
        (0.75, 0.75),
    ];

    for y in y0..=y1 {
        let row = y * w;
        for x in x0..=x1 {
            let mut hits = 0u32;
            for (ox, oy) in OFFSETS {
                let dx = x as f64 + ox - cx;
                let dy = y as f64 + oy - cy;
                let lx = dx * cos + dy * sin;
                let ly = -dx * sin + dy * cos;
                let nx = lx / hw;
                let ny = ly / hh;
                let inside = match kind {
                    ShapeKind::Ellipse => nx * nx + ny * ny <= 1.0,
                    ShapeKind::Triangle => {
                        ny >= -1.0 && ny <= 1.0 && nx.abs() <= (ny + 1.0) * 0.5
                    }
                    ShapeKind::Star => star
                        .as_ref()
                        .map(|vertices| point_in_polygon(nx, ny, vertices))
                        .unwrap_or(false),
                    ShapeKind::Rectangle => true,
                };
                if inside {
                    hits += 1;
                }
            }
            if hits > 0 {
                let coverage = hits as f64 / 4.0;
                let a = (alpha as f64 * coverage).round().clamp(0.0, 255.0) as u8;
                blend_pixel(buf, (row + x) * 4, rgb.0, rgb.1, rgb.2, a);
            }
        }
    }
}

/// Vertices of a five-point star normalised into [-1, 1] and pointing up.
fn star_vertices() -> [(f64, f64); 10] {
    let mut vertices = [(0.0f64, 0.0f64); 10];
    let step = std::f64::consts::PI / 5.0;
    let start = -std::f64::consts::FRAC_PI_2;
    for (index, slot) in vertices.iter_mut().enumerate() {
        let radius = if index % 2 == 0 { 1.0 } else { 0.381_966_011_25 };
        let angle = start + index as f64 * step;
        *slot = (radius * angle.cos(), radius * angle.sin());
    }
    vertices
}

/// Even-odd point-in-polygon test for the star's ten-vertex outline.
fn point_in_polygon(x: f64, y: f64, vertices: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let mut previous = vertices.len() - 1;
    for current in 0..vertices.len() {
        let (xi, yi) = vertices[current];
        let (xj, yj) = vertices[previous];
        if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
            inside = !inside;
        }
        previous = current;
    }
    inside
}

/// Draw 3 horizontal bars that stand in for text lines.
#[allow(clippy::too_many_arguments)]
fn draw_text_bars(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f64,
    cy: f64,
    hw: f64,
    hh: f64,
    angle: f64,
    rgb: (u8, u8, u8),
    alpha: u8,
) {
    let (sin, cos) = angle.sin_cos();
    let bar_h = (hh * 0.14).max(1.5);
    let gap = bar_h * 1.7;
    let widths = [0.62, 0.80, 0.48];
    for (i, wf) in widths.iter().enumerate() {
        let bar_w = hw * 2.0 * wf;
        let offset = (i as f64 - 1.0) * gap;
        let bx = cx - sin * offset;
        let by = cy + cos * offset;
        fill_rotated_rect(buf, w, h, bx, by, bar_w / 2.0, bar_h / 2.0, angle, rgb, alpha);
    }
}

/// Decorated placeholder block used for video/image layers until real media
/// decoding lands.
#[allow(clippy::too_many_arguments)]
fn draw_media_block(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f64,
    cy: f64,
    hw: f64,
    hh: f64,
    angle: f64,
    alpha: u8,
    is_video: bool,
) {
    if hw <= 0.0 || hh <= 0.0 {
        return;
    }
    let (sin, cos) = angle.sin_cos();
    let radius = (hw * hw + hh * hh).sqrt().ceil() + 1.0;
    let x0 = (cx - radius).floor().max(0.0) as usize;
    let x1 = (cx + radius).ceil().min(w as f64 - 1.0).max(0.0) as usize;
    let y0 = (cy - radius).floor().max(0.0) as usize;
    let y1 = (cy + radius).ceil().min(h as f64 - 1.0).max(0.0) as usize;
    if x0 > x1 || y0 > y1 {
        return;
    }

    for y in y0..=y1 {
        let row = y * w;
        for x in x0..=x1 {
            let dx = x as f64 + 0.5 - cx;
            let dy = y as f64 + 0.5 - cy;
            let lx = dx * cos + dy * sin;
            let ly = -dx * sin + dy * cos;
            if lx.abs() > hw || ly.abs() > hh {
                continue;
            }
            let u = (lx + hw) / (2.0 * hw);
            let v = (ly + hh) / (2.0 * hh);
            let stripe_on = (((lx / 16.0).floor() as i64) + ((ly / 16.0).floor() as i64)) % 2 == 0;
            let base = 0.08 + 0.14 * v + if stripe_on { 0.035 } else { 0.0 };
            let r = to_u8(base * 0.85 + 0.02);
            let g = to_u8(base * 1.0 + 0.03);
            let b = to_u8(base * 1.25 + 0.05);
            let _ = u;
            blend_pixel(buf, (row + x) * 4, r, g, b, alpha);
        }
    }

    // Centre badge: play triangle for video, mountain glyph box for image.
    let br = (hh * 0.22).min(hw * 0.22).max(4.0);
    if is_video {
        // Right-pointing triangle.
        let mut py = -br;
        while py <= br {
            let half = (1.0 - py.abs() / br) * br * 0.85;
            let px0 = -br * 0.45;
            let px1 = px0 + half * 1.5;
            let mut px = px0;
            while px <= px1 {
                let gx = cx + px * cos - py * sin;
                let gy = cy + px * sin + py * cos;
                plot(buf, w, h, gx, gy, (245, 250, 255), alpha.min(220));
                px += 0.75;
            }
            py += 0.75;
        }
    } else {
        // Simple photo frame glyph.
        fill_rotated_rect(buf, w, h, cx, cy, br, br * 0.72, angle, (235, 242, 250), alpha.min(200));
        fill_rotated_rect(buf, w, h, cx + br * 0.18, cy - br * 0.18, br * 0.30, br * 0.30, angle, (90, 120, 160), alpha.min(220));
    }
}

fn plot(buf: &mut [u8], w: usize, h: usize, x: f64, y: f64, rgb: (u8, u8, u8), alpha: u8) {
    if x < 0.0 || y < 0.0 {
        return;
    }
    let xi = x as usize;
    let yi = y as usize;
    if xi >= w || yi >= h {
        return;
    }
    blend_pixel(buf, (yi * w + xi) * 4, rgb.0, rgb.1, rgb.2, alpha);
}

/// Draw a decoded image inside a (possibly rotated) rectangle. The source is
/// sampled bilinearly and aspect-fitted by the layer bounds set at import.
#[allow(clippy::too_many_arguments)]
fn draw_image_block(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f64,
    cy: f64,
    hw: f64,
    hh: f64,
    angle: f64,
    alpha: u8,
    image: &openflow_media::DecodedImage,
) {
    draw_rgba_block(
        buf, w, h, cx, cy, hw, hh, angle, alpha, image.width, image.height, &image.rgba,
    );
}

/// Draw an RGBA8 buffer scaled into a rotated destination rectangle.
/// Used for both decoded footage and rasterized text masks.
#[allow(clippy::too_many_arguments)]
fn draw_rgba_block(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f64,
    cy: f64,
    hw: f64,
    hh: f64,
    angle: f64,
    alpha: u8,
    iw: u32,
    ih: u32,
    rgba: &[u8],
) {
    if alpha == 0 || hw <= 0.0 || hh <= 0.0 || iw == 0 || ih == 0 {
        return;
    }

    // Fast path for axis-aligned layers (the common case).
    if angle.abs() < 1e-6 {
        let x0 = (cx - hw).floor().max(0.0) as usize;
        let x1 = (cx + hw).ceil().min(w as f64 - 1.0).max(0.0) as usize;
        let y0 = (cy - hh).floor().max(0.0) as usize;
        let y1 = (cy + hh).ceil().min(h as f64 - 1.0).max(0.0) as usize;
        if x0 > x1 || y0 > y1 {
            return;
        }
        let left = cx - hw;
        let top = cy - hh;
        for y in y0..=y1 {
            let row = y * w;
            let v = (y as f64 + 0.5 - top) / (2.0 * hh);
            for x in x0..=x1 {
                let u = (x as f64 + 0.5 - left) / (2.0 * hw);
                let (r, g, b, a) = sample_bilinear(rgba, iw, ih, u, v);
                let out_a = ((a as u32 * alpha as u32) / 255) as u8;
                blend_pixel(buf, (row + x) * 4, r, g, b, out_a);
            }
        }
        return;
    }

    let (sin, cos) = angle.sin_cos();
    let radius = (hw * hw + hh * hh).sqrt().ceil() + 1.0;
    let x0 = (cx - radius).floor().max(0.0) as usize;
    let x1 = (cx + radius).ceil().min(w as f64 - 1.0).max(0.0) as usize;
    let y0 = (cy - radius).floor().max(0.0) as usize;
    let y1 = (cy + radius).ceil().min(h as f64 - 1.0).max(0.0) as usize;
    if x0 > x1 || y0 > y1 {
        return;
    }

    for y in y0..=y1 {
        let row = y * w;
        for x in x0..=x1 {
            let dx = x as f64 + 0.5 - cx;
            let dy = y as f64 + 0.5 - cy;
            let lx = dx * cos + dy * sin;
            let ly = -dx * sin + dy * cos;
            if lx.abs() > hw || ly.abs() > hh {
                continue;
            }
            let u = (lx + hw) / (2.0 * hw);
            let v = (ly + hh) / (2.0 * hh);
            let (r, g, b, a) = sample_bilinear(rgba, iw, ih, u, v);
            let out_a = ((a as u32 * alpha as u32) / 255) as u8;
            blend_pixel(buf, (row + x) * 4, r, g, b, out_a);
        }
    }
}

fn sample_bilinear(
    rgba: &[u8],
    iw: u32,
    ih: u32,
    u: f64,
    v: f64,
) -> (u8, u8, u8, u8) {
    let iw = iw as usize;
    let ih = ih as usize;
    if iw == 0 || ih == 0 || rgba.len() < iw * ih * 4 {
        return (0, 0, 0, 0);
    }

    let fx = u.clamp(0.0, 1.0) * (iw - 1) as f64;
    let fy = v.clamp(0.0, 1.0) * (ih - 1) as f64;
    let x0 = fx.floor() as usize;
    let y0 = fy.floor() as usize;
    let x1 = (x0 + 1).min(iw - 1);
    let y1 = (y0 + 1).min(ih - 1);
    let tx = fx - x0 as f64;
    let ty = fy - y0 as f64;

    let sample = |x: usize, y: usize| -> [f64; 4] {
        let o = (y * iw + x) * 4;
        [
            rgba[o] as f64,
            rgba[o + 1] as f64,
            rgba[o + 2] as f64,
            rgba[o + 3] as f64,
        ]
    };
    let mix = |p: [f64; 4], q: [f64; 4], t: f64| -> [f64; 4] {
        [
            p[0] + (q[0] - p[0]) * t,
            p[1] + (q[1] - p[1]) * t,
            p[2] + (q[2] - p[2]) * t,
            p[3] + (q[3] - p[3]) * t,
        ]
    };

    let top = mix(sample(x0, y0), sample(x1, y0), tx);
    let bottom = mix(sample(x0, y1), sample(x1, y1), tx);
    let out = mix(top, bottom, ty);

    (
        out[0].round().clamp(0.0, 255.0) as u8,
        out[1].round().clamp(0.0, 255.0) as u8,
        out[2].round().clamp(0.0, 255.0) as u8,
        out[3].round().clamp(0.0, 255.0) as u8,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_dashed_outline(
    buf: &mut [u8],
    w: usize,
    h: usize,
    cx: f64,
    cy: f64,
    hw: f64,
    hh: f64,
    angle: f64,
    alpha: u8,
) {
    let (sin, cos) = angle.sin_cos();
    let dash = 10.0;
    let thick = 1.5;
    let mut t = -hw;
    while t < hw {
        let t1 = (t + dash * 0.6).min(hw);
        // top edge (local y = -hh), bottom edge (local y = +hh)
        let mut u = t;
        while u <= t1 {
            for sgn in [-1.0_f64, 1.0] {
                let gx = cx + u * cos - (sgn * hh) * sin;
                let gy = cy + u * sin + (sgn * hh) * cos;
                brush(buf, w, h, gx, gy, thick, (255, 136, 0), alpha.min(200));
            }
            u += 0.9;
        }
        t += dash;
    }
    let mut t = -hh;
    while t < hh {
        let t1 = (t + dash * 0.6).min(hh);
        let mut u = t;
        while u <= t1 {
            for sgn in [-1.0_f64, 1.0] {
                let gx = cx + (sgn * hw) * cos - u * sin;
                let gy = cy + (sgn * hw) * sin + u * cos;
                brush(buf, w, h, gx, gy, thick, (255, 136, 0), alpha.min(200));
            }
            u += 0.9;
        }
        t += dash;
    }
}

#[allow(clippy::too_many_arguments)]
fn brush(buf: &mut [u8], w: usize, h: usize, x: f64, y: f64, size: f64, rgb: (u8, u8, u8), alpha: u8) {
    let r = size.ceil() as isize;
    let xi = x.round() as isize;
    let yi = y.round() as isize;
    for dy in -r..=r {
        for dx in -r..=r {
            let px = xi + dx;
            let py = yi + dy;
            if px < 0 || py < 0 || px >= w as isize || py >= h as isize {
                continue;
            }
            blend_pixel(buf, (py as usize * w + px as usize) * 4, rgb.0, rgb.1, rgb.2, alpha);
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Effects
// ─────────────────────────────────────────────────────────────────────────────

/// Resolve an animated effect parameter for `layer` at `local_time`.
///
/// Tries the layer-attached target first, then the project-effect target, so
/// both `"layerEffect:<id>:<param>"` and `"effect:<id>:<param>"` keyframes are
/// honoured. Returns `None` when neither target has keyframes, letting callers
/// keep the static parameter value.
fn animated_effect_param(
    layer: &Layer,
    effect_id: &str,
    param: &str,
    local_time: f64,
) -> Option<f64> {
    // Most layers animate no generic parameters; skip the key formatting
    // entirely so the static path stays allocation-free.
    if layer.animation.params.is_empty() {
        return None;
    }
    if let Some(value) =
        layer
            .animation
            .sample_param(&format!("layerEffect:{effect_id}:{param}"), local_time)
    {
        return Some(value);
    }
    layer
        .animation
        .sample_param(&format!("effect:{effect_id}:{param}"), local_time)
}

/// Static value of an effect parameter, or `default` when missing/non-numeric.
fn static_effect_param(effect: &ActiveEffect, name: &str, default: f64) -> f64 {
    effect
        .params
        .get(name)
        .and_then(|value| value.as_f64())
        .unwrap_or(default)
}

/// Apply one of a layer's own effects, sampling animated parameters at
/// `local_time` (the same local time used for transform keyframes).
fn apply_effect_pass_for_layer(
    buf: &mut [u8],
    w: usize,
    h: usize,
    effect: &ActiveEffect,
    layer: &Layer,
    local_time: f64,
) {
    apply_effect_pass_with(buf, w, h, effect, local_time, |name, default| {
        animated_effect_param(layer, &effect.effect_id, name, local_time)
            .unwrap_or_else(|| static_effect_param(effect, name, default))
    });
}

/// Apply a layer's enabled effect stack to its isolated buffer.
///
/// The isolated buffer is transparent everywhere the clip does not draw, so a
/// small text or shape layer with a blur would otherwise scan the whole frame
/// several times per pass. When the visible pixels cover less than two thirds
/// of the frame the stack runs on a cropped copy with a margin (so blur and
/// warp passes still sample past the visible edge), and the result is pasted
/// back. Passes are anchored to that crop, so pattern-based effects (pixelate)
/// and centre-based warps (swirl, fisheye) now follow the layer instead of the
/// frame, which is the more useful behaviour for a layer effect.
fn apply_layer_effects(buf: &mut [u8], w: usize, h: usize, layer: &Layer, local_time: f64) {
    let mut any = false;
    for effect in &layer.effects {
        any |= effect.enabled;
    }
    if !any {
        return;
    }

    const MARGIN: usize = 96;
    let cropped = alpha_bounds(buf, w, h)
        .filter(|(_, _, bw, bh)| bw.saturating_mul(*bh).saturating_mul(3) < w * h * 2);
    let Some((bx, by, bw, bh)) = cropped else {
        for effect in &layer.effects {
            if effect.enabled {
                apply_effect_pass_for_layer(buf, w, h, effect, layer, local_time);
            }
        }
        return;
    };

    let x0 = bx.saturating_sub(MARGIN);
    let y0 = by.saturating_sub(MARGIN);
    let x1 = (bx + bw + MARGIN).min(w);
    let y1 = (by + bh + MARGIN).min(h);
    let cw = x1.saturating_sub(x0);
    let ch = y1.saturating_sub(y0);
    if cw == 0 || ch == 0 {
        return;
    }

    let mut crop = vec![0u8; cw * ch * 4];
    for y in 0..ch {
        let src = ((y0 + y) * w + x0) * 4;
        let dst = y * cw * 4;
        crop[dst..dst + cw * 4].copy_from_slice(&buf[src..src + cw * 4]);
    }
    for effect in &layer.effects {
        if effect.enabled {
            apply_effect_pass_for_layer(&mut crop, cw, ch, effect, layer, local_time);
        }
    }
    for y in 0..ch {
        let src = y * cw * 4;
        let dst = ((y0 + y) * w + x0) * 4;
        buf[dst..dst + cw * 4].copy_from_slice(&crop[src..src + cw * 4]);
    }
}

/// Smallest rectangle `(x, y, width, height)` holding every pixel with a
/// non-zero alpha. `None` when the buffer is fully transparent.
fn alpha_bounds(buf: &[u8], w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for y in 0..h {
        let row = y * w * 4;
        for x in 0..w {
            if buf[row + x * 4 + 3] != 0 {
                found = true;
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        }
    }
    if !found {
        return None;
    }
    Some((min_x, min_y, max_x - min_x + 1, max_y - min_y + 1))
}

/// Apply a composition-level effect, sampling animated parameters from the
/// first active layer in this composition that has keyframes for them.
///
/// A project effect has no owning layer, so either a `"effect:<id>:<param>"`
/// or `"layerEffect:<id>:<param>"` curve on any active layer can drive it.
/// Without any curve the static parameter is used, exactly as before.
fn apply_effect_pass_for_comp(
    buf: &mut [u8],
    w: usize,
    h: usize,
    effect: &ActiveEffect,
    layers: &[Layer],
    time_seconds: f64,
) {
    apply_effect_pass_with(buf, w, h, effect, time_seconds, |name, default| {
        for layer in layers {
            if !layer.visible || !layer.enabled {
                continue;
            }
            if time_seconds < layer.start_time || time_seconds > layer.start_time + layer.duration {
                continue;
            }
            let elapsed = time_seconds - layer.start_time;
            if let Some(value) = animated_effect_param(layer, &effect.effect_id, name, elapsed) {
                return value;
            }
        }
        static_effect_param(effect, name, default)
    });
}

/// Shared effect dispatch.
///
/// `get(name, default)` resolves a single parameter; the wrappers above differ
/// only in where animated values come from, so the pass list lives here once.
fn apply_effect_pass_with(
    buf: &mut [u8],
    w: usize,
    h: usize,
    effect: &ActiveEffect,
    time_seconds: f64,
    get: impl Fn(&str, f64) -> f64,
) {
    match effect.effect_id.as_str() {
        "gaussian_blur" => {
            let radius = get("radius", 2.0).round().clamp(0.0, 64.0) as usize;
            apply_blur_pass(buf, w, h, radius);
        }
        "chromatic_aberration" => {
            let offset = get("intensity", get("offset", 2.0)).round().clamp(0.0, 64.0) as usize;
            apply_chromatic_pass(buf, w, h, offset);
        }
        "brightness_contrast" => {
            apply_brightness_contrast(
                buf,
                get("brightness", 0.0),
                get("contrast", 0.0),
            );
        }
        "color_balance" => {
            apply_color_balance(
                buf,
                get("red", 0.0),
                get("green", 0.0),
                get("blue", 0.0),
            );
        }
        "levels" => {
            apply_levels(buf, get("gamma", 1.0), get("min", 0.0), get("max", 1.0));
        }
        "noise" => {
            apply_noise(buf, get("amount", 0.06), get("seed", 1337.0) as u32);
        }
        "sharpen" => {
            apply_sharpen(buf, w, h, get("amount", 0.6));
        }
        "pixelate" => {
            let block = get("block", 8.0).round().clamp(1.0, 256.0) as usize;
            apply_pixelate(buf, w, h, block);
        }
        "glow" => {
            apply_glow(buf, w, h, get("radius", 6.0).round().clamp(0.0, 64.0) as usize, get("amount", 0.55));
        }
        "bloom" => {
            apply_bloom(buf, w, h, get("threshold", 0.7), get("radius", 10.0).round().clamp(0.0, 64.0) as usize, get("amount", 0.5));
        }
        "distort" => {
            apply_distort(buf, w, h, get("strength", 6.0), get("frequency", 24.0));
        }
        "lens_flare" => {
            apply_lens_flare(buf, w, h, get("intensity", 0.6), get("radius", 0.35));
        }
        "curves" => {
            // Drawn curves live in text parameters; projects saved before the
            // curve editor only have the three slider values, so fall back to
            // them when no curve has been stored yet.
            if !apply_curve_effect(buf, effect) {
                apply_curves(
                    buf,
                    get("shadows", 0.0),
                    get("midtones", 0.0),
                    get("highlights", 0.0),
                );
            }
        }
        "lut" => {
            // The `.cube` path is a text parameter; the numeric `amount` slider
            // blends the grade by strength. An unset or unreadable file is a
            // no-op so a moved LUT never blanks the frame.
            let path = effect
                .params
                .get("path")
                .and_then(|value| value.as_str())
                .unwrap_or("")
                .trim();
            if !path.is_empty() {
                if let Some(lut) = crate::lut::load_cached(path) {
                    crate::lut::apply_rgba(buf, get("amount", 1.0) as f32, lut.as_ref());
                }
            }
        }
        "depth_of_field" => {
            apply_depth_of_field(
                buf,
                w,
                h,
                get("focus_x", 0.5),
                get("focus_y", 0.5),
                get("amount", 8.0),
                get("range", 0.35),
            );
        }
        "tilt_shift" => {
            apply_tilt_shift(
                buf,
                w,
                h,
                get("focus", 0.5),
                get("band", 0.15),
                get("amount", 10.0),
            );
        }
        "fish_eye" => {
            apply_fish_eye(buf, w, h, get("strength", 0.5));
        }
        "warp" => {
            apply_warp(
                buf,
                w,
                h,
                get("amount", 2.0),
                get("radius", 0.8),
            );
        }
        // ── Colour adjustments ──
        "saturation" => apply_saturation(buf, get("amount", 0.3)),
        "vibrance" => apply_vibrance(buf, get("amount", 0.3)),
        "hue_rotate" => apply_hue_rotate(buf, get("angle", 30.0)),
        "temperature" => apply_temperature(buf, get("temp", 0.0)),
        "posterize" => apply_posterize(buf, get("levels", 8.0)),
        "invert" => apply_invert(buf, get("amount", 1.0)),
        "grayscale" => apply_grayscale(buf, get("amount", 1.0)),
        "exposure" => apply_exposure(buf, get("ev", 0.0)),
        "sepia" => apply_sepia(buf, get("amount", 0.7)),
        "solarize" => apply_solarize(buf, get("threshold", 0.5)),
        "color_phase" => apply_color_phase(buf, get("amount", 0.5)),
        // ── Stylise ──
        "vignette" => apply_vignette(
            buf,
            w,
            h,
            get("amount", 0.7),
            get("roundness", 0.5),
        ),
        "edge_detect" => apply_edge_detect(buf, w, h, get("amount", 1.0)),
        "emboss" => apply_emboss(buf, w, h, get("amount", 0.7)),
        "threshold" => apply_threshold(buf, get("level", 0.5)),
        "halftone" => apply_halftone(
            buf,
            w,
            h,
            get("dot_size", 6.0),
            get("angle", 45.0),
        ),
        "scanlines" => apply_scanlines(
            buf,
            w,
            h,
            get("thickness", 2.0),
            get("opacity", 0.5),
        ),
        "film_grain" => apply_film_grain(
            buf,
            w,
            h,
            get("amount", 0.15),
            get("size", 2.0),
            get("seed", 1337.0) as u32,
        ),
        "crt" => apply_crt(buf, w, h, get("amount", 0.5)),
        "dither" => apply_dither(buf, w, h, get("amount", 1.0)),
        // ── Composite / distortion ──
        "motion_blur" => apply_motion_blur(
            buf,
            w,
            h,
            get("length", 10.0),
            get("angle", 0.0),
        ),
        "radial_blur" => apply_radial_blur(buf, w, h, get("amount", 0.3)),
        "mirror" => apply_mirror(
            buf,
            w,
            h,
            get("horizontal", 0.0),
            get("vertical", 0.0),
        ),
        "kaleidoscope" => apply_kaleidoscope(
            buf,
            w,
            h,
            get("segments", 8.0),
            get("angle", 0.0),
        ),
        "mosaic" => apply_mosaic(buf, w, h, get("block_size", 16.0)),
        "glass" => apply_glass(
            buf,
            w,
            h,
            get("strength", 6.0),
            get("seed", 1337.0) as u32,
        ),
        "ripple" => apply_ripple(
            buf,
            w,
            h,
            get("amplitude", 8.0),
            get("frequency", 4.0),
            get("phase", 0.0),
        ),
        "twirl" => apply_twirl(
            buf,
            w,
            h,
            get("amount", 1.0),
            get("radius", 0.6),
        ),
        "glitch" => apply_glitch(
            buf,
            w,
            h,
            get("amount", 0.3),
            get("seed", 1337.0) as u32,
        ),
        // ── Beat / time-driven (AbsentMotion-style categories, original passes) ──
        "blink" => apply_blink(
            buf,
            time_seconds,
            get("frequency", 1.0),
            get("amount", 1.0),
        ),
        "pulse_opacity" => apply_pulse_opacity(
            buf,
            time_seconds,
            get("frequency", 1.0),
            get("amount", 0.7),
        ),
        "strobe_flash" => apply_strobe_flash(
            buf,
            time_seconds,
            get("frequency", 2.0),
            get("amount", 0.6),
        ),
        "beat_glow" => {
            let wave = 0.5 + 0.5 * (std::f64::consts::TAU * time_seconds * get("frequency", 1.5)).sin();
            let radius = (get("radius", 10.0) * (0.55 + 0.45 * wave)).round().clamp(0.0, 64.0) as usize;
            apply_glow(buf, w, h, radius, get("amount", 0.6) * (0.35 + 0.65 * wave));
        }
        // ── Move (whole-frame motion approximations) ──
        "oscillate" => {
            let angle = std::f64::consts::TAU * time_seconds * get("frequency", 1.0);
            let amount = get("amount", 14.0);
            apply_frame_shift(buf, w, h, amount * angle.sin(), amount * 0.6 * angle.cos());
        }
        "spin" => apply_rotate(buf, w, h, time_seconds * get("amount", 90.0)),
        // ── Keying ──
        "chroma_key" => apply_chroma_key(
            buf,
            get("red", 0.0),
            get("green", 1.0),
            get("blue", 0.0),
            get("tolerance", 0.3),
            get("feather", 0.2),
        ),
        "luma_key" => apply_luma_key(
            buf,
            get("low", 0.0),
            get("high", 0.4),
            get("feather", 0.1),
            get("invert", 0.0),
        ),
        // ── Colour (ported batch) ──
        "gradient_map" => apply_gradient_map(
            buf,
            [
                get("low_r", 0.02),
                get("low_g", 0.03),
                get("low_b", 0.12),
            ],
            [
                get("high_r", 1.0),
                get("high_g", 0.82),
                get("high_b", 0.55),
            ],
            get("amount", 1.0),
        ),
        "shadow_highlight" => apply_shadow_highlight(
            buf,
            get("shadows", 0.35),
            get("highlights", 0.25),
        ),
        // ── Stylise (ported batch) ──
        "vhs" => apply_vhs(buf, w, h, get("amount", 0.6), get("seed", 1337.0) as u32),
        "datamosh" => apply_datamosh(
            buf,
            w,
            h,
            get("amount", 32.0),
            get("block", 32.0),
            get("seed", 1337.0) as u32,
        ),
        "old_film" => apply_old_film(buf, w, h, get("amount", 0.6), get("seed", 1337.0) as u32),
        // ── Distort / Composite (ported batch) ──
        "spherize" => apply_spherize(buf, w, h, get("strength", 0.6)),
        "tile_repeat" => apply_tile_repeat(
            buf,
            w,
            h,
            get("columns", 3.0),
            get("rows", 2.0),
            get("mirror", 0.0),
        ),
        "opacity" => apply_opacity(buf, get("amount", 1.0)),
        // Recognised presets without a software pass yet: stay no-op instead of
        // erroring so the render loop keeps producing frames.
        _ => {}
    }
}

fn apply_blur_pass(buf: &mut [u8], w: usize, h: usize, radius: usize) {
    if radius == 0 || w == 0 || h == 0 {
        return;
    }
    let mut tmp = vec![0u8; buf.len()];

    // Horizontal pass: buf -> tmp
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let xs = x.saturating_sub(radius);
            let xe = (x + radius).min(w - 1);
            let count = (xe - xs + 1) as u32;
            let mut acc = [0u32; 4];
            for xx in xs..=xe {
                let o = (row + xx) * 4;
                acc[0] += buf[o] as u32;
                acc[1] += buf[o + 1] as u32;
                acc[2] += buf[o + 2] as u32;
                acc[3] += buf[o + 3] as u32;
            }
            let o = (row + x) * 4;
            for c in 0..4 {
                tmp[o + c] = (acc[c] / count) as u8;
            }
        }
    }

    // Vertical pass: tmp -> buf
    for y in 0..h {
        let ys = y.saturating_sub(radius);
        let ye = (y + radius).min(h - 1);
        let count = (ye - ys + 1) as u32;
        for x in 0..w {
            let mut acc = [0u32; 4];
            for yy in ys..=ye {
                let o = (yy * w + x) * 4;
                acc[0] += tmp[o] as u32;
                acc[1] += tmp[o + 1] as u32;
                acc[2] += tmp[o + 2] as u32;
                acc[3] += tmp[o + 3] as u32;
            }
            let o = (y * w + x) * 4;
            for c in 0..4 {
                buf[o + c] = (acc[c] / count) as u8;
            }
        }
    }
}

fn apply_chromatic_pass(buf: &mut [u8], w: usize, h: usize, offset: usize) {
    if offset == 0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    for y in 0..h {
        let row = y * w;
        for x in 0..w {
            let o = (row + x) * 4;
            let rxs = x.saturating_sub(offset);
            let bxs = (x + offset).min(w - 1);
            buf[o] = src[(row + rxs) * 4];
            buf[o + 2] = src[(row + bxs) * 4 + 2];
            // G and A are left untouched.
        }
    }
}

fn apply_brightness_contrast(buf: &mut [u8], brightness: f64, contrast: f64) {
    let b = brightness.clamp(-1.0, 1.0) * 255.0;
    let c = 1.0 + contrast.clamp(-1.0, 1.0);
    for pix in buf.chunks_exact_mut(4) {
        for ch in 0..3 {
            let v = (pix[ch] as f64 + b - 128.0) * c + 128.0;
            pix[ch] = v.clamp(0.0, 255.0) as u8;
        }
    }
}

fn apply_color_balance(buf: &mut [u8], red: f64, green: f64, blue: f64) {
    let dr = red.clamp(-1.0, 1.0) * 255.0;
    let dg = green.clamp(-1.0, 1.0) * 255.0;
    let db = blue.clamp(-1.0, 1.0) * 255.0;
    for pix in buf.chunks_exact_mut(4) {
        pix[0] = (pix[0] as f64 + dr).clamp(0.0, 255.0) as u8;
        pix[1] = (pix[1] as f64 + dg).clamp(0.0, 255.0) as u8;
        pix[2] = (pix[2] as f64 + db).clamp(0.0, 255.0) as u8;
    }
}

fn apply_levels(buf: &mut [u8], gamma: f64, min: f64, max: f64) {
    let lo = min.clamp(0.0, 1.0) * 255.0;
    let hi = (max.clamp(0.0, 1.0) * 255.0).max(lo + 1.0);
    let inv_gamma = if gamma <= 0.01 { 1.0 } else { 1.0 / gamma };
    for pix in buf.chunks_exact_mut(4) {
        for ch in 0..3 {
            let v = (pix[ch] as f64 - lo) / (hi - lo);
            let v = v.clamp(0.0, 1.0).powf(inv_gamma) * 255.0;
            pix[ch] = v as u8;
        }
    }
}

fn apply_noise(buf: &mut [u8], amount: f64, seed: u32) {
    let amount = (amount.clamp(0.0, 1.0) * 255.0) as f64;
    let mut state = seed.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    let mut next = || {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (state >> 8) as f64 / 16_777_216.0 // 0..1
    };
    for pix in buf.chunks_exact_mut(4) {
        let n = (next() - 0.5) * 2.0 * amount;
        for ch in 0..3 {
            pix[ch] = (pix[ch] as f64 + n).clamp(0.0, 255.0) as u8;
        }
    }
}

fn apply_sharpen(buf: &mut [u8], w: usize, h: usize, amount: f64) {
    if w < 3 || h < 3 {
        return;
    }
    let amount = amount.clamp(0.0, 2.0);
    let src = buf.to_vec();
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let o = (y * w + x) * 4;
            for ch in 0..3 {
                let c = src[o + ch] as f64;
                let n = (src[((y - 1) * w + x) * 4 + ch] as f64
                    + src[((y + 1) * w + x) * 4 + ch] as f64
                    + src[(y * w + x - 1) * 4 + ch] as f64
                    + src[(y * w + x + 1) * 4 + ch] as f64)
                    / 4.0;
                let v = c + (c - n) * amount;
                buf[o + ch] = v.clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn apply_pixelate(buf: &mut [u8], w: usize, h: usize, block: usize) {
    if block <= 1 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let mut y = 0;
    while y < h {
        let ye = (y + block).min(h);
        let mut x = 0;
        while x < w {
            let xe = (x + block).min(w);
            let mut acc = [0u64; 4];
            let mut count = 0u64;
            for yy in y..ye {
                for xx in x..xe {
                    let o = (yy * w + xx) * 4;
                    for c in 0..4 {
                        acc[c] += src[o + c] as u64;
                    }
                    count += 1;
                }
            }
            if count > 0 {
                for yy in y..ye {
                    for xx in x..xe {
                        let o = (yy * w + xx) * 4;
                        for c in 0..4 {
                            buf[o + c] = (acc[c] / count) as u8;
                        }
                    }
                }
            }
            x += block;
        }
        y += block;
    }
}

fn apply_glow(buf: &mut [u8], w: usize, h: usize, radius: usize, amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if radius == 0 || amount == 0.0 {
        return;
    }
    let mut glow = buf.to_vec();
    apply_blur_pass(&mut glow, w, h, radius);
    for i in (0..buf.len()).step_by(4) {
        for c in 0..3 {
            let base = buf[i + c] as f64;
            let g = glow[i + c] as f64;
            let screen = 255.0 - (255.0 - base) * (255.0 - g) / 255.0;
            let v = base + (screen - base) * amount;
            buf[i + c] = v.clamp(0.0, 255.0) as u8;
        }
    }
}

fn apply_bloom(buf: &mut [u8], w: usize, h: usize, threshold: f64, radius: usize, amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if radius == 0 || amount == 0.0 {
        return;
    }
    let threshold = threshold.clamp(0.0, 1.0);
    let thr = (threshold * 255.0) as u8;
    let mut glow = buf.to_vec();
    for i in (0..glow.len()).step_by(4) {
        let lum = ((glow[i] as u16 + glow[i + 1] as u16 + glow[i + 2] as u16) / 3) as u8;
        if lum < thr {
            glow[i] = 0;
            glow[i + 1] = 0;
            glow[i + 2] = 0;
        }
    }
    apply_blur_pass(&mut glow, w, h, radius);
    for i in (0..buf.len()).step_by(4) {
        for c in 0..3 {
            let v = buf[i + c] as f64 + glow[i + c] as f64 * amount;
            buf[i + c] = v.clamp(0.0, 255.0) as u8;
        }
    }
}

fn apply_distort(buf: &mut [u8], w: usize, h: usize, strength: f64, frequency: f64) {
    if strength == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let freq = if frequency.abs() < 0.001 { 1.0 } else { frequency };
    for y in 0..h {
        let dx = (y as f64 / freq).sin() * strength;
        for x in 0..w {
            let sx = (x as f64 + dx).round().clamp(0.0, w as f64 - 1.0) as usize;
            let so = (y * w + sx) * 4;
            let o = (y * w + x) * 4;
            buf[o] = src[so];
            buf[o + 1] = src[so + 1];
            buf[o + 2] = src[so + 2];
            buf[o + 3] = src[so + 3];
        }
    }
}

fn apply_lens_flare(buf: &mut [u8], w: usize, h: usize, intensity: f64, radius: f64) {
    if intensity <= 0.0 || w == 0 || h == 0 {
        return;
    }
    let cx = w as f64 * 0.5;
    let cy = h as f64 * 0.5;
    let max_r = radius.clamp(0.05, 1.0) * w.min(h) as f64 * 0.75;
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let d = (dx * dx + dy * dy).sqrt();
            if d >= max_r {
                continue;
            }
            let fall = (1.0 - d / max_r).powi(3) * intensity;
            let o = (y * w + x) * 4;
            for c in 0..3 {
                let add = fall * 255.0 * 0.8;
                buf[o + c] = (buf[o + c] as f64 + add).clamp(0.0, 255.0) as u8;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tonal and lens effects
// ─────────────────────────────────────────────────────────────────────────────

/// Bilinear sample of an RGBA8 buffer at a fractional pixel position.
///
/// Coordinates clamp to the image, so a warp that reaches past the edge reuses
/// the border pixel instead of producing a transparent seam.
fn sample_pixel_bilinear(src: &[u8], w: usize, h: usize, x: f64, y: f64) -> [f64; 4] {
    if w == 0 || h == 0 || src.len() < w * h * 4 {
        return [0.0; 4];
    }
    let x = x.clamp(0.0, (w - 1) as f64);
    let y = y.clamp(0.0, (h - 1) as f64);
    let x0 = x.floor() as usize;
    let y0 = y.floor() as usize;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f64;
    let fy = y - y0 as f64;
    let o00 = (y0 * w + x0) * 4;
    let o10 = (y0 * w + x1) * 4;
    let o01 = (y1 * w + x0) * 4;
    let o11 = (y1 * w + x1) * 4;
    let mut out = [0.0f64; 4];
    for (c, slot) in out.iter_mut().enumerate() {
        let top = src[o00 + c] as f64 * (1.0 - fx) + src[o10 + c] as f64 * fx;
        let bottom = src[o01 + c] as f64 * (1.0 - fx) + src[o11 + c] as f64 * fx;
        *slot = top * (1.0 - fy) + bottom * fy;
    }
    out
}

fn smoothstep(t: f64) -> f64 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Three-way tone curve: lifts or lowers shadows, midtones and highlights.
fn apply_curves(buf: &mut [u8], shadows: f64, midtones: f64, highlights: f64) {
    let shadows = shadows.clamp(-1.0, 1.0);
    let midtones = midtones.clamp(-1.0, 1.0);
    let highlights = highlights.clamp(-1.0, 1.0);
    if shadows == 0.0 && midtones == 0.0 && highlights == 0.0 {
        return;
    }
    let mut lut = [0u8; 256];
    for (index, slot) in lut.iter_mut().enumerate() {
        let x = index as f64 / 255.0;
        // Triangular weights peaking at black, 50% grey and white.
        let ws = (1.0 - x) * (1.0 - x);
        let wm = 4.0 * x * (1.0 - x);
        let wh = x * x;
        let v = x + 0.5 * (shadows * ws + midtones * wm + highlights * wh);
        *slot = (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    for pix in buf.chunks_exact_mut(4) {
        pix[0] = lut[pix[0] as usize];
        pix[1] = lut[pix[1] as usize];
        pix[2] = lut[pix[2] as usize];
    }
}

/// Upper bound on control points accepted from the curve editor. The UI adds
/// one point per double-click, so this only guards against a hand-edited
/// project file.
const MAX_CURVE_POINTS: usize = 32;

/// Parse the `"x,y;x,y;..."` curve format written by the editor.
///
/// Points are clamped to the unit square, sorted by x and de-duplicated;
/// unparseable pairs are skipped. Endpoints are forced to x = 0 and x = 1 so
/// the LUT always covers the whole input range. `None` means "no usable curve"
/// rather than "identity", which lets callers tell the two apart.
fn parse_curve(text: &str) -> Option<Vec<(f64, f64)>> {
    let mut points: Vec<(f64, f64)> = text
        .split(';')
        .filter_map(|pair| {
            let mut parts = pair.split(',');
            let x = parts.next()?.trim().parse::<f64>().ok()?;
            let y = parts.next()?.trim().parse::<f64>().ok()?;
            if !x.is_finite() || !y.is_finite() {
                return None;
            }
            Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
        })
        .take(MAX_CURVE_POINTS)
        .collect();
    if points.len() < 2 {
        return None;
    }
    points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    points.dedup_by(|next, previous| (next.0 - previous.0).abs() < 1e-4);
    if points.len() < 2 {
        return None;
    }
    let (first_x, first_y) = points[0];
    if first_x > 0.0 {
        points.insert(0, (0.0, first_y));
    }
    let (last_x, last_y) = *points.last().unwrap();
    if last_x < 1.0 {
        points.push((1.0, last_y));
    }
    Some(points)
}

/// Sample a monotone cubic (Fritsch-Carlson) interpolation of `points` into an
/// 8-bit lookup table.
///
/// Monotone interpolation matters here: a plain Catmull-Rom spline overshoots
/// on steep segments, which shows up as banding or inverted contrast near the
/// point the user just dragged. Tangents are limited to three times the
/// smaller neighbouring slope, the standard way to keep the curve monotone
/// without flattening it into straight segments.
fn curve_lut(points: &[(f64, f64)]) -> [u8; 256] {
    let count = points.len();
    if count < 2 {
        return std::array::from_fn(|index| index as u8);
    }

    let mut slopes = vec![0.0f64; count - 1];
    for index in 0..count - 1 {
        let width = points[index + 1].0 - points[index].0;
        slopes[index] = if width > 1e-9 {
            (points[index + 1].1 - points[index].1) / width
        } else {
            0.0
        };
    }

    let mut tangents = vec![0.0f64; count];
    tangents[0] = slopes[0];
    tangents[count - 1] = slopes[count - 2];
    for index in 1..count - 1 {
        let before = slopes[index - 1];
        let after = slopes[index];
        let tangent = if before * after <= 0.0 {
            0.0
        } else {
            (before + after) * 0.5
        };
        let limit = 3.0 * before.abs().min(after.abs());
        tangents[index] = tangent.clamp(-limit, limit);
    }

    let mut lut = [0u8; 256];
    let mut segment = 0usize;
    for (index, slot) in lut.iter_mut().enumerate() {
        let x = index as f64 / 255.0;
        while segment + 2 < count && x > points[segment + 1].0 {
            segment += 1;
        }
        let (x0, y0) = points[segment];
        let (x1, y1) = points[segment + 1];
        let width = (x1 - x0).max(1e-9);
        let t = ((x - x0) / width).clamp(0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        let h00 = 2.0 * t3 - 3.0 * t2 + 1.0;
        let h10 = t3 - 2.0 * t2 + t;
        let h01 = -2.0 * t3 + 3.0 * t2;
        let h11 = t3 - t2;
        let y = h00 * y0
            + h10 * width * tangents[segment]
            + h01 * y1
            + h11 * width * tangents[segment + 1];
        *slot = (y.clamp(0.0, 1.0) * 255.0).round() as u8;
    }
    lut
}

/// Read and parse one curve parameter from an effect.
fn curve_text(effect: &ActiveEffect, key: &str) -> Option<Vec<(f64, f64)>> {
    effect
        .params
        .get(key)
        .and_then(|value| value.as_str())
        .and_then(parse_curve)
}

/// Apply the drawn luma/RGB curves if the effect carries any.
///
/// The master curve is applied first and each channel curve is composed with
/// it, so a pixel only goes through one table lookup per channel. Returns
/// `false` when the effect has no stored curve, which tells the dispatcher to
/// use the legacy three-slider pass instead.
fn apply_curve_effect(buf: &mut [u8], effect: &ActiveEffect) -> bool {
    let master = curve_text(effect, "curve");
    let channels = [
        curve_text(effect, "curve_r"),
        curve_text(effect, "curve_g"),
        curve_text(effect, "curve_b"),
    ];
    if master.is_none() && channels.iter().all(Option::is_none) {
        return false;
    }

    let master_lut = master.as_deref().map(curve_lut);
    let mut luts: [[u8; 256]; 3] = [std::array::from_fn(|index| index as u8); 3];
    if let Some(master) = &master_lut {
        luts = [*master, *master, *master];
    }
    for (channel, points) in channels.iter().enumerate() {
        if let Some(points) = points {
            let lut = curve_lut(points);
            luts[channel] = match &master_lut {
                Some(master) => std::array::from_fn(|index| lut[master[index] as usize]),
                None => lut,
            };
        }
    }

    for pixel in buf.chunks_exact_mut(4) {
        pixel[0] = luts[0][pixel[0] as usize];
        pixel[1] = luts[1][pixel[1] as usize];
        pixel[2] = luts[2][pixel[2] as usize];
    }
    true
}

/// Blend a blurred copy back in based on a per-pixel mix factor.
fn mix_blurred(buf: &mut [u8], w: usize, h: usize, blurred: &[u8], mix: impl Fn(usize, usize) -> f64) {
    for y in 0..h {
        for x in 0..w {
            let t = mix(x, y);
            if t <= 0.0 {
                continue;
            }
            let o = (y * w + x) * 4;
            for c in 0..4 {
                let base = buf[o + c] as f64;
                let soft = blurred[o + c] as f64;
                buf[o + c] = (base + (soft - base) * t).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Radial depth-of-field approximation: sharp around `focus`, softer outward.
///
/// Without a depth buffer this fakes focus falloff rather than real depth, but
/// it reads correctly for titles, product shots and background plates.
fn apply_depth_of_field(
    buf: &mut [u8],
    w: usize,
    h: usize,
    focus_x: f64,
    focus_y: f64,
    amount: f64,
    range: f64,
) {
    let radius = amount.clamp(0.0, 64.0).round() as usize;
    if radius == 0 || w == 0 || h == 0 {
        return;
    }
    let mut blurred = buf.to_vec();
    apply_blur_pass(&mut blurred, w, h, radius);

    let cx = focus_x.clamp(0.0, 1.0) * (w - 1) as f64;
    let cy = focus_y.clamp(0.0, 1.0) * (h - 1) as f64;
    let range = range.clamp(0.0, 0.95);
    let scale = (1.0 - range).max(0.05);
    // Distance to a corner is about half the diagonal, so doubling the
    // normalised distance makes the ramp reach the corners of a centred frame.
    let max_d = (w as f64).hypot(h as f64).max(1.0);

    mix_blurred(buf, w, h, &blurred, |x, y| {
        let dx = x as f64 - cx;
        let dy = y as f64 - cy;
        let d = (dx * dx + dy * dy).sqrt() / max_d * 2.0;
        smoothstep((d - range) / scale)
    });
}

/// Miniature-faking tilt shift: a sharp horizontal band, blurred above/below.
fn apply_tilt_shift(
    buf: &mut [u8],
    w: usize,
    h: usize,
    focus: f64,
    band: f64,
    amount: f64,
) {
    let radius = amount.clamp(0.0, 64.0).round() as usize;
    if radius == 0 || w == 0 || h == 0 {
        return;
    }
    let mut blurred = buf.to_vec();
    apply_blur_pass(&mut blurred, w, h, radius);

    let focus = focus.clamp(0.0, 1.0) * h.saturating_sub(1) as f64;
    // `band` is a fraction of the frame height kept sharp either side of focus.
    let band = band.clamp(0.0, 0.5) * h as f64;
    let ramp = band.max(1.0);

    mix_blurred(buf, w, h, &blurred, |_, y| {
        smoothstep(((y as f64 - focus).abs() - band) / ramp)
    });
}

/// Barrel/pincushion lens distortion around the frame centre.
fn apply_fish_eye(buf: &mut [u8], w: usize, h: usize, strength: f64) {
    let strength = strength.clamp(-1.0, 1.0);
    if strength == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let max_r = cx.hypot(cy).max(1.0);
    // Keeps a full-strength setting readable instead of folding the image in.
    const K: f64 = 0.75;

    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let r = (dx * dx + dy * dy).sqrt() / max_r;
            let factor = if strength > 0.0 {
                1.0 / (1.0 + strength * K * r * r)
            } else {
                1.0 + (-strength) * K * r * r
            };
            let sample = sample_pixel_bilinear(&src, w, h, cx + dx * factor, cy + dy * factor);
            let o = (y * w + x) * 4;
            for c in 0..4 {
                buf[o + c] = sample[c].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Swirl warp inside `radius`, strongest at the centre.
fn apply_warp(buf: &mut [u8], w: usize, h: usize, amount: f64, radius: f64) {
    let amount = amount.clamp(-6.0, 6.0);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let max_r = (cx.hypot(cy) * radius.clamp(0.1, 1.5)).max(1.0);

    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let r = (dx * dx + dy * dy).sqrt();
            let inside = (1.0 - r / max_r).max(0.0);
            let angle = amount * inside * inside;
            let (sin, cos) = angle.sin_cos();
            let sx = cx + dx * cos - dy * sin;
            let sy = cy + dx * sin + dy * cos;
            let sample = sample_pixel_bilinear(&src, w, h, sx, sy);
            let o = (y * w + x) * 4;
            for c in 0..4 {
                buf[o + c] = sample[c].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Colour adjustment passes
// ─────────────────────────────────────────────────────────────────────────────

/// HSL helper: RGB [0..1] → hue, saturation, lightness.
fn rgb_to_hsl(r: f64, g: f64, b: f64) -> (f64, f64, f64) {
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let l = (max + min) * 0.5;
    if (max - min).abs() < 1e-9 {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 { d / (2.0 - max - min) } else { d / (max + min) };
    let h = if max == r {
        ((g - b) / d) % 6.0
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    } * 60.0;
    let h = if h < 0.0 { h + 360.0 } else { h };
    (h, s, l)
}

/// HSL → RGB helper.
fn hsl_to_rgb(h: f64, s: f64, l: f64) -> (f64, f64, f64) {
    if s == 0.0 {
        return (l, l, l);
    }
    let q = if l < 0.5 { l * (1.0 + s) } else { l + s - l * s };
    let p = 2.0 * l - q;
    let h = h / 360.0;
    let tr = (h + 1.0 / 3.0) % 1.0;
    let tg = h % 1.0;
    let tb = (h - 1.0 / 3.0).rem_euclid(1.0);
    fn hue_to_rgb(p: f64, q: f64, t: f64) -> f64 {
        let t = if t < 0.0 { t + 1.0 } else if t > 1.0 { t - 1.0 } else { t };
        if t < 1.0 / 6.0 {
            p + (q - p) * 6.0 * t
        } else if t < 0.5 {
            q
        } else if t < 2.0 / 3.0 {
            p + (q - p) * (2.0 / 3.0 - t) * 6.0
        } else {
            p
        }
    }
    (
        hue_to_rgb(p, q, tr),
        hue_to_rgb(p, q, tg),
        hue_to_rgb(p, q, tb),
    )
}

fn apply_saturation(buf: &mut [u8], amount: f64) {
    let amount = amount.clamp(-1.0, 2.0);
    if amount == 0.0 {
        return;
    }
    for pixel in buf.chunks_exact_mut(4) {
        let r = pixel[0] as f64 / 255.0;
        let g = pixel[1] as f64 / 255.0;
        let b = pixel[2] as f64 / 255.0;
        let (h, s, l) = rgb_to_hsl(r, g, b);
        let s2 = if amount > 0.0 {
            s + amount * (1.0 - s)
        } else {
            s * (1.0 + amount)
        }
        .clamp(0.0, 1.0);
        let (r2, g2, b2) = hsl_to_rgb(h, s2, l);
        pixel[0] = (r2 * 255.0).round().clamp(0.0, 255.0) as u8;
        pixel[1] = (g2 * 255.0).round().clamp(0.0, 255.0) as u8;
        pixel[2] = (b2 * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

/// Vibrance: like saturation but protects already-saturated colours (skin tones).
fn apply_vibrance(buf: &mut [u8], amount: f64) {
    let amount = amount.clamp(-1.0, 2.0);
    if amount == 0.0 {
        return;
    }
    for pixel in buf.chunks_exact_mut(4) {
        let r = pixel[0] as f64 / 255.0;
        let g = pixel[1] as f64 / 255.0;
        let b = pixel[2] as f64 / 255.0;
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        let avg = (max + min) * 0.5;
        let s = if avg < 0.5 { (max - min) / (max + min).max(1e-9) } else { (max - min) / (2.0 - max - min).max(1e-9) };
        let scale = 1.0 + amount * (1.0 - s);
        let mid = (r + g + b) / 3.0;
        let r2 = (mid + (r - mid) * scale).clamp(0.0, 1.0);
        let g2 = (mid + (g - mid) * scale).clamp(0.0, 1.0);
        let b2 = (mid + (b - mid) * scale).clamp(0.0, 1.0);
        pixel[0] = (r2 * 255.0).round() as u8;
        pixel[1] = (g2 * 255.0).round() as u8;
        pixel[2] = (b2 * 255.0).round() as u8;
    }
}

fn apply_hue_rotate(buf: &mut [u8], degrees: f64) {
    let degrees = degrees.rem_euclid(360.0);
    if degrees == 0.0 {
        return;
    }
    for pixel in buf.chunks_exact_mut(4) {
        let r = pixel[0] as f64 / 255.0;
        let g = pixel[1] as f64 / 255.0;
        let b = pixel[2] as f64 / 255.0;
        let (h, s, l) = rgb_to_hsl(r, g, b);
        let h2 = (h + degrees).rem_euclid(360.0);
        let (r2, g2, b2) = hsl_to_rgb(h2, s, l);
        pixel[0] = (r2 * 255.0).round().clamp(0.0, 255.0) as u8;
        pixel[1] = (g2 * 255.0).round().clamp(0.0, 255.0) as u8;
        pixel[2] = (b2 * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

/// White balance / colour temperature. Positive = warmer (more red, less blue).
fn apply_temperature(buf: &mut [u8], temp: f64) {
    let temp = temp.clamp(-1.0, 1.0);
    if temp == 0.0 {
        return;
    }
    let r_scale = 1.0 + temp * 0.5;
    let b_scale = 1.0 - temp * 0.5;
    for pixel in buf.chunks_exact_mut(4) {
        pixel[0] = ((pixel[0] as f64 * r_scale).round().clamp(0.0, 255.0)) as u8;
        pixel[2] = ((pixel[2] as f64 * b_scale).round().clamp(0.0, 255.0)) as u8;
    }
}

fn apply_posterize(buf: &mut [u8], levels: f64) {
    let levels = levels.round().clamp(2.0, 32.0) as u32;
    for pixel in buf.chunks_exact_mut(4) {
        for c in 0..3 {
            let v = pixel[c] as f64 / 255.0;
            let quantized = (v * (levels - 1) as f64).round() / (levels - 1) as f64;
            pixel[c] = (quantized * 255.0).round() as u8;
        }
    }
}

fn apply_invert(buf: &mut [u8], amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 {
        return;
    }
    for pixel in buf.chunks_exact_mut(4) {
        for c in 0..3 {
            let v = pixel[c] as f64;
            pixel[c] = (v + (255.0 - v - v) * amount).round().clamp(0.0, 255.0) as u8;
        }
    }
}

fn apply_grayscale(buf: &mut [u8], amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 {
        return;
    }
    for pixel in buf.chunks_exact_mut(4) {
        let luma = pixel[0] as f64 * 0.2126 + pixel[1] as f64 * 0.7152 + pixel[2] as f64 * 0.0722;
        pixel[0] = (pixel[0] as f64 + (luma - pixel[0] as f64) * amount).round().clamp(0.0, 255.0) as u8;
        pixel[1] = (pixel[1] as f64 + (luma - pixel[1] as f64) * amount).round().clamp(0.0, 255.0) as u8;
        pixel[2] = (pixel[2] as f64 + (luma - pixel[2] as f64) * amount).round().clamp(0.0, 255.0) as u8;
    }
}

fn apply_exposure(buf: &mut [u8], ev: f64) {
    let ev = ev.clamp(-3.0, 3.0);
    if ev == 0.0 {
        return;
    }
    let scale = 2.0_f64.powf(ev);
    for pixel in buf.chunks_exact_mut(4) {
        for c in 0..3 {
            pixel[c] = ((pixel[c] as f64 * scale).round().clamp(0.0, 255.0)) as u8;
        }
    }
}

fn apply_sepia(buf: &mut [u8], amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 {
        return;
    }
    for pixel in buf.chunks_exact_mut(4) {
        let r = pixel[0] as f64;
        let g = pixel[1] as f64;
        let b = pixel[2] as f64;
        let r2 = (r * 0.393 + g * 0.769 + b * 0.189).clamp(0.0, 255.0);
        let g2 = (r * 0.349 + g * 0.686 + b * 0.168).clamp(0.0, 255.0);
        let b2 = (r * 0.272 + g * 0.534 + b * 0.131).clamp(0.0, 255.0);
        pixel[0] = (r + (r2 - r) * amount).round().clamp(0.0, 255.0) as u8;
        pixel[1] = (g + (g2 - g) * amount).round().clamp(0.0, 255.0) as u8;
        pixel[2] = (b + (b2 - b) * amount).round().clamp(0.0, 255.0) as u8;
    }
}

fn apply_solarize(buf: &mut [u8], threshold: f64) {
    let threshold = threshold.clamp(0.0, 1.0);
    if threshold == 0.0 {
        return;
    }
    let t = threshold * 255.0;
    for pixel in buf.chunks_exact_mut(4) {
        for c in 0..3 {
            let v = pixel[c] as f64;
            pixel[c] = (if v > t { 255.0 - v } else { v }).round() as u8;
        }
    }
}

/// Shift colour channels relative to each other (RGB split / chromatic aberration).
fn apply_color_phase(buf: &mut [u8], amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 {
        return;
    }
    for pixel in buf.chunks_exact_mut(4) {
        let r = pixel[0] as f64 / 255.0;
        let g = pixel[1] as f64 / 255.0;
        let b = pixel[2] as f64 / 255.0;
        let (h, s, l) = rgb_to_hsl(r, g, b);
        let h2 = (h + amount * 180.0).rem_euclid(360.0);
        let (r2, g2, b2) = hsl_to_rgb(h2, s, l);
        pixel[0] = (r2 * 255.0).round().clamp(0.0, 255.0) as u8;
        pixel[1] = (g2 * 255.0).round().clamp(0.0, 255.0) as u8;
        pixel[2] = (b2 * 255.0).round().clamp(0.0, 255.0) as u8;
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Stylise passes
// ─────────────────────────────────────────────────────────────────────────────

fn apply_vignette(buf: &mut [u8], w: usize, h: usize, amount: f64, roundness: f64) {
    let amount = amount.clamp(0.0, 2.0);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let max_r = (cx * cx + cy * cy).sqrt().max(1.0);
    let roundness = roundness.clamp(0.0, 1.0);

    for y in 0..h {
        for x in 0..w {
            let dx = (x as f64 - cx) / max_r;
            let dy = (y as f64 - cy) / max_r;
            let d = (dx * dx + dy * dy).sqrt();
            let falloff = (d - roundness).max(0.0) / (1.0 - roundness).max(0.01);
            let darken = 1.0 - amount * falloff.clamp(0.0, 1.0);
            let o = (y * w + x) * 4;
            for c in 0..3 {
                buf[o + c] = ((buf[o + c] as f64 * darken).round().clamp(0.0, 255.0)) as u8;
            }
        }
    }
}

/// Sobel edge detection.
fn apply_edge_detect(buf: &mut [u8], w: usize, h: usize, amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 || w < 2 || h < 2 {
        return;
    }
    let src = buf.to_vec();
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let gx = [-1, 0, 1, -2, 0, 2, -1, 0, 1];
            let gy = [-1, -2, -1, 0, 0, 0, 1, 2, 1];
            let mut mx = 0.0_f64;
            let mut my = 0.0_f64;
            for dy in 0..3_i32 {
                for dx in 0..3_i32 {
                    let sx = (x as i32 + dx - 1) as usize;
                    let sy = (y as i32 + dy - 1) as usize;
                    let o = (sy * w + sx) * 4;
                    let luma = src[o] as f64 * 0.2126 + src[o + 1] as f64 * 0.7152 + src[o + 2] as f64 * 0.0722;
                    let idx = (dy * 3 + dx) as usize;
                    mx += luma * gx[idx] as f64;
                    my += luma * gy[idx] as f64;
                }
            }
            let mag = (mx * mx + my * my).sqrt().clamp(0.0, 255.0);
            let o = (y * w + x) * 4;
            let edge = (mag / 1442.0).clamp(0.0, 1.0);
            for c in 0..3 {
                let v = buf[o + c] as f64;
                buf[o + c] = (v + (255.0 * edge - v) * amount).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Emboss / relief.
fn apply_emboss(buf: &mut [u8], w: usize, h: usize, amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 || w < 2 || h < 2 {
        return;
    }
    let src = buf.to_vec();
    for y in 1..h - 1 {
        for x in 1..w - 1 {
            let tl = {
                let o = ((y - 1) * w + (x - 1)) * 4;
                src[o] as f64 * 0.2126 + src[o + 1] as f64 * 0.7152 + src[o + 2] as f64 * 0.0722
            };
            let br = {
                let o = ((y + 1) * w + (x + 1)) * 4;
                src[o] as f64 * 0.2126 + src[o + 1] as f64 * 0.7152 + src[o + 2] as f64 * 0.0722
            };
            let relief = ((tl - br) * 0.5 + 128.0).clamp(0.0, 255.0);
            let o = (y * w + x) * 4;
            for c in 0..3 {
                let v = buf[o + c] as f64;
                buf[o + c] = (v + (relief - v) * amount).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn apply_threshold(buf: &mut [u8], level: f64) {
    let level = level.clamp(0.0, 1.0);
    let t = level * 255.0;
    for pixel in buf.chunks_exact_mut(4) {
        let luma = pixel[0] as f64 * 0.2126 + pixel[1] as f64 * 0.7152 + pixel[2] as f64 * 0.0722;
        let v = if luma > t { 255u8 } else { 0u8 };
        pixel[0] = v;
        pixel[1] = v;
        pixel[2] = v;
    }
}

/// Halftone dot pattern.
fn apply_halftone(buf: &mut [u8], w: usize, h: usize, dot_size: f64, angle: f64) {
    let dot_size = dot_size.clamp(2.0, 32.0);
    if w == 0 || h == 0 {
        return;
    }
    let angle = angle.to_radians();
    let (sin, cos) = angle.sin_cos();
    let src = buf.to_vec();
    for y in 0..h {
        for x in 0..w {
            let rx = x as f64 * cos - y as f64 * sin;
            let ry = x as f64 * sin + y as f64 * cos;
            let cx = (rx / dot_size).round() * dot_size;
            let cy = (ry / dot_size).round() * dot_size;
            let dx = rx - cx;
            let dy = ry - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let max_dist = dot_size * 0.5;
            let o = (y * w + x) * 4;
            let luma = src[o] as f64 * 0.2126 + src[o + 1] as f64 * 0.7152 + src[o + 2] as f64 * 0.0722;
            let dot = if dist < max_dist * (1.0 - luma / 255.0) { 0.0_f64 } else { 1.0 };
            for c in 0..3 {
                buf[o + c] = ((buf[o + c] as f64 * dot).round().clamp(0.0, 255.0)) as u8;
            }
        }
    }
}

fn apply_scanlines(buf: &mut [u8], w: usize, h: usize, thickness: f64, opacity: f64) {
    let thickness = thickness.round().clamp(1.0, 16.0) as usize;
    let opacity = opacity.clamp(0.0, 1.0);
    if opacity == 0.0 || w == 0 || h == 0 {
        return;
    }
    for y in 0..h {
        if (y / thickness) % 2 == 0 {
            let row = y * w * 4;
            for x in 0..w {
                let o = row + x * 4;
                for c in 0..3 {
                    buf[o + c] = ((buf[o + c] as f64 * (1.0 - opacity * 0.5)).round().clamp(0.0, 255.0)) as u8;
                }
            }
        }
    }
}

/// Higher-quality film grain with configurable block size.
fn apply_film_grain(buf: &mut [u8], w: usize, h: usize, amount: f64, size: f64, seed: u32) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    let size = size.clamp(1.0, 8.0);
    let rng = splitmix64(seed as u64);
    for y in 0..h {
        for x in 0..w {
            let gx = (x as f64 / size).floor() as u32;
            let gy = (y as f64 / size).floor() as u32;
            let hash = splitmix64(((gy as u64) << 32) | (gx as u64) ^ rng);
            let grain = ((hash as f64 / u64::MAX as f64) - 0.5) * 2.0 * amount * 128.0;
            let o = (y * w + x) * 4;
            for c in 0..3 {
                buf[o + c] = ((buf[o + c] as f64 + grain).round().clamp(0.0, 255.0)) as u8;
            }
        }
    }
}

/// Quick splitmix64 PRNG.
fn splitmix64(mut state: u64) -> u64 {
    state = state.wrapping_add(0x9e3779b97f4a7c15);
    let mut z = state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
    z ^ (z >> 31)
}

/// CRT / monitor effect: scanlines + slight chromatic shift + vignette.
fn apply_crt(buf: &mut [u8], w: usize, h: usize, amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let max_r = (cx * cx + cy * cy).sqrt().max(1.0);
    for y in 0..h {
        let scanline = if y % 2 == 0 { 0.85 } else { 1.0 };
        for x in 0..w {
            let dx = (x as f64 - cx) / max_r;
            let dy = (y as f64 - cy) / max_r;
            let vignette = 1.0 - amount * 0.4 * (dx * dx + dy * dy).min(1.0);
            // Slight horizontal chromatic shift on red.
            let rx = (x as i32 - (amount * 1.5).round() as i32).max(0).min(w as i32 - 1) as usize;
            let o = (y * w + x) * 4;
            let ro = (y * w + rx) * 4;
            let r = src[ro] as f64 * vignette * scanline;
            let g = src[o + 1] as f64 * vignette * scanline;
            let b = src[o + 2] as f64 * vignette * scanline;
            buf[o] = (r + (src[o] as f64 - r) * (1.0 - amount)).round().clamp(0.0, 255.0) as u8;
            buf[o + 1] = (g + (src[o + 1] as f64 - g) * (1.0 - amount)).round().clamp(0.0, 255.0) as u8;
            buf[o + 2] = (b + (src[o + 2] as f64 - b) * (1.0 - amount)).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Ordered Bayer dithering to 1 bit per channel.
fn apply_dither(buf: &mut [u8], w: usize, h: usize, amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    // 8x8 Bayer matrix, scaled to 0..1.
    const BAYER: [[f64; 8]; 8] = [
        [0.0 / 64.0, 32.0 / 64.0, 8.0 / 64.0, 40.0 / 64.0, 2.0 / 64.0, 34.0 / 64.0, 10.0 / 64.0, 42.0 / 64.0],
        [48.0 / 64.0, 16.0 / 64.0, 56.0 / 64.0, 24.0 / 64.0, 50.0 / 64.0, 18.0 / 64.0, 58.0 / 64.0, 26.0 / 64.0],
        [12.0 / 64.0, 44.0 / 64.0, 4.0 / 64.0, 36.0 / 64.0, 14.0 / 64.0, 46.0 / 64.0, 6.0 / 64.0, 38.0 / 64.0],
        [60.0 / 64.0, 28.0 / 64.0, 52.0 / 64.0, 20.0 / 64.0, 62.0 / 64.0, 30.0 / 64.0, 54.0 / 64.0, 22.0 / 64.0],
        [3.0 / 64.0, 35.0 / 64.0, 11.0 / 64.0, 43.0 / 64.0, 1.0 / 64.0, 33.0 / 64.0, 9.0 / 64.0, 41.0 / 64.0],
        [51.0 / 64.0, 19.0 / 64.0, 59.0 / 64.0, 27.0 / 64.0, 49.0 / 64.0, 17.0 / 64.0, 57.0 / 64.0, 25.0 / 64.0],
        [15.0 / 64.0, 47.0 / 64.0, 7.0 / 64.0, 39.0 / 64.0, 13.0 / 64.0, 45.0 / 64.0, 5.0 / 64.0, 37.0 / 64.0],
        [63.0 / 64.0, 31.0 / 64.0, 55.0 / 64.0, 23.0 / 64.0, 61.0 / 64.0, 29.0 / 64.0, 53.0 / 64.0, 21.0 / 64.0],
    ];
    for y in 0..h {
        for x in 0..w {
            let o = (y * w + x) * 4;
            let threshold = BAYER[y % 8][x % 8];
            for c in 0..3 {
                let v = buf[o + c] as f64 / 255.0;
                let dithered = if v > threshold { 1.0 } else { 0.0 };
                buf[o + c] = ((v + (dithered - v) * amount) * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Composite / distortion passes
// ─────────────────────────────────────────────────────────────────────────────

/// Directional motion blur (box blur along an angle).
fn apply_motion_blur(buf: &mut [u8], w: usize, h: usize, length: f64, angle: f64) {
    let length = length.round().clamp(0.0, 128.0) as usize;
    if length == 0 || w == 0 || h == 0 {
        return;
    }
    let angle = angle.to_radians();
    let (dx, dy) = (angle.cos(), angle.sin());
    let src = buf.to_vec();
    let len_f = length as f64;
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0.0_f64; 4];
            let mut count = 0.0_f64;
            for s in 0..=length {
                let t = s as f64 / len_f - 0.5;
                let sx = (x as f64 + dx * t * len_f).round().clamp(0.0, (w - 1) as f64) as usize;
                let sy = (y as f64 + dy * t * len_f).round().clamp(0.0, (h - 1) as f64) as usize;
                let o = (sy * w + sx) * 4;
                for c in 0..4 {
                    acc[c] += src[o + c] as f64;
                }
                count += 1.0;
            }
            let o = (y * w + x) * 4;
            for c in 0..4 {
                buf[o + c] = (acc[c] / count).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Zoom / radial blur from the centre.
fn apply_radial_blur(buf: &mut [u8], w: usize, h: usize, amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let samples = (amount * 16.0).round().clamp(1.0, 16.0) as usize;
    for y in 0..h {
        for x in 0..w {
            let mut acc = [0.0_f64; 4];
            for s in 0..samples {
                let t = 1.0 + (s as f64 / samples as f64) * amount * 0.5;
                let sx = (cx + (x as f64 - cx) * t).round().clamp(0.0, (w - 1) as f64) as usize;
                let sy = (cy + (y as f64 - cy) * t).round().clamp(0.0, (h - 1) as f64) as usize;
                let o = (sy * w + sx) * 4;
                for c in 0..4 {
                    acc[c] += src[o + c] as f64;
                }
            }
            let o = (y * w + x) * 4;
            for c in 0..4 {
                buf[o + c] = (acc[c] / samples as f64).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Mirror / flip.
fn apply_mirror(buf: &mut [u8], w: usize, h: usize, horizontal: f64, vertical: f64) {
    if w == 0 || h == 0 {
        return;
    }
    let h_on = horizontal.round() as i32 != 0;
    let v_on = vertical.round() as i32 != 0;
    if !h_on && !v_on {
        return;
    }
    let src = buf.to_vec();
    for y in 0..h {
        for x in 0..w {
            let sx = if h_on { w - 1 - x } else { x };
            let sy = if v_on { h - 1 - y } else { y };
            let o = (y * w + x) * 4;
            let so = (sy * w + sx) * 4;
            buf[o] = src[so];
            buf[o + 1] = src[so + 1];
            buf[o + 2] = src[so + 2];
            buf[o + 3] = src[so + 3];
        }
    }
}

/// Kaleidoscope: angular repetition around the centre.
fn apply_kaleidoscope(buf: &mut [u8], w: usize, h: usize, segments: f64, angle: f64) {
    let segments = segments.round().clamp(2.0, 32.0);
    if w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let offset = angle.to_radians();
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let mut a = dy.atan2(dx) - offset;
            let slice = std::f64::consts::TAU / segments;
            a = a.rem_euclid(slice * 2.0);
            if a > slice {
                a = slice * 2.0 - a;
            }
            let r = (dx * dx + dy * dy).sqrt();
            let sx = (cx + r * (a + offset).cos()).round().clamp(0.0, (w - 1) as f64) as usize;
            let sy = (cy + r * (a + offset).sin()).round().clamp(0.0, (h - 1) as f64) as usize;
            let o = (y * w + x) * 4;
            let so = (sy * w + sx) * 4;
            for c in 0..4 {
                buf[o + c] = src[so + c];
            }
        }
    }
}

/// Mosaic: large coloured blocks with optional glass-like overlay.
fn apply_mosaic(buf: &mut [u8], w: usize, h: usize, block_size: f64) {
    let block_size = block_size.round().clamp(2.0, 128.0) as usize;
    if w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    for by in (0..h).step_by(block_size) {
        for bx in (0..w).step_by(block_size) {
            let ex = (bx + block_size).min(w);
            let ey = (by + block_size).min(h);
            let mut acc = [0u64; 4];
            let mut count = 0u64;
            for y in by..ey {
                for x in bx..ex {
                    let o = (y * w + x) * 4;
                    for c in 0..4 {
                        acc[c] += src[o + c] as u64;
                    }
                    count += 1;
                }
            }
            let avg = [
                (acc[0] / count) as u8,
                (acc[1] / count) as u8,
                (acc[2] / count) as u8,
                (acc[3] / count) as u8,
            ];
            for y in by..ey {
                for x in bx..ex {
                    let o = (y * w + x) * 4;
                    buf[o] = avg[0];
                    buf[o + 1] = avg[1];
                    buf[o + 2] = avg[2];
                    buf[o + 3] = avg[3];
                }
            }
        }
    }
}

/// Glass / refractive displacement.
fn apply_glass(buf: &mut [u8], w: usize, h: usize, strength: f64, seed: u32) {
    let strength = strength.clamp(0.0, 32.0);
    if strength == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let mut rng = splitmix64(seed as u64);
    for y in 0..h {
        for x in 0..w {
            let nx = splitmix64(rng) as f64 / u64::MAX as f64 - 0.5;
            rng = splitmix64(rng);
            let ny = splitmix64(rng) as f64 / u64::MAX as f64 - 0.5;
            rng = splitmix64(rng);
            let sx = (x as f64 + nx * strength).round().clamp(0.0, (w - 1) as f64) as usize;
            let sy = (y as f64 + ny * strength).round().clamp(0.0, (h - 1) as f64) as usize;
            let o = (y * w + x) * 4;
            let so = (sy * w + sx) * 4;
            for c in 0..4 {
                buf[o + c] = src[so + c];
            }
        }
    }
}

/// Ripple: concentric sine-wave displacement.
fn apply_ripple(buf: &mut [u8], w: usize, h: usize, amplitude: f64, frequency: f64, phase: f64) {
    let amplitude = amplitude.clamp(0.0, 64.0);
    if amplitude == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let max_r = (cx * cx + cy * cy).sqrt().max(1.0);
    let freq = frequency.clamp(0.5, 20.0);
    let phase = phase.to_radians();
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let r = (dx * dx + dy * dy).sqrt() / max_r;
            let offset = amplitude * (r * freq * std::f64::consts::TAU + phase).sin();
            let factor = 1.0 + offset / max_r;
            let sx = (cx + dx * factor).round().clamp(0.0, (w - 1) as f64) as usize;
            let sy = (cy + dy * factor).round().clamp(0.0, (h - 1) as f64) as usize;
            let o = (y * w + x) * 4;
            let so = (sy * w + sx) * 4;
            for c in 0..4 {
                buf[o + c] = src[so + c];
            }
        }
    }
}

/// Twirl: rotational displacement from centre.
fn apply_twirl(buf: &mut [u8], w: usize, h: usize, amount: f64, radius: f64) {
    let amount = amount.clamp(-4.0, 4.0);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let max_r = (cx.hypot(cy) * radius.clamp(0.1, 1.5)).max(1.0);
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let r = (dx * dx + dy * dy).sqrt();
            let inside = (1.0 - r / max_r).max(0.0);
            let angle = amount * inside * inside;
            let (sin, cos) = angle.sin_cos();
            let sx = (cx + dx * cos - dy * sin).round().clamp(0.0, (w - 1) as f64) as usize;
            let sy = (cy + dx * sin + dy * cos).round().clamp(0.0, (h - 1) as f64) as usize;
            let o = (y * w + x) * 4;
            let so = (sy * w + sx) * 4;
            for c in 0..4 {
                buf[o + c] = src[so + c];
            }
        }
    }
}

/// Glitch: horizontal slice displacement with optional RGB split.
fn apply_glitch(buf: &mut [u8], w: usize, h: usize, amount: f64, seed: u32) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let mut rng = splitmix64(seed as u64);
    let slice_height = (4.0 + (1.0 - amount) * 28.0).round().max(1.0) as usize;
    let max_shift = (amount * w as f64 * 0.3).round() as usize;
    for y_start in (0..h).step_by(slice_height) {
        let y_end = (y_start + slice_height).min(h);
        let shift_x = if amount > 0.0 {
            rng = splitmix64(rng);
            (splitmix64(rng) as f64 / u64::MAX as f64 * max_shift as f64 * 2.0 - max_shift as f64).round() as isize
        } else {
            0
        };
        // RGB split on some slices.
        let r_shift = if amount > 0.3 && splitmix64(rng) % 3 == 0 { (amount * 3.0).round() as isize } else { 0 };
        rng = splitmix64(rng);
        let b_shift = if amount > 0.3 && splitmix64(rng) % 3 == 0 { -(amount * 3.0).round() as isize } else { 0 };
        rng = splitmix64(rng);
        for y in y_start..y_end {
            for x in 0..w {
                let sx = (x as isize + shift_x).clamp(0, w as isize - 1) as usize;
                let o = (y * w + x) * 4;
                let so = (y * w + sx) * 4;
                buf[o] = src[(y * w + (x as isize + shift_x + r_shift).clamp(0, w as isize - 1) as usize) * 4];
                buf[o + 1] = src[so + 1];
                buf[o + 2] = src[(y * w + (x as isize + shift_x + b_shift).clamp(0, w as isize - 1) as usize) * 4 + 2];
                buf[o + 3] = src[so + 3];
            }
        }
    }
}

/// Fade the whole frame by multiplying alpha (useful for opacity fades at the
/// composition level).
fn apply_opacity(buf: &mut [u8], amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    for pixel in buf.chunks_exact_mut(4) {
        pixel[3] = ((pixel[3] as f64 * amount).round().clamp(0.0, 255.0)) as u8;
    }
}

// ── Ported AbsentMotion-style effect batch ───────────────────────────────────
// Original CPU passes modelled on the effect categories AbsentMotion exposes
// (Beat, Move, Keying, Colour, Stylise, Distort, Composite). Time-driven
// passes read the clip-local time threaded through the dispatch above, the
// same clock keyframed parameters use, so preview and export agree.

/// Deterministic 0..1 hash used by the seeded passes (VHS bands, datamosh
/// blocks, film scratches) so a given seed always produces the same frame.
fn effect_hash(seed: u32, a: u32, b: u32) -> f64 {
    let mut s = seed
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add(a.wrapping_mul(0x85EB_CA6B))
        .wrapping_add(b.wrapping_mul(0x27D4_EB2F));
    s ^= s >> 16;
    s = s.wrapping_mul(0x21F0_AAAD);
    s ^= s >> 15;
    (s >> 8) as f64 / 16_777_216.0
}

fn effect_smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    let t = ((x - edge0) / (edge1 - edge0).max(1e-6)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Square-wave blink: fully visible for half of every cycle, dropped to
/// `1 - amount` alpha for the other half (`amount = 1` blinks off entirely).
fn apply_blink(buf: &mut [u8], time: f64, frequency: f64, amount: f64) {
    let freq = frequency.clamp(0.01, 30.0);
    let amount = amount.clamp(0.0, 1.0);
    let phase = (time * freq).fract();
    let factor = if phase < 0.5 { 1.0 } else { 1.0 - amount };
    if factor >= 0.999 {
        return;
    }
    apply_opacity(buf, factor);
}

/// Sinusoidal opacity pulse between `1 - amount` and full opacity.
fn apply_pulse_opacity(buf: &mut [u8], time: f64, frequency: f64, amount: f64) {
    let freq = frequency.clamp(0.01, 30.0);
    let amount = amount.clamp(0.0, 1.0);
    let wave = 0.5 + 0.5 * (std::f64::consts::TAU * time * freq).sin();
    apply_opacity(buf, (1.0 - amount) + amount * wave);
}

/// Periodic white flash at the start of every cycle, blended toward white in
/// proportion to each pixel's alpha so transparent areas stay transparent.
fn apply_strobe_flash(buf: &mut [u8], time: f64, frequency: f64, amount: f64) {
    let freq = frequency.clamp(0.01, 30.0);
    let amount = amount.clamp(0.0, 1.0);
    let phase = (time * freq).fract();
    let width = 0.12;
    if phase >= width {
        return;
    }
    let intensity = amount * (1.0 - phase / width);
    for pixel in buf.chunks_exact_mut(4) {
        let a = pixel[3] as f64 / 255.0;
        let f = intensity * a;
        for c in 0..3 {
            let v = pixel[c] as f64;
            pixel[c] = (v + (255.0 - v) * f).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Shift the whole frame by (`dx`, `dy`) pixels with transparent falloff.
/// Backs the Oscillate pass, which feeds it a circular offset over time.
fn apply_frame_shift(buf: &mut [u8], w: usize, h: usize, dx: f64, dy: f64) {
    if w == 0 || h == 0 {
        return;
    }
    let dx = dx.round() as i32;
    let dy = dy.round() as i32;
    if dx == 0 && dy == 0 {
        return;
    }
    let src = buf.to_vec();
    for y in 0..h as i32 {
        for x in 0..w as i32 {
            let sx = x - dx;
            let sy = y - dy;
            let o = ((y as usize) * w + x as usize) * 4;
            if sx < 0 || sy < 0 || sx >= w as i32 || sy >= h as i32 {
                buf[o..o + 4].copy_from_slice(&[0, 0, 0, 0]);
            } else {
                let so = ((sy as usize) * w + sx as usize) * 4;
                buf[o..o + 4].copy_from_slice(&src[so..so + 4]);
            }
        }
    }
}

/// Rotate the frame about its centre by `angle_deg` (nearest neighbour,
/// transparent where the inverse map leaves the frame). Backs Spin.
fn apply_rotate(buf: &mut [u8], w: usize, h: usize, angle_deg: f64) {
    if w == 0 || h == 0 {
        return;
    }
    let angle = angle_deg.to_radians();
    let turns = (angle / std::f64::consts::TAU).fract();
    if turns.abs() < 1e-9 {
        return;
    }
    let (sin, cos) = angle.sin_cos();
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let sx = (cx + dx * cos + dy * sin).round() as i32;
            let sy = (cy - dx * sin + dy * cos).round() as i32;
            let o = (y * w + x) * 4;
            if sx < 0 || sy < 0 || sx >= w as i32 || sy >= h as i32 {
                buf[o..o + 4].copy_from_slice(&[0, 0, 0, 0]);
            } else {
                let so = ((sy as usize) * w + sx as usize) * 4;
                buf[o..o + 4].copy_from_slice(&src[so..so + 4]);
            }
        }
    }
}

/// Key out pixels close to a target colour: alpha fades to zero inside
/// `tolerance` and back to full over the `feather` band outside it.
fn apply_chroma_key(buf: &mut [u8], r: f64, g: f64, b: f64, tolerance: f64, feather: f64) {
    let kr = r.clamp(0.0, 1.0) * 255.0;
    let kg = g.clamp(0.0, 1.0) * 255.0;
    let kb = b.clamp(0.0, 1.0) * 255.0;
    let tol = tolerance.clamp(0.0, 1.0);
    let feather = feather.clamp(0.0, 1.0).max(0.001);
    for pixel in buf.chunks_exact_mut(4) {
        let dr = (pixel[0] as f64 - kr) / 255.0;
        let dg = (pixel[1] as f64 - kg) / 255.0;
        let db = (pixel[2] as f64 - kb) / 255.0;
        let dist = (dr * dr + dg * dg + db * db).sqrt() / 3.0_f64.sqrt();
        let factor = effect_smoothstep(tol, tol + feather, dist);
        pixel[3] = ((pixel[3] as f64 * factor).round().clamp(0.0, 255.0)) as u8;
    }
}

/// Key out a luminance band `[low, high]` (e.g. pure blacks), optionally
/// inverted so only that band stays visible.
fn apply_luma_key(buf: &mut [u8], low: f64, high: f64, feather: f64, invert: f64) {
    let lo = low.clamp(0.0, 1.0);
    let hi = high.clamp(0.0, 1.0).max(lo + 0.001);
    let feather = feather.clamp(0.0, 1.0).max(0.001);
    let inverted = invert >= 0.5;
    for pixel in buf.chunks_exact_mut(4) {
        let lum = (0.2126 * pixel[0] as f64 + 0.7152 * pixel[1] as f64 + 0.0722 * pixel[2] as f64)
            / 255.0;
        let outside = if lum < lo {
            lo - lum
        } else if lum > hi {
            lum - hi
        } else {
            0.0
        };
        let mut factor = effect_smoothstep(0.0, feather, outside);
        if inverted {
            factor = 1.0 - factor;
        }
        pixel[3] = ((pixel[3] as f64 * factor).round().clamp(0.0, 255.0)) as u8;
    }
}

/// Remap luminance onto a two-colour gradient (duotone when the stops are
/// chosen that way), blended over the original by `amount`.
fn apply_gradient_map(buf: &mut [u8], low: [f64; 3], high: [f64; 3], amount: f64) {
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 {
        return;
    }
    let lo: [f64; 3] = [
        low[0].clamp(0.0, 1.0),
        low[1].clamp(0.0, 1.0),
        low[2].clamp(0.0, 1.0),
    ];
    let hi: [f64; 3] = [
        high[0].clamp(0.0, 1.0),
        high[1].clamp(0.0, 1.0),
        high[2].clamp(0.0, 1.0),
    ];
    for pixel in buf.chunks_exact_mut(4) {
        let lum = (0.2126 * pixel[0] as f64 + 0.7152 * pixel[1] as f64 + 0.0722 * pixel[2] as f64)
            / 255.0;
        for c in 0..3 {
            let mapped = (lo[c] + (hi[c] - lo[c]) * lum) * 255.0;
            let v = pixel[c] as f64;
            pixel[c] = (v + (mapped - v) * amount).round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// Lift crushed shadows and/or roll off highlights with opposed gammas,
/// weighted toward the dark/light ends so midtones barely move.
fn apply_shadow_highlight(buf: &mut [u8], shadows: f64, highlights: f64) {
    let gs = (1.0 - shadows.clamp(-1.0, 1.0) * 0.7).clamp(0.15, 4.0);
    let gh = (1.0 + highlights.clamp(-1.0, 1.0) * 0.7).clamp(0.15, 4.0);
    for pixel in buf.chunks_exact_mut(4) {
        for c in 0..3 {
            let v = pixel[c] as f64 / 255.0;
            let ws = (1.0 - 2.0 * v).clamp(0.0, 1.0);
            let wh = (2.0 * v - 1.0).clamp(0.0, 1.0);
            let lifted = v.powf(gs);
            let rolled = v.powf(gh);
            let nv = v + ws * (lifted - v) + wh * (rolled - v);
            pixel[c] = (nv.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
}

/// VHS flavour: per-band horizontal tearing, RGB channel splitting, a dark
/// tracking line and a partial desaturation, all scaled by `amount`.
fn apply_vhs(buf: &mut [u8], w: usize, h: usize, amount: f64, seed: u32) {
    if w == 0 || h == 0 {
        return;
    }
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 {
        return;
    }
    let src = buf.to_vec();
    let chroma = (amount * 3.0).round() as i32;
    let band_h = 18usize;
    let track_y = (effect_hash(seed, 77, 31) * h as f64) as usize;
    let clamp_x = |x: i32| x.clamp(0, w as i32 - 1) as usize;
    for y in 0..h {
        let band = (y / band_h) as u32;
        let shift = ((effect_hash(seed, band, 5) - 0.5) * 2.0 * amount * 28.0).round() as i32;
        let darken = if y.abs_diff(track_y) <= 2 { 1.0 - amount * 0.45 } else { 1.0 };
        for x in 0..w {
            let xi = x as i32;
            let o = (y * w + x) * 4;
            let r = src[(y * w + clamp_x(xi + shift + chroma)) * 4] as f64;
            let g = src[(y * w + clamp_x(xi + shift)) * 4 + 1] as f64;
            let b = src[(y * w + clamp_x(xi + shift - chroma)) * 4 + 2] as f64;
            let lum = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let desat = amount * 0.3;
            let channels = [r, g, b];
            for c in 0..3 {
                let v = channels[c] + (lum - channels[c]) * desat;
                buf[o + c] = (v * darken).round().clamp(0.0, 255.0) as u8;
            }
            buf[o + 3] = src[o + 3];
        }
    }
}

/// Datamosh-style block displacement: every `block`-sized cell slides
/// horizontally by a seeded amount (some also slip vertically), smearing
/// the frame into codec-error ribbons.
fn apply_datamosh(buf: &mut [u8], w: usize, h: usize, amount: f64, block: f64, seed: u32) {
    if w == 0 || h == 0 {
        return;
    }
    let amount = amount.clamp(0.0, 512.0);
    if amount == 0.0 {
        return;
    }
    let block = block.round().clamp(4.0, 256.0) as usize;
    let src = buf.to_vec();
    for by in 0..h.div_ceil(block) {
        for bx in 0..w.div_ceil(block) {
            let dx = ((effect_hash(seed, bx as u32, by as u32) - 0.5) * 2.0 * amount).round() as i32;
            let hv = effect_hash(seed, by as u32, (bx as u32) ^ 0x9E37);
            let dy = if hv > 0.75 {
                (((hv - 0.75) * 4.0 - 0.5) * amount * 0.5).round() as i32
            } else {
                0
            };
            let y0 = by * block;
            let y1 = ((by + 1) * block).min(h);
            let x0 = bx * block;
            let x1 = ((bx + 1) * block).min(w);
            for y in y0..y1 {
                let sy = (y as i32 + dy).clamp(0, h as i32 - 1) as usize;
                for x in x0..x1 {
                    let sx = (x as i32 + dx).clamp(0, w as i32 - 1) as usize;
                    let o = (y * w + x) * 4;
                    let so = (sy * w + sx) * 4;
                    buf[o..o + 4].copy_from_slice(&src[so..so + 4]);
                }
            }
        }
    }
}

/// Aged-film composite: sepia tint, grain, seeded vertical scratches and
/// darkened edges, all scaled together by `amount`.
fn apply_old_film(buf: &mut [u8], w: usize, h: usize, amount: f64, seed: u32) {
    if w == 0 || h == 0 {
        return;
    }
    let amount = amount.clamp(0.0, 1.0);
    if amount == 0.0 {
        return;
    }
    apply_sepia(buf, amount * 0.5);
    apply_noise(buf, amount * 0.10, seed);
    // Vertical scratches at seeded columns.
    for x in 0..w {
        if effect_hash(seed, x as u32, 4242) >= amount * 0.10 {
            continue;
        }
        let lighten = effect_hash(seed, x as u32, 777) > 0.5;
        let target = if lighten { 255.0 } else { 0.0 };
        let f = amount * 0.45;
        for y in 0..h {
            let o = (y * w + x) * 4;
            for c in 0..3 {
                let v = buf[o + c] as f64;
                buf[o + c] = (v + (target - v) * f).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    // Darken toward the corners.
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let max_r = cx.hypot(cy).max(1.0);
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let r = (dx * dx + dy * dy).sqrt() / max_r;
            let edge = (r - 0.55).clamp(0.0, 1.0);
            if edge == 0.0 {
                continue;
            }
            let factor = 1.0 - amount * 0.45 * edge;
            let o = (y * w + x) * 4;
            for c in 0..3 {
                buf[o + c] = ((buf[o + c] as f64) * factor).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Spherize: radial remap that bulges (`strength > 0`) or pinches the
/// centre of the frame, leaving the corners untouched.
fn apply_spherize(buf: &mut [u8], w: usize, h: usize, strength: f64) {
    let strength = strength.clamp(-0.9, 2.0);
    if strength == 0.0 || w == 0 || h == 0 {
        return;
    }
    let src = buf.to_vec();
    let cx = (w - 1) as f64 * 0.5;
    let cy = (h - 1) as f64 * 0.5;
    let radius = ((w.min(h) as f64) * 0.5).max(1.0);
    let exponent = (1.0 / (1.0 + strength)).clamp(0.3, 5.0);
    for y in 0..h {
        for x in 0..w {
            let dx = x as f64 - cx;
            let dy = y as f64 - cy;
            let r = (dx * dx + dy * dy).sqrt() / radius;
            let (sx, sy) = if r >= 1.0 || r < 1e-6 {
                (x as f64, y as f64)
            } else {
                let scale = r.powf(exponent) / r;
                (cx + dx * scale, cy + dy * scale)
            };
            let sample = sample_pixel_bilinear(&src, w, h, sx, sy);
            let o = (y * w + x) * 4;
            for c in 0..4 {
                buf[o + c] = sample[c].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// Repeat the frame into a `columns × rows` tile grid, optionally mirroring
/// alternate tiles so the pattern seams line up.
fn apply_tile_repeat(buf: &mut [u8], w: usize, h: usize, columns: f64, rows: f64, mirror: f64) {
    if w == 0 || h == 0 {
        return;
    }
    let cols = columns.round().clamp(1.0, 16.0) as usize;
    let rows = rows.round().clamp(1.0, 16.0) as usize;
    if cols == 1 && rows == 1 {
        return;
    }
    let mirror = mirror >= 0.5;
    let src = buf.to_vec();
    let tile_w = w as f64 / cols as f64;
    let tile_h = h as f64 / rows as f64;
    for y in 0..h {
        let gy = ((y as f64 / tile_h).floor() as usize).min(rows - 1);
        let mut v = (y as f64 - gy as f64 * tile_h) / tile_h;
        if mirror && gy % 2 == 1 {
            v = 1.0 - v;
        }
        let sy = v * (h - 1) as f64;
        for x in 0..w {
            let gx = ((x as f64 / tile_w).floor() as usize).min(cols - 1);
            let mut u = (x as f64 - gx as f64 * tile_w) / tile_w;
            if mirror && gx % 2 == 1 {
                u = 1.0 - u;
            }
            let sx = u * (w - 1) as f64;
            let sample = sample_pixel_bilinear(&src, w, h, sx, sy);
            let o = (y * w + x) * 4;
            for c in 0..4 {
                buf[o + c] = sample[c].round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// PNG encoding (RGBA8, filter 0, zlib/deflate)
// ─────────────────────────────────────────────────────────────────────────────

fn encode_png(rgba: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out: Vec<u8> = Vec::with_capacity(rgba.len() / 2 + 1024);

    // PNG signature
    out.write_all(b"\x89PNG\r\n\x1a\n")?;

    // IHDR
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // colour type: RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter method
    ihdr.push(0); // interlace
    write_chunk(&mut out, b"IHDR", &ihdr)?;

    // IDAT: one filter byte (0 = None) per scanline.
    let w = width as usize;
    let row_bytes = w * 4;
    let mut raw = Vec::with_capacity((row_bytes + 1) * height as usize);
    for y in 0..height as usize {
        raw.push(0);
        let start = y * row_bytes;
        raw.extend_from_slice(&rgba[start..start + row_bytes]);
    }
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(&raw)?;
    let compressed = enc.finish()?;
    write_chunk(&mut out, b"IDAT", &compressed)?;

    // IEND
    write_chunk(&mut out, b"IEND", &[])?;

    Ok(out)
}

fn write_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) -> std::io::Result<()> {
    out.write_all(&(data.len() as u32).to_be_bytes())?;
    out.write_all(chunk_type)?;
    out.write_all(data)?;
    let crc = crc32_parts(&[chunk_type, data]);
    out.write_all(&crc.to_be_bytes())?;
    Ok(())
}

fn crc32_parts(parts: &[&[u8]]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
        *slot = c;
    }
    let mut crc: u32 = 0xFFFF_FFFF;
    for part in parts {
        for &byte in *part {
            crc = table[((crc ^ byte as u32) & 0xFF) as usize] ^ (crc >> 8);
        }
    }
    !crc
}

fn base64_encode(data: &[u8]) -> String {
    const CHARS: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 {
            CHARS[((triple >> 6) & 0x3F) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            CHARS[(triple & 0x3F) as usize] as char
        } else {
            '='
        });
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Colour helpers
// ─────────────────────────────────────────────────────────────────────────────

fn hex_color(s: &str) -> Option<(f64, f64, f64)> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 && s.len() != 8 {
        return None;
    }
    let r = u32::from_str_radix(&s[0..2], 16).ok()? as f64 / 255.0;
    let g = u32::from_str_radix(&s[2..4], 16).ok()? as f64 / 255.0;
    let b = u32::from_str_radix(&s[4..6], 16).ok()? as f64 / 255.0;
    Some((r, g, b))
}

#[inline]
fn to_u8(v: f64) -> u8 {
    (v.clamp(0.0, 1.0) * 255.0).round() as u8
}

#[inline]
fn lerp(a: f64, b: f64, t: f64) -> f64 {
    a + (b - a) * t
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_empty_project_returns_png() {
        let p = Project::new("Test");
        let data = render_frame(&p, 0.0).expect("render should succeed");
        assert!(data.starts_with("data:image/png;base64,"));
        assert!(data.len() > 100);
    }

    #[test]
    fn render_with_shape_layer_returns_png() {
        let mut p = Project::new("Test");
        p.composition.width = 64;
        p.composition.height = 36;
        let mut layer = Layer::new("Box", LayerType::Shape);
        layer.width = 32.0;
        layer.height = 18.0;
        layer.x = 32.0;
        layer.y = 18.0;
        layer.fill = Some("#ff8800".to_string());
        p.layers.push(layer);
        let data = render_frame(&p, 0.5).expect("render should succeed");
        assert!(data.starts_with("data:image/png;base64,"));
    }

    #[test]
    fn base64_padding_is_correct() {
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
    }

    #[test]
    fn alpha_bounds_reports_the_visible_rectangle() {
        // 4x3 frame, opaque 2x2 block at (1, 1).
        let mut buf = vec![0u8; 4 * 3 * 4];
        for y in 1..3 {
            for x in 1..3 {
                let index = (y * 4 + x) * 4;
                buf[index + 3] = 255;
            }
        }
        assert_eq!(alpha_bounds(&buf, 4, 3), Some((1, 1, 2, 2)));
        assert_eq!(alpha_bounds(&vec![0u8; 4 * 3 * 4], 4, 3), None);
    }

    #[test]
    fn layer_effects_leave_a_transparent_buffer_untouched() {
        let layer = Layer::new("Empty", LayerType::Shape);
        let mut buf = vec![0u8; 8 * 8 * 4];
        apply_layer_effects(&mut buf, 8, 8, &layer, 0.0);
        assert!(buf.iter().all(|value| *value == 0));
    }

    #[test]
    fn parse_curve_sorts_clamps_and_skips_junk() {
        let points = parse_curve(" 1,1 ; 0.5,0.75; junk; -0.2,2 ").expect("curve should parse");
        assert_eq!(points.first(), Some(&(0.0, 1.0)));
        assert_eq!(points.last(), Some(&(1.0, 1.0)));
        assert!(points.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert!(parse_curve("0,0").is_none());
        assert!(parse_curve("not a curve").is_none());
    }

    #[test]
    fn identity_curve_maps_every_level_to_itself() {
        let lut = curve_lut(&[(0.0, 0.0), (1.0, 1.0)]);
        for index in 0..256 {
            assert_eq!(lut[index] as usize, index);
        }
    }

    #[test]
    fn curve_lut_is_monotone_and_lifts_the_midpoint() {
        let lut = curve_lut(&[(0.0, 0.0), (0.5, 0.8), (1.0, 1.0)]);
        assert!(lut.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(lut[0], 0);
        assert_eq!(lut[255], 255);
        assert!(
            lut[128] > 190,
            "midpoint should be lifted to ~204, got {}",
            lut[128]
        );
    }

    #[test]
    fn channel_curves_leave_other_channels_and_alpha_alone() {
        let mut effect = ActiveEffect {
            id: Default::default(),
            effect_id: "curves".to_string(),
            params: std::collections::HashMap::new(),
            enabled: true,
        };
        effect.params.insert(
            "curve_r".to_string(),
            serde_json::Value::String("0,0;0.5,1;1,1".to_string()),
        );
        let mut buf = vec![64u8, 64, 64, 255];
        assert!(apply_curve_effect(&mut buf, &effect));
        assert!(buf[0] > 64, "red channel should be lifted");
        assert_eq!(buf[1], 64);
        assert_eq!(buf[2], 64);
        assert_eq!(buf[3], 255);
    }

    #[test]
    fn curves_without_stored_text_return_false_for_legacy_fallback() {
        let effect = ActiveEffect {
            id: Default::default(),
            effect_id: "curves".to_string(),
            params: std::collections::HashMap::new(),
            enabled: true,
        };
        let mut buf = vec![10u8, 20, 30, 255];
        assert!(!apply_curve_effect(&mut buf, &effect));
        assert_eq!(buf, vec![10, 20, 30, 255]);
    }

    #[test]
    fn curves_lift_shadows_without_clipping_white() {
        let mut buf = vec![0u8, 0, 0, 255, 255, 255, 255, 255];
        apply_curves(&mut buf, 0.5, 0.0, 0.0);
        assert!(buf[0] > 0, "black should lift");
        assert_eq!(buf[4], 255, "white stays white");
    }

    #[test]
    fn fish_eye_keeps_the_frame_centre_fixed() {
        let (w, h) = (9usize, 9usize);
        let mut buf = vec![0u8; w * h * 4];
        let centre = ((h / 2) * w + w / 2) * 4;
        buf[centre] = 200;
        buf[centre + 1] = 100;
        buf[centre + 2] = 50;
        buf[centre + 3] = 255;
        apply_fish_eye(&mut buf, w, h, 0.6);
        assert_eq!(buf[centre], 200);
        assert_eq!(buf[centre + 1], 100);
        assert_eq!(buf[centre + 2], 50);
    }

    #[test]
    fn depth_of_field_leaves_the_focus_point_sharp() {
        let (w, h) = (17usize, 17usize);
        let mut buf = vec![0u8; w * h * 4];
        for (index, pix) in buf.chunks_exact_mut(4).enumerate() {
            pix[0] = if index == 8 * w + 8 { 255 } else { 0 };
            pix[3] = 255;
        }
        apply_depth_of_field(&mut buf, w, h, 0.5, 0.5, 4.0, 0.5);
        assert_eq!(buf[(8 * w + 8) * 4], 255);
    }

    #[test]
    fn normal_blend_matches_source_over() {
        let src = [50u8, 60, 70, 128];
        let mut source_over = [100u8, 150, 200, 255];
        let mut blended = source_over;
        composite_layer_buffer(&mut source_over, &src);
        composite_layer_buffer_blend(&mut blended, &src, &BlendMode::Normal);
        assert_eq!(source_over, blended);
    }

    #[test]
    fn multiply_and_screen_match_w3c_channels() {
        assert!((blend_channel(&BlendMode::Multiply, 0.5, 0.5) - 0.25).abs() < 1e-9);
        assert!((blend_channel(&BlendMode::Screen, 0.5, 0.5) - 0.75).abs() < 1e-9);
        assert!((blend_channel(&BlendMode::Multiply, 0.8, 0.25) - 0.2).abs() < 1e-9);
        assert!((blend_channel(&BlendMode::Screen, 0.8, 0.25) - 0.85).abs() < 1e-9);
    }

    #[test]
    fn multiply_composite_over_opaque_backdrop_is_exact() {
        let mut buf = [200u8, 100, 50, 255];
        let src = [128u8, 128, 128, 255];
        composite_layer_buffer_blend(&mut buf, &src, &BlendMode::Multiply);
        assert_eq!(buf, [100, 50, 25, 255]);
    }

    #[test]
    fn non_separable_modes_return_finite_values() {
        let cb = [0.85, 0.2, 0.1];
        let cs = [0.1, 0.7, 0.35];
        for mode in [
            BlendMode::Hue,
            BlendMode::Saturation,
            BlendMode::Color,
            BlendMode::Luminosity,
        ] {
            let out = blend_rgb(&mode, cb, cs);
            for channel in out {
                assert!(channel.is_finite(), "blend channel should be finite");
                assert!((0.0..=1.0).contains(&channel));
            }
        }
    }

    #[test]
    fn animated_effect_param_prefers_layer_target_and_interpolates() {
        use openflow_core::{EasingType, Keyframe};

        let linear = |time: f64, value: f64| Keyframe {
            time,
            value,
            easing: EasingType::Linear,
        };

        let mut layer = Layer::new("L", LayerType::Shape);
        layer
            .animation
            .param_keyframes_mut("layerEffect:blur:radius")
            .push(linear(0.0, 4.0));
        layer
            .animation
            .param_keyframes_mut("effect:blur:radius")
            .push(linear(0.0, 8.0));
        // The layer-attached target wins when both are present.
        assert_eq!(animated_effect_param(&layer, "blur", "radius", 5.0), Some(4.0));
        // Unknown parameters/targets return None so the static value is kept.
        assert_eq!(animated_effect_param(&layer, "blur", "amount", 0.0), None);
        assert_eq!(animated_effect_param(&layer, "glow", "radius", 0.0), None);

        let mut project_layer = Layer::new("P", LayerType::Shape);
        project_layer
            .animation
            .param_keyframes_mut("effect:glow:radius")
            .push(linear(0.0, 6.0));
        project_layer
            .animation
            .param_keyframes_mut("effect:glow:radius")
            .push(linear(2.0, 10.0));
        assert_eq!(
            animated_effect_param(&project_layer, "glow", "radius", 1.0),
            Some(8.0)
        );
    }

    #[test]
    fn static_effect_param_falls_back_to_default() {
        let effect = ActiveEffect {
            id: Default::default(),
            effect_id: "gaussian_blur".to_string(),
            params: std::collections::HashMap::new(),
            enabled: true,
        };
        assert_eq!(static_effect_param(&effect, "radius", 2.0), 2.0);
    }

    #[test]
    fn chroma_key_removes_matching_colour() {
        // Pure green is keyed out at the default tolerance; red survives.
        let mut buf = vec![0u8, 255, 0, 255, 255, 0, 0, 255];
        apply_chroma_key(&mut buf, 0.0, 1.0, 0.0, 0.3, 0.2);
        assert_eq!(buf[3], 0);
        assert_eq!(buf[7], 255);
    }

    #[test]
    fn gradient_map_sends_black_to_low_colour() {
        let mut buf = vec![0u8, 0, 0, 255, 255, 255, 255, 255];
        apply_gradient_map(&mut buf, [0.0, 0.0, 0.5], [1.0, 0.0, 0.0], 1.0);
        assert_eq!(&buf[0..3], &[0, 0, 128]);
        assert_eq!(&buf[4..7], &[255, 0, 0]);
    }

    #[test]
    fn blink_drops_alpha_on_off_half_cycle() {
        let mut on_buf = vec![10u8, 20, 30, 200];
        apply_blink(&mut on_buf, 0.1, 1.0, 1.0);
        assert_eq!(on_buf[3], 200);
        let mut off_buf = vec![10u8, 20, 30, 200];
        apply_blink(&mut off_buf, 0.6, 1.0, 1.0);
        assert_eq!(off_buf[3], 0);
    }

    #[test]
    fn tile_repeat_mirrors_alternate_columns() {
        // 4x1 frame [black, white, black, white]; two mirrored columns make
        // the second tile a flipped copy: white, black.
        let mut buf = vec![
            0u8, 0, 0, 255, 255, 255, 255, 255, 0, 0, 0, 255, 255, 255, 255, 255,
        ];
        apply_tile_repeat(&mut buf, 4, 1, 2.0, 1.0, 1.0);
        assert_eq!(buf[8], 255);
        assert!(buf[12] > 100, "mirrored edge should blend, got {}", buf[12]);
    }

    #[test]
    fn shape_type_falls_back_to_rectangle() {
        assert!(shape_kind(None) == ShapeKind::Rectangle);
        assert!(shape_kind(Some("unknown")) == ShapeKind::Rectangle);
        assert!(shape_kind(Some("Ellipse")) == ShapeKind::Ellipse);
        assert!(shape_kind(Some(" triangle ")) == ShapeKind::Triangle);
        assert!(shape_kind(Some("star")) == ShapeKind::Star);
    }

    fn red_shape(width: f64, height: f64) -> Layer {
        let mut shape = Layer::new("Red", LayerType::Shape);
        shape.width = width;
        shape.height = height;
        shape.x = width / 2.0;
        shape.y = height / 2.0;
        shape.start_time = 0.0;
        shape.duration = 5.0;
        shape.fill = Some("#ff0000".to_string());
        shape
    }

    fn precomp_layer(precomp_id: Uuid, width: f64, height: f64) -> Layer {
        let mut layer = Layer::new("Nest", LayerType::Precomp);
        layer.precomp_id = Some(precomp_id);
        layer.width = width;
        layer.height = height;
        layer.x = width / 2.0;
        layer.y = height / 2.0;
        layer.start_time = 0.0;
        layer.duration = 5.0;
        layer
    }

    #[test]
    fn precomp_layer_renders_inner_shape() {
        let mut project = Project::new("Test");
        project.composition.width = 64;
        project.composition.height = 36;

        let precomp_id = Uuid::new_v4();
        project.precomps.push(Precomp {
            id: precomp_id,
            name: "Inner".to_string(),
            width: 64,
            height: 36,
            duration: 5.0,
            background_color: None,
            layers: vec![red_shape(64.0, 36.0)],
            effects: Vec::new(),
        });
        project.layers.push(precomp_layer(precomp_id, 64.0, 36.0));

        let frame = render_frame_rgba(&project, 0.5, None, 640).expect("render should succeed");
        let centre = ((18 * 64) + 32) * 4;
        assert!(frame.rgba[centre] > 200, "centre should be red");
        assert!(frame.rgba[centre + 1] < 60, "centre should not be green");
        assert!(frame.rgba[centre + 2] < 60, "centre should not be blue");
    }

    #[test]
    fn self_referential_precomp_terminates_with_placeholder() {
        let mut project = Project::new("Test");
        project.composition.width = 32;
        project.composition.height = 18;

        let precomp_id = Uuid::new_v4();
        let mut inner = precomp_layer(precomp_id, 32.0, 18.0);
        inner.name = "Loop".to_string();
        project.precomps.push(Precomp {
            id: precomp_id,
            name: "Loop".to_string(),
            width: 32,
            height: 18,
            duration: 5.0,
            background_color: None,
            layers: vec![inner],
            effects: Vec::new(),
        });
        project.layers.push(precomp_layer(precomp_id, 32.0, 18.0));

        let frame = render_frame_rgba(&project, 1.0, None, 640).expect("render should succeed");
        assert_eq!(frame.width, 32);
        assert_eq!(frame.height, 18);
    }

    #[test]
    fn nested_precomp_renders_without_panic() {
        let mut project = Project::new("Test");
        project.composition.width = 48;
        project.composition.height = 27;

        let outer_id = Uuid::new_v4();
        let inner_id = Uuid::new_v4();
        project.precomps.push(Precomp {
            id: inner_id,
            name: "Inner".to_string(),
            width: 48,
            height: 27,
            duration: 4.0,
            background_color: None,
            layers: vec![red_shape(48.0, 27.0)],
            effects: Vec::new(),
        });
        project.precomps.push(Precomp {
            id: outer_id,
            name: "Outer".to_string(),
            width: 48,
            height: 27,
            duration: 4.0,
            background_color: None,
            layers: vec![precomp_layer(inner_id, 48.0, 27.0)],
            effects: Vec::new(),
        });
        project.layers.push(precomp_layer(outer_id, 48.0, 27.0));

        let frame = render_frame_rgba(&project, 0.25, None, 640).expect("render should succeed");
        assert_eq!(frame.width, 48);
        assert_eq!(frame.height, 27);
    }

    #[test]
    fn saturation_boost_intensifies_colors() {
        let mut buf = vec![128u8, 64, 64, 255, 64, 128, 64, 255];
        apply_saturation(&mut buf, 0.5);
        // Reddish pixel should get redder, greenish should get greener.
        assert!(buf[0] > 128);
        assert!(buf[1] < 64);
        assert!(buf[4] < 64);
        assert!(buf[5] > 128);
    }

    #[test]
    fn grayscale_at_full_amount_makes_all_channels_equal() {
        let mut buf = vec![200u8, 100, 50, 255, 30, 60, 90, 255];
        apply_grayscale(&mut buf, 1.0);
        assert_eq!(buf[0], buf[1]);
        assert_eq!(buf[1], buf[2]);
        assert_eq!(buf[4], buf[5]);
        assert_eq!(buf[5], buf[6]);
    }

    #[test]
    fn invert_full_inverts_colors() {
        let mut buf = vec![200u8, 100, 50, 255];
        apply_invert(&mut buf, 1.0);
        assert_eq!(buf[0], 55);
        assert_eq!(buf[1], 155);
        assert_eq!(buf[2], 205);
        assert_eq!(buf[3], 255);
    }

    #[test]
    fn invert_half_does_nothing_to_mid_gray() {
        let mut buf = vec![128u8, 128, 128, 255];
        apply_invert(&mut buf, 0.5);
        assert_eq!(buf[0], 128);
        assert_eq!(buf[1], 128);
        assert_eq!(buf[2], 128);
    }

    #[test]
    fn exposure_doubles_at_plus_one_ev() {
        let mut buf = vec![100u8, 50, 200, 255];
        apply_exposure(&mut buf, 1.0);
        assert_eq!(buf[0], 200);
        assert_eq!(buf[1], 100);
        assert_eq!(buf[3], 255);
    }

    #[test]
    fn threshold_makes_black_and_white() {
        let mut buf = vec![200u8, 200, 200, 255, 50, 50, 50, 255];
        apply_threshold(&mut buf, 0.5);
        assert_eq!(buf[0], 255);
        assert_eq!(buf[4], 0);
    }

    #[test]
    fn vignette_darkens_corners_only() {
        let (w, h) = (32usize, 32usize);
        let mut buf = vec![128u8; w * h * 4];
        for pix in buf.chunks_exact_mut(4) {
            pix[3] = 255;
        }
        apply_vignette(&mut buf, w, h, 1.0, 0.3);
        let centre = ((h / 2) * w + w / 2) * 4;
        let corner = 0;
        assert!(buf[centre] >= 125, "centre should stay bright");
        assert!(buf[corner] < 100, "corner should darken");
    }

    #[test]
    fn mirror_horizontal_flips_the_frame() {
        let (w, h) = (4usize, 2usize);
        let mut buf = Vec::new();
        for i in 0..(w * h) {
            buf.push(i as u8);
            buf.push(0);
            buf.push(0);
            buf.push(255);
        }
        apply_mirror(&mut buf, w, h, 1.0, 0.0);
        // Leftmost pixel should now have the value that was on the right.
        assert_eq!(buf[0], 3);
        assert_eq!(buf[4], 2);
    }

    #[test]
    fn sepia_tints_toward_warm_brown() {
        let mut buf = vec![255u8, 255, 255, 255];
        apply_sepia(&mut buf, 1.0);
        // Sepia should push red higher than blue.
        assert!(buf[0] > buf[2]);
    }

    #[test]
    fn opacity_fades_alpha() {
        let mut buf = vec![100u8, 150, 200, 200];
        apply_opacity(&mut buf, 0.5);
        assert_eq!(buf[3], 100);
    }

    #[test]
    fn posterize_reduces_to_n_levels() {
        let mut buf = vec![0u8, 64, 128, 255, 192, 255, 255, 255];
        apply_posterize(&mut buf, 3.0);
        // 3 levels → only 0, 128, 255 possible.
        for c in 0..3 {
            assert!(buf[c] == 0 || buf[c] == 128 || buf[c] == 255);
        }
    }

    #[test]
    fn mosaic_averages_block_colors() {
        let (w, h) = (4usize, 4usize);
        let mut buf = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                buf[o] = (x + y) as u8;
                buf[o + 3] = 255;
            }
        }
        apply_mosaic(&mut buf, w, h, 2.0);
        // Block (0,0)-(1,1) should all have the same value.
        let v00 = buf[0];
        assert_eq!(buf[0], buf[4]);
        assert_eq!(buf[0], buf[1 * 4]);
        assert_eq!(buf[0], buf[(1 * 4 + 1) * 4]);
    }
}
