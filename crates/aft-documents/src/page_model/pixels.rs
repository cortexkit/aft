use std::io::Write;

use flate2::{write::ZlibEncoder, Compression, Crc};

use super::Rect;

const LONG_SIDE: u32 = 1600;
const WIRE_BYTES: usize = 2 * 1024 * 1024;

pub struct GrayPage {
    width: u32,
    height: u32,
    gray: Vec<u8>,
}

pub struct Png {
    pub width: u32,
    pub height: u32,
    pub bytes: Vec<u8>,
}

impl GrayPage {
    pub fn new(width: u32, height: u32, gray: Vec<u8>) -> Option<Self> {
        let count = u64::from(width) * u64::from(height);
        (count != 0 && count <= 6_000_000 && gray.len() as u64 == count).then_some(Self {
            width,
            height,
            gray,
        })
    }

    pub fn layout(self, turns: u8) -> Option<(Self, Png)> {
        let upright = self.turn(turns)?;
        // Keep the PDF reader's resolution when it fits: small blocks benefit
        // from the original pixels even if the whole page is larger than a crop.
        if let Some(png) = upright.png() {
            return Some((upright, png));
        }
        let rect = Rect([0, 0, upright.width, upright.height]);
        upright.encode(rect)
    }

    pub fn crop(&self, rect: Rect) -> Option<Png> {
        self.encode(rect).map(|(_, png)| png)
    }

    fn encode(&self, rect: Rect) -> Option<(Self, Png)> {
        let resized = self.sample(rect, LONG_SIDE)?;
        if let Some(png) = resized.png() {
            return Some((resized, png));
        }
        // A high-entropy square grayscale image can exceed 2 MiB even
        // compressed. 1200² bytes plus PNG framing fit without compression.
        let resized = self.sample(rect, 1200)?;
        let png = resized.png()?;
        Some((resized, png))
    }

    fn turn(self, turns: u8) -> Option<Self> {
        if turns == 0 {
            return Some(self);
        }
        if turns > 3 {
            return None;
        }
        let (width, height) = if turns == 2 {
            (self.width, self.height)
        } else {
            (self.height, self.width)
        };
        let mut gray = Vec::with_capacity(self.gray.len());
        for y in 0..height {
            for x in 0..width {
                let (from_x, from_y) = match turns {
                    1 => (y, self.height - 1 - x),
                    2 => (self.width - 1 - x, self.height - 1 - y),
                    _ => (self.width - 1 - y, x),
                };
                gray.push(self.gray[(from_y * self.width + from_x) as usize]);
            }
        }
        Some(Self {
            width,
            height,
            gray,
        })
    }

    fn sample(&self, rect: Rect, cap: u32) -> Option<Self> {
        if !rect.fits(self.width, self.height) {
            return None;
        }
        let [left, top, right, bottom] = rect.0;
        let (w, h) = (right - left, bottom - top);
        let by = w.max(h).max(cap);
        let scale = |side| ((u64::from(side) * u64::from(cap) / u64::from(by)) as u32).max(1);
        let (width, height) = (scale(w), scale(h));
        let mut gray = Vec::with_capacity((width * height) as usize);
        for y in 0..height {
            let y = top + ((u64::from(2 * y + 1) * u64::from(h)) / u64::from(2 * height)) as u32;
            for x in 0..width {
                let x =
                    left + ((u64::from(2 * x + 1) * u64::from(w)) / u64::from(2 * width)) as u32;
                gray.push(self.gray[(y * self.width + x) as usize]);
            }
        }
        Some(Self {
            width,
            height,
            gray,
        })
    }

    fn png(&self) -> Option<Png> {
        let mut stream = ZlibEncoder::new(Vec::new(), Compression::fast());
        for row in self.gray.chunks_exact(self.width as usize) {
            stream.write_all(&[0]).ok()?;
            stream.write_all(row).ok()?;
        }
        let data = stream.finish().ok()?;
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut header = [0; 13];
        header[..4].copy_from_slice(&self.width.to_be_bytes());
        header[4..8].copy_from_slice(&self.height.to_be_bytes());
        header[8] = 8; // Eight bits per grayscale sample; no palette or alpha.
        chunk(&mut bytes, b"IHDR", &header);
        chunk(&mut bytes, b"IDAT", &data);
        chunk(&mut bytes, b"IEND", &[]);
        (bytes.len() <= WIRE_BYTES).then_some(Png {
            width: self.width,
            height: self.height,
            bytes,
        })
    }
}

fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(kind);
    out.extend_from_slice(bytes);
    let mut crc = Crc::new();
    crc.update(&out[start..]);
    out.extend_from_slice(&crc.sum().to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_model_crop_is_exact_and_upright() {
        use std::io::Read;
        let picture = GrayPage::new(3, 2, vec![1, 2, 3, 4, 5, 6]).unwrap();
        let (upright, _) = picture.layout(1).unwrap();
        let png = upright.crop(Rect([0, 1, 2, 3])).unwrap();
        assert_eq!((png.width, png.height), (2, 2));
        assert_eq!(&png.bytes[..8], b"\x89PNG\r\n\x1a\n");
        let len = u32::from_be_bytes(png.bytes[33..37].try_into().unwrap()) as usize;
        let mut decoded = Vec::new();
        flate2::read::ZlibDecoder::new(&png.bytes[41..41 + len])
            .read_to_end(&mut decoded)
            .unwrap();
        assert_eq!(decoded, [0, 5, 2, 0, 6, 3]);
        assert!(upright.crop(Rect([0, 0, 3, 3])).is_none());
    }
}
