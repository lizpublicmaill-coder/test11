//! In-process video decoding through Windows Media Foundation.
//!
//! Media Foundation ships with Windows, so MP4/MOV (and, on Windows 10+, MKV)
//! footage can be decoded without an external process. All COM objects
//! live on one worker thread: `IMFSourceReader` is apartment-bound, and keeping
//! it off the caller's thread means the rest of the media crate never needs an
//! `unsafe impl Send`.
//!
//! The source reader is asked for RGB32 frames at the preview size, which lets
//! Media Foundation's video processor handle colour conversion and scaling.
//! When that negotiation fails (unusual pixel formats, missing codecs) the
//! caller falls back to the software decoder in [`crate::native`].

use crate::decoder::DecodedImage;
use anyhow::{anyhow, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::time::Duration;

use windows::core::{GUID, HSTRING};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFSample, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFStartup, MFVideoFormat_RGB32,
    MFSTARTUP_FULL, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM,
    MF_SOURCE_READER_FLAG, MF_VERSION,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

/// Keep at most this many open readers. Each entry is one file at one output
/// width, so a preview and an export of the same clip can coexist.
const SESSION_LIMIT: usize = 6;
const DECODE_TIMEOUT: Duration = Duration::from_secs(30);

struct Request {
    path: PathBuf,
    time: f64,
    max_width: u32,
    reply: Sender<Result<DecodedImage, String>>,
}

static WORKER: OnceLock<Option<Sender<Request>>> = OnceLock::new();

/// Decode one frame at `time` (seconds) without spawning a process.
///
/// Returns an error when Media Foundation cannot open the file or negotiate an
/// RGB output type; callers are expected to fall back to the software decoder.
pub fn decode_frame(path: &Path, time: f64, max_width: u32) -> Result<DecodedImage> {
    let slot = WORKER.get_or_init(start_worker);
    let Some(sender) = slot else {
        return Err(anyhow!("Media Foundation worker could not start"));
    };

    let (reply, response) = mpsc::channel();
    sender
        .send(Request {
            path: path.to_path_buf(),
            time,
            max_width: max_width.max(1),
            reply,
        })
        .map_err(|_| anyhow!("Media Foundation worker stopped"))?;

    match response.recv_timeout(DECODE_TIMEOUT) {
        Ok(Ok(frame)) => Ok(frame),
        Ok(Err(message)) => Err(anyhow!(message)),
        Err(_) => Err(anyhow!("Media Foundation decode timed out")),
    }
}

fn start_worker() -> Option<Sender<Request>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("openflow-mf".into())
        .spawn(move || worker_loop(receiver))
        .ok()?;
    Some(sender)
}

fn worker_loop(receiver: Receiver<Request>) {
    unsafe {
        // The worker owns every COM object it creates, so a single MTA
        // initialization covers all source readers.
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
    }

    let mut sessions: HashMap<(PathBuf, u32), Session> = HashMap::new();
    let mut unsupported: HashSet<PathBuf> = HashSet::new();

    while let Ok(request) = receiver.recv() {
        let result = handle_request(&mut sessions, &mut unsupported, &request);
        let _ = request.reply.send(result);
    }
}

fn handle_request(
    sessions: &mut HashMap<(PathBuf, u32), Session>,
    unsupported: &mut HashSet<PathBuf>,
    request: &Request,
) -> Result<DecodedImage, String> {
    if unsupported.contains(&request.path) {
        return Err(format!(
            "Media Foundation cannot decode {}",
            request.path.display()
        ));
    }

    let key = (request.path.clone(), request.max_width);
    if !sessions.contains_key(&key) {
        match Session::open(&request.path, request.max_width) {
            Ok(session) => {
                if sessions.len() >= SESSION_LIMIT {
                    if let Some(oldest) = sessions.keys().next().cloned() {
                        sessions.remove(&oldest);
                    }
                }
                sessions.insert(key.clone(), session);
            }
            Err(error) => {
                unsupported.insert(request.path.clone());
                return Err(error.to_string());
            }
        }
    }

    sessions
        .get_mut(&key)
        .expect("session was just inserted")
        .decode(request.time)
        .map_err(|error| error.to_string())
}

struct LastFrame {
    ts: i64,
    duration: i64,
    sample: IMFSample,
}

struct Session {
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    stride: i32,
    frame_ticks: i64,
    target_width: u32,
    last: Option<LastFrame>,
}

impl Session {
    fn open(path: &Path, max_width: u32) -> Result<Self> {
        let url = HSTRING::from(path);

        let mut attributes: Option<IMFAttributes> = None;
        win("MFCreateAttributes", unsafe {
            MFCreateAttributes(&mut attributes, 2)
        })?;
        let attributes = attributes.ok_or_else(|| anyhow!("MFCreateAttributes returned null"))?;
        win("enable video processing", unsafe {
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
        })?;
        win("enable advanced video processing", unsafe {
            attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)
        })?;

        let reader = win("MFCreateSourceReaderFromURL", unsafe {
            MFCreateSourceReaderFromURL(&url, &attributes)
        })?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

        let (native_width, native_height) = native_frame_size(&reader, stream)?;
        if native_width == 0 || native_height == 0 {
            return Err(anyhow!(
                "{} reports an empty frame size",
                path.display()
            ));
        }

        let target_width = max_width.max(2).min(native_width);
        let target_height = ((native_height as f64 * target_width as f64 / native_width as f64)
            .round() as u32)
            .max(2);

        // Ask for exactly the preview size so the video processor does the
        // downscale instead of the CPU. Some sources refuse a custom size;
        // retry at native resolution in that case.
        if set_rgb_output(&reader, stream, target_width, target_height).is_err() {
            set_rgb_output(&reader, stream, native_width, native_height).map_err(|error| {
                anyhow!(
                    "Media Foundation cannot produce RGB frames for {}: {error}",
                    path.display()
                )
            })?;
        }

        let output = win("read output media type", unsafe {
            reader.GetCurrentMediaType(stream)
        })?;
        let (mut width, mut height) = (0, 0);
        if let Ok(size) = unsafe { output.GetUINT64(&MF_MT_FRAME_SIZE) } {
            let (w, h) = unpack_size(size);
            width = w;
            height = h;
        }
        if width == 0 {
            width = target_width;
        }
        if height == 0 {
            height = target_height;
        }

        // Positive stride means top-down, negative bottom-up. RGB32's default
        // is bottom-up, so assume a negative stride when the source reader does
        // not report one; `copy_buffer` handles either sign.
        let stride = match unsafe { output.GetUINT32(&MF_MT_DEFAULT_STRIDE) } {
            Ok(0) | Err(_) => -((width as i32) * 4),
            Ok(value) => value as i32,
        };
        let fps = unsafe { output.GetUINT64(&MF_MT_FRAME_RATE) }
            .ok()
            .map(unpack_rate)
            .unwrap_or(30.0);
        let frame_ticks = (10_000_000.0 / fps.max(1.0)).round() as i64;

        Ok(Self {
            reader,
            width,
            height,
            stride,
            frame_ticks: frame_ticks.max(1),
            target_width,
            last: None,
        })
    }

    fn decode(&mut self, time: f64) -> Result<DecodedImage> {
        let frame_ticks = self.frame_ticks;
        let target_ts = (time.max(0.0) * 10_000_000.0).round() as i64;

        // The same frame is often requested twice (preview repaint followed by
        // an export step); reuse it instead of advancing the reader.
        if let Some(last) = &self.last {
            let tolerance = frame_ticks / 2;
            if target_ts >= last.ts.saturating_sub(tolerance)
                && target_ts < last.ts + last.duration.max(frame_ticks)
            {
                return self.sample_to_image(&last.sample);
            }
        }

        let forward = match &self.last {
            Some(last) => target_ts > last.ts && target_ts <= last.ts + frame_ticks * 30,
            None => false,
        };
        let previous = self.last.take();
        if !forward {
            let seek_ts = (target_ts - frame_ticks).max(0);
            let position = PROPVARIANT::from(seek_ts);
            win("seek video", unsafe {
                self.reader
                    .SetCurrentPosition(&GUID::from_u128(0), &position)
            })?;
        }

        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let mut best: Option<LastFrame> = None;

        // Bound the scan so a broken timestamp table cannot hang playback.
        for _ in 0..1200 {
            let mut flags = 0u32;
            let mut sample_ts = 0i64;
            let mut sample: Option<IMFSample> = None;
            win("read video sample", unsafe {
                self.reader.ReadSample(
                    stream,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut sample_ts),
                    Some(&mut sample),
                )
            })?;

            if MF_SOURCE_READER_FLAG(flags as i32).contains(MF_SOURCE_READERF_ENDOFSTREAM) {
                break;
            }
            let Some(sample) = sample else {
                // A stream tick carries no frame; keep reading.
                continue;
            };

            let duration = unsafe { sample.GetSampleDuration() }
                .unwrap_or(frame_ticks)
                .max(1);
            best = Some(LastFrame {
                ts: sample_ts,
                duration,
                sample,
            });

            if sample_ts > target_ts {
                // The seek landed after the requested frame; this is the
                // closest sample available.
                break;
            }
            if sample_ts + duration > target_ts {
                break;
            }
        }

        // Past the end of the stream, show the last decoded frame rather than
        // failing (the caller would otherwise run the software decoder for a
        // frame that does not exist).
        let frame = best
            .or(previous)
            .ok_or_else(|| anyhow!("Media Foundation returned no frame"))?;
        let image = self.sample_to_image(&frame.sample)?;
        self.last = Some(frame);
        Ok(image)
    }

    fn sample_to_image(&self, sample: &IMFSample) -> Result<DecodedImage> {
        let buffer = win("get frame buffer", unsafe {
            sample.ConvertToContiguousBuffer()
        })?;

        let mut data: *mut u8 = std::ptr::null_mut();
        let mut length = 0u32;
        win("lock frame buffer", unsafe {
            buffer.Lock(&mut data, None, Some(&mut length))
        })?;

        let copied = self.copy_buffer(data, length);
        let _ = unsafe { buffer.Unlock() };
        let image = copied?;

        if image.width <= self.target_width {
            Ok(image)
        } else {
            scale_down(image, self.target_width)
        }
    }

    fn copy_buffer(&self, data: *mut u8, length: u32) -> Result<DecodedImage> {
        let width = self.width as usize;
        let height = self.height as usize;
        if data.is_null() || width == 0 || height == 0 {
            return Err(anyhow!("Media Foundation returned an empty frame"));
        }

        let row_bytes = width * 4;
        let stride = self.stride.unsigned_abs() as usize;
        if stride < row_bytes {
            return Err(anyhow!(
                "unexpected frame stride {stride} for width {width}"
            ));
        }
        if length > 0 && (length as usize) < (height - 1) * stride + row_bytes {
            return Err(anyhow!("frame buffer is too small: {length} bytes"));
        }

        let mut rgba = vec![0u8; row_bytes * height];
        for y in 0..height {
            let source_row = if self.stride >= 0 { y } else { height - 1 - y };
            let source = unsafe { data.add(source_row * stride) };
            let destination = unsafe { rgba.as_mut_ptr().add(y * row_bytes) };
            for x in 0..width {
                let pixel = unsafe { source.add(x * 4) };
                let (blue, green, red) =
                    unsafe { (*pixel, *pixel.add(1), *pixel.add(2)) };
                let out = unsafe { destination.add(x * 4) };
                unsafe {
                    *out = red;
                    *out.add(1) = green;
                    *out.add(2) = blue;
                    *out.add(3) = 255;
                }
            }
        }

        Ok(DecodedImage {
            width: width as u32,
            height: height as u32,
            rgba,
        })
    }
}

fn scale_down(image: DecodedImage, target_width: u32) -> Result<DecodedImage> {
    if target_width == 0 || target_width >= image.width {
        return Ok(image);
    }
    let target_height = ((image.height as f64 * target_width as f64 / image.width as f64)
        .round() as u32)
        .max(1);
    let buffer = image::RgbaImage::from_raw(image.width, image.height, image.rgba)
        .ok_or_else(|| anyhow!("frame buffer has an inconsistent size"))?;
    let resized = image::imageops::resize(
        &buffer,
        target_width,
        target_height,
        image::imageops::FilterType::Triangle,
    );
    Ok(DecodedImage {
        width: resized.width(),
        height: resized.height(),
        rgba: resized.into_raw(),
    })
}

fn native_frame_size(reader: &IMFSourceReader, stream: u32) -> Result<(u32, u32)> {
    let native = win("read native media type", unsafe {
        reader.GetNativeMediaType(stream, 0)
    })?;
    if let Ok(size) = unsafe { native.GetUINT64(&MF_MT_FRAME_SIZE) } {
        let (width, height) = unpack_size(size);
        if width > 0 && height > 0 {
            return Ok((width, height));
        }
    }

    let current = win("read current media type", unsafe {
        reader.GetCurrentMediaType(stream)
    })?;
    let size = win("read current frame size", unsafe {
        current.GetUINT64(&MF_MT_FRAME_SIZE)
    })?;
    Ok(unpack_size(size))
}

fn set_rgb_output(
    reader: &IMFSourceReader,
    stream: u32,
    width: u32,
    height: u32,
) -> Result<()> {
    let media_type = win("MFCreateMediaType", unsafe { MFCreateMediaType() })?;
    win("set major type", unsafe {
        media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
    })?;
    win("set video subtype", unsafe {
        media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
    })?;
    win("set output frame size", unsafe {
        media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_size(width, height))
    })?;
    win("set output media type", unsafe {
        reader.SetCurrentMediaType(stream, None, &media_type)
    })
}

fn pack_size(width: u32, height: u32) -> u64 {
    ((width as u64) << 32) | height as u64
}

fn unpack_size(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

fn unpack_rate(packed: u64) -> f64 {
    let numerator = (packed >> 32) as f64;
    let denominator = (packed & 0xFFFF_FFFF) as f64;
    if numerator > 0.0 && denominator > 0.0 {
        numerator / denominator
    } else {
        30.0
    }
}

/// Convert a windows-rs error into `anyhow` without depending on the error
/// type's `Send + Sync` guarantees.
fn win<T>(context: &str, result: windows::core::Result<T>) -> Result<T> {
    result.map_err(|error| anyhow!("{context}: {error}"))
}
