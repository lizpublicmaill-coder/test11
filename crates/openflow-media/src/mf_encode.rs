//! In-process H.264/HEVC/MP4 encoding through Windows Media Foundation.
//!
//! Media Foundation ships with Windows, so exports no longer need an external
//! encoder process. The sink writer accepts RGBA frames (converted to bottom-up
//! BGRA here), inserts the OS colour converter, and encodes with the built-in
//! codec MFT.
//!
//! H.264 is always present. HEVC encoding additionally requires the optional
//! "HEVC Video Extensions" package; [`crate::encoder::VideoEncoder`] probes for
//! it and falls back to H.264 when it is missing, so this module simply returns
//! an error if the HEVC MFT cannot be found or used.
//!
//! Every call runs on the export worker thread. Media Foundation is started
//! once per process; COM is initialized per thread because apartment state is
//! thread-local.

use anyhow::{anyhow, Result};
use std::path::Path;
use std::sync::OnceLock;

use windows::core::{GUID, HSTRING, Interface};
use windows::Win32::Media::MediaFoundation::{
    eAVEncH264VProfile_High, eAVEncH265VProfile_Main_420_8, IMFActivate, IMFAttributes,
    IMFByteStream, IMFCollection, IMFMediaType, IMFSinkWriter, MFAudioFormat_AAC,
    MFAudioFormat_PCM, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFCreateSinkWriterFromURL, MFMediaType_Audio, MFMediaType_Video, MFStartup,
    MFTranscodeGetAudioOutputAvailableTypes, MFVideoFormat_H264, MFVideoFormat_HEVC,
    MFVideoFormat_RGB32, MFVideoInterlace_Progressive, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_ALL, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
    MF_MT_ALL_SAMPLES_INDEPENDENT, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MFSTARTUP_FULL, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

use crate::encoder::VideoCodec;

/// Audio format requested for the muxed track. Export always asks for
/// 48 kHz stereo, the AAC encoder's preferred layout.
#[derive(Debug, Clone, Copy)]
pub struct AudioSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

/// Streaming H.264/HEVC/MP4 encoder backed by the Windows Media Foundation
/// sink writer. When an [`AudioSpec`] is supplied the writer also carries an
/// AAC track fed by interleaved 16-bit PCM.
pub struct MfVideoEncoder {
    writer: IMFSinkWriter,
    stream: u32,
    audio_stream: Option<u32>,
    audio_rate: u32,
    audio_channels: u16,
    audio_frames: u64,
    width: u32,
    height: u32,
    fps: f64,
    frame_index: i64,
    finished: bool,
}

impl MfVideoEncoder {
    /// Open an MP4 sink writer and configure an RGB32 input feeding the H.264
    /// encoder. Returns an error when Media Foundation is unavailable or the
    /// requested resolution is unsupported.
    pub fn create(path: &Path, width: u32, height: u32, fps: f64, bitrate: u64) -> Result<Self> {
        Self::create_with_audio(path, width, height, fps, bitrate, None, VideoCodec::H264)
    }

    /// Same as [`Self::create`], optionally adding an AAC audio stream and
    /// selecting the video codec.
    ///
    /// The audio input is interleaved 16-bit PCM at `audio.sample_rate`; the
    /// sink writer inserts the Media Foundation AAC encoder and muxes both
    /// tracks into the MP4.
    pub fn create_with_audio(
        path: &Path,
        width: u32,
        height: u32,
        fps: f64,
        bitrate: u64,
        audio: Option<AudioSpec>,
        codec: VideoCodec,
    ) -> Result<Self> {
        ensure_com();
        ensure_platform()?;

        let width = width.max(2);
        let height = height.max(2);
        let fps = fps.clamp(1.0, 240.0);
        let (rate_num, rate_den) = frame_rate(fps);
        let bitrate = bitrate.clamp(1_000_000, u32::MAX as u64) as u32;

        // HEVC encoding is an optional Windows component. Probe the encoder
        // catalogue first so a missing HEVC MFT produces a clean error for the
        // caller's H.264 fallback instead of a half-configured sink writer.
        if codec == VideoCodec::Hevc && !hevc_encoder_available() {
            return Err(anyhow!(
                "HEVC encoder is not installed (the HEVC Video Extensions package is missing)"
            ));
        }

        let output = create_media_type()?;
        set_guid(&output, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        let subtype = match codec {
            VideoCodec::H264 => MFVideoFormat_H264,
            VideoCodec::Hevc => MFVideoFormat_HEVC,
        };
        set_guid(&output, &MF_MT_SUBTYPE, &subtype)?;
        set_u32(&output, &MF_MT_AVG_BITRATE, bitrate)?;
        set_u32(
            &output,
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_Progressive.0 as u32,
        )?;
        set_u64(&output, &MF_MT_FRAME_SIZE, pack_size(width, height))?;
        set_u64(&output, &MF_MT_FRAME_RATE, pack_rate(rate_num, rate_den))?;
        set_u64(&output, &MF_MT_PIXEL_ASPECT_RATIO, pack_rate(1, 1))?;
        // Both encoder MFTs want a profile on the output type. H.264 keeps its
        // historical High profile; HEVC uses Main 4:2:0 8-bit, which matches
        // the RGB32 -> NV12 converter. The level is left unset so the encoder
        // derives it from the resolution and frame rate.
        let profile = match codec {
            VideoCodec::H264 => eAVEncH264VProfile_High.0 as u32,
            VideoCodec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
        };
        set_u32(&output, &MF_MT_MPEG2_PROFILE, profile)?;

        let url = HSTRING::from(path);
        let writer = win("MFCreateSinkWriterFromURL", unsafe {
            MFCreateSinkWriterFromURL(
                &url,
                None::<&IMFByteStream>,
                None::<&IMFAttributes>,
            )
        })?;
        let stream = win("AddStream", unsafe { writer.AddStream(&output) })?;

        let mut audio_stream = None;
        let mut audio_input: Option<IMFMediaType> = None;
        if let Some(spec) = audio {
            audio_stream = Some(add_audio_stream(&writer, spec)?);
            audio_input = Some(pcm_input_type(spec)?);
        }

        let input = create_media_type()?;
        set_guid(&input, &MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        set_guid(&input, &MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        set_u32(
            &input,
            &MF_MT_INTERLACE_MODE,
            MFVideoInterlace_Progressive.0 as u32,
        )?;
        set_u64(&input, &MF_MT_FRAME_SIZE, pack_size(width, height))?;
        set_u64(&input, &MF_MT_FRAME_RATE, pack_rate(rate_num, rate_den))?;
        set_u64(&input, &MF_MT_PIXEL_ASPECT_RATIO, pack_rate(1, 1))?;
        // Media Foundation stores stride as a signed value: positive means the
        // image is top-down, negative bottom-up. RGB32's historical default is
        // bottom-up, so declare a negative stride and fill rows in reverse.
        // Pinning the sign keeps the colour converter from guessing.
        set_u32(
            &input,
            &MF_MT_DEFAULT_STRIDE,
            width.saturating_mul(4).wrapping_neg(),
        )?;

        win("SetInputMediaType", unsafe {
            writer.SetInputMediaType(stream, &input, None::<&IMFAttributes>)
        })?;

        if let (Some(audio_stream), Some(pcm)) = (audio_stream, audio_input.as_ref()) {
            win("SetInputMediaType (audio)", unsafe {
                writer.SetInputMediaType(audio_stream, pcm, None::<&IMFAttributes>)
            })?;
        }

        win("BeginWriting", unsafe { writer.BeginWriting() })?;

        let (audio_rate, audio_channels) = audio
            .map(|spec| (spec.sample_rate, spec.channels))
            .unwrap_or((48_000, 2));

        Ok(Self {
            writer,
            stream,
            audio_stream,
            audio_rate,
            audio_channels,
            audio_frames: 0,
            width,
            height,
            fps,
            frame_index: 0,
            finished: false,
        })
    }

    /// Write one top-down RGBA8 frame.
    pub fn write_frame(&mut self, rgba: &[u8]) -> Result<()> {
        let frame_len = self.width as usize * self.height as usize * 4;
        if rgba.len() != frame_len {
            return Err(anyhow!(
                "expected {} bytes per frame, got {}",
                frame_len,
                rgba.len()
            ));
        }

        let buffer = win("MFCreateMemoryBuffer", unsafe {
            MFCreateMemoryBuffer(frame_len as u32)
        })?;
        let mut data: *mut u8 = std::ptr::null_mut();
        let mut capacity = 0u32;
        win("lock frame buffer", unsafe {
            buffer.Lock(&mut data, Some(&mut capacity), None)
        })?;
        let converted = self.fill_buffer(data, capacity as usize, rgba);
        let _ = unsafe { buffer.Unlock() };
        converted?;

        win("SetCurrentLength", unsafe {
            buffer.SetCurrentLength(frame_len as u32)
        })?;

        let sample = win("MFCreateSample", unsafe { MFCreateSample() })?;
        win("AddBuffer", unsafe { sample.AddBuffer(&buffer) })?;

        let duration = (10_000_000.0 / self.fps).round().max(1.0) as i64;
        let time = (self.frame_index as f64 * 10_000_000.0 / self.fps).round() as i64;
        win("SetSampleTime", unsafe { sample.SetSampleTime(time) })?;
        win("SetSampleDuration", unsafe {
            sample.SetSampleDuration(duration)
        })?;
        win("WriteSample", unsafe {
            self.writer.WriteSample(self.stream, &sample)
        })?;

        self.frame_index += 1;
        Ok(())
    }

    /// Write one block of interleaved stereo `f32` audio in `[-1.0, 1.0]`.
    ///
    /// Samples are converted to 16-bit PCM and timestamped from the running
    /// frame counter, so blocks stay contiguous in the muxed track. A no-op
    /// when the encoder was created without audio.
    pub fn write_audio(&mut self, interleaved: &[f32]) -> Result<()> {
        let Some(stream) = self.audio_stream else {
            return Ok(());
        };
        let channels = self.audio_channels.max(1) as usize;
        let frames = interleaved.len() / channels;
        if frames == 0 {
            return Ok(());
        }

        let byte_len = frames * channels * 2;
        let buffer = win("MFCreateMemoryBuffer", unsafe {
            MFCreateMemoryBuffer(byte_len as u32)
        })?;
        let mut data: *mut u8 = std::ptr::null_mut();
        let mut capacity = 0u32;
        win("lock audio buffer", unsafe {
            buffer.Lock(&mut data, Some(&mut capacity), None)
        })?;
        if data.is_null() || (capacity as usize) < byte_len {
            let _ = unsafe { buffer.Unlock() };
            return Err(anyhow!("Media Foundation audio buffer is too small"));
        }
        unsafe {
            let output = std::slice::from_raw_parts_mut(data, byte_len);
            for (index, value) in interleaved.iter().take(frames * channels).enumerate() {
                let scaled = (value.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                let bytes = scaled.to_le_bytes();
                output[index * 2] = bytes[0];
                output[index * 2 + 1] = bytes[1];
            }
        }
        let _ = unsafe { buffer.Unlock() };

        win("SetCurrentLength (audio)", unsafe {
            buffer.SetCurrentLength(byte_len as u32)
        })?;
        let sample = win("MFCreateSample (audio)", unsafe { MFCreateSample() })?;
        win("AddBuffer (audio)", unsafe { sample.AddBuffer(&buffer) })?;

        let rate = self.audio_rate.max(1) as f64;
        let time = (self.audio_frames as f64 * 10_000_000.0 / rate).round() as i64;
        let duration = (frames as f64 * 10_000_000.0 / rate).round().max(1.0) as i64;
        win("SetSampleTime (audio)", unsafe { sample.SetSampleTime(time) })?;
        win("SetSampleDuration (audio)", unsafe {
            sample.SetSampleDuration(duration)
        })?;
        win("WriteSample (audio)", unsafe {
            self.writer.WriteSample(stream, &sample)
        })?;

        self.audio_frames += frames as u64;
        Ok(())
    }

    /// Finalize the MP4 (writes the index) and release the sink writer.
    pub fn finish(&mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        win("Finalize", unsafe { self.writer.Finalize() })?;
        self.finished = true;
        Ok(())
    }

    /// Convert top-down RGBA rows into the bottom-up BGRA layout RGB32 expects.
    fn fill_buffer(&self, destination: *mut u8, capacity: usize, rgba: &[u8]) -> Result<()> {
        let row_bytes = self.width as usize * 4;
        let frame_len = row_bytes * self.height as usize;
        if destination.is_null() {
            return Err(anyhow!("Media Foundation returned a null frame buffer"));
        }
        if capacity < frame_len {
            return Err(anyhow!(
                "Media Foundation frame buffer is too small: {capacity} < {frame_len}"
            ));
        }

        let output = unsafe { std::slice::from_raw_parts_mut(destination, frame_len) };
        convert_rgba_to_bgra(output, rgba, row_bytes);
        Ok(())
    }
}

/// Convert top-down RGBA8 into bottom-up BGRA8 (the memory layout of
/// `MFVideoFormat_RGB32` with a negative stride). Rows are reversed and the
/// channels swap.
fn convert_rgba_to_bgra(output: &mut [u8], rgba: &[u8], row_bytes: usize) {
    let rows = rgba.len() / row_bytes;
    for y in 0..rows {
        let source = &rgba[y * row_bytes..(y + 1) * row_bytes];
        let target_row = rows - 1 - y;
        let target = &mut output[target_row * row_bytes..(target_row + 1) * row_bytes];
        for (out, pixel) in target.chunks_exact_mut(4).zip(source.chunks_exact(4)) {
            out[0] = pixel[2];
            out[1] = pixel[1];
            out[2] = pixel[0];
            out[3] = 255;
        }
    }
}

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        // Dropping without `finish` (cancellation) leaves a partial file; the
        // export job deletes it. Releasing the sink writer closes the handles.
    }
}

fn create_media_type() -> Result<IMFMediaType> {
    win("MFCreateMediaType", unsafe { MFCreateMediaType() })
}

/// Add the AAC output stream to the sink writer and return its index.
fn add_audio_stream(writer: &IMFSinkWriter, spec: AudioSpec) -> Result<u32> {
    let output = aac_output_type(spec)?;
    win("AddStream (audio)", unsafe { writer.AddStream(&output) })
}

/// Prefer a real AAC encoder output type so Media Foundation fills in every
/// attribute the encoder needs; fall back to a hand-built AAC media type when
/// enumeration fails.
fn aac_output_type(spec: AudioSpec) -> Result<IMFMediaType> {
    if let Ok(types) = unsafe {
        MFTranscodeGetAudioOutputAvailableTypes(
            &MFAudioFormat_AAC,
            MFT_ENUM_FLAG_ALL.0 as u32,
            None::<&IMFAttributes>,
        )
    } {
        if let Some(found) = find_audio_type(&types, spec) {
            return Ok(found);
        }
    }
    fallback_aac_type(spec)
}

fn find_audio_type(types: &IMFCollection, spec: AudioSpec) -> Option<IMFMediaType> {
    let count = unsafe { types.GetElementCount() }.ok()?;
    for index in 0..count {
        let Ok(element) = (unsafe { types.GetElement(index) }) else {
            continue;
        };
        let Ok(media_type) = element.cast::<IMFMediaType>() else {
            continue;
        };
        let rate = unsafe { media_type.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) }.unwrap_or(0);
        let channels = unsafe { media_type.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS) }.unwrap_or(0);
        let bits = unsafe { media_type.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE) }.unwrap_or(0);
        if rate == spec.sample_rate && channels == spec.channels as u32 && bits == 16 {
            return Some(media_type);
        }
    }
    None
}

fn fallback_aac_type(spec: AudioSpec) -> Result<IMFMediaType> {
    let media_type = create_media_type()?;
    set_guid(&media_type, &MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    set_guid(&media_type, &MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
    set_u32(&media_type, &MF_MT_AUDIO_SAMPLES_PER_SECOND, spec.sample_rate)?;
    set_u32(&media_type, &MF_MT_AUDIO_NUM_CHANNELS, spec.channels as u32)?;
    set_u32(&media_type, &MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    set_u32(&media_type, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 24_000)?;
    set_u32(
        &media_type,
        &MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION,
        0x29,
    )?;
    Ok(media_type)
}

/// Interleaved 16-bit PCM at `spec.sample_rate`, matching the sink writer's
/// audio input requirement.
fn pcm_input_type(spec: AudioSpec) -> Result<IMFMediaType> {
    let media_type = create_media_type()?;
    let block_alignment = spec.channels.max(1) as u32 * 2;
    set_guid(&media_type, &MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
    set_guid(&media_type, &MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
    set_u32(&media_type, &MF_MT_AUDIO_SAMPLES_PER_SECOND, spec.sample_rate)?;
    set_u32(&media_type, &MF_MT_AUDIO_NUM_CHANNELS, spec.channels as u32)?;
    set_u32(&media_type, &MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
    set_u32(&media_type, &MF_MT_AUDIO_BLOCK_ALIGNMENT, block_alignment)?;
    set_u32(
        &media_type,
        &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
        spec.sample_rate.saturating_mul(block_alignment),
    )?;
    set_u32(&media_type, &MF_MT_ALL_SAMPLES_INDEPENDENT, 1)?;
    Ok(media_type)
}

fn set_guid(media_type: &IMFMediaType, key: &GUID, value: &GUID) -> Result<()> {
    win("SetGUID", unsafe { media_type.SetGUID(key, value) })
}

fn set_u32(media_type: &IMFMediaType, key: &GUID, value: u32) -> Result<()> {
    win("SetUINT32", unsafe { media_type.SetUINT32(key, value) })
}

fn set_u64(media_type: &IMFMediaType, key: &GUID, value: u64) -> Result<()> {
    win("SetUINT64", unsafe { media_type.SetUINT64(key, value) })
}

fn pack_size(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | height as u64
}

fn pack_rate(numerator: u32, denominator: u32) -> u64 {
    ((numerator as u64) << 32) | denominator as u64
}

/// Express `fps` as a reduced integer ratio. Media Foundation stores frame
/// rates as a 32.32 fixed-point pair.
fn frame_rate(fps: f64) -> (u32, u32) {
    let scaled = (fps.clamp(1.0, 240.0) * 1000.0).round().max(1.0) as u32;
    let divisor = gcd(scaled, 1000);
    (scaled / divisor, 1000 / divisor)
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let remainder = a % b;
        a = b;
        b = remainder;
    }
    a.max(1)
}

/// Probe the Media Foundation encoder catalogue for an HEVC encoder MFT.
///
/// Windows does not include an HEVC encoder out of the box: it arrives with
/// the optional "HEVC Video Extensions" package (or an OEM equivalent). The
/// sink writer chooses the actual encoder, so this only checks that at least
/// one video-encoder MFT advertises an HEVC output type. If enumeration itself
/// fails we assume the encoder may exist and let `AddStream` decide; a real
/// failure is handled by the H.264 fallback in `encoder.rs`.
fn hevc_encoder_available() -> bool {
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_HEVC,
    };
    let mut activates: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    let result = unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_ALL,
            None,
            Some(&output as *const MFT_REGISTER_TYPE_INFO),
            &mut activates,
            &mut count,
        )
    };
    if !activates.is_null() {
        unsafe { CoTaskMemFree(Some(activates as *const core::ffi::c_void)) };
    }
    match result {
        Ok(()) => count > 0,
        Err(_) => true,
    }
}

/// Media Foundation startup is process-wide and reference counted; call it
/// once and leave it running for the lifetime of the app.
fn ensure_platform() -> Result<()> {
    static PLATFORM: OnceLock<Result<(), String>> = OnceLock::new();
    let result = PLATFORM.get_or_init(|| unsafe {
        MFStartup(MF_VERSION, MFSTARTUP_FULL).map_err(|error| error.to_string())
    });
    match result {
        Ok(()) => Ok(()),
        Err(message) => Err(anyhow!(message.clone())),
    }
}

/// COM apartment state is thread-local. Tokio's blocking pool does not
/// initialize COM, so do it here and tolerate a thread that is already set up.
fn ensure_com() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

fn win<T>(context: &str, result: windows::core::Result<T>) -> Result<T> {
    result.map_err(|error| anyhow!("{context}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_rates_reduce_to_integer_ratios() {
        assert_eq!(frame_rate(30.0), (30, 1));
        assert_eq!(frame_rate(60.0), (60, 1));
        assert_eq!(frame_rate(29.97), (2997, 100));
    }

    #[test]
    fn size_packing_matches_media_foundation_layout() {
        assert_eq!(pack_size(1920, 1080), (1920u64 << 32) | 1080);
        assert_eq!(pack_rate(30, 1), (30u64 << 32) | 1);
    }

    #[test]
    fn rgba_converts_to_bottom_up_bgra() {
        let rgba = [
            1, 2, 3, 4, 5, 6, 7, 8, // row 0
            9, 10, 11, 12, 13, 14, 15, 16, // row 1
        ];
        let mut output = [0u8; 16];
        convert_rgba_to_bgra(&mut output, &rgba, 8);
        assert_eq!(
            output,
            [
                11, 10, 9, 255, 15, 14, 13, 255, // row 1 comes first
                3, 2, 1, 255, 7, 6, 5, 255, // row 0 comes last
            ]
        );
    }
}
