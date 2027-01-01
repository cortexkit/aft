//! Only the sandboxed decoder entry calls ImageIO.

use std::ptr::NonNull;

use image::{metadata::Orientation, DynamicImage, GrayImage, RgbImage};
use objc2_core_foundation::{
    CFBoolean, CFData, CFDictionary, CFNumber, CFRetained, CFString, CFType, CGPoint, CGRect,
    CGSize,
};
use objc2_core_graphics::{
    kCGColorSpaceSRGB, CGBitmapContextCreate, CGColorSpace, CGContext, CGDataProvider, CGImage,
    CGImageAlphaInfo,
};

use super::{media_len, Header, Mode, Pixels, Raster, Reply};
use crate::Format;

type Dictionary = CFDictionary<CFString, CFType>;

// ImageIO.framework/Headers/CGImageSource.h and CGImageProperties.h.
// CGImageSourceRef is opaque and can be retained as a Core Foundation object.
#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    fn CGImageSourceCreateWithData(
        data: &CFData,
        options: Option<&Dictionary>,
    ) -> Option<NonNull<CFType>>;
    fn CGImageSourceGetType(source: &CFType) -> *const CFString;
    fn CGImageSourceGetCount(source: &CFType) -> usize;
    fn CGImageSourceGetPrimaryImageIndex(source: &CFType) -> usize;
    fn CGImageSourceCopyPropertiesAtIndex(
        source: &CFType,
        index: usize,
        options: Option<&Dictionary>,
    ) -> Option<NonNull<Dictionary>>;
    fn CGImageSourceCreateImageAtIndex(
        source: &CFType,
        index: usize,
        options: Option<&Dictionary>,
    ) -> Option<NonNull<CGImage>>;
    fn CGImageSourceCreateThumbnailAtIndex(
        source: &CFType,
        index: usize,
        options: Option<&Dictionary>,
    ) -> Option<NonNull<CGImage>>;
    static kCGImagePropertyPixelWidth: &'static CFString;
    static kCGImagePropertyPixelHeight: &'static CFString;
    static kCGImagePropertyOrientation: &'static CFString;
    static kCGImageSourceShouldCacheImmediately: &'static CFString;
    static kCGImageSourceCreateThumbnailFromImageAlways: &'static CFString;
    static kCGImageSourceThumbnailMaxPixelSize: &'static CFString;
}

pub(super) fn decode(bytes: &[u8], mode: Mode) -> Option<Reply> {
    if !Format::heic_header(bytes) {
        return None;
    }
    let data = CFData::from_bytes(bytes);
    // SAFETY: ImageIO returns retained objects from Create and Copy. Every
    // reference given to ImageIO stays alive for the duration of the call.
    let source =
        unsafe { CGImageSourceCreateWithData(&data, None).map(|p| CFRetained::from_raw(p)) }?;
    let kind = unsafe { CGImageSourceGetType(&source).as_ref() }?;
    if !matches!(kind.to_string().as_str(), "public.heic" | "public.heif") {
        return None;
    }
    let index = unsafe { CGImageSourceGetPrimaryImageIndex(&source) };
    if index >= unsafe { CGImageSourceGetCount(&source) } {
        return None;
    }
    let props = unsafe {
        CGImageSourceCopyPropertiesAtIndex(&source, index, None).map(|p| CFRetained::from_raw(p))
    }?;
    let number = |key| -> Option<u32> {
        u32::try_from(props.get(key)?.downcast_ref::<CFNumber>()?.as_i64()?).ok()
    };
    let header = Header {
        width: number(unsafe { kCGImagePropertyPixelWidth })?,
        height: number(unsafe { kCGImagePropertyPixelHeight })?,
        orientation: u8::try_from(number(unsafe { kCGImagePropertyOrientation }).unwrap_or(1))
            .ok()?,
    };
    if !header.valid() {
        return None;
    }
    if matches!(mode, Mode::Header) {
        return Some(Reply {
            header,
            pixels: Pixels::Header,
        });
    }

    let (width, height) = header.target(mode);
    let shrunk = (width, height) != (header.width, header.height);
    let image = if shrunk {
        // Ask ImageIO to scale during decode, instead of keeping a full color
        // image and a full copy of its provider data just to produce a raster.
        let long_side = CFNumber::new_i64(i64::from(width.max(height)));
        let options = Dictionary::from_slices(
            &unsafe {
                [
                    kCGImageSourceShouldCacheImmediately,
                    kCGImageSourceCreateThumbnailFromImageAlways,
                    kCGImageSourceThumbnailMaxPixelSize,
                ]
            },
            &[CFBoolean::new(true), CFBoolean::new(true), &long_side],
        );
        unsafe {
            CGImageSourceCreateThumbnailAtIndex(&source, index, Some(&options))
                .map(|p| CFRetained::from_raw(p))
        }
    } else {
        let options = Dictionary::from_slices(
            &[unsafe { kCGImageSourceShouldCacheImmediately }],
            &[CFBoolean::new(true)],
        );
        unsafe {
            CGImageSourceCreateImageAtIndex(&source, index, Some(&options))
                .map(|p| CFRetained::from_raw(p))
        }
    }?;
    let image_width = CGImage::width(Some(&image));
    let image_height = CGImage::height(Some(&image));
    let dimensions_match = if shrunk {
        // Thumbnail dimensions may be rounded differently. The final
        // raster still uses the size we computed from the header.
        image_width.max(image_height) <= width.max(height) as usize
    } else {
        (image_width, image_height) == (header.width as usize, header.height as usize)
    };
    if !dimensions_match
        || image_width == 0
        || image_height == 0
        || CGImage::bytes_per_row(Some(&image)).checked_mul(image_height)? as u64
            > super::picture::MAX_SOURCE_BYTES
    {
        return None;
    }
    // ImageIO can report a complete image and return a black placeholder when
    // the decoder refused it. The provider has no data in that case.
    let provider = CGImage::data_provider(Some(&image))?;
    if CGDataProvider::data(Some(&provider))?.length() <= 0 {
        return None;
    }
    let orientation = Orientation::from_exif(header.orientation)?;
    let pixels = match mode {
        Mode::Header => Pixels::Header,
        Mode::Scan => Pixels::Scan(draw_gray(&image, width, height, orientation)?),
        Mode::Media => Pixels::Media(draw_rgb(&image, width, height, orientation)?),
    };
    Some(Reply { header, pixels })
}

fn draw_gray(image: &CGImage, width: u32, height: u32, orientation: Orientation) -> Option<Raster> {
    Raster::pixel_count(width, height)?;
    let space = CGColorSpace::new_device_gray()?;
    let gray = draw_bitmap(image, width, height, &space, 1, CGImageAlphaInfo::None)?;
    let mut oriented = DynamicImage::ImageLuma8(GrayImage::from_raw(width, height, gray)?);
    oriented.apply_orientation(orientation);
    let gray = oriented.into_luma8();
    Some(Raster {
        width: gray.width(),
        height: gray.height(),
        gray: gray.into_raw(),
    })
}

fn draw_rgb(image: &CGImage, width: u32, height: u32, orientation: Orientation) -> Option<Vec<u8>> {
    media_len(width, height)?;
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    // Quartz's sRGB bitmap uses four bytes per pixel even without alpha.
    let rgbx = draw_bitmap(
        image,
        width,
        height,
        &space,
        4,
        CGImageAlphaInfo::NoneSkipLast,
    )?;
    let rgb = rgbx
        .chunks_exact(4)
        .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
        .collect();
    let mut oriented = DynamicImage::ImageRgb8(RgbImage::from_raw(width, height, rgb)?);
    oriented.apply_orientation(orientation);
    Some(oriented.into_rgb8().into_raw())
}

fn draw_bitmap(
    image: &CGImage,
    width: u32,
    height: u32,
    space: &CGColorSpace,
    bytes_per_pixel: usize,
    alpha: CGImageAlphaInfo,
) -> Option<Vec<u8>> {
    let stride = width as usize * bytes_per_pixel;
    let mut pixels = vec![0; stride * height as usize];
    // SAFETY: The buffer has stride * height bytes. It belongs to this function
    // until the bitmap context is dropped, with no other access in that time.
    let ctx = unsafe {
        CGBitmapContextCreate(
            pixels.as_mut_ptr().cast(),
            width as usize,
            height as usize,
            8,
            stride,
            Some(space),
            alpha.0,
        )
    }?;
    let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(width as _, height as _));
    CGContext::set_gray_fill_color(Some(&ctx), 1.0, 1.0);
    CGContext::fill_rect(Some(&ctx), rect);
    CGContext::draw_image(Some(&ctx), rect, Some(image));
    drop(ctx);
    Some(pixels)
}
