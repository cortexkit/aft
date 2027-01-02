//! One confined reader per attachment. Only pixels go back to the encoders.

mod animation;
mod resize;
mod wire;

use std::io::{self, Cursor, Read, Write};
use std::time::Instant;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};

use super::transport::Reader;
use crate::{DocumentError, PICTURE_FILE_BYTES};

pub use resize::shrink_picture;
pub(super) use wire::read_reply;

pub(super) const MODE: &str = "media";
pub const INLINE_PICTURE_SIDE: u32 = 1024;
const MAX_SOURCE_SIDE: u32 = 16_384;
const MAX_DECODE_ALLOC: u64 = 128 * 1024 * 1024;

#[derive(Clone, Copy)]
pub enum MediaFormat {
    Png,
    Jpeg,
    Gif,
    WebP,
}

#[derive(Clone, Copy)]
pub(super) struct Request {
    format: MediaFormat,
    original_fits: bool,
}

pub struct DecodedPicture {
    pub source_width: u32,
    pub source_height: u32,
    pub orientation_applied: bool,
    pub animated: bool,
    pub opaque: bool,
    /// Absent if the original can be attached without alteration.
    pub image: Option<DynamicImage>,
}

pub(super) type Reply = Result<(Vec<u8>, DecodedPicture), String>;

pub fn decode_picture(
    bytes: Vec<u8>,
    format: MediaFormat,
    original_fits: bool,
    deadline: Instant,
) -> Result<(Vec<u8>, DecodedPicture), String> {
    check_input(&bytes)?;
    #[cfg(feature = "test-support")]
    if DECODE_HERE.load(std::sync::atomic::Ordering::Relaxed) {
        return decode_picture_for_unit_test(bytes, format, original_fits);
    }
    let mut child = Reader::start_media(deadline).map_err(|error| {
        format!("image decode failed: could not launch document reader: {error}")
    })?;
    child
        .media(
            Request {
                format,
                original_fits,
            },
            bytes,
            deadline,
        )
        .map_err(|error| match error {
            DocumentError::ReaderEnded { what } => format!("image decode failed: {what}"),
            other => format!("image decode failed: {other}"),
        })?
}

fn check_input(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() as u64 > PICTURE_FILE_BYTES {
        return Err(format!(
            "media file is too large to process ({} bytes > {} bytes)",
            bytes.len(),
            PICTURE_FILE_BYTES
        ));
    }
    Ok(())
}

pub(super) fn serve(input: &mut impl Read, output: &mut impl Write) -> io::Result<()> {
    let (request, bytes) = Request::read(input)?;
    wire::write_reply(output, decode(request, &bytes))?;
    // Keep the child alive until the supervisor has checked its footprint and
    // received the reply. A media reader never decodes a second picture.
    let _ = input.read(&mut [0])?;
    Ok(())
}

fn decode(request: Request, bytes: &[u8]) -> DecodeResult {
    let format = match request.format {
        MediaFormat::Png => ImageFormat::Png,
        MediaFormat::Jpeg => ImageFormat::Jpeg,
        MediaFormat::Gif => ImageFormat::Gif,
        MediaFormat::WebP => ImageFormat::WebP,
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_SIDE);
    limits.max_image_height = Some(MAX_SOURCE_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().map_err(decode_error)?;
    let orientation = decoder.orientation().map_err(decode_error)?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(decode_error)?;
    let header = Header {
        width: image.width(),
        height: image.height(),
        orientation: orientation.to_exif(),
        animated: animation::is_animated(bytes, request.format),
        opaque: false,
    };
    if header.keep_original(request) {
        return Ok((header, None));
    }
    let opaque = picture_is_opaque(&image);
    image.apply_orientation(orientation);
    let target = resized_picture_dimensions(image.width(), image.height());
    if target != (image.width(), image.height()) {
        image = shrink_picture(&image, target.0, target.1);
    }
    Ok((Header { opaque, ..header }, Some(image)))
}

type DecodeResult = Result<(Header, Option<DynamicImage>), String>;

fn decode_error(error: image::ImageError) -> String {
    match error {
        image::ImageError::Limits(_) => format!("image exceeds processing limits: {error}"),
        _ => format!("image decode failed: {error}"),
    }
}

#[derive(Clone, Copy)]
struct Header {
    width: u32,
    height: u32,
    orientation: u8,
    animated: bool,
    opaque: bool,
}

impl Header {
    fn keep_original(self, request: Request) -> bool {
        request.original_fits && self.width.max(self.height) <= INLINE_PICTURE_SIDE
    }

    fn source_dimensions(self, keep_original: bool) -> (u32, u32) {
        if !keep_original && self.orientation >= 5 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }

    fn decoded(self, request: Request, image: Option<DynamicImage>) -> DecodedPicture {
        let keep_original = self.keep_original(request);
        let (source_width, source_height) = self.source_dimensions(keep_original);
        DecodedPicture {
            source_width,
            source_height,
            orientation_applied: !keep_original && self.orientation != 1,
            animated: self.animated,
            opaque: self.opaque,
            image,
        }
    }
}

pub fn resized_picture_dimensions(width: u32, height: u32) -> (u32, u32) {
    let long = width.max(height);
    if long <= INLINE_PICTURE_SIDE {
        return (width, height);
    }
    let scale = f64::from(INLINE_PICTURE_SIDE) / f64::from(long);
    let side = |n| (f64::from(n) * scale).round().max(1.0) as u32;
    (side(width), side(height))
}

pub fn picture_is_opaque(image: &DynamicImage) -> bool {
    match image {
        DynamicImage::ImageLumaA8(image) => image.pixels().all(|pixel| pixel.0[1] == u8::MAX),
        DynamicImage::ImageRgba8(image) => image.pixels().all(|pixel| pixel.0[3] == u8::MAX),
        DynamicImage::ImageLumaA16(image) => image.pixels().all(|pixel| pixel.0[1] == u16::MAX),
        DynamicImage::ImageRgba16(image) => image.pixels().all(|pixel| pixel.0[3] == u16::MAX),
        DynamicImage::ImageRgba32F(image) => image.pixels().all(|pixel| pixel.0[3] == 1.0),
        _ => !image.color().has_alpha(),
    }
}

#[cfg(feature = "test-support")]
static DECODE_HERE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// For the unit tests of a crate that calls the tools: their test program can't
/// be started as a reader. AFT itself never calls this, whatever its features.
#[cfg(feature = "test-support")]
pub fn decode_pictures_in_this_process_for_test() {
    DECODE_HERE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Library unit tests have no AFT executable to re-enter. Attachment integration
/// tests use `decode_picture` with the actual confined reader instead.
#[cfg(feature = "test-support")]
pub fn decode_picture_for_unit_test(
    bytes: Vec<u8>,
    format: MediaFormat,
    original_fits: bool,
) -> Result<(Vec<u8>, DecodedPicture), String> {
    let request = Request {
        format,
        original_fits,
    };
    let (header, image) = decode(request, &bytes)?;
    Ok((bytes, header.decoded(request, image)))
}
