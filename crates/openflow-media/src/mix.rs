//! Offline timeline mixing for export.
//!
//! The preview transport mixes decoded clips against the device clock in
//! `src-tauri/src/audio.rs`. Export needs the same math without a device, so
//! this module mirrors that mixer: linear interpolation for resampling, mono
//! sources duplicated to both channels, the same per-clip gain, fade envelope
//! and pan law, and the same master clamp. Keeping the two independent means
//! the preview path stays untouched.
//!
//! Multichannel sources are folded down to stereo with [`downmix_frame`]
//! instead of dropping everything past the first two channels.

use openflow_core::{fade_envelope, pan_gains};

/// Rendering gain for a clip at `local` seconds into its `duration` seconds.
///
/// Fades are evaluated arithmetically per sample (a couple of divides) rather
/// than materialising a gain curve, so export keeps bounded memory and no
/// per-block allocation.
#[inline]
fn clip_gain(local: f64, duration: f64, fade_in: f64, fade_out: f64) -> f64 {
    fade_envelope(local, duration, fade_in, fade_out)
}

/// Sample a piecewise-linear gain curve at `time` seconds.
///
/// `points` is a `(time, value)` list sorted by time; the caller sorts it once
/// when building a clip, so this stays a single linear pass with no allocation.
/// Returns `None` for an empty curve, so callers keep their static gain. Before
/// the first point and after the last the curve holds its edge value, matching
/// how a single-keyframe animation is evaluated elsewhere.
///
/// The preview (`src-tauri/src/audio.rs`) and export mixers both call this, so
/// an animated volume renders identically in both.
pub fn sample_linear_curve(points: &[(f64, f64)], time: f64) -> Option<f64> {
    let first = points.first()?;
    if points.len() == 1 || !time.is_finite() {
        return Some(first.1);
    }
    if time <= first.0 {
        return Some(first.1);
    }
    let (last_time, last_value) = points[points.len() - 1];
    if time >= last_time {
        return Some(last_value);
    }
    for pair in points.windows(2) {
        let (t0, v0) = pair[0];
        let (t1, v1) = pair[1];
        if time >= t0 && time <= t1 {
            let span = t1 - t0;
            if span <= 0.0 {
                return Some(v1);
            }
            return Some(v0 + (v1 - v0) * (time - t0) / span);
        }
    }
    Some(last_value)
}

/// One decoded clip positioned on the timeline.
///
/// `samples` are interleaved at `sample_rate` with `channels` values per frame.
pub struct MixClip {
    pub samples: Vec<f32>,
    pub channels: usize,
    pub sample_rate: f64,
    pub start: f64,
    pub end: f64,
    pub gain: f32,
    /// Source seconds consumed per timeline second. `1.0` is normal speed.
    pub speed: f64,
    /// Linear fade-in length in seconds, clamped to the clip length.
    pub fade_in: f64,
    /// Linear fade-out length in seconds, clamped to the clip length.
    pub fade_out: f64,
    /// Stereo balance, `-1.0` left to `1.0` right. `0.0` is unity on both.
    pub pan: f64,
    /// Optional per-clip volume curve in clip-local seconds, sampled on top of
    /// `gain`. Empty means no animation, so the static gain is used unchanged.
    /// Built from the layer's `"volume"` keyframes in `build_mix_clips`.
    pub volume_keys: Vec<(f64, f64)>,
}

/// Mix every clip covering `time` into a stereo pair.
///
/// Mirrors the preview mixer: a clip is silent outside `[start, end)`, linear
/// interpolation resamples the source to the timeline (advancing `speed` source
/// seconds per timeline second), mono sources feed both channels, fades and pan
/// are applied per clip, and the summed result is clamped to `[-1.0, 1.0]`.
pub fn mix_at(clips: &[MixClip], time: f64) -> (f32, f32) {
    let mut left = 0.0f32;
    let mut right = 0.0f32;
    for clip in clips {
        if time < clip.start || time >= clip.end {
            continue;
        }
        let channels = clip.channels.max(1);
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
        let next = if index + 1 < total_frames {
            index + 1
        } else {
            index
        };
        let (a_l, a_r) = read_frame(&clip.samples, index, channels);
        let (b_l, b_r) = read_frame(&clip.samples, next, channels);
        let local = time - clip.start;
        let envelope = clip_gain(local, clip.end - clip.start, clip.fade_in, clip.fade_out);
        let (pan_l, pan_r) = pan_gains(clip.pan);
        // An animated volume curve multiplies the static gain; an empty curve
        // leaves the gain untouched. Values are clamped the same way
        // `Layer::effective_gain` clamps a static volume.
        let volume = sample_linear_curve(&clip.volume_keys, local)
            .map(|value| value.clamp(0.0, 4.0))
            .unwrap_or(1.0);
        let gain = clip.gain as f64 * envelope * volume;
        left += ((a_l + (b_l - a_l) * frac) as f64 * gain * pan_l) as f32;
        right += ((a_r + (b_r - a_r) * frac) as f64 * gain * pan_r) as f32;
    }
    (left.clamp(-1.0, 1.0), right.clamp(-1.0, 1.0))
}

fn read_frame(samples: &[f32], frame: usize, channels: usize) -> (f32, f32) {
    if channels <= 1 {
        let mono = samples.get(frame).copied().unwrap_or(0.0);
        return (mono, mono);
    }
    downmix_frame(samples, frame, channels)
}

/// Fold one interleaved frame with more than two channels down to stereo.
///
/// Channel order follows the common WAV/FFmpeg layout:
///
/// | index | channel | left gain | right gain |
/// |-------|---------|-----------|------------|
/// | 0 | front left | 0 dB | — |
/// | 1 | front right | — | 0 dB |
/// | 2 | centre | -3 dB | -3 dB |
/// | 3 | LFE | -6 dB | -6 dB |
/// | 4+ | back/side left (even), right (odd) | -3 dB | -3 dB |
///
/// The -3 dB coefficients are `1/sqrt(2)` and -6 dB is `0.5`, i.e. each
/// channel's power is split evenly across the two output channels. Surfaces
/// beyond 7.1 alternate left/right, which matches the standard 5.1/7.1 order
/// (FL FR FC LFE BL BR SL SR). Container channel-layout metadata is not
/// available here, so a 4-channel quad file is interpreted as FL/FR/FC/LFE.
pub fn downmix_frame(samples: &[f32], frame: usize, channels: usize) -> (f32, f32) {
    let channels = channels.max(1);
    let base = frame * channels;
    let at = |offset: usize| samples.get(base + offset).copied().unwrap_or(0.0);

    if channels == 1 {
        let mono = at(0);
        return (mono, mono);
    }
    if channels == 2 {
        return (at(0), at(1));
    }

    const MINUS_3_DB: f32 = std::f32::consts::FRAC_1_SQRT_2;
    const MINUS_6_DB: f32 = 0.5;

    let mut left = at(0);
    let mut right = at(1);
    let centre = at(2) * MINUS_3_DB;
    left += centre;
    right += centre;
    let lfe = at(3) * MINUS_6_DB;
    left += lfe;
    right += lfe;
    for channel in 4..channels {
        let sample = at(channel) * MINUS_3_DB;
        if channel % 2 == 0 {
            left += sample;
        } else {
            right += sample;
        }
    }
    (left, right)
}

/// Render `frames` stereo frames starting at `start_time`, returning interleaved
/// `left, right` pairs. Rendering in blocks keeps peak memory bounded during a
/// long export.
pub fn render_block(
    clips: &[MixClip],
    start_time: f64,
    frames: usize,
    sample_rate: u32,
) -> Vec<f32> {
    let rate = sample_rate.max(1) as f64;
    let mut output = Vec::with_capacity(frames * 2);
    for index in 0..frames {
        let (left, right) = mix_at(clips, start_time + index as f64 / rate);
        output.push(left);
        output.push(right);
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone_clip(start: f64, end: f64) -> MixClip {
        // 1 kHz-ish constant tone at 48 kHz, loud enough to survive the clamp.
        let sample_rate = 48_000.0;
        let frames = ((end - start) * sample_rate) as usize;
        let samples = (0..frames)
            .flat_map(|index| {
                let value = if index % 2 == 0 { 0.5 } else { -0.5 };
                [value, value]
            })
            .collect();
        MixClip {
            samples,
            channels: 2,
            sample_rate,
            start,
            end,
            gain: 1.0,
            speed: 1.0,
            fade_in: 0.0,
            fade_out: 0.0,
            pan: 0.0,
            volume_keys: Vec::new(),
        }
    }

    #[test]
    fn clip_is_silent_before_its_start_and_audible_inside() {
        let clips = [tone_clip(1.0, 2.0)];
        assert_eq!(mix_at(&clips, 0.5), (0.0, 0.0));
        let (left, right) = mix_at(&clips, 1.5);
        assert!(left.abs() > 0.1);
        assert_eq!(left, right);
    }

    #[test]
    fn render_block_is_interleaved_stereo() {
        let clips = [tone_clip(0.0, 1.0)];
        let block = render_block(&clips, 0.5, 32, 48_000);
        assert_eq!(block.len(), 64);
        assert_eq!(block[0], block[1]);
        assert!(block[0].abs() > 0.1);
    }

    #[test]
    fn overlapping_clips_sum() {
        let clips = [tone_clip(0.0, 1.0), tone_clip(0.0, 1.0)];
        let (left, _) = mix_at(&clips, 0.25);
        assert!(left.abs() > 0.4);
        assert!(left <= 1.0);
    }

    #[test]
    fn speed_advances_the_source_faster() {
        // Mono ramp at 10 Hz; sample `i` has value `i * 0.01`.
        let sample_rate = 10.0;
        let samples: Vec<f32> = (0..40).map(|i| i as f32 * 0.01).collect();
        let clip = MixClip {
            samples,
            channels: 1,
            sample_rate,
            start: 0.0,
            end: 2.0,
            gain: 1.0,
            speed: 2.0,
            fade_in: 0.0,
            fade_out: 0.0,
            pan: 0.0,
            volume_keys: Vec::new(),
        };
        // Half a timeline second consumes one source second (frame 10).
        let (left, _) = mix_at(&[clip], 0.5);
        assert!((left - 0.1).abs() < 1e-4);
    }

    #[test]
    fn fades_ramp_the_mix_towards_zero_at_the_edges() {
        let mut clip = tone_clip(0.0, 1.0);
        clip.fade_in = 0.5;
        clip.fade_out = 0.5;
        // Halfway through the 0.5 s fade-in the envelope is 0.5.
        let (left, _) = mix_at(&[clip], 0.25);
        assert!((left.abs() - 0.25).abs() < 1e-4);
        // Full gain in the middle.
        let (left, _) = mix_at(&[tone_clip(0.0, 1.0)], 0.5);
        assert!((left.abs() - 0.5).abs() < 1e-4);
        // At the out point the clip is already excluded entirely.
        assert_eq!(mix_at(&[tone_clip(0.0, 1.0)], 1.0), (0.0, 0.0));
    }

    #[test]
    fn pan_is_applied_to_the_summed_clip() {
        let clip = MixClip {
            pan: -1.0,
            ..tone_clip(0.0, 1.0)
        };
        let (left, right) = mix_at(&[clip], 0.5);
        assert!(left.abs() > 0.1);
        assert_eq!(right, 0.0);
    }

    #[test]
    fn downmix_follows_the_documented_matrix() {
        // FL, FR, FC, LFE, BL, BR.
        let frame = [0.1f32, 0.2, 0.3, 0.4, 0.5, 0.6];
        let (left, right) = downmix_frame(&frame, 0, 6);
        let minus_3_db = std::f32::consts::FRAC_1_SQRT_2;
        let expected_left = 0.1 + 0.3 * minus_3_db + 0.4 * 0.5 + 0.5 * minus_3_db;
        let expected_right = 0.2 + 0.3 * minus_3_db + 0.4 * 0.5 + 0.6 * minus_3_db;
        assert!((left - expected_left).abs() < 1e-6);
        assert!((right - expected_right).abs() < 1e-6);

        // Mono is duplicated and stereo is passed through untouched.
        assert_eq!(downmix_frame(&[0.7], 0, 1), (0.7, 0.7));
        assert_eq!(downmix_frame(&[0.7, -0.7], 0, 2), (0.7, -0.7));

        // The second frame is read at the interleaved offset.
        let frames = [0.0f32, 0.0, 0.0, 0.0, 0.0, 0.0, 0.9, -0.9];
        assert_eq!(downmix_frame(&frames, 1, 2), (0.9, -0.9));
    }

    #[test]
    fn linear_curve_holds_edges_and_interpolates() {
        assert_eq!(sample_linear_curve(&[], 1.0), None);
        assert_eq!(sample_linear_curve(&[(2.0, 0.5)], 9.0), Some(0.5));
        let points = [(0.0, 1.0), (1.0, 0.0), (2.0, 2.0)];
        // Before/after the range hold the edge values.
        assert_eq!(sample_linear_curve(&points, -1.0), Some(1.0));
        assert_eq!(sample_linear_curve(&points, 5.0), Some(2.0));
        // Linear between points.
        assert_eq!(sample_linear_curve(&points, 0.25), Some(0.75));
        assert_eq!(sample_linear_curve(&points, 1.5), Some(1.0));
        // Non-finite time falls back to the first value instead of NaN.
        assert_eq!(sample_linear_curve(&points, f64::NAN), Some(1.0));
    }

    #[test]
    fn volume_keys_scale_the_mixed_clip() {
        let mut clip = tone_clip(0.0, 1.0);
        clip.volume_keys = vec![(0.0, 1.0), (1.0, 0.0)];
        // Halfway through the ramp the gain is halved.
        let (left, _) = mix_at(&[clip], 0.5);
        assert!((left.abs() - 0.25).abs() < 1e-4);
    }
}
