use crate::AppState;
use openflow_core::{Layer, LayerType, Project};
use openflow_gpu::compositor::{render_comp_frame_png, render_comp_frame_rgba, render_frame_rgba};
use openflow_media::audio::decode_audio_file_range;
use openflow_media::encoder::{
    bitrate_bps_from_mbps, AudioSpec, EncodeOptions, VideoCodec, VideoEncoder,
};
use openflow_media::mix::{render_block, MixClip};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{Emitter, State};
use tauri_plugin_dialog::DialogExt;

/// Error returned when the user cancels a render. The frontend matches on the
/// word "cancel" to tell cancellation apart from a real failure.
const CANCELLED: &str = "Export cancelled";

/// Audio is always muxed as 48 kHz stereo AAC.
const EXPORT_AUDIO_RATE: u32 = 48_000;
const EXPORT_AUDIO_CHANNELS: usize = 2;

/// Frames per audio write. The AAC encoder works on 1024-frame blocks, and the
/// sink writer buffers any remainder until finalization.
const AUDIO_CHUNK_FRAMES: usize = 1024;

const X264_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
];

/// Shared between the app and any running export job.
#[derive(Default)]
pub struct ExportState {
    cancel: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}

/// Progress event emitted on the `export-progress` channel.
#[derive(Clone, Serialize)]
struct ExportProgress {
    frame: u64,
    total: u64,
    phase: String,
    width: u32,
    height: u32,
    output: String,
}

/// Result of a finished export.
///
/// `codec` is the encoder that actually ran, which differs from the request
/// when HEVC was unavailable and the encoder fell back to H.264. `fallback`
/// carries the user-facing explanation in that case.
#[derive(Clone, Serialize)]
pub struct ExportResult {
    pub output: String,
    pub codec: String,
    pub fallback: Option<String>,
}

/// Keeps the "export active" flag true for as long as the command runs,
/// including early returns and errors.
struct ActiveGuard(Arc<AtomicBool>);

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn clone_project(state: &State<'_, AppState>) -> Result<openflow_core::Project, String> {
    let guard = state.project.lock().map_err(|e| e.to_string())?;
    Ok(guard.as_ref().ok_or("No project loaded")?.clone())
}

fn normalize_output(raw: &str, extension: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Choose an output file first".into());
    }
    let mut path = PathBuf::from(trimmed);
    if path.extension().is_none() {
        path.set_extension(extension);
    }
    Ok(path)
}

fn ensure_output_folder(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        }
    }
    Ok(())
}

/// Force the `.wav` extension for an audio-only export.
///
/// A path picked for a video is often named `*.mp4`; writing a RIFF/WAVE file
/// under that name would confuse players, so the extension is replaced instead
/// of merely filled in when missing.
fn normalize_audio_output(raw: &str) -> Result<PathBuf, String> {
    let mut path = normalize_output(raw, "wav")?;
    if !path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("wav"))
        .unwrap_or(false)
    {
        path.set_extension("wav");
    }
    Ok(path)
}

/// Resolve an optional in/out range against the composition duration.
///
/// Missing, non-finite or out-of-bounds values fall back to the full
/// composition. A range whose end is not after its start (including an
/// inverted range) is treated as "no range" and also exports everything, which
/// matches the frontend's Clear button.
fn normalize_range(
    start: Option<f64>,
    end: Option<f64>,
    duration: f64,
) -> (f64, f64) {
    let duration = if duration.is_finite() {
        duration.max(0.0)
    } else {
        0.0
    };
    let start = start
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
        .clamp(0.0, duration);
    let end = end
        .filter(|value| value.is_finite())
        .unwrap_or(duration)
        .clamp(0.0, duration);
    if end <= start {
        return (0.0, duration);
    }
    (start, end)
}

/// Resolve the export frame rate, defaulting to the project and clamping both
/// the override and the project value to the range Media Foundation accepts.
fn normalize_fps(fps_override: Option<f64>, project_fps: f64) -> f64 {
    let project_fps = if project_fps.is_finite() {
        project_fps
    } else {
        30.0
    };
    match fps_override.filter(|value| value.is_finite()) {
        Some(fps) => fps.clamp(1.0, 240.0),
        None => project_fps.clamp(1.0, 240.0),
    }
}

/// Default audio-only layout: 16-bit PCM at the same 48 kHz stereo rate the
/// muxed AAC track uses, so both paths consume the exact same mix. The export
/// dialog can raise this to 24-bit or change the rate; the muxed MP4 track
/// always stays at 48 kHz AAC because that is what the encoder accepts.
const WAV_BITS_PER_SAMPLE: u16 = 16;
const WAV_RATES: [u32; 3] = [44_100, 48_000, 96_000];
const WAV_DEPTHS: [u16; 2] = [16, 24];

/// Clamp a requested WAV rate to the supported list (default 48 kHz).
fn normalize_wav_rate(rate: Option<u32>) -> u32 {
    rate.filter(|value| WAV_RATES.contains(value))
        .unwrap_or(48_000)
}

/// Clamp a requested WAV bit depth to 16 or 24 (default 16).
fn normalize_wav_bits(bits: Option<u16>) -> u16 {
    bits.filter(|value| WAV_DEPTHS.contains(value))
        .unwrap_or(WAV_BITS_PER_SAMPLE)
}

/// Encode one mixed sample as little-endian PCM at `bits` per sample.
fn pcm_sample(sample: f32, bits: u16) -> [u8; 3] {
    let sample = sample.clamp(-1.0, 1.0);
    if bits == 24 {
        // 24-bit PCM uses the full third byte; rounding then clamping keeps the
        // peak at 0x7FFFFF instead of wrapping to negative.
        let scaled = (sample * 8_388_607.0).round() as i32;
        let scaled = scaled.clamp(-8_388_608, 8_388_607);
        let bytes = scaled.to_le_bytes();
        [bytes[0], bytes[1], bytes[2]]
    } else {
        let scaled = (sample * 32_767.0).round() as i16;
        let bytes = scaled.to_le_bytes();
        [bytes[0], bytes[1], 0]
    }
}

/// One second of stereo audio per mixing block keeps peak memory small.
const AUDIO_ONLY_CHUNK_FRAMES: usize = 48_000;

/// Byte length of the `data` chunk for a WAV file.
fn wav_data_len(sample_frames: u64, channels: u16, bits: u16) -> u64 {
    let bytes_per_sample = (bits as u64 + 7) / 8;
    sample_frames
        .saturating_mul(channels.max(1) as u64)
        .saturating_mul(bytes_per_sample)
}

/// Build a canonical 44-byte RIFF/WAVE header for uncompressed PCM.
fn wav_header(
    data_len: u32,
    sample_rate: u32,
    channels: u16,
    bits: u16,
) -> [u8; 44] {
    let channels = channels.max(1);
    let bits = bits.max(8);
    let block_align = channels as u32 * ((bits as u32 + 7) / 8);
    let byte_rate = sample_rate.max(1).saturating_mul(block_align);
    let mut header = [0u8; 44];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36u32.saturating_add(data_len)).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16u32.to_le_bytes());
    header[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    header[22..24].copy_from_slice(&channels.to_le_bytes());
    header[24..28].copy_from_slice(&sample_rate.max(1).to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&(block_align as u16).to_le_bytes());
    header[34..36].copy_from_slice(&bits.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&data_len.to_le_bytes());
    header
}

/// Build a sorted, sanitised `"volume"` gain curve for the export mixer.
///
/// The layer stores volume keyframes as `Keyframe<f64>` with easing; the export
/// mixer samples a plain piecewise-linear curve (shared with the preview mixer),
/// so this drops the easing metadata, clamps values to the same `0..=4` range
/// `Layer::effective_gain` uses, and sorts by time. An empty result keeps the
/// static gain, which is the behaviour for projects without volume animation.
///
/// Keyframe times are layer-local seconds. The clip window in `MixClip` is
/// clip-local, which matches for top-level clips; a speed-remapped nested layer
/// can differ, in which case the curve is sampled in clip-local time (an
/// approximation, but no worse than the previous static-only behaviour).
fn volume_curve(layer: &Layer) -> Vec<(f64, f64)> {
    let mut points: Vec<(f64, f64)> = layer
        .animation
        .param_keyframes("volume")
        .iter()
        .filter(|frame| frame.time.is_finite() && frame.value.is_finite())
        .map(|frame| (frame.time, frame.value.clamp(0.0, 4.0)))
        .collect();
    points.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    points
}

/// Decode the audio of every audible Video/Audio layer into timeline clips.
///
/// This mirrors the preview mixer's rules: hidden or disabled layers are
/// skipped, and a layer whose media has no decodable audio is logged and
/// dropped instead of failing the export.
fn build_mix_clips(project: &Project) -> Vec<MixClip> {
    build_mix_clips_for(project, &project.layers)
}

/// Mix clips for one composition's layer list. The main composition passes
/// `project.layers`; exporting a pre-comp passes its own layers, which are
/// already relative to that composition's zero.
fn build_mix_clips_for(project: &Project, layers: &[Layer]) -> Vec<MixClip> {
    // Flatten pre-comp references into timeline-positioned media layers, so a
    // nested composition contributes its audio exactly like a top-level one.
    let mut flat = Vec::new();
    flatten_audio_layers(
        project,
        layers,
        0.0,
        1.0,
        1.0,
        0,
        f64::INFINITY,
        &mut flat,
    );

    // Solo is contextual: as soon as one audible layer is soloed, every
    // non-soloed layer is left out of the mix.
    let any_solo = flat.iter().any(|entry| {
        entry.layer.solo
            && entry.layer.media_path.is_some()
            && matches!(&entry.layer.layer_type, LayerType::Video | LayerType::Audio)
    });
    let master = project.composition.master_volume.clamp(0.0, 4.0);
    let mut clips = Vec::new();
    for entry in flat {
        let layer = entry.layer;
        if any_solo && !layer.solo {
            continue;
        }
        // Muted or zero-volume layers contribute nothing; skip the decode.
        let gain = entry.gain;
        if gain <= 0.0 {
            continue;
        }
        let Some(raw) = layer.media_path.as_deref() else {
            continue;
        };
        let path = PathBuf::from(raw);
        let start = entry.start.max(0.0);
        if entry.end <= start {
            continue;
        }
        // Only the trimmed source window is needed; the decoded buffer starts
        // at the layer's source in point, matching the preview mixer. Speed
        // stretches the consumed window: `duration` timeline seconds play
        // `duration * speed` source seconds.
        let offset = layer.media_offset.max(0.0);
        let layer_speed = layer.effective_speed();
        // `source_span` already clamps the out point to `media_duration`, so
        // the decode window never runs past the end of the source.
        let (_, source_end) = layer.source_span();
        let max_seconds = (source_end - offset).max(0.0);
        if max_seconds <= 0.0 {
            continue;
        }
        match decode_audio_file_range(&path, offset, max_seconds) {
            Ok(audio) if !audio.samples.is_empty() => clips.push(MixClip {
                samples: audio.samples,
                channels: audio.channels.max(1),
                sample_rate: audio.sample_rate.max(1) as f64,
                start,
                end: entry.end,
                gain: gain * master as f32,
                // `entry.speed` folds in the pre-comp playback speeds; the
                // decode window itself stays in the layer's own source time.
                speed: entry.speed * layer_speed,
                // Fades resolve against the flattened clip window, which is
                // what the mixer knows about; the export mixer clamps them.
                fade_in: layer.fade_in,
                fade_out: layer.fade_out,
                pan: layer.pan,
                volume_keys: volume_curve(layer),
            }),
            Ok(_) => {}
            Err(err) => eprintln!(
                "export: could not decode audio for layer '{}': {err}",
                layer.name
            ),
        }
    }
    clips
}

/// One media layer flattened onto the main timeline.
struct FlatAudio<'a> {
    layer: &'a Layer,
    /// Clip start/end in main-timeline seconds.
    start: f64,
    end: f64,
    /// Cumulative playback speed of the containing pre-comps.
    speed: f64,
    /// Layer gain multiplied by every containing pre-comp layer's gain.
    gain: f32,
}

/// Walk `layers` recursively, mapping nested layers onto the main timeline.
///
/// `offset` is the main-timeline time of the container's local zero, and
/// `time_scale` converts container-local seconds to main-timeline seconds
/// (each nested pre-comp layer's speed multiplies it). `limit` clamps clips to
/// the enclosing pre-comp clip's out point.
fn flatten_audio_layers<'a>(
    project: &'a Project,
    layers: &'a [openflow_core::Layer],
    offset: f64,
    time_scale: f64,
    gain_scale: f32,
    depth: usize,
    limit: f64,
    out: &mut Vec<FlatAudio<'a>>,
) {
    if depth > openflow_core::MAX_PRECOMP_DEPTH {
        return;
    }
    for layer in layers {
        if !layer.visible || !layer.enabled || layer.duration <= 0.0 {
            continue;
        }
        let start = offset + layer.start_time.max(0.0) / time_scale;
        let end = (start + layer.duration / time_scale).min(limit);
        if end <= start {
            continue;
        }
        match layer.layer_type {
            LayerType::Precomp => {
                let Some(precomp) = layer.precomp_id.and_then(|id| project.precomp(id)) else {
                    continue;
                };
                let speed = layer.effective_speed();
                // `source_time_from_local` maps local elapsed seconds to the
                // nested comp's time; invert it to place the nested zero.
                let source_in = layer.media_offset;
                let inner_offset = offset + (layer.start_time - source_in / speed) / time_scale;
                flatten_audio_layers(
                    project,
                    &precomp.layers,
                    inner_offset,
                    time_scale * speed,
                    gain_scale * layer.effective_gain() as f32,
                    depth + 1,
                    end,
                    out,
                );
            }
            LayerType::Video | LayerType::Audio => out.push(FlatAudio {
                layer,
                start,
                end,
                speed: time_scale,
                gain: gain_scale * layer.effective_gain() as f32,
            }),
            _ => {}
        }
    }
}

/// Mix the timeline audio for one in/out range into a PCM WAV file.
///
/// This is the audio-only export branch: no frame is rendered and no video
/// encoder is opened. It reuses [`render_block`] with the same clips, master
/// volume and gains as the muxed path, so a WAV export is sample-for-sample the
/// audio that would have accompanied the MP4 (minus AAC lossy encoding).
#[allow(clippy::too_many_arguments)]
fn write_audio_only(
    output: &Path,
    mix_clips: &[MixClip],
    start_time: f64,
    end_time: f64,
    total: u64,
    width: u32,
    height: u32,
    app: &tauri::AppHandle,
    cancel: &AtomicBool,
    output_label: &str,
    sample_rate: u32,
    bits: u16,
) -> Result<ExportResult, String> {
    use std::io::Write;

    let channels = EXPORT_AUDIO_CHANNELS as u16;
    let frames =
        ((end_time - start_time).max(0.0) * sample_rate as f64).round() as u64;
    if frames == 0 {
        return Err("Nothing to export in this range".into());
    }

    let data_len = wav_data_len(frames, channels, bits);
    let data_len = u32::try_from(data_len).map_err(|_| {
        "Audio export is too long for a WAV file (about six hours maximum)".to_string()
    })?;

    let file = std::fs::File::create(output)
        .map_err(|e| format!("Could not create {}: {e}", output.display()))?;
    let mut writer = std::io::BufWriter::new(file);
    writer
        .write_all(&wav_header(data_len, sample_rate, channels, bits))
        .map_err(|e| format!("Could not write WAV header: {e}"))?;

    let emit_every = (total / 500).max(1);
    let mut last_emit = 0u64;
    let mut written = 0u64;
    while written < frames {
        if cancel.load(Ordering::SeqCst) {
            return Err(CANCELLED.to_string());
        }
        let block_frames = (frames - written).min(AUDIO_ONLY_CHUNK_FRAMES as u64) as usize;
        let block = render_block(
            mix_clips,
            start_time + written as f64 / sample_rate as f64,
            block_frames,
            sample_rate,
        );
        let mut pcm = Vec::with_capacity(block.len() * 2);
        let bytes_per_sample = usize::from(bits / 8);
        pcm.reserve(block.len() * bytes_per_sample);
        for sample in &block {
            pcm.extend_from_slice(&pcm_sample(*sample, bits)[..bytes_per_sample]);
        }
        writer
            .write_all(&pcm)
            .map_err(|e| format!("Could not write audio: {e}"))?;
        written += block_frames as u64;

        let progress_frame = ((written as f64 / frames as f64) * total as f64)
            .round()
            .min(total as f64) as u64;
        if written == frames || progress_frame.saturating_sub(last_emit) >= emit_every {
            last_emit = progress_frame;
            let _ = app.emit(
                "export-progress",
                ExportProgress {
                    frame: progress_frame.max(1).min(total),
                    total,
                    phase: "audio".into(),
                    width,
                    height,
                    output: output_label.to_string(),
                },
            );
        }
    }

    writer
        .flush()
        .map_err(|e| format!("Could not finish audio file: {e}"))?;
    drop(writer);

    let _ = app.emit(
        "export-progress",
        ExportProgress {
            frame: total,
            total,
            phase: "done".into(),
            width,
            height,
            output: output_label.to_string(),
        },
    );

    Ok(ExportResult {
        output: output_label.to_string(),
        codec: format!("WAV {bits}-bit PCM"),
        fallback: None,
    })
}

/// Open a native save dialog for a video or frame export and return the chosen
/// path. Returns `None` when the user cancels the dialog.
#[tauri::command]
pub async fn choose_export_path(
    app: tauri::AppHandle,
    kind: Option<String>,
    default_name: Option<String>,
) -> Result<Option<String>, String> {
    let kind = kind.as_deref().unwrap_or("mp4");
    let frame_export = kind == "png";
    let audio_export = kind == "wav";
    let fallback = if frame_export {
        "openflow-frame.png"
    } else if audio_export {
        "openflow-export.wav"
    } else {
        "openflow-export.mp4"
    };
    let name = default_name.unwrap_or_else(|| fallback.to_string());
    let title = if frame_export {
        "Export Frame"
    } else if audio_export {
        "Export Audio"
    } else {
        "Export Video"
    };

    let (tx, rx) = tokio::sync::oneshot::channel();
    let mut builder = app.dialog().file().set_title(title).set_file_name(name);
    builder = if frame_export {
        builder.add_filter("PNG image", &["png"])
    } else if audio_export {
        builder.add_filter("WAV audio", &["wav"])
    } else {
        builder.add_filter("MP4 video", &["mp4"])
    };
    builder.save_file(move |picked| {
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

/// Render the whole composition to an H.264/HEVC MP4 with the in-process
/// Media Foundation encoder, or mix the timeline audio into a PCM WAV.
///
/// `codec` is optional so older callers keep exporting H.264; unknown values
/// also fall back to H.264. `bitrate_mbps` is optional and clamped to
/// 1–100 Mbps; leaving it empty keeps the CRF-derived bitrate. HEVC requests
/// silently fall back to H.264 when the Windows HEVC encoder is missing, and
/// the result reports the codec that actually ran.
///
/// The optional `range_start`/`range_end` pair exports only that slice of the
/// composition and defaults to the full duration. `fps_override` changes the
/// exported frame rate without touching the project; `audio_only` bypasses
/// video rendering and writes a stereo PCM `.wav` instead (16-bit at 48 kHz by
/// default, or 24-bit and 44.1/48/96 kHz via `audio_rate`/`audio_bits`).
///
/// Rendering and encoding both happen off the UI thread. Progress is emitted
/// as `export-progress` events and the job can be stopped with
/// `cancel_export`.
#[tauri::command]
pub async fn export_video(
    path: String,
    scale: Option<f64>,
    crf: Option<u8>,
    preset: Option<String>,
    include_audio: Option<bool>,
    codec: Option<String>,
    bitrate_mbps: Option<f64>,
    range_start: Option<f64>,
    range_end: Option<f64>,
    fps_override: Option<f64>,
    audio_only: Option<bool>,
    comp_id: Option<String>,
    audio_rate: Option<u32>,
    audio_bits: Option<u16>,
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    export_state: State<'_, ExportState>,
) -> Result<ExportResult, String> {
    if export_state
        .active
        .swap(true, Ordering::SeqCst)
    {
        return Err("An export is already running".into());
    }
    let _active_guard = ActiveGuard(export_state.active.clone());
    export_state.cancel.store(false, Ordering::SeqCst);

    let project = clone_project(&state)?;
    // `Some(id)` exports that pre-comp instead of the main composition. An
    // unknown id is an error rather than a silent fallback, so the caller never
    // gets the wrong picture.
    let comp = match comp_id.as_deref() {
        Some(raw) if !raw.is_empty() => {
            let id = uuid::Uuid::parse_str(raw).map_err(|e| e.to_string())?;
            if project.precomp(id).is_none() {
                return Err(format!("Composition {raw} not found"));
            }
            Some(id)
        }
        _ => None,
    };
    let comp_duration = comp
        .and_then(|id| project.precomp(id))
        .map(|precomp| precomp.duration)
        .unwrap_or(project.composition.duration);
    let comp_width = comp
        .and_then(|id| project.precomp(id))
        .map(|precomp| precomp.width)
        .unwrap_or(project.composition.width);
    let comp_height = comp
        .and_then(|id| project.precomp(id))
        .map(|precomp| precomp.height)
        .unwrap_or(project.composition.height);
    let audio_only = audio_only.unwrap_or(false);
    let output = if audio_only {
        normalize_audio_output(&path)?
    } else {
        normalize_output(&path, "mp4")?
    };
    ensure_output_folder(&output)?;

    let scale = scale.unwrap_or(1.0).clamp(0.1, 2.0);
    let crf = crf.unwrap_or(20).min(51);
    let preset = preset.unwrap_or_else(|| "medium".into());
    let preset = if X264_PRESETS.contains(&preset.as_str()) {
        preset
    } else {
        "medium".into()
    };
    // Unknown codec strings keep the historical H.264 behaviour. The bitrate
    // helper clamps to 1–100 Mbps and treats malformed input as "automatic".
    let encode_options = EncodeOptions {
        codec: VideoCodec::parse(codec.as_deref()),
        bitrate_bps: bitrate_mbps.and_then(bitrate_bps_from_mbps),
    };

    let (range_start, range_end) = normalize_range(range_start, range_end, comp_duration);
    let fps = normalize_fps(fps_override, project.composition.fps);
    let total = (((range_end - range_start) * fps).round() as u64).max(1);
    let target_width = ((comp_width.max(2) as f64 * scale).round() as u32).max(2);
    let target_height = ((comp_height.max(2) as f64 * scale).round() as u32).max(2);

    let app_handle = app.clone();
    let cancel = export_state.cancel.clone();
    let output_label = output.to_string_lossy().to_string();
    // Only the WAV path honours these; the muxed MP4 track stays at the 48 kHz
    // AAC layout the encoder expects.
    let wav_rate = normalize_wav_rate(audio_rate);
    let wav_bits = normalize_wav_bits(audio_bits);

    let result = tokio::task::spawn_blocking(move || -> Result<ExportResult, String> {
        let emit_every = (total / 500).max(1);
        let mut encoder: Option<VideoEncoder> = None;
        let mut last_width = target_width;
        let mut last_height = 0u32;
        let mut codec_used = encode_options.codec;
        let mut fallback_note: Option<String> = None;

        // Decode the timeline audio once before rendering. An empty list means
        // there is nothing to mux and the file stays video-only. An audio-only
        // export always decodes, because a silent WAV would not be useful.
        let mix_clips = if include_audio.unwrap_or(true) || audio_only {
            match comp.and_then(|id| project.precomp(id)) {
                Some(precomp) => build_mix_clips_for(&project, &precomp.layers),
                None => build_mix_clips(&project),
            }
        } else {
            Vec::new()
        };

        if audio_only {
            if mix_clips.is_empty() {
                return Err(
                    "No audio to export (every audio layer is muted or empty)".into(),
                );
            }
            let outcome = write_audio_only(
                &output,
                &mix_clips,
                range_start,
                range_end,
                total,
                target_width,
                target_height,
                &app_handle,
                &cancel,
                &output_label,
                wav_rate,
                wav_bits,
            );
            if outcome.is_err() {
                let _ = std::fs::remove_file(&output);
            }
            return outcome;
        }

        let audio_spec = if mix_clips.is_empty() {
            None
        } else {
            Some(AudioSpec {
                sample_rate: EXPORT_AUDIO_RATE,
                channels: EXPORT_AUDIO_CHANNELS as u16,
            })
        };
        let mut audio_active = audio_spec.is_some();
        let mut audio_pending: Vec<f32> = Vec::new();
        let chunk_samples = AUDIO_CHUNK_FRAMES * EXPORT_AUDIO_CHANNELS;

        let mut run = || -> Result<ExportResult, String> {
            for frame in 0..total {
                if cancel.load(Ordering::SeqCst) {
                    return Err(CANCELLED.to_string());
                }

                let time = range_start + frame as f64 / fps;
                let rendered = match comp {
                    Some(comp_id) => render_comp_frame_rgba(
                        &project,
                        Some(comp_id),
                        time,
                        Some(target_width),
                        target_width,
                    ),
                    None => render_frame_rgba(&project, time, Some(target_width), target_width),
                }
                .map_err(|e| e.to_string())?;
                last_width = rendered.width;
                last_height = rendered.height;

                if encoder.is_none() {
                    let width = rendered.width;
                    let height = rendered.height;
                    let created = if audio_active {
                        match VideoEncoder::create_with_audio_and_options(
                            &output,
                            width,
                            height,
                            fps,
                            crf,
                            &preset,
                            audio_spec,
                            encode_options,
                        ) {
                            Ok(encoder) => encoder,
                            Err(err) => {
                                // Audio setup must never lose the render: retry
                                // as a plain video-only sink writer.
                                eprintln!(
                                    "export: audio muxing unavailable, writing video only: {err}"
                                );
                                audio_active = false;
                                audio_pending.clear();
                                VideoEncoder::create_with_options(
                                    &output,
                                    width,
                                    height,
                                    fps,
                                    crf,
                                    &preset,
                                    encode_options,
                                )
                                .map_err(|e| e.to_string())?
                            }
                        }
                    } else {
                        VideoEncoder::create_with_options(
                            &output,
                            width,
                            height,
                            fps,
                            crf,
                            &preset,
                            encode_options,
                        )
                        .map_err(|e| e.to_string())?
                    };
                    // Report the codec that really ran (HEVC may have fallen
                    // back to H.264) instead of echoing the request.
                    codec_used = created.codec_used();
                    fallback_note = created.fallback_note().map(str::to_string);
                    encoder = Some(created);
                }
                if let Some(encoder) = encoder.as_mut() {
                    encoder
                        .write_frame(&rendered.rgba)
                        .map_err(|e| e.to_string())?;

                    if audio_active {
                        // Cover exactly this frame's slice of the timeline.
                        let start_sample =
                            (time * EXPORT_AUDIO_RATE as f64).round() as u64;
                        let end_sample = ((range_start + (frame + 1) as f64 / fps)
                            * EXPORT_AUDIO_RATE as f64)
                            .round() as u64;
                        let wanted = end_sample.saturating_sub(start_sample) as usize;
                        if wanted > 0 {
                            let block = render_block(
                                &mix_clips,
                                start_sample as f64 / EXPORT_AUDIO_RATE as f64,
                                wanted,
                                EXPORT_AUDIO_RATE,
                            );
                            audio_pending.extend_from_slice(&block);
                            while audio_pending.len() >= chunk_samples {
                                let chunk: Vec<f32> =
                                    audio_pending.drain(..chunk_samples).collect();
                                if let Err(err) = encoder.write_audio(&chunk) {
                                    eprintln!(
                                        "export: audio write failed, continuing without audio: {err}"
                                    );
                                    audio_active = false;
                                    audio_pending.clear();
                                    break;
                                }
                            }
                        }
                    }
                }

                if frame % emit_every == 0 || frame + 1 == total {
                    let _ = app_handle.emit(
                        "export-progress",
                        ExportProgress {
                            frame: frame + 1,
                            total,
                            phase: "rendering".into(),
                            width: rendered.width,
                            height: rendered.height,
                            output: output_label.clone(),
                        },
                    );
                }
            }

            let mut encoder = encoder
                .take()
                .ok_or_else(|| "No frames were rendered".to_string())?;

            // Flush the final partial AAC block before finalizing.
            if audio_active && !audio_pending.is_empty() {
                let chunk: Vec<f32> = std::mem::take(&mut audio_pending);
                if let Err(err) = encoder.write_audio(&chunk) {
                    eprintln!("export: final audio block failed: {err}");
                }
            }

            encoder.finish().map_err(|e| e.to_string())?;

            let _ = app_handle.emit(
                "export-progress",
                ExportProgress {
                    frame: total,
                    total,
                    phase: "done".into(),
                    width: last_width,
                    height: last_height,
                    output: output_label.clone(),
                },
            );
            Ok(ExportResult {
                output: output_label.clone(),
                codec: codec_used.label().to_string(),
                fallback: fallback_note,
            })
        };

        let outcome = run();
        if outcome.is_err() {
            if let Some(encoder) = encoder.take() {
                encoder.abort();
            }
            let _ = std::fs::remove_file(&output);
        }
        outcome
    })
    .await
    .map_err(|e| e.to_string())?;

    result
}

/// Export a single fully-composited frame as PNG.
///
/// `comp_id` selects a pre-comp; omitting it exports the main composition.
#[tauri::command]
pub async fn export_frame(
    path: String,
    time_seconds: f64,
    comp_id: Option<String>,
    state: State<'_, AppState>,
) -> Result<String, String> {
    let project = clone_project(&state)?;
    let comp = match comp_id.as_deref() {
        Some(raw) if !raw.is_empty() => {
            Some(uuid::Uuid::parse_str(raw).map_err(|e| e.to_string())?)
        }
        _ => None,
    };
    let output = normalize_output(&path, "png")?;
    ensure_output_folder(&output)?;

    tokio::task::spawn_blocking(move || -> Result<String, String> {
        let png = render_comp_frame_png(&project, comp, time_seconds.max(0.0), None)
            .map_err(|e| e.to_string())?;
        std::fs::write(&output, png)
            .map_err(|e| format!("Could not write {}: {e}", output.display()))?;
        Ok(output.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Ask the running export to stop. Safe to call when nothing is rendering.
#[tauri::command]
pub fn cancel_export(export_state: State<'_, ExportState>) {
    export_state.cancel.store(true, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_defaults_to_the_whole_composition() {
        assert_eq!(normalize_range(None, None, 10.0), (0.0, 10.0));
    }

    #[test]
    fn range_is_clamped_to_the_composition() {
        assert_eq!(normalize_range(Some(-4.0), Some(99.0), 10.0), (0.0, 10.0));
        assert_eq!(normalize_range(Some(2.5), Some(8.0), 10.0), (2.5, 8.0));
        assert_eq!(normalize_range(Some(4.0), None, 10.0), (4.0, 10.0));
        assert_eq!(normalize_range(None, Some(4.0), 10.0), (0.0, 4.0));
    }

    #[test]
    fn range_with_non_finite_values_falls_back_to_defaults() {
        assert_eq!(
            normalize_range(Some(f64::NAN), Some(f64::INFINITY), 10.0),
            (0.0, 10.0)
        );
        assert_eq!(normalize_range(None, None, f64::NAN), (0.0, 0.0));
    }

    #[test]
    fn empty_or_inverted_range_exports_everything() {
        assert_eq!(normalize_range(Some(4.0), Some(4.0), 10.0), (0.0, 10.0));
        assert_eq!(normalize_range(Some(8.0), Some(2.0), 10.0), (0.0, 10.0));
        // A start past the end clamps to the duration and therefore also
        // collapses into the full-composition fallback.
        assert_eq!(normalize_range(Some(42.0), None, 10.0), (0.0, 10.0));
    }

    #[test]
    fn fps_defaults_to_the_project_and_clamps_overrides() {
        assert_eq!(normalize_fps(None, 29.97), 29.97);
        assert_eq!(normalize_fps(Some(60.0), 29.97), 60.0);
        assert_eq!(normalize_fps(Some(0.0), 30.0), 1.0);
        assert_eq!(normalize_fps(Some(1000.0), 30.0), 240.0);
        assert_eq!(normalize_fps(Some(f64::NAN), 30.0), 30.0);
        assert_eq!(normalize_fps(None, 0.0), 1.0);
        assert_eq!(normalize_fps(None, f64::NAN), 30.0);
    }

    #[test]
    fn wav_data_length_matches_pcm_layout() {
        // One second of 48 kHz stereo 16-bit audio.
        assert_eq!(wav_data_len(48_000, 2, 16), 192_000);
        assert_eq!(wav_data_len(1, 1, 16), 2);
        assert_eq!(wav_data_len(0, 2, 16), 0);
        // 24-bit would use three bytes per sample per channel.
        assert_eq!(wav_data_len(10, 2, 24), 60);
    }

    #[test]
    fn wav_rate_and_depth_are_clamped_to_supported_values() {
        assert_eq!(normalize_wav_rate(Some(44_100)), 44_100);
        assert_eq!(normalize_wav_rate(Some(96_000)), 96_000);
        assert_eq!(normalize_wav_rate(Some(12_345)), 48_000);
        assert_eq!(normalize_wav_rate(None), 48_000);
        assert_eq!(normalize_wav_bits(Some(24)), 24);
        assert_eq!(normalize_wav_bits(Some(32)), 16);
        assert_eq!(normalize_wav_bits(None), 16);
    }

    #[test]
    fn pcm_sample_packs_little_endian_at_the_requested_depth() {
        assert_eq!(&pcm_sample(0.5, 16)[..2], &16_384i16.to_le_bytes());
        // 24-bit uses the full third byte, and the extremes must not wrap.
        assert_eq!(pcm_sample(1.0, 24), [0xFF, 0xFF, 0x7F]);
        assert_eq!(pcm_sample(-1.0, 24), [0x00, 0x00, 0x80]);
        assert_eq!(pcm_sample(2.0, 16), pcm_sample(1.0, 16));
    }

    #[test]
    fn wav_header_describes_a_stereo_pcm_stream() {
        let data_len = 192_000u32;
        let header = wav_header(data_len, 48_000, 2, 16);
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(&header[8..12], b"WAVE");
        assert_eq!(&header[12..16], b"fmt ");
        assert_eq!(&header[36..40], b"data");
        assert_eq!(u32::from_le_bytes(header[4..8].try_into().unwrap()), data_len + 36);
        assert_eq!(u16::from_le_bytes(header[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(header[22..24].try_into().unwrap()), 2);
        assert_eq!(u32::from_le_bytes(header[24..28].try_into().unwrap()), 48_000);
        assert_eq!(u32::from_le_bytes(header[28..32].try_into().unwrap()), 192_000);
        assert_eq!(u16::from_le_bytes(header[32..34].try_into().unwrap()), 4);
        assert_eq!(u16::from_le_bytes(header[34..36].try_into().unwrap()), 16);
        assert_eq!(u32::from_le_bytes(header[40..44].try_into().unwrap()), data_len);
    }

    #[test]
    fn volume_curve_sanitises_and_sorts_keyframes() {
        use openflow_core::{EasingType, Keyframe};

        let mut layer = Layer::new("clip", LayerType::Video);
        // Out-of-order and out-of-range values are cleaned up.
        layer.animation.param_keyframes_mut("volume").push(Keyframe {
            time: 2.0,
            value: 0.25,
            easing: EasingType::Linear,
        });
        layer.animation.param_keyframes_mut("volume").push(Keyframe {
            time: 0.0,
            value: 9.0,
            easing: EasingType::Linear,
        });
        let curve = volume_curve(&layer);
        assert_eq!(curve, vec![(0.0, 4.0), (2.0, 0.25)]);

        // A layer with no volume keys yields an empty curve.
        let plain = Layer::new("plain", LayerType::Audio);
        assert!(volume_curve(&plain).is_empty());
    }

    #[test]
    fn audio_output_forces_the_wav_extension() {
        assert_eq!(
            normalize_audio_output(r"D:\clips\take.mp4").unwrap(),
            PathBuf::from(r"D:\clips\take.wav")
        );
        assert_eq!(
            normalize_audio_output("mix.WAV").unwrap(),
            PathBuf::from("mix.WAV")
        );
        assert_eq!(
            normalize_audio_output("no-extension").unwrap(),
            PathBuf::from("no-extension.wav")
        );
        assert!(normalize_audio_output("   ").is_err());
    }
}
