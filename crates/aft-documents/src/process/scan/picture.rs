//! Photo headers and pixels are only inspected inside the document reader.

use std::io::Cursor;
use std::time::{Duration, Instant};

use image::{
    metadata::Orientation, DynamicImage, GenericImageView, GrayImage, ImageDecoder, ImageReader,
};

use super::pixels::{Picture, Raster};
use crate::{DocumentError, DocumentText, Format, GapKind, Limits, Locator, PartKind, TextBuilder};

#[cfg(test)]
mod tests;
mod tiff;

const MAX_SOURCE_PIXELS: u64 = 100_000_000;
pub(super) const MAX_SOURCE_BYTES: u64 = 512 << 20;

pub(super) fn usable(width: u32, height: u32) -> bool {
    (1..=MAX_SOURCE_PIXELS).contains(&(u64::from(width) * u64::from(height)))
}

fn decoder(bytes: &[u8], format: Format) -> Option<impl ImageDecoder + '_> {
    let format = match format {
        Format::Jpeg => image::ImageFormat::Jpeg,
        Format::Png => image::ImageFormat::Png,
        Format::Webp => image::ImageFormat::WebP,
        _ => return None,
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_PIXELS as u32);
    limits.max_image_height = Some(MAX_SOURCE_PIXELS as u32);
    limits.max_alloc = Some(MAX_SOURCE_BYTES);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    reader.into_decoder().ok()
}

fn damaged() -> DocumentError {
    DocumentError::Damaged {
        what: "picture header".into(),
    }
}

pub(in crate::process) fn describe(
    format: Format,
    bytes: &[u8],
    limits: Limits,
) -> Result<DocumentText, DocumentError> {
    let limit = limits.file_bytes.min(crate::PICTURE_FILE_BYTES);
    if bytes.len() as u64 > limit {
        return Err(DocumentError::FileTooLarge { limit });
    }
    if format != Format::Tiff {
        return Ok(describe_single(
            format,
            decoder(bytes, format).ok_or_else(damaged)?.dimensions(),
            limits,
        ));
    }
    let mut out = TextBuilder::new(limits.text_bytes);
    let mut long_side = 0;
    let until = Instant::now() + (crate::process::DOCUMENT_TIMEOUT - Duration::from_secs(4));
    let mut pages = tiff::Pages::new(bytes).ok_or_else(damaged)?;
    loop {
        let number = pages.number();
        long_side = long_side.max(add_page(
            &mut out,
            number,
            format!("page {number}"),
            pages.dimensions(),
        ));
        if out.is_full() || Instant::now() >= until {
            out.cut();
            break;
        }
        match pages.advance() {
            Some(true) => {}
            Some(false) => break,
            None => {
                out.gap(GapKind::UnreadPart, Some(format!("page {}", number + 1)), 1);
                break;
            }
        }
    }
    let mut base = out.finish(format, None);
    base.picture_long_side = Some(long_side);
    Ok(base)
}

pub(super) fn describe_single(
    format: Format,
    dimensions: (u32, u32),
    limits: Limits,
) -> DocumentText {
    let mut out = TextBuilder::new(limits.text_bytes);
    let long_side = add_page(&mut out, 1, "photo".into(), dimensions);
    let mut base = out.finish(format, None);
    base.picture_long_side = Some(long_side);
    base
}

fn add_page(out: &mut TextBuilder, number: u32, label: String, (width, height): (u32, u32)) -> u32 {
    out.begin(PartKind::Page, &label, None, 1, Locator::Page { number });
    let (gap, long_side) = if usable(width, height) {
        (GapKind::PageWithoutText, width.max(height))
    } else {
        (GapKind::UnreadPart, 0)
    };
    out.gap(gap, Some(label), 1);
    long_side
}

pub(super) fn raster(bytes: &[u8], format: Format, page: u32) -> Picture {
    if bytes.len() as u64 > crate::PICTURE_FILE_BYTES {
        return Picture::Unreadable;
    }
    pixels(bytes, format, page).map_or(Picture::Unreadable, |pixels| {
        if pixels.is_blank() {
            Picture::Blank
        } else {
            Picture::Image(pixels)
        }
    })
}

fn pixels(bytes: &[u8], format: Format, page: u32) -> Option<Raster> {
    let (gray, orientation) = if format == Format::Tiff {
        tiff::gray_page(bytes, page)?
    } else {
        let mut decoder = decoder(bytes, format)?;
        let (width, height) = decoder.dimensions();
        if page != 1 || !usable(width, height) || decoder.total_bytes() > MAX_SOURCE_BYTES {
            return None;
        }
        let orientation = decoder
            .orientation()
            .ok()
            .unwrap_or(Orientation::NoTransforms);
        let decoded = DynamicImage::from_decoder(decoder).ok()?;
        (gray_on_white(decoded), orientation)
    };
    // Orient after shrinking so a quarter turn never duplicates the source raster.
    let (width, height) = gray.dimensions();
    let target = scan_dimensions(width, height);
    let mut reduced = DynamicImage::ImageLuma8(if target != (width, height) {
        shrink(&gray, target.0, target.1)
    } else {
        gray
    });
    reduced.apply_orientation(orientation);
    let gray = reduced.into_luma8();
    let (width, height) = gray.dimensions();
    Some(Raster {
        width,
        height,
        gray: gray.into_raw(),
    })
}

pub(super) fn scan_dimensions(width: u32, height: u32) -> (u32, u32) {
    let area = f64::from(width) * f64::from(height);
    let scale = (Raster::pixel_limit() as f64 / area)
        .sqrt()
        .min(1.0)
        .min(4000.0 / f64::from(width.max(height)));
    let target = |side| (f64::from(side) * scale).floor().max(1.0) as u32;
    (target(width), target(height))
}

fn gray_on_white(decoded: DynamicImage) -> GrayImage {
    if !decoded.color().has_alpha() {
        return decoded.into_luma8();
    }
    GrayImage::from_fn(decoded.width(), decoded.height(), |x, y| {
        let [r, g, b, a] = decoded.get_pixel(x, y).0;
        image::Luma([white(luma(r, g, b), a)])
    })
}

fn shrink(src: &GrayImage, width: u32, height: u32) -> GrayImage {
    // Average each source rectangle so thin strokes survive. A large source
    // needs no intermediate float image, only the bounded gray destination.
    let boundary =
        |position, from, to| (u64::from(position) * u64::from(from) / u64::from(to)) as u32;
    GrayImage::from_fn(width, height, |x, y| {
        let left = boundary(x, src.width(), width);
        let right = boundary(x + 1, src.width(), width);
        let top = boundary(y, src.height(), height);
        let bottom = boundary(y + 1, src.height(), height);
        let mut sum = 0u64;
        for row in top..bottom {
            for col in left..right {
                sum += u64::from(src.get_pixel(col, row).0[0]);
            }
        }
        let count = u64::from(right - left) * u64::from(bottom - top);
        image::Luma([((sum + count / 2) / count) as u8])
    })
}

fn luma(r: u8, g: u8, b: u8) -> u8 {
    ((2126 * u32::from(r) + 7152 * u32::from(g) + 722 * u32::from(b) + 5000) / 10_000) as u8
}

fn white(value: u8, alpha: u8) -> u8 {
    255 - ((u16::from(255 - value) * u16::from(alpha) + 127) / 255) as u8
}
