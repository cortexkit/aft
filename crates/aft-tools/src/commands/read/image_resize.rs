use fast_image_resize::{
    images::{Image, ImageRef},
    FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
};
use image::{DynamicImage, RgbImage, RgbaImage};

pub(super) fn shrink(source: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    shrink_rgb8(source, width, height).unwrap_or_else(|| {
        source.resize_exact(width, height, image::imageops::FilterType::Lanczos3)
    })
}

fn shrink_rgb8(source: &DynamicImage, width: u32, height: u32) -> Option<DynamicImage> {
    let pixel_type = match source {
        DynamicImage::ImageRgb8(_) => PixelType::U8x3,
        DynamicImage::ImageRgba8(_) => PixelType::U8x4,
        _ => return None,
    };
    let input = ImageRef::new(
        source.width(),
        source.height(),
        source.as_bytes(),
        pixel_type,
    )
    .ok()?;
    let mut output = Image::new(width, height, pixel_type);
    // Scale premultiplied RGBA so colors from transparent pixels don't bleed into visible edges.
    let options = ResizeOptions::new()
        .resize_alg(ResizeAlg::Convolution(FilterType::Lanczos3))
        .use_alpha(pixel_type == PixelType::U8x4);
    Resizer::new().resize(&input, &mut output, &options).ok()?;
    let pixels = output.into_vec();
    let mut resized = if pixel_type == PixelType::U8x4 {
        DynamicImage::ImageRgba8(RgbaImage::from_raw(width, height, pixels)?)
    } else {
        DynamicImage::ImageRgb8(RgbImage::from_raw(width, height, pixels)?)
    };
    resized.set_color_space(source.color_space()).ok()?;
    Some(resized)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transparent_pixels_do_not_tint_shrunk_edges() {
        for foreground in [0, 255] {
            let source = DynamicImage::ImageRgba8(RgbaImage::from_fn(29, 21, |x, y| {
                if x < 11 && y < 9 {
                    image::Rgba([foreground, foreground, foreground, 255])
                } else {
                    let hidden = 255 - foreground;
                    image::Rgba([hidden, hidden, hidden, 0])
                }
            }));
            let resized = shrink(&source, 13, 9);
            let edge_pixels: Vec<_> = resized
                .as_rgba8()
                .unwrap()
                .pixels()
                .filter(|pixel| (32..=223).contains(&pixel[3]))
                .collect();
            assert!(!edge_pixels.is_empty());
            for pixel in edge_pixels {
                assert!(pixel.0[..3].iter().all(|&channel| channel == foreground));
            }
        }
    }

    #[test]
    fn grayscale_and_sixteen_bit_keep_the_existing_lanczos_result() {
        let gray = DynamicImage::ImageLuma8(image::GrayImage::from_fn(29, 21, |x, y| {
            image::Luma([(x * y) as u8])
        }));
        let rgb16 = DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(29, 21, |x, y| {
            image::Rgb([(x * y * 127) as u16, (x * 129) as u16, (y * 17) as u16])
        }));
        for source in [gray, rgb16] {
            let resized = shrink(&source, 13, 9);
            let previous = source.resize_exact(13, 9, image::imageops::FilterType::Lanczos3);
            assert_eq!(resized, previous);
        }
    }
}
