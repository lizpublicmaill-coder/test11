//! Preview audio playback.
//!
//! `cpal` streams decoded `f32` clips to the default output device on a
//! dedicated thread (a `cpal::Stream` is not `Send`, so it never leaves that
//! thread). The mixer reads a shared timeline position that the transport keeps
//! in sync with play/pause/seek.

use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use openflow_core::{fade_envelope, pan_gains};
use openflow_media::mix::{downmix_frame, sample_linear_curve};

/// Ramp applied to both edges of a scrub burst so starting and stopping mid
/// waveform cannot click. Four milliseconds is short enough to stay inaudible
/// as a fade and long enough to cover a full cycle at the lowest musical notes.
const SCRUB_RAMP_SECONDS: f64 = 0.004;

/// One decoded clip positioned on the timeline.
struct Clip {
    samples: Vec<f32>,
    channels: usize,
    sample_rate: f64,
    start: f64,
    end: f64,
    gain: f32,
    /// Source seconds consumed per timeline second. `1.0` is normal speed.
    speed: f64,
    /// Linear fade lengths in timeline seconds, clamped by the fade envelope.
    fade_in: f64,
    fade_out: f64,
    /// Stereo balance, `-1.0` left to `1.0` right.
    pan: f64,
    /// Per-clip volume curve in clip-local seconds, sampled on top of `gain`.
    /// Empty means no animation, so the static gain is used unchanged.
    volume_keys: Vec<(f64, f64)>,
}

struct MixState {
    playing: bool,
    position: f64,
    duration: f64,
    clips: Vec<Clip>,
    /// Start and end of the short burst started by a scrub. When set, playback
    /// stops by itself once `position` reaches the end instead of continuing,
    /// and the burst is ramped in/out to avoid edge clicks.
    scrub_start: Option<f64>,
    scrub_end: Option<f64>,
    /// Peak absolute sample per channel in the most recent output block. The
    /// meters poll this instead of re-reading the mix, so they stay cheap.
    level_left: f32,
    level_right: f32,
    /// Last sample pair written to the device, used to ramp across a jump
    /// instead of cutting the waveform (clicks audible on scrub and loop).
    last_left: f32,
    last_right: f32,
    /// Crossfade in progress: the sample pair the new playhead took over from
    /// and the timeline time it started at.
    fade_from: Option<(f32, f32, f64)>,
}

impl Default for MixState {
    fn default() -> Self {
        Self {
            playing: false,
            position: 0.0,
            duration: 0.0,
            clips: Vec::new(),
            scrub_start: None,
            scrub_end: None,
            level_left: 0.0,
            level_right: 0.0,
            last_left: 0.0,
            last_right: 0.0,
            fade_from: None,
        }
    }
}

enum Command {
    Sync(Vec<Clip>),
    /// Update the gain of each clip in order, without re-decoding.
    Gains(Vec<f32>),
    /// Update gain, fades and pan per clip without re-decoding.
    Params(Vec<AudioClipParams>),
    Play { from: f64, duration: f64 },
    Pause,
    Seek(f64),
    /// Play a short local burst starting at the given timeline time.
    Scrub(f64),
    Position(Sender<f64>),
    /// Latest per-channel peak for the output meters.
    Levels(Sender<(f32, f32)>),
}

/// Handle to the audio thread. Safe to store in Tauri managed state.
pub struct AudioEngine {
    tx: Sender<Command>,
}

impl AudioEngine {
    pub fn new() -> Self {
        let (tx, rx) = channel();
        let _ = std::thread::Builder::new()
            .name("openflow-audio".into())
            .spawn(move || audio_thread(rx));
        Self { tx }
    }

    fn sync(&self, clips: Vec<Clip>) {
        let _ = self.tx.send(Command::Sync(clips));
    }

    fn gains(&self, gains: Vec<f32>) {
        let _ = self.tx.send(Command::Gains(gains));
    }

    fn params(&self, params: Vec<AudioClipParams>) {
        let _ = self.tx.send(Command::Params(params));
    }

    fn play(&self, from: f64, duration: f64) {
        let _ = self.tx.send(Command::Play { from, duration });
    }

    fn pause(&self) {
        let _ = self.tx.send(Command::Pause);
    }

    fn seek(&self, time: f64) {
        let _ = self.tx.send(Command::Seek(time));
    }

    fn scrub(&self, time: f64) {
        let _ = self.tx.send(Command::Scrub(time));
    }

    fn position(&self) -> f64 {
        let (tx, rx) = channel();
        if self.tx.send(Command::Position(tx)).is_ok() {
            rx.recv_timeout(Duration::from_millis(100)).unwrap_or(0.0)
        } else {
            0.0
        }
    }

    fn levels(&self) -> (f32, f32) {
        let (tx, rx) = channel();
        if self.tx.send(Command::Levels(tx)).is_ok() {
            rx.recv_timeout(Duration::from_millis(100)).unwrap_or((0.0, 0.0))
        } else {
            (0.0, 0.0)
        }
    }
}

impl Default for AudioEngine {
    fn default() -> Self {
        Self::new()
    }
}

pub struct AudioState(pub Mutex<AudioEngine>);

impl Default for AudioState {
    fn default() -> Self {
        Self(Mutex::new(AudioEngine::new()))
    }
}

fn audio_thread(rx: Receiver<Command>) {
    let shared = Arc::new(Mutex::new(MixState::default()));
    // Keep the stream alive for the lifetime of the thread.
    let _stream = match build_stream(shared.clone()) {
        Ok(stream) => Some(stream),
        Err(err) => {
            eprintln!("audio output unavailable: {err}");
            None
        }
    };

    while let Ok(command) = rx.recv() {
        let mut state = match shared.lock() {
            Ok(state) => state,
            Err(_) => continue,
        };
        match command {
            Command::Sync(clips) => state.clips = clips,
            Command::Gains(gains) => {
                // The frontend sends one gain per clip in sync order; ignore a
                // stale list rather than misaligning gains with clips.
                if gains.len() == state.clips.len() {
                    for (clip, gain) in state.clips.iter_mut().zip(gains) {
                        clip.gain = gain.clamp(0.0, 4.0);
                    }
                }
            }
            Command::Params(params) => {
                // Same staleness rule as `Gains`: a list that does not match
                // the last sync would update the wrong clips.
                if params.len() == state.clips.len() {
                    for (clip, params) in state.clips.iter_mut().zip(params) {
                        clip.gain = params.gain.clamp(0.0, 4.0) as f32;
                        clip.fade_in = sanitize_seconds(params.fade_in);
                        clip.fade_out = sanitize_seconds(params.fade_out);
                        clip.pan = sanitize_pan(params.pan);
                        clip.volume_keys = clean_volume_curve(&params.volume_keys);
                    }
                }
            }
            Command::Play { from, duration } => {
                state.position = from.max(0.0);
                state.duration = duration.max(0.0);
                state.playing = true;
                // Ramp across the jump so starting playback mid-waveform does
                // not click, then let the real signal take over.
                state.fade_from = Some((state.last_left, state.last_right, from.max(0.0)));
                // Real playback must not be cut short by a leftover burst end.
                state.scrub_start = None;
                state.scrub_end = None;
            }
            Command::Pause => {
                state.playing = false;
                state.scrub_start = None;
                state.scrub_end = None;
                state.fade_from = None;
            }
            Command::Seek(time) => {
                let time = time.max(0.0);
                state.position = time;
                // A loop wrap or a seek while playing is a jump in the source
                // signal; crossfade instead of cutting it off.
                state.fade_from = Some((state.last_left, state.last_right, time));
            }
            Command::Scrub(time) => {
                let time = time.max(0.0);
                state.position = time;
                state.playing = true;
                state.fade_from = Some((state.last_left, state.last_right, time));
                // ~120 ms of local audio is enough to hear what is under the
                // playhead while dragging, then it stops on its own. The ramp
                // envelope is anchored to the requested start, not the buffer
                // position, so repeated fills of one burst stay continuous.
                state.scrub_start = Some(time);
                state.scrub_end = Some(time + 0.12);
            }
            Command::Position(reply) => {
                let _ = reply.send(state.position);
            }
            Command::Levels(reply) => {
                let _ = reply.send((state.level_left, state.level_right));
            }
        }
    }
}

fn build_stream(shared: Arc<Mutex<MixState>>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host
        .default_output_device()
        .ok_or_else(|| "no default output device".to_string())?;
    let supported = device
        .default_output_config()
        .map_err(|err| err.to_string())?;
    let sample_format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let out_channels = config.channels as usize;
    let out_rate = config.sample_rate.0 as f64;

    let stream = match sample_format {
        cpal::SampleFormat::F32 => device.build_output_stream(
            &config,
            move |data: &mut [f32], _| fill(data, &shared, out_channels, out_rate),
            |err| eprintln!("audio stream error: {err}"),
            None,
        ),
        cpal::SampleFormat::I16 => device.build_output_stream(
            &config,
            move |data: &mut [i16], _| fill(data, &shared, out_channels, out_rate),
            |err| eprintln!("audio stream error: {err}"),
            None,
        ),
        cpal::SampleFormat::U16 => device.build_output_stream(
            &config,
            move |data: &mut [u16], _| fill(data, &shared, out_channels, out_rate),
            |err| eprintln!("audio stream error: {err}"),
            None,
        ),
        other => return Err(format!("unsupported sample format {other:?}")),
    }
    .map_err(|err| err.to_string())?;

    stream.play().map_err(|err| err.to_string())?;
    Ok(stream)
}

fn fill<T: cpal::SizedSample + cpal::Sample + cpal::FromSample<f32>>(
    data: &mut [T],
    shared: &Arc<Mutex<MixState>>,
    out_channels: usize,
    out_rate: f64,
) {
    let out_channels = out_channels.max(1);
    let Ok(mut state) = shared.try_lock() else {
        for sample in data.iter_mut() {
            *sample = <T as cpal::Sample>::from_sample(0.0f32);
        }
        return;
    };

    let playing = state.playing;
    let position = state.position;
    let scrub_start = state.scrub_start;
    let scrub_end = state.scrub_end;
    // A scrub burst is ramped in and out over `SCRUB_RAMP_SECONDS` so dragging
    // the playhead cannot click. Regular playback has no scrub end and keeps
    // its unity envelope.
    let scrub_ramp = match (scrub_start, scrub_end) {
        (Some(start), Some(end)) => Some((start, end)),
        _ => None,
    };
    // A jump in the playhead (scrub, loop wrap, seek) crossfades out of the
    // last sample the device played instead of cutting the waveform.
    let fade = if playing { state.fade_from } else { None };
    if !playing {
        state.fade_from = None;
    }

    // Wrap at the composition end so a looping transport keeps audio aligned.
    // Scrubs bypass the wrap so a burst near the very end still plays locally
    // instead of jumping back to the start.
    let position = if playing
        && scrub_end.is_none()
        && state.duration > 0.0
        && position >= state.duration
    {
        state.position = 0.0;
        0.0
    } else {
        position
    };

    let frames = data.len() / out_channels;
    let mut level_left = 0.0f32;
    let mut level_right = 0.0f32;
    let mut last_left = 0.0f32;
    let mut last_right = 0.0f32;
    {
        let clips = &state.clips;
        for (frame_index, frame) in data.chunks_mut(out_channels).enumerate() {
            let time = position + frame_index as f64 / out_rate;
            let (mut left, mut right) = if playing {
                mix(clips, time)
            } else {
                (0.0, 0.0)
            };
            if let Some((start, end)) = scrub_ramp {
                let envelope = scrub_envelope(time, start, end) as f32;
                left *= envelope;
                right *= envelope;
            }
            if let Some((from_left, from_right, start_time)) = fade {
                let blend = ((time - start_time) / SCRUB_RAMP_SECONDS).clamp(0.0, 1.0) as f32;
                if blend < 1.0 {
                    left = from_left * (1.0 - blend) + left * blend;
                    right = from_right * (1.0 - blend) + right * blend;
                }
            }
            level_left = level_left.max(left.abs());
            level_right = level_right.max(right.abs());
            last_left = left;
            last_right = right;
            for (channel, sample) in frame.iter_mut().enumerate() {
                let value = match channel {
                    0 => left,
                    1 => right,
                    _ => (left + right) * 0.5,
                };
                *sample = <T as cpal::Sample>::from_sample(value);
            }
        }
    }
    // Publish the block peak for the UI meters. Values can pass 1.0 when a
    // clip is boosted, so the frontend clamps instead of the mixer lying here.
    state.level_left = level_left;
    state.level_right = level_right;
    state.last_left = last_left;
    state.last_right = last_right;
    // The ramp is done once the block reaches its end; stop blending so normal
    // playback is byte-identical to the pre-declick path.
    if let Some((_, _, start_time)) = fade {
        if position + frames as f64 / out_rate >= start_time + SCRUB_RAMP_SECONDS {
            state.fade_from = None;
        }
    }

    if playing {
        let next = position + frames as f64 / out_rate;
        state.position = next;
        // A scrub burst stops by itself once the playhead reaches its end, so
        // dragging does not leave normal playback running. Regular playback has
        // `scrub_end == None` and is untouched.
        if let Some(end) = scrub_end {
            if next >= end {
                state.playing = false;
                state.scrub_start = None;
                state.scrub_end = None;
            }
        }
    }
}

fn mix(clips: &[Clip], time: f64) -> (f32, f32) {
    let mut left = 0.0f32;
    let mut right = 0.0f32;
    for clip in clips {
        if time < clip.start || time >= clip.end {
            continue;
        }
        let channels = clip.channels.max(1);
        // The decoded buffer already begins at the source in point, so the
        // local timeline position maps straight into it. Speed advances the
        // read head faster or slower; linear interpolation resamples, which
        // also shifts pitch (expected for this editor).
        let speed = if clip.speed.is_finite() {
            clip.speed.clamp(0.1, 8.0)
        } else {
            1.0
        };
        let source = (time - clip.start) * speed * clip.sample_rate;
        let index = source.floor() as usize;
        let frac = (source - index as f64) as f32;
        let total_frames = clip.samples.len() / channels;
        if index >= total_frames {
            continue;
        }
        let next = if index + 1 < total_frames { index + 1 } else { index };
        let (a_l, a_r) = read_frame(&clip.samples, index, channels);
        let (b_l, b_r) = read_frame(&clip.samples, next, channels);
        // Per-sample fade and pan so both curves are continuous even inside a
        // single output block. Both helpers are pure and allocation-free.
        let envelope = fade_envelope(
            time - clip.start,
            clip.end - clip.start,
            clip.fade_in,
            clip.fade_out,
        );
        let (pan_l, pan_r) = pan_gains(clip.pan);
        // An animated volume curve multiplies the static gain; an empty curve
        // leaves the gain untouched. Shared with the export mixer so preview and
        // export sample the same curve identically.
        let volume = sample_linear_curve(&clip.volume_keys, time - clip.start)
            .map(|value| value.clamp(0.0, 4.0))
            .unwrap_or(1.0);
        let gain = clip.gain as f64 * envelope * volume;
        left += ((a_l + (b_l - a_l) * frac) as f64 * gain * pan_l) as f32;
        right += ((a_r + (b_r - a_r) * frac) as f64 * gain * pan_r) as f32;
    }
    (left.clamp(-1.0, 1.0), right.clamp(-1.0, 1.0))
}

fn read_frame(samples: &[f32], frame: usize, channels: usize) -> (f32, f32) {
    // `downmix_frame` handles mono duplication, stereo passthrough and the
    // documented >2-channel fold-down shared with the export mixer.
    downmix_frame(samples, frame, channels)
}

fn sanitize_seconds(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn sanitize_pan(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

/// Sanitise and sort a spec's volume curve for the mixer.
///
/// Non-finite points are dropped, values are clamped to the same `0..=4` range
/// as the static gain, and points are sorted by time so the shared
/// `sample_linear_curve` can interpolate with a single pass.
fn clean_volume_curve(points: &[AudioCurvePoint]) -> Vec<(f64, f64)> {
    let mut curve: Vec<(f64, f64)> = points
        .iter()
        .filter(|point| point.time.is_finite() && point.value.is_finite())
        .map(|point| (point.time, point.value.clamp(0.0, 4.0)))
        .collect();
    curve.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    curve
}

/// Short linear in/out ramp for a scrub burst.
///
/// Returns `0.0` at and outside both edges, ramping to `1.0` one
/// [`SCRUB_RAMP_SECONDS`] inside them. Outside the burst window it is zero, so
/// a buffer that overshoots `end` cannot leak a partial sample.
fn scrub_envelope(time: f64, start: f64, end: f64) -> f64 {
    let rise = ((time - start) / SCRUB_RAMP_SECONDS).clamp(0.0, 1.0);
    let fall = ((end - time) / SCRUB_RAMP_SECONDS).clamp(0.0, 1.0);
    rise * fall
}

/// One point on a serialised per-clip audio curve (currently volume).
///
/// Time is clip-local seconds; value is a gain multiplier with `1.0` unity.
/// Sent by the frontend; a missing or empty list leaves the static gain
/// unchanged, so older callers are unaffected.
#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioCurvePoint {
    pub time: f64,
    pub value: f64,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioClipSpec {
    pub path: String,
    pub start: f64,
    pub duration: f64,
    /// Seconds into the source where playback should begin.
    #[serde(default)]
    pub offset: f64,
    #[serde(default = "default_gain")]
    pub gain: f64,
    /// Playback speed: `duration` timeline seconds consume `duration * speed`
    /// seconds of source. Older callers omit this and get normal speed.
    #[serde(default = "default_speed")]
    pub speed: f64,
    /// Full source length when known, used to clamp the decode window so the
    /// mixer never asks for samples past the end of the file.
    #[serde(default)]
    pub source_duration: Option<f64>,
    /// Linear fade-in length in seconds. Older callers omit it and get none.
    #[serde(default)]
    pub fade_in: f64,
    /// Linear fade-out length in seconds. Older callers omit it and get none.
    #[serde(default)]
    pub fade_out: f64,
    /// Stereo balance, `-1.0` left to `1.0` right.
    #[serde(default)]
    pub pan: f64,
    /// Optional volume curve in clip-local seconds, applied on top of `gain`.
    /// Older callers omit it and keep the static gain.
    #[serde(default)]
    pub volume_keys: Vec<AudioCurvePoint>,
}

/// Live per-clip parameters, in the order of the last `audio_sync`.
///
/// Gains, fades and pan can change without re-decoding; the decoded samples
/// stay in memory and only the mixer coefficients are updated.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioClipParams {
    #[serde(default = "default_gain")]
    pub gain: f64,
    #[serde(default)]
    pub fade_in: f64,
    #[serde(default)]
    pub fade_out: f64,
    #[serde(default)]
    pub pan: f64,
    /// Per-clip volume curve in clip-local seconds. An omitted list clears any
    /// animated gain, leaving the static `gain` in control.
    #[serde(default)]
    pub volume_keys: Vec<AudioCurvePoint>,
}

fn default_gain() -> f64 {
    1.0
}

fn default_speed() -> f64 {
    1.0
}

fn decode_clips(specs: Vec<AudioClipSpec>) -> Vec<Clip> {
    let mut clips = Vec::new();
    for spec in specs {
        if spec.duration <= 0.0 {
            continue;
        }
        let path = std::path::PathBuf::from(&spec.path);
        // Only the trimmed window is needed, starting at the source in point.
        let offset = spec.offset.max(0.0);
        let speed = if spec.speed.is_finite() {
            spec.speed.clamp(0.1, 8.0)
        } else {
            1.0
        };
        // Speed stretches the consumed source window. Clamp it to the known
        // source length so we never request beyond `media_duration`.
        let wanted = spec.duration.max(0.0) * speed;
        let available = match spec.source_duration.filter(|seconds| *seconds > 0.0) {
            Some(length) => (length - offset).max(0.0),
            None => wanted,
        };
        let max_seconds = wanted.min(available);
        if max_seconds <= 0.0 {
            continue;
        }
        match openflow_media::audio::decode_audio_file_range(&path, offset, max_seconds) {
            Ok(audio) if !audio.samples.is_empty() => clips.push(Clip {
                samples: audio.samples,
                channels: audio.channels.max(1),
                sample_rate: audio.sample_rate.max(1) as f64,
                start: spec.start.max(0.0),
                end: spec.start.max(0.0) + spec.duration,
                gain: spec.gain.clamp(0.0, 4.0) as f32,
                speed,
                fade_in: sanitize_seconds(spec.fade_in),
                fade_out: sanitize_seconds(spec.fade_out),
                pan: sanitize_pan(spec.pan),
                volume_keys: clean_volume_curve(&spec.volume_keys),
            }),
            Ok(_) => {}
            Err(err) => eprintln!("audio: could not decode {}: {err}", spec.path),
        }
    }
    clips
}

#[tauri::command]
pub async fn audio_sync(
    clips: Vec<AudioClipSpec>,
    state: tauri::State<'_, AudioState>,
) -> Result<usize, String> {
    let decoded = tokio::task::spawn_blocking(move || decode_clips(clips))
        .await
        .map_err(|err| err.to_string())?;
    let count = decoded.len();
    state
        .0
        .lock()
        .map_err(|err| err.to_string())?
        .sync(decoded);
    Ok(count)
}

#[tauri::command]
pub fn audio_play(
    from: f64,
    duration: f64,
    state: tauri::State<'_, AudioState>,
) -> Result<(), String> {
    state
        .0
        .lock()
        .map_err(|err| err.to_string())?
        .play(from, duration);
    Ok(())
}

#[tauri::command]
pub fn audio_pause(state: tauri::State<'_, AudioState>) -> Result<(), String> {
    state.0.lock().map_err(|err| err.to_string())?.pause();
    Ok(())
}

/// Update per-clip gains without re-decoding, so volume/mute changes apply
/// immediately during playback. `gains` follows the order of the last
/// `audio_sync` call.
#[tauri::command]
pub fn audio_gains(gains: Vec<f32>, state: tauri::State<'_, AudioState>) -> Result<(), String> {
    state
        .0
        .lock()
        .map_err(|err| err.to_string())?
        .gains(gains);
    Ok(())
}

/// Update gains, fades and pan together without re-decoding the clips.
///
/// Fade envelopes and pan are evaluated per sample from these coefficients, so
/// this command also covers live edits while the transport is playing.
#[tauri::command]
pub fn audio_params(
    params: Vec<AudioClipParams>,
    state: tauri::State<'_, AudioState>,
) -> Result<(), String> {
    state
        .0
        .lock()
        .map_err(|err| err.to_string())?
        .params(params);
    Ok(())
}

#[tauri::command]
pub fn audio_seek(time: f64, state: tauri::State<'_, AudioState>) -> Result<(), String> {
    state
        .0
        .lock()
        .map_err(|err| err.to_string())?
        .seek(time);
    Ok(())
}

/// Play a short audio burst at `time` so dragging the playhead is audible.
#[tauri::command]
pub fn audio_scrub(time: f64, state: tauri::State<'_, AudioState>) -> Result<(), String> {
    state
        .0
        .lock()
        .map_err(|err| err.to_string())?
        .scrub(time);
    Ok(())
}

#[tauri::command]
pub fn audio_position(state: tauri::State<'_, AudioState>) -> Result<f64, String> {
    Ok(state.0.lock().map_err(|err| err.to_string())?.position())
}

/// Peak output level per channel from the last mixed block, for the meters.
/// Zero when nothing is playing or no output device is available.
#[tauri::command]
pub fn audio_levels(state: tauri::State<'_, AudioState>) -> Result<(f32, f32), String> {
    Ok(state.0.lock().map_err(|err| err.to_string())?.levels())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_curve_sanitises_and_sorts_points() {
        let points = [
            AudioCurvePoint {
                time: 2.0,
                value: 0.25,
            },
            AudioCurvePoint {
                time: 0.0,
                value: 9.0,
            },
            AudioCurvePoint {
                time: f64::NAN,
                value: 1.0,
            },
        ];
        assert_eq!(clean_volume_curve(&points), vec![(0.0, 4.0), (2.0, 0.25)]);
        assert!(clean_volume_curve(&[]).is_empty());
    }
}
