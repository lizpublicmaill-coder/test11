#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use openflow_core::animation::evaluate_keyframe;
use openflow_core::timeline::Timeline;
use openflow_core::{
    ActiveEffect, EasingType, Keyframe, Layer, LayerType, Marker, Point, Precomp, Project,
};
use openflow_gpu::compositor::render_comp_frame_scaled;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{Manager, State};
use tauri_plugin_dialog::DialogExt;
use uuid::Uuid;

use openflow_app::recent;

mod audio;
mod export;
mod history;

// ─── App State ───────────────────────────────────────────────────────────────

/// Bookkeeping for the decode-ahead thread. `generation` is bumped by every
/// request so an in-flight pass stops at its next frame boundary when the
/// playhead moves or playback stops.
#[derive(Default)]
struct PrefetchState {
    generation: AtomicU64,
    active: AtomicBool,
}

struct AppState {
    project: Mutex<Option<Project>>,
    timeline: Mutex<Timeline>,
    history: Mutex<history::History>,
    prefetch: Arc<PrefetchState>,
    /// Waveform peaks keyed by `path|offset|duration|buckets`. Decoding a clip's
    /// audio is expensive, so the timeline only asks once per trim window.
    waveforms: Mutex<HashMap<String, Arc<Vec<f32>>>>,
}

/// Remember the current project state so the next edit can be undone.
///
/// Call after locking `project` and before mutating it. Errors from a poisoned
/// history lock are ignored: history is a convenience, not a correctness
/// requirement.
fn record_history(state: &AppState, project: &Project) {
    if let Ok(mut history) = state.history.lock() {
        history.record(project);
    }
}

fn clear_history(state: &AppState) {
    if let Ok(mut history) = state.history.lock() {
        history.clear();
    }
}

/// Every layer in the project: the main composition followed by each
/// pre-composition.
fn all_layers(project: &Project) -> impl Iterator<Item = &Layer> {
    project
        .layers
        .iter()
        .chain(project.precomps.iter().flat_map(|precomp| precomp.layers.iter()))
}

fn all_layers_mut(project: &mut Project) -> impl Iterator<Item = &mut Layer> {
    project.layers.iter_mut().chain(
        project
            .precomps
            .iter_mut()
            .flat_map(|precomp| precomp.layers.iter_mut()),
    )
}

/// Mutable layer list for a composition (`None` is the main composition).
fn layers_mut_for(project: &mut Project, comp_id: Option<Uuid>) -> Option<&mut Vec<Layer>> {
    match comp_id {
        None => Some(&mut project.layers),
        Some(id) => project.precomp_mut(id).map(|precomp| &mut precomp.layers),
    }
}

/// Composition dimensions/duration for layer creation and pre-comp creation.
fn comp_dimensions(project: &Project, comp_id: Option<Uuid>) -> Result<(f64, f64, f64), String> {
    match comp_id {
        None => Ok((
            project.composition.width.max(1) as f64,
            project.composition.height.max(1) as f64,
            project.composition.duration.max(0.0),
        )),
        Some(id) => {
            let precomp = project
                .precomp(id)
                .ok_or_else(|| format!("Pre-comp {id} not found"))?;
            Ok((
                precomp.width.max(1) as f64,
                precomp.height.max(1) as f64,
                precomp.duration.max(0.0),
            ))
        }
    }
}

/// Locate a layer and return the composition it lives in plus its index.
fn layer_location(project: &Project, id: Uuid) -> Option<(Option<Uuid>, usize)> {
    if let Some(index) = project.layers.iter().position(|layer| layer.id == id) {
        return Some((None, index));
    }
    for precomp in &project.precomps {
        if let Some(index) = precomp.layers.iter().position(|layer| layer.id == id) {
            return Some((Some(precomp.id), index));
        }
    }
    None
}

/// Close a gap in one layer list after deleting `ids`.
fn ripple_delete_in_container(layers: &mut Vec<Layer>, ids: &[Uuid]) {
    let selected: Vec<Uuid> = layers
        .iter()
        .filter(|layer| ids.contains(&layer.id))
        .map(|layer| layer.id)
        .collect();
    if selected.is_empty() {
        return;
    }
    let mut span_start = f64::INFINITY;
    let mut span_end = f64::NEG_INFINITY;
    for layer in layers.iter().filter(|layer| selected.contains(&layer.id)) {
        span_start = span_start.min(layer.start_time);
        span_end = span_end.max(layer.start_time + layer.duration);
    }
    let span = (span_end - span_start).max(0.0);
    layers.retain(|layer| !selected.contains(&layer.id));
    for layer in layers.iter_mut() {
        if layer.locked {
            continue;
        }
        if layer.start_time >= span_end {
            layer.start_time = (layer.start_time - span).max(0.0);
        }
    }
}

/// Split every layer in `layers` whose id is in `ids` at `time`, inserting each
/// right half directly after its original so the layer order is preserved.
/// Returns the ids of the new right halves. Layers the cut misses are skipped.
fn split_in_container(layers: &mut Vec<Layer>, ids: &[Uuid], time: f64) -> Vec<Uuid> {
    let mut rights = Vec::new();
    let mut index = 0;
    while index < layers.len() {
        if ids.contains(&layers[index].id) {
            if let Some((left, right)) = layers[index].split_at(time) {
                rights.push(right.id);
                layers[index] = left;
                layers.insert(index + 1, right);
                index += 2;
                continue;
            }
        }
        index += 1;
    }
    rights
}

// ─── Trim helpers (ripple / roll) ────────────────────────────────────────────

/// Which edge of a clip a trim command edits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TrimEdge {
    Start,
    End,
}

impl TrimEdge {
    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "start" | "in" => Ok(Self::Start),
            "end" | "out" => Ok(Self::End),
            other => Err(format!("Unknown trim edge: {other} (expected start or end)")),
        }
    }
}

/// One frame in seconds at the composition frame rate.
///
/// Used as the minimum clip length for ripple/roll trims so a boundary can
/// never collapse a clip to zero frames.
fn frame_duration(project: &Project) -> f64 {
    let fps = project.composition.fps;
    if fps.is_finite() && fps > 0.0 {
        1.0 / fps
    } else {
        1.0 / 30.0
    }
}

/// Class of clips that share a roll boundary.
///
/// There are no tracks in this project, so a "track row" is approximated by the
/// layer type family: video/image clips roll against each other because both
/// are timed visual media, audio rolls against audio. Text, shape, precomp and
/// null layers are overlays and never roll.
fn roll_class(layer_type: &LayerType) -> Option<&'static str> {
    match layer_type {
        LayerType::Video | LayerType::Image => Some("video"),
        LayerType::Audio => Some("audio"),
        _ => None,
    }
}

/// True for layers whose trim is expressed through a source offset.
fn has_source_offset(layer: &Layer) -> bool {
    matches!(layer.layer_type, LayerType::Video | LayerType::Audio)
}

/// Clamp a requested edge trim to what the layer can actually accept.
///
/// Returns the delta that will be applied (timeline seconds, positive trims
/// inward): the edge never crosses the other edge, the clip keeps at least
/// `min_duration`, media never starts before its source in point and an end
/// trim never runs past a known source out point. Mirrors the frontend clamps
/// without touching the layer.
fn clamped_trim_delta(layer: &Layer, edge: TrimEdge, delta: f64, min_duration: f64) -> f64 {
    if !delta.is_finite() {
        return 0.0;
    }
    let min_duration = min_duration.max(1e-3);
    let speed = layer.effective_speed();
    match edge {
        TrimEdge::Start => {
            let end = layer.timeline_end();
            let latest = (end - min_duration).max(0.0);
            let earliest = if has_source_offset(layer) {
                (layer.start_time - layer.media_offset.max(0.0) / speed).max(0.0)
            } else {
                0.0
            };
            let lower = earliest.min(latest);
            let new_start = (layer.start_time + delta).clamp(lower, latest);
            new_start - layer.start_time
        }
        TrimEdge::End => {
            let start = layer.start_time;
            let end = layer.timeline_end();
            let mut new_end = (end + delta).max(start + min_duration);
            if let Some(length) = layer.media_duration.filter(|seconds| *seconds > 0.0) {
                let available = ((length - layer.media_offset.max(0.0)).max(0.0)) / speed;
                new_end = new_end.min(start + available);
            }
            let new_end = new_end.max(start + min_duration);
            new_end - end
        }
    }
}

/// Apply an already-clamped trim delta to one layer.
fn apply_trim_delta(layer: &mut Layer, edge: TrimEdge, applied: f64) {
    if applied == 0.0 {
        return;
    }
    let speed = layer.effective_speed();
    let end = layer.timeline_end();
    match edge {
        TrimEdge::Start => {
            layer.start_time = (layer.start_time + applied).max(0.0);
            layer.duration = (end - layer.start_time).max(0.0);
            if has_source_offset(layer) {
                layer.media_offset = (layer.media_offset + applied * speed).max(0.0);
            }
        }
        TrimEdge::End => {
            layer.duration = (end + applied - layer.start_time).max(0.0);
        }
    }
}

/// Roll the shared boundary between `id` and its nearest same-class neighbour.
///
/// Neighbour selection (there are no tracks, so `roll_class` approximates a
/// track row):
/// - end edge: the clip with the smallest `start_time` strictly after the
///   edited clip's start, among clips of the same class;
/// - start edge: the clip with the largest `start_time` strictly before it.
///
/// The boundary moves to `original_end + delta` (end) or `original_start +
/// delta` (start). It is clamped so both clips keep at least `min_duration`
/// (one frame) and so media keeps a non-negative source in point and stays
/// inside a known source out point. Trimming the end moves the neighbour's
/// start and source offset by the same applied delta; trimming the start moves
/// the previous clip's end. Returns whether the timeline changed.
fn roll_trim_in_container(
    layers: &mut Vec<Layer>,
    id: Uuid,
    edge: TrimEdge,
    delta: f64,
    min_duration: f64,
) -> Result<bool, String> {
    if !delta.is_finite() {
        return Ok(false);
    }
    let index = layers
        .iter()
        .position(|layer| layer.id == id)
        .ok_or_else(|| format!("Layer {id} not found"))?;
    let class = roll_class(&layers[index].layer_type)
        .ok_or_else(|| "This layer type has no roll boundary".to_string())?;
    let edited = layers[index].clone();
    let edited_start = edited.start_time;
    let edited_end = edited.timeline_end();

    let mut neighbour_index: Option<usize> = None;
    for (i, layer) in layers.iter().enumerate() {
        if i == index || roll_class(&layer.layer_type) != Some(class) {
            continue;
        }
        let starts_after = layer.start_time > edited_start + 1e-9;
        let starts_before = layer.start_time < edited_start - 1e-9;
        let candidate = match edge {
            TrimEdge::End => starts_after,
            TrimEdge::Start => starts_before,
        };
        if !candidate {
            continue;
        }
        neighbour_index = match neighbour_index {
            None => Some(i),
            Some(best) => {
                let best_start = layers[best].start_time;
                let better = match edge {
                    TrimEdge::End => layer.start_time < best_start,
                    TrimEdge::Start => layer.start_time > best_start,
                };
                if better { Some(i) } else { Some(best) }
            }
        };
    }
    let neighbour_index =
        neighbour_index.ok_or_else(|| "No neighbouring clip to roll".to_string())?;
    if layers[neighbour_index].locked {
        return Err("Neighbouring layer is locked".to_string());
    }
    let neighbour = layers[neighbour_index].clone();

    let boundary = match edge {
        TrimEdge::End => {
            let neighbour_end = neighbour.timeline_end();
            let mut lower = (edited_start + min_duration).max(0.0);
            // The neighbour's head cannot extend before its source in point.
            if has_source_offset(&neighbour) {
                lower = lower.max(
                    neighbour.start_time - neighbour.media_offset.max(0.0) / neighbour.effective_speed(),
                );
            }
            let upper = neighbour_end - min_duration;
            if upper < lower - 1e-9 {
                return Ok(false);
            }
            (edited_end + delta).clamp(lower, upper)
        }
        TrimEdge::Start => {
            let mut lower = (neighbour.start_time + min_duration).max(0.0);
            let mut upper = edited_end - min_duration;
            // Moving this clip's head left cannot read before its source in.
            if has_source_offset(&edited) {
                lower = lower.max(
                    edited.start_time - edited.media_offset.max(0.0) / edited.effective_speed(),
                );
            }
            // Moving the previous clip's out point right is limited by its
            // known source length.
            if let Some(length) = neighbour.media_duration.filter(|seconds| *seconds > 0.0) {
                let available = ((length - neighbour.media_offset.max(0.0)).max(0.0))
                    / neighbour.effective_speed();
                upper = upper.min(neighbour.start_time + available);
            }
            if upper < lower - 1e-9 {
                return Ok(false);
            }
            (edited_start + delta).clamp(lower, upper)
        }
    };

    let applied = match edge {
        TrimEdge::End => boundary - edited_end,
        TrimEdge::Start => boundary - edited_start,
    };
    if applied.abs() < 1e-9 {
        return Ok(false);
    }

    match edge {
        TrimEdge::End => {
            {
                let edited_slot = &mut layers[index];
                edited_slot.duration = (boundary - edited_slot.start_time).max(0.0);
            }
            let speed = neighbour.effective_speed();
            let slot = &mut layers[neighbour_index];
            slot.start_time = boundary;
            slot.duration = (neighbour.timeline_end() - boundary).max(0.0);
            if has_source_offset(&neighbour) {
                slot.media_offset = (neighbour.media_offset + applied * speed).max(0.0);
            }
        }
        TrimEdge::Start => {
            let speed = edited.effective_speed();
            {
                let edited_slot = &mut layers[index];
                edited_slot.start_time = boundary;
                edited_slot.duration = (edited_end - boundary).max(0.0);
                if has_source_offset(&edited) {
                    edited_slot.media_offset =
                        (edited.media_offset + applied * speed).max(0.0);
                }
            }
            let slot = &mut layers[neighbour_index];
            slot.duration = (boundary - neighbour.start_time).max(0.0);
        }
    }
    Ok(true)
}

// ─── Helpers ─────────────────────────────────────────────────────────────────

fn parse_layer_type(raw: &str) -> Result<LayerType, String> {
    match raw.to_lowercase().as_str() {
        "video" => Ok(LayerType::Video),
        "image" => Ok(LayerType::Image),
        "text" => Ok(LayerType::Text),
        "shape" => Ok(LayerType::Shape),
        "audio" => Ok(LayerType::Audio),
        "precomp" | "precomp_layer" => Ok(LayerType::Precomp),
        "null" | "adjustment" => Ok(LayerType::Null),
        other => Err(format!("Unknown layer type: {other}")),
    }
}

fn parse_easing(raw: &str) -> EasingType {
    let normalized = raw.to_lowercase().replace('_', "").replace(' ', "").replace('-', "");
    match normalized.as_str() {
        "easeinquad" => EasingType::EaseInQuad,
        "easeoutquad" => EasingType::EaseOutQuad,
        "easeinoutquad" => EasingType::EaseInOutQuad,
        "easeincubic" => EasingType::EaseInCubic,
        "easeoutcubic" => EasingType::EaseOutCubic,
        "easeinoutcubic" => EasingType::EaseInOutCubic,
        "easeinexpo" => EasingType::EaseInExpo,
        "easeoutexpo" => EasingType::EaseOutExpo,
        "easeinoutexpo" => EasingType::EaseInOutExpo,
        "easeinback" => EasingType::EaseInBack,
        "easeoutback" => EasingType::EaseOutBack,
        "easeinoutback" => EasingType::EaseInOutBack,
        "easeinelastic" => EasingType::EaseInElastic,
        "easeoutelastic" => EasingType::EaseOutElastic,
        "easeinoutelastic" => EasingType::EaseInOutElastic,
        "easeinbounce" => EasingType::EaseInBounce,
        "easeoutbounce" => EasingType::EaseOutBounce,
        "easeinoutbounce" => EasingType::EaseInOutBounce,
        _ => EasingType::Linear,
    }
}

fn insert_keyframe<T: Clone>(frames: &mut Vec<Keyframe<T>>, keyframe: Keyframe<T>) {
    if let Some(existing) = frames
        .iter_mut()
        .find(|k| (k.time - keyframe.time).abs() < 1e-4)
    {
        *existing = keyframe;
    } else {
        frames.push(keyframe);
        frames.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
}

fn remove_keyframe_at<T>(frames: &mut Vec<Keyframe<T>>, time: f64) {
    frames.retain(|k| (k.time - time).abs() >= 1e-4);
}

/// Resolve a generic parameter target from an `add_keyframe`-style property.
///
/// Built-in transform properties never reach this helper. `volume` is matched
/// case-insensitively; effect targets keep their original casing because ids
/// and parameter names are case-sensitive in the project file.
fn param_target(property: &str) -> Result<String, String> {
    let target = if property.eq_ignore_ascii_case("volume") {
        "volume".to_string()
    } else {
        property.to_string()
    };
    if openflow_core::is_valid_param_target(&target) {
        Ok(target)
    } else {
        Err(format!("Unknown animated property: {property}"))
    }
}

/// Insert or replace a generic numeric keyframe, clamping layer volume.
fn insert_param_keyframe(
    animation: &mut openflow_core::LayerAnimation,
    target: &str,
    time: f64,
    value: f64,
    easing: EasingType,
) {
    let value = if target == "volume" {
        value.clamp(0.0, 4.0)
    } else {
        value
    };
    insert_keyframe(
        animation.param_keyframes_mut(target),
        Keyframe { time, value, easing },
    );
}

// ─── Portable media paths ────────────────────────────────────────────────────

/// Directory that a `.ofproj` lives in, made absolute so relative media paths
/// resolve consistently even when the saved path itself is relative.
fn project_directory(project_path: &str) -> PathBuf {
    let parent = Path::new(project_path)
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty());
    match parent {
        Some(dir) if dir.is_absolute() => dir.to_path_buf(),
        Some(dir) => std::env::current_dir()
            .map(|cwd| cwd.join(dir))
            .unwrap_or_else(|_| dir.to_path_buf()),
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    }
}

#[cfg(windows)]
fn names_equal(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a.to_string_lossy().eq_ignore_ascii_case(&b.to_string_lossy())
}

#[cfg(not(windows))]
fn names_equal(a: &std::ffi::OsStr, b: &std::ffi::OsStr) -> bool {
    a == b
}

/// Compare two path components, ignoring case on Windows where the filesystem
/// treats `C:`/`c:` and `Footage`/`footage` as the same.
fn components_match(a: Component<'_>, b: Component<'_>) -> bool {
    match (a, b) {
        (Component::Prefix(a), Component::Prefix(b)) => names_equal(a.as_os_str(), b.as_os_str()),
        (Component::RootDir, Component::RootDir) => true,
        (Component::CurDir, Component::CurDir) => true,
        (Component::ParentDir, Component::ParentDir) => true,
        (Component::Normal(a), Component::Normal(b)) => names_equal(a, b),
        _ => false,
    }
}

/// Convert an absolute media path into one relative to `base`, using forward
/// slashes so the project JSON stays portable. Returns `None` when the path is
/// already relative or is not inside `base`.
fn relative_media_path(media: &Path, base: &Path) -> Option<String> {
    if !media.is_absolute() || !base.is_absolute() {
        return None;
    }
    let media_components: Vec<Component<'_>> = media.components().collect();
    let base_components: Vec<Component<'_>> = base.components().collect();
    // The media file itself must add at least one component below the project
    // directory, otherwise there is nothing relative to store.
    if media_components.len() <= base_components.len() {
        return None;
    }
    if !base_components
        .iter()
        .zip(media_components.iter())
        .all(|(base, media)| components_match(*base, *media))
    {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for component in &media_components[base_components.len()..] {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().to_string()),
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".to_string()),
            // Another root or drive prefix means the path is not under `base`.
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Resolve a stored media path against the project directory. Absolute paths
/// (including Windows drive and UNC paths) are returned unchanged.
fn absolute_media_path(media: &str, base: &Path) -> String {
    let path = Path::new(media);
    if path.is_absolute() {
        media.to_string()
    } else {
        base.join(path).to_string_lossy().to_string()
    }
}

/// Probe the duration of a media file for a relinked layer.
///
/// Audio formats are handled by the audio probe; everything else goes through
/// the general media probe (which also covers images and videos).
fn probe_media_duration(layer_type: &LayerType, path: &Path) -> Option<f64> {
    let duration = if matches!(layer_type, LayerType::Audio) {
        openflow_media::audio::probe_audio_duration(path)
    } else {
        openflow_media::probe(path).ok().map(|info| info.duration)
    };
    duration.filter(|seconds| seconds.is_finite() && *seconds > 0.0)
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct NewLayerSpec {
    name: Option<String>,
    #[serde(default = "default_layer_type")]
    layer_type: String,
    start_time: Option<f64>,
    duration: Option<f64>,
    shape_type: Option<String>,
    /// Composition reference for `Precomp` layers.
    precomp_id: Option<String>,
}

fn default_layer_type() -> String {
    "video".to_string()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct EvaluatedTransform {
    x: f64,
    y: f64,
    scale_x: f64,
    scale_y: f64,
    rotation: f64,
    opacity: f64,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct TimelineState {
    current_time: f64,
    playing: bool,
}

/// A layer whose media file could not be found on disk.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct MissingMedia {
    layer_id: String,
    name: String,
    path: String,
}

/// Outcome of a recursive folder relink.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RelinkReport {
    matched: usize,
    remaining: usize,
}

// ─── Project Commands ────────────────────────────────────────────────────────

/// Build the starter composition used for new projects and the workbench demo.
///
/// Kept in `recent.rs` next to the workbench that seeds it; this wrapper makes
/// it available to the commands without importing the whole workbench module.
pub(crate) use recent::starter_project;

#[tauri::command]
fn new_project(
    name: String,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f64>,
    duration: Option<f64>,
    state: State<AppState>,
) -> Result<Project, String> {
    let project = starter_project(
        &name,
        width.unwrap_or(1920),
        height.unwrap_or(1080),
        fps.unwrap_or(30.0),
        duration.unwrap_or(10.0),
    );
    *state.timeline.lock().map_err(|e| e.to_string())? = Timeline::new();
    *state.project.lock().map_err(|e| e.to_string())? = Some(project.clone());
    clear_history(&state);
    openflow_media::decoder::clear_preview_cache();
    openflow_gpu::preview_cache::clear();
    if let Ok(mut cache) = state.waveforms.lock() {
        cache.clear();
    }
    Ok(project)
}

#[tauri::command]
fn get_project(state: State<AppState>) -> Result<Option<Project>, String> {
    Ok(state.project.lock().map_err(|e| e.to_string())?.clone())
}

/// Apply new composition settings to the loaded project.
///
/// This is a canvas edit, not a retime: existing layers keep their position,
/// timing and media offsets even when the frame size or duration shrinks.
#[tauri::command]
fn update_composition(
    name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    fps: Option<f64>,
    duration: Option<f64>,
    state: State<AppState>,
) -> Result<Project, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;

    if let Some(name) = name {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            project.name = trimmed.chars().take(80).collect();
        }
    }
    if let Some(width) = width {
        project.composition.width = width.clamp(1, 7680);
    }
    if let Some(height) = height {
        project.composition.height = height.clamp(1, 4320);
    }
    // Non-finite input keeps the current value instead of silently pinning the
    // frame rate to a clamp bound.
    if let Some(fps) = fps {
        if fps.is_finite() {
            project.composition.fps = fps.clamp(1.0, 240.0);
        }
    }
    if let Some(duration) = duration {
        if duration.is_finite() {
            project.composition.duration = duration.clamp(0.5, 9999.0);
        }
    }
    project.touch();
    let updated = project.clone();
    drop(guard);

    // Old undo snapshots describe the previous canvas and cached frames were
    // rendered at the old size, so neither survives the change. Waveform peaks
    // only depend on the clip's audio and stay valid.
    clear_history(&state);
    openflow_media::decoder::clear_preview_cache();
    openflow_gpu::preview_cache::clear();
    Ok(updated)
}

#[tauri::command]
fn save_project(
    app: tauri::AppHandle,
    path: String,
    state: State<AppState>,
) -> Result<String, String> {
    let project = state.project.lock().map_err(|e| e.to_string())?;
    if let Some(p) = project.as_ref() {
        // Store media paths relative to the project file when possible so the
        // `.ofproj` keeps working after the folder is moved or copied. The
        // in-memory project is untouched and stays absolute.
        let mut portable = p.clone();
        let project_dir = project_directory(&path);
        for layer in all_layers_mut(&mut portable) {
            let relative = layer
                .media_path
                .as_deref()
                .and_then(|media| relative_media_path(Path::new(media), &project_dir));
            if let Some(relative) = relative {
                layer.media_path = Some(relative);
            }
        }
        let json = serde_json::to_string_pretty(&portable).map_err(|e| e.to_string())?;
        std::fs::write(&path, json).map_err(|e| e.to_string())?;
        // Keep the splash workbench in sync and refresh its thumbnail from the
        // in-memory project (which still has absolute media paths).
        recent::record_saved(&app, p, &path);
        Ok(path)
    } else {
        Err("No project loaded".to_string())
    }
}

/// Read a `.ofproj` from disk and resolve relative media paths against its
/// directory. Shared by the open command and the workbench thumbnailer.
pub(crate) use recent::read_project_file;

#[tauri::command]
fn load_project(
    app: tauri::AppHandle,
    path: String,
    state: State<AppState>,
) -> Result<Project, String> {
    let project = read_project_file(&path)?;
    *state.timeline.lock().map_err(|e| e.to_string())? = Timeline::new();
    *state.project.lock().map_err(|e| e.to_string())? = Some(project.clone());
    clear_history(&state);
    openflow_media::decoder::clear_preview_cache();
    openflow_gpu::preview_cache::clear();
    if let Ok(mut cache) = state.waveforms.lock() {
        cache.clear();
    }
    recent::record_saved(&app, &project, &path);
    Ok(project)
}

/// Drop the loaded project and everything derived from it.
///
/// Used when the user closes a project and returns to the workbench/splash.
#[tauri::command]
fn close_project(app: tauri::AppHandle, state: State<AppState>) -> Result<(), String> {
    *state.project.lock().map_err(|e| e.to_string())? = None;
    *state.timeline.lock().map_err(|e| e.to_string())? = Timeline::new();
    clear_history(&state);
    openflow_media::decoder::clear_preview_cache();
    openflow_gpu::preview_cache::clear();
    if let Ok(mut cache) = state.waveforms.lock() {
        cache.clear();
    }
    // A recovery file left behind would offer to restore the project that was
    // just closed, so remove it. Deleting is best-effort: the file is often
    // absent (no autosave yet), and failing to clean it up must not stop the
    // project from closing. If the path itself cannot be resolved there is
    // nothing to delete anyway.
    if let Ok(path) = autosave_file(&app) {
        if path.exists() {
            let _ = std::fs::remove_file(&path);
        }
    }
    Ok(())
}

// ─── Workbench Commands ─────────────────────────────────────────────────────

/// Saved projects shown on the splash screen's workbench.
#[tauri::command]
fn list_recent_projects(app: tauri::AppHandle) -> Vec<recent::RecentProject> {
    recent::list(&app)
}

/// Render (or return the cached) thumbnail for one workbench entry.
#[tauri::command]
async fn project_thumbnail(app: tauri::AppHandle, path: String) -> Result<String, String> {
    // Compositing is blocking, so keep it off the UI thread.
    tokio::task::spawn_blocking(move || recent::thumbnail(&app, &path))
        .await
        .map_err(|e| e.to_string())?
}

/// Rename a workbench project, updating both the `.ofproj` and the index.
#[tauri::command]
fn rename_recent_project(
    app: tauri::AppHandle,
    path: String,
    name: String,
) -> Result<Vec<recent::RecentProject>, String> {
    recent::rename(&app, &path, &name)
}

/// Remove a project from the workbench index without deleting the file.
#[tauri::command]
fn remove_recent_project(
    app: tauri::AppHandle,
    path: String,
) -> Result<Vec<recent::RecentProject>, String> {
    recent::remove(&app, &path)
}

/// Add every `.ofproj` under `folder` to the workbench (depth-limited scan).
#[tauri::command]
fn import_recent_folder(
    app: tauri::AppHandle,
    folder: String,
) -> Result<Vec<recent::RecentProject>, String> {
    recent::import_folder(&app, &folder)
}

/// Re-add one project to the workbench after it was removed.
#[tauri::command]
fn restore_recent_project(
    app: tauri::AppHandle,
    path: String,
) -> Result<Vec<recent::RecentProject>, String> {
    recent::restore(&app, &path)
}

/// Show a project file in the platform's file manager.
#[tauri::command]
fn reveal_project(path: String) -> Result<(), String> {
    #[cfg(windows)]
    {
        // Pass the switch and path as one raw command-line argument.
        // `explorer.exe /select,"C:\path with spaces\file"` needs the quotes
        // around only the path, so build the string ourselves instead of
        // letting `Command` re-quote it.
        use std::os::windows::process::CommandExt;
        std::process::Command::new("explorer.exe")
            .raw_arg(format!("/select,\"{}\"", path))
            .spawn()
            .map_err(|e| format!("Could not open Explorer: {e}"))?;
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        Err("Not supported on this platform".into())
    }
}

// ─── Project File Dialog ─────────────────────────────────────────────────────

/// Open a native dialog to choose a project file to open or save.
#[tauri::command]
async fn choose_project_path(
    app: tauri::AppHandle,
    kind: Option<String>,
    default_name: Option<String>,
) -> Result<Option<String>, String> {
    let saving = kind.as_deref() == Some("save");
    let name = default_name.unwrap_or_else(|| "openflow-project.ofproj".to_string());
    let title = if saving { "Save Project As" } else { "Open Project" };

    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut builder = app
        .dialog()
        .file()
        .set_title(title)
        .add_filter("OPENFLOW project", &["ofproj"]);
    if saving {
        builder = builder.set_file_name(name);
        builder.save_file(move |picked| {
            let _ = tx.send(picked);
        });
    } else {
        builder.pick_file(move |picked| {
            let _ = tx.send(picked);
        });
    }

    let picked = rx.await.map_err(|e| e.to_string())?;
    match picked {
        Some(path) => Ok(Some(
            path.into_path()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .to_string(),
        )),
        None => Ok(None),
    }
}

// ─── Media Relink ────────────────────────────────────────────────────────────

/// Show the shared media open-file dialog and return the chosen absolute path.
async fn pick_media_file(
    app: &tauri::AppHandle,
    title: &str,
) -> Result<Option<PathBuf>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title(title)
        .add_filter(
            "Media files",
            &[
                "png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff", "mp4", "mov", "mkv",
                "m4v", "mp3", "wav", "m4a", "aac", "flac", "ogg", "oga", "mka",
            ],
        )
        .add_filter("Images", &["png", "jpg", "jpeg", "webp", "bmp", "gif", "tif", "tiff"])
        .add_filter("Videos", &["mp4", "mov", "mkv", "m4v"])
        .add_filter("Audio", &["mp3", "wav", "m4a", "aac", "flac", "ogg", "oga", "mka"])
        .pick_file(move |picked| {
            let _ = tx.send(picked);
        });

    let picked = rx.await.map_err(|e| e.to_string())?;
    match picked {
        Some(path) => Ok(Some(path.into_path().map_err(|e| e.to_string())?)),
        None => Ok(None),
    }
}

/// Pick a replacement file for a layer without touching the project.
#[tauri::command]
async fn choose_media_path(app: tauri::AppHandle) -> Result<Option<String>, String> {
    Ok(pick_media_file(&app, "Relink Media")
        .await?
        .map(|path| path.to_string_lossy().to_string()))
}

/// Pick a `.cube` 3D LUT for the LUT effect.
#[tauri::command]
async fn choose_lut_path(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Choose a 3D LUT")
        .add_filter("3D LUT", &["cube"])
        .pick_file(move |picked| {
            let _ = tx.send(picked);
        });

    let picked = rx.await.map_err(|e| e.to_string())?;
    match picked {
        Some(path) => Ok(Some(
            path.into_path()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .to_string(),
        )),
        None => Ok(None),
    }
}

/// Pick a folder. `title` lets each caller describe what the folder is for;
/// the media relink flow keeps the historical prompt when it passes `None`.
#[tauri::command]
async fn choose_folder(
    app: tauri::AppHandle,
    title: Option<String>,
) -> Result<Option<String>, String> {
    let title = title.unwrap_or_else(|| "Search Folder for Missing Media".to_string());
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title(title)
        .pick_folder(move |picked| {
            let _ = tx.send(picked);
        });

    let picked = rx.await.map_err(|e| e.to_string())?;
    match picked {
        Some(path) => Ok(Some(
            path.into_path()
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .to_string(),
        )),
        None => Ok(None),
    }
}

/// List layers whose stored media path no longer exists on disk.
#[tauri::command]
fn missing_media(state: State<AppState>) -> Result<Vec<MissingMedia>, String> {
    let guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_ref().ok_or("No project loaded")?;
    Ok(all_layers(project)
        .filter_map(|layer| {
            let path = layer.media_path.as_ref()?;
            if Path::new(path).exists() {
                return None;
            }
            Some(MissingMedia {
                layer_id: layer.id.to_string(),
                name: layer.name.clone(),
                path: path.clone(),
            })
        })
        .collect())
}

/// Point one layer at a new media file. Does not resize the layer.
#[tauri::command]
fn relink_media(
    layer_id: String,
    new_path: String,
    state: State<AppState>,
) -> Result<Project, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let path = PathBuf::from(&new_path);
    if !path.is_file() {
        return Err(format!("File not found: {new_path}"));
    }
    if !is_supported_media(&path) {
        return Err(format!("Unsupported media file: {new_path}"));
    }

    // Probe before taking the lock: file IO can be slow and there is no reason
    // to block other commands while it runs.
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer_type = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?
        .layer_type
        .clone();
    let probed = probe_media_duration(&layer_type, &path);

    record_history(&state, project);
    {
        let layer = project
            .layer_mut_any(id)
            .ok_or_else(|| format!("Layer {layer_id} not found"))?;
        layer.media_path = Some(new_path);
        if let Some(duration) = probed {
            layer.media_duration = Some(duration);
        }
    }
    project.touch();
    Ok(project.clone())
}

/// Recursively collect media files under `dir`, keyed by lowercased file name.
fn collect_media_names(
    dir: &Path,
    depth: usize,
    found: &mut std::collections::HashMap<String, PathBuf>,
) {
    if depth == 0 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            collect_media_names(&path, depth - 1, found);
        } else if file_type.is_file() {
            if let Some(name) = path.file_name() {
                let key = name.to_string_lossy().to_lowercase();
                found.entry(key).or_insert(path);
            }
        }
    }
}

/// Relink every missing layer by matching its original file name inside a
/// folder. All successful matches are applied in a single history step.
#[tauri::command]
fn relink_folder(folder: String, state: State<AppState>) -> Result<RelinkReport, String> {
    let root = PathBuf::from(&folder);
    if !root.is_dir() {
        return Err(format!("Folder not found: {folder}"));
    }

    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;

    // Snapshot the missing candidates before taking the history record so we
    // only add an undo step when at least one file is matched.
    let candidates: Vec<(Uuid, String)> = all_layers(project)
        .filter_map(|layer| {
            let path = layer.media_path.as_ref()?;
            if Path::new(path).exists() {
                return None;
            }
            let name = Path::new(path).file_name()?.to_string_lossy().to_lowercase();
            Some((layer.id, name))
        })
        .collect();

    let mut found = std::collections::HashMap::new();
    if !candidates.is_empty() {
        collect_media_names(&root, 4, &mut found);
    }

    let mut matches: Vec<(Uuid, PathBuf)> = Vec::new();
    for (id, name) in &candidates {
        if let Some(path) = found.get(name) {
            matches.push((*id, path.clone()));
        }
    }

    if !matches.is_empty() {
        record_history(&state, project);
        for (id, path) in &matches {
            let Some(layer) = project.layer_mut_any(*id) else {
                continue;
            };
            let duration = probe_media_duration(&layer.layer_type, path);
            layer.media_path = Some(path.to_string_lossy().to_string());
            if let Some(duration) = duration {
                layer.media_duration = Some(duration);
            }
        }
        project.touch();
    }

    let remaining = all_layers(project)
        .filter(|layer| {
            layer
                .media_path
                .as_ref()
                .is_some_and(|path| !Path::new(path).exists())
        })
        .count();

    Ok(RelinkReport {
        matched: matches.len(),
        remaining,
    })
}

// ─── Autosave / Recovery ─────────────────────────────────────────────────────

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AutosaveInfo {
    path: String,
    saved_at: u64,
    project_name: String,
}

/// Location of the recovery file inside the app's data directory.
fn autosave_file(app: &tauri::AppHandle) -> Result<std::path::PathBuf, String> {
    let dir = app.path().app_data_dir().map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir.join("autosave.ofproj"))
}

/// Persist the current project to the recovery file.
///
/// Writes to a temporary file first so a crash mid-write cannot leave a
/// half-serialized project behind.
#[tauri::command]
fn autosave(app: tauri::AppHandle, state: State<AppState>) -> Result<(), String> {
    let guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_ref().ok_or("No project loaded")?;
    let path = autosave_file(&app)?;
    let json = serde_json::to_string_pretty(project).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("ofproj.tmp");
    std::fs::write(&tmp, json).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())?;
    Ok(())
}

/// Describe the recovery file, or `None` when nothing has been autosaved yet.
#[tauri::command]
fn autosave_info(app: tauri::AppHandle) -> Option<AutosaveInfo> {
    let path = autosave_file(&app).ok()?;
    let meta = std::fs::metadata(&path).ok()?;
    let saved_at = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)?;
    let raw = std::fs::read_to_string(&path).ok()?;
    let project: Project = serde_json::from_str(&raw).ok()?;
    Some(AutosaveInfo {
        path: path.to_string_lossy().to_string(),
        saved_at,
        project_name: project.name,
    })
}

/// Load the recovery file and make it the active project.
#[tauri::command]
fn restore_autosave(app: tauri::AppHandle, state: State<AppState>) -> Result<Project, String> {
    let path = autosave_file(&app)?;
    let raw = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let project: Project = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    *state.timeline.lock().map_err(|e| e.to_string())? = Timeline::new();
    *state.project.lock().map_err(|e| e.to_string())? = Some(project.clone());
    clear_history(&state);
    openflow_media::decoder::clear_preview_cache();
    openflow_gpu::preview_cache::clear();
    if let Ok(mut cache) = state.waveforms.lock() {
        cache.clear();
    }
    Ok(project)
}

/// Delete the recovery file once its contents are no longer needed.
#[tauri::command]
fn clear_autosave(app: tauri::AppHandle) -> Result<(), String> {
    let path = autosave_file(&app)?;
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

// ─── History Commands ────────────────────────────────────────────────────────

/// Restore the project as it was before the most recent edit.
///
/// Returns `false` when there is nothing left to undo.
#[tauri::command]
fn undo(state: State<AppState>) -> Result<bool, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let mut history = state.history.lock().map_err(|e| e.to_string())?;
    match history.undo(project) {
        Some(previous) => {
            *project = previous;
            Ok(true)
        }
        None => Ok(false),
    }
}

/// Re-apply the most recently undone edit.
#[tauri::command]
fn redo(state: State<AppState>) -> Result<bool, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let mut history = state.history.lock().map_err(|e| e.to_string())?;
    match history.redo(project) {
        Some(next) => {
            *project = next;
            Ok(true)
        }
        None => Ok(false),
    }
}

// ─── Layer Commands ──────────────────────────────────────────────────────────

/// Move a layer one step in z-order inside its own composition.
///
/// `direction` is `1` toward the front (drawn later, on top) and `-1` toward the
/// back. Layers at an edge stay put; the call is still a no-op success so the UI
/// does not need to pre-check bounds.
#[tauri::command]
fn move_layer_order(
    layer_id: String,
    direction: i32,
    state: State<AppState>,
) -> Result<Project, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let step = direction.signum();
    if step == 0 {
        return Err("Direction must be non-zero".to_string());
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let (comp_id, index) = layer_location(project, id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    record_history(&state, project);
    if let Some(layers) = layers_mut_for(project, comp_id) {
        let last = layers.len().saturating_sub(1) as i32;
        let target = (index as i32 + step).clamp(0, last);
        if target != index as i32 {
            layers.swap(index, target as usize);
        }
    }
    project.touch();
    Ok(project.clone())
}

#[tauri::command]
fn add_layer(
    spec: NewLayerSpec,
    comp_id: Option<String>,
    state: State<AppState>,
) -> Result<Layer, String> {
    let layer_type = parse_layer_type(&spec.layer_type)?;
    let target_comp = match comp_id.as_deref() {
        Some(raw) if !raw.is_empty() => Some(Uuid::parse_str(raw).map_err(|e| e.to_string())?),
        _ => None,
    };
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let (comp_w, comp_h, comp_duration) = comp_dimensions(project, target_comp)?;
    let target_len = match target_comp {
        None => project.layers.len(),
        Some(id) => project
            .precomp(id)
            .map(|precomp| precomp.layers.len())
            .ok_or_else(|| format!("Pre-comp {id} not found"))?,
    };
    record_history(&state, project);

    let name = spec
        .name
        .unwrap_or_else(|| format!("{:?} Layer {}", layer_type, target_len + 1));
    let mut layer = Layer::new(&name, layer_type);
    layer.width = comp_w;
    layer.height = comp_h;
    layer.x = comp_w / 2.0;
    layer.y = comp_h / 2.0;
    layer.start_time = spec.start_time.unwrap_or(0.0).max(0.0);
    layer.duration = spec
        .duration
        .unwrap_or(comp_duration)
        .min(comp_duration);

    // Pre-comp layers reference an existing composition. Their default clip
    // length follows the nested comp but never exceeds the parent timeline.
    if matches!(layer.layer_type, LayerType::Precomp) {
        let raw = spec
            .precomp_id
            .as_deref()
            .ok_or_else(|| "A pre-comp layer needs a composition".to_string())?;
        let precomp_id = Uuid::parse_str(raw).map_err(|e| e.to_string())?;
        let precomp = project
            .precomp(precomp_id)
            .ok_or_else(|| format!("Pre-comp {precomp_id} not found"))?;
        layer.precomp_id = Some(precomp_id);
        layer.duration = spec
            .duration
            .unwrap_or(precomp.duration)
            .clamp(0.1, comp_duration.max(0.1));
    }

    // Seed text layers so they render real glyphs immediately instead of
    // the empty-content placeholder bars.
    if matches!(layer.layer_type, LayerType::Text) {
        layer.text_content = Some("Text".to_string());
        layer.font_size = Some(96.0);
        layer.color = Some("#ffffff".to_string());
    }

    // Shapes default to a rectangle; the compositor also treats a missing or
    // unknown shape type as a rectangle for older projects.
    if matches!(layer.layer_type, LayerType::Shape) {
        let shape_type = spec
            .shape_type
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| "rectangle".to_string());
        layer.shape_type = Some(shape_type);
    }

    let stored = match target_comp {
        None => project.add_layer(layer),
        Some(id) => {
            let target = layers_mut_for(project, Some(id))
                .ok_or_else(|| format!("Pre-comp {id} not found"))?;
            target.push(layer.clone());
            layer
        }
    };
    project.touch();
    Ok(stored)
}

#[tauri::command]
fn update_layer(mut layer: Layer, state: State<AppState>) -> Result<Layer, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let existing = project
        .layer_any(layer.id)
        .ok_or_else(|| format!("Layer {} not found", layer.id))?;
    // A locked layer rejects edits, but the lock flag itself may be cleared so
    // the UI can unlock it again.
    if existing.locked && layer.locked {
        return Err("Layer is locked".to_string());
    }
    // Keep stored speeds inside the supported range even when a caller skips
    // the frontend clamp.
    layer.speed = openflow_core::clamp_speed(layer.speed);
    record_history(&state, project);
    let slot = project
        .layer_mut_any(layer.id)
        .ok_or_else(|| format!("Layer {} not found", layer.id))?;
    *slot = layer.clone();
    project.touch();
    Ok(layer)
}

#[tauri::command]
fn set_layer_trim(
    layer_id: String,
    offset: f64,
    duration: f64,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer_ref = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if layer_ref.locked {
        return Err("Layer is locked".to_string());
    }
    if !matches!(layer_ref.layer_type, LayerType::Video | LayerType::Audio) {
        return Err("Only video and audio layers can be trimmed".to_string());
    }
    // Remember the old window and link group before mutating so linked
    // siblings can mirror the same source-window change.
    let (old_offset, old_duration, link_group) = (
        layer_ref.media_offset,
        layer_ref.duration,
        layer_ref.link_group.clone(),
    );
    record_history(&state, project);
    let layer = project
        .layer_mut_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    // `duration` is timeline time but the clamp works in source seconds, so
    // scale by the playback speed before and after. At speed 1.0 this is the
    // original trim behaviour.
    let speed = layer.effective_speed();
    let (offset, source_duration) =
        Layer::clamp_trim(offset, duration * speed, layer.media_duration);
    layer.media_offset = offset;
    layer.duration = source_duration / speed;
    let updated = layer.clone();

    // Linked A/V partners share one source window, so mirror the in-point and
    // duration deltas onto every sibling. This is deliberately conservative:
    // start_time is untouched (trimming the source window must not move the
    // clip on the timeline) and siblings are re-clamped to their own source.
    if let Some(group) = link_group {
        let offset_delta = updated.media_offset - old_offset;
        let duration_delta = updated.duration - old_duration;
        for sibling in all_layers_mut(project) {
            if sibling.id == id || sibling.locked {
                continue;
            }
            if sibling.link_group.as_deref() != Some(group.as_str()) {
                continue;
            }
            if !matches!(sibling.layer_type, LayerType::Video | LayerType::Audio) {
                continue;
            }
            let sibling_speed = sibling.effective_speed();
            let (sibling_offset, sibling_source_duration) = Layer::clamp_trim(
                sibling.media_offset + offset_delta,
                (sibling.duration + duration_delta).max(0.05) * sibling_speed,
                sibling.media_duration,
            );
            sibling.media_offset = sibling_offset;
            sibling.duration = sibling_source_duration / sibling_speed;
        }
    }

    project.touch();
    Ok(updated)
}

/// Ripple trim: trim one edge and keep the gap/overlap to later clips constant.
///
/// The edge is clamped like [`set_layer_trim`], additionally limited to one
/// composition frame as the minimum clip length. Every unlocked layer in the
/// same composition whose start is at or after the clip's *original* end (end
/// edge) or strictly after its *original* start (start edge) is then shifted by
/// the applied delta. The whole edit is one history step.
#[tauri::command]
fn ripple_trim(
    layer_id: String,
    edge: String,
    delta: f64,
    state: State<AppState>,
) -> Result<Project, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let edge = TrimEdge::parse(&edge)?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let (comp_id, _) =
        layer_location(project, id).ok_or_else(|| format!("Layer {layer_id} not found"))?;
    let original = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?
        .clone();
    if original.locked {
        return Err("Layer is locked".to_string());
    }
    let original_start = original.start_time;
    let original_end = original.timeline_end();
    let applied = clamped_trim_delta(&original, edge, delta, frame_duration(project));
    if applied.abs() < 1e-9 {
        return Ok(project.clone());
    }
    record_history(&state, project);
    let layers = layers_mut_for(project, comp_id).ok_or("Composition not found")?;
    let index = layers
        .iter()
        .position(|layer| layer.id == id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    apply_trim_delta(&mut layers[index], edge, applied);
    for (i, other) in layers.iter_mut().enumerate() {
        if i == index || other.locked {
            continue;
        }
        let shift = match edge {
            // Clips that start after the edited clip move with the boundary.
            TrimEdge::End => other.start_time >= original_end - 1e-6,
            TrimEdge::Start => other.start_time > original_start + 1e-6,
        };
        if shift {
            other.start_time = (other.start_time + applied).max(0.0);
        }
    }
    project.touch();
    Ok(project.clone())
}

/// Roll trim: move the shared boundary between a clip and its nearest
/// same-class neighbour.
///
/// Neighbour selection is documented on [`roll_trim_in_container`]: the next
/// clip by start time for an end-edge edit, the previous one for a start-edge
/// edit, restricted to the same [`roll_class`] because the project has no
/// tracks. Both clips keep at least one frame. One history step; a request that
/// cannot move the boundary is a no-op that records no history.
#[tauri::command]
fn roll_trim(
    layer_id: String,
    edge: String,
    delta: f64,
    state: State<AppState>,
) -> Result<Project, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let edge = TrimEdge::parse(&edge)?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let (comp_id, _) =
        layer_location(project, id).ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if project.layer_any(id).map(|layer| layer.locked).unwrap_or(false) {
        return Err("Layer is locked".to_string());
    }
    let frame = frame_duration(project);
    // Probe a copy first so a no-op roll does not push a history snapshot.
    let mut probe = layers_mut_for(project, comp_id)
        .ok_or("Composition not found")?
        .clone();
    if !roll_trim_in_container(&mut probe, id, edge, delta, frame)? {
        return Ok(project.clone());
    }
    record_history(&state, project);
    let layers = layers_mut_for(project, comp_id).ok_or("Composition not found")?;
    roll_trim_in_container(layers, id, edge, delta, frame)?;
    project.touch();
    Ok(project.clone())
}

#[tauri::command]
fn delete_layer(layer_id: String, state: State<AppState>) -> Result<bool, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if project
        .layer_any(id)
        .map(|layer| layer.locked)
        .unwrap_or(false)
    {
        return Ok(false);
    }
    record_history(&state, project);
    let removed = project.remove_layer_any(id);
    project.touch();
    Ok(removed)
}

/// Delete several layers in one history step. Unknown and locked ids are
/// ignored.
#[tauri::command]
fn delete_layers(ids: Vec<String>, state: State<AppState>) -> Result<Project, String> {
    let mut parsed = Vec::with_capacity(ids.len());
    for id in ids {
        parsed.push(Uuid::parse_str(&id).map_err(|e| e.to_string())?);
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let existing: Vec<Uuid> = parsed
        .into_iter()
        .filter(|id| {
            project
                .layer_any(*id)
                .map(|layer| !layer.locked)
                .unwrap_or(false)
        })
        .collect();
    if existing.is_empty() {
        return Ok(project.clone());
    }
    record_history(&state, project);
    for id in &existing {
        project.remove_layer_any(*id);
    }
    project.touch();
    Ok(project.clone())
}

/// Delete several layers and close the gap they leave on the timeline.
///
/// The affected span runs from the earliest deleted start to the latest deleted
/// end. Every unlocked layer that starts at or after the span end is pulled left
/// by the span length, clamped at zero. Locked layers are neither deleted nor
/// moved. The whole operation is one history step.
#[tauri::command]
fn ripple_delete_layers(ids: Vec<String>, state: State<AppState>) -> Result<Project, String> {
    let mut parsed = Vec::with_capacity(ids.len());
    for id in ids {
        parsed.push(Uuid::parse_str(&id).map_err(|e| e.to_string())?);
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let existing: Vec<Uuid> = parsed
        .into_iter()
        .filter(|id| {
            project
                .layer_any(*id)
                .map(|layer| !layer.locked)
                .unwrap_or(false)
        })
        .collect();
    if existing.is_empty() {
        return Ok(project.clone());
    }

    record_history(&state, project);
    // Ripple each container independently: a selection can only span multiple
    // containers when it was assembled programmatically, but the logic stays
    // correct in that case.
    ripple_delete_in_container(&mut project.layers, &existing);
    for precomp in &mut project.precomps {
        ripple_delete_in_container(&mut precomp.layers, &existing);
    }
    project.touch();
    Ok(project.clone())
}

/// Insert copies of layers with fresh ids, offset half a second later.
///
/// Used by paste and duplicate. The clipboard lives in the frontend; this
/// command only stores the copies and records a single history step.
#[tauri::command]
fn insert_layers(
    mut layers: Vec<Layer>,
    comp_id: Option<String>,
    state: State<AppState>,
) -> Result<Project, String> {
    let target_comp = match comp_id.as_deref() {
        Some(raw) if !raw.is_empty() => Some(Uuid::parse_str(raw).map_err(|e| e.to_string())?),
        _ => None,
    };
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if layers.is_empty() {
        return Ok(project.clone());
    }
    if let Some(id) = target_comp {
        if project.precomp(id).is_none() {
            return Err(format!("Pre-comp {id} not found"));
        }
    }
    record_history(&state, project);
    let mut group_remap: HashMap<String, String> = HashMap::new();
    for layer in &mut layers {
        layer.id = Uuid::new_v4();
        layer.start_time = (layer.start_time + 0.5).max(0.0);
        // Copies of grouped layers get their own group instead of joining the
        // source group.
        if let Some(source_group) = layer.group_id.take() {
            let mapped = group_remap
                .entry(source_group)
                .or_insert_with(|| Uuid::new_v4().to_string());
            layer.group_id = Some(mapped.clone());
        }
    }
    match layers_mut_for(project, target_comp) {
        Some(target) => target.extend(layers),
        None => return Err("Target pre-comp not found".to_string()),
    }
    project.touch();
    Ok(project.clone())
}

/// Put several layers into one group so they select and move together.
///
/// Fewer than two existing layers is a no-op: there is nothing to group. The
/// operation is a single history step.
#[tauri::command]
fn group_layers(ids: Vec<String>, state: State<AppState>) -> Result<Project, String> {
    let mut parsed = Vec::with_capacity(ids.len());
    for id in ids {
        parsed.push(Uuid::parse_str(&id).map_err(|e| e.to_string())?);
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let existing: Vec<Uuid> = parsed
        .into_iter()
        .filter(|id| project.layer_any(*id).is_some())
        .collect();
    if existing.len() < 2 {
        return Ok(project.clone());
    }
    record_history(&state, project);
    let group_id = Uuid::new_v4().to_string();
    for layer in all_layers_mut(project) {
        if existing.contains(&layer.id) {
            layer.group_id = Some(group_id.clone());
        }
    }
    project.touch();
    Ok(project.clone())
}

/// Clear the group assignment from the given layers and every sibling in the
/// same group. One history step; ungrouped layers are left untouched.
#[tauri::command]
fn ungroup_layers(ids: Vec<String>, state: State<AppState>) -> Result<Project, String> {
    let mut parsed = Vec::with_capacity(ids.len());
    for id in ids {
        parsed.push(Uuid::parse_str(&id).map_err(|e| e.to_string())?);
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let mut group_ids: Vec<String> = Vec::new();
    for id in &parsed {
        if let Some(group_id) = project.layer_any(*id).and_then(|layer| layer.group_id.clone()) {
            if !group_ids.contains(&group_id) {
                group_ids.push(group_id);
            }
        }
    }
    if group_ids.is_empty() {
        return Ok(project.clone());
    }
    record_history(&state, project);
    for layer in all_layers_mut(project) {
        if layer
            .group_id
            .as_ref()
            .map_or(false, |group_id| group_ids.contains(group_id))
        {
            layer.group_id = None;
        }
    }
    project.touch();
    Ok(project.clone())
}

/// Split a layer at a timeline time, also splitting every linked A/V partner.
///
/// The split is one history step. Right halves are inserted directly after
/// their originals, so layer order is preserved. Linked partners are found by
/// walking link groups (a layer shares its group with every partner), and any
/// partner whose window does not contain `time` is left alone. Locked layers
/// reject the whole operation so linked clips can never drift out of sync.
#[tauri::command]
fn split_layer(layer_id: String, time: f64, state: State<AppState>) -> Result<Project, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let target = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if target.locked {
        return Err("Layer is locked".to_string());
    }
    if !time.is_finite() {
        return Err("Split time must be finite".to_string());
    }
    // A cut outside the clip is a no-op, not an error: the UI may ask to split
    // a multi-selection where only some clips span the playhead.
    if target.split_at(time).is_none() {
        return Ok(project.clone());
    }

    // Walk link groups starting from the target so every partner is included.
    let mut ids: Vec<Uuid> = vec![id];
    let mut groups: Vec<String> = target.link_group.iter().cloned().collect();
    let mut index = 0;
    while index < groups.len() {
        let group = groups[index].clone();
        for layer in all_layers(project) {
            if layer.link_group.as_deref() != Some(group.as_str()) {
                continue;
            }
            if !ids.contains(&layer.id) {
                ids.push(layer.id);
            }
            if let Some(next) = layer.link_group.clone() {
                if !groups.contains(&next) {
                    groups.push(next);
                }
            }
        }
        index += 1;
    }
    for member in &ids {
        if project
            .layer_any(*member)
            .map(|layer| layer.locked)
            .unwrap_or(false)
        {
            return Err("A linked layer is locked".to_string());
        }
    }

    record_history(&state, project);
    let mut rights = split_in_container(&mut project.layers, &ids, time);
    for precomp in &mut project.precomps {
        rights.extend(split_in_container(&mut precomp.layers, &ids, time));
    }
    // Nothing actually split (partners all missed the cut): don't touch the
    // project timestamp for a no-op.
    if rights.is_empty() {
        return Ok(project.clone());
    }
    project.touch();
    Ok(project.clone())
}

/// Link several layers into one A/V group so moves, trims and splits stay in
/// lockstep. Requires at least two existing layers.
///
/// The new group id replaces each selected layer's old link. Any unselected
/// layer that shared one of those old groups is unlinked, so a selection pulled
/// out of one link group never leaves dangling partners behind. One history
/// step.
#[tauri::command]
fn link_layers(ids: Vec<String>, state: State<AppState>) -> Result<Project, String> {
    let mut parsed = Vec::with_capacity(ids.len());
    for id in ids {
        parsed.push(Uuid::parse_str(&id).map_err(|e| e.to_string())?);
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let existing: Vec<Uuid> = parsed
        .into_iter()
        .filter(|id| project.layer_any(*id).is_some())
        .collect();
    if existing.len() < 2 {
        return Err("Select at least two layers to link".to_string());
    }
    record_history(&state, project);
    let prior_groups: Vec<String> = existing
        .iter()
        .filter_map(|id| project.layer_any(*id))
        .filter_map(|layer| layer.link_group.clone())
        .collect();
    let group_id = Uuid::new_v4().to_string();
    for layer in all_layers_mut(project) {
        if existing.contains(&layer.id) {
            layer.link_group = Some(group_id.clone());
        } else if layer
            .link_group
            .as_ref()
            .map_or(false, |group| prior_groups.contains(group))
        {
            layer.link_group = None;
        }
    }
    project.touch();
    Ok(project.clone())
}

/// Remove the link from the given layers and every partner that shared their
/// link group. One history step; unlinked layers are left untouched.
#[tauri::command]
fn unlink_layers(ids: Vec<String>, state: State<AppState>) -> Result<Project, String> {
    let mut parsed = Vec::with_capacity(ids.len());
    for id in ids {
        parsed.push(Uuid::parse_str(&id).map_err(|e| e.to_string())?);
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let mut groups: Vec<String> = Vec::new();
    for id in &parsed {
        if let Some(group) = project.layer_any(*id).and_then(|layer| layer.link_group.clone()) {
            if !groups.contains(&group) {
                groups.push(group);
            }
        }
    }
    if groups.is_empty() {
        return Ok(project.clone());
    }
    record_history(&state, project);
    for layer in all_layers_mut(project) {
        let selected = parsed.contains(&layer.id);
        let shares_group = layer
            .link_group
            .as_ref()
            .map_or(false, |group| groups.contains(group));
        if selected || shares_group {
            layer.link_group = None;
        }
    }
    project.touch();
    Ok(project.clone())
}

/// Shift several layers on the timeline by the same delta.
///
/// The delta is clamped so the earliest unlocked selected layer does not move
/// before zero, which keeps the group's relative spacing intact. Locked layers
/// are skipped.
#[tauri::command]
fn move_layers(
    ids: Vec<String>,
    delta_seconds: f64,
    state: State<AppState>,
) -> Result<Project, String> {
    let mut parsed = Vec::with_capacity(ids.len());
    for id in ids {
        parsed.push(Uuid::parse_str(&id).map_err(|e| e.to_string())?);
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    // Asking to move one member of a group moves the whole group: pull in every
    // unlocked sibling that shares a group id with a requested layer.
    let group_ids: Vec<String> = parsed
        .iter()
        .filter_map(|id| project.layer_any(*id))
        .filter_map(|layer| layer.group_id.clone())
        .collect();
    if !group_ids.is_empty() {
        for layer in all_layers(project) {
            if layer.locked || parsed.contains(&layer.id) {
                continue;
            }
            if layer
                .group_id
                .as_ref()
                .map_or(false, |group_id| group_ids.contains(group_id))
            {
                parsed.push(layer.id);
            }
        }
    }
    // Linked A/V partners always move with their sibling, even when only one
    // member was requested. Locked partners are skipped (they stay put).
    let link_groups: Vec<String> = parsed
        .iter()
        .filter_map(|id| project.layer_any(*id))
        .filter_map(|layer| layer.link_group.clone())
        .collect();
    if !link_groups.is_empty() {
        for layer in all_layers(project) {
            if layer.locked || parsed.contains(&layer.id) {
                continue;
            }
            if layer
                .link_group
                .as_ref()
                .map_or(false, |link| link_groups.contains(link))
            {
                parsed.push(layer.id);
            }
        }
    }
    let existing: Vec<Uuid> = parsed
        .into_iter()
        .filter(|id| {
            project
                .layer_any(*id)
                .map(|layer| !layer.locked)
                .unwrap_or(false)
        })
        .collect();
    if existing.is_empty() {
        return Ok(project.clone());
    }
    let min_start = existing
        .iter()
        .filter_map(|id| project.layer_any(*id))
        .map(|layer| layer.start_time)
        .fold(f64::INFINITY, f64::min);
    if !delta_seconds.is_finite() || !min_start.is_finite() {
        return Ok(project.clone());
    }
    let delta = delta_seconds.max(-min_start);
    if delta.abs() < 1e-9 {
        return Ok(project.clone());
    }
    record_history(&state, project);
    for layer in all_layers_mut(project) {
        if existing.contains(&layer.id) {
            layer.start_time = (layer.start_time + delta).max(0.0);
        }
    }
    project.touch();
    Ok(project.clone())
}

/// Add a keyframe at `time` (seconds). `x` is the primary value; `y` is used
/// for two-dimensional properties (position, scale).
#[tauri::command]
fn add_keyframe(
    layer_id: String,
    property: String,
    time: f64,
    x: f64,
    y: Option<f64>,
    easing: Option<String>,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let easing = parse_easing(easing.as_deref().unwrap_or("linear"));
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?
        .locked
    {
        return Err("Layer is locked".to_string());
    }
    record_history(&state, project);
    let layer = project
        .layer_mut_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;

    let time = time.max(0.0);
    match property.to_lowercase().as_str() {
        "position" => insert_keyframe(
            &mut layer.animation.position,
            Keyframe {
                time,
                value: Point { x, y: y.unwrap_or(0.0) },
                easing,
            },
        ),
        "scale" => insert_keyframe(
            &mut layer.animation.scale,
            Keyframe {
                time,
                value: Point { x, y: y.unwrap_or(x) },
                easing,
            },
        ),
        "rotation" => insert_keyframe(
            &mut layer.animation.rotation,
            Keyframe { time, value: x, easing },
        ),
        "opacity" => insert_keyframe(
            &mut layer.animation.opacity,
            Keyframe {
                time,
                value: x.clamp(0.0, 100.0),
                easing,
            },
        ),
        _ => {
            let target = param_target(&property)?;
            insert_param_keyframe(&mut layer.animation, &target, time, x, easing);
        }
    }

    let layer = layer.clone();
    project.touch();
    Ok(layer)
}

#[tauri::command]
fn remove_keyframe(
    layer_id: String,
    property: String,
    time: f64,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?
        .locked
    {
        return Err("Layer is locked".to_string());
    }
    record_history(&state, project);
    let layer = project
        .layer_mut_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;

    match property.to_lowercase().as_str() {
        "position" => remove_keyframe_at(&mut layer.animation.position, time),
        "scale" => remove_keyframe_at(&mut layer.animation.scale, time),
        "rotation" => remove_keyframe_at(&mut layer.animation.rotation, time),
        "opacity" => remove_keyframe_at(&mut layer.animation.opacity, time),
        _ => {
            let target = param_target(&property)?;
            let mut now_empty = false;
            if let Some(frames) = layer.animation.params.get_mut(&target) {
                remove_keyframe_at(frames, time);
                now_empty = frames.is_empty();
            }
            if now_empty {
                layer.animation.params.remove(&target);
            }
        }
    }

    let layer = layer.clone();
    project.touch();
    Ok(layer)
}

/// Re-time every keyframe at `from` to `to` (both layer-local seconds).
///
/// A timeline marker can carry several properties that share one time, so the
/// drag moves them as a group in a single history step.
#[tauri::command]
fn move_keyframes(
    layer_id: String,
    from: f64,
    to: f64,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?
        .locked
    {
        return Err("Layer is locked".to_string());
    }
    let to = to.max(0.0);
    if (to - from).abs() < 1e-5 {
        return project
            .layer_any(id)
            .cloned()
            .ok_or_else(|| format!("Layer {layer_id} not found"));
    }
    record_history(&state, project);
    let layer = project
        .layer_mut_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    move_keyframes_in(&mut layer.animation, from, to);
    let layer = layer.clone();
    project.touch();
    Ok(layer)
}

/// Shift keyframes at `from` to `to` in every animation channel, then re-sort so
/// interpolation keeps working after a marker passes a neighbour.
fn move_keyframes_in(
    animation: &mut openflow_core::LayerAnimation,
    from: f64,
    to: f64,
) {
    fn retime<T>(frames: &mut Vec<Keyframe<T>>, from: f64, to: f64) {
        let mut moved = false;
        for keyframe in frames.iter_mut() {
            if (keyframe.time - from).abs() < 1e-4 {
                keyframe.time = to;
                moved = true;
            }
        }
        if moved {
            frames.sort_by(|a, b| {
                a.time
                    .partial_cmp(&b.time)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
    }

    retime(&mut animation.position, from, to);
    retime(&mut animation.scale, from, to);
    retime(&mut animation.rotation, from, to);
    retime(&mut animation.opacity, from, to);
    for frames in animation.params.values_mut() {
        retime(frames, from, to);
    }
}

// ── Text animation presets ──────────────────────────────────────────────────

/// Clear all keyframes in a channel and insert new ones from a preset.
///
/// Each preset targets position, scale, rotation and/or opacity channels on
/// the text layer. Existing keyframes on those channels are removed before the
/// preset keyframes are inserted, so applying a preset is destructive to
/// whatever was animated before — the undo system provides a safety net.
#[tauri::command]
fn apply_text_preset(
    layer_id: String,
    preset: String,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?
        .locked
    {
        return Err("Layer is locked".to_string());
    }
    record_history(&state, project);
    let layer = project
        .layer_mut_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;

    let anim = &mut layer.animation;
    let duration = layer.duration.max(0.5);
    let x = layer.x;
    let y = layer.y;

    let mk = |time: f64, value: f64, easing: EasingType| Keyframe {
        time,
        value,
        easing,
    };
    let mk_pt = |time: f64, vx: f64, vy: f64, easing: EasingType| Keyframe {
        time,
        value: Point { x: vx, y: vy },
        easing,
    };

    match preset.as_str() {
        "fade_in" => {
            anim.opacity.clear();
            anim.opacity.push(mk(0.0, 0.0, EasingType::Linear));
            anim.opacity.push(mk(duration.min(1.0), 100.0, EasingType::Linear));
        }
        "fade_out" => {
            anim.opacity.clear();
            let start = (duration - 1.0).max(0.0);
            anim.opacity.push(mk(start, 100.0, EasingType::Linear));
            anim.opacity.push(mk(duration, 0.0, EasingType::Linear));
        }
        "slide_in_left" => {
            anim.position.clear();
            anim.position.push(mk_pt(0.0, x - 300.0, y, EasingType::EaseOutQuad));
            anim.position.push(mk_pt(0.5, x, y, EasingType::EaseOutQuad));
        }
        "slide_in_right" => {
            anim.position.clear();
            anim.position.push(mk_pt(0.0, x + 300.0, y, EasingType::EaseOutQuad));
            anim.position.push(mk_pt(0.5, x, y, EasingType::EaseOutQuad));
        }
        "slide_in_top" => {
            anim.position.clear();
            anim.position.push(mk_pt(0.0, x, y - 200.0, EasingType::EaseOutQuad));
            anim.position.push(mk_pt(0.5, x, y, EasingType::EaseOutQuad));
        }
        "slide_in_bottom" => {
            anim.position.clear();
            anim.position.push(mk_pt(0.0, x, y + 200.0, EasingType::EaseOutQuad));
            anim.position.push(mk_pt(0.5, x, y, EasingType::EaseOutQuad));
        }
        "scale_up" => {
            anim.scale.clear();
            anim.scale.push(mk_pt(0.0, 0.0, 0.0, EasingType::EaseOutBack));
            anim.scale.push(mk_pt(0.5, 100.0, 100.0, EasingType::EaseOutBack));
        }
        "scale_down" => {
            anim.scale.clear();
            let start = (duration - 0.5).max(0.0);
            anim.scale.push(mk_pt(start, 100.0, 100.0, EasingType::EaseInBack));
            anim.scale.push(mk_pt(duration, 0.0, 0.0, EasingType::EaseInBack));
        }
        "bounce_in" => {
            anim.scale.clear();
            anim.scale.push(mk_pt(0.0, 0.0, 0.0, EasingType::EaseOutBounce));
            anim.scale.push(mk_pt(0.6, 100.0, 100.0, EasingType::EaseOutBounce));
        }
        "pop_in" => {
            anim.scale.clear();
            anim.scale.push(mk_pt(0.0, 0.0, 0.0, EasingType::EaseOutBack));
            anim.scale.push(mk_pt(0.3, 115.0, 115.0, EasingType::EaseOutBack));
            anim.scale.push(mk_pt(0.5, 100.0, 100.0, EasingType::EaseOutBack));
        }
        "swing_in" => {
            anim.rotation.clear();
            anim.rotation.push(mk(0.0, -15.0, EasingType::EaseOutElastic));
            anim.rotation.push(mk(0.6, 0.0, EasingType::EaseOutElastic));
        }
        "spin_in" => {
            anim.rotation.clear();
            anim.rotation.push(mk(0.0, 360.0, EasingType::EaseOutCubic));
            anim.rotation.push(mk(0.7, 0.0, EasingType::EaseOutCubic));
        }
        _ => return Err(format!("Unknown text preset: {preset}")),
    }

    let layer = layer.clone();
    project.touch();
    Ok(layer)
}

/// Edit an existing keyframe in place. `time` identifies the keyframe; `x`/`y`
/// replace its value, `easing` changes the outgoing interpolation, and
/// `new_time` moves it (columns are re-sorted afterwards).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn update_keyframe(
    layer_id: String,
    property: String,
    time: f64,
    x: Option<f64>,
    y: Option<f64>,
    easing: Option<String>,
    new_time: Option<f64>,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let easing = easing.map(|raw| parse_easing(&raw));
    let target_time = new_time.map(|t| t.max(0.0));
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?
        .locked
    {
        return Err("Layer is locked".to_string());
    }
    record_history(&state, project);
    let layer = project
        .layer_mut_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;

    let found = match property.to_lowercase().as_str() {
        "position" => update_keyframe_at(
            &mut layer.animation.position,
            time,
            |kf| {
                if let Some(v) = x {
                    kf.value.x = v;
                }
                if let Some(v) = y {
                    kf.value.y = v;
                }
            },
            easing,
            target_time,
        ),
        "scale" => update_keyframe_at(
            &mut layer.animation.scale,
            time,
            |kf| {
                if let Some(v) = x {
                    kf.value.x = v;
                }
                if let Some(v) = y {
                    kf.value.y = v;
                }
            },
            easing,
            target_time,
        ),
        "rotation" => update_keyframe_at(
            &mut layer.animation.rotation,
            time,
            |kf| {
                if let Some(v) = x {
                    kf.value = v;
                }
            },
            easing,
            target_time,
        ),
        "opacity" => update_keyframe_at(
            &mut layer.animation.opacity,
            time,
            |kf| {
                if let Some(v) = x {
                    kf.value = v.clamp(0.0, 100.0);
                }
            },
            easing,
            target_time,
        ),
        _ => {
            let target = param_target(&property)?;
            let frames = layer
                .animation
                .params
                .get_mut(&target)
                .ok_or_else(|| format!("No {property} keyframe at {time:.3}s"))?;
            update_keyframe_at(
                frames,
                time,
                |kf| {
                    if let Some(v) = x {
                        kf.value = if target == "volume" {
                            v.clamp(0.0, 4.0)
                        } else {
                            v
                        };
                    }
                },
                easing,
                target_time,
            )
        }
    };

    if !found {
        return Err(format!("No {property} keyframe at {time:.3}s"));
    }

    sort_keyframes(&mut layer.animation.position);
    sort_keyframes(&mut layer.animation.scale);
    sort_keyframes(&mut layer.animation.rotation);
    sort_keyframes(&mut layer.animation.opacity);
    for frames in layer.animation.params.values_mut() {
        sort_keyframes(frames);
    }

    let layer = layer.clone();
    project.touch();
    Ok(layer)
}

fn update_keyframe_at<T>(
    frames: &mut [Keyframe<T>],
    time: f64,
    update: impl FnOnce(&mut Keyframe<T>),
    easing: Option<EasingType>,
    new_time: Option<f64>,
) -> bool {
    let Some(keyframe) = frames
        .iter_mut()
        .find(|k| (k.time - time).abs() < 1e-4)
    else {
        return false;
    };
    update(keyframe);
    if let Some(easing) = easing {
        keyframe.easing = easing;
    }
    if let Some(new_time) = new_time {
        keyframe.time = new_time;
    }
    true
}

fn sort_keyframes<T>(frames: &mut [Keyframe<T>]) {
    frames.sort_by(|a, b| {
        a.time
            .partial_cmp(&b.time)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
}

#[tauri::command]
fn evaluate_layer(
    layer_id: String,
    time: f64,
    state: State<AppState>,
) -> Result<EvaluatedTransform, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_ref().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;

    // Keyframes are stored in layer-local seconds, the same clock the
    // compositor samples them on. The inspector passes timeline time, so shift
    // by the layer's in point before evaluating.
    let local = (time - layer.start_time).max(0.0);
    let position = evaluate_keyframe(&layer.animation.position, local)
        .unwrap_or(Point { x: layer.x, y: layer.y });
    let scale = evaluate_keyframe(&layer.animation.scale, local)
        .unwrap_or(Point { x: 100.0, y: 100.0 });
    let rotation = evaluate_keyframe(&layer.animation.rotation, local)
        .unwrap_or(layer.rotation_z);
    let opacity = evaluate_keyframe(&layer.animation.opacity, local).unwrap_or(100.0);

    Ok(EvaluatedTransform {
        x: position.x,
        y: position.y,
        scale_x: scale.x,
        scale_y: scale.y,
        rotation,
        opacity,
    })
}

/// Evaluate every animated generic parameter (effect params, layer volume) at
/// `time`, so the inspector can show the value the renderer will use.
///
/// Only targets that actually have keyframes are returned; callers keep their
/// static value for everything else.
#[tauri::command]
fn evaluate_layer_params(
    layer_id: String,
    time: f64,
    state: State<AppState>,
) -> Result<std::collections::HashMap<String, f64>, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_ref().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;

    // Same local-clock convention as `evaluate_layer`: keyframes are stored
    // relative to the layer's in point, callers pass timeline time.
    let local = (time - layer.start_time).max(0.0);
    let mut values = std::collections::HashMap::new();
    for (target, frames) in &layer.animation.params {
        if let Some(value) = evaluate_keyframe(frames, local) {
            values.insert(target.clone(), value);
        }
    }
    Ok(values)
}

// ─── Effect Commands ─────────────────────────────────────────────────────────

/// Resolve a position in an effect stack. The frontend sends the instance id
/// for new stacks; legacy name-based callers still resolve by `effect_id`, so
/// both forms keep working after the per-instance id was introduced.
fn find_effect_index(effects: &[ActiveEffect], key: &str) -> Option<usize> {
    effects
        .iter()
        .position(|effect| effect.id.to_string() == key)
        .or_else(|| effects.iter().position(|effect| effect.effect_id == key))
}

#[tauri::command]
fn apply_effect(
    effect_name: String,
    params: Option<std::collections::HashMap<String, serde_json::Value>>,
    state: State<AppState>,
) -> Result<Vec<ActiveEffect>, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let effect_id = effect_name.to_lowercase().replace(' ', "_").replace('-', "_");
    if !project.effects.iter().any(|e| e.effect_id == effect_id) {
        record_history(&state, project);
        project.effects.push(ActiveEffect {
            id: Uuid::new_v4(),
            effect_id,
            params: params.unwrap_or_default(),
            enabled: true,
        });
        project.touch();
    }
    Ok(project.effects.clone())
}

/// Insert a copy of an existing effect right after it, with a new instance id
/// and the same parameters, so both copies can be tuned independently.
#[tauri::command]
fn duplicate_effect(
    effect_id: String,
    state: State<AppState>,
) -> Result<Vec<ActiveEffect>, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let Some(index) = find_effect_index(&project.effects, &effect_id) else {
        return Ok(project.effects.clone());
    };
    record_history(&state, project);
    let mut copy = project.effects[index].clone();
    copy.id = Uuid::new_v4();
    project.effects.insert(index + 1, copy);
    project.touch();
    Ok(project.effects.clone())
}

#[tauri::command]
fn set_effect_param(
    effect_id: String,
    key: String,
    value: f64,
    state: State<AppState>,
) -> Result<Vec<ActiveEffect>, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let index = find_effect_index(&project.effects, &effect_id);
    if let Some(index) = index {
        record_history(&state, project);
        let effect = &mut project.effects[index];
        effect.params.insert(key, serde_json::json!(value));
        project.touch();
    }
    Ok(project.effects.clone())
}

/// Text parameters carry curve data (`"x,y;x,y;..."`). The compositor ignores
/// anything it cannot parse, so the only check here is a size cap: a
/// hand-edited project should not be able to stuff megabytes into one param.
fn sanitize_text_param(value: String) -> Result<String, String> {
    const MAX_TEXT_PARAM: usize = 4096;
    if value.len() > MAX_TEXT_PARAM {
        return Err("Parameter is too long".to_string());
    }
    Ok(value)
}

/// Set a text-valued effect parameter. An empty value removes the key.
#[tauri::command]
fn set_effect_text_param(
    effect_id: String,
    key: String,
    value: String,
    state: State<AppState>,
) -> Result<Vec<ActiveEffect>, String> {
    let value = sanitize_text_param(value)?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let index = find_effect_index(&project.effects, &effect_id);
    if let Some(index) = index {
        record_history(&state, project);
        let effect = &mut project.effects[index];
        if value.is_empty() {
            effect.params.remove(&key);
        } else {
            effect.params.insert(key, serde_json::Value::String(value));
        }
        project.touch();
    }
    Ok(project.effects.clone())
}

#[tauri::command]
fn toggle_effect(
    effect_id: String,
    state: State<AppState>,
) -> Result<Vec<ActiveEffect>, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let index = find_effect_index(&project.effects, &effect_id);
    if let Some(index) = index {
        record_history(&state, project);
        let effect = &mut project.effects[index];
        effect.enabled = !effect.enabled;
        project.touch();
    }
    Ok(project.effects.clone())
}

#[tauri::command]
fn remove_effect(
    effect_id: String,
    state: State<AppState>,
) -> Result<Vec<ActiveEffect>, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if let Some(index) = find_effect_index(&project.effects, &effect_id) {
        record_history(&state, project);
        project.effects.remove(index);
        project.touch();
    }
    Ok(project.effects.clone())
}

#[tauri::command]
fn apply_layer_effect(
    layer_id: String,
    effect_name: String,
    params: Option<std::collections::HashMap<String, serde_json::Value>>,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let locked = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?
        .locked;
    if locked {
        return Err("Layer is locked".to_string());
    }
    let effect_id = effect_name.to_lowercase().replace(' ', "_").replace('-', "_");
    let exists = project
        .layer_any(id)
        .map(|layer| layer.effects.iter().any(|effect| effect.effect_id == effect_id))
        .unwrap_or(false);
    if !exists {
        record_history(&state, project);
        let layer = project
            .layer_mut_any(id)
            .ok_or_else(|| format!("Layer {layer_id} not found"))?;
        layer.effects.push(ActiveEffect {
            id: Uuid::new_v4(),
            effect_id,
            params: params.unwrap_or_default(),
            enabled: true,
        });
        project.touch();
    }
    project
        .layer_any(id)
        .cloned()
        .ok_or_else(|| format!("Layer {layer_id} not found"))
}

/// Copy one of a layer's effects in place, giving the copy its own instance id.
#[tauri::command]
fn duplicate_layer_effect(
    layer_id: String,
    effect_id: String,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if layer.locked {
        return Err("Layer is locked".to_string());
    }
    let Some(index) = find_effect_index(&layer.effects, &effect_id) else {
        return project
            .layer_any(id)
            .cloned()
            .ok_or_else(|| format!("Layer {layer_id} not found"));
    };
    record_history(&state, project);
    let layer = project
        .layer_mut_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    let mut copy = layer.effects[index].clone();
    copy.id = Uuid::new_v4();
    layer.effects.insert(index + 1, copy);
    project.touch();
    project
        .layer_any(id)
        .cloned()
        .ok_or_else(|| format!("Layer {layer_id} not found"))
}

#[tauri::command]
fn set_layer_effect_param(
    layer_id: String,
    effect_id: String,
    key: String,
    value: f64,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if layer.locked {
        return Err("Layer is locked".to_string());
    }
    let index = find_effect_index(&layer.effects, &effect_id);
    if let Some(index) = index {
        record_history(&state, project);
        let layer = project
            .layer_mut_any(id)
            .ok_or_else(|| format!("Layer {layer_id} not found"))?;
        layer.effects[index]
            .params
            .insert(key, serde_json::json!(value));
        project.touch();
    }
    project
        .layer_any(id)
        .cloned()
        .ok_or_else(|| format!("Layer {layer_id} not found"))
}

/// Set a text-valued parameter on one of a layer's effects. Mirrors
/// `set_effect_text_param`, including the locked-layer check.
#[tauri::command]
fn set_layer_effect_text_param(
    layer_id: String,
    effect_id: String,
    key: String,
    value: String,
    state: State<AppState>,
) -> Result<Layer, String> {
    let value = sanitize_text_param(value)?;
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if layer.locked {
        return Err("Layer is locked".to_string());
    }
    let index = find_effect_index(&layer.effects, &effect_id);
    if let Some(index) = index {
        record_history(&state, project);
        let layer = project
            .layer_mut_any(id)
            .ok_or_else(|| format!("Layer {layer_id} not found"))?;
        let effect = &mut layer.effects[index];
        if value.is_empty() {
            effect.params.remove(&key);
        } else {
            effect.params.insert(key, serde_json::Value::String(value));
        }
        project.touch();
    }
    project
        .layer_any(id)
        .cloned()
        .ok_or_else(|| format!("Layer {layer_id} not found"))
}

#[tauri::command]
fn toggle_layer_effect(
    layer_id: String,
    effect_id: String,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if layer.locked {
        return Err("Layer is locked".to_string());
    }
    let index = find_effect_index(&layer.effects, &effect_id);
    if let Some(index) = index {
        record_history(&state, project);
        let layer = project
            .layer_mut_any(id)
            .ok_or_else(|| format!("Layer {layer_id} not found"))?;
        layer.effects[index].enabled = !layer.effects[index].enabled;
        project.touch();
    }
    project
        .layer_any(id)
        .cloned()
        .ok_or_else(|| format!("Layer {layer_id} not found"))
}

#[tauri::command]
fn move_effect(
    effect_id: String,
    delta: i32,
    state: State<AppState>,
) -> Result<Vec<ActiveEffect>, String> {
    if delta == 0 {
        let guard = state.project.lock().map_err(|e| e.to_string())?;
        let project = guard.as_ref().ok_or("No project loaded")?;
        return Ok(project.effects.clone());
    }
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let pos = find_effect_index(&project.effects, &effect_id)
        .ok_or_else(|| format!("Effect {effect_id} not found"))?;
    let target = (pos as i32 + delta).clamp(0, project.effects.len() as i32 - 1) as usize;
    if target != pos {
        record_history(&state, project);
        let effect = project.effects.remove(pos);
        project.effects.insert(target, effect);
        project.touch();
    }
    Ok(project.effects.clone())
}

#[tauri::command]
fn move_layer_effect(
    layer_id: String,
    effect_id: String,
    delta: i32,
    state: State<AppState>,
) -> Result<Layer, String> {
    if delta == 0 {
        let guard = state.project.lock().map_err(|e| e.to_string())?;
        let project = guard.as_ref().ok_or("No project loaded")?;
        let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
        return project
            .layer_any(id)
            .cloned()
            .ok_or_else(|| format!("Layer {layer_id} not found"));
    }
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if layer.locked {
        return Err("Layer is locked".to_string());
    }
    let pos = find_effect_index(&layer.effects, &effect_id)
        .ok_or_else(|| format!("Effect {effect_id} not found on layer"))?;
    let target = (pos as i32 + delta).clamp(0, layer.effects.len() as i32 - 1) as usize;
    if target != pos {
        record_history(&state, project);
        let layer = project
            .layer_mut_any(id)
            .ok_or_else(|| format!("Layer {layer_id} not found"))?;
        let effect = layer.effects.remove(pos);
        layer.effects.insert(target, effect);
        project.touch();
    }
    project
        .layer_any(id)
        .cloned()
        .ok_or_else(|| format!("Layer {layer_id} not found"))
}

#[tauri::command]
fn remove_layer_effect(
    layer_id: String,
    effect_id: String,
    state: State<AppState>,
) -> Result<Layer, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if layer.locked {
        return Err("Layer is locked".to_string());
    }
    if let Some(index) = find_effect_index(&layer.effects, &effect_id) {
        record_history(&state, project);
        let layer = project
            .layer_mut_any(id)
            .ok_or_else(|| format!("Layer {layer_id} not found"))?;
        layer.effects.remove(index);
        project.touch();
    }
    project
        .layer_any(id)
        .cloned()
        .ok_or_else(|| format!("Layer {layer_id} not found"))
}

// ─── Marker Commands ─────────────────────────────────────────────────────────

/// Trim a user-supplied marker name to something a ruler chip can display.
fn sanitize_marker_name(raw: &str) -> String {
    raw.trim().chars().take(120).collect()
}

#[tauri::command]
fn add_marker(
    time: f64,
    name: Option<String>,
    state: State<AppState>,
) -> Result<Vec<Marker>, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let duration = project.composition.duration;
    let time = if time.is_finite() {
        time.clamp(0.0, duration)
    } else {
        0.0
    };
    record_history(&state, project);
    project.markers.push(Marker {
        id: Uuid::new_v4(),
        time,
        name: sanitize_marker_name(name.as_deref().unwrap_or("")),
    });
    project.markers.sort_by(|a, b| {
        a.time
            .partial_cmp(&b.time)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    project.touch();
    Ok(project.markers.clone())
}

#[tauri::command]
fn remove_marker(marker_id: String, state: State<AppState>) -> Result<Vec<Marker>, String> {
    let id = Uuid::parse_str(&marker_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    if project.markers.iter().any(|marker| marker.id == id) {
        record_history(&state, project);
        project.markers.retain(|marker| marker.id != id);
        project.touch();
    }
    Ok(project.markers.clone())
}

#[tauri::command]
fn rename_marker(
    marker_id: String,
    name: String,
    state: State<AppState>,
) -> Result<Vec<Marker>, String> {
    let id = Uuid::parse_str(&marker_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let exists = project.markers.iter().any(|marker| marker.id == id);
    if exists {
        record_history(&state, project);
        if let Some(marker) = project.markers.iter_mut().find(|marker| marker.id == id) {
            marker.name = sanitize_marker_name(&name);
        }
        project.touch();
    }
    Ok(project.markers.clone())
}

/// Move an existing marker to `time`, clamped to the composition and re-sorted
/// so the chip strip and the ruler flags keep the same order.
#[tauri::command]
fn move_marker(
    marker_id: String,
    time: f64,
    state: State<AppState>,
) -> Result<Vec<Marker>, String> {
    let id = Uuid::parse_str(&marker_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let duration = project.composition.duration;
    let time = if time.is_finite() {
        time.clamp(0.0, duration)
    } else {
        0.0
    };
    if project.markers.iter().any(|marker| marker.id == id) {
        record_history(&state, project);
        if let Some(marker) = project.markers.iter_mut().find(|marker| marker.id == id) {
            marker.time = time;
        }
        project.markers.sort_by(|a, b| {
            a.time
                .partial_cmp(&b.time)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        project.touch();
    }
    Ok(project.markers.clone())
}

// ─── Timeline Commands ───────────────────────────────────────────────────────

#[tauri::command]
fn seek(time: f64, state: State<AppState>) -> Result<f64, String> {
    let duration = {
        let guard = state.project.lock().map_err(|e| e.to_string())?;
        guard
            .as_ref()
            .map(|p| p.composition.duration)
            .unwrap_or(10.0)
    };
    let mut timeline = state.timeline.lock().map_err(|e| e.to_string())?;
    timeline.seek(time, duration);
    Ok(timeline.current_time)
}

#[tauri::command]
fn toggle_play(state: State<AppState>) -> Result<bool, String> {
    let mut timeline = state.timeline.lock().map_err(|e| e.to_string())?;
    timeline.toggle_play();
    Ok(timeline.playing)
}

#[tauri::command]
fn set_playing(playing: bool, state: State<AppState>) -> Result<bool, String> {
    let mut timeline = state.timeline.lock().map_err(|e| e.to_string())?;
    timeline.playing = playing;
    Ok(timeline.playing)
}

#[tauri::command]
fn get_timeline(state: State<AppState>) -> Result<TimelineState, String> {
    let timeline = state.timeline.lock().map_err(|e| e.to_string())?;
    Ok(TimelineState {
        current_time: timeline.current_time,
        playing: timeline.playing,
    })
}

/// Set the master output gain applied after the per-layer mix.
#[tauri::command]
fn set_master_volume(volume: f64, state: State<AppState>) -> Result<Project, String> {
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    record_history(&state, project);
    project.composition.master_volume = volume.clamp(0.0, 4.0);
    project.touch();
    Ok(project.clone())
}

/// Return normalized peak amplitudes (0..1) for a layer's audio, one value per
/// bucket, so the timeline can draw a waveform without shipping decoded audio
/// to the frontend.
#[tauri::command]
async fn layer_waveform(
    layer_id: String,
    buckets: Option<usize>,
    state: State<'_, AppState>,
) -> Result<Vec<f32>, String> {
    let buckets = buckets.unwrap_or(240).clamp(32, 2000);
    let (path, offset, duration, cache_key) = {
        let guard = state.project.lock().map_err(|e| e.to_string())?;
        let project = guard.as_ref().ok_or("No project loaded")?;
        let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
        let layer = project.layer_any(id).ok_or("Layer not found")?;
        if !matches!(&layer.layer_type, LayerType::Audio | LayerType::Video) {
            return Err("Layer has no audio".to_string());
        }
        let path = layer.media_path.clone().ok_or("Layer has no media")?;
        let offset = layer.media_offset.max(0.0);
        // The audible source window is `duration * speed`; drawing only
        // `duration` seconds would cut the waveform short for sped-up clips.
        let mut duration = layer.duration.max(0.0) * layer.effective_speed();
        if let Some(source) = layer.media_duration {
            duration = duration.min((source - offset).max(0.0));
        }
        if duration <= 0.0 {
            return Ok(Vec::new());
        }
        let key = format!("{path}|{offset:.3}|{duration:.3}|{buckets}");
        (path, offset, duration, key)
    };

    if let Ok(cache) = state.waveforms.lock() {
        if let Some(peaks) = cache.get(&cache_key) {
            return Ok((**peaks).clone());
        }
    }

    let peaks = tokio::task::spawn_blocking(move || {
        openflow_media::audio::decode_audio_file_range(
            std::path::Path::new(&path),
            offset,
            duration,
        )
        .map(|audio| compute_peaks(&audio, buckets))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if let Ok(mut cache) = state.waveforms.lock() {
        if cache.len() >= 64 {
            cache.clear();
        }
        cache.insert(cache_key, Arc::new(peaks.clone()));
    }
    Ok(peaks)
}

/// Reduce interleaved PCM to per-bucket peak amplitudes for waveform drawing.
fn compute_peaks(audio: &openflow_media::audio::DecodedAudio, buckets: usize) -> Vec<f32> {
    let channels = audio.channels.max(1);
    let total_frames = audio.samples.len() / channels;
    let mut peaks = vec![0f32; buckets.max(1)];
    if total_frames == 0 {
        return peaks;
    }
    let buckets = peaks.len();
    for (bucket, peak) in peaks.iter_mut().enumerate() {
        let from = bucket * total_frames / buckets;
        let to = ((bucket + 1) * total_frames / buckets)
            .max(from + 1)
            .min(total_frames);
        let mut amplitude = 0f32;
        for frame in from..to {
            let base = frame * channels;
            for channel in 0..channels {
                if let Some(value) = audio.samples.get(base + channel) {
                    amplitude = amplitude.max(value.abs());
                }
            }
        }
        *peak = amplitude.min(1.0);
    }
    peaks
}

/// Render the current frame as a base64 PNG data URL for canvas display.
///
/// `comp_id` selects a pre-composition to preview; omitting it renders the
/// main composition.
#[tauri::command]
async fn render_frame_command(
    time_seconds: f64,
    max_width: Option<u32>,
    comp_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let project = {
        let guard = state.project.lock().map_err(|e| e.to_string())?;
        guard.as_ref().ok_or("No project loaded")?.clone()
    };
    let comp = match comp_id.as_deref() {
        Some(raw) if !raw.is_empty() => Some(Uuid::parse_str(raw).map_err(|e| e.to_string())?),
        _ => None,
    };

    // Rasterizing (including video decode) is blocking, so run it off the UI
    // thread.
    tokio::task::spawn_blocking(move || {
        render_comp_frame_scaled(&project, comp, time_seconds, max_width)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Warm the preview frame cache with the frames that playback is about to
/// show.
///
/// The decode-ahead pass runs on a detached thread and requests one frame at a
/// time, so an on-demand render only ever waits behind a single decode. Every
/// call bumps a generation counter: a new request (or `frames = 0`, which the
/// frontend sends when playback stops) cancels the running pass at its next
/// frame boundary.
#[tauri::command]
fn prefetch_preview(
    time_seconds: f64,
    fps: f64,
    frames: u32,
    max_width: Option<u32>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let project = {
        let guard = state.project.lock().map_err(|e| e.to_string())?;
        guard.as_ref().ok_or("No project loaded")?.clone()
    };
    let fps = if fps.is_finite() && fps > 0.0 { fps } else { 30.0 };
    let width = max_width.unwrap_or(640).clamp(1, 640);
    let count = frames.min(120);

    // Supersede any older pass. If one is still running it will notice the new
    // generation and stop; the caller can try again on the next rendered frame.
    let generation = state.prefetch.generation.fetch_add(1, Ordering::SeqCst) + 1;
    if count == 0 {
        return Ok(());
    }
    if state.prefetch.active.swap(true, Ordering::SeqCst) {
        return Ok(());
    }

    let prefetch = state.prefetch.clone();
    let worker = prefetch.clone();
    let spawned = std::thread::Builder::new()
        .name("openflow-prefetch".into())
        .spawn(move || {
            let end = project.composition.duration;
            'frames: for offset in 1..=count {
                if worker.generation.load(Ordering::SeqCst) != generation {
                    break;
                }
                let time = time_seconds + offset as f64 / fps;
                if time > end {
                    break;
                }
                for layer in &project.layers {
                    if !layer.enabled || !layer.visible || !matches!(layer.layer_type, LayerType::Video)
                    {
                        continue;
                    }
                    if time < layer.start_time || time > layer.start_time + layer.duration {
                        continue;
                    }
                    let Some(path) = layer.media_path.as_deref() else {
                        continue;
                    };
                    let source = layer.source_time_at(time);
                    if source < 0.0 {
                        continue;
                    }
                    if let Some(duration) = layer.media_duration {
                        if source >= duration {
                            continue;
                        }
                    }
                    // Already-cached frames return immediately, so this loop
                    // naturally skips over anything the cache still holds. The
                    // bounded preview cache is the same one the compositor
                    // reads, so prefetched frames are actually reused.
                    let _ = openflow_gpu::preview_cache::decode_preview_video_frame(
                        std::path::Path::new(path),
                        source,
                        width,
                        layer.media_offset,
                        fps,
                    );
                    if worker.generation.load(Ordering::SeqCst) != generation {
                        break 'frames;
                    }
                }
            }
            worker.active.store(false, Ordering::SeqCst);
        });

    if let Err(error) = spawned {
        prefetch.active.store(false, Ordering::SeqCst);
        return Err(error.to_string());
    }
    Ok(())
}

/// Create an empty pre-composition. Dimensions and duration default to the
/// current composition when `comp_id` is supplied (or the main composition).
#[tauri::command]
fn create_precomp(
    name: Option<String>,
    width: Option<u32>,
    height: Option<u32>,
    duration: Option<f64>,
    comp_id: Option<String>,
    state: State<AppState>,
) -> Result<Precomp, String> {
    let target_comp = match comp_id.as_deref() {
        Some(raw) if !raw.is_empty() => Some(Uuid::parse_str(raw).map_err(|e| e.to_string())?),
        _ => None,
    };
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let (base_w, base_h, base_duration) = comp_dimensions(project, target_comp)?;
    record_history(&state, project);

    let name = name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("Pre-comp {}", project.precomps.len() + 1));
    let precomp = Precomp {
        id: Uuid::new_v4(),
        name,
        width: width.unwrap_or(base_w.round().max(1.0) as u32).max(1),
        height: height.unwrap_or(base_h.round().max(1.0) as u32).max(1),
        duration: duration.unwrap_or(base_duration).max(0.1),
        background_color: None,
        layers: Vec::new(),
        effects: Vec::new(),
    };
    project.precomps.push(precomp.clone());
    project.touch();
    Ok(precomp)
}

/// Replace a pre-comp layer with the layers of its composition.
///
/// Inner layers are offset in time by the pre-comp clip's in point and mapped
/// from the pre-comp canvas into the parent composition using the clip's
/// position, size and rotation. The pre-comp itself is removed when nothing
/// else references it.
#[tauri::command]
fn explode_precomp(layer_id: String, state: State<AppState>) -> Result<Project, String> {
    let id = Uuid::parse_str(&layer_id).map_err(|e| e.to_string())?;
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let layer = project
        .layer_any(id)
        .cloned()
        .ok_or_else(|| format!("Layer {layer_id} not found"))?;
    if layer.locked {
        return Err("Layer is locked".to_string());
    }
    if !matches!(layer.layer_type, LayerType::Precomp) {
        return Err("Layer is not a pre-comp".to_string());
    }
    let precomp_id = layer
        .precomp_id
        .ok_or_else(|| "Pre-comp layer has no composition".to_string())?;
    let precomp = project
        .precomp(precomp_id)
        .cloned()
        .ok_or_else(|| format!("Pre-comp {precomp_id} not found"))?;
    let (comp_id, index) =
        layer_location(project, id).ok_or_else(|| format!("Layer {layer_id} not found"))?;

    record_history(&state, project);

    let factor = if precomp.width > 0 && layer.width > 0.0 {
        layer.width / precomp.width as f64
    } else {
        1.0
    };
    let (sin, cos) = layer.rotation_z.to_radians().sin_cos();
    let centre_x = precomp.width as f64 / 2.0;
    let centre_y = precomp.height as f64 / 2.0;
    let mut exploded = Vec::with_capacity(precomp.layers.len());
    let mut group_remap: HashMap<String, String> = HashMap::new();
    for inner in &precomp.layers {
        let mut copy = inner.clone();
        // Fresh ids keep the merged layers distinct from anything left inside
        // the pre-comp (which may still be referenced by other layers).
        copy.id = Uuid::new_v4();
        if let Some(group_id) = copy.group_id.clone() {
            let mapped = group_remap
                .entry(group_id)
                .or_insert_with(|| Uuid::new_v4().to_string())
                .clone();
            copy.group_id = Some(mapped);
        }
        let dx = (inner.x - centre_x) * factor;
        let dy = (inner.y - centre_y) * factor;
        copy.x = layer.x + dx * cos - dy * sin;
        copy.y = layer.y + dx * sin + dy * cos;
        copy.width = inner.width * factor;
        copy.height = inner.height * factor;
        copy.rotation_z = inner.rotation_z + layer.rotation_z;
        copy.start_time = layer.start_time + inner.start_time;
        exploded.push(copy);
    }

    match layers_mut_for(project, comp_id) {
        Some(target) => {
            if index <= target.len() {
                target.splice(index..=index, exploded);
            } else {
                target.extend(exploded);
            }
        }
        None => return Err("Layer container not found".to_string()),
    }

    let still_used = all_layers(project).any(|layer| layer.precomp_id == Some(precomp_id));
    if !still_used {
        project.precomps.retain(|precomp| precomp.id != precomp_id);
    }
    project.touch();
    Ok(project.clone())
}

/// Open a native file picker and create an Image/Video layer for the chosen
/// file. Returns `None` if the user cancels.
#[tauri::command]
async fn import_media(
    app: tauri::AppHandle,
    comp_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<Option<Layer>, String> {
    let Some(path) = pick_media_file(&app, "Import Media").await? else {
        return Ok(None);
    };
    let target_comp = match comp_id.as_deref() {
        Some(raw) if !raw.is_empty() => Some(Uuid::parse_str(raw).map_err(|e| e.to_string())?),
        _ => None,
    };

    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let (comp_w, comp_h, comp_duration) = comp_dimensions(project, target_comp)?;
    record_history(&state, project);

    let layer = layer_from_path(&path, comp_w, comp_h, comp_duration);
    match layers_mut_for(project, target_comp) {
        Some(target) => target.push(layer.clone()),
        None => return Err("Target pre-comp not found".to_string()),
    }
    project.touch();
    Ok(Some(layer))
}

/// Import an `.srt` file as one styled Text layer per cue on the main timeline.
/// Returns the created layers (empty when the user cancels), so the caller can
/// refresh and select them.
#[tauri::command]
async fn import_subtitles(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<Vec<Layer>, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("Import Subtitles")
        .add_filter("SubRip subtitles", &["srt"])
        .pick_file(move |picked| {
            let _ = tx.send(picked);
        });

    let picked = rx.await.map_err(|e| e.to_string())?;
    let Some(picked) = picked else {
        return Ok(Vec::new());
    };
    let path = picked.into_path().map_err(|e| e.to_string())?;
    let raw = std::fs::read_to_string(&path)
        .map_err(|e| format!("Could not read subtitles: {e}"))?;
    let cues = openflow_core::subtitles::parse_srt(&raw);
    if cues.is_empty() {
        return Err("No usable subtitle cues found".to_string());
    }

    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;
    let comp_w = project.composition.width as f64;
    let comp_h = project.composition.height as f64;
    let comp_duration = project.composition.duration;
    record_history(&state, project);

    // Caption style: centred, bottom-weighted, with a thin outline so white
    // text stays readable over any footage. Wrap to the caption box.
    let base_font = (comp_h * 0.055).clamp(24.0, 120.0);
    let mut created = Vec::with_capacity(cues.len());
    for (index, cue) in cues.iter().enumerate() {
        let mut layer = Layer::new(&format!("Subtitle {}", index + 1), LayerType::Text);
        layer.text_content = Some(cue.text.clone());
        layer.font_size = Some(base_font);
        layer.color = Some("#ffffff".to_string());
        layer.stroke_color = Some("#000000".to_string());
        layer.stroke_width = Some((base_font * 0.06).max(1.0));
        layer.text_align = Some("center".to_string());
        layer.text_wrap = true;
        layer.width = comp_w * 0.82;
        layer.height = comp_h;
        layer.x = comp_w / 2.0;
        layer.y = comp_h * 0.86;
        layer.label_color = Some("#ffd166".to_string());
        layer.start_time = cue.start.min(comp_duration);
        let available = (comp_duration - layer.start_time).max(0.04);
        layer.duration = (cue.end - cue.start).clamp(0.04, available);
        created.push(project.add_layer(layer));
    }
    project.touch();
    Ok(created)
}

/// Build an image/video/audio layer for a media file, sized to the composition.
///
/// Shared by the dialog picker and drag-and-drop so both paths behave the same.
fn layer_from_path(
    path: &std::path::Path,
    comp_w: f64,
    comp_h: f64,
    comp_duration: f64,
) -> Layer {
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "Imported Media".to_string());
    let is_video = openflow_media::is_video_path(path);
    let is_audio = openflow_media::audio::is_audio_path(path);
    let layer_type = if is_video {
        LayerType::Video
    } else if is_audio {
        LayerType::Audio
    } else {
        LayerType::Image
    };
    let mut layer = Layer::new(&name, layer_type);
    layer.media_path = Some(path.to_string_lossy().to_string());

    if is_audio {
        let source_duration = openflow_media::audio::probe_audio_duration(path);
        let duration = source_duration.unwrap_or(5.0);
        layer.width = comp_w * 0.6;
        layer.height = 40.0;
        layer.x = comp_w / 2.0;
        layer.y = comp_h / 2.0;
        layer.duration = duration.clamp(0.1, comp_duration.max(0.1));
        layer.media_duration = source_duration.filter(|seconds| *seconds > 0.0);
    } else {
        let probed = openflow_media::probe(path);
        let info = probed.unwrap_or(openflow_media::MediaInfo {
            width: 1920,
            height: 1080,
            duration: 5.0,
            fps: 30.0,
        });

        let fit = (comp_w / info.width.max(1) as f64).min(comp_h / info.height.max(1) as f64);
        layer.width = info.width.max(1) as f64 * fit;
        layer.height = info.height.max(1) as f64 * fit;
        layer.x = comp_w / 2.0;
        layer.y = comp_h / 2.0;
        layer.duration = if is_video {
            info.duration.clamp(0.1, comp_duration.max(0.1))
        } else {
            comp_duration
        };
        if is_video {
            // Remember the source length so the trim UI can clamp the out
            // point instead of running past the end of the file.
            layer.media_duration = Some(info.duration).filter(|seconds| *seconds > 0.0);
        }
    }

    layer
}

/// Extensions accepted by the importer. Drag-and-drop uses this to ignore
/// unrelated files instead of creating broken layers for them.
fn is_supported_media(path: &std::path::Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png"
            | "jpg"
            | "jpeg"
            | "webp"
            | "bmp"
            | "gif"
            | "tif"
            | "tiff"
            | "mp4"
            | "mov"
            | "mkv"
            | "m4v"
            | "mp3"
            | "wav"
            | "m4a"
            | "aac"
            | "flac"
            | "ogg"
            | "oga"
            | "mka"
    )
}

/// Import files dropped onto the window. Unknown extensions are skipped and
/// the accepted layers are returned in drop order.
#[tauri::command]
async fn import_media_path(
    paths: Vec<String>,
    comp_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<Vec<Layer>, String> {
    let target_comp = match comp_id.as_deref() {
        Some(raw) if !raw.is_empty() => Some(Uuid::parse_str(raw).map_err(|e| e.to_string())?),
        _ => None,
    };
    let mut guard = state.project.lock().map_err(|e| e.to_string())?;
    let project = guard.as_mut().ok_or("No project loaded")?;

    let candidates: Vec<std::path::PathBuf> = paths
        .into_iter()
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_file() && is_supported_media(p))
        .collect();
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let (comp_w, comp_h, comp_duration) = comp_dimensions(project, target_comp)?;
    record_history(&state, project);
    let mut added = Vec::with_capacity(candidates.len());
    for path in candidates {
        let layer = layer_from_path(&path, comp_w, comp_h, comp_duration);
        added.push(layer);
    }
    match layers_mut_for(project, target_comp) {
        Some(target) => target.extend(added.clone()),
        None => return Err("Target pre-comp not found".to_string()),
    }
    project.touch();
    Ok(added)
}

// ─── Entry Point ─────────────────────────────────────────────────────────────

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let mut libde265: Vec<std::path::PathBuf> = Vec::new();
            if let Ok(path) = std::env::var("OPENFLOW_LIBDE265") {
                libde265.push(std::path::PathBuf::from(path));
            }
            if let Ok(dir) = app.path().resource_dir() {
                libde265.push(dir.join("resources").join("libde265.dll"));
                libde265.push(dir.join("libde265.dll"));
            }
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    libde265.push(dir.join("resources").join("libde265.dll"));
                    libde265.push(dir.join("libde265.dll"));
                }
            }
            libde265.push(
                std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join("resources")
                    .join("libde265.dll"),
            );
            if let Some(path) = libde265.into_iter().find(|path| path.exists()) {
                openflow_media::de265::set_library_path(path);
            }
            Ok(())
        })
        .manage(AppState {
            project: Mutex::new(None),
            timeline: Mutex::new(Timeline::new()),
            history: Mutex::new(history::History::default()),
            prefetch: Arc::new(PrefetchState::default()),
            waveforms: Mutex::new(HashMap::new()),
        })
        .manage(export::ExportState::default())
        .manage(audio::AudioState::default())
        .invoke_handler(tauri::generate_handler![
            new_project,
            get_project,
            update_composition,
            save_project,
            load_project,
            close_project,
            list_recent_projects,
            project_thumbnail,
            rename_recent_project,
            remove_recent_project,
            import_recent_folder,
            restore_recent_project,
            reveal_project,
            choose_project_path,
            missing_media,
            choose_media_path,
            choose_lut_path,
            choose_folder,
            relink_media,
            relink_folder,
            autosave,
            autosave_info,
            restore_autosave,
            clear_autosave,
            undo,
            redo,
            add_layer,
            move_layer_order,
            update_layer,
            create_precomp,
            explode_precomp,
            set_layer_trim,
            ripple_trim,
            roll_trim,
            delete_layer,
            delete_layers,
            ripple_delete_layers,
            insert_layers,
            group_layers,
            ungroup_layers,
            split_layer,
            link_layers,
            unlink_layers,
            move_layers,
            add_keyframe,
            remove_keyframe,
            move_keyframes,
            update_keyframe,
            apply_text_preset,
            evaluate_layer,
            evaluate_layer_params,
            apply_effect,
            duplicate_effect,
            set_effect_param,
            toggle_effect,
            remove_effect,
            move_effect,
            set_effect_text_param,
            apply_layer_effect,
            duplicate_layer_effect,
            set_layer_effect_param,
            set_layer_effect_text_param,
            toggle_layer_effect,
            remove_layer_effect,
            move_layer_effect,
            add_marker,
            remove_marker,
            rename_marker,
            move_marker,
            seek,
            toggle_play,
            set_playing,
            get_timeline,
            set_master_volume,
            layer_waveform,
            render_frame_command,
            prefetch_preview,
            import_media,
            import_media_path,
            import_subtitles,
            export::choose_export_path,
            export::export_video,
            export::export_frame,
            export::cancel_export,
            audio::audio_sync,
            audio::audio_play,
            audio::audio_pause,
            audio::audio_gains,
            audio::audio_params,
            audio::audio_seek,
            audio::audio_scrub,
            audio::audio_position,
            audio::audio_levels,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod path_tests {
    use super::*;

    fn base() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\Projects\demo")
        } else {
            PathBuf::from("/projects/demo")
        }
    }

    fn inside(relative: &str) -> PathBuf {
        base().join(relative)
    }

    fn outside() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\Other\clip.mp4")
        } else {
            PathBuf::from("/other/clip.mp4")
        }
    }

    #[test]
    fn relative_paths_use_forward_slashes() {
        let stored = relative_media_path(&inside("footage/clip.mp4"), &base()).unwrap();
        assert_eq!(stored, "footage/clip.mp4");
        assert!(!stored.contains('\\'));
    }

    #[test]
    fn paths_outside_the_project_are_not_relativized() {
        assert_eq!(relative_media_path(&outside(), &base()), None);
    }

    #[test]
    fn already_relative_paths_are_ignored() {
        assert_eq!(
            relative_media_path(Path::new("footage/clip.mp4"), &base()),
            None
        );
    }

    #[test]
    fn absolute_paths_survive_relative_round_trip() {
        let original = inside("footage/clip.mp4");
        let stored = relative_media_path(&original, &base()).unwrap();
        let resolved = PathBuf::from(absolute_media_path(&stored, &base()));
        let original_components: Vec<Component<'_>> = original.components().collect();
        let resolved_components: Vec<Component<'_>> = resolved.components().collect();
        assert_eq!(resolved_components.len(), original_components.len());
        assert!(resolved_components
            .iter()
            .zip(original_components.iter())
            .all(|(a, b)| components_match(*a, *b)));
    }

    #[test]
    fn absolute_media_paths_pass_through_unchanged() {
        let absolute = outside().to_string_lossy().to_string();
        assert_eq!(absolute_media_path(&absolute, &base()), absolute);
    }
}
