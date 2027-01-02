use std::time::Instant;

use aft_documents::process::DecodedHeic;
use image::{DynamicImage, RgbImage};

use super::{image_encode, ImageKind, ProcessedImage};
use crate::call_image_types::ImageTypes;

pub(super) fn process(
    bytes: Vec<u8>,
    budget: Option<usize>,
    deadline: Instant,
    convert_to_png: bool,
) -> Result<ProcessedImage, String> {
    let decoded = aft_documents::process::decode_media(bytes, deadline)
        .map_err(|error| format!("image decode failed: {error}"))?;
    encode(decoded, budget, deadline, convert_to_png)
}

/// A photo is several times larger as PNG, so it gets that only for a model that
/// doesn't take JPEG.
pub(super) fn as_png(types: Option<ImageTypes>) -> bool {
    types.is_some_and(|types| !types.accepts("image/jpeg"))
}

fn encode(
    decoded: DecodedHeic,
    budget: Option<usize>,
    deadline: Instant,
    convert_to_png: bool,
) -> Result<ProcessedImage, String> {
    let DecodedHeic {
        width,
        height,
        source_width,
        source_height,
        orientation_applied,
        rgb,
    } = decoded;
    let image = DynamicImage::ImageRgb8(
        RgbImage::from_raw(width, height, rgb).ok_or("invalid HEIC raster")?,
    );
    let (bytes, mime) = if convert_to_png {
        (image_encode::encode_png(&image)?, ImageKind::Png.mime())
    } else {
        (image_encode::encode_jpeg(&image)?, ImageKind::Jpeg.mime())
    };
    let result = ProcessedImage {
        bytes,
        mime,
        width,
        height,
        source_width,
        source_height,
        resized: (width, height) != (source_width, source_height),
        source_mime: Some(ImageKind::Heic.mime()),
        animation: "none",
        orientation_applied,
    };
    match budget {
        Some(budget) => image_encode::fit_image(
            image,
            result,
            ImageKind::Heic,
            !convert_to_png,
            image_encode::Webp::Disabled,
            budget,
            deadline,
        ),
        None => Ok(result),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;
    use std::time::Duration;

    #[test]
    fn heic_media_attaches_color_jpeg_with_or_without_a_fit_budget() {
        let color = [224_u8, 42, 72];
        for budget in [None, Some(64 * 1024), Some(4 * 1024)] {
            let deadline = Instant::now() + Duration::from_secs(5);
            let decoded = DecodedHeic {
                width: super::super::MAX_INLINE_IMAGE_DIMENSION,
                height: 768,
                source_width: 4000,
                source_height: 3000,
                orientation_applied: true,
                rgb: color.repeat(1024 * 768),
            };
            let image = encode(decoded, budget, deadline, false).unwrap();
            let response =
                super::super::image_attachment_response_with_budget("heic", image, budget);
            let attachment = &response.data["attachments"][0];
            assert_eq!(attachment["mime"], "image/jpeg");
            assert_eq!(attachment["source_mime"], "image/heic");
            assert_eq!(attachment["orientation_applied"], true);
            assert_eq!(attachment["resized"], true);
            assert_eq!(attachment["source_width"], 4000);
            assert_eq!(attachment["source_height"], 3000);
            let data = attachment["data"].as_str().unwrap();
            assert!(budget.is_none_or(|limit| data.len() <= limit));
            let bytes = super::super::BASE64.decode(data).unwrap();
            let decoded = image::load_from_memory(&bytes).unwrap().into_rgb8();
            if budget == Some(4 * 1024) {
                assert!(
                    decoded.width() < 1024,
                    "small budget should shrink the JPEG"
                );
            } else {
                assert_eq!(decoded.dimensions(), (1024, 768));
            }
            assert!(decoded
                .get_pixel(4, 4)
                .0
                .into_iter()
                .zip(color)
                .all(|(value, expected)| value.abs_diff(expected) <= 12));
        }
    }

    #[test]
    fn heic_media_is_png_only_for_a_model_without_jpeg() {
        let types = |list: serde_json::Value| {
            ImageTypes::from_call(&serde_json::json!({ "image_types": list }))
        };
        assert!(!as_png(None));
        assert!(!as_png(types(serde_json::json!([
            "image/png",
            "image/jpeg"
        ]))));
        assert!(as_png(types(serde_json::json!(["image/png"]))));
    }

    #[test]
    fn heic_media_keeps_png_when_fitting_for_a_model_without_jpeg() {
        let image = encode(
            DecodedHeic {
                width: 192,
                height: 128,
                source_width: 192,
                source_height: 128,
                orientation_applied: false,
                rgb: (0..192 * 128 * 3)
                    .map(|i: u32| i.wrapping_mul(2654435761).rotate_left(11) as u8)
                    .collect(),
            },
            Some(2048),
            Instant::now() + Duration::from_secs(5),
            true,
        )
        .unwrap();
        assert_eq!(image.mime, "image/png");
        assert_eq!(image.source_mime, Some("image/heic"));
        assert_eq!(
            image::guess_format(&image.bytes).unwrap(),
            image::ImageFormat::Png
        );
    }
}
