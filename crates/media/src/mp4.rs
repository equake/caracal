//! Recordings kept as MP4 files, with the video as the device sent it and the sound in
//! AAC, which MP4 players expect.

use std::ffi::CString;
use std::path::Path;
use std::ptr::{self, NonNull};

use ffmpeg_sys_next as ff;
use nvr_device::VideoCodec;

use crate::decoder::headers;
use crate::{Decoder, Error, Result, check};

/// Of the times given, in microseconds.
const MICROS: ff::AVRational = ff::AVRational { num: 1, den: 1_000_000 };
/// Plenty for speech and the noise of a street.
const SOUND_BITS: i64 = 32_000;

/// A file being written. Dropped before [`Mp4::finish`], it is left incomplete: the
/// caller removes it.
pub struct Mp4 {
    format: NonNull<ff::AVFormatContext>,
    packet: NonNull<ff::AVPacket>,
    video: ff::AVRational,
    sound: Option<Sound>,
    /// The last picture, until the next tells how long it lasts.
    held: Option<Held>,
    /// How long the one before lasted.
    step: i64,
}

struct Held {
    data: Vec<u8>,
    key: bool,
    pts: i64,
}

// SAFETY: FFmpeg contexts without thread affinity, only used through &mut.
unsafe impl Send for Mp4 {}

struct Sound {
    encoder: NonNull<ff::AVCodecContext>,
    frame: NonNull<ff::AVFrame>,
    stream: i32,
    base: ff::AVRational,
    /// Samples still short of a frame of the encoder.
    waiting: Vec<f32>,
    /// Of the next sample, in samples since the start of the file.
    next: Option<i64>,
}

impl Mp4 {
    /// From the first key frame, which tells the picture size and, for H.264 and H.265,
    /// carries the parameter sets. With `sound_rate`, the file also has sound at that
    /// many samples a second.
    pub fn create(
        path: &Path,
        codec: VideoCodec,
        key_frame: &[u8],
        sound_rate: Option<u32>,
    ) -> Result<Self> {
        let picture = Decoder::new(codec, None)?.decode(key_frame)?.ok_or(Error::MissingHeaders)?;
        let extradata = match codec {
            VideoCodec::H264 => Some(headers(key_frame, false).ok_or(Error::MissingHeaders)?),
            VideoCodec::H265 => Some(headers(key_frame, true).ok_or(Error::MissingHeaders)?),
            VideoCodec::Mjpeg => None,
        };
        let name = path.to_str().ok_or(Error::Path)?;
        let name = CString::new(name).map_err(|_| Error::Path)?;
        let mut format = ptr::null_mut();
        // SAFETY: the out-pointer is valid and the names live through the call.
        check("create file", unsafe {
            ff::avformat_alloc_output_context2(
                &mut format,
                ptr::null(),
                c"mp4".as_ptr(),
                name.as_ptr(),
            )
        })?;
        let format = NonNull::new(format).ok_or(Error::Alloc)?;
        // SAFETY: plain allocation, null is handled.
        let packet = match NonNull::new(unsafe { ff::av_packet_alloc() }) {
            Some(p) => p,
            None => {
                // SAFETY: nothing else owns it yet.
                unsafe { ff::avformat_free_context(format.as_ptr()) };
                return Err(Error::Alloc);
            }
        };
        let mut this = Self { format, packet, video: MICROS, sound: None, held: None, step: 0 };
        // SAFETY: every pointer is checked; `this` frees what is allocated on any error.
        unsafe {
            let f = this.format.as_ptr();
            let stream =
                NonNull::new(ff::avformat_new_stream(f, ptr::null())).ok_or(Error::Alloc)?;
            let par = &mut *(*stream.as_ptr()).codecpar;
            par.codec_type = ff::AVMediaType::AVMEDIA_TYPE_VIDEO;
            par.codec_id = match codec {
                VideoCodec::H264 => ff::AVCodecID::AV_CODEC_ID_H264,
                VideoCodec::H265 => ff::AVCodecID::AV_CODEC_ID_HEVC,
                VideoCodec::Mjpeg => ff::AVCodecID::AV_CODEC_ID_MJPEG,
            };
            if codec == VideoCodec::H265 {
                // What Apple's players want.
                par.codec_tag = u32::from_le_bytes(*b"hvc1");
            }
            par.width = picture.width() as i32;
            par.height = picture.height() as i32;
            if let Some(headers) = extradata {
                let padding = ff::AV_INPUT_BUFFER_PADDING_SIZE as usize;
                let buf = ff::av_mallocz(headers.len() + padding).cast::<u8>();
                if buf.is_null() {
                    return Err(Error::Alloc);
                }
                ptr::copy_nonoverlapping(headers.as_ptr(), buf, headers.len());
                par.extradata = buf;
                par.extradata_size = headers.len() as i32;
            }
            (*stream.as_ptr()).time_base = MICROS;
            if let Some(rate) = sound_rate {
                this.sound = Some(Sound::new(f, rate)?);
            }
            check("open file", ff::avio_open(&mut (*f).pb, name.as_ptr(), ff::AVIO_FLAG_WRITE))?;
            // The index first, so that players start before reading the whole file.
            let mut options = ptr::null_mut();
            ff::av_dict_set(&mut options, c"movflags".as_ptr(), c"+faststart".as_ptr(), 0);
            let written = ff::avformat_write_header(f, &mut options);
            ff::av_dict_free(&mut options);
            check("write header", written)?;
            this.video = (*stream.as_ptr()).time_base;
            // Until the second picture tells.
            this.step = ff::av_rescale_q(40_000, MICROS, this.video);
        }
        Ok(this)
    }

    /// One access unit, recorded `at` microseconds after the start of the file.
    pub fn video(&mut self, data: &[u8], key: bool, at: i64) -> Result<()> {
        // SAFETY: plain arithmetic.
        let mut pts = unsafe { ff::av_rescale_q(at, MICROS, self.video) };
        // Each picture lasts until the next, so it waits for it.
        if let Some(held) = self.held.take() {
            pts = pts.max(held.pts + 1);
            self.step = pts - held.pts;
            self.put(&held, self.step)?;
        }
        self.held = Some(Held { data: data.to_vec(), key, pts });
        Ok(())
    }

    fn put(&mut self, picture: &Held, duration: i64) -> Result<()> {
        // SAFETY: av_new_packet allocates the size asked for plus padding; writing
        // takes the packet's contents and leaves it blank.
        unsafe {
            let pkt = self.packet.as_ptr();
            let size = i32::try_from(picture.data.len()).map_err(|_| Error::Alloc)?;
            check("allocate packet", ff::av_new_packet(pkt, size))?;
            ptr::copy_nonoverlapping(picture.data.as_ptr(), (*pkt).data, picture.data.len());
            (*pkt).pts = picture.pts;
            (*pkt).dts = picture.pts;
            (*pkt).duration = duration;
            (*pkt).stream_index = 0;
            if picture.key {
                (*pkt).flags |= ff::AV_PKT_FLAG_KEY;
            }
            check("write picture", ff::av_interleaved_write_frame(self.format.as_ptr(), pkt))
                .map(drop)
        }
    }

    /// Samples heard `at` microseconds after the start of the file, about: those that
    /// follow each other are kept so, but sound missing is made up with silence, and
    /// sound too early is left out, so as to keep with the pictures. Ignored without
    /// sound.
    pub fn sound(&mut self, samples: &[i16], at: i64) -> Result<()> {
        let Some(sound) = self.sound.as_mut() else { return Ok(()) };
        // SAFETY: plain arithmetic.
        let at = unsafe { ff::av_rescale_q(at.max(0), MICROS, sound.base) };
        let next = *sound.next.get_or_insert(at);
        let off = at - (next + sound.waiting.len() as i64);
        // Half a second, in samples.
        let slack = i64::from(sound.base.den / sound.base.num.max(1)) / 2;
        if off > slack {
            sound.waiting.resize(sound.waiting.len() + off as usize, 0.0);
        } else if off < -slack {
            return Ok(());
        }
        sound.waiting.extend(samples.iter().map(|s| f32::from(*s) / 32768.0));
        let size = sound.frame_size();
        while sound.waiting.len() >= size {
            let rest = sound.waiting.split_off(size);
            let frame = std::mem::replace(&mut sound.waiting, rest);
            sound.encode(Some(&frame))?;
            sound.drain(self.format, self.packet)?;
        }
        Ok(())
    }

    /// Writes what is left and the index. Until then the file cannot be played.
    pub fn finish(mut self) -> Result<()> {
        if let Some(held) = self.held.take() {
            self.put(&held, self.step)?;
        }
        if let Some(sound) = self.sound.as_mut() {
            if !sound.waiting.is_empty() && sound.next.is_some() {
                let mut last = std::mem::take(&mut sound.waiting);
                last.resize(sound.frame_size(), 0.0);
                sound.encode(Some(&last))?;
                sound.drain(self.format, self.packet)?;
            }
            sound.encode(None)?;
            sound.drain(self.format, self.packet)?;
        }
        // SAFETY: the header was written in `create`.
        check("write index", unsafe { ff::av_write_trailer(self.format.as_ptr()) })?;
        Ok(())
    }
}

impl Drop for Mp4 {
    fn drop(&mut self) {
        // SAFETY: we own all of these and never use them again.
        unsafe {
            let f = self.format.as_ptr();
            if !(*f).pb.is_null() {
                ff::avio_closep(&mut (*f).pb);
            }
            ff::avformat_free_context(f);
            let mut p = self.packet.as_ptr();
            ff::av_packet_free(&mut p);
        }
    }
}

impl Drop for Sound {
    fn drop(&mut self) {
        // SAFETY: we own both and never use them again.
        unsafe {
            let mut e = self.encoder.as_ptr();
            ff::avcodec_free_context(&mut e);
            let mut f = self.frame.as_ptr();
            ff::av_frame_free(&mut f);
        }
    }
}

impl Sound {
    /// Opens the encoder and adds its stream.
    ///
    /// # Safety
    /// `format` must be a valid output context whose header is not written yet.
    unsafe fn new(format: *mut ff::AVFormatContext, rate: u32) -> Result<Self> {
        // SAFETY: as promised by the caller; allocations are checked, and the encoder is
        // freed on errors once it is owned by `Sound`.
        unsafe {
            let codec = ff::avcodec_find_encoder(ff::AVCodecID::AV_CODEC_ID_AAC);
            if codec.is_null() {
                return Err(Error::MissingDecoder("aac encoder"));
            }
            let encoder = NonNull::new(ff::avcodec_alloc_context3(codec)).ok_or(Error::Alloc)?;
            let frame = match NonNull::new(ff::av_frame_alloc()) {
                Some(f) => f,
                None => {
                    let mut e = encoder.as_ptr();
                    ff::avcodec_free_context(&mut e);
                    return Err(Error::Alloc);
                }
            };
            let base = ff::AVRational { num: 1, den: rate as i32 };
            let mut this = Self { encoder, frame, stream: 0, base, waiting: vec![], next: None };
            let e = &mut *encoder.as_ptr();
            e.sample_fmt = ff::AVSampleFormat::AV_SAMPLE_FMT_FLTP;
            e.sample_rate = rate as i32;
            ff::av_channel_layout_default(&mut e.ch_layout, 1);
            e.bit_rate = SOUND_BITS;
            e.time_base = base;
            // MP4 keeps the setup of the encoder in its index.
            e.flags |= ff::AV_CODEC_FLAG_GLOBAL_HEADER as i32;
            check("open sound encoder", ff::avcodec_open2(e, codec, ptr::null_mut()))?;
            let stream =
                NonNull::new(ff::avformat_new_stream(format, ptr::null())).ok_or(Error::Alloc)?;
            check(
                "describe sound",
                ff::avcodec_parameters_from_context((*stream.as_ptr()).codecpar, e),
            )?;
            (*stream.as_ptr()).time_base = base;
            let f = &mut *frame.as_ptr();
            f.format = e.sample_fmt as i32;
            f.sample_rate = e.sample_rate;
            f.nb_samples = e.frame_size;
            check("copy channels", ff::av_channel_layout_copy(&mut f.ch_layout, &e.ch_layout))?;
            check("allocate sound", ff::av_frame_get_buffer(f, 0))?;
            this.stream = (*stream.as_ptr()).index;
            Ok(this)
        }
    }

    /// Writes what the encoder has ready.
    fn drain(
        &self,
        format: NonNull<ff::AVFormatContext>,
        packet: NonNull<ff::AVPacket>,
    ) -> Result<()> {
        loop {
            // SAFETY: both contexts are open; writing takes the packet's contents.
            unsafe {
                let pkt = packet.as_ptr();
                match ff::avcodec_receive_packet(self.encoder.as_ptr(), pkt) {
                    e if e == ff::AVERROR(ff::EAGAIN) || e == ff::AVERROR_EOF => return Ok(()),
                    e => check("encode sound", e)?,
                };
                (*pkt).stream_index = self.stream;
                let stream = *(*format.as_ptr()).streams.add(self.stream as usize);
                ff::av_packet_rescale_ts(pkt, self.base, (*stream).time_base);
                check("write sound", ff::av_interleaved_write_frame(format.as_ptr(), pkt))?;
            }
        }
    }

    fn frame_size(&self) -> usize {
        // SAFETY: an open encoder.
        unsafe { self.encoder.as_ref() }.frame_size.max(1) as usize
    }

    /// One frame of samples, or none to flush the encoder.
    fn encode(&mut self, samples: Option<&[f32]>) -> Result<()> {
        // SAFETY: the frame was allocated for the encoder's frame size, of one plane.
        unsafe {
            let Some(samples) = samples else {
                let sent = ff::avcodec_send_frame(self.encoder.as_ptr(), ptr::null());
                return if sent == ff::AVERROR_EOF {
                    Ok(())
                } else {
                    check("end sound", sent).map(drop)
                };
            };
            let f = self.frame.as_ptr();
            check("prepare sound", ff::av_frame_make_writable(f))?;
            let plane = (*f).data[0].cast::<f32>();
            ptr::copy_nonoverlapping(
                samples.as_ptr(),
                plane,
                samples.len().min((*f).nb_samples as usize),
            );
            let next = self.next.unwrap_or(0);
            (*f).pts = next;
            self.next = Some(next + i64::from((*f).nb_samples));
            check("encode sound", ff::avcodec_send_frame(self.encoder.as_ptr(), f)).map(drop)
        }
    }
}
