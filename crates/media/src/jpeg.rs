use jpeg_encoder::{Encoder, EncodingError, ImageBuffer, JpegColorType, SamplingFactor};

use nvr_device::VideoCodec;

use crate::{Chroma, Decoder, Error, Frame, Plane, Result};

impl Frame {
    /// The whole picture as a JPEG file.
    pub fn to_jpeg(&self, quality: u8) -> Result<Vec<u8>> {
        let size = |v: u32| u16::try_from(v).map_err(|_| Error::Jpeg("too large".into()));
        let picture = Picture {
            width: size(self.width())?,
            height: size(self.height())?,
            interleaved: self.chroma() == Chroma::Interleaved,
            matrix: matrix(self),
            offset: if self.full_range() { 0.0 } else { 16.0 },
            planes: self.planes(),
        };
        let mut out = Vec::new();
        let mut encoder = Encoder::new(&mut out, quality);
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
        encoder.encode_image(picture).map_err(|e: EncodingError| Error::Jpeg(e.to_string()))?;
        Ok(out)
    }
}

/// A small picture, 3 bytes for each point.
pub struct Rgb {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}

/// Reads a JPEG file, made smaller if it is wider than `max_width`.
pub fn read_jpeg(file: &[u8], max_width: u32) -> Result<Rgb> {
    let frame = Decoder::new(VideoCodec::Mjpeg, None)?
        .decode(file)?
        .ok_or_else(|| Error::Jpeg("no picture in it".into()))?;
    let width = frame.width().min(max_width).max(1);
    let height = (frame.height() * width / frame.width()).max(1);
    let planes = frame.planes();
    let interleaved = frame.chroma() == Chroma::Interleaved;
    let mut data = Vec::with_capacity((width * height * 3) as usize);
    for y in 0..height {
        for x in 0..width {
            // The nearest point: good enough for something small.
            let at = |p: &Plane<'_>, step: u32, offset: u32| {
                let (px, py) = (x * p.width / width, y * p.height / height);
                f32::from(p.data[(py * p.stride + px * step + offset) as usize])
            };
            let luma = at(&planes[0], 1, 0);
            let (cb, cr) = if interleaved {
                (at(&planes[1], 2, 0), at(&planes[1], 2, 1))
            } else {
                (at(&planes[1], 1, 0), at(&planes[2], 1, 0))
            };
            let (cb, cr) = (cb - 128.0, cr - 128.0);
            // A JPEG is always full range BT.601. Saturates.
            data.push((luma + 1.402 * cr + 0.5) as u8);
            data.push((luma - 0.344_136 * cb - 0.714_136 * cr + 0.5) as u8);
            data.push((luma + 1.772 * cb + 0.5) as u8);
        }
    }
    Ok(Rgb { width, height, data })
}

struct Picture<'a> {
    width: u16,
    height: u16,
    interleaved: bool,
    /// From the stream's YUV to that of JPEG: full range BT.601.
    matrix: [[f32; 3]; 3],
    offset: f32,
    planes: Vec<Plane<'a>>,
}

impl ImageBuffer for Picture<'_> {
    fn get_jpeg_color_type(&self) -> JpegColorType {
        JpegColorType::Ycbcr
    }

    fn width(&self) -> u16 {
        self.width
    }

    fn height(&self) -> u16 {
        self.height
    }

    fn fill_buffers(&self, y: u16, buffers: &mut [Vec<u8>; 4]) {
        let (width, height) = (usize::from(self.width), u32::from(self.height));
        let row = |p: &Plane<'_>| {
            let line = u32::from(y) * p.height / height;
            (p.stride * line) as usize
        };
        let luma = &self.planes[0].data[row(&self.planes[0])..][..width];
        let chroma = &self.planes[1];
        let per_line = chroma.width as usize;
        let u = &chroma.data[row(chroma)..];
        let v = self.planes.get(2).map_or(u, |p| &p.data[row(p)..]);
        for (x, luma) in luma.iter().enumerate() {
            let c = x * per_line / width;
            let (cb, cr) = if self.interleaved { (u[2 * c], u[2 * c + 1]) } else { (u[c], v[c]) };
            let yuv =
                [f32::from(*luma) - self.offset, f32::from(cb) - 128.0, f32::from(cr) - 128.0];
            for (i, (row, buffer)) in self.matrix.iter().zip(buffers.iter_mut()).enumerate() {
                let value = row[0] * yuv[0] + row[1] * yuv[1] + row[2] * yuv[2];
                let base = if i == 0 { 0.5 } else { 128.5 };
                // Saturates.
                buffer.push((value + base) as u8);
            }
        }
    }
}

fn matrix(frame: &Frame) -> [[f32; 3]; 3] {
    let (kr, kb): (f32, f32) = if frame.bt709() { (0.2126, 0.0722) } else { (0.299, 0.114) };
    let kg = 1.0 - kr - kb;
    let (luma, chroma) =
        if frame.full_range() { (1.0, 1.0) } else { (255.0 / 219.0, 255.0 / 224.0) };
    // Columns: what one unit of Y, U and V adds to each of R, G and B.
    let rgb = [
        [luma; 3],
        [0.0, -chroma * 2.0 * kb * (1.0 - kb) / kg, chroma * 2.0 * (1.0 - kb)],
        [chroma * 2.0 * (1.0 - kr), -chroma * 2.0 * kr * (1.0 - kr) / kg, 0.0],
    ];
    let mut out = [[0.0; 3]; 3];
    for (i, [r, g, b]) in rgb.into_iter().enumerate() {
        let y = 0.299 * r + 0.587 * g + 0.114 * b;
        out[0][i] = y;
        out[1][i] = (b - y) / 1.772;
        out[2][i] = (r - y) / 1.402;
    }
    out
}
