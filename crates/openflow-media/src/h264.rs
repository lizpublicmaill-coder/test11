//! H.264 decoding through the statically linked OpenH264 decoder.
//!
//! Media Foundation is still the first choice; this module only runs when it
//! cannot read the file (most notably H.264 inside MKV). The demuxers in
//! [`crate::isobmff`] and [`crate::mkv`] hand over raw NAL units, which are
//! re-wrapped as an Annex B access unit for OpenH264.
//!
//! OpenH264 does not accept a presentation timestamp per input packet, so this
//! wrapper derives one from display order: samples are registered in decode
//! order, the list is kept sorted by presentation time, and each decoded
//! picture takes the next unused entry. H.264 reordering guarantees that a
//! picture is only output once every earlier display time has been output, so
//! the sorted prefix stays stable as more samples arrive.

use anyhow::{anyhow, Result};
use openh264::decoder::{DecodedYUV, Decoder};
use openh264::formats::YUVSource;

use crate::de265::DecodedPicture;
use crate::isobmff::AvcConfig;
use crate::yuv::{output_dimensions, yuv_to_rgba, ChromaFormat, ColorMatrix, YuvPlanes};

/// How many timestamps to keep before compacting the sorted list.
const PTS_COMPACT_AT: usize = 4096;

/// An OpenH264 decoder instance. Not `Sync`: each session owns one.
pub struct H264Decoder {
    decoder: Decoder,
    /// NAL units of the access unit currently being assembled.
    pending: Vec<Vec<u8>>,
    /// Presentation time of that access unit, in microseconds.
    pending_pts_us: i64,
    /// Presentation times of every sample fed since the last reset, sorted.
    fed_pts: Vec<f64>,
    /// How many pictures have been handed out since the last reset.
    output_index: usize,
}

impl H264Decoder {
    pub fn new() -> Result<Self> {
        let decoder = Decoder::new().map_err(|error| anyhow!("OpenH264 init failed: {error}"))?;
        Ok(Self {
            decoder,
            pending: Vec::new(),
            pending_pts_us: 0,
            fed_pts: Vec::new(),
            output_index: 0,
        })
    }

    /// Feed the SPS/PPS from an `avcC` box. Must run before the first slice and
    /// again after every [`Self::reset`].
    pub fn push_parameter_sets(&mut self, config: &AvcConfig) -> Result<()> {
        let mut annex_b = Vec::new();
        for nal in config.sps.iter().chain(config.pps.iter()) {
            if nal.is_empty() {
                continue;
            }
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nal);
        }
        if !annex_b.is_empty() {
            // Parameter sets alone never produce a picture, but a rejected
            // profile means this file cannot be decoded and the session should
            // fail instead of returning black frames.
            self.decoder
                .decode(&annex_b)
                .map_err(|error| anyhow!("OpenH264 rejected the H.264 parameter sets: {error}"))?;
        }
        Ok(())
    }

    /// Queue one NAL unit. All NALs pushed before [`Self::decode_pending`] are
    /// treated as one access unit, matching the demuxers' one-sample-at-a-time
    /// contract.
    pub fn push_nal(&mut self, nal: &[u8], pts_us: i64) -> Result<()> {
        if nal.is_empty() {
            return Ok(());
        }
        if self.pending.is_empty() {
            self.pending_pts_us = pts_us;
        }
        self.pending.push(nal.to_vec());
        Ok(())
    }

    /// Decode the queued access unit and return the picture, if any.
    pub fn decode_pending(&mut self, out_width: usize) -> Result<Vec<DecodedPicture>> {
        if self.pending.is_empty() {
            return Ok(Vec::new());
        }

        let pts = self.pending_pts_us as f64 / 1_000_000.0;
        let nals = std::mem::take(&mut self.pending);
        let mut annex_b = Vec::new();
        for nal in &nals {
            annex_b.extend_from_slice(&[0, 0, 0, 1]);
            annex_b.extend_from_slice(nal);
        }

        // Register this sample's display time before decoding, so the sorted
        // list is ready when the decoder hands back a picture.
        let position = self.fed_pts.partition_point(|value| *value <= pts);
        self.fed_pts.insert(position, pts);

        let decoded = match self.decoder.decode(&annex_b) {
            Ok(Some(yuv)) => Some(convert(&yuv, out_width)?),
            // Still buffering; the picture will come out on a later call.
            Ok(None) => None,
            // Corrupt or unsupported packets are common at a seek boundary;
            // drop this sample's timestamp and keep feeding the stream.
            Err(_) => {
                self.fed_pts.remove(position);
                None
            }
        };

        let Some((width, height, rgba)) = decoded else {
            return Ok(Vec::new());
        };

        let picture_pts = self.next_pts(pts);
        Ok(vec![DecodedPicture {
            pts_us: (picture_pts * 1_000_000.0).round() as i64,
            width,
            height,
            rgba,
        }])
    }

    /// Signal end of stream and return the pictures still buffered.
    pub fn flush(&mut self, out_width: usize) -> Result<Vec<DecodedPicture>> {
        let frames = self
            .decoder
            .flush_remaining()
            .map_err(|error| anyhow!("OpenH264 flush failed: {error}"))?;

        // Convert while the frames borrow the decoder, then drop the borrow
        // before touching the timestamp list.
        let mut converted = Vec::with_capacity(frames.len());
        for yuv in &frames {
            converted.push(convert(yuv, out_width)?);
        }
        drop(frames);

        let mut pictures = Vec::with_capacity(converted.len());
        for (width, height, rgba) in converted {
            let pts = self.next_pts(0.0);
            pictures.push(DecodedPicture {
                pts_us: (pts * 1_000_000.0).round() as i64,
                width,
                height,
                rgba,
            });
        }
        Ok(pictures)
    }

    /// Drop all decoder state. A fresh `Decoder` is the only reliable reset
    /// OpenH264 exposes.
    pub fn reset(&mut self) -> Result<()> {
        self.decoder = Decoder::new().map_err(|error| anyhow!("OpenH264 re-init failed: {error}"))?;
        self.pending.clear();
        self.fed_pts.clear();
        self.output_index = 0;
        Ok(())
    }

    fn next_pts(&mut self, fallback: f64) -> f64 {
        if self.output_index >= PTS_COMPACT_AT && self.output_index <= self.fed_pts.len() {
            self.fed_pts.drain(..self.output_index);
            self.output_index = 0;
        }
        let pts = self
            .fed_pts
            .get(self.output_index)
            .copied()
            .unwrap_or(fallback);
        self.output_index += 1;
        pts
    }
}

/// Convert an OpenH264 I420 frame to RGBA8, downscaling to `out_width`.
fn convert(yuv: &DecodedYUV<'_>, out_width: usize) -> Result<(u32, u32, Vec<u8>)> {
    let (width, height) = yuv.dimensions();
    if width == 0 || height == 0 {
        return Err(anyhow!("OpenH264 returned an empty frame"));
    }

    let (y_stride, uv_stride, _) = yuv.strides();
    let planes = YuvPlanes {
        y: yuv.y(),
        u: yuv.u(),
        v: yuv.v(),
        y_stride,
        uv_stride,
        width,
        height,
        chroma: ChromaFormat::Yuv420,
        bit_depth: 8,
        // OpenH264 does not expose the SPS colour description; assume the
        // limited range every encoder writes in practice.
        full_range: false,
        matrix: ColorMatrix::from_dimensions(width as u32, height as u32),
    };
    let rgba = yuv_to_rgba(&planes, out_width)?;
    let (out_w, out_h) = output_dimensions(width, height, out_width);
    Ok((out_w as u32, out_h as u32, rgba))
}
