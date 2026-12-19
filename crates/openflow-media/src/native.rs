//! Guaranteed H.264/HEVC decode through bundled software decoders.
//!
//! Media Foundation handles MP4/MOV/MKV whenever the OS has the codec
//! installed. This module is the fallback for machines without it (or for
//! combinations Media Foundation cannot read, such as H.264 inside MKV): the
//! demuxers in [`crate::isobmff`] and [`crate::mkv`] expose compressed samples,
//! and [`crate::de265`] / [`crate::h264`] turn them into RGBA frames.
//!
//! Like the Media Foundation path, decoding happens on a single worker thread
//! with a small per-file session cache. A session keeps the decoder positioned
//! so consecutive preview requests can decode forward instead of seeking back
//! to a keyframe every time.

use anyhow::{anyhow, bail, Result};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::OnceLock;
use std::time::Duration;

use crate::decoder::{DecodedImage, MediaInfo};
use crate::de265::{DecodedPicture, HevcDecoder};
use crate::h264::H264Decoder;
use crate::isobmff::{self, Mp4Source, VideoCodec};
use crate::mkv::MkvSource;

const SESSION_LIMIT: usize = 3;
const DECODE_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound on samples read for one request. A long GOP with heavy B-frame
/// reordering can need dozens of samples, but a corrupt timestamp table must
/// not make a preview request hang.
const MAX_READS: usize = 4000;

/// True for the containers the software path understands.
pub fn is_supported_container(path: &Path) -> bool {
    matches!(
        path.extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "mov" | "m4v" | "mkv")
    )
}

enum Demuxer {
    Mp4(Mp4Source),
    Mkv(MkvSource),
}

struct Source {
    demuxer: Demuxer,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: f64,
    duration: f64,
}

impl Source {
    fn open(path: &Path) -> Result<Self> {
        let extension = path
            .extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase());
        let prefer_mkv = matches!(extension.as_deref(), Some("mkv"));

        let mut errors = Vec::new();
        if prefer_mkv {
            match Self::open_mkv(path) {
                Ok(source) => return Ok(source),
                Err(error) => errors.push(error),
            }
            match Self::open_mp4(path) {
                Ok(source) => return Ok(source),
                Err(error) => errors.push(error),
            }
        } else {
            match Self::open_mp4(path) {
                Ok(source) => return Ok(source),
                Err(error) => errors.push(error),
            }
            match Self::open_mkv(path) {
                Ok(source) => return Ok(source),
                Err(error) => errors.push(error),
            }
        }

        Err(errors
            .into_iter()
            .next()
            .unwrap_or_else(|| anyhow!("{} is not a supported video container", path.display())))
    }

    fn open_mp4(path: &Path) -> Result<Self> {
        let source = Mp4Source::open(path)?;
        Ok(Self {
            codec: source.codec().clone(),
            width: source.width(),
            height: source.height(),
            fps: source.fps(),
            duration: source.duration(),
            demuxer: Demuxer::Mp4(source),
        })
    }

    fn open_mkv(path: &Path) -> Result<Self> {
        let source = MkvSource::open(path)?;
        Ok(Self {
            codec: source.codec().clone(),
            width: source.width(),
            height: source.height(),
            fps: source.fps(),
            duration: source.duration(),
            demuxer: Demuxer::Mkv(source),
        })
    }

    fn info(&self) -> MediaInfo {
        MediaInfo {
            width: self.width,
            height: self.height,
            duration: self.duration,
            fps: self.fps,
        }
    }
}

/// Read metadata without spawning ffmpeg. Returns `None` when the file is not
/// one of the supported containers or has no H.264/HEVC track.
pub fn probe(path: &Path) -> Option<MediaInfo> {
    if !is_supported_container(path) {
        return None;
    }
    Source::open(path).ok().map(|source| source.info())
}

struct Request {
    path: PathBuf,
    time: f64,
    max_width: u32,
    reply: Sender<Result<DecodedImage, String>>,
}

static WORKER: OnceLock<Option<Sender<Request>>> = OnceLock::new();

/// Decode one frame without a process or an OS codec.
pub fn decode_frame(path: &Path, time: f64, max_width: u32) -> Result<DecodedImage> {
    if !is_supported_container(path) {
        bail!("{} is not an MP4/MOV/MKV file", path.display());
    }

    let slot = WORKER.get_or_init(start_worker);
    let Some(sender) = slot else {
        return Err(anyhow!("software decoder worker could not start"));
    };

    let (reply, response) = mpsc::channel();
    sender
        .send(Request {
            path: path.to_path_buf(),
            time,
            max_width: max_width.max(1),
            reply,
        })
        .map_err(|_| anyhow!("software decoder worker stopped"))?;

    match response.recv_timeout(DECODE_TIMEOUT) {
        Ok(Ok(frame)) => Ok(frame),
        Ok(Err(message)) => Err(anyhow!(message)),
        Err(_) => Err(anyhow!("software decode timed out")),
    }
}

fn start_worker() -> Option<Sender<Request>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .name("openflow-de265".into())
        .spawn(move || worker_loop(receiver))
        .ok()?;
    Some(sender)
}

fn worker_loop(receiver: Receiver<Request>) {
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
            "bundled software decoder cannot decode {}",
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
                return Err(format!("{error:#}"));
            }
        }
    }

    sessions
        .get_mut(&key)
        .expect("session was just inserted")
        .decode(request.time)
        .map_err(|error| format!("{error:#}"))
}

/// Dispatches to the bundled software decoder for the container's codec.
enum CodecDecoder {
    Hevc(HevcDecoder),
    H264(H264Decoder),
}

impl CodecDecoder {
    fn new(codec: &VideoCodec) -> Result<Self> {
        Ok(match codec {
            VideoCodec::Hevc(_) => Self::Hevc(HevcDecoder::new()?),
            VideoCodec::H264(_) => Self::H264(H264Decoder::new()?),
        })
    }

    fn push_parameter_sets(&mut self, codec: &VideoCodec) -> Result<()> {
        match (self, codec) {
            (Self::Hevc(decoder), VideoCodec::Hevc(config)) => {
                decoder.push_parameter_sets(config)
            }
            (Self::H264(decoder), VideoCodec::H264(config)) => {
                decoder.push_parameter_sets(config)
            }
            _ => bail!("decoder and container codec disagree"),
        }
    }

    fn push_nal(&mut self, nal: &[u8], pts_us: i64) -> Result<()> {
        match self {
            Self::Hevc(decoder) => decoder.push_nal(nal, pts_us),
            Self::H264(decoder) => decoder.push_nal(nal, pts_us),
        }
    }

    fn decode_pending(&mut self, out_width: usize) -> Result<Vec<DecodedPicture>> {
        match self {
            Self::Hevc(decoder) => decoder.decode_pending(out_width),
            Self::H264(decoder) => decoder.decode_pending(out_width),
        }
    }

    fn flush(&mut self, out_width: usize) -> Result<Vec<DecodedPicture>> {
        match self {
            Self::Hevc(decoder) => decoder.flush(out_width),
            Self::H264(decoder) => decoder.flush(out_width),
        }
    }

    fn reset(&mut self) -> Result<()> {
        match self {
            Self::Hevc(decoder) => {
                decoder.reset();
                Ok(())
            }
            Self::H264(decoder) => decoder.reset(),
        }
    }
}

struct Session {
    source: Source,
    codec: VideoCodec,
    decoder: CodecDecoder,
    target_width: u32,
    frame_duration: f64,
    /// Presentation time of the last picture handed to the decoder output.
    /// Requests before this point seek; requests after it decode forward.
    last_time: Option<f64>,
    /// Last returned frame, reused for sub-frame scrubbing jitter.
    last_image: Option<(f64, DecodedImage)>,
    /// MP4: next sample to read in decode order.
    next_sample: u32,
    /// MKV: whether a keyframe has been found since the last seek.
    started: bool,
    /// libde265 rejects new NAL units after end-of-stream, so a flushed
    /// decoder must be reset (via a seek) before the next request.
    flushed: bool,
}

impl Session {
    fn open(path: &Path, target_width: u32) -> Result<Self> {
        let source = Source::open(path)?;
        let codec = source.codec.clone();
        let decoder = CodecDecoder::new(&codec)?;
        let fps = if source.fps > 0.0 { source.fps } else { 30.0 };
        let frame_duration = 1.0 / fps.clamp(1.0, 240.0);

        Ok(Self {
            source,
            codec,
            decoder,
            target_width: target_width.max(1),
            frame_duration,
            last_time: None,
            last_image: None,
            next_sample: 0,
            started: false,
            flushed: false,
        })
    }

    fn decode(&mut self, time: f64) -> Result<DecodedImage> {
        let time = if self.source.duration > 0.0 {
            time.clamp(0.0, self.source.duration)
        } else {
            time.max(0.0)
        };

        let is_mp4 = matches!(self.source.demuxer, Demuxer::Mp4(_));
        if is_mp4 {
            self.decode_mp4(time)
        } else {
            self.decode_mkv(time)
        }
    }

    fn forward_from(&self, time: f64) -> bool {
        match self.last_time {
            Some(last) => {
                time > last + self.frame_duration * 0.5 && time <= last + 1.5
            }
            None => false,
        }
    }

    fn finish(&mut self, picture: DecodedPicture) -> DecodedImage {
        let pts = picture.pts_us as f64 / 1_000_000.0;
        if self.last_time.map_or(true, |last| pts > last) {
            self.last_time = Some(pts);
        }
        let image = DecodedImage {
            width: picture.width,
            height: picture.height,
            rgba: picture.rgba,
        };
        self.last_image = Some((pts, image.clone()));
        image
    }

    fn mp4(&self) -> &Mp4Source {
        match &self.source.demuxer {
            Demuxer::Mp4(source) => source,
            Demuxer::Mkv(_) => unreachable!("mp4 accessor on an MKV session"),
        }
    }

    fn mp4_mut(&mut self) -> &mut Mp4Source {
        match &mut self.source.demuxer {
            Demuxer::Mp4(source) => source,
            Demuxer::Mkv(_) => unreachable!("mp4 accessor on an MKV session"),
        }
    }

    fn mkv_mut(&mut self) -> &mut MkvSource {
        match &mut self.source.demuxer {
            Demuxer::Mkv(source) => source,
            Demuxer::Mp4(_) => unreachable!("mkv accessor on an MP4 session"),
        }
    }

    fn seek_mp4(&mut self, time: f64) -> Result<()> {
        let keyframe = self.mp4().keyframe_at_or_before(time.max(0.0));
        self.next_sample = keyframe;
        self.decoder.reset()?;
        self.decoder.push_parameter_sets(&self.codec)?;
        self.last_time = None;
        self.flushed = false;
        Ok(())
    }

    fn decode_mp4(&mut self, time: f64) -> Result<DecodedImage> {
        let target_index = self.mp4().sample_at_or_before(time);
        let target_pts = self
            .mp4()
            .timing(target_index)
            .map(|timing| timing.pts)
            .unwrap_or(time);
        let target_us = (target_pts * 1_000_000.0).round() as i64;

        if let Some((last_pts, image)) = &self.last_image {
            if (target_pts - *last_pts).abs() < 1e-6 {
                return Ok(image.clone());
            }
        }

        if self.flushed || !self.forward_from(target_pts) {
            self.seek_mp4(target_pts)?;
        }

        let mut best: Option<DecodedPicture> = None;
        let mut first_after: Option<DecodedPicture> = None;
        let mut reads = 0;

        while self.next_sample < self.mp4().sample_count() && reads < MAX_READS {
            let index = self.next_sample;
            let sample = self.mp4_mut().read_sample(index)?;
            self.next_sample += 1;
            reads += 1;

            let sample_pts = self
                .mp4()
                .timing(index)
                .map(|timing| timing.pts)
                .unwrap_or(target_pts);
            let sample_us = (sample_pts * 1_000_000.0).round() as i64;

            for nal in split_sample(&sample, self.codec.length_size(), false)? {
                self.decoder.push_nal(nal, sample_us)?;
            }

            let pictures = self.decoder.decode_pending(self.target_width as usize)?;
            if let Some(last) = pictures.last() {
                self.last_time = Some(last.pts_us as f64 / 1_000_000.0);
            }
            for picture in pictures {
                if picture.pts_us <= target_us {
                    if best
                        .as_ref()
                        .map_or(true, |candidate| picture.pts_us >= candidate.pts_us)
                    {
                        best = Some(picture);
                    }
                } else {
                    if first_after.is_none() {
                        first_after = Some(picture);
                    }
                    if let Some(best) = best {
                        return Ok(self.finish(best));
                    }
                }
            }

            // The requested PTS is well behind the input position and output
            // has caught up; no need to keep reading the rest of the file.
            if best.is_some() && sample_us > target_us + (self.frame_duration * 8.0 * 1e6) as i64
            {
                return Ok(self.finish(best.expect("checked above")));
            }
        }

        self.flushed = true;
        let pictures = self
            .decoder
            .flush(self.target_width as usize)
            .unwrap_or_default();
        for picture in pictures {
            if picture.pts_us <= target_us {
                if best
                    .as_ref()
                    .map_or(true, |candidate| picture.pts_us >= candidate.pts_us)
                {
                    best = Some(picture);
                }
            } else if first_after.is_none() {
                first_after = Some(picture);
            }
        }

        if let Some(picture) = best.or(first_after) {
            return Ok(self.finish(picture));
        }
        bail!("software decoder produced no frame for the requested time")
    }

    fn seek_mkv(&mut self, time: f64) -> Result<()> {
        self.mkv_mut().seek(time.max(0.0))?;
        self.decoder.reset()?;
        self.decoder.push_parameter_sets(&self.codec)?;
        self.started = false;
        self.last_time = None;
        self.flushed = false;
        Ok(())
    }

    fn decode_mkv(&mut self, time: f64) -> Result<DecodedImage> {
        if let Some((last_pts, image)) = &self.last_image {
            if (time - *last_pts).abs() < 1e-3 {
                return Ok(image.clone());
            }
        }

        if self.flushed || !self.forward_from(time) {
            self.seek_mkv(time)?;
        }

        let target_us = (time * 1_000_000.0).round() as i64;
        let mut best: Option<DecodedPicture> = None;
        let mut first_after: Option<DecodedPicture> = None;
        let mut reads = 0;
        let mut skipped = 0;
        let mut retries = 0;

        loop {
            if reads >= MAX_READS {
                break;
            }
            let Some(frame) = self.mkv_mut().next_frame()? else {
                break;
            };
            reads += 1;

            if !self.started {
                if !frame.keyframe {
                    skipped += 1;
                    // The cue landed in a cluster that starts with a
                    // non-keyframe. Step back and try an earlier cluster.
                    if skipped > 120 && retries < 3 && time > 0.0 {
                        retries += 1;
                        let earlier = (time - 5.0 * retries as f64).max(0.0);
                        self.seek_mkv(earlier)?;
                        skipped = 0;
                        reads = 0;
                    }
                    continue;
                }
                self.started = true;

                // The cue pointed at a cluster whose first keyframe is after
                // the requested time; step back to an earlier cluster.
                if frame.pts > time + self.frame_duration && retries < 3 && time > 0.0 {
                    retries += 1;
                    let earlier = (time - 5.0 * retries as f64).max(0.0);
                    self.seek_mkv(earlier)?;
                    skipped = 0;
                    reads = 0;
                    continue;
                }
            }

            let frame_us = (frame.pts * 1_000_000.0).round() as i64;
            for nal in split_sample(&frame.data, self.codec.length_size(), true)? {
                self.decoder.push_nal(nal, frame_us)?;
            }

            let pictures = self.decoder.decode_pending(self.target_width as usize)?;
            if let Some(last) = pictures.last() {
                self.last_time = Some(last.pts_us as f64 / 1_000_000.0);
            }
            for picture in pictures {
                if picture.pts_us <= target_us {
                    if best
                        .as_ref()
                        .map_or(true, |candidate| picture.pts_us >= candidate.pts_us)
                    {
                        best = Some(picture);
                    }
                } else {
                    if first_after.is_none() {
                        first_after = Some(picture);
                    }
                    if let Some(best) = best {
                        return Ok(self.finish(best));
                    }
                }
            }

            if best.is_some() && frame_us > target_us + (self.frame_duration * 12.0 * 1e6) as i64
            {
                return Ok(self.finish(best.expect("checked above")));
            }
        }

        self.flushed = true;
        let pictures = self
            .decoder
            .flush(self.target_width as usize)
            .unwrap_or_default();
        for picture in pictures {
            if picture.pts_us <= target_us {
                if best
                    .as_ref()
                    .map_or(true, |candidate| picture.pts_us >= candidate.pts_us)
                {
                    best = Some(picture);
                }
            } else if first_after.is_none() {
                first_after = Some(picture);
            }
        }

        if let Some(picture) = best.or(first_after) {
            return Ok(self.finish(picture));
        }
        bail!("software decoder produced no frame for the requested time")
    }
}

/// Split a compressed sample into NAL units.
///
/// ISO-BMFF (and, per the Matroska codec mapping, Matroska) uses
/// length-prefixed NALs. A few Matroska muxers emit Annex B instead, so when
/// `annex_b_allowed` is set and the length-prefixed parse does not produce
/// valid NAL units, fall back to start-code splitting.
fn split_sample(data: &[u8], length_size: u8, annex_b_allowed: bool) -> Result<Vec<&[u8]>> {
    if annex_b_allowed {
        if let Ok(nals) = isobmff::split_nals(data, length_size) {
            if nals.iter().all(|nal| nal.len() >= 2) {
                return Ok(nals);
            }
        }
        if data.starts_with(&[0, 0, 1]) || data.starts_with(&[0, 0, 0, 1]) {
            let nals = split_annex_b(data);
            if !nals.is_empty() {
                return Ok(nals);
            }
        }
    }
    isobmff::split_nals(data, length_size)
}

fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut start = None;
    let mut index = 0;

    while index + 2 < data.len() {
        if data[index] == 0 && data[index + 1] == 0 && data[index + 2] == 1 {
            if let Some(begin) = start {
                if index > begin {
                    nals.push(&data[begin..index]);
                }
            }
            index += 3;
            start = Some(index);
        } else {
            index += 1;
        }
    }

    if let Some(begin) = start {
        if begin < data.len() {
            nals.push(&data[begin..]);
        }
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_containers() {
        assert!(is_supported_container(Path::new("clip.MKV")));
        assert!(is_supported_container(Path::new("clip.mp4")));
        assert!(!is_supported_container(Path::new("clip.avi")));
    }

    #[test]
    fn splits_annex_b() {
        let data = [0, 0, 0, 1, 0x40, 1, 2, 0, 0, 1, 0x42, 3];
        let nals = split_annex_b(&data);
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0], &[0x40, 1, 2]);
        assert_eq!(nals[1], &[0x42, 3]);
    }

    #[test]
    fn splits_length_prefixed() {
        let data = [0, 0, 0, 2, 0x40, 1, 0, 0, 0, 1, 0x42];
        let nals = split_sample(&data, 4, false).expect("split");
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0], &[0x40, 1]);
        assert_eq!(nals[1], &[0x42]);
    }

    #[test]
    fn falls_back_to_annex_b_for_mkv() {
        let data = [0, 0, 0, 1, 0x40, 1, 2, 0, 0, 1, 0x42, 3];
        let nals = split_sample(&data, 4, true).expect("split");
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0], &[0x40, 1, 2]);
        assert_eq!(nals[1], &[0x42, 3]);
    }
}
