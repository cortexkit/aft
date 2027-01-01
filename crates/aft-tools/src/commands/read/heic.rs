use std::time::Instant;

use aft_documents::process::DecodedHeic;
use image::{DynamicImage, GrayImage};

use super::{image_encode, ImageKind, ProcessedImage};

pub(super) fn process(
    bytes: Vec<u8>,
    budget: Option<usize>,
    deadline: Instant,
    allow_webp: bool,
) -> Result<ProcessedImage, String> {
    let decoded = aft_documents::process::decode_media(bytes, deadline)
        .map_err(|error| format!("image decode failed: {error}"))?;
    encode(decoded, budget, deadline, allow_webp)
}

fn encode(
    decoded: DecodedHeic,
    budget: Option<usize>,
    deadline: Instant,
    allow_webp: bool,
) -> Result<ProcessedImage, String> {
    let DecodedHeic {
        width,
        height,
        source_width,
        source_height,
        orientation_applied,
        gray,
    } = decoded;
    let image = DynamicImage::ImageLuma8(
        GrayImage::from_raw(width, height, gray).ok_or("invalid HEIC raster")?,
    );
    let (bytes, mime) = image_encode::encode_webp_or_png(&image, allow_webp, deadline)?;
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
            true,
            allow_webp,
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
    fn heic_media_is_an_ordinary_image_attachment_from_pixels() {
        let deadline = Instant::now() + Duration::from_secs(5);
        let decoded = DecodedHeic {
            width: super::super::MAX_INLINE_IMAGE_DIMENSION,
            height: 768,
            source_width: 4000,
            source_height: 3000,
            orientation_applied: true,
            gray: vec![181; 1024 * 768],
        };
        let image = encode(decoded, Some(64 * 1024), deadline, false).unwrap();
        let response =
            super::super::image_attachment_response_with_budget("heic", image, Some(64 * 1024));
        let attachment = &response.data["attachments"][0];
        assert_eq!(attachment["mime"], "image/png");
        assert_eq!(attachment["source_mime"], "image/heic");
        assert_eq!(attachment["orientation_applied"], true);
        assert_eq!(attachment["resized"], true);
        assert_eq!(attachment["source_width"], 4000);
        assert_eq!(attachment["source_height"], 3000);
        let bytes = super::super::BASE64
            .decode(attachment["data"].as_str().unwrap())
            .unwrap();
        let decoded = image::load_from_memory(&bytes).unwrap().into_luma8();
        assert_eq!(decoded.dimensions(), (1024, 768));
        assert_eq!(decoded.get_pixel(4, 4).0, [181]);
    }
}
