//! HEIC bytes go only to a short-lived, separately confined ImageIO process.

mod image_io;
mod transport;

#[cfg(test)]
mod tests;

use std::ffi::OsStr;
use std::io::{self, Read, Write};
use std::process::ExitCode;
use std::time::Instant;

use super::super::{child, platform};
use super::picture;
use super::pixels::{Picture, Raster};
use crate::{DocumentError, DocumentText, Format, Limits, PICTURE_FILE_BYTES};

pub const ENTRY_ARG: &str = "--aft-heic-decoder";
const READY: [u8; 4] = *b"AFTH";
const MEDIA_SIDE: u32 = 1024;

#[derive(Clone, Copy)]
enum Mode {
    Header,
    Scan,
    Media,
}

impl Mode {
    fn byte(self) -> u8 {
        match self {
            Self::Header => 0,
            Self::Scan => 1,
            Self::Media => 2,
        }
    }

    fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Header),
            1 => Some(Self::Scan),
            2 => Some(Self::Media),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Header {
    width: u32,
    height: u32,
    orientation: u8,
}

impl Header {
    fn valid(self) -> bool {
        // Bound the source before ImageIO decodes it; allow up to eight bytes
        // per pixel for an HDR image and apply the same allocation cap as TIFF.
        picture::usable(self.width, self.height)
            && u64::from(self.width) * u64::from(self.height) * 8 <= picture::MAX_SOURCE_BYTES
            && (1..=8).contains(&self.orientation)
    }

    fn upright(self, (width, height): (u32, u32)) -> (u32, u32) {
        if self.orientation >= 5 {
            (height, width)
        } else {
            (width, height)
        }
    }

    fn target(self, mode: Mode) -> (u32, u32) {
        match mode {
            Mode::Header => (self.width, self.height),
            Mode::Scan => picture::scan_dimensions(self.width, self.height),
            Mode::Media => {
                let long = self.width.max(self.height);
                if long <= MEDIA_SIDE {
                    return (self.width, self.height);
                }
                let scale = f64::from(MEDIA_SIDE) / f64::from(long);
                let side = |n| (f64::from(n) * scale).round().max(1.0) as u32;
                (side(self.width), side(self.height))
            }
        }
    }
}

struct Reply {
    header: Header,
    pixels: Option<Raster>,
}

pub(in crate::process) fn describe(
    bytes: Vec<u8>,
    limits: Limits,
    deadline: Instant,
) -> Result<Result<DocumentText, DocumentError>, DocumentError> {
    let result =
        transport::decode(bytes, Mode::Header, false, deadline, || true).map_err(|error| {
            DocumentError::ReaderEnded {
                what: format!("HEIC decoder did not answer: {error}"),
            }
        })?;
    Ok(result.map_or_else(
        || {
            Err(DocumentError::Damaged {
                what: "picture header".into(),
            })
        },
        |reply| {
            let header = reply.header;
            Ok(picture::describe_single(
                Format::Heic,
                (header.width, header.height),
                limits,
            ))
        },
    ))
}

pub(super) fn raster(
    bytes: Vec<u8>,
    idle: bool,
    deadline: Instant,
    keep_running: impl Fn() -> bool,
) -> Option<Picture> {
    let reply = transport::decode(bytes, Mode::Scan, idle, deadline, &keep_running);
    if !keep_running() {
        return None;
    }
    Some(match reply.ok().flatten().and_then(|reply| reply.pixels) {
        Some(pixels) if pixels.is_blank() => Picture::Blank,
        Some(pixels) => Picture::Image(pixels),
        None => Picture::Unreadable,
    })
}

/// A bounded grayscale image. The untrusted container is never passed to an
/// in-process image codec or attached to the response.
pub struct DecodedHeic {
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub orientation_applied: bool,
    pub gray: Vec<u8>,
}

/// Called under the media decoder's admission and deadline, even with OCR off.
pub fn decode_media(bytes: Vec<u8>, deadline: Instant) -> io::Result<DecodedHeic> {
    let reply = transport::decode(bytes, Mode::Media, false, deadline, || true)?
        .ok_or_else(|| io::Error::other("HEIC picture is unreadable"))?;
    let pixels = reply.pixels.ok_or_else(invalid)?;
    let (source_width, source_height) = reply
        .header
        .upright((reply.header.width, reply.header.height));
    Ok(DecodedHeic {
        width: pixels.width,
        height: pixels.height,
        source_width,
        source_height,
        orientation_applied: reply.header.orientation != 1,
        gray: pixels.gray,
    })
}

pub fn run_entry(args: &[impl AsRef<OsStr>]) -> ExitCode {
    entry(args, image_io::decode)
}

fn entry(
    args: &[impl AsRef<OsStr>],
    decode: impl FnOnce(&[u8], Mode) -> Option<Reply>,
) -> ExitCode {
    let [parent, priority] = args else {
        return ExitCode::FAILURE;
    };
    let Some(parent) = parent.as_ref().to_str().and_then(|pid| pid.parse().ok()) else {
        return ExitCode::FAILURE;
    };
    let idle = match priority.as_ref().to_str() {
        Some("idle") => true,
        Some("open") => false,
        _ => return ExitCode::FAILURE,
    };
    std::panic::set_hook(Box::new(|_| unsafe { libc::_exit(1) }));
    if platform::protect_child().is_err()
        || child::close_inherited().is_err()
        || platform::watch_parent(parent).is_err()
        || !super::recogniser::prove_box()
    {
        return ExitCode::from(3);
    }
    if idle && !super::macos::background_priority() {
        return ExitCode::FAILURE;
    }
    let result = serve(io::stdin().lock(), io::stdout().lock(), decode);
    if result.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn serve(
    mut input: impl Read,
    mut output: impl Write,
    decode: impl FnOnce(&[u8], Mode) -> Option<Reply>,
) -> io::Result<()> {
    output.write_all(&READY)?;
    output.flush()?;
    let mut request = [0; 5];
    input.read_exact(&mut request)?;
    let mode = Mode::from_byte(request[0]).ok_or_else(invalid)?;
    let len = u32::from_le_bytes(request[1..].try_into().unwrap());
    if !(1..=PICTURE_FILE_BYTES).contains(&u64::from(len)) {
        return Err(invalid());
    }
    let mut bytes = vec![0; len as usize];
    input.read_exact(&mut bytes)?;
    match decode(&bytes, mode) {
        None => output.write_all(&[0])?,
        Some(reply) => {
            let header = reply.header;
            output.write_all(&[1, header.orientation])?;
            output.write_all(&header.width.to_le_bytes())?;
            output.write_all(&header.height.to_le_bytes())?;
            if let Some(pixels) = reply.pixels {
                output.write_all(&pixels.gray)?;
            }
        }
    }
    output.flush()
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid HEIC decoder frame")
}
