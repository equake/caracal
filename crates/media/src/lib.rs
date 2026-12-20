//! Video decoding on top of FFmpeg, and still pictures. The only crate that contains `unsafe` FFI.

mod decoder;
mod frame;
mod jpeg;
mod mp4;

pub use decoder::{Decoder, FEW_HW_DECODERS, HwDevice};
pub use frame::{Chroma, Frame, Plane};
pub use jpeg::{Rgb, read_jpeg};
pub use mp4::Mp4;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("ffmpeg {op}: {}", message(*code))]
    Ffmpeg { op: &'static str, code: i32 },
    #[error("decoder not available: {0}")]
    MissingDecoder(&'static str),
    #[error("key frame without parameter sets")]
    MissingHeaders,
    #[error("out of memory")]
    Alloc,
    #[error("unsupported pixel format {0}")]
    PixelFormat(i32),
    #[error("the name of the file cannot be given to FFmpeg")]
    Path,
    #[error("picture file: {0}")]
    Jpeg(String),
}

pub type Result<T> = std::result::Result<T, Error>;

fn check(op: &'static str, code: i32) -> Result<i32> {
    if code < 0 { Err(Error::Ffmpeg { op, code }) } else { Ok(code) }
}

fn message(code: i32) -> String {
    let mut buf = [0 as std::ffi::c_char; 128];
    // SAFETY: the buffer outlives the call and av_strerror always terminates it.
    unsafe {
        ffmpeg_sys_next::av_strerror(code, buf.as_mut_ptr(), buf.len());
        std::ffi::CStr::from_ptr(buf.as_ptr()).to_string_lossy().into_owned()
    }
}
