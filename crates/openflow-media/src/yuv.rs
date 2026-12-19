//! YUV to RGBA conversion for the bundled software decoders.
//!
//! libde265 hands back planar YCbCr pictures, while the compositor works in
//! RGBA8. Conversion happens directly at the requested preview width with a
//! box filter, so a 4K frame never allocates a full-resolution RGBA copy just
//! to be downscaled afterwards.
//!
//! Both limited (TV) and full (PC) range are supported, along with the BT.601,
//! BT.709 and BT.2020 matrices. 8-bit and 10/12-bit planes are accepted; wide
//! samples are little-endian `u16` values with a byte stride, matching
//! libde265's `de265_get_image_plane` contract.

use anyhow::{bail, Result};

/// Chroma subsampling of a decoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChromaFormat {
    Monochrome,
    Yuv420,
    Yuv422,
    Yuv444,
}

impl ChromaFormat {
    fn subsampling(self) -> (usize, usize) {
        match self {
            ChromaFormat::Monochrome | ChromaFormat::Yuv444 => (1, 1),
            ChromaFormat::Yuv422 => (2, 1),
            ChromaFormat::Yuv420 => (2, 2),
        }
    }
}

/// Colour matrix used to turn YCbCr into RGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorMatrix {
    Bt601,
    Bt709,
    Bt2020,
}

impl ColorMatrix {
    /// Map an H.265 `matrix_coefficients` value to a matrix.
    ///
    /// Unspecified values fall back to BT.709 for HD and larger pictures and
    /// BT.601 for SD, which is what most encoders assume in practice.
    pub fn from_h265(value: i32, width: u32, height: u32) -> Self {
        match value {
            5 | 6 => ColorMatrix::Bt601,
            1 => ColorMatrix::Bt709,
            9 | 10 => ColorMatrix::Bt2020,
            _ => Self::from_dimensions(width, height),
        }
    }

    /// Pick a matrix when the stream does not declare one.
    ///
    /// HD and larger pictures almost always use BT.709; SD material predates
    /// it and uses BT.601.
    pub fn from_dimensions(width: u32, height: u32) -> Self {
        if width >= 1280 || height > 576 {
            ColorMatrix::Bt709
        } else {
            ColorMatrix::Bt601
        }
    }

    fn coefficients(self) -> (f32, f32, f32, f32) {
        // (Cr->R, Cb->G, Cr->G, Cb->B)
        match self {
            ColorMatrix::Bt601 => (1.402, 0.344_136, 0.714_136, 1.772),
            ColorMatrix::Bt709 => (1.574_8, 0.187_3, 0.468_1, 1.855_6),
            ColorMatrix::Bt2020 => (1.474_6, 0.164_55, 0.571_35, 1.881_4),
        }
    }
}

/// Borrowed planar YCbCr picture.
pub struct YuvPlanes<'a> {
    pub y: &'a [u8],
    pub u: &'a [u8],
    pub v: &'a [u8],
    pub y_stride: usize,
    /// Byte stride of the chroma planes.
    pub uv_stride: usize,
    pub width: usize,
    pub height: usize,
    pub chroma: ChromaFormat,
    pub bit_depth: u8,
    pub full_range: bool,
    pub matrix: ColorMatrix,
}

impl YuvPlanes<'_> {
    fn bytes_per_sample(&self) -> usize {
        if self.bit_depth > 8 {
            2
        } else {
            1
        }
    }
}

struct Converter {
    y_scale: f32,
    y_offset: f32,
    c_scale: f32,
    c_offset: f32,
    cr_to_r: f32,
    cb_to_g: f32,
    cr_to_g: f32,
    cb_to_b: f32,
}

impl Converter {
    fn new(bit_depth: u8, full_range: bool, matrix: ColorMatrix) -> Self {
        let depth = bit_depth.clamp(8, 16) as u32;
        let scale = (1u32 << (depth - 8)) as f32;
        let (y_scale, y_offset, c_scale, c_offset) = if full_range {
            let max = ((1u32 << depth) - 1) as f32;
            (255.0 / max, 0.0, 255.0 / max, 128.0 * scale)
        } else {
            (
                255.0 / (219.0 * scale),
                16.0 * scale,
                255.0 / (224.0 * scale),
                128.0 * scale,
            )
        };
        let (cr_to_r, cb_to_g, cr_to_g, cb_to_b) = matrix.coefficients();
        Self {
            y_scale,
            y_offset,
            c_scale,
            c_offset,
            cr_to_r,
            cb_to_g,
            cr_to_g,
            cb_to_b,
        }
    }

    #[inline]
    fn rgb(&self, y: f32, cb: f32, cr: f32) -> [u8; 3] {
        let luma = (y - self.y_offset) * self.y_scale;
        let cb = (cb - self.c_offset) * self.c_scale;
        let cr = (cr - self.c_offset) * self.c_scale;
        let r = luma + self.cr_to_r * cr;
        let g = luma - self.cb_to_g * cb - self.cr_to_g * cr;
        let b = luma + self.cb_to_b * cb;
        [
            r.round().clamp(0.0, 255.0) as u8,
            g.round().clamp(0.0, 255.0) as u8,
            b.round().clamp(0.0, 255.0) as u8,
        ]
    }
}

/// Convert a picture to RGBA8, downscaling to `out_width` with a box filter.
///
/// `out_width` larger than the source is clamped to the source width; the
/// decoder never needs to upscale for the preview.
pub fn yuv_to_rgba(planes: &YuvPlanes<'_>, out_width: usize) -> Result<Vec<u8>> {
    if planes.width == 0 || planes.height == 0 {
        bail!("cannot convert an empty YUV frame");
    }
    if planes.bit_depth != 8 && !(9..=16).contains(&planes.bit_depth) {
        bail!("unsupported YUV bit depth {}", planes.bit_depth);
    }

    let bps = planes.bytes_per_sample();
    let (sub_x, sub_y) = planes.chroma.subsampling();
    let chroma_width = planes.width.div_ceil(sub_x);
    let chroma_height = planes.height.div_ceil(sub_y);

    check_plane(planes.y, planes.y_stride, planes.width, planes.height, bps, "luma")?;
    if planes.chroma != ChromaFormat::Monochrome {
        check_plane(planes.u, planes.uv_stride, chroma_width, chroma_height, bps, "Cb")?;
        check_plane(planes.v, planes.uv_stride, chroma_width, chroma_height, bps, "Cr")?;
    }

    let (out_width, out_height) = output_dimensions(planes.width, planes.height, out_width);

    let converter = Converter::new(planes.bit_depth, planes.full_range, planes.matrix);
    let mut rgba = vec![0u8; out_width * out_height * 4];

    // Precompute the source span of every output column and row. Averaging the
    // whole span avoids the shimmer that nearest-neighbour sampling produces
    // when a 4K source is shown at 640 px.
    let columns: Vec<(usize, usize)> = (0..out_width)
        .map(|x| span(x, out_width, planes.width))
        .collect();
    let rows: Vec<(usize, usize)> = (0..out_height)
        .map(|y| span(y, out_height, planes.height))
        .collect();

    for (oy, &(sy0, sy1)) in rows.iter().enumerate() {
        for (ox, &(sx0, sx1)) in columns.iter().enumerate() {
            let y = average(planes.y, planes.y_stride, planes.bit_depth, sx0, sx1, sy0, sy1);
            let (cb, cr) = if planes.chroma == ChromaFormat::Monochrome {
                let neutral = (128u32 << planes.bit_depth.saturating_sub(8)) as f32;
                (neutral, neutral)
            } else {
                let (cx0, cx1) = chroma_span(sx0, sx1, sub_x, chroma_width);
                let (cy0, cy1) = chroma_span(sy0, sy1, sub_y, chroma_height);
                (
                    average(planes.u, planes.uv_stride, planes.bit_depth, cx0, cx1, cy0, cy1),
                    average(planes.v, planes.uv_stride, planes.bit_depth, cx0, cx1, cy0, cy1),
                )
            };

            let [r, g, b] = converter.rgb(y, cb, cr);
            let offset = (oy * out_width + ox) * 4;
            rgba[offset] = r;
            rgba[offset + 1] = g;
            rgba[offset + 2] = b;
            rgba[offset + 3] = 255;
        }
    }

    Ok(rgba)
}

/// Output size produced by [`yuv_to_rgba`] for a given source size and width.
pub fn output_dimensions(width: usize, height: usize, out_width: usize) -> (usize, usize) {
    if width == 0 || height == 0 {
        return (1, 1);
    }
    let out_width = out_width.clamp(1, width);
    let out_height =
        ((height as f64 * out_width as f64 / width as f64).round() as usize).max(1);
    (out_width, out_height)
}

fn span(index: usize, out_len: usize, src_len: usize) -> (usize, usize) {
    let start = index * src_len / out_len;
    let end = ((index + 1) * src_len).div_ceil(out_len).max(start + 1);
    (start.min(src_len - 1), end.min(src_len))
}

fn chroma_span(start: usize, end: usize, subsampling: usize, chroma_len: usize) -> (usize, usize) {
    let first = start / subsampling;
    let last = end.div_ceil(subsampling).max(first + 1);
    (first.min(chroma_len - 1), last.min(chroma_len))
}

fn check_plane(
    plane: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    bytes_per_sample: usize,
    name: &str,
) -> Result<()> {
    let row_bytes = width * bytes_per_sample;
    if stride < row_bytes {
        bail!("{name} plane stride {stride} is smaller than {row_bytes} bytes");
    }
    let needed = (height - 1) * stride + row_bytes;
    if plane.len() < needed {
        bail!(
            "{name} plane is {} bytes, need {needed} for {width}x{height}",
            plane.len()
        );
    }
    Ok(())
}

#[inline]
fn sample(plane: &[u8], stride: usize, bit_depth: u8, x: usize, y: usize) -> u32 {
    let offset = y * stride;
    if bit_depth > 8 {
        let index = offset + x * 2;
        u16::from_le_bytes([plane[index], plane[index + 1]]) as u32
    } else {
        plane[offset + x] as u32
    }
}

#[allow(clippy::too_many_arguments)]
fn average(
    plane: &[u8],
    stride: usize,
    bit_depth: u8,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> f32 {
    let mut sum = 0u64;
    let mut count = 0u64;
    for y in y0..y1 {
        for x in x0..x1 {
            sum += sample(plane, stride, bit_depth, x, y) as u64;
            count += 1;
        }
    }
    if count == 0 {
        0.0
    } else {
        sum as f32 / count as f32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planes<'a>(
        y: &'a [u8],
        u: &'a [u8],
        v: &'a [u8],
        width: usize,
        height: usize,
    ) -> YuvPlanes<'a> {
        YuvPlanes {
            y,
            u,
            v,
            y_stride: width,
            uv_stride: width.div_ceil(2),
            width,
            height,
            chroma: ChromaFormat::Yuv420,
            bit_depth: 8,
            full_range: false,
            matrix: ColorMatrix::Bt601,
        }
    }

    #[test]
    fn limited_range_black_and_white() {
        let y = [16u8, 235];
        let u = [128u8];
        let v = [128u8];
        let rgba = yuv_to_rgba(&planes(&y, &u, &v, 2, 1), 2).expect("convert");
        assert_eq!(&rgba[0..3], &[0, 0, 0]);
        assert_eq!(&rgba[4..7], &[255, 255, 255]);
        assert_eq!(rgba[3], 255);
    }

    #[test]
    fn bt601_limited_red() {
        // Standard 8-bit BT.601 red: Y=81, Cb=90, Cr=240.
        let y = [81u8];
        let u = [90u8];
        let v = [240u8];
        let rgba = yuv_to_rgba(&planes(&y, &u, &v, 1, 1), 1).expect("convert");
        assert!(rgba[0] >= 250, "red was {}", rgba[0]);
        assert!(rgba[1] <= 5, "green was {}", rgba[1]);
        assert!(rgba[2] <= 5, "blue was {}", rgba[2]);
    }

    #[test]
    fn full_range_white() {
        let y = [255u8];
        let u = [128u8];
        let v = [128u8];
        let mut input = planes(&y, &u, &v, 1, 1);
        input.full_range = true;
        let rgba = yuv_to_rgba(&input, 1).expect("convert");
        assert_eq!(&rgba[0..3], &[255, 255, 255]);
    }

    #[test]
    fn downscale_averages_source_blocks() {
        // 4x4: left half black, right half white.
        let mut y = [16u8; 16];
        for row in 0..4 {
            for x in 2..4 {
                y[row * 4 + x] = 235;
            }
        }
        let u = [128u8; 4];
        let v = [128u8; 4];
        let rgba = yuv_to_rgba(&planes(&y, &u, &v, 4, 4), 2).expect("convert");
        assert_eq!(rgba.len(), 2 * 2 * 4);
        assert_eq!(&rgba[0..3], &[0, 0, 0]);
        assert_eq!(&rgba[4..7], &[255, 255, 255]);
    }

    #[test]
    fn ten_bit_matches_eight_bit() {
        // Same limited-range grey at 8-bit and 10-bit.
        let y8 = [126u8];
        let u8 = [128u8];
        let v8 = [128u8];
        let expected = yuv_to_rgba(&planes(&y8, &u8, &v8, 1, 1), 1).expect("8-bit");

        let y10 = (126u16 * 4).to_le_bytes();
        let c10 = (128u16 * 4).to_le_bytes();
        let y = [y10[0], y10[1]];
        let u = [c10[0], c10[1]];
        let v = [c10[0], c10[1]];
        let mut input = planes(&y, &u, &v, 1, 1);
        input.bit_depth = 10;
        input.y_stride = 2;
        input.uv_stride = 2;
        let actual = yuv_to_rgba(&input, 1).expect("10-bit");

        assert!((actual[0] as i32 - expected[0] as i32).abs() <= 1);
        assert!((actual[1] as i32 - expected[1] as i32).abs() <= 1);
        assert!((actual[2] as i32 - expected[2] as i32).abs() <= 1);
    }

    #[test]
    fn odd_dimensions_do_not_panic() {
        let y = [16u8; 15];
        let u = [128u8; 6];
        let v = [128u8; 6];
        let rgba = yuv_to_rgba(&planes(&y, &u, &v, 5, 3), 2).expect("convert");
        assert_eq!(rgba.len(), 2 * 1 * 4);
    }

    #[test]
    fn rejects_short_plane() {
        let y = [16u8; 3];
        let u = [128u8; 1];
        let v = [128u8; 1];
        assert!(yuv_to_rgba(&planes(&y, &u, &v, 4, 4), 2).is_err());
    }
}
