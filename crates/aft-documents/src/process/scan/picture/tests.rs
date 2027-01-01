use super::*;

use image::{ImageBuffer, ImageFormat, Luma};

#[test]
fn pictures_apply_jpeg_exif_rotation_before_ocr() {
    let mut jpeg = Cursor::new(Vec::new());
    let image = ImageBuffer::from_fn(80, 60, |x, y| {
        Luma([if x < 20 && y < 15 { 0u8 } else { 255 }])
    });
    DynamicImage::ImageLuma8(image)
        .write_to(&mut jpeg, ImageFormat::Jpeg)
        .unwrap();
    let mut bytes = jpeg.into_inner();
    let orientation = b"Exif\0\0II\x2a\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
    let length = (orientation.len() as u16 + 2).to_be_bytes();
    bytes.splice(
        2..2,
        [0xff, 0xe1, length[0], length[1]]
            .into_iter()
            .chain(orientation.iter().copied()),
    );
    let pixels = pixels(&bytes, Format::Jpeg, 1).unwrap();
    assert_eq!((pixels.width, pixels.height), (60, 80));
    assert!(pixels.gray[50] < 30 && pixels.gray[10] > 220);
}

#[test]
fn pictures_take_each_tiff_page_from_its_own_ifd() {
    use ::tiff::encoder::{colortype::Gray8, TiffEncoder};
    let mut file = Cursor::new(Vec::new());
    let mut tiff = TiffEncoder::new(&mut file).unwrap();
    tiff.write_image::<Gray8>(8, 8, &[255; 64]).unwrap();
    let mut page = tiff.new_image::<Gray8>(16, 8).unwrap();
    page.encoder()
        .write_tag(::tiff::tags::Tag::Orientation, 6u16)
        .unwrap();
    let mut pixels = [0; 128];
    pixels[0] = 255;
    page.write_data(&pixels).unwrap();
    let bytes = file.into_inner();
    let text = describe(Format::Tiff, &bytes, Limits::default()).unwrap();
    assert_eq!(text.picture_long_side, Some(16));
    assert_eq!(
        text.scan_candidates()
            .map(|candidate| candidate.number)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert!(matches!(raster(&bytes, Format::Tiff, 1), Picture::Blank));
    let Picture::Image(second) = raster(&bytes, Format::Tiff, 2) else {
        panic!("second page was not decoded")
    };
    assert_eq!((second.width, second.height), (8, 16));
    assert_eq!(second.gray[7], 255);
    assert!(matches!(
        raster(&bytes, Format::Tiff, 3),
        Picture::Unreadable
    ));
}

#[test]
fn pictures_bound_the_source_before_the_gray_raster() {
    assert!(usable(100_000, 1_000));
    assert!(!usable(100_001, 1_000));
    assert!(!usable(0, 100));
    let tiny_budget = Limits {
        file_bytes: 2,
        ..Limits::default()
    };
    assert_eq!(
        describe(Format::Png, b"all bytes", tiny_budget),
        Err(DocumentError::FileTooLarge { limit: 2 })
    );
}

#[test]
fn pictures_composite_transparency_to_white_without_inventing_ink() {
    let mut png = Cursor::new(Vec::new());
    DynamicImage::ImageRgba8(ImageBuffer::from_pixel(32, 32, image::Rgba([0, 0, 0, 0])))
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    assert!(matches!(
        raster(png.get_ref(), Format::Png, 1),
        Picture::Blank
    ));
}
