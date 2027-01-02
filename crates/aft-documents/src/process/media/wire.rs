use std::io::{self, Read, Write};

use image::{ColorType, DynamicImage, ImageBuffer};

use super::{
    resized_picture_dimensions, DecodeResult, Header, MediaFormat, Reply, Request, MAX_SOURCE_SIDE,
    PICTURE_FILE_BYTES,
};

const MAX_ERROR_BYTES: usize = 4096;
const MAX_ERROR_CHARS: usize = 300;

impl Request {
    pub(in crate::process) fn write(self, out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() as u64 > PICTURE_FILE_BYTES {
            return Err(invalid());
        }
        let format = match self.format {
            MediaFormat::Png => 1,
            MediaFormat::Jpeg => 2,
            MediaFormat::Gif => 3,
            MediaFormat::WebP => 4,
        };
        out.write_all(&[format, u8::from(self.original_fits)])?;
        out.write_all(&(bytes.len() as u32).to_le_bytes())?;
        out.write_all(bytes)?;
        out.flush()
    }

    pub(super) fn read(input: &mut impl Read) -> io::Result<(Self, Vec<u8>)> {
        let [format, original_fits] = read_array(input)?;
        let format = match format {
            1 => MediaFormat::Png,
            2 => MediaFormat::Jpeg,
            3 => MediaFormat::Gif,
            4 => MediaFormat::WebP,
            _ => return Err(invalid()),
        };
        let original_fits = read_bool(original_fits)?;
        let len = u32::from_le_bytes(read_array(input)?);
        if u64::from(len) > PICTURE_FILE_BYTES {
            return Err(invalid());
        }
        let mut bytes = vec![0; len as usize];
        input.read_exact(&mut bytes)?;
        Ok((
            Self {
                format,
                original_fits,
            },
            bytes,
        ))
    }
}

pub(super) fn write_reply(out: &mut impl Write, decoded: DecodeResult) -> io::Result<()> {
    match decoded {
        Err(message) => {
            let len = message.len().min(MAX_ERROR_BYTES);
            out.write_all(&[0])?;
            out.write_all(&(len as u16).to_le_bytes())?;
            out.write_all(&message.as_bytes()[..len])?;
        }
        Ok((header, image)) => {
            let layout = image
                .as_ref()
                .map_or(Ok(0), |image| layout(image.color()))?;
            out.write_all(&[
                1,
                header.orientation,
                u8::from(header.animated),
                u8::from(header.opaque),
                layout,
            ])?;
            out.write_all(&header.width.to_le_bytes())?;
            out.write_all(&header.height.to_le_bytes())?;
            if let Some(image) = image {
                out.write_all(image.as_bytes())?;
            }
        }
    }
    out.flush()
}

pub(in crate::process) fn read_reply(
    input: &mut impl Read,
    request: Request,
    bytes: Vec<u8>,
) -> io::Result<Reply> {
    match read_array(input)? {
        [0] => {
            let len = usize::from(u16::from_le_bytes(read_array(input)?));
            if len > MAX_ERROR_BYTES {
                return Err(invalid());
            }
            let mut message = vec![0; len];
            input.read_exact(&mut message)?;
            // The child has read a file from anywhere, and an agent reads this
            // text, so it stays one short line.
            Ok(Err(String::from_utf8_lossy(&message)
                .chars()
                .filter(|character| !character.is_control())
                .take(MAX_ERROR_CHARS)
                .collect()))
        }
        [1] => {
            let [orientation, animated, opaque, layout] = read_array(input)?;
            let header = Header {
                width: u32::from_le_bytes(read_array(input)?),
                height: u32::from_le_bytes(read_array(input)?),
                orientation,
                animated: read_bool(animated)?,
                opaque: read_bool(opaque)?,
            };
            if !(1..=MAX_SOURCE_SIDE).contains(&header.width)
                || !(1..=MAX_SOURCE_SIDE).contains(&header.height)
                || !(1..=8).contains(&header.orientation)
            {
                return Err(invalid());
            }
            let keep_original = header.keep_original(request);
            let image = match (keep_original, layout) {
                (true, 0) => None,
                (false, _) => {
                    let color = color_type(layout)?;
                    let (width, height) = header.source_dimensions(false);
                    let (width, height) = resized_picture_dimensions(width, height);
                    // The mode and checked source header determine the raster length;
                    // no child-supplied pixel byte count is trusted.
                    let len = (width * height) as usize * usize::from(color.bytes_per_pixel());
                    let mut pixels = vec![0; len];
                    input.read_exact(&mut pixels)?;
                    Some(raster(width, height, color, pixels).ok_or_else(invalid)?)
                }
                (true, _) => return Err(invalid()),
            };
            Ok(Ok((bytes, header.decoded(request, image))))
        }
        _ => Err(invalid()),
    }
}

fn read_array<const N: usize>(input: &mut impl Read) -> io::Result<[u8; N]> {
    let mut value = [0; N];
    input.read_exact(&mut value)?;
    Ok(value)
}

fn read_bool(byte: u8) -> io::Result<bool> {
    match byte {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(invalid()),
    }
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid document reader media frame",
    )
}

const LAYOUTS: [ColorType; 8] = [
    ColorType::L8,
    ColorType::La8,
    ColorType::Rgb8,
    ColorType::Rgba8,
    ColorType::L16,
    ColorType::La16,
    ColorType::Rgb16,
    ColorType::Rgba16,
];

fn layout(color: ColorType) -> io::Result<u8> {
    LAYOUTS
        .iter()
        .position(|&entry| entry == color)
        .map(|index| (index + 1) as u8)
        .ok_or_else(invalid)
}

fn color_type(layout: u8) -> io::Result<ColorType> {
    LAYOUTS
        .get(usize::from(layout).wrapping_sub(1))
        .copied()
        .ok_or_else(invalid)
}

fn raster(width: u32, height: u32, color: ColorType, pixels: Vec<u8>) -> Option<DynamicImage> {
    // Both ends run the same executable: 16-bit samples have native byte order.
    let samples = |bytes: Vec<u8>| {
        bytes
            .chunks_exact(2)
            .map(|s| u16::from_ne_bytes([s[0], s[1]]))
            .collect::<Vec<_>>()
    };
    match color {
        ColorType::L8 => ImageBuffer::from_raw(width, height, pixels).map(DynamicImage::ImageLuma8),
        ColorType::La8 => {
            ImageBuffer::from_raw(width, height, pixels).map(DynamicImage::ImageLumaA8)
        }
        ColorType::Rgb8 => {
            ImageBuffer::from_raw(width, height, pixels).map(DynamicImage::ImageRgb8)
        }
        ColorType::Rgba8 => {
            ImageBuffer::from_raw(width, height, pixels).map(DynamicImage::ImageRgba8)
        }
        ColorType::L16 => {
            ImageBuffer::from_raw(width, height, samples(pixels)).map(DynamicImage::ImageLuma16)
        }
        ColorType::La16 => {
            ImageBuffer::from_raw(width, height, samples(pixels)).map(DynamicImage::ImageLumaA16)
        }
        ColorType::Rgb16 => {
            ImageBuffer::from_raw(width, height, samples(pixels)).map(DynamicImage::ImageRgb16)
        }
        ColorType::Rgba16 => {
            ImageBuffer::from_raw(width, height, samples(pixels)).map(DynamicImage::ImageRgba16)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_error_is_one_short_line() {
        let request = Request {
            format: MediaFormat::Png,
            original_fits: true,
        };
        let text = format!(
            "image decode failed: a\n[new line]\u{1b}[2J{}",
            "x".repeat(2000)
        );
        let mut frame = vec![0];
        frame.extend((text.len() as u16).to_le_bytes());
        frame.extend(text.as_bytes());
        let Ok(Err(message)) = read_reply(&mut frame.as_slice(), request, Vec::new()) else {
            panic!("the child's error did not arrive");
        };
        assert!(message.starts_with("image decode failed: a[new line][2Jx"));
        assert_eq!(message.chars().count(), MAX_ERROR_CHARS);
    }

    fn header(layout: u8, width: u32, height: u32) -> Vec<u8> {
        [
            &[1, 6, 0, 0, layout][..],
            &width.to_le_bytes(),
            &height.to_le_bytes(),
        ]
        .concat()
    }

    #[test]
    fn media_wire_rejects_invalid_headers_and_short_pixel_buffers() {
        let request = Request {
            format: MediaFormat::Png,
            original_fits: true,
        };
        for frame in [
            header(4, u32::MAX, u32::MAX),
            header(255, 2048, 1024),
            header(0, 2048, 1024),
            header(4, 1024, 512),
        ] {
            let result = read_reply(&mut frame.as_slice(), request, Vec::new());
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::InvalidData));
        }
        let frame = header(4, 2048, 1024);
        let result = read_reply(&mut frame.as_slice(), request, Vec::new());
        assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::UnexpectedEof));
    }
}
