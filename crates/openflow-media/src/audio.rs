//! Audio decoding for the preview transport.
//!
//! Uses `symphonia` (pure Rust) for AAC/MP3/Vorbis/FLAC/PCM/ALAC/ADPCM inside
//! MP4, MOV, MKV and common audio containers. Audio is decoded into interleaved
//! `f32` samples on demand; the mixer in the app crate resamples and sums them
//! against the timeline clock.
//!
//! Symphonia 0.5 has no Opus or DTS decoder and does not map AC-3/E-AC-3 at
//! all, so those families are decoded with small pure-Rust crates instead of
//! OS codecs. Windows 11 24H2 removed its built-in AC-3 decoder, so Media
//! Foundation is not a reliable fallback and no `ffmpeg` is shipped.

use std::path::Path;

use anyhow::{anyhow, Result};
use filmcraft_ac3::Decoder as Ac3Decoder;
use opus_decoder::{OpusDecoder, OpusMultistreamDecoder};
use oxideav_dts::CoreStreamDecoder as DtsStreamDecoder;
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{
    CodecParameters, Decoder, DecoderOptions, CODEC_TYPE_NULL, CODEC_TYPE_OPUS,
};
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, Packet, SeekMode, SeekTo, Track};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::TimeBase;

/// Never decode more than this many seconds of one file into memory.
const MAX_DECODE_SECONDS: f64 = 300.0;

/// Container durations above a day are treated as a unit mix-up, not a movie.
const MAX_PLAUSIBLE_DURATION_SECONDS: f64 = 86_400.0;

/// Opus always decodes at 48 kHz regardless of the container sample rate.
const OPUS_SAMPLE_RATE: u32 = 48_000;

/// Longest Opus frame: 120 ms per channel at 48 kHz.
const OPUS_MAX_FRAME_SIZE: usize = 5_760;

/// After a seek, Opus needs ~80 ms of packets to prime its SILK/CELT state.
const OPUS_SEEK_LEAD_SECONDS: f64 = 0.08;

/// AC-3's IMDCT overlap is 256 samples; 20 ms is enough to prime it.
const AC3_SEEK_LEAD_SECONDS: f64 = 0.02;

/// Give up once a decoder rejects this many packets in a row. A few corrupt
/// packets are skipped, but a stream we cannot decode at all must surface.
const MAX_CONSECUTIVE_DECODE_ERRORS: usize = 16;

/// Interleaved PCM decoded from one media file.
#[derive(Debug, Clone)]
pub struct DecodedAudio {
    pub sample_rate: u32,
    pub channels: usize,
    /// Interleaved samples in `[-1.0, 1.0]`, `channels` values per frame.
    pub samples: Vec<f32>,
}

impl DecodedAudio {
    pub fn duration_seconds(&self) -> f64 {
        if self.sample_rate == 0 || self.channels == 0 {
            return 0.0;
        }
        self.samples.len() as f64 / (self.sample_rate as f64 * self.channels as f64)
    }
}

/// Containers we can pull audio from with symphonia.
///
/// `.ac3`/`.ec3` are deliberately absent: Symphonia has no raw AC-3 format
/// reader, so those extensions are not recognised as audio files. `.opus` is
/// an Ogg container and is read by the Ogg demuxer.
pub fn is_audio_path(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("mp3" | "wav" | "m4a" | "aac" | "flac" | "ogg" | "oga" | "mka" | "opus")
    )
}

fn open_and_probe(path: &Path) -> Result<Box<dyn symphonia::core::formats::FormatReader>> {
    let file = std::fs::File::open(path)?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|ext| ext.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe().format(
        &hint,
        stream,
        &FormatOptions::default(),
        &MetadataOptions::default(),
    )?;
    Ok(probed.format)
}

/// Pick the track to decode.
///
/// A known codec is preferred, but a track is still usable when the container
/// reports [`CODEC_TYPE_NULL`] and fills in a sample rate, as MKV does for
/// AC-3/E-AC-3 and DTS. Video and subtitle tracks do not carry a sample rate,
/// so they are never selected here.
fn pick_audio_track(tracks: &[Track]) -> Option<&Track> {
    tracks
        .iter()
        .find(|track| {
            let params = &track.codec_params;
            params.codec != CODEC_TYPE_NULL && params.sample_rate.is_some()
        })
        .or_else(|| {
            tracks
                .iter()
                .find(|track| track.codec_params.sample_rate.is_some())
        })
}

/// Number of output channels advertised by the container, or a stereo default.
fn codec_channel_count(params: &CodecParameters) -> usize {
    params
        .channels
        .map(|channels| channels.count())
        .or_else(|| {
            params
                .channel_layout
                .map(|layout| layout.into_channels().count())
        })
        .unwrap_or(2)
        .max(1)
}

/// Convert a container frame count into seconds.
///
/// Symphonia stores `n_frames` in the track's time base (for MKV that is the
/// segment duration in timestamp ticks, not sample frames). The time base is
/// therefore the authoritative conversion. When it is missing or implausible,
/// fall back to the historical `n_frames / sample_rate` for audio tracks.
fn frames_to_seconds(
    frames: u64,
    sample_rate: Option<u32>,
    time_base: Option<TimeBase>,
) -> Option<f64> {
    if frames == 0 {
        return None;
    }
    if let Some(base) = time_base {
        if base.numer > 0 && base.denom > 0 {
            let seconds = frames as f64 * base.numer as f64 / base.denom as f64;
            if seconds.is_finite() && seconds > 0.0 && seconds <= MAX_PLAUSIBLE_DURATION_SECONDS {
                return Some(seconds);
            }
        }
    }
    let rate = sample_rate?;
    if rate == 0 {
        return None;
    }
    let seconds = frames as f64 / rate as f64;
    if seconds.is_finite() && seconds > 0.0 && seconds <= MAX_PLAUSIBLE_DURATION_SECONDS {
        Some(seconds)
    } else {
        None
    }
}

/// Best-effort duration from container metadata, without decoding samples.
pub fn probe_audio_duration(path: &Path) -> Option<f64> {
    let format = open_and_probe(path).ok()?;
    let tracks = format.tracks();
    // MP4/MOV files with AC-3 store the audio in a sample entry Symphonia 0.5
    // does not parse, so the track has no sample rate. Its duration is still
    // in the container time base; such files are audio-only when probed here.
    let track = pick_audio_track(tracks).or_else(|| {
        tracks
            .iter()
            .find(|track| track.codec_params.n_frames.is_some())
    })?;
    let params = &track.codec_params;
    frames_to_seconds(params.n_frames?, params.sample_rate, params.time_base)
}

/// Decode the first audio track of `path` into interleaved `f32` samples.
///
/// Decoding stops after `max_seconds` (clamped to [`MAX_DECODE_SECONDS`]) so a
/// long movie used for a short composition does not balloon memory.
pub fn decode_audio_file(path: &Path, max_seconds: f64) -> Result<DecodedAudio> {
    decode_audio_window(path, 0.0, max_seconds)
}

/// Decode `max_seconds` of the first audio track starting at `start_seconds`
/// into the source.
///
/// The reader is seeked close to the in point with [`SeekMode::Accurate`]; any
/// decoded frames whose timestamp still precedes the in point are dropped. If
/// the container cannot seek, the file is decoded from zero and the
/// interleaved buffer is sliced instead.
pub fn decode_audio_file_range(
    path: &Path,
    start_seconds: f64,
    max_seconds: f64,
) -> Result<DecodedAudio> {
    let start = start_seconds.max(0.0);
    if start <= 0.0 {
        return decode_audio_window(path, 0.0, max_seconds);
    }

    match decode_audio_seeked(path, start, max_seconds) {
        Ok(audio) => Ok(audio),
        Err(err) => {
            eprintln!(
                "audio: could not seek to {start:.2}s in {}: {err}; decoding from the start",
                path.display()
            );
            // Decode from zero and slice the interleaved buffer. The source
            // window stays capped, so an offset past the cap yields silence
            // instead of unbounded memory use.
            let window =
                (start + max_seconds.clamp(0.1, MAX_DECODE_SECONDS)).min(MAX_DECODE_SECONDS);
            let decoded = decode_audio_window(path, 0.0, window)?;
            Ok(slice_decoded(&decoded, start, max_seconds))
        }
    }
}

/// Copy the `start_seconds..` window out of an already decoded buffer.
fn slice_decoded(audio: &DecodedAudio, start_seconds: f64, max_seconds: f64) -> DecodedAudio {
    let channels = audio.channels.max(1);
    let rate = audio.sample_rate.max(1) as f64;
    let first_frame = (start_seconds.max(0.0) * rate).round() as usize;
    let limit = max_seconds.clamp(0.1, MAX_DECODE_SECONDS);
    let take_frames = (limit * rate) as usize;
    let first = (first_frame * channels).min(audio.samples.len());
    let end = (first + take_frames * channels).min(audio.samples.len());
    DecodedAudio {
        sample_rate: audio.sample_rate,
        channels,
        samples: audio.samples[first..end].to_vec(),
    }
}

/// An opened file with the track selected for decoding.
struct AudioSource {
    format: Box<dyn FormatReader>,
    track_id: u32,
    params: CodecParameters,
}

/// Whether a container might hide an audio codec Symphonia 0.5 does not
/// recognise at the sample-entry level. Only ISO-BMFF files need the packet
/// sniff; MKV already fills a sample rate for AC-3/E-AC-3 and DTS tracks.
fn may_need_ac3_sniff(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "mov" | "m4a" | "m4v")
    )
}

/// Open `path` and select its first audio track.
///
/// Some MP4/MOV files (notably AC-3/E-AC-3) carry a sample entry that
/// Symphonia 0.5 does not recognise, leaving the track without a sample rate.
/// For those, a bounded number of packets is sniffed for an AC-3 sync word and
/// the reader is rewound to the start. This path only runs when no track
/// advertises a sample rate, so ordinary media never pays for it.
fn open_audio_source(path: &Path) -> Result<AudioSource> {
    let mut format = open_and_probe(path)?;

    let chosen =
        pick_audio_track(format.tracks()).map(|track| (track.id, track.codec_params.clone()));
    if let Some((track_id, params)) = chosen {
        return Ok(AudioSource {
            format,
            track_id,
            params,
        });
    }

    if !may_need_ac3_sniff(path) {
        return Err(anyhow!("no audio track in {}", path.display()));
    }

    let sniffed = sniff_ac3_track(&mut *format)?;
    let Some((track_id, params)) = sniffed else {
        return Err(anyhow!("no audio track in {}", path.display()));
    };
    format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: 0.0.into(),
                track_id: Some(track_id),
            },
        )
        .map_err(|err| anyhow!("could not rewind after audio probe: {err}"))?;
    Ok(AudioSource {
        format,
        track_id,
        params,
    })
}

/// Look for an AC-3/E-AC-3 sync word in the first packets of any track.
fn sniff_ac3_track(format: &mut dyn FormatReader) -> Result<Option<(u32, CodecParameters)>> {
    const MAX_SNIFF_PACKETS: usize = 32;

    for _ in 0..MAX_SNIFF_PACKETS {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(ref err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                break;
            }
            Err(Error::ResetRequired) => break,
            Err(Error::IoError(_)) => break,
            Err(err) => return Err(anyhow!("audio read failed: {err}")),
        };

        if is_ac3_sync(packet.buf()) {
            if let Some(track) = format
                .tracks()
                .iter()
                .find(|track| track.id == packet.track_id())
            {
                return Ok(Some((track.id, track.codec_params.clone())));
            }
        }
    }

    Ok(None)
}

fn decode_audio_window(path: &Path, start_seconds: f64, max_seconds: f64) -> Result<DecodedAudio> {
    let mut source = open_audio_source(path)?;
    // The first packet is read before the decoder is chosen so an unknown
    // container codec can be identified by its sync word; it is then fed to
    // the decode loop as-is.
    let first_packet = next_track_packet(&mut *source.format, source.track_id)?;
    let mut decoder = open_track_decoder(
        &source.params,
        first_packet.as_ref().map(|packet| packet.buf()),
        true,
    )?;
    let mut out = new_decoded_audio(&source.params);
    decode_packets(
        &mut *source.format,
        &mut decoder,
        source.track_id,
        source.params.time_base,
        first_packet,
        start_seconds,
        max_seconds,
        &mut out,
    )?;
    Ok(out)
}

fn decode_audio_seeked(path: &Path, start_seconds: f64, max_seconds: f64) -> Result<DecodedAudio> {
    let mut source = open_audio_source(path)?;

    // Unknown codecs can only be AC-3/E-AC-3 or DTS at this stage; their
    // IMDCT/filter overlap only needs one frame of priming.
    let lead = match source.params.codec {
        CODEC_TYPE_OPUS => OPUS_SEEK_LEAD_SECONDS,
        CODEC_TYPE_NULL => AC3_SEEK_LEAD_SECONDS,
        _ => 0.0,
    };
    let seek_to = (start_seconds - lead).max(0.0);

    source
        .format
        .seek(
            SeekMode::Accurate,
            SeekTo::Time {
                time: seek_to.into(),
                track_id: Some(source.track_id),
            },
        )
        .map_err(|err| anyhow!("seek failed: {err}"))?;

    let first_packet = next_track_packet(&mut *source.format, source.track_id)?;
    // Pre-skip is an encoder delay at the very start of the stream, so it is
    // only trimmed when the seek landed on zero rather than the in point.
    let apply_pre_skip = seek_to <= 0.0;
    let mut decoder = open_track_decoder(
        &source.params,
        first_packet.as_ref().map(|packet| packet.buf()),
        apply_pre_skip,
    )?;
    let mut out = new_decoded_audio(&source.params);
    decode_packets(
        &mut *source.format,
        &mut decoder,
        source.track_id,
        source.params.time_base,
        first_packet,
        start_seconds,
        max_seconds,
        &mut out,
    )?;
    Ok(out)
}

/// Read the next packet belonging to `track_id`, discarding other tracks.
fn next_track_packet(format: &mut dyn FormatReader, track_id: u32) -> Result<Option<Packet>> {
    loop {
        match format.next_packet() {
            Ok(packet) => {
                if packet.track_id() == track_id {
                    return Ok(Some(packet));
                }
            }
            Err(Error::IoError(ref err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                return Ok(None);
            }
            Err(Error::ResetRequired) => return Ok(None),
            Err(Error::IoError(_)) => return Ok(None),
            Err(err) => return Err(anyhow!("audio read failed: {err}")),
        }
    }
}

fn new_decoded_audio(params: &CodecParameters) -> DecodedAudio {
    DecodedAudio {
        sample_rate: params.sample_rate.unwrap_or(OPUS_SAMPLE_RATE),
        channels: codec_channel_count(params),
        samples: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Decoder selection
// ---------------------------------------------------------------------------

/// One decoded chunk, already interleaved in the native channel order.
struct DecodedFrame {
    sample_rate: u32,
    channels: usize,
    samples: Vec<f32>,
}

enum TrackDecoder {
    Symphonia(Box<dyn Decoder>),
    Opus(OpusState),
    Ac3(Ac3State),
    Dts(DtsState),
}

/// Build the decoder for a track.
///
/// Symphonia is tried first so every previously supported codec keeps using
/// exactly the same decoder. If it has no implementation, an Opus track is
/// recognised by codec type, an AC-3/E-AC-3 track by the `0x0B77` sync word,
/// and a DTS track by the `0x7FFE8001` sync word at the start of its first
/// packet.
fn open_track_decoder(
    params: &CodecParameters,
    first_packet: Option<&[u8]>,
    apply_pre_skip: bool,
) -> Result<TrackDecoder> {
    match symphonia::default::get_codecs().make(params, &DecoderOptions::default()) {
        Ok(decoder) => Ok(TrackDecoder::Symphonia(decoder)),
        Err(codec_err) => {
            if params.codec == CODEC_TYPE_OPUS {
                let head =
                    OpusHead::parse(params.extra_data.as_deref(), codec_channel_count(params));
                return Ok(TrackDecoder::Opus(OpusState::new(head, apply_pre_skip)?));
            }
            if params.codec == CODEC_TYPE_NULL && first_packet.is_some_and(is_ac3_sync) {
                return Ok(TrackDecoder::Ac3(Ac3State::new()));
            }
            if params.codec == CODEC_TYPE_NULL && first_packet.is_some_and(is_dts_sync) {
                return Ok(TrackDecoder::Dts(DtsState::new()));
            }
            Err(anyhow!("unsupported audio codec: {codec_err}"))
        }
    }
}

fn is_ac3_sync(data: &[u8]) -> bool {
    data.len() >= 2 && data[0] == 0x0B && data[1] == 0x77
}

/// The DTS Core sync word in its most common big-endian raw form
/// (`0x7FFE8001`), plus the byte-swapped little-endian variant some muxers
/// store. Both are what `oxideav-dts`'s `parse_frame_header` accepts at
/// offset zero.
fn is_dts_sync(data: &[u8]) -> bool {
    data.len() >= 4
        && (data[0..4] == [0x7F, 0xFE, 0x80, 0x01]
            || data[0..4] == [0xFE, 0x7F, 0x01, 0x80])
}

/// Locate the first DTS Core sync word in `data`, for tracks whose packets
/// carry padding or several concatenated frames. Matches only raw 16-bit
/// syncs; the 14-bit-packed forms are not decoded.
fn find_dts_sync(data: &[u8]) -> Option<usize> {
    data.windows(4)
        .position(|window| window == [0x7F, 0xFE, 0x80, 0x01] || window == [0xFE, 0x7F, 0x01, 0x80])
}

// ---------------------------------------------------------------------------
// Opus
// ---------------------------------------------------------------------------

/// The fields of an `OpusHead` identification header we need.
///
/// RFC 7845 §5.1: magic (8), version (1), channels (1), pre-skip LE u16,
/// input sample rate LE u32, output gain Q7.8 LE i16, mapping family (1),
/// then for family 1 the stream count, coupled count and channel mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OpusHead {
    channels: usize,
    pre_skip: u32,
    output_gain: i16,
    stream_count: u8,
    coupled_count: u8,
    mapping: Vec<u8>,
}

impl OpusHead {
    /// Parse `data`, falling back to a stereo layout when it is missing or
    /// malformed. Never panics on truncated headers.
    fn parse(data: Option<&[u8]>, fallback_channels: usize) -> Self {
        let fallback = fallback_channels.clamp(1, 2);
        let mut head = OpusHead {
            channels: fallback,
            pre_skip: 0,
            output_gain: 0,
            stream_count: 1,
            coupled_count: fallback.saturating_sub(1) as u8,
            mapping: (0..fallback as u8).collect(),
        };

        let Some(data) = data else {
            return head;
        };
        if data.len() < 19 || !data.starts_with(b"OpusHead") {
            return head;
        }

        let channels = data[9] as usize;
        if channels == 0 {
            return head;
        }
        head.channels = channels;
        head.pre_skip = u16::from_le_bytes([data[10], data[11]]) as u32;
        head.output_gain = i16::from_le_bytes([data[16], data[17]]);

        let mapping_family = data[18];
        if mapping_family == 0 {
            // Mapping family 0 is mono or stereo only; be forgiving if a
            // malformed header claims more.
            head.channels = channels.clamp(1, 2);
            head.stream_count = 1;
            head.coupled_count = head.channels.saturating_sub(1) as u8;
            head.mapping = (0..head.channels as u8).collect();
        } else if data.len() >= 21 + channels {
            head.stream_count = data[19].max(1);
            head.coupled_count = data[20].min(head.stream_count);
            head.mapping = data[21..21 + channels].to_vec();
        } else {
            // Truncated mapping table: decode the first stream as stereo
            // instead of guessing channel assignments.
            head.channels = channels.clamp(1, 2);
            head.stream_count = 1;
            head.coupled_count = head.channels.saturating_sub(1) as u8;
            head.mapping = (0..head.channels as u8).collect();
        }
        head
    }
}

enum OpusKind {
    Single(OpusDecoder),
    Multi(OpusMultistreamDecoder),
}

impl OpusKind {
    fn decode_float(
        &mut self,
        packet: &[u8],
        pcm: &mut [f32],
    ) -> std::result::Result<usize, String> {
        match self {
            OpusKind::Single(decoder) => decoder
                .decode_float(packet, pcm, false)
                .map_err(|err| format!("opus: {err}")),
            OpusKind::Multi(decoder) => decoder
                .decode_float(packet, pcm, false)
                .map_err(|err| format!("opus: {err}")),
        }
    }
}

struct OpusState {
    kind: OpusKind,
    channels: usize,
    /// Encoder delay still to trim from the start of the stream.
    pre_skip_remaining: usize,
    /// Linear gain from the header's Q7.8 output gain.
    gain: f32,
    pcm: Vec<f32>,
    consecutive_errors: usize,
}

impl OpusState {
    fn new(head: OpusHead, apply_pre_skip: bool) -> Result<Self> {
        let channels = head.channels.clamp(1, 255);
        let kind = if channels <= 2 {
            OpusKind::Single(
                OpusDecoder::new(OPUS_SAMPLE_RATE, channels)
                    .map_err(|err| anyhow!("unsupported Opus stream: {err}"))?,
            )
        } else if head.mapping.len() == channels && head.stream_count > 0 {
            OpusKind::Multi(
                OpusMultistreamDecoder::new(
                    OPUS_SAMPLE_RATE,
                    channels,
                    head.stream_count as usize,
                    head.coupled_count as usize,
                    &head.mapping,
                )
                .map_err(|err| anyhow!("unsupported Opus channel layout: {err}"))?,
            )
        } else {
            return Err(anyhow!("unsupported Opus channel layout"));
        };

        Ok(OpusState {
            kind,
            channels,
            pre_skip_remaining: if apply_pre_skip {
                head.pre_skip as usize
            } else {
                0
            },
            gain: 10f32.powf(head.output_gain as f32 / (20.0 * 256.0)),
            pcm: Vec::new(),
            consecutive_errors: 0,
        })
    }

    fn decode_packet(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>> {
        if data.is_empty() {
            return Ok(Vec::new());
        }

        let needed = OPUS_MAX_FRAME_SIZE * self.channels;
        if self.pcm.len() < needed {
            self.pcm.resize(needed, 0.0);
        }
        self.pcm[..needed].fill(0.0);

        let frames = match self.kind.decode_float(data, &mut self.pcm[..needed]) {
            Ok(frames) => frames,
            Err(err) => {
                self.consecutive_errors += 1;
                if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    return Err(anyhow!("{err}"));
                }
                return Ok(Vec::new());
            }
        };
        if frames == 0 {
            return Ok(Vec::new());
        }
        self.consecutive_errors = 0;

        let frames = frames.min(OPUS_MAX_FRAME_SIZE);
        let mut first_frame = 0usize;
        if self.pre_skip_remaining > 0 {
            let drop = self.pre_skip_remaining.min(frames);
            first_frame = drop;
            self.pre_skip_remaining -= drop;
        }

        let mut samples = self.pcm[first_frame * self.channels..frames * self.channels].to_vec();
        if self.gain != 1.0 {
            for sample in &mut samples {
                *sample *= self.gain;
            }
        }
        if samples.is_empty() {
            return Ok(Vec::new());
        }

        Ok(vec![DecodedFrame {
            sample_rate: OPUS_SAMPLE_RATE,
            channels: self.channels,
            samples,
        }])
    }
}

// ---------------------------------------------------------------------------
// AC-3 / E-AC-3
// ---------------------------------------------------------------------------

struct Ac3State {
    decoder: Ac3Decoder,
    consecutive_errors: usize,
}

impl Ac3State {
    fn new() -> Self {
        Ac3State {
            decoder: Ac3Decoder::new(),
            consecutive_errors: 0,
        }
    }

    /// Decode every syncframe in one container packet.
    ///
    /// MKV stores one syncframe per packet, but lacing can place several
    /// concatenated frames there. Frames are advanced by the size reported by
    /// the header; if a sync word does not decode, the rest of the packet is
    /// dropped rather than scanned, which avoids mistaking payload bytes for
    /// a frame boundary.
    fn decode_packet(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>> {
        let mut frames = Vec::new();
        let mut start = match find_ac3_sync(data) {
            Some(position) => position,
            None => return Ok(frames),
        };

        loop {
            if start + 2 > data.len() {
                break;
            }
            if data[start] != 0x0B || data[start + 1] != 0x77 {
                break;
            }

            // `decode` takes exactly one syncframe, so parse the header first
            // and hand it only that slice. The header also tells us how far to
            // advance for a packet that carries several concatenated frames.
            let header = match filmcraft_ac3::parse_header(&data[start..]) {
                Ok(header) => header,
                Err(_) => {
                    self.consecutive_errors += 1;
                    if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                        return Err(anyhow!("AC-3/E-AC-3 audio decode failed"));
                    }
                    break;
                }
            };
            let frame_end = start.saturating_add(header.frame_bytes);
            if frame_end > data.len() || header.frame_bytes < 2 {
                break;
            }

            match self.decoder.decode(&data[start..frame_end]) {
                Ok(decoded) => {
                    self.consecutive_errors = 0;
                    let samples_per_channel = decoded.header.samples();
                    if !decoded.channels.is_empty() && samples_per_channel > 0 {
                        if let Some(samples) =
                            interleave_planar(&decoded.channels, samples_per_channel)
                        {
                            frames.push(DecodedFrame {
                                sample_rate: decoded.header.sample_rate,
                                channels: decoded.channels.len(),
                                samples,
                            });
                        }
                    }
                    start = frame_end;
                }
                Err(_) => {
                    self.consecutive_errors += 1;
                    if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                        return Err(anyhow!("AC-3/E-AC-3 audio decode failed"));
                    }
                    break;
                }
            }
        }

        Ok(frames)
    }
}

fn find_ac3_sync(data: &[u8]) -> Option<usize> {
    data.windows(2)
        .position(|window| window[0] == 0x0B && window[1] == 0x77)
}

/// Interleave planar channels. Missing samples at the end of a short channel
/// are filled with silence; the decoder normally keeps all channels equal.
fn interleave_planar(channels: &[Vec<f32>], samples: usize) -> Option<Vec<f32>> {
    if channels.is_empty() || samples == 0 {
        return None;
    }
    let mut out = Vec::with_capacity(samples.saturating_mul(channels.len()));
    for frame in 0..samples {
        for channel in channels {
            out.push(channel.get(frame).copied().unwrap_or(0.0));
        }
    }
    Some(out)
}

/// Normalise DTS's full-scale integer PCM (at the source resolution declared
/// by the frame header) into `[-1.0, 1.0]` `f32`.
fn dts_pcm_to_float(sample: i32, scale: f32) -> f32 {
    (sample as f32) * scale
}

// ---------------------------------------------------------------------------
// DTS Core
// ---------------------------------------------------------------------------

/// DTS Core decoding. `CoreStreamDecoder` carries the QMF filter tail across
/// frames, which is why one decoder instance is kept for a constant channel
/// count. The LFE plane is interpolated to the primary sample rate and
/// calibrated by the crate to the same full-scale integer domain as the
/// primary channels, so both use the frame's PCMR scale.

struct DtsState {
    decoder: Option<DtsStreamDecoder>,
    consecutive_errors: usize,
}

impl DtsState {
    fn new() -> Self {
        DtsState {
            decoder: None,
            consecutive_errors: 0,
        }
    }

    /// Decode one DTS Core frame's bytes into planar `f32` PCM and record a
    /// `DecodedFrame`. The inter-frame QMF filter tail only carries when the
    /// channel count stays constant, so the stream decoder is rebuilt on a
    /// count change. `take_last_lfe_pcm` is drained after every successful
    /// decode so an LFE channel is never dropped or double-counted.
    fn push_frame(
        &mut self,
        bytes: &[u8],
        header: &oxideav_dts::DtsFrameHeader,
        out: &mut Vec<DecodedFrame>,
    ) -> Result<()> {
        // A frame whose channel count disagrees with the current stream
        // decoder is decoded in isolation; the next frame with the matching
        // count starts a fresh decoder, which is the closest a changing
        // channel count can come to a contiguous stream.
        if self.decoder.as_ref().map(|d| d.channel_count())
            != header.channel_count().map(|count| count as usize)
        {
            if let Some(channels) = header.channel_count() {
                self.decoder = Some(DtsStreamDecoder::new(channels as usize));
            } else {
                // No channel count in the header: nothing to decode to.
                return Ok(());
            }
        }
        let decoder = self.decoder.as_mut().expect("decoder just constructed");
        let pcm = match decoder.decode_frame(bytes, header) {
            Ok(pcm) => pcm,
            Err(_) => {
                self.consecutive_errors += 1;
                if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                    return Err(anyhow!("DTS audio decode failed"));
                }
                // A single bad frame is skipped, not fatal; the stream decoder
                // keeps its state and the next frame may recover.
                return Ok(());
            }
        };
        self.consecutive_errors = 0;
        // `pcm` is planar i32 (one Vec per primary channel). LFE comes back
        // separately from the same decode and is appended as its own channel.
        // Both planes are full-scale at the frame's PCMR resolution.
        let lfe = decoder.take_last_lfe_pcm();
        let scale = header
            .source_pcm_bits_per_sample()
            .map(|bits| 1.0 / (1i64 << (bits.saturating_sub(1))) as f32)
            .unwrap_or(1.0 / 32768.0);
        let mut planar: Vec<Vec<f32>> = pcm
            .iter()
            .map(|channel| channel.iter().map(|&sample| dts_pcm_to_float(sample, scale)).collect())
            .collect();
        if !lfe.is_empty() {
            planar.push(lfe.iter().map(|&sample| dts_pcm_to_float(sample, scale)).collect());
        }
        let samples_per_channel = planar.first().map(|channel| channel.len()).unwrap_or(0);
        if samples_per_channel == 0 {
            return Ok(());
        }
        if let Some(samples) = interleave_planar(&planar, samples_per_channel) {
            out.push(DecodedFrame {
                sample_rate: header.sample_rate_hz().unwrap_or(OPUS_SAMPLE_RATE),
                channels: planar.len(),
                samples,
            });
        }
        Ok(())
    }

    /// Decode every Core frame in one container packet, advancing by the size
    /// reported by each frame header. If a sync word does not parse, the rest
    /// of the packet is dropped rather than scanned, so payload bytes cannot
    /// be mistaken for a frame boundary (same policy as the AC-3 path).
    fn decode_packet(&mut self, data: &[u8]) -> Result<Vec<DecodedFrame>> {
        let mut frames = Vec::new();
        let mut start = match find_dts_sync(data) {
            Some(position) => position,
            None => return Ok(frames),
        };

        loop {
            if start + 4 > data.len() || !is_dts_sync(&data[start..]) {
                break;
            }
            let header = match oxideav_dts::parse_frame_header(&data[start..]) {
                Ok(header) => header,
                Err(_) => {
                    self.consecutive_errors += 1;
                    if self.consecutive_errors >= MAX_CONSECUTIVE_DECODE_ERRORS {
                        return Err(anyhow!("DTS audio decode failed"));
                    }
                    break;
                }
            };
            let frame_end = start.saturating_add(header.frame_size_bytes as usize);
            if frame_end > data.len() || header.frame_size_bytes < 2 {
                break;
            }
            self.push_frame(&data[start..frame_end], &header, &mut frames)?;
            start = frame_end;
        }

        Ok(frames)
    }
}

// ---------------------------------------------------------------------------
// Packet loop
// ---------------------------------------------------------------------------

fn symphonia_frame(decoded: AudioBufferRef<'_>) -> Option<DecodedFrame> {
    let spec = *decoded.spec();
    let frames = decoded.frames();
    if frames == 0 {
        return None;
    }
    let channels = spec.channels.count().max(1);
    let mut buffer = SampleBuffer::<f32>::new(frames as u64, spec);
    buffer.copy_interleaved_ref(decoded);
    Some(DecodedFrame {
        sample_rate: spec.rate,
        channels,
        samples: buffer.samples().to_vec(),
    })
}

/// Decode packets until `max_seconds` of output is collected, dropping frames
/// that precede `skip_until` (the source in point).
#[allow(clippy::too_many_arguments)]
fn decode_packets(
    format: &mut dyn FormatReader,
    decoder: &mut TrackDecoder,
    track_id: u32,
    time_base: Option<TimeBase>,
    mut pending: Option<Packet>,
    skip_until: f64,
    max_seconds: f64,
    out: &mut DecodedAudio,
) -> Result<()> {
    let limit = max_seconds.clamp(0.1, MAX_DECODE_SECONDS);
    let mut written_frames = 0u64;
    let mut max_frames = 0u64;
    let mut rate_known = false;

    loop {
        if rate_known && written_frames >= max_frames {
            break;
        }

        let packet = match pending.take() {
            Some(packet) => packet,
            None => match format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(ref err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    break;
                }
                Err(Error::ResetRequired) => break,
                Err(Error::IoError(_)) => break,
                Err(err) => return Err(anyhow!("audio read failed: {err}")),
            },
        };

        if packet.track_id() != track_id {
            continue;
        }

        // After a seek the first packets can still start before the in point.
        let packet_start = time_base.map(|base| {
            let time = base.calc_time(packet.ts());
            time.seconds as f64 + time.frac
        });

        let frames: Vec<DecodedFrame> = match decoder {
            TrackDecoder::Symphonia(symphonia_decoder) => match symphonia_decoder.decode(&packet) {
                Ok(decoded) => match symphonia_frame(decoded) {
                    Some(frame) => vec![frame],
                    None => continue,
                },
                Err(Error::DecodeError(_)) => continue,
                Err(Error::IoError(ref err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    break;
                }
                Err(Error::ResetRequired) => break,
                Err(err) => return Err(anyhow!("audio decode failed: {err}")),
            },
            TrackDecoder::Opus(state) => state.decode_packet(packet.buf())?,
            TrackDecoder::Ac3(state) => state.decode_packet(packet.buf())?,
            TrackDecoder::Dts(state) => state.decode_packet(packet.buf())?,
        };

        let mut produced_frames = 0usize;
        for frame in frames {
            if frame.channels == 0 || frame.samples.is_empty() {
                continue;
            }

            // Trust the first decoded buffer for rate and channel count. A
            // later E-AC-3 frame that changes rate is appended at the original
            // rate rather than resampled; the mixer resamples from `out`.
            if !rate_known {
                if frame.sample_rate > 0 {
                    out.sample_rate = frame.sample_rate;
                }
                out.channels = frame.channels;
                max_frames = (limit * out.sample_rate as f64) as u64;
                rate_known = true;
            }
            if frame.channels != out.channels {
                continue;
            }

            let total_frames = frame.samples.len() / out.channels;
            let frame_start =
                packet_start.map(|start| start + produced_frames as f64 / out.sample_rate as f64);
            produced_frames += total_frames;

            let mut first_frame = 0usize;
            if let Some(frame_start) = frame_start.filter(|start| *start < skip_until) {
                let drop = ((skip_until - frame_start) * out.sample_rate as f64)
                    .ceil()
                    .max(0.0) as usize;
                first_frame = drop.min(total_frames);
            }

            let remaining = max_frames.saturating_sub(written_frames) as usize;
            let take = total_frames.saturating_sub(first_frame).min(remaining);
            if take == 0 {
                continue;
            }
            let start = first_frame * out.channels;
            out.samples
                .extend_from_slice(&frame.samples[start..start + take * out.channels]);
            written_frames += take as u64;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opus_head_bytes(channels: u8, pre_skip: u16, gain: i16) -> Vec<u8> {
        let mut data = vec![0u8; 19];
        data[..8].copy_from_slice(b"OpusHead");
        data[8] = 1;
        data[9] = channels;
        data[10..12].copy_from_slice(&pre_skip.to_le_bytes());
        data[12..16].copy_from_slice(&48_000u32.to_le_bytes());
        data[16..18].copy_from_slice(&gain.to_le_bytes());
        data[18] = 0;
        data
    }

    #[test]
    fn recognises_audio_extensions() {
        assert!(is_audio_path(Path::new("track.mp3")));
        assert!(is_audio_path(Path::new("track.M4A")));
        assert!(is_audio_path(Path::new("track.opus")));
        assert!(!is_audio_path(Path::new("clip.mp4")));
        assert!(!is_audio_path(Path::new("track.ac3")));
        assert!(!is_audio_path(Path::new("image.png")));
    }

    #[test]
    fn parses_opus_head() {
        let data = opus_head_bytes(2, 312, -1280);
        let head = OpusHead::parse(Some(&data), 1);
        assert_eq!(head.channels, 2);
        assert_eq!(head.pre_skip, 312);
        assert_eq!(head.output_gain, -1280);
        assert_eq!(head.stream_count, 1);
        assert_eq!(head.coupled_count, 1);
        assert_eq!(head.mapping, vec![0, 1]);
    }

    #[test]
    fn parses_mono_opus_head() {
        let data = opus_head_bytes(1, 120, 0);
        let head = OpusHead::parse(Some(&data), 2);
        assert_eq!(head.channels, 1);
        assert_eq!(head.coupled_count, 0);
        assert_eq!(head.mapping, vec![0]);
    }

    #[test]
    fn parses_multistream_opus_head() {
        let mut data = opus_head_bytes(6, 0, 0);
        data.resize(27, 0);
        data[18] = 1;
        data[19] = 4;
        data[20] = 2;
        data[21..27].copy_from_slice(&[0, 4, 1, 2, 3, 5]);
        let head = OpusHead::parse(Some(&data), 2);
        assert_eq!(head.channels, 6);
        assert_eq!(head.stream_count, 4);
        assert_eq!(head.coupled_count, 2);
        assert_eq!(head.mapping, vec![0, 4, 1, 2, 3, 5]);
    }

    #[test]
    fn opus_head_falls_back_when_malformed() {
        // Truncated header.
        let data = opus_head_bytes(2, 312, -1280);
        let head = OpusHead::parse(Some(&data[..10]), 2);
        assert_eq!(head.channels, 2);
        assert_eq!(head.pre_skip, 0);
        assert_eq!(head.output_gain, 0);

        // Wrong magic.
        let mut data = opus_head_bytes(2, 312, -1280);
        data[0] = b'X';
        let head = OpusHead::parse(Some(&data), 1);
        assert_eq!(head.channels, 1);
        assert_eq!(head.pre_skip, 0);

        // No extra data at all.
        let head = OpusHead::parse(None, 2);
        assert_eq!(head.channels, 2);
        assert_eq!(head.stream_count, 1);
        assert_eq!(head.mapping, vec![0, 1]);
    }

    #[test]
    fn detects_ac3_sync_word() {
        assert!(is_ac3_sync(&[0x0B, 0x77, 0x00]));
        assert!(!is_ac3_sync(&[0x0B]));
        assert!(!is_ac3_sync(&[0x0B, 0x76]));
        assert!(!is_ac3_sync(&[]));
        assert_eq!(find_ac3_sync(&[1, 2, 0x0B, 0x77, 3]), Some(2));
        assert_eq!(find_ac3_sync(&[1, 2, 3]), None);
        assert_eq!(find_ac3_sync(&[0x0B]), None);
    }

    #[test]
    fn interleaves_planar_channels() {
        assert_eq!(
            interleave_planar(&[vec![0.5, -0.5]], 2),
            Some(vec![0.5, -0.5])
        );
        assert_eq!(
            interleave_planar(&[vec![1.0, 2.0], vec![3.0, 4.0]], 2),
            Some(vec![1.0, 3.0, 2.0, 4.0])
        );

        let channels: Vec<Vec<f32>> = (0..6).map(|channel| vec![channel as f32]).collect();
        assert_eq!(
            interleave_planar(&channels, 1),
            Some(vec![0.0, 1.0, 2.0, 3.0, 4.0, 5.0])
        );

        // Short channels are padded with silence.
        assert_eq!(
            interleave_planar(&[vec![1.0], Vec::new()], 1),
            Some(vec![1.0, 0.0])
        );
        assert_eq!(interleave_planar(&[], 4), None);
        assert_eq!(interleave_planar(&[vec![1.0]], 0), None);
    }

    #[test]
    fn frames_to_seconds_uses_time_base() {
        // MKV: n_frames is the duration in 1 ms ticks.
        assert_eq!(
            frames_to_seconds(
                60_000,
                Some(48_000),
                Some(TimeBase::new(1_000_000, 1_000_000_000))
            ),
            Some(60.0)
        );
        // MP4: n_frames is the mdhd duration in timescale ticks.
        assert_eq!(
            frames_to_seconds(441_000, Some(44_100), Some(TimeBase::new(1, 44_100))),
            Some(10.0)
        );
        let seconds = frames_to_seconds(12_345, Some(48_000), Some(TimeBase::new(1, 1_000)));
        assert!((seconds.unwrap() - 12.345).abs() < 1e-9);
    }

    #[test]
    fn frames_to_seconds_falls_back_to_sample_rate() {
        assert_eq!(frames_to_seconds(48_000, Some(48_000), None), Some(1.0));
        // A zero numerator is not a usable time base (TimeBase::new rejects it,
        // but the field is public, so guard against it here).
        assert_eq!(
            frames_to_seconds(48_000, Some(48_000), Some(TimeBase { numer: 0, denom: 1 })),
            Some(1.0)
        );
        assert_eq!(frames_to_seconds(0, Some(48_000), None), None);
        assert_eq!(frames_to_seconds(48_000, None, None), None);
        // Implausible values are rejected instead of returned as-is.
        assert_eq!(
            frames_to_seconds(
                u64::MAX,
                Some(48_000),
                Some(TimeBase::new(1_000_000_000, 1))
            ),
            None
        );
    }

    #[test]
    fn slice_decoded_takes_requested_window() {
        let audio = DecodedAudio {
            sample_rate: 10,
            channels: 1,
            samples: (0..100).map(|value| value as f32).collect(),
        };
        let sliced = slice_decoded(&audio, 2.0, 3.0);
        assert_eq!(sliced.samples.len(), 30);
        assert_eq!(sliced.samples[0], 20.0);
        assert_eq!(sliced.samples[29], 49.0);
        // A window past the end simply yields no samples.
        assert!(slice_decoded(&audio, 50.0, 3.0).samples.is_empty());
    }

    #[test]
    fn detects_dts_sync_words() {
        // Raw 16-bit big-endian core sync.
        assert!(is_dts_sync(&[0x7F, 0xFE, 0x80, 0x01]));
        // Byte-swapped little-endian variant some muxers store.
        assert!(is_dts_sync(&[0xFE, 0x7F, 0x01, 0x80]));
        // Truncated or wrong syncs are rejected.
        assert!(!is_dts_sync(&[0x7F, 0xFE]));
        assert!(!is_dts_sync(&[0x7F, 0xFE, 0x80]));
        assert!(!is_dts_sync(&[0x7F, 0xFE, 0x80, 0x02]));
        assert!(!is_dts_sync(&[]));
    }

    #[test]
    fn finds_dts_sync_after_padding() {
        // A DTS frame whose packet starts with container padding.
        let mut data = vec![0x00, 0x00, 0xAA, 0x55];
        data.extend_from_slice(&[0x7F, 0xFE, 0x80, 0x01, 0x12, 0x34]);
        assert_eq!(find_dts_sync(&data), Some(4));
        // No sync anywhere.
        assert_eq!(find_dts_sync(&[0x7F, 0xFE, 0x80, 0x02, 0x7F, 0xFE]), None);
        // A truncated sync at the very end is not reported.
        assert_eq!(find_dts_sync(&[0x7F, 0xFE, 0x80]), None);
    }
}
