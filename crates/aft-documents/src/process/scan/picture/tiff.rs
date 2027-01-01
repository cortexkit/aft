use std::io::Cursor;

use ::tiff::decoder::{Decoder, DecodingResult, Limits};
use ::tiff::{tags::Tag, ColorType};
use image::{metadata::Orientation, GrayImage};

use super::{luma, usable, white, MAX_SOURCE_BYTES};

pub(super) struct Pages<'a> {
    decoder: Decoder<Cursor<&'a [u8]>>,
    dimensions: (u32, u32),
    number: u32,
}

impl<'a> Pages<'a> {
    pub fn new(bytes: &'a [u8]) -> Option<Self> {
        let mut limits = Limits::default();
        limits.decoding_buffer_size = MAX_SOURCE_BYTES as usize;
        let mut decoder = Decoder::new(Cursor::new(bytes)).ok()?.with_limits(limits);
        let dimensions = decoder.dimensions().ok()?;
        Some(Self {
            decoder,
            dimensions,
            number: 1,
        })
    }

    pub fn number(&self) -> u32 {
        self.number
    }

    pub fn dimensions(&self) -> (u32, u32) {
        self.dimensions
    }

    pub fn advance(&mut self) -> Option<bool> {
        if !self.decoder.more_images() {
            return Some(false);
        }
        self.decoder.next_image().ok()?;
        self.dimensions = self.decoder.dimensions().ok()?;
        self.number = self.number.checked_add(1)?;
        Some(true)
    }
}

pub(super) fn gray_page(bytes: &[u8], page: u32) -> Option<(GrayImage, Orientation)> {
    let mut pages = Pages::new(bytes)?;
    while pages.number < page {
        if !pages.advance()? {
            return None;
        }
    }
    let (width, height) = pages.dimensions;
    if page == 0 || !usable(width, height) {
        return None;
    }
    let decoder = &mut pages.decoder;
    let orientation = decoder
        .get_tag_unsigned::<u8>(Tag::Orientation)
        .ok()
        .and_then(Orientation::from_exif)
        .unwrap_or(Orientation::NoTransforms);
    let color = decoder.colortype().ok()?;
    let samples = decoder.read_image().ok()?;
    let expected = u64::from(width) * u64::from(height);
    let gray = match samples {
        DecodingResult::U8(data) if matches!(color, ColorType::Gray(1 | 2 | 4)) => {
            let ColorType::Gray(bits) = color else {
                return None;
            };
            unpack_gray(&data, width, height, bits)?
        }
        DecodingResult::U8(data) => samples_to_gray(color, expected, data, |v| v)?,
        DecodingResult::U16(data) => samples_to_gray(color, expected, data, |v| (v >> 8) as u8)?,
        DecodingResult::U32(data) => samples_to_gray(color, expected, data, |v| (v >> 24) as u8)?,
        DecodingResult::F32(data) => samples_to_gray(color, expected, data, |v| (v * 255.0) as u8)?,
        DecodingResult::F64(data) => samples_to_gray(color, expected, data, |v| (v * 255.0) as u8)?,
        _ => return None,
    };
    Some((GrayImage::from_raw(width, height, gray)?, orientation))
}

fn unpack_gray(data: &[u8], width: u32, height: u32, bits: u8) -> Option<Vec<u8>> {
    let per_byte = 8 / usize::from(bits);
    let stride = (width as usize).div_ceil(per_byte);
    if stride.checked_mul(height as usize)? != data.len() {
        return None;
    }
    let max = (1 << bits) - 1;
    let mut gray = Vec::with_capacity(width as usize * height as usize);
    for row in data.chunks_exact(stride) {
        for x in 0..width as usize {
            let value = (row[x / per_byte] >> (8 - (1 + x % per_byte) * usize::from(bits))) & max;
            gray.push(value * (255 / max));
        }
    }
    Some(gray)
}

fn samples_to_gray<T: Copy>(
    color: ColorType,
    count: u64,
    data: Vec<T>,
    sample: impl Fn(T) -> u8,
) -> Option<Vec<u8>> {
    let channels = match color {
        ColorType::Gray(_) => 1,
        ColorType::GrayA(_) => 2,
        ColorType::RGB(_) => 3,
        ColorType::RGBA(_) | ColorType::CMYK(_) => 4,
        _ => return None,
    };
    if data.len() as u64 != count * channels as u64 {
        return None;
    }
    Some(
        data.chunks_exact(channels)
            .map(|p| {
                let component = |i| sample(p[i]);
                match color {
                    ColorType::Gray(_) => component(0),
                    ColorType::GrayA(_) => white(component(0), component(1)),
                    ColorType::RGB(_) => luma(component(0), component(1), component(2)),
                    ColorType::RGBA(_) => {
                        white(luma(component(0), component(1), component(2)), component(3))
                    }
                    ColorType::CMYK(_) => {
                        let rgb = |i| {
                            ((u16::from(255 - component(i)) * u16::from(255 - component(3)) + 127)
                                / 255) as u8
                        };
                        luma(rgb(0), rgb(1), rgb(2))
                    }
                    _ => unreachable!(),
                }
            })
            .collect(),
    )
}
