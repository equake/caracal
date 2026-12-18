use std::ffi::CStr;
use std::ptr::{self, NonNull};

use ffmpeg_sys_next as ff;
use nvr_device::VideoCodec;

use crate::{Error, Frame, Result, check};

#[cfg(any(target_os = "macos", target_os = "ios"))]
const HW: (ff::AVHWDeviceType, ff::AVPixelFormat) =
    (ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX, ff::AVPixelFormat::AV_PIX_FMT_VIDEOTOOLBOX);
#[cfg(windows)]
const HW: (ff::AVHWDeviceType, ff::AVPixelFormat) =
    (ff::AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA, ff::AVPixelFormat::AV_PIX_FMT_D3D11);
#[cfg(target_os = "android")]
const HW: (ff::AVHWDeviceType, ff::AVPixelFormat) =
    (ff::AVHWDeviceType::AV_HWDEVICE_TYPE_MEDIACODEC, ff::AVPixelFormat::AV_PIX_FMT_MEDIACODEC);
#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android", windows)))]
const HW: (ff::AVHWDeviceType, ff::AVPixelFormat) =
    (ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI, ff::AVPixelFormat::AV_PIX_FMT_VAAPI);

/// MediaCodec is a separate decoder in FFmpeg, not a hwaccel of the normal one. It
/// returns frames already in system memory.
const SEPARATE_DECODER: bool = cfg!(target_os = "android");
/// Whether only a handful of streams fit in the hardware at once, so that a new one
/// has to wait for others to leave.
pub const FEW_HW_DECODERS: bool = cfg!(target_os = "android");

/// The GPU's video engine. One instance is shared by every decoder.
pub struct HwDevice(NonNull<ff::AVBufferRef>);

// SAFETY: an AVBufferRef to a device context, which FFmpeg allows sharing
// between decoders on different threads.
unsafe impl Send for HwDevice {}
unsafe impl Sync for HwDevice {}

impl HwDevice {
    /// Fails on machines without a usable video engine; decode in software then.
    pub fn open() -> Result<Self> {
        let mut dev = ptr::null_mut();
        // SAFETY: out-pointer is valid; null device means "pick the default".
        check("open hardware device", unsafe {
            ff::av_hwdevice_ctx_create(&mut dev, HW.0, ptr::null(), ptr::null_mut(), 0)
        })?;
        NonNull::new(dev).map(Self).ok_or(Error::Alloc)
    }
}

impl Drop for HwDevice {
    fn drop(&mut self) {
        let mut p = self.0.as_ptr();
        // SAFETY: we own this reference.
        unsafe { ff::av_buffer_unref(&mut p) };
    }
}

pub struct Decoder {
    ctx: Context,
    packet: NonNull<ff::AVPacket>,
    on_gpu: bool,
    /// Still to switch to the separate hardware decoder, which must be told the
    /// picture size before it opens. The first frame, decoded in software, has it.
    switch: bool,
}

// SAFETY: the context has no thread affinity and is only used through &mut.
unsafe impl Send for Decoder {}

impl Decoder {
    /// With `hw`, streams the GPU cannot handle still fall back to software.
    pub fn new(codec: VideoCodec, hw: Option<&HwDevice>) -> Result<Self> {
        let name = match codec {
            VideoCodec::H264 => c"h264",
            VideoCodec::H265 => c"hevc",
            VideoCodec::Mjpeg => c"mjpeg",
        };
        let ctx = Context::open(name, |c| {
            // Frame threading would add a frame of latency per thread.
            c.thread_count = 1;
            c.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            if let Some(hw) = hw.filter(|_| !SEPARATE_DECODER) {
                // SAFETY: `hw` holds a valid reference; the context owns the new one.
                c.hw_device_ctx = unsafe { ff::av_buffer_ref(hw.0.as_ptr()) };
                c.get_format = Some(pick_format);
            }
            Ok(())
        })?;
        // SAFETY: plain allocation, null is handled.
        let packet = NonNull::new(unsafe { ff::av_packet_alloc() }).ok_or(Error::Alloc)?;
        let switch = SEPARATE_DECODER && hw.is_some() && codec != VideoCodec::Mjpeg;
        Ok(Self { ctx, packet, on_gpu: false, switch })
    }

    /// Whether the last frame came from the GPU.
    pub fn on_gpu(&self) -> bool {
        self.on_gpu
    }

    /// Decodes one access unit and returns the newest picture, if any.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Frame>> {
        self.send(data)?;
        let mut newest = None;
        while let Some(frame) = self.receive()? {
            newest = Some(frame);
        }
        let newest = newest.map(|f| self.download(f)).transpose()?;
        if let Some(frame) = newest.as_ref().filter(|_| self.switch) {
            self.switch = false;
            match self.switch_decoder(frame.width(), frame.height(), data) {
                Ok(()) => self.on_gpu = true,
                Err(e) => log::warn!("staying in software: {e}"),
            }
        }
        Ok(newest)
    }

    /// Replaces the software decoder, replaying the key frame it just decoded.
    fn switch_decoder(&mut self, width: u32, height: u32, key_frame: &[u8]) -> Result<()> {
        // SAFETY: the codec descriptor of an open context is always set.
        let id = unsafe { (*self.ctx.0.as_ptr()).codec_id };
        let name = match id {
            ff::AVCodecID::AV_CODEC_ID_H264 => c"h264_mediacodec",
            _ => c"hevc_mediacodec",
        };
        let hevc = id == ff::AVCodecID::AV_CODEC_ID_HEVC;
        // FFmpeg aborts the process when opening this decoder without them.
        let headers = headers(key_frame, hevc).ok_or(Error::MissingHeaders)?;
        let padding = ff::AV_INPUT_BUFFER_PADDING_SIZE as usize;
        let hardware = Context::open(name, |c| {
            c.width = width as i32;
            c.height = height as i32;
            // SAFETY: the buffer has room for the headers plus the zeroed padding
            // FFmpeg wants; the context owns and frees it.
            unsafe {
                let buf = ff::av_mallocz(headers.len() + padding).cast::<u8>();
                if buf.is_null() {
                    return Err(Error::Alloc);
                }
                ptr::copy_nonoverlapping(headers.as_ptr(), buf, headers.len());
                c.extradata = buf;
                c.extradata_size = headers.len() as i32;
            }
            Ok(())
        })?;
        let software = std::mem::replace(&mut self.ctx, hardware);
        self.send(key_frame).inspect_err(|_| self.ctx = software)
    }

    fn send(&mut self, data: &[u8]) -> Result<()> {
        let size = i32::try_from(data.len()).map_err(|_| Error::Alloc)?;
        // SAFETY: av_new_packet allocates `size` bytes plus the zeroed padding
        // the bitstream readers rely on. Frames are freed on every path.
        unsafe {
            let pkt = self.packet.as_ptr();
            check("allocate packet", ff::av_new_packet(pkt, size))?;
            ptr::copy_nonoverlapping(data.as_ptr(), (*pkt).data, data.len());
            let sent = ff::avcodec_send_packet(self.ctx.0.as_ptr(), pkt);
            ff::av_packet_unref(pkt);
            check("decode", sent).map(drop)
        }
    }

    fn receive(&mut self) -> Result<Option<Owned>> {
        let frame = Owned(Frame::alloc()?);
        // SAFETY: both pointers are valid.
        match unsafe { ff::avcodec_receive_frame(self.ctx.0.as_ptr(), frame.0.as_ptr()) } {
            e if e == ff::AVERROR(ff::EAGAIN) || e == ff::AVERROR_EOF => Ok(None),
            e => check("receive frame", e).map(|_| Some(frame)),
        }
    }

    fn download(&mut self, frame: Owned) -> Result<Frame> {
        if self.on_gpu && SEPARATE_DECODER {
            return Frame::from_raw(frame.into_raw());
        }
        // SAFETY: valid frame owned by us.
        self.on_gpu = unsafe { frame.0.as_ref() }.format == HW.1 as i32;
        if !self.on_gpu {
            return Frame::from_raw(frame.into_raw());
        }
        let out = Owned(Frame::alloc()?);
        // SAFETY: both frames are valid; FFmpeg allocates the destination.
        unsafe {
            check(
                "download frame",
                ff::av_hwframe_transfer_data(out.0.as_ptr(), frame.0.as_ptr(), 0),
            )?;
            check(
                "copy frame properties",
                ff::av_frame_copy_props(out.0.as_ptr(), frame.0.as_ptr()),
            )?;
        }
        Frame::from_raw(out.into_raw())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        let mut p = self.packet.as_ptr();
        // SAFETY: we own it and never use it again.
        unsafe { ff::av_packet_free(&mut p) };
    }
}

/// An open codec context.
struct Context(NonNull<ff::AVCodecContext>);

impl Context {
    fn open(
        name: &'static CStr,
        setup: impl FnOnce(&mut ff::AVCodecContext) -> Result<()>,
    ) -> Result<Self> {
        // SAFETY: allocations are null-checked, and `this` frees the context if
        // opening it fails.
        unsafe {
            let codec = ff::avcodec_find_decoder_by_name(name.as_ptr());
            if codec.is_null() {
                return Err(Error::MissingDecoder(name.to_str().unwrap_or_default()));
            }
            let this = Self(NonNull::new(ff::avcodec_alloc_context3(codec)).ok_or(Error::Alloc)?);
            setup(&mut *this.0.as_ptr())?;
            check("open decoder", ff::avcodec_open2(this.0.as_ptr(), codec, ptr::null_mut()))?;
            Ok(this)
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        let mut p = self.0.as_ptr();
        // SAFETY: we own it and never use it again.
        unsafe { ff::avcodec_free_context(&mut p) };
    }
}

/// Frees the AVFrame unless it is handed over.
struct Owned(NonNull<ff::AVFrame>);

impl Owned {
    fn into_raw(self) -> NonNull<ff::AVFrame> {
        let raw = self.0;
        std::mem::forget(self);
        raw
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        let mut p = self.0.as_ptr();
        // SAFETY: we own the frame.
        unsafe { ff::av_frame_free(&mut p) };
    }
}

/// Prefers the GPU format when offered, else FFmpeg's software default.
unsafe extern "C" fn pick_format(
    ctx: *mut ff::AVCodecContext,
    formats: *const ff::AVPixelFormat,
) -> ff::AVPixelFormat {
    // SAFETY: FFmpeg passes a list terminated by AV_PIX_FMT_NONE.
    unsafe {
        let mut p = formats;
        while *p != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *p == HW.1 {
                return *p;
            }
            p = p.add(1);
        }
        // The list no longer offers the GPU: let FFmpeg pick without it.
        ff::avcodec_default_get_format(ctx, formats)
    }
}

/// What precedes the first picture slice of an Annex B access unit: the parameter
/// sets, if it is a key frame. `None` if it has no parameter sets.
pub(crate) fn headers(unit: &[u8], hevc: bool) -> Option<&[u8]> {
    let mut has_sps = false;
    for (i, w) in unit.windows(4).enumerate() {
        let [0, 0, 1, header] = *w else { continue };
        let (slice, sps) = if hevc {
            let kind = header >> 1 & 0x3F;
            (kind < 32, kind == 33)
        } else {
            let kind = header & 0x1F;
            ((1..=5).contains(&kind), kind == 7)
        };
        if slice {
            return has_sps.then_some(&unit[..i]);
        }
        has_sps |= sps;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::headers;

    #[test]
    fn headers_end_at_the_first_slice() {
        let h264 = [0, 0, 1, 0x67, 9, 0, 0, 1, 0x68, 9, 0, 0, 1, 0x65, 9];
        assert_eq!(headers(&h264, false), Some(&h264[..10]));
        let hevc = [0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0, 1, 0x44, 1, 0, 0, 1, 0x26, 1];
        assert_eq!(headers(&hevc, true), Some(&hevc[..15]));
        assert_eq!(headers(&[0, 0, 1, 0x65, 9], false), None);
        assert_eq!(headers(&[], true), None);
    }
}
