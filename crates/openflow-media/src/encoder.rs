use anyhow::{anyhow, Result};

/// Audio layout requested for the muxed AAC track.
#[cfg(windows)]
pub use crate::mf_encode::AudioSpec;

/// Audio layout requested for the muxed AAC track (unused off Windows, where
/// there is no Media Foundation encoder).
#[cfg(not(windows))]
#[derive(Debug, Clone, Copy)]
pub struct AudioSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Video codec requested for an export.
///
/// H.264 is always available because Media Foundation ships its encoder with
/// Windows. HEVC encoding is only present when the optional "HEVC Video
/// Extensions" package is installed, so callers must be prepared for a
/// fallback to H.264.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoCodec {
    /// H.264/AVC (the historical default).
    #[default]
    H264,
    /// H.265/HEVC.
    Hevc,
}

impl VideoCodec {
    /// Parse the frontend's codec string. Unknown or missing values keep the
    /// historical H.264 behaviour instead of failing the export.
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(|value| value.trim().to_ascii_lowercase()) {
            Some(value)
                if matches!(
                    value.as_str(),
                    "hevc" | "h265" | "h.265" | "hvc1" | "hev1"
                ) =>
            {
                Self::Hevc
            }
            _ => Self::H264,
        }
    }

    /// Human-readable name reported back to the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
        }
    }
}

/// Optional encoder settings.
///
/// [`Default`] reproduces the historical export exactly: H.264 with the
/// CRF-derived target bitrate. An explicit bitrate overrides that mapping.
#[derive(Debug, Clone, Copy, Default)]
pub struct EncodeOptions {
    pub codec: VideoCodec,
    /// Explicit average bitrate in bits per second. `None` keeps the
    /// CRF-derived bitrate.
    pub bitrate_bps: Option<u32>,
}

/// Bitrate bounds shared by the encoder and the export command (1–100 Mbps).
pub const MIN_BITRATE_BPS: u32 = 1_000_000;
pub const MAX_BITRATE_BPS: u32 = 100_000_000;

/// Convert a UI value in megabits per second into bits per second.
///
/// The export dialog exposes 1–100 Mbps, so finite values outside that range
/// are clamped. A non-finite value (empty or malformed input) means
/// "automatic" and yields `None`, preserving the CRF-derived bitrate.
pub fn bitrate_bps_from_mbps(mbps: f64) -> Option<u32> {
    if !mbps.is_finite() {
        return None;
    }
    let bps = (mbps.clamp(1.0, 100.0) * 1_000_000.0).round() as u32;
    Some(bps.clamp(MIN_BITRATE_BPS, MAX_BITRATE_BPS))
}

/// Streaming H.264/HEVC MP4 encoder.
///
/// Encoding goes through the Media Foundation sink writer, which uses the
/// codec MFT built into Windows. There is no external process: frames are
/// converted to bottom-up BGRA in memory and handed to the sink writer.
///
/// Both codecs require even dimensions, so odd project sizes are cropped by
/// one row or column. The composition is still rendered at its full size; only
/// the encoded frame loses the last pixel.
///
/// When HEVC is requested but the Windows HEVC encoder is unavailable, the
/// encoder transparently retries with H.264. [`Self::codec_used`] and
/// [`Self::fallback_note`] report what actually happened.
pub struct VideoEncoder {
    #[cfg(windows)]
    inner: crate::mf_encode::MfVideoEncoder,
    input_width: u32,
    input_height: u32,
    encoded_width: u32,
    encoded_height: u32,
    frame_len: usize,
    /// Reused buffer for the odd-dimension crop.
    scratch: Vec<u8>,
    frames_written: u64,
    codec: VideoCodec,
    fallback_note: Option<String>,
}

impl VideoEncoder {
    /// Prepare an encoder that receives `width * height * 4` bytes per frame at
    /// `fps`. `crf` is a quality hint (lower is better); `preset` is accepted
    /// for API compatibility but has no effect.
    pub fn create(
        path: &std::path::Path,
        width: u32,
        height: u32,
        fps: f64,
        crf: u8,
        preset: &str,
    ) -> Result<Self> {
        Self::create_with_options(
            path,
            width,
            height,
            fps,
            crf,
            preset,
            EncodeOptions::default(),
        )
    }

    /// Same as [`Self::create`], optionally muxing an AAC audio track fed by
    /// [`Self::write_audio`].
    pub fn create_with_audio(
        path: &std::path::Path,
        width: u32,
        height: u32,
        fps: f64,
        crf: u8,
        preset: &str,
        audio: Option<AudioSpec>,
    ) -> Result<Self> {
        Self::create_with_audio_and_options(
            path,
            width,
            height,
            fps,
            crf,
            preset,
            audio,
            EncodeOptions::default(),
        )
    }

    /// Video-only encoder with explicit codec/bitrate options.
    pub fn create_with_options(
        path: &std::path::Path,
        width: u32,
        height: u32,
        fps: f64,
        crf: u8,
        preset: &str,
        options: EncodeOptions,
    ) -> Result<Self> {
        Self::create_with_audio_and_options(path, width, height, fps, crf, preset, None, options)
    }

    /// Full constructor: optional audio track plus explicit codec/bitrate
    /// options.
    pub fn create_with_audio_and_options(
        path: &std::path::Path,
        width: u32,
        height: u32,
        fps: f64,
        crf: u8,
        preset: &str,
        audio: Option<AudioSpec>,
        options: EncodeOptions,
    ) -> Result<Self> {
        let input_width = width.max(2);
        let input_height = height.max(2);
        let fps = fps.max(1.0);
        let frame_len = input_width as usize * input_height as usize * 4;
        let encoded_width = (input_width & !1).max(2);
        let encoded_height = (input_height & !1).max(2);
        let bitrate = resolve_bitrate(
            encoded_width,
            encoded_height,
            fps,
            crf,
            options.bitrate_bps,
        );
        let requested = options.codec;

        #[cfg(windows)]
        {
            let mut codec = requested;
            let mut fallback_note = None;

            let attempt = crate::mf_encode::MfVideoEncoder::create_with_audio(
                path,
                encoded_width,
                encoded_height,
                fps,
                bitrate,
                audio,
                codec,
            );

            let inner = match attempt {
                Ok(inner) => inner,
                Err(error) if codec == VideoCodec::Hevc => {
                    // HEVC encoding depends on the optional "HEVC Video
                    // Extensions" package. A machine without it (or with a
                    // broken/unsupported HEVC MFT) must still be able to
                    // export, so retry the same file with the built-in H.264
                    // encoder and report the substitution to the caller.
                    let note = format!(
                        "HEVC encoder unavailable ({error}); exported H.264 instead"
                    );
                    eprintln!("export: {note}");
                    codec = VideoCodec::H264;
                    fallback_note = Some(note);
                    crate::mf_encode::MfVideoEncoder::create_with_audio(
                        path,
                        encoded_width,
                        encoded_height,
                        fps,
                        bitrate,
                        audio,
                        VideoCodec::H264,
                    )
                    .map_err(|error| anyhow!("H.264 encoder unavailable: {error}"))?
                }
                Err(error) => return Err(anyhow!("H.264 encoder unavailable: {error}")),
            };

            Ok(Self {
                inner,
                input_width,
                input_height,
                encoded_width,
                encoded_height,
                frame_len,
                scratch: Vec::new(),
                frames_written: 0,
                codec,
                fallback_note,
            })
        }

        #[cfg(not(windows))]
        {
            let _ = (path, fps, bitrate, audio, requested);
            Err(anyhow!("Video export requires Windows Media Foundation"))
        }
    }

    /// The codec that is actually encoding frames. This differs from the
    /// requested codec when HEVC fell back to H.264.
    pub fn codec_used(&self) -> VideoCodec {
        self.codec
    }

    /// A user-facing explanation when HEVC was requested but H.264 was used
    /// instead. `None` when the requested codec was available.
    pub fn fallback_note(&self) -> Option<&str> {
        self.fallback_note.as_deref()
    }

    /// Write one RGBA8 frame. Must match the dimensions passed to `create`.
    pub fn write_frame(&mut self, rgba: &[u8]) -> Result<()> {
        if rgba.len() != self.frame_len {
            return Err(anyhow!(
                "expected {} bytes per frame, got {}",
                self.frame_len,
                rgba.len()
            ));
        }

        #[cfg(windows)]
        {
            if self.encoded_width == self.input_width && self.encoded_height == self.input_height {
                self.inner.write_frame(rgba)?;
            } else {
                let src_stride = self.input_width as usize * 4;
                let dst_stride = self.encoded_width as usize * 4;
                self.scratch.resize(dst_stride * self.encoded_height as usize, 0);
                for row in 0..self.encoded_height as usize {
                    let src = row * src_stride;
                    let dst = row * dst_stride;
                    self.scratch[dst..dst + dst_stride]
                        .copy_from_slice(&rgba[src..src + dst_stride]);
                }
                self.inner.write_frame(&self.scratch)?;
            }
        }

        #[cfg(not(windows))]
        let _ = rgba;

        self.frames_written += 1;
        Ok(())
    }

    /// Write one block of interleaved stereo `f32` audio. Ignored when the
    /// encoder has no audio stream.
    pub fn write_audio(&mut self, interleaved: &[f32]) -> Result<()> {
        #[cfg(windows)]
        {
            self.inner.write_audio(interleaved)?;
        }

        #[cfg(not(windows))]
        let _ = interleaved;

        Ok(())
    }

    /// Close the stream, finish the file, and surface any encoder error.
    /// Returns the number of frames written.
    pub fn finish(mut self) -> Result<u64> {
        #[cfg(windows)]
        self.inner.finish()?;

        Ok(self.frames_written)
    }

    /// Stop immediately (used for cancellation). The caller is responsible for
    /// deleting the partial output file.
    pub fn abort(self) {
        // Dropping the sink writer releases the partial file; the caller
        // removes it.
    }
}

/// Pick the encoder bitrate: an explicit value wins (clamped to the supported
/// range), otherwise fall back to the historical CRF mapping.
fn resolve_bitrate(
    width: u32,
    height: u32,
    fps: f64,
    crf: u8,
    explicit_bps: Option<u32>,
) -> u64 {
    match explicit_bps {
        Some(bps) => (bps as u64).clamp(MIN_BITRATE_BPS as u64, MAX_BITRATE_BPS as u64),
        None => target_bitrate(width, height, fps, crf),
    }
}

/// Map the old x264 CRF scale onto a target bitrate.
///
/// `crf` 18-28 is the useful range in the UI. Lower values spend more bits;
/// the cap keeps the encoder from being asked for absurd rates on 4K output.
///
/// This is the "automatic" bitrate used when the export dialog leaves the
/// bitrate field empty. It targets roughly 0.14 bits per pixel per frame at
/// CRF 20 (0.30 − 20 × 0.008) and stays inside 1–80 Mbps.
fn target_bitrate(width: u32, height: u32, fps: f64, crf: u8) -> u64 {
    let bits_per_pixel = (0.30 - crf as f64 * 0.008).clamp(0.02, 0.30);
    let bits_per_second = width as f64 * height as f64 * fps * bits_per_pixel;
    bits_per_second.clamp(1_000_000.0, 80_000_000.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_scales_with_resolution_and_quality() {
        let hd = target_bitrate(1920, 1080, 30.0, 20);
        let uhd = target_bitrate(3840, 2160, 30.0, 20);
        assert!(uhd > hd * 3);
        assert!(target_bitrate(1280, 720, 30.0, 18) > target_bitrate(1280, 720, 30.0, 28));
        assert!(target_bitrate(7680, 4320, 120.0, 1) <= 80_000_000);
    }

    #[test]
    fn odd_dimensions_round_down_to_even() {
        assert_eq!(1919 & !1, 1918);
        assert_eq!(1081 & !1, 1080);
        assert_eq!(2 & !1, 2);
    }

    #[test]
    fn codec_parsing_is_case_insensitive_and_defaults_to_h264() {
        assert_eq!(VideoCodec::parse(None), VideoCodec::H264);
        assert_eq!(VideoCodec::parse(Some("")), VideoCodec::H264);
        assert_eq!(VideoCodec::parse(Some("h264")), VideoCodec::H264);
        assert_eq!(VideoCodec::parse(Some("hevc")), VideoCodec::Hevc);
        assert_eq!(VideoCodec::parse(Some("H265")), VideoCodec::Hevc);
        assert_eq!(VideoCodec::parse(Some(" h.265 ")), VideoCodec::Hevc);
        assert_eq!(VideoCodec::parse(Some("hvc1")), VideoCodec::Hevc);
        assert_eq!(VideoCodec::parse(Some("av1")), VideoCodec::H264);
    }

    #[test]
    fn mbps_conversion_clamps_and_treats_non_finite_as_auto() {
        assert_eq!(bitrate_bps_from_mbps(8.0), Some(8_000_000));
        assert_eq!(bitrate_bps_from_mbps(12.5), Some(12_500_000));
        assert_eq!(bitrate_bps_from_mbps(0.0), Some(MIN_BITRATE_BPS));
        assert_eq!(bitrate_bps_from_mbps(-4.0), Some(MIN_BITRATE_BPS));
        assert_eq!(bitrate_bps_from_mbps(250.0), Some(MAX_BITRATE_BPS));
        assert_eq!(bitrate_bps_from_mbps(f64::NAN), None);
        assert_eq!(bitrate_bps_from_mbps(f64::INFINITY), None);
    }

    #[test]
    fn explicit_bitrate_overrides_crf_and_is_clamped() {
        let auto = target_bitrate(1920, 1080, 30.0, 20);
        assert_eq!(resolve_bitrate(1920, 1080, 30.0, 20, None), auto);
        assert_eq!(
            resolve_bitrate(1920, 1080, 30.0, 20, Some(8_000_000)),
            8_000_000
        );
        assert_eq!(
            resolve_bitrate(1920, 1080, 30.0, 20, Some(1)),
            MIN_BITRATE_BPS as u64
        );
        assert_eq!(
            resolve_bitrate(1920, 1080, 30.0, 20, Some(u32::MAX)),
            MAX_BITRATE_BPS as u64
        );
    }
}
