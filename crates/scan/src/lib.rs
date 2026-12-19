//! Finds QR codes in pictures of a phone's camera, given the brightness alone. Used by
//! the apps for phones only, so that the others do not carry the decoder.

/// More than this costs time without reading better.
const LARGEST: usize = 1000;

/// One plane of a picture, as cameras give it.
pub struct Luma<'a> {
    pub data: &'a [u8],
    pub width: usize,
    pub height: usize,
    /// From one row to the next.
    pub stride: usize,
}

impl Luma<'_> {
    /// The largest square in the middle, turned clockwise by so many quarters. `None` if
    /// there are fewer bytes than the sizes say.
    pub fn middle(&self, quarters: u32) -> Option<Square> {
        let whole = self.width.min(self.height);
        let last = self.height.checked_sub(1)?.checked_mul(self.stride)?.checked_add(self.width)?;
        if whole == 0 || self.stride < self.width || last > self.data.len() {
            return None;
        }
        let step = whole.div_ceil(LARGEST);
        let side = whole / step;
        let (left, top) = ((self.width - whole) / 2, (self.height - whole) / 2);
        let mut data = Vec::with_capacity(side * side);
        for y in 0..side {
            for x in 0..side {
                let (x, y) = match quarters % 4 {
                    0 => (x, y),
                    1 => (y, side - 1 - x),
                    2 => (side - 1 - x, side - 1 - y),
                    _ => (side - 1 - y, x),
                };
                data.push(self.data[(top + y * step) * self.stride + left + x * step]);
            }
        }
        Some(Square { side, data })
    }
}

/// What the user aims at.
pub struct Square {
    pub side: usize,
    /// Row by row, `side` bytes each.
    pub data: Vec<u8>,
}

impl Square {
    /// The text of the QR code in it, if any. It may be a secret.
    pub fn read(&self) -> Option<String> {
        // Softened, the noise of dark places goes away. It costs fine detail, so only
        // after trying without.
        self.decode(self.data.clone()).or_else(|| self.decode(self.softened()?))
    }

    fn decode(&self, data: Vec<u8>) -> Option<String> {
        let side = u32::try_from(self.side).ok()?;
        let mut hints = rxing::DecodeHints::default();
        let format = Some(rxing::BarcodeFormat::QR_CODE);
        rxing::helpers::detect_in_luma_with_hints(data, side, side, format, &mut hints)
            .ok()
            .map(|found| found.getText().to_owned())
    }

    /// Each point averaged with those around it.
    fn softened(&self) -> Option<Vec<u8>> {
        let side = self.side;
        if side < 3 {
            return None;
        }
        let mut rows = vec![0u16; side * side];
        for (from, to) in self.data.chunks_exact(side).zip(rows.chunks_exact_mut(side)) {
            for (around, to) in from.windows(3).zip(&mut to[1..]) {
                *to = u16::from(around[0]) + 2 * u16::from(around[1]) + u16::from(around[2]);
            }
        }
        let mut out = self.data.clone();
        for y in 1..side - 1 {
            for x in 1..side - 1 {
                let i = y * side + x;
                out[i] = ((rows[i - side] + 2 * rows[i] + rows[i + side]) / 16) as u8;
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "http://d.xmeye.net/xmeye?sv=ZTBiOTA3MTQ1MjQ3YTAzYocF6Upn860cVs28KxeoOje3W0PXy/HoHHhlSgK2EiqMywjw0Mi4zXNVcGnsaJNy8Q==";

    /// A code in the middle of a wide picture with padded rows, dark as 128 - contrast.
    fn picture(contrast: f32, noise: i32) -> (Vec<u8>, usize, usize, usize) {
        let code = qrcode::QrCode::new(TEXT).unwrap();
        let (modules, colors) = (code.width(), code.to_colors());
        let (width, height, stride, size) = (640, 480, 704, 7);
        let (left, top) = ((width - modules * size) / 2, (height - modules * size) / 2);
        let mut seed = 1u32;
        let mut data = vec![0; stride * height];
        for y in 0..height {
            for x in 0..width {
                let at = |v: usize, from: usize| v.checked_sub(from).map(|v| v / size);
                let dark = match (at(x, left), at(y, top)) {
                    (Some(x), Some(y)) if x < modules && y < modules => {
                        colors[y * modules + x] == qrcode::Color::Dark
                    }
                    _ => false,
                };
                // A bell, from adding up several.
                let grain: i32 = (0..4)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        (seed >> 16) as i32 % (2 * noise + 1) - noise
                    })
                    .sum();
                let level = if dark { 128.0 - contrast } else { 128.0 + contrast };
                data[y * stride + x] = (level as i32 + grain / 2).clamp(0, 255) as u8;
            }
        }
        (data, width, height, stride)
    }

    #[test]
    fn reads_a_code_however_it_is_turned() {
        let (data, width, height, stride) = picture(90.0, 4);
        let luma = Luma { data: &data, width, height, stride };
        for quarters in 0..4 {
            let square = luma.middle(quarters).unwrap();
            assert_eq!((square.side, square.data.len()), (480, 480 * 480));
            assert_eq!(square.read().as_deref(), Some(TEXT), "{quarters} quarters");
        }
    }

    #[test]
    fn reads_in_the_dark_only_when_softened() {
        let (data, width, height, stride) = picture(30.0, 24);
        let square = Luma { data: &data, width, height, stride }.middle(0).unwrap();
        assert_eq!(square.decode(square.data.clone()), None);
        assert_eq!(square.read().as_deref(), Some(TEXT));
    }

    #[test]
    fn turns_clockwise() {
        let luma = Luma { data: &[9, 1, 2, 9, 9, 3, 4, 9], width: 4, height: 2, stride: 4 };
        let turned = |quarters| luma.middle(quarters).unwrap().data;
        assert_eq!(turned(0), [1, 2, 3, 4]);
        assert_eq!(turned(1), [3, 1, 4, 2]);
        assert_eq!(turned(2), [4, 3, 2, 1]);
        assert_eq!(turned(3), [2, 4, 1, 3]);
    }

    #[test]
    fn large_pictures_are_reduced() {
        let data = vec![0; 1920 * 1080];
        let luma = Luma { data: &data, width: 1920, height: 1080, stride: 1920 };
        assert_eq!(luma.middle(1).unwrap().side, 540);
    }

    #[test]
    fn nonsense_is_refused() {
        let luma = |len, width, height, stride| {
            Luma { data: &[0; 64][..len], width, height, stride }.middle(0).map(|s| s.read())
        };
        assert_eq!(luma(64, 8, 8, 8), Some(None));
        assert_eq!(luma(1, 1, 1, 1), Some(None));
        assert_eq!(luma(63, 8, 8, 8), None);
        assert_eq!(luma(64, 8, 8, 4), None);
        assert_eq!(luma(0, 0, 0, 0), None);
        assert_eq!(luma(64, 2, usize::MAX, 2), None);
    }
}
