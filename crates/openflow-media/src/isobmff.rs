//! Minimal ISO base media (MP4/MOV) demuxer for H.264 and HEVC.
//!
//! Media Foundation already demuxes and decodes MP4/MOV when the OS codec is
//! installed. This module exists for the guaranteed-HEVC path: it exposes the
//! compressed samples and the codec configuration (SPS/PPS/VPS) that the
//! software decoder needs, independent of the Windows codec pack.
//!
//! Only the boxes required for sample access are parsed. Fragmented files
//! (`moof`/`mvex`) are rejected because their samples live outside `moov`.

use anyhow::{anyhow, bail, Result};
use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// H.264 decoder configuration from an `avcC` box.
#[derive(Debug, Clone)]
pub struct AvcConfig {
    /// Bytes per NAL length prefix (1, 2 or 4).
    pub length_size: u8,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

/// HEVC decoder configuration from an `hvcC` box.
#[derive(Debug, Clone)]
pub struct HevcConfig {
    /// Bytes per NAL length prefix (1, 2 or 4).
    pub length_size: u8,
    pub vps: Vec<Vec<u8>>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub enum VideoCodec {
    H264(AvcConfig),
    Hevc(HevcConfig),
}

impl VideoCodec {
    /// Bytes per NAL length prefix used by the container's samples.
    pub fn length_size(&self) -> u8 {
        match self {
            VideoCodec::H264(config) => config.length_size,
            VideoCodec::Hevc(config) => config.length_size,
        }
    }
}

/// Presentation timing for one sample, in seconds.
#[derive(Debug, Clone, Copy)]
pub struct SampleTiming {
    pub pts: f64,
    pub duration: f64,
    pub keyframe: bool,
}

#[derive(Debug, Clone, Copy)]
struct SampleLocation {
    offset: u64,
    size: u32,
}

struct TrackData {
    codec: VideoCodec,
    width: u32,
    height: u32,
    duration: f64,
    timings: Vec<SampleTiming>,
    samples: Vec<SampleLocation>,
}

/// An MP4/MOV video track opened for sample access.
pub struct Mp4Source {
    file: File,
    codec: VideoCodec,
    width: u32,
    height: u32,
    fps: f64,
    duration: f64,
    timings: Vec<SampleTiming>,
    samples: Vec<SampleLocation>,
    /// `(pts, sample index)` sorted by presentation time.
    presentation: Vec<(f64, u32)>,
}

impl Mp4Source {
    /// Open the first H.264 or HEVC video track.
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)
            .map_err(|error| anyhow!("failed to open {}: {error}", path.display()))?;
        let file_len = file.metadata()?.len();
        let moov = read_moov(&mut file, file_len)?;
        if find_child(&moov, b"mvex").is_some() {
            bail!("fragmented MP4/MOV is not supported by the software decoder");
        }

        let mut first_error = None;
        for (kind, payload) in boxes(&moov) {
            if kind != b"trak" {
                continue;
            }
            match parse_trak(payload) {
                Ok(Some(track)) => return Self::from_track(file, track),
                Ok(None) => {}
                Err(error) => first_error = first_error.or(Some(error)),
            }
        }

        match first_error {
            Some(error) => Err(error.context(format!(
                "{} has no usable H.264 or HEVC video track",
                path.display()
            ))),
            None => bail!("{} has no H.264 or HEVC video track", path.display()),
        }
    }

    fn from_track(file: File, track: TrackData) -> Result<Self> {
        let sample_count = track.timings.len();
        let fps = if track.duration > 0.0 {
            sample_count as f64 / track.duration
        } else {
            let average =
                track.timings.iter().map(|timing| timing.duration).sum::<f64>() / sample_count as f64;
            if average > 0.0 {
                1.0 / average
            } else {
                30.0
            }
        };

        let mut presentation: Vec<(f64, u32)> = track
            .timings
            .iter()
            .enumerate()
            .map(|(index, timing)| (timing.pts, index as u32))
            .collect();
        presentation.sort_by(|a, b| a.0.total_cmp(&b.0));

        Ok(Self {
            file,
            codec: track.codec,
            width: track.width,
            height: track.height,
            fps: fps.clamp(1.0, 240.0),
            duration: track.duration,
            timings: track.timings,
            samples: track.samples,
            presentation,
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

    pub fn sample_count(&self) -> u32 {
        self.timings.len() as u32
    }

    pub fn timing(&self, index: u32) -> Option<SampleTiming> {
        self.timings.get(index as usize).copied()
    }

    /// Read one sample in decode order. The bytes are length-prefixed NAL units
    /// using the codec configuration's `length_size`.
    pub fn read_sample(&mut self, index: u32) -> Result<Vec<u8>> {
        let location = self
            .samples
            .get(index as usize)
            .copied()
            .ok_or_else(|| anyhow!("MP4 sample {index} is out of range"))?;
        if location.size > 64 * 1024 * 1024 {
            bail!("MP4 sample {index} is unexpectedly large");
        }
        let mut data = vec![0u8; location.size as usize];
        self.file.seek(SeekFrom::Start(location.offset))?;
        self.file.read_exact(&mut data)?;
        Ok(data)
    }

    /// The sample whose presentation time is closest to, but not after, `time`.
    pub fn sample_at_or_before(&self, time: f64) -> u32 {
        let position = self
            .presentation
            .partition_point(|(pts, _)| *pts <= time);
        self.presentation
            .get(position.saturating_sub(1))
            .map(|(_, index)| *index)
            .unwrap_or(0)
    }

    /// The last keyframe at or before `time`, in decode order. Decoding from
    /// here is enough to reach the requested frame.
    pub fn keyframe_at_or_before(&self, time: f64) -> u32 {
        let mut best = 0;
        for (index, timing) in self.timings.iter().enumerate() {
            if timing.keyframe && timing.pts <= time {
                best = index as u32;
            }
        }
        best
    }
}

fn parse_trak(payload: &[u8]) -> Result<Option<TrackData>> {
    let mdia = match find_child(payload, b"mdia") {
        Some(mdia) => mdia,
        None => return Ok(None),
    };
    let hdlr = child(mdia, b"hdlr")?;
    if hdlr.get(8..12) != Some(b"vide") {
        return Ok(None);
    }

    let mdhd = child(mdia, b"mdhd")?;
    let (timescale, duration_ticks) = parse_mdhd(mdhd)?;
    let stbl = child(child(mdia, b"minf")?, b"stbl")?;
    let stsd = child(stbl, b"stsd")?;
    let Some((codec, width, height)) = parse_stsd(stsd)? else {
        return Ok(None);
    };

    let sizes = parse_sample_sizes(stbl)?;
    let chunks = parse_chunks(stbl)?;
    let stsc = parse_stsc(child(stbl, b"stsc")?)?;
    let samples = map_samples(&chunks, &stsc, &sizes);
    if samples.is_empty() {
        bail!("video track has no samples");
    }

    let timings = build_timings(stbl, timescale, samples.len())?;
    let duration = if duration_ticks > 0 {
        duration_ticks as f64 / timescale as f64
    } else {
        timings
            .iter()
            .map(|timing| timing.pts + timing.duration)
            .fold(0.0, f64::max)
    };

    Ok(Some(TrackData {
        codec,
        width,
        height,
        duration,
        timings,
        samples,
    }))
}

fn parse_mdhd(payload: &[u8]) -> Result<(u32, u64)> {
    let version = *payload
        .first()
        .ok_or_else(|| anyhow!("mdhd box is empty"))?;
    if version == 1 {
        let timescale = be_u32(payload, 20)?.max(1);
        let duration = be_u64(payload, 24)?;
        Ok((timescale, duration))
    } else {
        let timescale = be_u32(payload, 12)?.max(1);
        let duration = be_u32(payload, 16)? as u64;
        Ok((timescale, duration))
    }
}

fn parse_stsd(payload: &[u8]) -> Result<Option<(VideoCodec, u32, u32)>> {
    if payload.len() < 8 {
        bail!("stsd box is too small");
    }
    for (format, entry) in boxes(&payload[8..]) {
        if entry.len() < 78 {
            continue;
        }
        let width = be_u16(entry, 24)? as u32;
        let height = be_u16(entry, 26)? as u32;
        let children = &entry[78..];
        match format {
            b"avc1" | b"avc3" => {
                let avcc = child(children, b"avcC")?;
                return Ok(Some((VideoCodec::H264(parse_avcc(avcc)?), width, height)));
            }
            b"hvc1" | b"hev1" => {
                let hvcc = child(children, b"hvcC")?;
                return Ok(Some((VideoCodec::Hevc(parse_hvcc(hvcc)?), width, height)));
            }
            _ => {}
        }
    }
    Ok(None)
}

fn parse_sample_sizes(stbl: &[u8]) -> Result<Vec<u32>> {
    if let Some(stsz) = find_child(stbl, b"stsz") {
        let sample_size = be_u32(stsz, 4)?;
        let count = be_u32(stsz, 8)? as usize;
        if count > 100_000_000 {
            bail!("MP4 sample count is implausibly large");
        }
        if sample_size != 0 {
            return Ok(vec![sample_size; count]);
        }
        if stsz.len() < 12 + count * 4 {
            bail!("stsz box is truncated");
        }
        return Ok((0..count)
            .map(|index| be_u32(stsz, 12 + index * 4).unwrap_or(0))
            .collect());
    }

    let stz2 = child(stbl, b"stz2")?;
    let field_size = *stz2
        .get(7)
        .ok_or_else(|| anyhow!("stz2 box is too small"))?;
    let count = be_u32(stz2, 8)? as usize;
    if count > 100_000_000 {
        bail!("MP4 sample count is implausibly large");
    }
    let mut sizes = Vec::with_capacity(count);
    match field_size {
        4 => {
            if stz2.len() < 12 + count.div_ceil(2) {
                bail!("stz2 box is truncated");
            }
            for index in 0..count {
                let byte = stz2[12 + index / 2];
                sizes.push(if index % 2 == 0 {
                    (byte >> 4) as u32
                } else {
                    (byte & 0x0F) as u32
                });
            }
        }
        8 => {
            if stz2.len() < 12 + count {
                bail!("stz2 box is truncated");
            }
            sizes.extend(stz2[12..12 + count].iter().map(|byte| *byte as u32));
        }
        16 => {
            if stz2.len() < 12 + count * 2 {
                bail!("stz2 box is truncated");
            }
            for index in 0..count {
                sizes.push(be_u16(stz2, 12 + index * 2)? as u32);
            }
        }
        other => bail!("unsupported stz2 field size {other}"),
    }
    Ok(sizes)
}

fn parse_stsc(payload: &[u8]) -> Result<Vec<(u32, u32)>> {
    let count = be_u32(payload, 4)? as usize;
    if payload.len() < 8 + count * 12 {
        bail!("stsc box is truncated");
    }
    Ok((0..count)
        .map(|index| {
            let base = 8 + index * 12;
            (
                be_u32(payload, base).unwrap_or(0),
                be_u32(payload, base + 4).unwrap_or(0),
            )
        })
        .collect())
}

fn parse_chunks(stbl: &[u8]) -> Result<Vec<u64>> {
    if let Some(stco) = find_child(stbl, b"stco") {
        let count = be_u32(stco, 4)? as usize;
        if stco.len() < 8 + count * 4 {
            bail!("stco box is truncated");
        }
        return Ok((0..count)
            .map(|index| be_u32(stco, 8 + index * 4).unwrap_or(0) as u64)
            .collect());
    }
    if let Some(co64) = find_child(stbl, b"co64") {
        let count = be_u32(co64, 4)? as usize;
        if co64.len() < 8 + count * 8 {
            bail!("co64 box is truncated");
        }
        return Ok((0..count)
            .map(|index| be_u64(co64, 8 + index * 8).unwrap_or(0))
            .collect());
    }
    bail!("video track has no chunk offsets")
}

fn map_samples(chunks: &[u64], stsc: &[(u32, u32)], sizes: &[u32]) -> Vec<SampleLocation> {
    let mut samples = Vec::with_capacity(sizes.len());
    let mut index = 0usize;
    for (chunk_index, chunk_offset) in chunks.iter().enumerate() {
        let chunk_number = chunk_index as u32 + 1;
        let per_chunk = stsc
            .iter()
            .rev()
            .find(|(first_chunk, _)| *first_chunk <= chunk_number)
            .map(|(_, samples_per_chunk)| *samples_per_chunk)
            .unwrap_or(0);
        let mut cursor = *chunk_offset;
        for _ in 0..per_chunk {
            if index >= sizes.len() {
                return samples;
            }
            samples.push(SampleLocation {
                offset: cursor,
                size: sizes[index],
            });
            cursor += sizes[index] as u64;
            index += 1;
        }
    }
    samples
}

fn build_timings(stbl: &[u8], timescale: u32, count: usize) -> Result<Vec<SampleTiming>> {
    let stts = child(stbl, b"stts")?;
    let entry_count = be_u32(stts, 4)? as usize;
    if stts.len() < 8 + entry_count * 8 {
        bail!("stts box is truncated");
    }

    let mut dts = Vec::with_capacity(count);
    let mut time = 0u64;
    for entry in 0..entry_count {
        if dts.len() >= count {
            break;
        }
        let base = 8 + entry * 8;
        let samples = be_u32(stts, base)?;
        let delta = be_u32(stts, base + 4)?;
        for _ in 0..samples {
            if dts.len() >= count {
                break;
            }
            dts.push((time, delta));
            time += delta as u64;
        }
    }
    while dts.len() < count {
        dts.push((time, 0));
    }

    let mut offsets = vec![0i64; count];
    if let Some(ctts) = find_child(stbl, b"ctts") {
        let entries = be_u32(ctts, 4)? as usize;
        if ctts.len() < 8 + entries * 8 {
            bail!("ctts box is truncated");
        }
        let mut index = 0usize;
        for entry in 0..entries {
            if index >= count {
                break;
            }
            let base = 8 + entry * 8;
            let samples = be_u32(ctts, base)?;
            let offset = be_u32(ctts, base + 4)? as i32 as i64;
            for _ in 0..samples {
                if index >= count {
                    break;
                }
                offsets[index] = offset;
                index += 1;
            }
        }
    }

    let sync: Option<HashSet<u32>> = match find_child(stbl, b"stss") {
        Some(stss) => {
            let entries = be_u32(stss, 4)? as usize;
            if stss.len() < 8 + entries * 4 {
                bail!("stss box is truncated");
            }
            Some(
                (0..entries)
                    .filter_map(|index| be_u32(stss, 8 + index * 4).ok())
                    .collect(),
            )
        }
        None => None,
    };

    let scale = timescale.max(1) as f64;
    Ok((0..count)
        .map(|index| {
            let pts = (dts[index].0 as i64 + offsets[index]) as f64 / scale;
            SampleTiming {
                pts,
                duration: dts[index].1 as f64 / scale,
                keyframe: sync
                    .as_ref()
                    .map(|set| set.contains(&(index as u32 + 1)))
                    .unwrap_or(true),
            }
        })
        .collect())
}

/// Parse an `avcC` payload (the MP4 box body or Matroska CodecPrivate).
pub(crate) fn parse_avcc(payload: &[u8]) -> Result<AvcConfig> {
    if payload.len() < 7 {
        bail!("avcC box is too small");
    }
    let length_size = (payload[4] & 0x03) + 1;
    let sps_count = (payload[5] & 0x1F) as usize;
    let mut position = 6usize;
    let mut sps = Vec::new();
    let mut pps = Vec::new();

    for _ in 0..sps_count {
        let len = be_u16(payload, position)? as usize;
        position += 2;
        sps.push(
            payload
                .get(position..position + len)
                .ok_or_else(|| anyhow!("truncated avcC SPS"))?
                .to_vec(),
        );
        position += len;
    }

    let pps_count = *payload
        .get(position)
        .ok_or_else(|| anyhow!("truncated avcC PPS count"))? as usize;
    position += 1;
    for _ in 0..pps_count {
        let len = be_u16(payload, position)? as usize;
        position += 2;
        pps.push(
            payload
                .get(position..position + len)
                .ok_or_else(|| anyhow!("truncated avcC PPS"))?
                .to_vec(),
        );
        position += len;
    }

    if sps.is_empty() || pps.is_empty() {
        bail!("avcC box is missing SPS or PPS");
    }
    Ok(AvcConfig {
        length_size,
        sps,
        pps,
    })
}

pub(crate) fn parse_hvcc(payload: &[u8]) -> Result<HevcConfig> {
    if payload.len() < 23 {
        bail!("hvcC box is too small");
    }
    let length_size = (payload[21] & 0x03) + 1;
    let array_count = payload[22] as usize;
    let mut position = 23usize;
    let mut vps = Vec::new();
    let mut sps = Vec::new();
    let mut pps = Vec::new();

    for _ in 0..array_count {
        let header = *payload
            .get(position)
            .ok_or_else(|| anyhow!("truncated hvcC NAL array"))?;
        position += 1;
        let nal_type = header & 0x3F;
        let count = be_u16(payload, position)? as usize;
        position += 2;
        for _ in 0..count {
            let len = be_u16(payload, position)? as usize;
            position += 2;
            let nal = payload
                .get(position..position + len)
                .ok_or_else(|| anyhow!("truncated hvcC NAL unit"))?
                .to_vec();
            position += len;
            match nal_type {
                32 => vps.push(nal),
                33 => sps.push(nal),
                34 => pps.push(nal),
                _ => {}
            }
        }
    }

    if sps.is_empty() || pps.is_empty() {
        bail!("hvcC box is missing SPS or PPS");
    }
    Ok(HevcConfig {
        length_size,
        vps,
        sps,
        pps,
    })
}

/// Split a length-prefixed sample into raw NAL units.
pub fn split_nals(sample: &[u8], length_size: u8) -> Result<Vec<&[u8]>> {
    if !matches!(length_size, 1 | 2 | 4) {
        bail!("unsupported NAL length size {length_size}");
    }
    let mut nals = Vec::new();
    let mut position = 0usize;
    while position < sample.len() {
        if sample.len() - position < length_size as usize {
            bail!("truncated NAL length prefix");
        }
        let len = match length_size {
            1 => sample[position] as usize,
            2 => be_u16(sample, position)? as usize,
            _ => be_u32(sample, position)? as usize,
        };
        position += length_size as usize;
        let nal = sample
            .get(position..position + len)
            .ok_or_else(|| anyhow!("truncated NAL unit"))?;
        if !nal.is_empty() {
            nals.push(nal);
        }
        position += len;
    }
    Ok(nals)
}

/// Read the first `moov` box payload, skipping other top-level boxes.
fn read_moov(file: &mut File, file_len: u64) -> Result<Vec<u8>> {
    let mut position = 0u64;
    while position + 8 <= file_len {
        file.seek(SeekFrom::Start(position))?;
        let header = read_box_header(file)?;
        let size = if header.size == 0 {
            file_len - position
        } else {
            header.size
        };
        if size < header.header_len || position + size > file_len {
            bail!("invalid MP4 box at offset {position}");
        }
        if &header.kind == b"moov" {
            let payload_len = (size - header.header_len) as usize;
            if payload_len > 64 * 1024 * 1024 {
                bail!("moov box is unexpectedly large");
            }
            let mut moov = vec![0u8; payload_len];
            file.read_exact(&mut moov)?;
            return Ok(moov);
        }
        position += size;
    }
    bail!("MP4 file has no moov box")
}

struct BoxHeader {
    kind: [u8; 4],
    size: u64,
    header_len: u64,
}

fn read_box_header(reader: &mut impl Read) -> Result<BoxHeader> {
    let mut raw = [0u8; 8];
    reader.read_exact(&mut raw)?;
    let size32 = u32::from_be_bytes(raw[0..4].try_into().expect("4 bytes"));
    let kind: [u8; 4] = raw[4..8].try_into().expect("4 bytes");
    let (size, header_len) = match size32 {
        0 => (0, 8),
        1 => {
            let mut large = [0u8; 8];
            reader.read_exact(&mut large)?;
            (u64::from_be_bytes(large), 16)
        }
        size => (size as u64, 8),
    };
    if size != 0 && size < header_len {
        bail!("invalid MP4 box size {size}");
    }
    Ok(BoxHeader {
        kind,
        size,
        header_len,
    })
}

fn boxes(data: &[u8]) -> BoxIter<'_> {
    BoxIter { data, position: 0 }
}

struct BoxIter<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> Iterator for BoxIter<'a> {
    type Item = (&'a [u8; 4], &'a [u8]);

    fn next(&mut self) -> Option<Self::Item> {
        let rest = self.data.get(self.position..)?;
        if rest.len() < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes(rest[0..4].try_into().ok()?);
        let kind: &[u8; 4] = rest[4..8].try_into().ok()?;
        let (size, header_len) = match size32 {
            0 => (rest.len(), 8usize),
            1 => {
                if rest.len() < 16 {
                    return None;
                }
                (
                    u64::from_be_bytes(rest[8..16].try_into().ok()?) as usize,
                    16usize,
                )
            }
            size => (size as usize, 8usize),
        };
        if size < header_len || size > rest.len() {
            return None;
        }
        let payload = &rest[header_len..size];
        self.position += size;
        Some((kind, payload))
    }
}

fn find_child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data)
        .find(|(candidate, _)| *candidate == kind)
        .map(|(_, payload)| payload)
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Result<&'a [u8]> {
    find_child(data, kind)
        .ok_or_else(|| anyhow!("missing {} box", String::from_utf8_lossy(kind)))
}

fn be_u16(data: &[u8], offset: usize) -> Result<u16> {
    let bytes = data
        .get(offset..offset + 2)
        .ok_or_else(|| anyhow!("unexpected end of MP4 data"))?;
    Ok(u16::from_be_bytes(bytes.try_into().expect("2 bytes")))
}

fn be_u32(data: &[u8], offset: usize) -> Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .ok_or_else(|| anyhow!("unexpected end of MP4 data"))?;
    Ok(u32::from_be_bytes(bytes.try_into().expect("4 bytes")))
}

fn be_u64(data: &[u8], offset: usize) -> Result<u64> {
    let bytes = data
        .get(offset..offset + 8)
        .ok_or_else(|| anyhow!("unexpected end of MP4 data"))?;
    Ok(u64::from_be_bytes(bytes.try_into().expect("8 bytes")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_length_prefixed_nals() {
        let sample = [0, 0, 0, 3, 0x67, 1, 2, 0, 0, 0, 2, 0x68, 9];
        let nals = split_nals(&sample, 4).unwrap();
        assert_eq!(nals.len(), 2);
        assert_eq!(nals[0], &[0x67, 1, 2]);
        assert_eq!(nals[1], &[0x68, 9]);
    }

    #[test]
    fn parses_hvcc_parameter_sets() {
        let mut hvcc = vec![0u8; 23];
        hvcc[0] = 1;
        hvcc[21] = 3; // 4-byte NAL lengths
        hvcc[22] = 3; // VPS, SPS, PPS
        for (nal_type, nal) in [
            (32u8, &[0x40, 1][..]),
            (33, &[0x42, 2][..]),
            (34, &[0x44, 3][..]),
        ] {
            hvcc.push(nal_type);
            hvcc.extend_from_slice(&1u16.to_be_bytes());
            hvcc.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            hvcc.extend_from_slice(nal);
        }
        let config = parse_hvcc(&hvcc).unwrap();
        assert_eq!(config.length_size, 4);
        assert_eq!(config.vps, vec![vec![0x40, 1]]);
        assert_eq!(config.sps, vec![vec![0x42, 2]]);
        assert_eq!(config.pps, vec![vec![0x44, 3]]);
    }

    #[test]
    fn maps_chunk_offsets_to_samples() {
        let sizes = [10u32, 20, 30, 40];
        let chunks = [1000u64, 2000];
        let samples = map_samples(&chunks, &[(1, 2)], &sizes);
        assert_eq!(samples.len(), 4);
        assert_eq!((samples[0].offset, samples[0].size), (1000, 10));
        assert_eq!((samples[1].offset, samples[1].size), (1010, 20));
        assert_eq!((samples[2].offset, samples[2].size), (2000, 30));
        assert_eq!((samples[3].offset, samples[3].size), (2030, 40));
    }

    #[test]
    fn honors_stsc_changes() {
        let sizes = [5u32, 6, 7];
        let chunks = [100u64, 200];
        let samples = map_samples(&chunks, &[(1, 2), (2, 1)], &sizes);
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[2].offset, 200);
    }

    #[test]
    fn walks_nested_boxes() {
        let mut inner = Vec::new();
        inner.extend_from_slice(&12u32.to_be_bytes());
        inner.extend_from_slice(b"avcC");
        inner.extend_from_slice(&[1, 2, 3, 4]);
        let mut stsd = Vec::new();
        stsd.extend_from_slice(&(8 + inner.len() as u32).to_be_bytes());
        stsd.extend_from_slice(b"avc1");
        stsd.extend_from_slice(&inner);
        let (kind, payload) = boxes(&stsd).next().unwrap();
        assert_eq!(kind, b"avc1");
        assert_eq!(child(payload, b"avcC").unwrap(), &[1, 2, 3, 4]);
    }
}
