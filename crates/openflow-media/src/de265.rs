//! HEVC decoding through a dynamically loaded libde265.
//!
//! Windows ships an HEVC decoder only when the "HEVC Video Extensions" package
//! is installed. To make HEVC work on every machine, OPENFLOW bundles the
//! LGPL-licensed libde265 DLL next to the executable and loads it at runtime.
//! Keeping the DLL separate (instead of statically linking) preserves the
//! user's ability to replace the library, which the LGPL requires.
//!
//! The decoder is fed length-delimited NAL units from [`crate::isobmff`] or
//! [`crate::mkv`] and produces RGBA8 frames through [`crate::yuv`]. libde265
//! returns pictures in display order and attaches the PTS supplied with the
//! NAL, so callers can match decoded frames to the requested timeline position
//! even when the stream uses B-frame reordering.

use anyhow::{anyhow, bail, Result};
use std::ffi::{c_char, c_void, CStr};
use std::path::PathBuf;
use std::sync::OnceLock;

use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

use crate::isobmff::HevcConfig;
use crate::yuv::{self, ChromaFormat, ColorMatrix, YuvPlanes};

const DE265_OK: i32 = 0;
const DE265_ERROR_IMAGE_BUFFER_FULL: i32 = 9;
const DE265_ERROR_WAITING_FOR_INPUT_DATA: i32 = 13;

type De265NewDecoder = unsafe extern "system" fn() -> *mut c_void;
type De265FreeDecoder = unsafe extern "system" fn(*mut c_void) -> i32;
type De265StartWorkerThreads = unsafe extern "system" fn(*mut c_void, i32) -> i32;
type De265PushNal = unsafe extern "system" fn(*mut c_void, *const u8, i32, i64, *mut c_void) -> i32;
type De265FlushData = unsafe extern "system" fn(*mut c_void) -> i32;
type De265Decode = unsafe extern "system" fn(*mut c_void, *mut i32) -> i32;
type De265Reset = unsafe extern "system" fn(*mut c_void);
type De265PeekNextPicture = unsafe extern "system" fn(*mut c_void) -> *const c_void;
type De265ReleaseNextPicture = unsafe extern "system" fn(*mut c_void);
type De265GetImageWidth = unsafe extern "system" fn(*const c_void, i32) -> i32;
type De265GetImageHeight = unsafe extern "system" fn(*const c_void, i32) -> i32;
type De265GetChromaFormat = unsafe extern "system" fn(*const c_void) -> i32;
type De265GetBitsPerPixel = unsafe extern "system" fn(*const c_void, i32) -> i32;
type De265GetImagePlane =
    unsafe extern "system" fn(*const c_void, i32, *mut i32) -> *const u8;
type De265GetImagePts = unsafe extern "system" fn(*const c_void) -> i64;
type De265GetImageFullRangeFlag = unsafe extern "system" fn(*const c_void) -> i32;
type De265GetImageMatrixCoefficients = unsafe extern "system" fn(*const c_void) -> i32;
type De265GetErrorText = unsafe extern "system" fn(i32) -> *const c_char;
type De265IsOk = unsafe extern "system" fn(i32) -> i32;
type De265GetVersion = unsafe extern "system" fn() -> *const c_char;

struct LibDe265 {
    _module: HMODULE,
    version: String,
    new_decoder: De265NewDecoder,
    free_decoder: De265FreeDecoder,
    start_worker_threads: De265StartWorkerThreads,
    push_nal: De265PushNal,
    flush_data: De265FlushData,
    decode: De265Decode,
    reset: De265Reset,
    peek_next_picture: De265PeekNextPicture,
    release_next_picture: De265ReleaseNextPicture,
    get_image_width: De265GetImageWidth,
    get_image_height: De265GetImageHeight,
    get_chroma_format: De265GetChromaFormat,
    get_bits_per_pixel: De265GetBitsPerPixel,
    get_image_plane: De265GetImagePlane,
    get_image_pts: De265GetImagePts,
    get_image_full_range_flag: De265GetImageFullRangeFlag,
    get_image_matrix_coefficients: De265GetImageMatrixCoefficients,
    get_error_text: De265GetErrorText,
    is_ok: De265IsOk,
}

// The module handle and function pointers are immutable for the lifetime of
// the process; libde265's own contexts are not shared between threads.
unsafe impl Send for LibDe265 {}
unsafe impl Sync for LibDe265 {}

static LIBRARY: OnceLock<Result<LibDe265, String>> = OnceLock::new();
static CUSTOM_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Point the loader at a specific `libde265.dll`. Must be called before the
/// first decode; the desktop app uses this with Tauri's resource directory.
pub fn set_library_path(path: PathBuf) {
    let _ = CUSTOM_PATH.set(path);
}

fn library() -> Result<&'static LibDe265> {
    LIBRARY
        .get_or_init(|| LibDe265::load().map_err(|error| format!("{error:#}")))
        .as_ref()
        .map_err(|message| anyhow!("{message}"))
}

impl LibDe265 {
    fn load() -> Result<Self> {
        let mut errors = Vec::new();
        for path in candidate_paths() {
            match Self::load_from(&path) {
                Ok(library) => return Ok(library),
                Err(error) => errors.push(format!("{}: {error}", path.display())),
            }
        }

        bail!(
            "libde265.dll was not found. Place it next to the executable or set OPENFLOW_LIBDE265.\n{}",
            errors.join("\n")
        )
    }

    fn load_from(path: &std::path::Path) -> Result<Self> {
        use std::os::windows::ffi::OsStrExt;

        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);

        let module = unsafe { LoadLibraryW(PCWSTR::from_raw(wide.as_ptr())) }
            .map_err(|error| anyhow!("LoadLibraryW failed: {error}"))?;

        match Self::from_module(module) {
            Ok(library) => Ok(library),
            Err(error) => {
                unsafe {
                    let _ = FreeLibrary(module);
                }
                Err(error)
            }
        }
    }

    fn from_module(module: HMODULE) -> Result<Self> {
        macro_rules! symbol {
            ($name:literal, $ty:ty) => {{
                let proc = unsafe {
                    GetProcAddress(module, PCSTR::from_raw(concat!($name, "\0").as_ptr()))
                }
                .ok_or_else(|| anyhow!("missing export {}", $name))?;
                unsafe { std::mem::transmute_copy::<_, $ty>(&proc) }
            }};
        }

        let get_version: De265GetVersion = symbol!("de265_get_version", De265GetVersion);
        let version = unsafe {
            let ptr = get_version();
            if ptr.is_null() {
                "unknown".to_string()
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        };

        Ok(Self {
            _module: module,
            version,
            new_decoder: symbol!("de265_new_decoder", De265NewDecoder),
            free_decoder: symbol!("de265_free_decoder", De265FreeDecoder),
            start_worker_threads: symbol!(
                "de265_start_worker_threads",
                De265StartWorkerThreads
            ),
            push_nal: symbol!("de265_push_NAL", De265PushNal),
            flush_data: symbol!("de265_flush_data", De265FlushData),
            decode: symbol!("de265_decode", De265Decode),
            reset: symbol!("de265_reset", De265Reset),
            peek_next_picture: symbol!("de265_peek_next_picture", De265PeekNextPicture),
            release_next_picture: symbol!(
                "de265_release_next_picture",
                De265ReleaseNextPicture
            ),
            get_image_width: symbol!("de265_get_image_width", De265GetImageWidth),
            get_image_height: symbol!("de265_get_image_height", De265GetImageHeight),
            get_chroma_format: symbol!("de265_get_chroma_format", De265GetChromaFormat),
            get_bits_per_pixel: symbol!("de265_get_bits_per_pixel", De265GetBitsPerPixel),
            get_image_plane: symbol!("de265_get_image_plane", De265GetImagePlane),
            get_image_pts: symbol!("de265_get_image_PTS", De265GetImagePts),
            get_image_full_range_flag: symbol!(
                "de265_get_image_full_range_flag",
                De265GetImageFullRangeFlag
            ),
            get_image_matrix_coefficients: symbol!(
                "de265_get_image_matrix_coefficients",
                De265GetImageMatrixCoefficients
            ),
            get_error_text: symbol!("de265_get_error_text", De265GetErrorText),
            is_ok: symbol!("de265_isOK", De265IsOk),
        })
    }

    fn error_text(&self, error: i32) -> String {
        unsafe {
            let ptr = (self.get_error_text)(error);
            if ptr.is_null() {
                format!("error {error}")
            } else {
                CStr::from_ptr(ptr).to_string_lossy().into_owned()
            }
        }
    }

    fn is_warning(&self, error: i32) -> bool {
        error == DE265_OK || unsafe { (self.is_ok)(error) } != 0
    }

    pub fn version(&self) -> &str {
        &self.version
    }
}

fn candidate_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();

    if let Some(path) = CUSTOM_PATH.get() {
        paths.push(path.clone());
    }

    if let Ok(value) = std::env::var("OPENFLOW_LIBDE265") {
        let path = PathBuf::from(value);
        if path.is_dir() {
            paths.push(path.join("libde265.dll"));
        } else {
            paths.push(path);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            paths.push(dir.join("libde265.dll"));
            paths.push(dir.join("resources").join("libde265.dll"));
        }
    }

    // Development builds run from `src-tauri/target/...`; the DLL lives in the
    // source tree so `cargo run` works before the installer is built.
    paths.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join("..")
            .join("src-tauri")
            .join("resources")
            .join("libde265.dll"),
    );
    if let Ok(cwd) = std::env::current_dir() {
        paths.push(cwd.join("src-tauri").join("resources").join("libde265.dll"));
    }

    // Last resort: let Windows search the application directory and PATH.
    paths.push(PathBuf::from("libde265.dll"));
    paths
}

/// One decoded picture, converted to RGBA8.
#[derive(Debug, Clone)]
pub struct DecodedPicture {
    /// Presentation timestamp supplied when the access unit was pushed.
    pub pts_us: i64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A libde265 decoder instance. Not `Sync`: each session owns one.
pub struct HevcDecoder {
    library: &'static LibDe265,
    context: *mut c_void,
}

unsafe impl Send for HevcDecoder {}

impl HevcDecoder {
    pub fn new() -> Result<Self> {
        let library = library()?;
        let context = unsafe { (library.new_decoder)() };
        if context.is_null() {
            bail!("libde265 could not create a decoder context");
        }

        let threads = std::thread::available_parallelism()
            .map(|count| count.get().min(4) as i32)
            .unwrap_or(2)
            .max(1);
        // Threading is an optimisation; the single-threaded path still works.
        unsafe {
            let _ = (library.start_worker_threads)(context, threads);
        }

        Ok(Self { library, context })
    }

    pub fn version(&self) -> &'static str {
        self.library.version()
    }

    /// Feed the VPS/SPS/PPS from an `hvcC` box. Must run before the first slice
    /// and again after every [`Self::reset`].
    pub fn push_parameter_sets(&mut self, config: &HevcConfig) -> Result<()> {
        for nal in config
            .vps
            .iter()
            .chain(config.sps.iter())
            .chain(config.pps.iter())
        {
            self.push_nal(nal, 0)?;
        }
        Ok(())
    }

    pub fn push_nal(&mut self, nal: &[u8], pts_us: i64) -> Result<()> {
        // libde265 rejects NALs shorter than the two-byte HEVC header.
        if nal.len() < 2 {
            return Ok(());
        }
        let error = unsafe {
            (self.library.push_nal)(
                self.context,
                nal.as_ptr(),
                nal.len() as i32,
                pts_us,
                std::ptr::null_mut(),
            )
        };
        if !self.library.is_warning(error) {
            bail!("libde265 rejected a NAL unit: {}", self.library.error_text(error));
        }
        Ok(())
    }

    /// Decode everything queued so far and return the pictures that came out.
    ///
    /// libde265 may hold pictures back for reordering, so an empty result is
    /// normal; the caller keeps feeding access units until the requested PTS
    /// appears (or the stream ends).
    pub fn decode_pending(&mut self, out_width: usize) -> Result<Vec<DecodedPicture>> {
        let mut pictures = Vec::new();
        let mut first_error = None;

        loop {
            let mut more = 0;
            let error = unsafe { (self.library.decode)(self.context, &mut more) };
            let before = pictures.len();
            self.drain(out_width, &mut pictures)?;

            if error == DE265_ERROR_WAITING_FOR_INPUT_DATA {
                break;
            }
            if error == DE265_ERROR_IMAGE_BUFFER_FULL {
                if pictures.len() == before {
                    // No picture could be extracted, so retrying would spin.
                    break;
                }
                continue;
            }
            if !self.library.is_warning(error) {
                first_error = Some(error);
                break;
            }
            if more == 0 {
                break;
            }
        }

        if pictures.is_empty() {
            if let Some(error) = first_error {
                bail!("libde265: {}", self.library.error_text(error));
            }
        }
        Ok(pictures)
    }

    /// Signal end of stream and return the remaining reordered pictures.
    pub fn flush(&mut self, out_width: usize) -> Result<Vec<DecodedPicture>> {
        let error = unsafe { (self.library.flush_data)(self.context) };
        if !self.library.is_warning(error) {
            bail!("libde265 flush failed: {}", self.library.error_text(error));
        }
        self.decode_pending(out_width)
    }

    pub fn reset(&mut self) {
        unsafe { (self.library.reset)(self.context) };
    }

    fn drain(&mut self, out_width: usize, pictures: &mut Vec<DecodedPicture>) -> Result<()> {
        loop {
            let image = unsafe { (self.library.peek_next_picture)(self.context) };
            if image.is_null() {
                return Ok(());
            }

            let converted = self.convert(image, out_width);
            unsafe { (self.library.release_next_picture)(self.context) };
            pictures.push(converted?);
        }
    }

    fn convert(&self, image: *const c_void, out_width: usize) -> Result<DecodedPicture> {
        let library = self.library;
        let width = unsafe { (library.get_image_width)(image, 0) };
        let height = unsafe { (library.get_image_height)(image, 0) };
        if width <= 0 || height <= 0 {
            bail!("libde265 returned a picture with an empty size");
        }
        let width = width as usize;
        let height = height as usize;

        let chroma = match unsafe { (library.get_chroma_format)(image) } {
            0 => ChromaFormat::Monochrome,
            1 => ChromaFormat::Yuv420,
            2 => ChromaFormat::Yuv422,
            3 => ChromaFormat::Yuv444,
            other => bail!("libde265 returned unknown chroma format {other}"),
        };
        let bit_depth = unsafe { (library.get_bits_per_pixel)(image, 0) }.clamp(8, 16) as u8;
        let bytes_per_sample = if bit_depth > 8 { 2 } else { 1 };

        let full_range = unsafe { (library.get_image_full_range_flag)(image) } != 0;
        let matrix_value = unsafe { (library.get_image_matrix_coefficients)(image) };
        let matrix = ColorMatrix::from_h265(matrix_value, width as u32, height as u32);

        let (sub_x, sub_y) = match chroma {
            ChromaFormat::Monochrome | ChromaFormat::Yuv444 => (1, 1),
            ChromaFormat::Yuv422 => (2, 1),
            ChromaFormat::Yuv420 => (2, 2),
        };
        let chroma_width = width.div_ceil(sub_x);
        let chroma_height = height.div_ceil(sub_y);

        let mut y_stride = 0i32;
        let y_ptr = unsafe { (library.get_image_plane)(image, 0, &mut y_stride) };
        if y_ptr.is_null() || y_stride <= 0 {
            bail!("libde265 returned an invalid luma plane");
        }
        let y_stride = y_stride as usize;
        let y_len = (height - 1) * y_stride + width * bytes_per_sample;
        let y = unsafe { std::slice::from_raw_parts(y_ptr, y_len) };

        let (u, v, uv_stride) = if chroma == ChromaFormat::Monochrome {
            (&[][..], &[][..], 0)
        } else {
            let mut u_stride = 0i32;
            let mut v_stride = 0i32;
            let u_ptr = unsafe { (library.get_image_plane)(image, 1, &mut u_stride) };
            let v_ptr = unsafe { (library.get_image_plane)(image, 2, &mut v_stride) };
            if u_ptr.is_null() || v_ptr.is_null() || u_stride <= 0 || v_stride <= 0 {
                bail!("libde265 returned an invalid chroma plane");
            }
            if u_stride != v_stride {
                bail!("libde265 returned mismatched chroma strides");
            }
            let stride = u_stride as usize;
            let len = (chroma_height - 1) * stride + chroma_width * bytes_per_sample;
            (
                unsafe { std::slice::from_raw_parts(u_ptr, len) },
                unsafe { std::slice::from_raw_parts(v_ptr, len) },
                stride,
            )
        };

        let planes = YuvPlanes {
            y,
            u,
            v,
            y_stride,
            uv_stride,
            width,
            height,
            chroma,
            bit_depth,
            full_range,
            matrix,
        };
        let rgba = yuv::yuv_to_rgba(&planes, out_width)?;
        let (out_w, out_h) = yuv::output_dimensions(width, height, out_width);

        Ok(DecodedPicture {
            pts_us: unsafe { (library.get_image_pts)(image) },
            width: out_w as u32,
            height: out_h as u32,
            rgba,
        })
    }
}

impl Drop for HevcDecoder {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.library.free_decoder)(self.context);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn missing_library_reports_helpful_error() {
        // The test runner has no libde265.dll; the loader must fail with an
        // actionable message instead of panicking.
        match super::HevcDecoder::new() {
            Ok(_) => {}
            Err(error) => {
                let message = format!("{error:#}");
                assert!(
                    message.contains("libde265"),
                    "unexpected error message: {message}"
                );
            }
        }
    }
}
