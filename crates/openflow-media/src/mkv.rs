//! Minimal Matroska (MKV) demuxer for H.264 and HEVC.
//!
//! Media Foundation can play MKV on current Windows builds, but it still needs
//! the HEVC decoder extension and refuses some H.264 files. This demuxer reads
//! the compressed frames and codec private data directly so the bundled
//! software decoders can run everywhere. Cues provide keyframe-accurate
//! seeking; files without cues get a lightweight cluster index built on open.

use anyhow::{anyhow, bail, Result};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::isobmff::{parse_avcc, parse_hvcc, VideoCodec};

const ID_EBML: u32 = 0x1A45_DFA3;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_INFO: u32 = 0x1549_A966;
const ID_TIMESTAMP_SCALE: u32 = 0x2AD7_B1;
const ID_DURATION: u32 = 0x4489;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_NUMBER: u32 = 0xD7;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_CODEC_ID: u32 = 0x86;
const ID_CODEC_PRIVATE: u32 = 0x63A2;
const ID_DEFAULT_DURATION: u32 = 0x23E3_83;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXEL_WIDTH: u32 = 0xB0;
const ID_PIXEL_HEIGHT: u32 = 0xBA;
const ID_CUES: u32 = 0x1C53_BB6B;
const ID_CUE_POINT: u32 = 0xBB;
const ID_CUE_TIME: u32 = 0xB3;
const ID_CUE_TRACK_POSITIONS: u32 = 0xB7;
const ID_CUE_CLUSTER_POSITION: u32 = 0xF1;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_TIMESTAMP: u32 = 0xE7;
const ID_SIMPLE_BLOCK: u32 = 0xA3;
const ID_BLOCK_GROUP: u32 = 0xA0;
const ID_BLOCK: u32 = 0xA1;
const ID_BLOCK_DURATION: u32 = 0x9B;
const ID_REFERENCE_BLOCK: u32 = 0xFB;

const TRACK_TYPE_VIDEO: u64 = 1;

#[derive(Debug, Clone)]
struct Cue {
    time_ticks: u64,
    cluster_offset: u64,
}

#[derive(Debug)]
struct TrackInfo {
    number: u64,
    track_type: u64,
    codec_id: String,
    codec_private: Option<Vec<u8>>,
    width: u32,
    height: u32,
    default_duration_ns: Option<u64>,
}

/// One compressed frame in decode order, with its presentation timestamp.
#[derive(Debug, Clone)]
pub struct MkvFrame {
    pub data: Vec<u8>,
    pub pts: f64,
    pub duration: f64,
    pub keyframe: bool,
}

/// A Matroska file opened for sequential frame access with cue-based seeking.
pub struct MkvSource {
    file: File,
    segment_start: u64,
    segment_end: u64,
    track: u64,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: f64,
    duration: f64,
    tick_seconds: f64,
    frame_duration: f64,
    cues: Vec<Cue>,
    cluster_end: u64,
    cluster_timestamp: u64,
    pending: VecDeque<MkvFrame>,
}

impl MkvSource {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)
            .map_err(|error| anyhow!("failed to open {}: {error}", path.display()))?;
        let file_len = file.metadata()?.len();

        let (id, size) = read_element_header(&mut file)?;
        if id != ID_EBML {
            bail!("{} is not a Matroska file", path.display());
        }
        skip_element(&mut file, size, file_len)?;

        let (segment_start, segment_end) = loop {
            let (id, size) = read_element_header(&mut file)?;
            let data_start = file.stream_position()?;
            let data_end = element_end(size, data_start, file_len)?;
            if id == ID_SEGMENT {
                break (data_start, data_end);
            }
            file.seek(SeekFrom::Start(data_end))?;
        };

        let mut timestamp_scale = 1_000_000u64;
        let mut info_duration = None;
        let mut tracks = Vec::new();
        let mut cues = Vec::new();
        let mut position = segment_start;

        while position < segment_end {
            file.seek(SeekFrom::Start(position))?;
            let (id, size) = read_element_header(&mut file)?;
            let data_start = file.stream_position()?;
            let data_end = element_end(size, data_start, segment_end)?;
            match id {
                ID_INFO => {
                    let info = parse_info(&mut file, data_start, data_end)?;
                    timestamp_scale = info.0;
                    info_duration = info.1;
                }
                ID_TRACKS => tracks = parse_tracks(&mut file, data_start, data_end)?,
                ID_CUES => cues = parse_cues(&mut file, data_start, data_end)?,
                _ => {}
            }
            position = data_end;
        }

        let track = tracks
            .into_iter()
            .find(|track| {
                track.track_type == TRACK_TYPE_VIDEO
                    && matches!(
                        track.codec_id.as_str(),
                        "V_MPEG4/ISO/AVC" | "V_MPEGH/ISO/HEVC"
                    )
            })
            .ok_or_else(|| anyhow!("{} has no H.264 or HEVC video track", path.display()))?;

        let codec_private = track
            .codec_private
            .as_deref()
            .ok_or_else(|| anyhow!("Matroska track has no codec private data"))?;
        let codec_private = strip_box_header(codec_private);
        let codec = match track.codec_id.as_str() {
            "V_MPEG4/ISO/AVC" => VideoCodec::H264(parse_avcc(codec_private)?),
            "V_MPEGH/ISO/HEVC" => VideoCodec::Hevc(parse_hvcc(codec_private)?),
            other => bail!("unsupported Matroska codec {other}"),
        };

        let tick_seconds = timestamp_scale as f64 / 1_000_000_000.0;
        let default_duration = track.default_duration_ns.map(|ns| ns as f64 / 1e9);
        let fps = default_duration
            .map(|duration| 1.0 / duration)
            .unwrap_or(30.0)
            .clamp(1.0, 240.0);
        let frame_duration = default_duration.unwrap_or(1.0 / fps);
        let duration = info_duration
            .map(|ticks| ticks * tick_seconds)
            .or_else(|| cues.last().map(|cue| cue.time_ticks as f64 * tick_seconds))
            .unwrap_or(0.0);

        if cues.is_empty() {
            cues = scan_clusters(&mut file, segment_start, segment_end)?;
        }

        file.seek(SeekFrom::Start(segment_start))?;

        Ok(Self {
            file,
            segment_start,
            segment_end,
            track: track.number,
            codec,
            width: track.width,
            height: track.height,
            fps,
            duration,
            tick_seconds,
            frame_duration,
            cues,
            cluster_end: 0,
            cluster_timestamp: 0,
            pending: VecDeque::new(),
        })
    }

    pub fn codec(&self) -> &VideoCodec {
        &self.codec
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    pub fn fps(&self) -> f64 {
        self.fps
    }

    pub fn duration(&self) -> f64 {
        self.duration
    }

    /// Move to the cluster containing (or immediately before) `time`.
    pub fn seek(&mut self, time: f64) -> Result<()> {
        self.pending.clear();
        self.cluster_end = 0;
        if self.cues.is_empty() {
            self.file.seek(SeekFrom::Start(self.segment_start))?;
            return Ok(());
        }
        let ticks = (time.max(0.0) / self.tick_seconds).max(0.0) as u64;
        let cue = self
            .cues
            .iter()
            .rev()
            .find(|cue| cue.time_ticks <= ticks)
            .unwrap_or(&self.cues[0]);
        self.file
            .seek(SeekFrom::Start(self.segment_start + cue.cluster_offset))?;
        Ok(())
    }

    /// Read the next frame for the selected video track.
    pub fn next_frame(&mut self) -> Result<Option<MkvFrame>> {
        if let Some(frame) = self.pending.pop_front() {
            return Ok(Some(frame));
        }

        loop {
            if self.cluster_end == 0 {
                if !self.enter_next_cluster()? {
                    return Ok(None);
                }
            }
            if self.file.stream_position()? >= self.cluster_end {
                self.cluster_end = 0;
                continue;
            }

            let (id, size) = read_element_header(&mut self.file)?;
            let data_start = self.file.stream_position()?;
            let data_end = match size {
                Some(size) => data_start
                    .checked_add(size)
                    .ok_or_else(|| anyhow!("Matroska element size overflows the file"))?,
                None => self.cluster_end,
            };
            if data_end > self.cluster_end {
                bail!("Matroska element crosses its cluster boundary");
            }

            match id {
                ID_TIMESTAMP => {
                    let data = read_bytes(&mut self.file, data_end - data_start)?;
                    self.cluster_timestamp = read_uint(&data)?;
                }
                ID_SIMPLE_BLOCK => {
                    self.read_block(data_start, data_end, None)?;
                }
                ID_BLOCK_GROUP => {
                    self.read_block_group(data_start, data_end)?;
                }
                _ => {}
            }
            self.file.seek(SeekFrom::Start(data_end))?;

            if let Some(frame) = self.pending.pop_front() {
                return Ok(Some(frame));
            }
        }
    }

    fn enter_next_cluster(&mut self) -> Result<bool> {
        loop {
            let position = self.file.stream_position()?;
            if position >= self.segment_end {
                return Ok(false);
            }
            let (id, size) = read_element_header(&mut self.file)?;
            let data_start = self.file.stream_position()?;
            let data_end = element_end(size, data_start, self.segment_end)?;
            if id == ID_CLUSTER {
                self.cluster_end = data_end;
                self.cluster_timestamp = 0;
                return Ok(true);
            }
            self.file.seek(SeekFrom::Start(data_end))?;
        }
    }

    fn read_block(
        &mut self,
        data_start: u64,
        data_end: u64,
        group_keyframe: Option<bool>,
    ) -> Result<()> {
        self.file.seek(SeekFrom::Start(data_start))?;
        let (track, _) = read_vint(&mut self.file)?;
        let relative = read_i16(&mut self.file)?;
        let flags = read_u8(&mut self.file)?;

        if track != self.track {
            return Ok(());
        }

        let keyframe = group_keyframe.unwrap_or(flags & 0x80 != 0);
        let base_ticks = (self.cluster_timestamp as i64 + relative as i64).max(0) as u64;
        let base_pts = base_ticks as f64 * self.tick_seconds;
        let lacing = (flags >> 1) & 0x03;
        let count = match lacing {
            0 => 1,
            _ => read_u8(&mut self.file)? as usize + 1,
        };
        if count == 0 || count > 256 {
            bail!("invalid Matroska lace count {count}");
        }

        let mut sizes = Vec::with_capacity(count);
        match lacing {
            0 => {
                let remaining = data_end
                    .checked_sub(self.file.stream_position()?)
                    .ok_or_else(|| anyhow!("Matroska block header exceeds its size"))?;
                sizes.push(remaining as usize);
            }
            1 => {
                // Xiph lacing: sizes are sums of 255-terminated byte runs.
                for _ in 0..count - 1 {
                    let mut size = 0usize;
                    loop {
                        let byte = read_u8(&mut self.file)?;
                        size = size
                            .checked_add(byte as usize)
                            .ok_or_else(|| anyhow!("Matroska lace size overflow"))?;
                        if byte != 255 {
                            break;
                        }
                    }
                    sizes.push(size);
                }
                let consumed: usize = sizes.iter().sum();
                let remaining = data_end
                    .checked_sub(self.file.stream_position()?)
                    .ok_or_else(|| anyhow!("Matroska Xiph lacing exceeds the block"))?
                    as usize;
                if consumed > remaining {
                    bail!("Matroska Xiph lacing exceeds the block");
                }
                sizes.push(remaining - consumed);
            }
            2 => {
                let remaining = data_end
                    .checked_sub(self.file.stream_position()?)
                    .ok_or_else(|| anyhow!("Matroska fixed lacing exceeds the block"))?
                    as usize;
                let each = remaining / count;
                for _ in 0..count - 1 {
                    sizes.push(each);
                }
                sizes.push(remaining - each * (count - 1));
            }
            _ => {
                // EBML lacing: the first size is unsigned, the rest are deltas.
                let (first, _) = read_vint(&mut self.file)?;
                let mut previous = first as i64;
                sizes.push(previous.max(0) as usize);
                for _ in 1..count {
                    let (raw, length) = read_vint(&mut self.file)?;
                    let bias = (1i64 << (7 * length as i64 - 1)) - 1;
                    previous = (previous + raw as i64 - bias).max(0);
                    sizes.push(previous as usize);
                }
            }
        }

        let remaining = data_end
            .checked_sub(self.file.stream_position()?)
            .ok_or_else(|| anyhow!("Matroska lace headers exceed the block"))?;
        if sizes.iter().map(|size| *size as u64).sum::<u64>() > remaining {
            bail!("Matroska lace sizes exceed the block");
        }

        for (index, size) in sizes.iter().enumerate() {
            let data = read_bytes(&mut self.file, *size as u64)?;
            let duration = self.frame_duration;
            self.pending.push_back(MkvFrame {
                data,
                pts: base_pts + index as f64 * duration,
                duration,
                keyframe,
            });
        }
        Ok(())
    }

    fn read_block_group(&mut self, data_start: u64, data_end: u64) -> Result<()> {
        let mut block: Option<(u64, u64)> = None;
        let mut has_reference = false;
        let mut duration = None;
        let mut position = data_start;

        while position < data_end {
            self.file.seek(SeekFrom::Start(position))?;
            let (id, size) = read_element_header(&mut self.file)?;
            let child_start = self.file.stream_position()?;
            let child_end = element_end(size, child_start, data_end)?;
            match id {
                ID_BLOCK => block = Some((child_start, child_end)),
                ID_REFERENCE_BLOCK => has_reference = true,
                ID_BLOCK_DURATION => {
                    let data = read_bytes(&mut self.file, child_end - child_start)?;
                    duration = Some(read_uint(&data)? as f64 * self.tick_seconds);
                }
                _ => {}
            }
            position = child_end;
        }

        if let Some((start, end)) = block {
            self.read_block(start, end, Some(!has_reference))?;
            if let (Some(duration), Some(frame)) = (duration, self.pending.back_mut()) {
                frame.duration = duration;
            }
        }
        Ok(())
    }
}

fn parse_info(file: &mut File, start: u64, end: u64) -> Result<(u64, Option<f64>)> {
    let mut scale = 1_000_000u64;
    let mut duration = None;
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        match id {
            ID_TIMESTAMP_SCALE => {
                let data = read_bytes(file, data_end - data_start)?;
                scale = read_uint(&data)?.max(1);
            }
            ID_DURATION => {
                let data = read_bytes(file, data_end - data_start)?;
                duration = Some(read_float(&data)?);
            }
            _ => {}
        }
        position = data_end;
    }
    Ok((scale, duration))
}

fn parse_tracks(file: &mut File, start: u64, end: u64) -> Result<Vec<TrackInfo>> {
    let mut tracks = Vec::new();
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        if id == ID_TRACK_ENTRY {
            tracks.push(parse_track_entry(file, data_start, data_end)?);
        }
        position = data_end;
    }
    Ok(tracks)
}

fn parse_track_entry(file: &mut File, start: u64, end: u64) -> Result<TrackInfo> {
    let mut track = TrackInfo {
        number: 0,
        track_type: 0,
        codec_id: String::new(),
        codec_private: None,
        width: 0,
        height: 0,
        default_duration_ns: None,
    };
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        match id {
            ID_TRACK_NUMBER => {
                let data = read_bytes(file, data_end - data_start)?;
                track.number = read_uint(&data)?;
            }
            ID_TRACK_TYPE => {
                let data = read_bytes(file, data_end - data_start)?;
                track.track_type = read_uint(&data)?;
            }
            ID_CODEC_ID => {
                let data = read_bytes(file, data_end - data_start)?;
                track.codec_id = String::from_utf8_lossy(&data).trim_end_matches('\0').to_string();
            }
            ID_CODEC_PRIVATE => {
                track.codec_private = Some(read_bytes(file, data_end - data_start)?);
            }
            ID_DEFAULT_DURATION => {
                let data = read_bytes(file, data_end - data_start)?;
                track.default_duration_ns = Some(read_uint(&data)?);
            }
            ID_VIDEO => {
                let (width, height) = parse_video(file, data_start, data_end)?;
                track.width = width;
                track.height = height;
            }
            _ => {}
        }
        position = data_end;
    }
    Ok(track)
}

fn parse_video(file: &mut File, start: u64, end: u64) -> Result<(u32, u32)> {
    let mut width = 0u32;
    let mut height = 0u32;
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        match id {
            ID_PIXEL_WIDTH => {
                let data = read_bytes(file, data_end - data_start)?;
                width = read_uint(&data)?.min(u32::MAX as u64) as u32;
            }
            ID_PIXEL_HEIGHT => {
                let data = read_bytes(file, data_end - data_start)?;
                height = read_uint(&data)?.min(u32::MAX as u64) as u32;
            }
            _ => {}
        }
        position = data_end;
    }
    Ok((width, height))
}

fn parse_cues(file: &mut File, start: u64, end: u64) -> Result<Vec<Cue>> {
    let mut cues = Vec::new();
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        if id == ID_CUE_POINT {
            if let Some(cue) = parse_cue_point(file, data_start, data_end)? {
                cues.push(cue);
            }
        }
        position = data_end;
    }
    cues.sort_by_key(|cue| cue.time_ticks);
    Ok(cues)
}

fn parse_cue_point(file: &mut File, start: u64, end: u64) -> Result<Option<Cue>> {
    let mut time = None;
    let mut cluster = None;
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        match id {
            ID_CUE_TIME => {
                let data = read_bytes(file, data_end - data_start)?;
                time = Some(read_uint(&data)?);
            }
            ID_CUE_TRACK_POSITIONS => {
                cluster = parse_cue_positions(file, data_start, data_end)?;
            }
            _ => {}
        }
        position = data_end;
    }
    Ok(match (time, cluster) {
        (Some(time_ticks), Some(cluster_offset)) => Some(Cue {
            time_ticks,
            cluster_offset,
        }),
        _ => None,
    })
}

fn parse_cue_positions(file: &mut File, start: u64, end: u64) -> Result<Option<u64>> {
    let mut cluster = None;
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        if id == ID_CUE_CLUSTER_POSITION {
            let data = read_bytes(file, data_end - data_start)?;
            cluster = Some(read_uint(&data)?);
        }
        position = data_end;
    }
    Ok(cluster)
}

/// Build a cluster index for files that do not carry a Cues element.
fn scan_clusters(file: &mut File, start: u64, end: u64) -> Result<Vec<Cue>> {
    let mut cues = Vec::new();
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        if id == ID_CLUSTER {
            if let Some(time_ticks) = cluster_timestamp(file, data_start, data_end)? {
                cues.push(Cue {
                    time_ticks,
                    cluster_offset: position - start,
                });
            }
        }
        position = data_end;
    }
    Ok(cues)
}

fn cluster_timestamp(file: &mut File, start: u64, end: u64) -> Result<Option<u64>> {
    let mut position = start;
    while position < end {
        file.seek(SeekFrom::Start(position))?;
        let (id, size) = read_element_header(file)?;
        let data_start = file.stream_position()?;
        let data_end = element_end(size, data_start, end)?;
        if id == ID_TIMESTAMP {
            let data = read_bytes(file, data_end - data_start)?;
            return Ok(Some(read_uint(&data)?));
        }
        position = data_end;
    }
    Ok(None)
}

fn element_end(size: Option<u64>, data_start: u64, container_end: u64) -> Result<u64> {
    match size {
        Some(size) => {
            let end = data_start
                .checked_add(size)
                .ok_or_else(|| anyhow!("Matroska element size overflows the file"))?;
            Ok(end.min(container_end))
        }
        None => Ok(container_end),
    }
}

fn skip_element(file: &mut File, size: Option<u64>, container_end: u64) -> Result<()> {
    let data_start = file.stream_position()?;
    let end = element_end(size, data_start, container_end)?;
    file.seek(SeekFrom::Start(end))?;
    Ok(())
}

fn read_element_header(reader: &mut impl Read) -> Result<(u32, Option<u64>)> {
    let id = read_id(reader)?;
    let size = read_size(reader)?;
    Ok((id, size))
}

fn read_id(reader: &mut impl Read) -> Result<u32> {
    let first = read_u8(reader)?;
    let length = first.leading_zeros() as usize + 1;
    if length > 4 {
        bail!("invalid EBML element id");
    }
    let mut id = first as u32;
    for _ in 1..length {
        id = (id << 8) | read_u8(reader)? as u32;
    }
    Ok(id)
}

fn read_size(reader: &mut impl Read) -> Result<Option<u64>> {
    let first = read_u8(reader)?;
    let length = first.leading_zeros() as usize + 1;
    if length > 8 {
        bail!("invalid EBML element size");
    }
    let mut value = (first as u64) & ((1u64 << (8 - length)) - 1);
    for _ in 1..length {
        value = (value << 8) | read_u8(reader)? as u64;
    }
    let all_ones = value == (1u64 << (7 * length)) - 1;
    Ok(if all_ones { None } else { Some(value) })
}

fn read_vint(reader: &mut impl Read) -> Result<(u64, usize)> {
    let first = read_u8(reader)?;
    let length = first.leading_zeros() as usize + 1;
    if length > 8 {
        bail!("invalid EBML variable integer");
    }
    let mut value = (first as u64) & ((1u64 << (8 - length)) - 1);
    for _ in 1..length {
        value = (value << 8) | read_u8(reader)? as u64;
    }
    Ok((value, length))
}

fn read_u8(reader: &mut impl Read) -> Result<u8> {
    let mut byte = [0u8; 1];
    reader.read_exact(&mut byte)?;
    Ok(byte[0])
}

fn read_i16(reader: &mut impl Read) -> Result<i16> {
    let mut bytes = [0u8; 2];
    reader.read_exact(&mut bytes)?;
    Ok(i16::from_be_bytes(bytes))
}

fn read_bytes(reader: &mut impl Read, length: u64) -> Result<Vec<u8>> {
    if length > 64 * 1024 * 1024 {
        bail!("Matroska element is unexpectedly large");
    }
    let mut data = vec![0u8; length as usize];
    reader.read_exact(&mut data)?;
    Ok(data)
}

fn read_uint(data: &[u8]) -> Result<u64> {
    if data.len() > 8 {
        bail!("Matroska integer is longer than 8 bytes");
    }
    Ok(data
        .iter()
        .fold(0u64, |value, byte| (value << 8) | *byte as u64))
}

fn read_float(data: &[u8]) -> Result<f64> {
    match data.len() {
        4 => Ok(f32::from_be_bytes(data.try_into().expect("4 bytes")) as f64),
        8 => Ok(f64::from_be_bytes(data.try_into().expect("8 bytes"))),
        _ => bail!("invalid Matroska float size {}", data.len()),
    }
}

/// Matroska stores codec private data without a box header, but some muxers
/// leave the `avcC`/`hvcC` header in place. Strip it when present.
fn strip_box_header(data: &[u8]) -> &[u8] {
    if data.len() > 8 {
        let size = u32::from_be_bytes(data[0..4].try_into().expect("4 bytes")) as usize;
        let kind = &data[4..8];
        if (kind == b"avcC" || kind == b"hvcC") && size == data.len() {
            return &data[8..];
        }
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn reads_ebml_ids_and_sizes() {
        let mut cursor = Cursor::new(vec![0x1A, 0x45, 0xDF, 0xA3, 0x84, 1, 2, 3, 4]);
        let (id, size) = read_element_header(&mut cursor).unwrap();
        assert_eq!(id, ID_EBML);
        assert_eq!(size, Some(4));
    }

    #[test]
    fn reads_unknown_size() {
        let mut cursor = Cursor::new(vec![0xFF]);
        assert_eq!(read_size(&mut cursor).unwrap(), None);
    }

    #[test]
    fn reads_vint_numbers() {
        let mut cursor = Cursor::new(vec![0x81, 0x40, 0x7F]);
        assert_eq!(read_vint(&mut cursor).unwrap(), (1, 1));
        assert_eq!(read_vint(&mut cursor).unwrap(), (127, 2));
    }

    #[test]
    fn parses_integers_and_floats() {
        assert_eq!(read_uint(&[0x01, 0x02]).unwrap(), 258);
        assert_eq!(read_float(&1.5f32.to_be_bytes()).unwrap(), 1.5);
        assert_eq!(read_float(&2.5f64.to_be_bytes()).unwrap(), 2.5);
    }

    #[test]
    fn strips_optional_box_headers() {
        let mut data = Vec::new();
        data.extend_from_slice(&12u32.to_be_bytes());
        data.extend_from_slice(b"avcC");
        data.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(strip_box_header(&data), &[1, 2, 3, 4]);
        assert_eq!(strip_box_header(&[1, 2, 3, 4]), &[1, 2, 3, 4]);
    }
}
