use std::ptr::NonNull;

use ffmpeg_sys_next::{self as ff, AVPixelFormat::*};

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Chroma {
    /// One plane of UV pairs (NV12).
    Interleaved,
    /// Separate U and V planes.
    Planar,
}

pub struct Plane<'a> {
    pub data: &'a [u8],
    pub stride: u32,
    pub width: u32,
    pub height: u32,
}

/// A decoded 8-bit YUV picture in system memory. Cheap to move: it keeps a
/// reference to the decoder's own buffer instead of copying it.
pub struct Frame {
    raw: NonNull<ff::AVFrame>,
    chroma: Chroma,
    /// Chroma subsampling shifts.
    shift: (u32, u32),
    full_range: bool,
}

// SAFETY: the AVFrame is uniquely owned, and its refcounted buffers are only
// read; FFmpeg's refcounts are atomic.
unsafe impl Send for Frame {}
unsafe impl Sync for Frame {}

impl Frame {
    /// An empty frame, to be filled by FFmpeg.
    pub(crate) fn alloc() -> Result<NonNull<ff::AVFrame>> {
        // SAFETY: plain allocation, null is handled.
        NonNull::new(unsafe { ff::av_frame_alloc() }).ok_or(Error::Alloc)
    }

    /// Takes ownership of a filled software frame.
    pub(crate) fn from_raw(raw: NonNull<ff::AVFrame>) -> Result<Self> {
        let mut frame = Self { raw, chroma: Chroma::Planar, shift: (1, 1), full_range: false };
        // SAFETY: `raw` is a valid frame owned by us.
        let f = unsafe { raw.as_ref() };
        let is = |p: ff::AVPixelFormat| f.format == p as i32;
        if is(AV_PIX_FMT_NV12) {
            frame.chroma = Chroma::Interleaved;
        } else if is(AV_PIX_FMT_YUV422P) || is(AV_PIX_FMT_YUVJ422P) {
            frame.shift = (1, 0);
        } else if is(AV_PIX_FMT_YUV444P) || is(AV_PIX_FMT_YUVJ444P) {
            frame.shift = (0, 0);
        } else if !(is(AV_PIX_FMT_YUV420P) || is(AV_PIX_FMT_YUVJ420P)) {
            return Err(Error::PixelFormat(f.format));
        }
        frame.full_range = f.color_range == ff::AVColorRange::AVCOL_RANGE_JPEG
            || is(AV_PIX_FMT_YUVJ420P)
            || is(AV_PIX_FMT_YUVJ422P)
            || is(AV_PIX_FMT_YUVJ444P);
        let needed = if frame.chroma == Chroma::Interleaved { 2 } else { 3 };
        let valid = f.width > 0
            && f.height > 0
            && (0..needed).all(|i| !f.data[i].is_null() && f.linesize[i] > 0);
        if valid { Ok(frame) } else { Err(Error::PixelFormat(f.format)) }
    }

    fn raw(&self) -> &ff::AVFrame {
        // SAFETY: valid for as long as `self`.
        unsafe { self.raw.as_ref() }
    }

    pub fn width(&self) -> u32 {
        self.raw().width as u32
    }

    pub fn height(&self) -> u32 {
        self.raw().height as u32
    }

    pub fn chroma(&self) -> Chroma {
        self.chroma
    }

    pub fn full_range(&self) -> bool {
        self.full_range
    }

    /// Whether to convert with BT.709 rather than BT.601 coefficients. Streams
    /// that do not say follow the usual convention: BT.709 for HD.
    pub fn bt709(&self) -> bool {
        use ff::AVColorSpace::*;
        match self.raw().colorspace {
            AVCOL_SPC_BT709 => true,
            AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M => false,
            _ => self.height() >= 720,
        }
    }

    /// Y, then UV or U and V. For interleaved chroma the width counts pairs.
    pub fn planes(&self) -> Vec<Plane<'_>> {
        let f = self.raw();
        let chroma = |size: u32, shift: u32| (size + (1 << shift) - 1) >> shift;
        let (cw, ch) = (chroma(self.width(), self.shift.0), chroma(self.height(), self.shift.1));
        let layout: &[(u32, u32, u32)] = match self.chroma {
            Chroma::Interleaved => &[(self.width(), self.height(), 1), (cw, ch, 2)],
            Chroma::Planar => &[(self.width(), self.height(), 1), (cw, ch, 1), (cw, ch, 1)],
        };
        layout
            .iter()
            .enumerate()
            .map(|(i, &(width, height, bytes))| {
                let stride = f.linesize[i] as usize;
                let len = stride * (height as usize - 1) + (width * bytes) as usize;
                Plane {
                    // SAFETY: from_raw checked the pointer and stride; FFmpeg
                    // guarantees `stride` bytes per row for `height` rows.
                    data: unsafe { std::slice::from_raw_parts(f.data[i], len) },
                    stride: stride as u32,
                    width,
                    height,
                }
            })
            .collect()
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        let mut p = self.raw.as_ptr();
        // SAFETY: we own the frame and never use it again.
        unsafe { ff::av_frame_free(&mut p) };
    }
}
