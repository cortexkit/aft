use std::io::{self, Read, Write};

const MAX_PIXELS: u64 = 6_000_000;

pub(crate) struct Raster {
    pub width: u32,
    pub height: u32,
    pub gray: Vec<u8>,
}

impl Raster {
    pub fn pixel_count(width: u32, height: u32) -> Option<usize> {
        let count = u64::from(width) * u64::from(height);
        (count != 0 && count <= MAX_PIXELS).then_some(count as usize)
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    pub fn is_blank(&self) -> bool {
        let Some(&first) = self.gray.first() else {
            return true;
        };
        // JPEG noise can move a uniform field a couple of levels, but faint
        // print should still reach the recogniser.
        let (mut darkest, mut lightest) = (first, first);
        for &value in &self.gray {
            darkest = darkest.min(value);
            lightest = lightest.max(value);
            if lightest - darkest > 2 {
                return false;
            }
        }
        true
    }

    pub fn pixel_limit() -> u64 {
        MAX_PIXELS
    }

    pub fn write(&self, out: &mut impl Write) -> io::Result<()> {
        if Self::pixel_count(self.width, self.height) != Some(self.gray.len()) {
            return Err(invalid());
        }
        out.write_all(&self.width.to_le_bytes())?;
        out.write_all(&self.height.to_le_bytes())?;
        out.write_all(&self.gray)
    }

    pub fn read(input: &mut impl Read) -> io::Result<Self> {
        let mut header = [0; 8];
        input.read_exact(&mut header)?;
        let width = u32::from_le_bytes(header[..4].try_into().unwrap());
        let height = u32::from_le_bytes(header[4..].try_into().unwrap());
        let count = Self::pixel_count(width, height).ok_or_else(invalid)?;
        let mut gray = vec![0; count];
        input.read_exact(&mut gray)?;
        Ok(Self {
            width,
            height,
            gray,
        })
    }
}

pub(crate) enum Picture {
    Image(Raster),
    Blank,
    Unreadable,
}

impl Picture {
    pub fn write(&self, mut out: impl Write) -> io::Result<()> {
        match self {
            Self::Image(pixels) => {
                out.write_all(&[1])?;
                pixels.write(&mut out)?;
            }
            Self::Blank => out.write_all(&[2])?,
            Self::Unreadable => out.write_all(&[3])?,
        }
        out.flush()
    }

    pub fn read(mut input: impl Read) -> io::Result<Self> {
        let mut kind = [0];
        input.read_exact(&mut kind)?;
        match kind[0] {
            1 => Ok(Self::Image(Raster::read(&mut input)?)),
            2 => Ok(Self::Blank),
            3 => Ok(Self::Unreadable),
            _ => Err(invalid()),
        }
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid scan pixels")
}
