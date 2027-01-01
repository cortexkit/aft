//! Handler for the `read` command: fast file/directory reading with line numbers.
//!
//! This is the simple "give me file contents" command, designed to replace
//! opencode's built-in read tool with a faster Rust implementation.
//! For symbol-based reading and call-graph annotations, use `zoom` instead.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

pub(crate) mod capture;
use aft_base::native_stat::NativeStat;
use std::fs;
use std::io::{BufRead, Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use aft_index::zero_gaps::{self, is_binary_bytes as is_binary};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use image::metadata::Orientation;
use image::{DynamicImage, GenericImageView, ImageDecoder};
use serde_json::Value;

use crate::context::AppContext;
use crate::github_read::{
    parse_resource, sqlite_cache_store, GhCliFetcher, GithubReadCompletion, GithubReadEngine,
    GithubReadSelector, GithubReadStart, GithubReadView, ReqwestGithubImageDownloader,
    SystemGithubReadClock,
};
use crate::protocol::{RawRequest, Response};
use crate::response_finalize::{DispatchOutcome, PendingResponse};

use image_encode::{
    caller_is_broca, encode_fitted_image, encode_jpeg, encode_resized_image, image_is_opaque,
};
mod document;
mod image_encode;
mod image_resize;
mod image_webp;
mod missing;
mod opened_checks;
mod picture;
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
pub(crate) use opened_checks::after_authorization_for_test;
mod ranged_line;
mod raw_text;
mod registered;
mod saved_output;
pub(crate) use raw_text::HASHLINE_MODE as HASHLINE_RAW_TEXT_MODE;
mod unranged;
#[cfg(test)]
mod zero_gap_tests;

const DEFAULT_LIMIT: u32 = 2000;
const MAX_LINE_LENGTH: usize = 2000;
// Past the display cut, keep enough bytes to distinguish a whole key-shaped
// run from one longer than the line budget, plus room for a UTF-8 character.
const LINE_CONTEXT_BYTES: usize = 2 * MAX_LINE_LENGTH + 4;
const MAX_BYTES: usize = 50 * 1024; // 50KB output cap
/// Lines a hashline read leaves free under the tool-result line limit for its
/// paging footer and the reminders and status bar appended after it. The
/// final cap trims those notices, never published rows, if they need more.
const HASHLINE_RESERVED_LINES: usize = 100;
const MAX_FILE_READ_BYTES: u64 = 50 * 1024 * 1024; // 50MB input guard
const MAX_DIRECTORY_ENTRIES: usize = 1000;
const MAX_DIRECTORY_SCAN: usize = 10_000;
const BINARY_SAMPLE_BYTES: usize = 4 * 1024;
const MEDIA_MAGIC_BYTES: usize = 16;
#[cfg(test)]
thread_local! {
    static UNRANGED_READ_RETENTION: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}
const MAX_INLINE_BASE64_BYTES: usize = 9 * 1024 * 1024 / 2; // 4.5 MiB encoded payload cap
const MAX_INLINE_IMAGE_DIMENSION: u32 = 1024;
const MIN_FITTED_IMAGE_DIMENSION: u32 = 256;
const MAX_IMAGE_FIT_STEPS: usize = 6;
const IMAGE_REPLY_MARGIN_BYTES: usize = 64 * 1024;
const MAX_DECODE_IMAGE_DIMENSION: u32 = 16_384;
const MAX_IMAGE_DECODE_ALLOC: u64 = 128 * 1024 * 1024;
/// Debug builds get a wider budget: unoptimized image codecs on large test
/// fixtures routinely exceed 10s under parallel test load, and the timeout
/// exists to bound production hangs, not to assert codec speed.
const IMAGE_PROCESS_TIMEOUT: Duration = if cfg!(debug_assertions) {
    Duration::from_secs(40)
} else {
    Duration::from_secs(10)
};

static GITHUB_READ_ENGINES: LazyLock<Mutex<BTreeMap<PathBuf, Arc<GithubReadEngine>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageKind {
    Png,
    Jpeg,
    Gif,
    WebP,
}

impl ImageKind {
    fn mime(self) -> &'static str {
        match self {
            ImageKind::Png => "image/png",
            ImageKind::Jpeg => "image/jpeg",
            ImageKind::Gif => "image/gif",
            ImageKind::WebP => "image/webp",
        }
    }

    fn format(self) -> image::ImageFormat {
        match self {
            ImageKind::Png => image::ImageFormat::Png,
            ImageKind::Jpeg => image::ImageFormat::Jpeg,
            ImageKind::Gif => image::ImageFormat::Gif,
            ImageKind::WebP => image::ImageFormat::WebP,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SniffedMedia {
    Image(ImageKind),
    Pdf,
}

struct ProcessedImage {
    bytes: Vec<u8>,
    mime: &'static str,
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    resized: bool,
    source_mime: Option<&'static str>,
    animation: &'static str,
    orientation_applied: bool,
}

fn open_with_magic(
    path: &Path,
    scans: bool,
) -> std::io::Result<(Vec<u8>, std::fs::File, Option<NativeStat>)> {
    let mut file = crate::task_temp_reads::open_observed(path)?;
    let stamp = if aft_documents::Format::candidate(path, scans)
        .is_some_and(aft_documents::Format::is_picture)
    {
        NativeStat::read_open_file(&file, path).ok()
    } else {
        None
    };
    Ok((super::document::head(&mut file)?, file, stamp))
}

fn sniff_media(bytes: &[u8]) -> Option<SniffedMedia> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(SniffedMedia::Image(ImageKind::Png));
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some(SniffedMedia::Image(ImageKind::Jpeg));
    }
    if bytes.starts_with(b"GIF8") {
        return Some(SniffedMedia::Image(ImageKind::Gif));
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some(SniffedMedia::Image(ImageKind::WebP));
    }
    if bytes.starts_with(b"%PDF-") {
        return Some(SniffedMedia::Pdf);
    }
    None
}

fn base64_len(raw_len: usize) -> Option<usize> {
    raw_len.checked_add(2)?.checked_div(3)?.checked_mul(4)
}

fn encode_base64_checked(
    bytes: &[u8],
    too_large_message: impl FnOnce(usize) -> String,
) -> Result<String, String> {
    let encoded_len =
        base64_len(bytes.len()).ok_or_else(|| "attachment is too large to measure".to_string())?;
    if encoded_len > MAX_INLINE_BASE64_BYTES {
        return Err(too_large_message(encoded_len));
    }
    Ok(BASE64.encode(bytes))
}

fn attachment_size_note(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{bytes} bytes")
    }
}

fn media_omitted_response(id: &str, byte_size: usize, reason: String) -> Response {
    Response::success(
        id,
        serde_json::json!({
            "attachments": [],
            "attachment_omitted_reason": reason,
            "content": format!("Attachment omitted: {}", reason),
            "complete": false,
            "byte_size": byte_size,
        }),
    )
}

fn media_file_too_large_response(id: &str, byte_size: u64) -> Response {
    media_omitted_response(
        id,
        byte_size as usize,
        format!(
            "media file is too large to process ({} bytes > {} bytes)",
            byte_size, MAX_FILE_READ_BYTES
        ),
    )
}

enum PreparedPathRead {
    Response(Response),
    Document(super::document::Input),
    Picture(Response, super::document::Input, Option<picture::Stamp>),
    Unsupported(super::document::Input),
    Media {
        raw_bytes: Vec<u8>,
        media: SniffedMedia,
        picture: Option<aft_documents::Format>,
        stamp: Option<picture::Stamp>,
    },
    /// The opened file is also a protected file. The caller renders the
    /// policy's floor refusal; `fallback` is the opener's own refusal text.
    Floor {
        protected: Option<PathBuf>,
        fallback: String,
    },
}

impl PreparedPathRead {
    fn into_response(
        self,
        req: &RawRequest,
        ctx: &AppContext,
        capture_source: Option<(&Path, &mut Option<CapturedRead>)>,
    ) -> Response {
        let id = &req.id;
        let (raw_bytes, media, picture, stamp) = match self {
            Self::Response(response) => return response,
            Self::Picture(response, input, stamp) => {
                return picture::start(ctx, input.format, &input.bytes, stamp)
                    .finish(req, response);
            }
            Self::Document(input) => {
                let config = ctx.config();
                return document::read_with_capture(
                    req,
                    &crate::root_cache::cache_root(&config),
                    &ctx.storage_dir(),
                    input,
                    config.documents_scans,
                    ctx.app().subc_connection_file(),
                    capture_source,
                );
            }
            Self::Unsupported(input) => {
                let size = input.size;
                return input
                    .conversion_response(&crate::root_cache::cache_root(&ctx.config()), id)
                    .unwrap_or_else(|| ranged_line::binary(req, size));
            }
            Self::Floor { fallback, .. } => {
                return Response::error(id, "denied_floor", fallback);
            }
            Self::Media {
                raw_bytes,
                media,
                picture,
                stamp,
            } => (raw_bytes, media, picture, stamp),
        };
        match media {
            SniffedMedia::Pdf => handle_pdf_media(id, raw_bytes),
            SniffedMedia::Image(kind) => picture::media(ctx, req, raw_bytes, kind, picture, stamp),
        }
    }
}

fn prepare_media_read(
    req: &RawRequest,
    path: &Path,
    byte_size: u64,
    media: SniffedMedia,
    capture_source: bool,
    captured_source: &mut Option<CapturedRead>,
    picture_file: Option<(&[u8], &mut std::fs::File, Option<NativeStat>)>,
) -> PreparedPathRead {
    capture::media(media, byte_size);
    if byte_size > MAX_FILE_READ_BYTES {
        return PreparedPathRead::Response(media_file_too_large_response(&req.id, byte_size));
    }

    // Hashline tag publication needs source bytes and metadata, even to explain
    // why binary content cannot receive line tags. Capture them within the
    // filesystem deadline instead of reopening the file after a slow decode.
    let source = capture_source
        .then(|| crate::hashline::snapshot::read_source(path).ok())
        .flatten();
    let mut stamp = None;
    let bytes = if let Some((head, file, before)) = picture_file {
        // Only the handle supplying the bytes can attest to their identity.
        match super::document::Input::prepare_if(
            path,
            head,
            file,
            Some(byte_size),
            aft_documents::Format::is_picture,
        ) {
            Ok(Some(input)) if input.oversized => {
                return PreparedPathRead::Response(media_file_too_large_response(
                    &req.id, input.size,
                ));
            }
            Ok(Some(input)) => {
                stamp = picture::Stamp::verified(path, file, before, input.size);
                Ok(input.bytes)
            }
            Ok(None) => crate::bounded_io::read(path, None),
            Err(error) => Err(error),
        }
    } else {
        match source.as_ref().filter(|source| source.has_complete_bytes()) {
            Some(source) => Ok(source.bytes().to_vec()),
            None => crate::bounded_io::read(path, None),
        }
    };
    let raw_bytes = match bytes {
        Ok(bytes) => bytes,
        Err(e) => {
            return PreparedPathRead::Response(Response::error(
                &req.id,
                "io_error",
                format!("read: failed to read file: {}", e),
            ));
        }
    };
    if let Some(source) = source {
        *captured_source = Some(CapturedRead::Source {
            path: path.to_path_buf(),
            source,
        });
    }
    let picture = picture::format(path, &raw_bytes);
    PreparedPathRead::Media {
        raw_bytes,
        media,
        picture,
        stamp,
    }
}

fn handle_pdf_media(id: &str, raw_bytes: Vec<u8>) -> Response {
    pdf_response(id, raw_bytes.len(), &raw_bytes)
}

fn pdf_response(id: &str, byte_size: usize, raw_bytes: &[u8]) -> Response {
    let encoded = base64_len(byte_size).map_or_else(
        || Err("attachment is too large to measure".to_string()),
        |encoded_len| {
            if encoded_len <= MAX_INLINE_BASE64_BYTES {
                debug_assert_eq!(byte_size, raw_bytes.len());
                return Ok(BASE64.encode(raw_bytes));
            }
            Err(format!(
                "PDF too large to inline (base64 payload {} bytes > {} bytes)",
                encoded_len, MAX_INLINE_BASE64_BYTES
            ))
        },
    );
    let data = match encoded {
        Ok(data) => data,
        Err(_) if byte_size >= crate::response_finalize::MAX_RESULT_BYTES => {
            return crate::response_finalize::pdf_too_large(id, byte_size);
        }
        Err(reason) => return media_omitted_response(id, byte_size, reason),
    };
    let base64_bytes = data.len();

    Response::success(
        id,
        serde_json::json!({
            "attachments": [{
                "kind": "pdf",
                "mime": "application/pdf",
                "data": data,
                "bytes": byte_size,
                "base64_bytes": base64_bytes,
            }],
            "content": format!("Read PDF attachment ({}).", attachment_size_note(byte_size)),
            "complete": true,
            "byte_size": byte_size,
        }),
    )
}

fn image_attachment_response(id: &str, image: ProcessedImage) -> Response {
    image_attachment_response_with_budget(
        id,
        image,
        aft_net::secret::call_context::active().then_some(image_base64_budget()),
    )
}

fn image_base64_budget() -> usize {
    (crate::response_finalize::MAX_RESULT_BYTES - IMAGE_REPLY_MARGIN_BYTES - 1) / 2
}

fn image_attachment_response_with_budget(
    id: &str,
    image: ProcessedImage,
    budget: Option<usize>,
) -> Response {
    let byte_size = image.bytes.len();
    if let Some(budget) = budget {
        // Both content and structuredContent carry the fitted image. The encoder
        // has already tried the floor before this final pre-base64 refusal.
        let wire_size = base64_len(byte_size)
            .unwrap_or(usize::MAX)
            .saturating_mul(2)
            .saturating_add(IMAGE_REPLY_MARGIN_BYTES);
        if base64_len(byte_size).is_none_or(|bytes| bytes > budget) {
            return crate::response_finalize::too_large(id, wire_size, "read a smaller image");
        }
    }
    let data = match encode_base64_checked(&image.bytes, |encoded_len| {
        format!(
            "image too large to inline after resize (base64 payload {} bytes > {} bytes)",
            encoded_len, MAX_INLINE_BASE64_BYTES
        )
    }) {
        Ok(data) => data,
        Err(reason) => return media_omitted_response(id, byte_size, reason),
    };
    let base64_bytes = data.len();

    let mut attachment = serde_json::json!({
        "kind": "image",
        "mime": image.mime,
        "data": data,
        "bytes": byte_size,
        "base64_bytes": base64_bytes,
        "width": image.width,
        "height": image.height,
        "resized": image.resized,
        "animation": image.animation,
        "orientation_applied": image.orientation_applied,
    });
    if budget.is_some() {
        attachment["encoding"] = serde_json::json!(image.mime.trim_start_matches("image/"));
    }
    if image.resized {
        attachment["source_width"] = serde_json::json!(image.source_width);
        attachment["source_height"] = serde_json::json!(image.source_height);
    }
    if let Some(source_mime) = image.source_mime {
        attachment
            .as_object_mut()
            .expect("attachment is an object")
            .insert("source_mime".to_string(), serde_json::json!(source_mime));
    }

    let mut content = if image.resized {
        format!(
            "Read image attachment ({}, {}×{}, scaled from {}×{}, {}).",
            image.mime,
            image.width,
            image.height,
            image.source_width,
            image.source_height,
            attachment_size_note(byte_size)
        )
    } else {
        format!(
            "Read image attachment ({}, {}×{}, {}).",
            image.mime,
            image.width,
            image.height,
            attachment_size_note(byte_size)
        )
    };
    if image.animation == "first_frame" {
        content.push_str(" Animated image was resized from its first frame.");
    }

    Response::success(
        id,
        serde_json::json!({
            "attachments": [attachment],
            "content": content,
            "complete": true,
            "byte_size": byte_size,
        }),
    )
}

const MAX_IMAGE_DECODERS: usize = 4;
const IMAGE_DECODER_WAIT: Duration = Duration::from_secs(10);
const IMAGE_DECODER_CANCEL_POLL: Duration = Duration::from_millis(25);
static IMAGE_DECODERS: LazyLock<ImageDecoderSlots> = LazyLock::new(ImageDecoderSlots::default);

#[cfg(test)]
type ImageDecoderTestHold = (
    crossbeam_channel::Sender<()>,
    crossbeam_channel::Receiver<()>,
);

#[cfg(test)]
thread_local! {
    static HOLD_IMAGE_DECODER: std::cell::Cell<Option<ImageDecoderTestHold>> = const { std::cell::Cell::new(None) };
}

#[derive(Default)]
struct ImageDecoderSlots {
    state: parking_lot::Mutex<ImageDecoderState>,
    changed: parking_lot::Condvar,
}

#[derive(Default)]
struct ImageDecoderState {
    active: usize,
    next_ticket: u64,
    waiters: VecDeque<u64>,
}

impl ImageDecoderSlots {
    fn acquire(
        &self,
        decode_deadline: Option<Instant>,
    ) -> Result<ImageDecoderPermit<'_>, ImageReadError> {
        let wait_deadline = Instant::now() + IMAGE_DECODER_WAIT;
        let wait_deadline =
            decode_deadline.map_or(wait_deadline, |deadline| deadline.min(wait_deadline));
        let cancellation = crate::executor::current_job_cancellation();
        let mut state = self.state.lock();
        let ticket = state.next_ticket;
        state.next_ticket = ticket.wrapping_add(1);
        state.waiters.push_back(ticket);

        let result = loop {
            // The executor signals route cancellation separately from decoder releases.
            // Only read the signalled state here; checking whether the project root
            // still exists could block everyone who needs the decoder lock.
            if cancellation
                .as_ref()
                .is_some_and(|token| token.cancel_already_requested())
            {
                break Err(ImageReadError::Cancelled);
            }
            let now = Instant::now();
            if now >= wait_deadline {
                break Err(ImageReadError::Omitted(format!(
                    "image decoder capacity reached ({MAX_IMAGE_DECODERS}/{MAX_IMAGE_DECODERS} active); retry after existing image reads finish"
                )));
            }
            if state.active < MAX_IMAGE_DECODERS && state.waiters.front() == Some(&ticket) {
                state.active += 1;
                break Ok(ImageDecoderPermit(self));
            }
            let wake_at = if cancellation.is_some() {
                wait_deadline.min(now + IMAGE_DECODER_CANCEL_POLL)
            } else {
                wait_deadline
            };
            self.changed.wait_until(&mut state, wake_at);
        };
        state.waiters.retain(|waiting| *waiting != ticket);
        if state.active < MAX_IMAGE_DECODERS {
            self.changed.notify_all();
        }
        result
    }
}

struct ImageDecoderPermit<'a>(&'a ImageDecoderSlots);

impl Drop for ImageDecoderPermit<'_> {
    fn drop(&mut self) {
        self.0.state.lock().active -= 1;
        self.0.changed.notify_all();
    }
}

#[derive(Debug)]
enum ImageReadError {
    Cancelled,
    Omitted(String),
}

fn handle_image_media(id: &str, raw_bytes: Vec<u8>, kind: ImageKind) -> Response {
    let byte_size = raw_bytes.len();
    match process_image_with_timeout(raw_bytes, kind) {
        Ok(image) => image_attachment_response(id, image),
        Err(ImageReadError::Omitted(reason)) => media_omitted_response(id, byte_size, reason),
        // A cancelled route discards the late completion rather than rendering an omission.
        Err(ImageReadError::Cancelled) => {
            Response::error(id, "request_cancelled", "request cancelled")
        }
    }
}

fn process_image_with_timeout(
    raw_bytes: Vec<u8>,
    kind: ImageKind,
) -> Result<ProcessedImage, ImageReadError> {
    process_image_with_budget_timeout(
        raw_bytes,
        kind,
        aft_net::secret::call_context::active().then_some(image_base64_budget()),
        None,
    )
}

fn process_image_with_budget_timeout(
    raw_bytes: Vec<u8>,
    kind: ImageKind,
    budget: Option<usize>,
    decode_deadline: Option<Instant>,
) -> Result<ProcessedImage, ImageReadError> {
    #[cfg(test)]
    IMAGE_PROCESSING_DELAY.with(|delay| std::thread::sleep(delay.get()));
    let permit = IMAGE_DECODERS.acquire(decode_deadline)?;
    // Local admission has its own window. A GitHub page shares an absolute
    // deadline across all its images, leaving time to send the response.
    let deadline = decode_deadline.unwrap_or_else(|| Instant::now() + IMAGE_PROCESS_TIMEOUT);
    let (tx, rx) = crossbeam_channel::bounded(1);
    #[cfg(test)]
    let hold = HOLD_IMAGE_DECODER.take();
    // The route's task identity is thread-local, so ask who the caller is here
    // and carry only the answer onto the image worker thread.
    let allow_webp = caller_is_broca();
    // The worker owns admission until decoding actually ends, including after a
    // caller timeout.
    let spawned = std::thread::Builder::new()
        .name("aft-read-media".to_string())
        .stack_size(8 * 1024 * 1024)
        .spawn(move || {
            let _permit = permit;
            #[cfg(test)]
            if let Some((entered, release)) = hold {
                let _ = entered.send(());
                let _ = release.recv();
            }
            let result = match budget {
                Some(budget) => {
                    process_image_fitting(raw_bytes, kind, budget, deadline, allow_webp)
                }
                None => process_image(raw_bytes, kind, allow_webp, deadline),
            };
            let _ = tx.send(result);
        });
    if let Err(error) = spawned {
        return Err(ImageReadError::Omitted(format!(
            "failed to start image processing: {error}"
        )));
    }

    let timeout = if budget.is_some() {
        deadline.saturating_duration_since(Instant::now())
    } else {
        IMAGE_PROCESS_TIMEOUT
    };
    match rx.recv_timeout(timeout) {
        Ok(result) => result,
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => Err(format!(
            "image processing timed out after {} seconds",
            IMAGE_PROCESS_TIMEOUT.as_secs()
        )),
        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
            Err("image processing worker stopped before returning a result".to_string())
        }
    }
    .map_err(ImageReadError::Omitted)
}

fn process_image_fitting(
    raw_bytes: Vec<u8>,
    kind: ImageKind,
    budget: usize,
    deadline: Instant,
    allow_webp: bool,
) -> Result<ProcessedImage, String> {
    if Instant::now() >= deadline {
        return Err("image processing timed out while fitting reply".into());
    }
    let mut reader =
        image::ImageReader::with_format(Cursor::new(raw_bytes.as_slice()), kind.format());
    reader.limits(image_decode_limits());
    let mut decoder = reader
        .into_decoder()
        .map_err(format_image_processing_error)?;
    let orientation = decoder
        .orientation()
        .map_err(format_image_processing_error)?;
    let mut decoded = DynamicImage::from_decoder(decoder).map_err(format_image_processing_error)?;
    if Instant::now() >= deadline {
        return Err("image processing timed out while fitting reply".into());
    }
    let (width, height) = decoded.dimensions();
    let animated = is_animated_image(&raw_bytes, kind);
    if width.max(height) <= MAX_INLINE_IMAGE_DIMENSION
        && base64_len(raw_bytes.len()).is_some_and(|bytes| bytes <= budget)
    {
        return Ok(ProcessedImage {
            bytes: raw_bytes,
            mime: kind.mime(),
            width,
            height,
            source_width: width,
            source_height: height,
            resized: false,
            source_mime: None,
            animation: if animated { "preserved" } else { "none" },
            orientation_applied: false,
        });
    }
    let allow_lossy = image_is_opaque(&decoded) && !animated;
    let orientation_applied = orientation != Orientation::NoTransforms;
    if orientation_applied {
        decoded.apply_orientation(orientation);
    }
    let (source_width, source_height) = decoded.dimensions();
    let (target_width, target_height) = resized_dimensions(source_width, source_height);
    let mut current = if source_width.max(source_height) > MAX_INLINE_IMAGE_DIMENSION {
        image_resize::shrink(&decoded, target_width, target_height)
    } else {
        decoded
    };
    let mut result = if source_width.max(source_height) > MAX_INLINE_IMAGE_DIMENSION {
        let (bytes, mime) = encode_fitted_image(&current, kind, allow_lossy, allow_webp, deadline)?;
        ProcessedImage {
            bytes,
            mime,
            width: target_width,
            height: target_height,
            source_width,
            source_height,
            resized: true,
            source_mime: Some(kind.mime()),
            animation: if animated { "first_frame" } else { "none" },
            orientation_applied,
        }
    } else {
        ProcessedImage {
            bytes: raw_bytes,
            mime: kind.mime(),
            width: source_width,
            height: source_height,
            source_width,
            source_height,
            resized: false,
            source_mime: None,
            animation: if animated { "preserved" } else { "none" },
            orientation_applied: false,
        }
    };
    for _ in 0..MAX_IMAGE_FIT_STEPS {
        if Instant::now() >= deadline {
            return Err("image processing timed out while fitting reply".into());
        }
        if base64_len(result.bytes.len()).is_some_and(|bytes| bytes <= budget) {
            return Ok(result);
        }
        let long_side = current.width().max(current.height());
        let at_floor = long_side <= MIN_FITTED_IMAGE_DIMENSION;
        if at_floor && result.resized {
            break;
        }
        let next = if at_floor {
            long_side
        } else {
            (long_side * 3 / 4).max(MIN_FITTED_IMAGE_DIMENSION)
        };
        let width =
            ((u64::from(current.width()) * u64::from(next)) / u64::from(long_side)).max(1) as u32;
        let height =
            ((u64::from(current.height()) * u64::from(next)) / u64::from(long_side)).max(1) as u32;
        if !at_floor {
            current = image_resize::shrink(&current, width, height);
        }
        if Instant::now() >= deadline {
            return Err("image processing timed out while fitting reply".into());
        }
        let (mut bytes, mut mime) =
            encode_fitted_image(&current, kind, allow_lossy, allow_webp, deadline)?;
        if mime != ImageKind::Jpeg.mime()
            && base64_len(bytes.len()).is_none_or(|bytes| bytes > budget)
            && allow_lossy
        {
            if Instant::now() >= deadline {
                return Err("image processing timed out while fitting reply".into());
            }
            let jpeg = encode_jpeg(&current)?;
            if jpeg.len() < bytes.len() {
                bytes = jpeg;
                mime = ImageKind::Jpeg.mime();
            }
        }
        result = ProcessedImage {
            bytes,
            mime,
            width,
            height,
            source_width,
            source_height,
            resized: true,
            source_mime: Some(kind.mime()),
            animation: if animated { "first_frame" } else { "none" },
            orientation_applied,
        };
        if at_floor {
            break;
        }
    }
    Ok(result)
}

fn image_decode_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODE_IMAGE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_IMAGE_DIMENSION);
    limits.max_alloc = Some(MAX_IMAGE_DECODE_ALLOC);
    limits
}

fn process_image(
    raw_bytes: Vec<u8>,
    kind: ImageKind,
    allow_webp: bool,
    deadline: Instant,
) -> Result<ProcessedImage, String> {
    let source_mime = kind.mime();
    let mut reader =
        image::ImageReader::with_format(Cursor::new(raw_bytes.as_slice()), kind.format());
    reader.limits(image_decode_limits());
    let mut decoder = reader
        .into_decoder()
        .map_err(format_image_processing_error)?;
    let orientation = decoder
        .orientation()
        .map_err(format_image_processing_error)?;
    let mut decoded = DynamicImage::from_decoder(decoder).map_err(format_image_processing_error)?;
    let (decoded_width, decoded_height) = decoded.dimensions();
    let animated = is_animated_image(&raw_bytes, kind);

    if decoded_width.max(decoded_height) <= MAX_INLINE_IMAGE_DIMENSION {
        return Ok(ProcessedImage {
            bytes: raw_bytes,
            mime: source_mime,
            width: decoded_width,
            height: decoded_height,
            source_width: decoded_width,
            source_height: decoded_height,
            resized: false,
            source_mime: None,
            animation: if animated { "preserved" } else { "none" },
            orientation_applied: false,
        });
    }

    let orientation_applied = orientation != Orientation::NoTransforms;
    if orientation_applied {
        decoded.apply_orientation(orientation);
    }
    let (oriented_width, oriented_height) = decoded.dimensions();
    let (target_width, target_height) = resized_dimensions(oriented_width, oriented_height);
    let resized = image_resize::shrink(&decoded, target_width, target_height);
    let (bytes, mime) = encode_resized_image(&resized, kind, allow_webp, deadline)?;

    Ok(ProcessedImage {
        bytes,
        mime,
        width: target_width,
        height: target_height,
        source_width: oriented_width,
        source_height: oriented_height,
        resized: true,
        source_mime: Some(source_mime),
        animation: if animated { "first_frame" } else { "none" },
        orientation_applied,
    })
}

fn format_image_processing_error(err: image::ImageError) -> String {
    match err {
        image::ImageError::Limits(_) => format!("image exceeds processing limits: {err}"),
        _ => format!("image decode failed: {err}"),
    }
}

fn resized_dimensions(width: u32, height: u32) -> (u32, u32) {
    let longer = width.max(height) as f64;
    let scale = MAX_INLINE_IMAGE_DIMENSION as f64 / longer;
    let target_width = ((width as f64 * scale).round() as u32).max(1);
    let target_height = ((height as f64 * scale).round() as u32).max(1);
    (target_width, target_height)
}

fn is_animated_image(bytes: &[u8], kind: ImageKind) -> bool {
    match kind {
        ImageKind::Gif => gif_has_multiple_frames(bytes),
        ImageKind::Png => png_has_animation_control_chunk(bytes),
        ImageKind::WebP => webp_has_animation(bytes),
        ImageKind::Jpeg => false,
    }
}

fn gif_has_multiple_frames(bytes: &[u8]) -> bool {
    if bytes.len() < 13 || !bytes.starts_with(b"GIF8") {
        return false;
    }
    let packed = bytes[10];
    let global_color_table_len = if packed & 0x80 != 0 {
        3usize.saturating_mul(1usize << ((packed & 0x07) + 1))
    } else {
        0
    };
    let mut index = 13usize.saturating_add(global_color_table_len);
    let mut frames = 0usize;
    while index < bytes.len() {
        match bytes[index] {
            0x2C => {
                frames += 1;
                if frames > 1 {
                    return true;
                }
                if index + 10 > bytes.len() {
                    return false;
                }
                let packed = bytes[index + 9];
                index += 10;
                if packed & 0x80 != 0 {
                    index = index
                        .saturating_add(3usize.saturating_mul(1usize << ((packed & 0x07) + 1)));
                }
                if index >= bytes.len() {
                    return false;
                }
                index += 1; // LZW minimum code size.
                index = skip_gif_sub_blocks(bytes, index);
            }
            0x21 => {
                if index + 2 > bytes.len() {
                    return false;
                }
                index = skip_gif_sub_blocks(bytes, index + 2);
            }
            0x3B => return false,
            _ => return false,
        }
    }
    false
}

fn skip_gif_sub_blocks(bytes: &[u8], mut index: usize) -> usize {
    while index < bytes.len() {
        let len = bytes[index] as usize;
        index += 1;
        if len == 0 {
            break;
        }
        index = index.saturating_add(len);
    }
    index
}

fn png_has_animation_control_chunk(bytes: &[u8]) -> bool {
    if bytes.len() < 8 || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return false;
    }
    let mut index = 8usize;
    while index + 12 <= bytes.len() {
        let length = u32::from_be_bytes([
            bytes[index],
            bytes[index + 1],
            bytes[index + 2],
            bytes[index + 3],
        ]) as usize;
        let chunk_type = &bytes[index + 4..index + 8];
        if chunk_type == b"acTL" {
            return true;
        }
        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            return false;
        }
        index = index.saturating_add(12).saturating_add(length);
    }
    false
}

fn webp_has_animation(bytes: &[u8]) -> bool {
    if bytes.len() < 12 || !bytes.starts_with(b"RIFF") || &bytes[8..12] != b"WEBP" {
        return false;
    }
    let mut index = 12usize;
    while index + 8 <= bytes.len() {
        let chunk_type = &bytes[index..index + 4];
        let chunk_len = u32::from_le_bytes([
            bytes[index + 4],
            bytes[index + 5],
            bytes[index + 6],
            bytes[index + 7],
        ]) as usize;
        let payload_start = index + 8;
        if chunk_type == b"VP8X" && payload_start < bytes.len() && bytes[payload_start] & 0x02 != 0
        {
            return true;
        }
        if chunk_type == b"ANIM" || chunk_type == b"ANMF" {
            return true;
        }
        index = payload_start
            .saturating_add(chunk_len)
            .saturating_add(chunk_len % 2);
    }
    false
}

/// Refusal for a line window whose start comes after its end. Clamping such a
/// window used to return an empty success, which reads exactly like "those
/// lines exist and are empty"; agents drew wrong conclusions from it.
fn inverted_range_error(id: &str, start_line: u64, end_line: u64) -> Response {
    Response::error(
        id,
        "invalid_range",
        inverted_range_message("startLine", start_line, end_line),
    )
}

/// The refusal text for a start line after the end line. The usual cause is
/// an end line sent as a line count (`startLine: 232, endLine: 125` meaning
/// "125 lines from 232"), so the message spells out the end line that
/// reading would take, and the offset/limit form that takes a count.
pub(crate) fn inverted_range_message(start_name: &str, start: u64, end: u64) -> String {
    let count_end = start.saturating_add(end) - 1;
    format!(
        "invalid_range: {start_name} {start} is after endLine {end}; no lines selected. endLine is a line number, not a count: to read {end} lines from line {start}, use endLine={count_end} (or offset={start}, limit={end}). Otherwise use a start line at or before the end line."
    )
}

/// Refusal for a window that starts after the last line of a non-empty file,
/// for the same reason as [`inverted_range_error`]: zero lines must never
/// look like a successful read.
fn start_past_end_error(id: &str, start_line: u64, total_lines: u32) -> Response {
    Response::error(
        id,
        "invalid_range",
        format!(
            "invalid_range: startLine {start_line} is past the end of the file ({total_lines} lines); no lines selected. Use a start line between 1 and {total_lines}."
        ),
    )
}

pub(crate) fn is_github_read_target(file: &str) -> bool {
    file.starts_with("issue://") || file.starts_with("pr://")
}

pub(crate) fn github_read_engine(ctx: &AppContext) -> Arc<GithubReadEngine> {
    let database_path = ctx.storage_dir().join("aft.db");
    let mut engines = GITHUB_READ_ENGINES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let engine = Arc::clone(engines.entry(database_path.clone()).or_insert_with(|| {
        Arc::new(GithubReadEngine::new(
            sqlite_cache_store(database_path.clone()),
            Arc::new(GhCliFetcher::system()),
            Arc::new(ReqwestGithubImageDownloader),
            Arc::new(SystemGithubReadClock),
        ))
    }));
    drop(engines);
    // The cache works through the context's own connection when it has one.
    engine.attach_resident_connection(ctx.app().db_for_path(&database_path).as_ref());
    engine
}

/// Serves `document` for every GitHub read made through `ctx`'s storage, in
/// place of the `gh` CLI. For daemon tests that record GitHub reads.
#[cfg(feature = "test-support")]
pub fn serve_github_document_for_test(
    ctx: &AppContext,
    document: crate::github_read::GithubDocument,
) {
    struct Fixed(crate::github_read::GithubDocument);
    impl crate::github_read::GithubFetcher for Fixed {
        fn fetch(
            &self,
            _: &crate::github_read::GithubFetchRequest,
        ) -> Result<crate::github_read::GithubDocument, crate::github_read::GithubReadError>
        {
            Ok(self.0.clone())
        }
    }
    let database_path = ctx.storage_dir().join("aft.db");
    GITHUB_READ_ENGINES
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(
            database_path.clone(),
            Arc::new(GithubReadEngine::new(
                sqlite_cache_store(database_path),
                Arc::new(Fixed(document)),
                Arc::new(ReqwestGithubImageDownloader),
                Arc::new(SystemGithubReadClock),
            )),
        );
}

fn github_read_selector(req: &RawRequest) -> (GithubReadSelector, usize) {
    let start_line = req
        .params
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let end_line = req
        .params
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|value| value as usize);
    let limit = req
        .params
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_LIMIT as u64) as usize;
    (
        GithubReadSelector::LineRange {
            start_line,
            end_line,
            limit,
        },
        start_line,
    )
}

fn start_github_read(
    req: &RawRequest,
    ctx: &AppContext,
    file: &str,
) -> Result<(GithubReadStart, usize), Response> {
    start_github_read_with_view(req, ctx, file, GithubReadView::Document)
}

fn start_github_read_with_view(
    req: &RawRequest,
    ctx: &AppContext,
    file: &str,
    view: GithubReadView,
) -> Result<(GithubReadStart, usize), Response> {
    if ctx.request_force_restrict(&req.id) {
        return Err(Response::error(
            &req.id,
            "external_fetch_restricted",
            "Network-backed GitHub reads are unavailable on restricted binds.",
        ));
    }
    let working_directory = ctx
        .config()
        .project_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| std::env::temp_dir()));
    let (selector, start_line) = github_read_selector(req);
    let vision_capability = req.params.get("vision_capability").and_then(Value::as_bool);
    let authentication_identity = format!("session:{}", req.session());
    let gh_read = ctx.config().github.clone();
    github_read_engine(ctx)
        .start_resource_with_view(
            &gh_read,
            file,
            working_directory,
            authentication_identity,
            vision_capability,
            selector,
            view,
        )
        .map(|start| (start, start_line))
        .map_err(|error| Response::error(&req.id, error.code(), error.to_string()))
}

/// Longest a tool call waits for a live GitHub read, whatever budget it has.
const GITHUB_READ_WAIT_CEILING: Duration = Duration::from_secs(20);
/// Time kept back from the call's budget so the reply can still be built.
const GITHUB_READ_RETURN_MARGIN: Duration = Duration::from_secs(1);

/// Wait for a GitHub read no longer than the call's budget (less a reply
/// margin) or [`GITHUB_READ_WAIT_CEILING`]. A read still running then is
/// answered with its cached copy, or as pending; it keeps running and fills
/// the cache for the next call.
pub(crate) fn wait_for_github_read(
    start: GithubReadStart,
) -> Result<GithubReadCompletion, crate::github_read::GithubReadError> {
    match start {
        GithubReadStart::Immediate(completion) => Ok(completion),
        GithubReadStart::Deferred(pending) => pending.wait_until(github_read_deadline()),
    }
}

fn github_read_deadline() -> std::time::Instant {
    let now = std::time::Instant::now();
    let ceiling = now + GITHUB_READ_WAIT_CEILING;
    match crate::bounded_io::current() {
        Some(budget) => budget
            .deadline
            .checked_sub(GITHUB_READ_RETURN_MARGIN)
            .unwrap_or(now)
            .clamp(now, ceiling),
        None => ceiling,
    }
}

struct GithubCommentRead {
    guard: crate::hashline::integration::BindingGuard,
    ordinal: usize,
}

impl GithubCommentRead {
    fn capture(req: &RawRequest, ctx: &AppContext, file: &str) -> Option<Self> {
        let ordinal = parse_resource(file)
            .ok()?
            .comment_selector?
            .single_positive_ordinal()?;
        let (guard, _) = super::hashline::effective_binding(req, ctx)?;
        Some(Self { guard, ordinal })
    }

    fn publish(
        &self,
        req: &RawRequest,
        completion: &GithubReadCompletion,
    ) -> Option<Result<(usize, crate::hashline::snapshot::TaggedRendering), Response>> {
        use super::github_comments::{comment_snapshot_key, issue_comment_id};
        use crate::github_read::{discussion_target_at_ordinal, GithubDiscussionTarget};
        use crate::hashline::snapshot::{
            capture_github_comment, ReadPublication, ReadSelection, RenderOptions, UntaggableReason,
        };

        // Cached pages contain rendered Markdown, not stable IDs and raw bodies.
        let document = completion.document.as_ref()?;
        let GithubDiscussionTarget::Comment(comment) =
            discussion_target_at_ordinal(document, self.ordinal)?
        else {
            return None;
        };
        let id = issue_comment_id(comment.url.as_deref()?)?;
        let key = comment_snapshot_key(&document.repository, id);
        let file = req.params.get("file")?.as_str()?;
        let (
            GithubReadSelector::LineRange {
                start_line,
                end_line,
                limit,
            },
            _,
        ) = github_read_selector(req)
        else {
            return None;
        };
        let end = end_line.unwrap_or_else(|| start_line.saturating_add(limit).saturating_sub(1));
        let selection = if comment.body.is_empty() && start_line == 1 && end >= 1 {
            ReadSelection::whole_file()
        } else {
            ReadSelection::range(start_line, end)
        };
        let options = RenderOptions {
            reserved_bytes: 10 * 1024,
            reserved_lines: HASHLINE_RESERVED_LINES,
            ..Default::default()
        };
        match self.guard.with_binding_mut(|binding| {
            capture_github_comment(
                binding.snapshots_mut(),
                &key,
                file,
                selection,
                options,
                &comment.body,
            )
        }) {
            ReadPublication::Tagged {
                snapshot,
                rendering,
            } => Some(Ok((snapshot.total_lines, rendering))),
            ReadPublication::Tagless {
                reason: UntaggableReason::BeyondEof,
                ..
            } => {
                // Check the raw body before falling back to the rendered page,
                // whose headings use a different line numbering.
                let total = comment.body.lines().count();
                (start_line > total).then(|| {
                    Err(start_past_end_error(
                        &req.id,
                        start_line as u64,
                        total as u32,
                    ))
                })
            }
            ReadPublication::Tagless { .. } => None,
        }
    }
}

fn github_read_response(
    req: &RawRequest,
    mut completion: GithubReadCompletion,
    start_line: usize,
    comment_read: Option<&GithubCommentRead>,
) -> Response {
    capture::github(&completion);
    let mut tagged = match comment_read
        .and_then(|read| read.publish(req, &completion))
        .transpose()
    {
        Ok(tagged) => tagged,
        Err(response) => return response,
    };
    let (start_line, lines_read, actual_end, truncated) = if let Some((total, rendering)) =
        &mut tagged
    {
        completion.total_lines = *total;
        completion.content = std::mem::take(&mut rendering.text);
        let first = rendering
            .rendered_lines
            .first()
            .copied()
            .unwrap_or(start_line);
        let last = rendering.rendered_lines.last().copied().unwrap_or(first);
        let truncated = first > 1
            || last < *total
            || rendering.elided_range.is_some()
            || !rendering.display_truncated_lines.is_empty();
        (first, rendering.rendered_lines.len(), last, truncated)
    } else if let Some(page) = &completion.diff_page {
        (
            page.start_line,
            page.lines_read,
            page.end_line,
            page.truncated,
        )
    } else {
        // A start past the end selects nothing. An empty success would read
        // as "those lines exist and are empty", as for file reads.
        if start_line > completion.total_lines && completion.total_lines > 0 {
            let mut message = format!(
                "invalid_range: startLine {start_line} is past the end of the document ({total} lines); no lines selected. Use a start line between 1 and {total}.",
                total = completion.total_lines
            );
            if completion.notice_lines > 0 {
                // The length is that of a stored copy; the live document may
                // be longer. No line was selected, so only the notice is here.
                message.push('\n');
                message.push_str(completion.content.trim_end());
            }
            return Response::error(&req.id, "invalid_range", message);
        }
        // Neither the notice before a cached page nor the truncation notice
        // after a page cut at the byte ceiling is a document line.
        let lines_read = completion
            .content
            .lines()
            .count()
            .saturating_sub(completion.notice_lines)
            .saturating_sub(usize::from(completion.page_cut_by_size));
        let actual_end = start_line.saturating_add(lines_read.saturating_sub(1));
        (
            start_line,
            lines_read,
            actual_end,
            completion.page_cut_by_size
                || lines_read > 0 && (start_line > 1 || actual_end < completion.total_lines),
        )
    };
    let attachments = if aft_net::secret::call_context::active() {
        match fit_github_images(req, &mut completion) {
            Ok(attachments) => attachments,
            Err(response) => return response,
        }
    } else {
        completion
            .attachments
            .into_iter()
            .map(|attachment| {
                let bytes = attachment.bytes.len();
                let data = BASE64.encode(&attachment.bytes);
                let base64_bytes = data.len();
                serde_json::json!({
                    "kind": "image",
                    "mime": attachment.mime,
                    "data": data,
                    "bytes": bytes,
                    "base64_bytes": base64_bytes,
                    "source_url": attachment.source_url,
                })
            })
            .collect::<Vec<_>>()
    };
    let mut data = serde_json::json!({
        "content": completion.content,
        "attachments": attachments,
        "complete": !truncated && !completion.document_gap,
        "total_lines": completion.total_lines,
        "lines_read": lines_read,
        "start_line": start_line,
        "end_line": actual_end,
        "truncated": truncated,
    });
    if let Some((_, rendering)) = tagged {
        data["requested_path"] = Value::String(rendering.requested_path);
        data["hashline_tag"] = Value::String(rendering.tag);
        if rendering.elided_range.is_some() {
            data["read_output_frozen"] = Value::Bool(true);
        }
    }
    if let (Some(note), Some(data)) = (completion.freshness.note(), data.as_object_mut()) {
        data.insert(
            "freshness_note".to_string(),
            Value::String(note.to_string()),
        );
    }
    Response::success(&req.id, data)
}

fn fit_github_images(
    req: &RawRequest,
    completion: &mut GithubReadCompletion,
) -> Result<Vec<Value>, Response> {
    let images = std::mem::take(&mut completion.attachments);
    let links = images
        .iter()
        .map(|image| image.source_url.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    // Reserve the complete omission note before choosing any image. Replies with
    // structuredContent serialize text three times and images twice; reserving
    // that worst case also fits connections that receive content only.
    let reserved_text = format!(
        "{}\n\n{} more images not attached: {links}",
        completion.content,
        images.len()
    );
    let text_bytes = serde_json::to_vec(&reserved_text)
        .expect("read text is JSON")
        .len()
        .saturating_mul(3);
    if text_bytes.saturating_add(IMAGE_REPLY_MARGIN_BYTES)
        >= crate::response_finalize::MAX_RESULT_BYTES
    {
        return Err(crate::response_finalize::too_large(
            &req.id,
            text_bytes.saturating_add(IMAGE_REPLY_MARGIN_BYTES),
            "read a page with fewer or smaller images",
        ));
    }
    let mut remaining = crate::response_finalize::MAX_RESULT_BYTES
        .saturating_sub(IMAGE_REPLY_MARGIN_BYTES)
        .saturating_sub(text_bytes)
        .saturating_sub(1)
        / 2;
    // All images share one processing window, without consuming the time already
    // reserved to return a network-backed read to its caller.
    let now = Instant::now();
    let deadline = crate::bounded_io::current().map_or(now + IMAGE_PROCESS_TIMEOUT, |budget| {
        budget
            .deadline
            .checked_sub(GITHUB_READ_RETURN_MARGIN)
            .unwrap_or(now)
            .max(now)
            .min(now + IMAGE_PROCESS_TIMEOUT)
    });
    let mut attached = Vec::new();
    let mut omitted = Vec::new();
    let mut stopped = false;
    for image in images {
        if !stopped && remaining > 0 && Instant::now() < deadline {
            if let Some(SniffedMedia::Image(kind)) = sniff_media(&image.bytes) {
                if let Ok(processed) = process_image_with_budget_timeout(
                    image.bytes,
                    kind,
                    Some(remaining),
                    Some(deadline),
                ) {
                    let encoded = base64_len(processed.bytes.len()).unwrap_or(usize::MAX);
                    if encoded <= remaining {
                        let mut response = image_attachment_response_with_budget(
                            &req.id,
                            processed,
                            Some(remaining),
                        );
                        if let Some(mut attachment) = response
                            .data
                            .get_mut("attachments")
                            .and_then(Value::as_array_mut)
                            .and_then(Vec::pop)
                        {
                            attachment["source_url"] = serde_json::json!(image.source_url);
                            attachment["alt"] = serde_json::json!(image.source_url);
                            remaining -= encoded;
                            attached.push(attachment);
                            continue;
                        }
                    }
                }
            }
        }
        // Attach a prefix only. A failure or exhausted budget never makes a later
        // image jump ahead of an earlier one; every omitted source remains visible.
        stopped = true;
        omitted.push(image.source_url);
    }
    if !omitted.is_empty() {
        let more = if attached.is_empty() { "" } else { "more " };
        let noun = if omitted.len() == 1 {
            "image"
        } else {
            "images"
        };
        completion.content.push_str(&format!(
            "\n\n{} {more}{noun} not attached: {}",
            omitted.len(),
            omitted.join(", ")
        ));
    }
    Ok(attached)
}

fn handle_github_read(req: &RawRequest, ctx: &AppContext, file: &str) -> Response {
    let comment_read = GithubCommentRead::capture(req, ctx, file);
    let (start, start_line) = match start_github_read(req, ctx, file) {
        Ok(start) => start,
        Err(response) => return response,
    };
    match wait_for_github_read(start) {
        Ok(completion) => github_read_response(req, completion, start_line, comment_read.as_ref()),
        Err(error) => Response::error(&req.id, error.code(), error.to_string()),
    }
}

/// Render a concise live GitHub index through the same gate and fetch engine as
/// `read`. A failed refresh returns the cache's explicitly labelled read copy.
pub(crate) fn handle_github_outline(req: &RawRequest, ctx: &AppContext, target: &str) -> Response {
    let (start, _) = match start_github_read_with_view(req, ctx, target, GithubReadView::Outline) {
        Ok(start) => start,
        Err(response) => return response,
    };
    match wait_for_github_read(start) {
        Ok(completion) => Response::success(
            &req.id,
            serde_json::json!({
                "text": completion.content,
                "complete": matches!(completion.freshness, crate::github_read::GithubReadFreshness::Fetched)
                    && !completion.document_gap,
            }),
        ),
        Err(error) => Response::error(&req.id, error.code(), error.to_string()),
    }
}

/// Zoom GitHub discussion ordinals by reusing `read`'s selector renderer.
pub(crate) fn handle_github_zoom(
    req: &RawRequest,
    ctx: &AppContext,
    target: &str,
    selector: &str,
) -> Response {
    let resource = match parse_resource(target) {
        Ok(resource) if resource.diff_path.is_some() => {
            let hint = aft_base::tool_gate::reply_hint("read", "Use read for diffs; ");
            return Response::error(
                &req.id,
                "invalid_resource",
                format!(
                    "{hint}{} does not support diff links",
                    aft_base::host_tool_names::reply_tool_name("aft_zoom")
                ),
            );
        }
        Ok(resource) if resource.comment_selector.is_none() => resource,
        Ok(_) => return Response::error(
            &req.id,
            "invalid_resource",
            "GitHub zoom target must not include /comments; pass discussion ordinals in symbols",
        ),
        Err(error) => return Response::error(&req.id, error.code(), error.to_string()),
    };
    let selected = format!("{}/comments/{selector}", resource.base_spelling());
    let (start, _) = match start_github_read(req, ctx, &selected) {
        Ok(start) => start,
        Err(response) => return response,
    };
    match wait_for_github_read(start) {
        Ok(completion) => {
            let end_line = completion.content.lines().count().max(1) as u32;
            Response::success(
                &req.id,
                serde_json::json!({
                    "name": format!("items {selector}"),
                    "kind": "github-discussion",
                    "range": {
                        "start_line": 1,
                        "start_col": 1,
                        "end_line": end_line,
                        "end_col": 1,
                    },
                    "content": completion.content,
                    "context_before": [],
                    "context_after": [],
                    "annotations": { "calls_out": [], "called_by": [] },
                }),
            )
        }
        Err(error) => Response::error(&req.id, error.code(), error.to_string()),
    }
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_availability_preserves_the_clip_diagnostic_without_grep() {
        for (off, hint) in [
            (
                vec![],
                " Use grep in this file to find text beyond the clip.",
            ),
            (vec!["grep".into()], ""),
        ] {
            let _scope = aft_base::tool_gate::ReplyToolAvailability::configured(off).enter();
            let mut output = String::new();
            super::append_clipped_line_notice(&mut output, &mut None, &[2], Some(3));
            assert_eq!(
                output,
                format!("\nAll lines in range shown (3); line 2 clipped at 2,000 bytes.{hint}\n")
            );
        }
    }
    #[test]
    fn reply_catalog_github_zoom_diff_refusal() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let req = serde_json::from_value(serde_json::json!({"id":"1", "command":"zoom"})).unwrap();
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let zoom = if bare { "zoom" } else { "aft_zoom" };
            let response =
                super::handle_github_zoom(&req, &ctx, "pr://owner/repo/42/diff/a.rs", "1");
            assert_eq!(
                response.data["message"],
                format!("Use read for diffs; {zoom} does not support diff links"),
                "{catalog}"
            );
        });
    }
}

/// Build a standalone `read` outcome without waiting on network-backed GitHub work.
pub fn build_read_outcome(req: RawRequest, ctx: &AppContext) -> DispatchOutcome {
    let Some(file) = req
        .params
        .get("file")
        .and_then(Value::as_str)
        .filter(|file| is_github_read_target(file))
        .map(str::to_owned)
    else {
        return DispatchOutcome::Immediate(handle_read(&req, ctx));
    };
    let comment_read = GithubCommentRead::capture(&req, ctx, &file);
    let (start, start_line) = match start_github_read(&req, ctx, &file) {
        Ok(start) => start,
        Err(response) => return DispatchOutcome::Immediate(response),
    };
    let pending = match start {
        GithubReadStart::Immediate(completion) => {
            return DispatchOutcome::Immediate(github_read_response(
                &req,
                completion,
                start_line,
                comment_read.as_ref(),
            ));
        }
        GithubReadStart::Deferred(pending) => pending,
    };

    let request_id = req.id.clone();
    let session_id = req.session().to_string();
    if let Some(completion) = pending.try_complete() {
        return DispatchOutcome::Immediate(match completion {
            Ok(completion) => {
                github_read_response(&req, completion, start_line, comment_read.as_ref())
            }
            Err(error) => Response::error(&req.id, error.code(), error.to_string()),
        });
    }

    // The transport can reconfigure the session while a deferred read waits.
    // Reacquire the binding only when publishing, so reconfiguration never
    // has to wait on a guard held by its own response loop.
    let tag_comment = comment_read.is_some();
    drop(comment_read);

    // The deferred route has the same deadline as a blocking wait: once it
    // passes, the late answer (the cached copy, or pending) is given, and the
    // poll timer is set to wake the response at the deadline even if the
    // fetch never sends anything.
    let started = std::time::Instant::now();
    let deadline = github_read_deadline();
    let (receiver, late) = pending.into_parts();
    let deferred = PendingResponse::from_receiver(
        request_id,
        session_id,
        "read".to_string(),
        receiver,
        move |ctx, result| {
            let completion = match result {
                Ok(completion) => completion,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    if std::time::Instant::now() < deadline {
                        return None;
                    }
                    late.answer(deadline.saturating_duration_since(started))
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err(crate::github_read::worker_stopped())
                }
            };
            Some(match completion {
                Ok(completion) => {
                    let comment_read = tag_comment
                        .then(|| GithubCommentRead::capture(&req, ctx, &file))
                        .flatten();
                    github_read_response(&req, completion, start_line, comment_read.as_ref())
                }
                Err(error) => Response::error(&req.id, error.code(), error.to_string()),
            })
        },
    );
    let until_deadline = deadline
        .saturating_duration_since(started)
        .max(Duration::from_millis(1));
    let wake = deferred
        .poll_interval()
        .map_or(until_deadline, |interval| interval.min(until_deadline));
    DispatchOutcome::Deferred(deferred.with_poll_interval(wake))
}

/// Handle a `read` request.
///
/// Params:
///   - `file` (string, required) — path to file or directory
///   - `start_line` (u32, optional) — 1-based start line (default: 1)
///   - `end_line` (u32, optional) — 1-based end line (default: start_line + limit - 1)
///   - `limit` (u32, optional) — max lines to return (default: 2000)
///
/// Returns for files:
///   `{ content, complete, total_lines?, lines_read, start_line, end_line, truncated, byte_size }`
///
/// `complete` is true when all existing content in the requested range (or the
/// whole file if no range was requested) was returned. The read checks for more
/// data after an explicit range without counting the remaining lines, so
/// `total_lines` may be unknown even when the requested range is complete.
///
/// Returns for directories:
///   `{ entries[], total_entries }`
///
/// Returns for binary files:
///   `{ binary: true, byte_size }`
pub fn handle_read(req: &RawRequest, ctx: &AppContext) -> Response {
    let mut response = capture::read(req, ctx, handle_read_inner);
    if aft_net::secret::call_context::active() {
        if let Some(attachments) = response
            .data
            .get_mut("attachments")
            .and_then(Value::as_array_mut)
        {
            for attachment in attachments
                .iter_mut()
                .filter(|part| part["kind"] == "image")
            {
                if !attachment["alt"].is_string() {
                    attachment["alt"] = serde_json::json!(req
                        .params
                        .get("file")
                        .and_then(Value::as_str)
                        .unwrap_or("read image"));
                }
            }
        }
    }
    response
}

fn handle_read_inner(req: &RawRequest, ctx: &AppContext) -> Response {
    if let Some(reference) = crate::revision_read::requested_ref(req) {
        return handle_revision_read(req, ctx, reference);
    }
    if let Some(file) = req.params.get("file").and_then(Value::as_str) {
        if is_github_read_target(file) {
            return handle_github_read(req, ctx, file);
        }
    }

    if let Some(response) = saved_output::read(req, ctx) {
        return response;
    }

    let binding_root = ctx
        .canonical_cache_root_opt()
        .or_else(|| ctx.config().project_root.clone());
    let guard = binding_root.and_then(|root| {
        ctx.hashline_bindings()
            .capture(root, req.session().to_string())
    });
    let capture_source = guard.as_ref().is_some_and(|guard| guard.effective())
        && (req.params.get("_hashline_bash_read_kind").is_none()
            || ctx.config().experimental_bash_rewrite);
    let mut captured_source = None;
    let mut response = handle_read_local(req, ctx, capture_source, &mut captured_source);
    if !response.success
        || (response.data["kind"] == "document"
            && !matches!(captured_source, Some(CapturedRead::Document { .. })))
        || response.data["document_pending"] == true
        || response
            .data
            .get("content")
            .and_then(Value::as_str)
            .is_none()
    {
        return response;
    }

    // Gap marks describe missing bytes; they are not editable snapshot rows.
    if matches!(captured_source, Some(CapturedRead::ZeroGaps)) {
        return response;
    }

    let Some(guard) = guard else {
        return response;
    };
    if !guard.effective() {
        return response;
    }

    let Some(file) = req.params.get("file").and_then(Value::as_str) else {
        return response;
    };
    let path =
        if let Some(CapturedRead::Source { path, .. } | CapturedRead::Document { path, .. }) =
            &captured_source
        {
            path.clone()
        } else {
            match ctx.validate_read_path(&req.id, req.session(), Path::new(file)) {
                Ok(path) => path.as_path().to_path_buf(),
                Err(_) => return response,
            }
        };
    let requested_path = req
        .params
        .get("_hashline_requested_path")
        .and_then(Value::as_str)
        .unwrap_or(file)
        .to_string();
    let bash_kind = req
        .params
        .get("_hashline_bash_read_kind")
        .and_then(Value::as_str)
        .and_then(|kind| match kind {
            "cat" => Some(crate::hashline::snapshot::BashReadKind::Cat),
            "head" => Some(crate::hashline::snapshot::BashReadKind::Head {
                lines: req
                    .params
                    .get("_hashline_bash_read_lines")
                    .and_then(Value::as_u64)
                    .unwrap_or(10) as usize,
            }),
            "tail" => Some(crate::hashline::snapshot::BashReadKind::Tail {
                lines: req
                    .params
                    .get("_hashline_bash_read_lines")
                    .and_then(Value::as_u64)
                    .unwrap_or(10) as usize,
            }),
            _ => None,
        });
    let selection = read_selection(req, &response);
    // Hashline evidence is published before completion/repeated-call reminders
    // and the status bar are appended. Reserve room before rendering; the final
    // cap can shorten those notices, never published rows.
    let render_options = crate::hashline::snapshot::RenderOptions {
        reserved_bytes: 10 * 1024,
        reserved_lines: HASHLINE_RESERVED_LINES,
        max_raw_text_json_bytes: raw_text::wants_hashline_text(req)
            .then_some(raw_text::MAX_HASHLINE_JSON_BYTES),
        ..Default::default()
    };
    #[cfg(test)]
    let reuse = !LEGACY_HASHLINE_READ.with(|legacy| legacy.get());
    #[cfg(not(test))]
    let reuse = true;
    let reused_source = captured_source.as_ref().filter(|_| reuse);
    let publication = guard.with_binding_mut(|binding| {
        if let Some(CapturedRead::Document {
            text, fingerprint, ..
        }) = &captured_source
        {
            return Ok(crate::hashline::snapshot::capture_document(
                binding.snapshots_mut(),
                &path,
                requested_path.clone(),
                selection,
                render_options,
                &text.text,
                *fingerprint,
                matches!(
                    text.format,
                    aft_documents::Format::Word | aft_documents::Format::Excel
                ),
            ));
        }
        if let Some(CapturedRead::Source { source, .. }) = reused_source {
            return crate::hashline::snapshot::capture_taggable_source_with_options(
                binding.snapshots_mut(),
                &path,
                requested_path.clone(),
                selection,
                render_options,
                source,
            );
        }
        if let Some(kind) = bash_kind {
            crate::hashline::snapshot::capture_bash_rewrite_read_with_options(
                binding.snapshots_mut(),
                &path,
                requested_path.clone(),
                kind,
                ctx.config().experimental_bash_rewrite,
                true,
                true,
                render_options,
            )
        } else {
            crate::hashline::snapshot::capture_taggable_read_with_options(
                binding.snapshots_mut(),
                &path,
                requested_path.clone(),
                selection,
                render_options,
            )
        }
    });
    let Ok(publication) = publication else {
        return if captured_source.is_some() {
            handle_read_legacy(req, ctx)
        } else {
            response
        };
    };

    if let Some(data) = response.data.as_object_mut() {
        match publication {
            crate::hashline::snapshot::ReadPublication::Tagged {
                snapshot,
                rendering,
            } => {
                capture::tagged(&rendering);
                let (first_line, last_line) =
                    rendered_line_bounds(&rendering.rendered_lines, rendering.elided_range);
                if reused_source.is_some() && raw_text::wants_hashline_text(req) {
                    let text = raw_text::from_hashline_capture(req, &snapshot, &rendering);
                    data.insert("hashline_raw_text".into(), Value::String(text));
                }
                data.insert("content".into(), Value::String(rendering.text));
                data.remove("read_output_tail");
                if rendering.elided_range.is_some() {
                    data.insert("read_output_frozen".into(), Value::Bool(true));
                    data.insert("complete".into(), Value::Bool(false));
                    data.insert("truncated".into(), Value::Bool(true));
                }
                data.insert(
                    "requested_path".into(),
                    Value::String(rendering.requested_path),
                );
                data.insert("hashline_tag".into(), Value::String(rendering.tag));
                data.insert(
                    "lines_read".into(),
                    Value::from(rendering.rendered_lines.len()),
                );
                data.insert("start_line".into(), Value::from(first_line));
                data.insert("end_line".into(), Value::from(last_line));
                data.insert("total_lines".into(), Value::from(snapshot.total_lines));
            }
            crate::hashline::snapshot::ReadPublication::Tagless { rendering, reason } => {
                if !rendering.text.is_empty() {
                    capture::tagless(&rendering);
                    let (first_line, last_line) =
                        rendered_line_bounds(&rendering.rendered_lines, rendering.elided_range);
                    data.insert(
                        "lines_read".into(),
                        Value::from(rendering.rendered_lines.len()),
                    );
                    data.insert("start_line".into(), Value::from(first_line));
                    data.insert("end_line".into(), Value::from(last_line));
                    data.insert("content".into(), Value::String(rendering.text));
                    data.remove("read_output_tail");
                    if rendering.elided_range.is_some() {
                        data.insert("read_output_frozen".into(), Value::Bool(true));
                        data.insert("complete".into(), Value::Bool(false));
                        data.insert("truncated".into(), Value::Bool(true));
                    }
                }
                data.insert(
                    "requested_path".into(),
                    Value::String(rendering.requested_path),
                );
                data.insert(
                    "hashline_tag_unavailable_reason".into(),
                    Value::String(reason.to_string()),
                );
                if matches!(
                    reason,
                    crate::hashline::snapshot::UntaggableReason::Oversize { .. }
                ) {
                    let content = data
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    data.insert(
                        "content".into(),
                        Value::String(format!("{content}[hashline tag unavailable: {reason}]\n")),
                    );
                }
            }
        }
    }
    response
}

fn rendered_line_bounds(
    lines: &BTreeSet<usize>,
    elided: Option<crate::hashline::snapshot::LineRange>,
) -> (usize, usize) {
    if let Some((&first, &last)) = lines.first().zip(lines.last()) {
        (first, last)
    } else if let Some(range) = elided {
        // No row fit. Paging from end_line + 1 must retry the first omitted row.
        (range.start, range.start - 1)
    } else {
        (1, 1)
    }
}

/// Read `file` as it is at the git revision `reference`.
///
/// The path passes the same read checks as a working-tree read; then the blob
/// is copied out of the object store and rendered by the ordinary file path,
/// so ranges, binary detection, media and size limits behave as they do for
/// a file on disk. No hashline tag is minted: the content is not the working
/// file an edit would change.
fn handle_revision_read(req: &RawRequest, ctx: &AppContext, reference: &str) -> Response {
    if let Err(refusal) = crate::revision_read::check_enabled(req, ctx) {
        return refusal;
    }
    let Some(file) = req.params.get("file").and_then(Value::as_str) else {
        return Response::error(
            &req.id,
            "invalid_request",
            "read: missing required param 'file'",
        );
    };
    if is_github_read_target(file) {
        return Response::error(
            &req.id,
            "invalid_request",
            "read: 'ref' reads repository files; a GitHub issue or pull request has no git revision",
        );
    }
    match ctx.validate_read_path(&req.id, req.session(), Path::new(file)) {
        Ok(path) => capture::admit_path(&path),
        Err(refusal) => return refusal,
    }
    let session = match crate::revision_read::RevisionSession::open(
        req,
        ctx,
        reference,
        Some(Path::new(file)),
    ) {
        Ok(session) => session,
        Err(refusal) => return refusal,
    };
    let staged = match session.materialize(req, ctx, Path::new(file), file) {
        Ok(staged) => staged,
        Err(refusal) => return refusal,
    };
    let mut response = handle_read_path(
        req,
        &staged,
        false,
        &mut None,
        &mut None,
        ctx.config().documents_scans,
    )
    .into_response(req, ctx, None);
    session.annotate(&mut response);
    response
}

struct ReadWindow {
    start: u32,
    end: Option<u64>,
    limit: u32,
}

fn has_requested_range(req: &RawRequest) -> bool {
    ["start_line", "end_line", "limit"]
        .into_iter()
        .any(|field| {
            req.params
                .get(field)
                .and_then(Value::as_u64)
                .is_some_and(|value| value > 0)
        })
}

/// Normalize zero placeholders and line bounds once so physical reads and
/// hashline snapshots select the same 1-based window.
fn read_window(req: &RawRequest) -> Result<ReadWindow, Response> {
    let positive = |field: &str| -> Result<Option<u32>, Response> {
        req.params
            .get(field)
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .map(|value| {
                u32::try_from(value).map_err(|_| {
                    Response::error(
                        &req.id,
                        "invalid_request",
                        format!(
                            "read: '{field}' exceeds the maximum line value {}",
                            u32::MAX
                        ),
                    )
                })
            })
            .transpose()
    };
    Ok(ReadWindow {
        start: positive("start_line")?.unwrap_or(1),
        end: positive("end_line")?.map(u64::from),
        limit: positive("limit")?.unwrap_or(DEFAULT_LIMIT),
    })
}

fn read_selection(
    req: &RawRequest,
    response: &Response,
) -> crate::hashline::snapshot::ReadSelection {
    if let Some(kind) = req
        .params
        .get("_hashline_bash_read_kind")
        .and_then(Value::as_str)
    {
        let lines = req
            .params
            .get("_hashline_bash_read_lines")
            .and_then(Value::as_u64)
            .unwrap_or(10) as usize;
        return match kind {
            "cat" => crate::hashline::snapshot::ReadSelection::WholeFile,
            "head" => crate::hashline::snapshot::ReadSelection::Head(lines),
            "tail" => crate::hashline::snapshot::ReadSelection::Tail(lines),
            _ => crate::hashline::snapshot::ReadSelection::WholeFile,
        };
    }

    let Ok(window) = read_window(req) else {
        return crate::hashline::snapshot::ReadSelection::WholeFile;
    };
    let start = window.start as usize;
    let explicit_end = window.end;
    if req.params.get("start_line").is_some() || explicit_end.is_some() {
        let limit = window.limit as usize;
        let end = explicit_end
            .map(|value| value as usize)
            .unwrap_or_else(|| start.saturating_add(limit).saturating_sub(1));
        return crate::hashline::snapshot::ReadSelection::Range { start, end };
    }

    if response.data.get("total_lines").and_then(Value::as_u64) == Some(0) {
        crate::hashline::snapshot::ReadSelection::WholeFile
    } else {
        crate::hashline::snapshot::ReadSelection::Head(window.limit as usize)
    }
}

fn handle_read_legacy(req: &RawRequest, ctx: &AppContext) -> Response {
    handle_read_local(req, ctx, false, &mut None)
}

enum CapturedRead {
    Source {
        path: PathBuf,
        source: crate::hashline::snapshot::ReadSource,
    },
    Document {
        path: PathBuf,
        text: std::sync::Arc<aft_documents::DocumentText>,
        fingerprint: [u8; 32],
    },
    ZeroGaps,
}

#[cfg(test)]
thread_local! {
    pub(crate) static LEGACY_HASHLINE_READ: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    pub(crate) static LEGACY_READ_RENDER_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(crate) static IMAGE_PROCESSING_DELAY: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
}

#[cfg(test)]
pub(crate) struct HelperStateScope(bool, usize, Duration);
#[cfg(test)]
impl Drop for HelperStateScope {
    fn drop(&mut self) {
        LEGACY_HASHLINE_READ.with(|flag| flag.set(self.0));
        LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.set(self.1));
        IMAGE_PROCESSING_DELAY.with(|delay| delay.set(self.2));
    }
}
#[cfg(test)]
pub(crate) fn helper_state_scope() -> HelperStateScope {
    HelperStateScope(
        LEGACY_HASHLINE_READ.with(|flag| flag.replace(false)),
        LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.replace(0)),
        IMAGE_PROCESSING_DELAY.with(|delay| delay.replace(Duration::ZERO)),
    )
}

fn handle_read_local(
    req: &RawRequest,
    ctx: &AppContext,
    capture_source: bool,
    captured_source: &mut Option<CapturedRead>,
) -> Response {
    let file = match req.params.get("file").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return Response::error(
                &req.id,
                "invalid_request",
                "read: missing required param 'file'",
            );
        }
    };

    handle_read_file(req, ctx, Path::new(file), capture_source, captured_source)
}

/// Read `requested`, the file or folder that `req` names, under the read policy.
fn handle_read_file(
    req: &RawRequest,
    ctx: &AppContext,
    requested: &Path,
    capture_source: bool,
    captured_source: &mut Option<CapturedRead>,
) -> Response {
    if !aft_base::network_share::outside_allowance(requested)
        && ctx
            .bash_background()
            .is_session_owned_artifact_path(req.session(), requested)
        && !ctx
            .bash_background()
            .is_readable_session_owned_artifact_path(req.session(), requested)
    {
        return Response::error(
            &req.id,
            "artifact_refused",
            "read: task artifact has multiple hard links",
        );
    }

    let path = match ctx.validate_read_path(&req.id, req.session(), requested) {
        Ok(path) => path,
        Err(resp) if resp.data["code"] == "path_not_found" => {
            return missing::response(req, ctx, &ctx.resolve_relative_path(requested));
        }
        Err(resp) => return resp,
    };
    capture::admit_path(path.as_path());
    #[cfg(test)]
    opened_checks::authorized();

    if let Some(opened) = ctx.output_files().open(req.session(), &path) {
        return opened
            .and_then(|file| {
                registered::read_with_capture(
                    req,
                    file,
                    None,
                    captured_source,
                    Some((requested, ctx)),
                )
            })
            .unwrap_or_else(|error| {
                Response::error(
                    &req.id,
                    "artifact_refused",
                    format!("read: tool result refused: {error}"),
                )
            });
    }

    if let Some(opened) = ctx
        .bash_background()
        .open_artifact_path(req.session(), path.as_path())
    {
        return opened
            .and_then(|file| {
                let size = file.len().ok();
                registered::read_with_capture(
                    req,
                    file,
                    size,
                    captured_source,
                    Some((requested, ctx)),
                )
                .map_err(|error| format!("artifact_refused: {error}"))
            })
            .unwrap_or_else(|error| {
                Response::error(
                    &req.id,
                    "artifact_refused",
                    format!("read: task artifact refused: {error}"),
                )
            });
    }

    // The helper owns only request data and file bytes, never the actor or its
    // reader hold. Include stat, directory iteration, open, and streaming reads:
    // any of those can wait in the kernel on a protected or remote volume.
    let owned_req = req.clone();
    // Hold the general temp allowance's open checks for every open below,
    // including those the filesystem helpers make. A saved output brings its
    // own checks.
    let _general_temp = (!crate::task_temp_reads::is_admitted_saved_output(&path)).then(|| {
        crate::task_temp_reads::admit_general_temp(opened_checks::general_temp_root(
            ctx, &req.id, &path,
        ))
    });
    #[cfg(test)]
    let legacy = LEGACY_HASHLINE_READ.with(|legacy| legacy.get());
    #[cfg(test)]
    let image_delay = IMAGE_PROCESSING_DELAY.with(|delay| delay.get());
    let scans = ctx.config().documents_scans;
    let result = capture::io(path.as_path(), move |path| {
        #[cfg(test)]
        LEGACY_HASHLINE_READ.with(|value| value.set(legacy));
        #[cfg(test)]
        IMAGE_PROCESSING_DELAY.with(|value| value.set(image_delay));
        let mut captured = None;
        let mut size = None;
        let mut response = handle_read_path(
            &owned_req,
            &path,
            capture_source,
            &mut captured,
            &mut size,
            scans,
        );
        // Raw text is a byte-exact projection, so it cannot substitute a
        // display mark for missing bytes.
        if !matches!(captured, Some(CapturedRead::ZeroGaps)) {
            if let PreparedPathRead::Response(response) = &mut response {
                raw_text::attach(&owned_req, &path, response);
            }
        }
        #[cfg(test)]
        let observations = (
            crate::hashline::snapshot::SOURCE_READS.with(|reads| reads.get()),
            LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.get()),
        );
        #[cfg(not(test))]
        let observations = ();
        Ok((response, captured, observations, size))
    });
    match result {
        Ok((
            PreparedPathRead::Floor {
                protected,
                fallback,
            },
            ..,
        )) => opened_checks::floor_refusal(ctx, req, requested, protected.as_deref(), fallback),
        Ok((response, captured, _observations, size)) => {
            #[cfg(test)]
            {
                crate::hashline::snapshot::SOURCE_READS
                    .with(|reads| reads.set(reads.get() + _observations.0));
                LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.set(bytes.get() + _observations.1));
            }
            *captured_source = captured;
            if let Some(size) = size {
                crate::run_tool_call::read_trace::note_file(size);
            }
            // Decoding, resizing and base64 encoding are CPU work, not OS access.
            // Run them after the filesystem helper returns so a slow image uses
            // the image-processing timeout rather than the filesystem deadline.
            let response = response.into_response(
                req,
                ctx,
                capture_source.then_some((&path, captured_source)),
            );
            if response.data["code"] == "not_found" {
                return missing::response(req, ctx, &path);
            }
            response
        }
        Err(error) => Response::error(&req.id, "read_blocked", error.to_string()),
    }
}

fn handle_read_path(
    req: &RawRequest,
    path: &Path,
    capture_source: bool,
    captured_source: &mut Option<CapturedRead>,
    observed_size: &mut Option<u64>,
    scans: bool,
) -> PreparedPathRead {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return PreparedPathRead::Response(missing::plain(&req.id, path));
        }
        Err(e) => {
            return PreparedPathRead::Response(Response::error(
                &req.id,
                "io_error",
                format!("read: failed to stat file: {}", e),
            ));
        }
    };

    if metadata.is_dir() {
        return PreparedPathRead::Response(handle_directory(req, path));
    }

    if !metadata.is_file() {
        return PreparedPathRead::Response(Response::error(
            &req.id,
            "unsupported_file_type",
            "read: only regular files and directories can be read",
        ));
    }
    *observed_size = Some(metadata.len());

    let (magic, mut opened, before) = match open_with_magic(path, scans) {
        Ok(magic) => magic,
        Err(e) => {
            if let Some(alias) = aft_base::opened_floor::protected_alias(&e) {
                if alias.is_location_unknown() {
                    return PreparedPathRead::Response(Response::error(
                        &req.id,
                        "denied_floor",
                        alias.to_string(),
                    ));
                }
                return PreparedPathRead::Floor {
                    protected: alias.protected().map(Path::to_path_buf),
                    fallback: alias.to_string(),
                };
            }
            return PreparedPathRead::Response(Response::error(
                &req.id,
                "io_error",
                format!("read: failed to read file header: {}", e),
            ));
        }
    };
    match super::document::Input::prepare_if(
        path,
        &magic,
        &mut opened,
        Some(metadata.len()),
        |format| !format.is_picture(),
    ) {
        Ok(Some(document)) => return PreparedPathRead::Document(document),
        Ok(None) => {}
        Err(error) => {
            return PreparedPathRead::Response(Response::error(
                &req.id,
                "io_error",
                format!("read: failed to read file: {error}"),
            ))
        }
    }
    if let Ok(Some(input)) =
        super::document::Input::prepare_unsupported(path, &magic, &mut opened, Some(metadata.len()))
    {
        return PreparedPathRead::Unsupported(input);
    }
    if let Some(media) = sniff_media(&magic) {
        let picture_file = (scans && picture::format(path, &magic).is_some()).then_some((
            magic.as_slice(),
            &mut opened,
            before,
        ));
        return prepare_media_read(
            req,
            path,
            metadata.len(),
            media,
            capture_source,
            captured_source,
            picture_file,
        );
    }

    let response =
        handle_text_or_binary_read(req, path, metadata.len(), capture_source, captured_source);
    if scans && response.success && response.data["binary"] == true {
        if let Ok(Some(input)) = super::document::Input::prepare_if(
            path,
            &magic,
            &mut opened,
            Some(metadata.len()),
            aft_documents::Format::is_picture,
        ) {
            let stamp = picture::Stamp::verified(path, &opened, before, input.size);
            return PreparedPathRead::Picture(response, input, stamp);
        }
    }
    PreparedPathRead::Response(response)
}

fn handle_text_or_binary_read(
    req: &RawRequest,
    path: &Path,
    file_byte_size: u64,
    capture_source: bool,
    captured_source: &mut Option<CapturedRead>,
) -> Response {
    // Parse range parameters. Zero is outside the 1-based domain of every
    // range field, so a `0` placeholder counts as absent rather than selecting
    // an empty window (a zero limit or end line would read no lines at all).
    let window = match read_window(req) {
        Ok(window) => window,
        Err(response) => return response,
    };
    let limit = window.limit;
    let start_line = window.start;
    let explicit_end_line = window.end;
    let has_explicit_range = req.params.get("start_line").is_some()
        || explicit_end_line.is_some()
        || req.params.get("limit").is_some();

    if let Some(end_line) = explicit_end_line {
        if u64::from(start_line) > end_line {
            return inverted_range_error(&req.id, u64::from(start_line), end_line);
        }
    }

    if has_explicit_range {
        let response = handle_streaming_range_read(
            req,
            path,
            file_byte_size,
            start_line,
            explicit_end_line,
            limit,
            captured_source,
        );
        // A ranged read streams its ordinary response. If the caller wants
        // snapshot-bound plain text, keep the full capture that tags those rows.
        if capture_source
            && raw_text::wants_hashline_text(req)
            && captured_source.is_none()
            && response.success
            && response.data["content"].is_string()
        {
            if let Ok(source) = crate::hashline::snapshot::read_source(path) {
                *captured_source = Some(CapturedRead::Source {
                    path: path.to_path_buf(),
                    source,
                });
            }
        }
        return response;
    }

    if file_byte_size > MAX_FILE_READ_BYTES {
        return Response::error(
            &req.id,
            "invalid_request",
            format!(
                "read: file is too large to load at once ({} bytes > {} bytes). Use startLine/endLine to read sections.",
                file_byte_size,
                MAX_FILE_READ_BYTES
            ),
        );
    }

    // Read raw bytes for binary detection
    let read_source = capture_source
        .then(|| crate::hashline::snapshot::read_source(path).ok())
        .flatten()
        .filter(|source| source.has_complete_bytes() && !zero_gaps::has_gaps(source.bytes()));
    let Some(source) = read_source else {
        return unranged::read(req, path, file_byte_size, limit, captured_source);
    };
    let raw_bytes = source.bytes();

    let byte_size = raw_bytes.len();

    // Binary detection
    if is_binary(raw_bytes) {
        return Response::success(
            &req.id,
            serde_json::json!({
                "binary": true,
                "complete": true,
                "byte_size": byte_size,
                "message": format!("Binary file ({} bytes), cannot display as text", byte_size),
            }),
        );
    }

    // Convert to string
    let content = match std::str::from_utf8(raw_bytes) {
        Ok(s) => s,
        Err(_) => {
            return Response::success(
                &req.id,
                serde_json::json!({
                    "binary": true,
                    "complete": true,
                    "byte_size": byte_size,
                    "message": format!("Binary file ({} bytes), not valid UTF-8", byte_size),
                }),
            );
        }
    };

    #[cfg(test)]
    let skip_render = !LEGACY_HASHLINE_READ.with(|legacy| legacy.get());
    #[cfg(not(test))]
    let skip_render = true;
    let response = render_text_read(
        req,
        content.lines().map(clip_read_line),
        unranged::count_lines(raw_bytes),
        byte_size,
        start_line,
        explicit_end_line,
        limit,
        skip_render,
    );
    *captured_source = Some(CapturedRead::Source {
        path: path.to_path_buf(),
        source,
    });
    response
}

fn clip_read_line(line: &str) -> (&str, bool) {
    if line.len() <= MAX_LINE_LENGTH {
        return (line, false);
    }
    let end = line.floor_char_boundary(MAX_LINE_LENGTH);
    let end = aft_base::text_boundary::preserve_token_boundaries(
        line.as_bytes(),
        0..end,
        MAX_LINE_LENGTH,
    )
    .end;
    (&line[..end], true)
}

fn render_text_read<'a>(
    req: &RawRequest,
    lines: impl Iterator<Item = (&'a str, bool)>,
    total_lines: u32,
    byte_size: usize,
    start_line: u32,
    explicit_end_line: Option<u64>,
    limit: u32,
    skip_render: bool,
) -> Response {
    let end_line = explicit_end_line.map(|v| v as u32).unwrap_or_else(|| {
        start_line
            .saturating_add(limit)
            .saturating_sub(1)
            .min(total_lines)
    });

    // Clamp to actual line count. `.max(start_idx)` keeps the slice below
    // from panicking; inverted windows were already refused above, so it
    // never turns a real request into an empty one.
    let start_idx = (start_line.saturating_sub(1) as usize).min(total_lines as usize);
    let end_idx = (end_line as usize).min(total_lines as usize).max(start_idx);

    if start_idx >= total_lines as usize {
        return Response::success(
            &req.id,
            serde_json::json!({
                "content": "",
                "complete": true,
                "total_lines": total_lines,
                "lines_read": 0,
                "start_line": start_line,
                "end_line": start_line,
                "truncated": false,
                "byte_size": byte_size,
            }),
        );
    }

    // Build line-numbered output with truncation
    let mut output = String::new();
    let mut output_bytes = 0usize;
    let mut lines_read = 0u32;
    let mut truncated_by_size = false;
    let mut clipped_lines = Vec::new();
    let mut read_output_tail = None;

    let line_num_width = format!("{}", end_idx).len();

    for (i, (display_text, truncated_line)) in
        lines.skip(start_idx).take(end_idx - start_idx).enumerate()
    {
        let line_num = start_idx + i + 1; // 1-based
        let display_size = line_num_width
            + 2
            + display_text.len()
            + 1
            + if truncated_line {
                "... (truncated)".len()
            } else {
                0
            };
        let display_line = if skip_render {
            String::new()
        } else if truncated_line {
            format!(
                "{:>width$}: {}... (truncated)\n",
                line_num,
                display_text,
                width = line_num_width
            )
        } else {
            format!(
                "{:>width$}: {}\n",
                line_num,
                display_text,
                width = line_num_width
            )
        };

        output_bytes += display_size;
        if output_bytes > MAX_BYTES {
            truncated_by_size = true;
            // Add truncation notice
            if !skip_render {
                read_output_tail = Some(output.len());
                output.push_str(&format!(
                    "... (output truncated at {}KB, use startLine/endLine to read sections)\n",
                    MAX_BYTES / 1024
                ));
            }
            break;
        }

        if truncated_line {
            clipped_lines.push(line_num);
        }
        output.push_str(&display_line);
        #[cfg(test)]
        LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.set(bytes.get() + display_line.len()));
        lines_read += 1;
    }

    let actual_end = start_line + lines_read - if lines_read > 0 { 1 } else { 0 };
    capture::text(&clipped_lines, truncated_by_size);
    let missing_lines = (end_idx as u32) < total_lines || truncated_by_size;
    if !skip_render {
        append_clipped_line_notice(
            &mut output,
            &mut read_output_tail,
            &clipped_lines,
            (!missing_lines).then_some(lines_read),
        );
    }
    let truncated = missing_lines || !clipped_lines.is_empty();

    Response::success(
        &req.id,
        serde_json::json!({
            "content": output,
            "complete": !truncated,
            "total_lines": total_lines,
            "lines_read": lines_read,
            "start_line": start_line,
            "end_line": actual_end,
            "truncated": truncated,
            "read_output_tail": read_output_tail,
            "byte_size": byte_size,
        }),
    )
}

fn handle_streaming_range_read(
    req: &RawRequest,
    path: &Path,
    byte_size: u64,
    start_line: u32,
    explicit_end_line: Option<u64>,
    limit: u32,
    captured_source: &mut Option<CapturedRead>,
) -> Response {
    let mut file = match crate::task_temp_reads::open_observed(path) {
        Ok(file) => file,
        Err(e) => {
            return Response::error(
                &req.id,
                "io_error",
                format!("read: failed to read file: {}", e),
            );
        }
    };

    let mut sample = [0u8; BINARY_SAMPLE_BYTES];
    let sample_len = match file.read(&mut sample) {
        Ok(len) => len,
        Err(e) => {
            return Response::error(
                &req.id,
                "io_error",
                format!("read: failed to read file: {}", e),
            );
        }
    };

    let sample = &sample[..sample_len];
    let mut sniff = zero_gaps::Check::new(sample);
    sniff.push(sample, |_| {});
    if sniff.binary(sample_len as u64 == byte_size) {
        return ranged_line::binary(req, byte_size);
    }

    if let Err(e) = file.seek(SeekFrom::Start(0)) {
        return Response::error(
            &req.id,
            "io_error",
            format!("read: failed to read file: {}", e),
        );
    }

    let requested_end_line = explicit_end_line
        .map(|v| v as u32)
        .unwrap_or_else(|| start_line.saturating_add(limit).saturating_sub(1));
    let requested_start_idx = start_line.saturating_sub(1) as usize;
    let requested_end_idx = (requested_end_line as usize).max(requested_start_idx);

    let mut selected_lines = Vec::new();
    let mut observed_lines = 0u32;
    let mut has_more_after_range = false;
    let mut reader = std::io::BufReader::new(file);
    let mut gaps = zero_gaps::Check::new(sample);
    let mut scanned_bytes = 0usize;
    let mut retained_bytes = 0usize;
    let mut scan_gap = false;
    let mut missing_lines = false;
    let scan_ceiling = MAX_FILE_READ_BYTES as usize;
    loop {
        let index = observed_lines as usize;
        if index >= requested_end_idx {
            has_more_after_range = reader.fill_buf().map_or(true, |bytes| !bytes.is_empty());
            break;
        }
        if index < requested_start_idx {
            let (consumed, finished) =
                match ranged_line::read(&mut reader, &mut gaps, scan_ceiling - scanned_bytes, None)
                {
                    Ok(result) => result,
                    Err(error) => {
                        return Response::error(
                            &req.id,
                            "io_error",
                            format!("read: failed to skip prefix: {error}"),
                        )
                    }
                };
            scanned_bytes += consumed;
            if !finished {
                scan_gap = true;
                missing_lines = true;
                break;
            }
            if consumed == 0 {
                break;
            }
            observed_lines = observed_lines.saturating_add(1);
            continue;
        }
        let allowance = scan_ceiling - scanned_bytes;
        if allowance == 0 || retained_bytes >= MAX_BYTES {
            scan_gap = true;
            missing_lines = true;
            break;
        }
        let mut bytes = Vec::new();
        let (len, finished) =
            match ranged_line::read(&mut reader, &mut gaps, allowance, Some(&mut bytes)) {
                Ok(result) => result,
                Err(error) => {
                    return Response::error(
                        &req.id,
                        "io_error",
                        format!("read: failed to read file: {error}"),
                    )
                }
            };
        if len == 0 {
            break;
        }
        scanned_bytes += len;
        let partial_line = !finished;
        if partial_line && scanned_bytes == scan_ceiling && bytes.len() < LINE_CONTEXT_BYTES {
            // Without enough bytes after the cutoff, displaying this line's
            // prefix could expose part of a password or key.
            scan_gap = true;
            missing_lines = true;
            break;
        }
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
        }
        let line = std::str::from_utf8(&bytes).expect("validated text");
        observed_lines = observed_lines.saturating_add(1);
        if index >= requested_start_idx {
            let (line, clipped) = clip_read_line(line);
            retained_bytes += line.len() + 16;
            selected_lines.push((line.to_owned(), clipped));
        }
        if partial_line {
            scan_gap = true;
            if observed_lines as usize >= requested_end_idx {
                break;
            }
            let (consumed, finished) =
                match ranged_line::read(&mut reader, &mut gaps, scan_ceiling - scanned_bytes, None)
                {
                    Ok(result) => result,
                    Err(error) => {
                        return Response::error(
                            &req.id,
                            "io_error",
                            format!("read: failed to skip line suffix: {error}"),
                        )
                    }
                };
            scanned_bytes += consumed;
            if !finished {
                missing_lines = true;
                break;
            }
        }
    }

    if gaps.binary(scanned_bytes as u64 == byte_size)
        || (!gaps.legacy_text() && gaps.has_pending_run())
    {
        return ranged_line::binary(req, byte_size);
    }
    if gaps.saw_gaps() || sniff.saw_gaps() {
        *captured_source = Some(CapturedRead::ZeroGaps);
    }
    if !gaps.valid_utf8(scanned_bytes as u64 == byte_size) {
        return Response::success(
            &req.id,
            serde_json::json!({
                "binary": true,
                "complete": true,
                "byte_size": byte_size as usize,
                "message": format!("Binary file ({} bytes), not valid UTF-8", byte_size),
            }),
        );
    }

    let exact_total_lines = (!has_more_after_range && !scan_gap).then_some(observed_lines);

    if selected_lines.is_empty() && !scan_gap && observed_lines > 0 {
        // The whole file was scanned and the window still selected nothing,
        // so the start lies past the last line. Saying so by name keeps the
        // reader from taking an empty result as "those lines are blank".
        return start_past_end_error(&req.id, u64::from(start_line), observed_lines);
    }

    if selected_lines.is_empty() {
        capture::text(&[], scan_gap);
        let mut data = serde_json::json!({
            "content": if scan_gap { format!("shown 0 of at least {observed_lines} examined lines (scan budget before requested range; {scanned_bytes} bytes scanned) · narrow: earlier startLine or smaller file") } else { String::new() },
            "complete": !scan_gap,
            "scan_bytes_examined": scanned_bytes,
            "scan_gap": scan_gap.then_some("line or response scan budget; narrow: earlier startLine, smaller range"),
            "lines_read": 0,
            "start_line": start_line,
            "end_line": if scan_gap { start_line - 1 } else { start_line },
            "truncated": scan_gap,
            "byte_size": byte_size as usize,
        });
        if let Some(total_lines) = exact_total_lines {
            data.as_object_mut()
                .expect("read response data is an object")
                .insert("total_lines".to_string(), serde_json::json!(total_lines));
        }
        return Response::success(&req.id, data);
    }

    let mut output = String::new();
    let mut output_bytes = 0usize;
    let mut lines_read = 0u32;
    let mut truncated_by_size = false;
    let mut clipped_lines = Vec::new();
    let mut read_output_tail = None;
    let line_num_width = format!("{}", requested_start_idx + selected_lines.len()).len();

    for (i, (line, clipped)) in selected_lines.iter().enumerate() {
        let line_num = requested_start_idx + i + 1;
        let display_line = if *clipped {
            format!(
                "{:>width$}: {}... (truncated)\n",
                line_num,
                line,
                width = line_num_width
            )
        } else {
            format!("{:>width$}: {}\n", line_num, line, width = line_num_width)
        };

        output_bytes += display_line.len();
        if output_bytes > MAX_BYTES {
            truncated_by_size = true;
            read_output_tail = Some(output.len());
            output.push_str(&format!(
                "... (output truncated at {}KB, use startLine/endLine to read sections)\n",
                MAX_BYTES / 1024
            ));
            break;
        }

        if *clipped {
            clipped_lines.push(line_num);
        }
        output.push_str(&display_line);
        lines_read += 1;
    }

    let actual_end = start_line - 1 + lines_read;
    capture::streamed_text(
        &clipped_lines,
        missing_lines || truncated_by_size,
        !has_requested_range(req) && has_more_after_range,
    );
    let missing_lines =
        missing_lines || truncated_by_size || (!has_requested_range(req) && has_more_after_range);
    let truncated = missing_lines || !clipped_lines.is_empty() || scan_gap;
    append_clipped_line_notice(
        &mut output,
        &mut read_output_tail,
        &clipped_lines,
        (!missing_lines).then_some(lines_read),
    );
    if scan_gap {
        read_output_tail.get_or_insert(output.len());
        if missing_lines || clipped_lines.is_empty() {
            output.push('\n');
            output.push_str(&scan_budget_note(
                lines_read as usize,
                observed_lines as usize,
                scanned_bytes,
            ));
        } else {
            output.push_str(&format!(
                "Examined at least {observed_lines} lines; {scanned_bytes} bytes scanned.\n"
            ));
        }
    }

    let mut data = serde_json::json!({
        "content": output,
        "complete": !truncated,
        "scan_bytes_examined": scanned_bytes,
        "scan_gap": scan_gap.then_some("line or response scan budget"),
        "lines_read": lines_read,
        "start_line": start_line,
        "end_line": actual_end,
        "truncated": truncated,
        "read_output_tail": read_output_tail,
        "byte_size": byte_size as usize,
    });
    if let Some(total_lines) = exact_total_lines {
        data.as_object_mut()
            .expect("read response data is an object")
            .insert("total_lines".to_string(), serde_json::json!(total_lines));
    }

    Response::success(&req.id, data)
}

/// The line a ranged read ends with when its scan or response budget stopped
/// it before the requested range ended.
pub(crate) fn scan_budget_note(shown: usize, examined: usize, scanned_bytes: usize) -> String {
    format!("shown {shown} of at least {examined} examined lines (line or response scan budget) · narrow: startLine/endLine; {scanned_bytes} bytes scanned\n")
}

fn append_clipped_line_notice(
    output: &mut String,
    tail: &mut Option<usize>,
    clipped_lines: &[usize],
    all_lines_shown: Option<u32>,
) {
    if clipped_lines.is_empty() {
        return;
    }
    tail.get_or_insert(output.len());
    output.push('\n');
    if let Some(shown) = all_lines_shown {
        output.push_str(&format!("All lines in range shown ({shown}); "));
    }
    let label = match (all_lines_shown, clipped_lines.len()) {
        (None, 1) => "Line",
        (None, _) => "Lines",
        (Some(_), 1) => "line",
        (Some(_), _) => "lines",
    };
    let numbers = clipped_lines
        .iter()
        .map(usize::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    let hint = aft_base::tool_gate::reply_hint(
        "grep",
        " Use grep in this file to find text beyond the clip.",
    );
    output.push_str(&format!(
        "{label} {numbers} clipped at 2,000 bytes.{hint}\n"
    ));
}

/// Handle directory listing.
fn handle_directory(req: &RawRequest, path: &Path) -> Response {
    let read_dir = match fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => {
            return Response::error(
                &req.id,
                "io_error",
                format!("read: failed to read directory: {}", e),
            );
        }
    };
    let read_deny = crate::context::confinement::read_deny::current();
    handle_directory_entries(
        req,
        read_dir
            .filter(|entry| {
                // Leave an entry the access policy denies out before anything
                // counts it. A link is judged by where it leads.
                let (Some(deny), Ok(entry)) = (&read_deny, entry) else {
                    return true;
                };
                let path = entry.path();
                let is_link = entry.file_type().is_ok_and(|kind| kind.is_symlink());
                !(deny.leaves_out(&path) || is_link && deny.leaves_out_target(&path))
            })
            .map(|entry| {
                entry.map(|entry| {
                    (entry.path(), entry.file_name(), move || {
                        entry.file_type().map(|ty| ty.is_dir())
                    })
                })
            }),
    )
}

fn handle_directory_entries<F: FnOnce() -> std::io::Result<bool>>(
    req: &RawRequest,
    read_dir: impl Iterator<Item = std::io::Result<(PathBuf, std::ffi::OsString, F)>>,
) -> Response {
    // When Bash translates an `ls` call into a read, carry over its hidden-file
    // setting. Direct read calls omit this server-owned field and show all entries.
    let include_hidden = req
        .params
        .get("include_hidden")
        .and_then(|value| value.as_bool())
        .unwrap_or(true);
    let mut entries: Vec<String> = Vec::new();

    let mut examined = 0;
    let mut enumeration_cut = false;
    let mut enumeration_errors = 0;
    let mut type_errors = 0;
    let mut first_error = None;
    for entry_result in read_dir.take(MAX_DIRECTORY_SCAN + 1) {
        examined += 1;
        if examined > MAX_DIRECTORY_SCAN {
            enumeration_cut = true;
            break;
        }
        let (path, name, is_dir) = match entry_result {
            Ok(e) => e,
            Err(error) => {
                enumeration_errors += 1;
                first_error.get_or_insert(error);
                continue;
            }
        };
        if crate::watcher_backend::flush::is_marker_path(&path) {
            continue;
        }

        let name = name.to_string_lossy().into_owned();
        if !include_hidden && name.starts_with('.') {
            continue;
        }
        let is_dir = is_dir().unwrap_or_else(|error| {
            type_errors += 1;
            first_error.get_or_insert(error);
            false
        });

        if is_dir {
            entries.push(format!("{}/", name));
        } else {
            entries.push(name);
        }
    }

    entries.sort();

    // Hosts normalize ranges to snake_case; accept the public aliases too for
    // direct protocol callers. Positions address the sorted, bounded listing.
    let number = |key: &str| {
        req.params.get(key).and_then(|value| {
            value
                .as_u64()
                .or_else(|| value.as_str()?.parse::<u64>().ok())
        })
    };
    let start = number("start_line")
        .or_else(|| number("startLine"))
        .or_else(|| number("offset"))
        .unwrap_or(1)
        .max(1);
    let requested_limit = number("limit")
        .filter(|value| *value > 0)
        .unwrap_or(MAX_DIRECTORY_ENTRIES as u64);
    let limit = requested_limit.min(MAX_DIRECTORY_ENTRIES as u64) as usize;
    let end = number("end_line").or_else(|| number("endLine"));
    let count = end
        .map(|end| {
            end.saturating_sub(start.saturating_sub(1))
                .min(MAX_DIRECTORY_ENTRIES as u64) as usize
        })
        .unwrap_or(limit);
    let total = entries.len();
    let skip = start.saturating_sub(1).min(total as u64) as usize;
    entries = entries.into_iter().skip(skip).take(count).collect();
    let shown = entries.len();
    capture::directory(req, start, end, count, total - skip, enumeration_cut);
    let enumeration_incomplete = enumeration_cut || enumeration_errors > 0;
    let truncated = enumeration_incomplete || type_errors > 0 || shown < total;
    let envelope =
        crate::list_surfaces::read::build_directory_envelope(shown, total, enumeration_incomplete);
    let offset_note = (start > total as u64 && !enumeration_incomplete && start > 1)
        .then(|| format!("offset past end: offset {start} exceeds {total} entries"));
    // Put the offset-past-end note before the trailer so the final line keeps its standard format.
    let mut trailer_text = offset_note.clone().unwrap_or_default();
    if let Some(envelope) = &envelope {
        let trailer = crate::ndjson_text::build_ndjson_text(
            "",
            &serde_json::json!({"entries_list_envelope": envelope}),
            Some("payload.entries"),
            false,
        );
        if !trailer_text.is_empty() {
            trailer_text.push('\n');
        }
        trailer_text.push_str(&trailer);
    }
    if !trailer_text.is_empty() {
        entries.push(format!("\n{trailer_text}"));
    }
    let mut data = serde_json::json!({
        "entries": entries,
        "complete": !truncated,
        "truncated": truncated,
        "total_entries": total,
        "entries_shown": shown,
        "total_entries_exact": !enumeration_incomplete,
        "entries_examined": examined,
        "enumeration_gap": enumeration_cut.then_some("directory entry budget; narrow: subdirectory"),
    });
    if let Some(error) = first_error {
        data["enumeration_gap"] = format!("read: failed to read directory: {error}").into();
        data["enumeration_errors"] = enumeration_errors.into();
        data["type_errors"] = type_errors.into();
    }
    if let Some(note) = offset_note {
        data["offset_note"] = note.into();
    }
    if let Some(envelope) = envelope {
        data["entries_list_envelope"] = serde_json::to_value(envelope).expect("directory envelope");
    }
    Response::success(&req.id, data)
}

#[cfg(test)]
mod tests {
    #[test]
    fn edit_review_gpt_9_directory_listing_discloses_item_and_type_errors() {
        use std::io;

        let req =
            serde_json::from_value(serde_json::json!({"id":"gaps", "command":"read"})).unwrap();
        let failed_type = || Err(io::Error::other("type lookup failed"));
        let directory = || Ok(true);
        for item_gap in [false, true] {
            let mut items: Vec<io::Result<(_, _, fn() -> io::Result<bool>)>> = vec![
                Ok(("/healthy".into(), "healthy".into(), directory)),
                Ok(("/unknown".into(), "unknown".into(), failed_type)),
            ];
            if item_gap {
                items.push(Err(io::Error::other("enumeration failed")));
            }
            let response = super::handle_directory_entries(&req, items.into_iter());
            assert!(response.success, "{response:?}");
            assert_eq!(response.data["complete"], false);
            assert_eq!(response.data["truncated"], true);
            assert_eq!(response.data["total_entries_exact"], !item_gap);
            assert_eq!(response.data["type_errors"], 1);
            assert_eq!(response.data["enumeration_errors"], usize::from(item_gap));
            assert_eq!(response.data["entries"][0], "healthy/");
            assert_eq!(response.data["entries"][1], "unknown");
        }
    }

    #[test]
    fn bash_flush_markers_are_not_directory_entries() {
        let root = tempfile::tempdir().unwrap();
        for name in [".aft-flush-123-1", ".aft-flush-not-private", "visible.rs"] {
            std::fs::write(root.path().join(name), "").unwrap();
        }
        std::fs::create_dir(root.path().join(".aft-flush-123-2")).unwrap();
        std::fs::create_dir(root.path().join(".aft-cookie-123-nonce")).unwrap();
        let request = serde_json::from_value(
            serde_json::json!({"id":"flush-list", "command":"read", "params":{}}),
        )
        .unwrap();
        let result = super::handle_directory(&request, root.path());
        assert_eq!(
            result.data["entries"],
            serde_json::json!([".aft-flush-not-private", "visible.rs"])
        );
    }
    use super::image_encode::{encode_gif, encode_png, encode_webp_lossless};
    use super::*;
    use std::path::{Path, PathBuf};

    use image::{DynamicImage, ImageBuffer, Rgba};
    use serde_json::{json, Value};

    use crate::config::Config;
    use crate::context::default_language_provider_factory;

    #[test]
    fn token_boundaries_are_preserved_by_all_read_line_previews() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("text.txt");
        let req = serde_json::from_value(json!({"id":"read", "command":"read"})).unwrap();
        let token = "Az-012345_6789+/=BCDef";
        let prefix = " ".repeat(super::MAX_LINE_LENGTH - 10);
        // Put the key over both the display cutoff and the streaming chunk edge.
        let text = format!(
            "{}\n{prefix}{token}\nlast\n",
            "a".repeat(64 * 1024 - super::MAX_LINE_LENGTH - 1)
        );
        std::fs::write(&path, &text).unwrap();
        let legacy = super::render_text_read(
            &req,
            text.lines().map(super::clip_read_line),
            3,
            text.len(),
            1,
            None,
            2000,
            false,
        );
        let ranged = super::handle_streaming_range_read(
            &req,
            &path,
            text.len() as u64,
            2,
            Some(3),
            2,
            &mut None,
        );
        let registered = super::registered::read(&req, text.as_bytes()).unwrap();
        let streamed = super::unranged::read(&req, &path, text.len() as u64, 2000, &mut None);
        for reply in [legacy, ranged, registered, streamed] {
            let shown = reply.data["content"].as_str().unwrap();
            assert!(shown.contains(&format!("2: {prefix}... (truncated)\n")));
            assert!(shown.contains("3: last"));
            for piece in token.as_bytes().windows(8) {
                assert!(!shown.as_bytes().windows(8).any(|bytes| bytes == piece));
            }
        }
    }

    #[test]
    fn edit_review_opus_7_unranged_read_retains_only_the_rendered_window() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("many-lines.txt");
        let line = "🦀".repeat(250) + "\r\n";
        let content = line.repeat(10_000);
        std::fs::write(&file, &content).unwrap();
        let req = serde_json::from_value(serde_json::json!({"id":"retention", "command":"read"}))
            .unwrap();
        super::UNRANGED_READ_RETENTION.with(|retention| retention.set((0, 0)));
        let response =
            super::handle_text_or_binary_read(&req, &file, content.len() as u64, false, &mut None);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["total_lines"], 10_000);
        assert_eq!(response.data["lines_read"], 50);
        assert_eq!(response.data["truncated"], true);
        let (lines, bytes) = super::UNRANGED_READ_RETENTION.with(|retention| retention.get());
        assert!((50..=56).contains(&lines), "retained {lines} lines");
        assert!(
            (50_000..=100_000).contains(&bytes),
            "retained {bytes} bytes"
        );
    }

    #[test]
    fn github_read_size_cut_or_fetch_gap_is_never_reported_complete() {
        let request = RawRequest {
            id: "github-cut".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params: json!({ "file": "issue://7" }),
        };
        let completion = |content: &str, page_cut_by_size, document_gap| GithubReadCompletion {
            content: content.to_string(),
            total_lines: 2,
            freshness: crate::github_read::GithubReadFreshness::Fetched,
            attachments: Vec::new(),
            document: None,
            diff_page: None,
            page_cut_by_size,
            notice_lines: 0,
            document_gap,
        };

        let cut = github_read_response(&request, completion(
            "line one\n... (output truncated at 50KB, use startLine/endLine to read sections)\n",
            true,
            false,
        ), 1, None);
        assert_eq!(cut.data["complete"], false);
        assert_eq!(cut.data["truncated"], true);
        assert_eq!(cut.data["lines_read"], 1);
        assert_eq!(cut.data["end_line"], 1);

        let gap = github_read_response(
            &request,
            completion("line one\nline two\n", false, true),
            1,
            None,
        );
        assert_eq!(gap.data["complete"], false);
        assert_eq!(gap.data["lines_read"], 2);

        let whole = github_read_response(
            &request,
            completion("line one\nline two\n", false, false),
            1,
            None,
        );
        assert_eq!(whole.data["complete"], true);
    }

    #[test]
    fn github_read_page_past_the_end_is_refused_not_reported_complete() {
        let request = RawRequest {
            id: "github-past-end".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params: json!({ "file": "issue://7", "start_line": 3 }),
        };
        let canonical = "line one\nline two\n";
        let completion = |start_line| GithubReadCompletion {
            content: crate::github_read::apply_selector(
                canonical,
                crate::github_read::GithubReadSelector::LineRange {
                    start_line,
                    end_line: None,
                    limit: 2000,
                },
            ),
            total_lines: 2,
            freshness: crate::github_read::GithubReadFreshness::Fetched,
            attachments: Vec::new(),
            document: None,
            diff_page: None,
            page_cut_by_size: false,
            notice_lines: 0,
            document_gap: false,
        };

        let response = github_read_response(&request, completion(3), 3, None);
        assert!(!response.success, "{:?}", response.data);
        assert_eq!(response.data["code"], "invalid_range");
        let message = response.data["message"].as_str().unwrap();
        assert!(message.contains("(2 lines)"), "{message}");

        // The last line itself is still an ordinary page.
        let response = github_read_response(&request, completion(2), 2, None);
        assert!(response.success);
        assert_eq!(response.data["content"], "line two\n");
        assert_eq!(response.data["end_line"], 2);
    }

    #[test]
    fn github_read_response_preserves_engine_text_and_attachment_metadata() {
        let _decoder_guard = image_decoder_test_guard();
        let request = RawRequest {
            id: "github-response".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params: json!({ "file": "issue://7" }),
        };
        let response = github_read_response(
            &request,
            GithubReadCompletion {
                content: "canonical text\n".to_string(),
                total_lines: 1,
                freshness: crate::github_read::GithubReadFreshness::Fetched,
                attachments: vec![crate::github_read::GithubImageAttachment {
                    source_url: "https://github.com/user-attachments/files/7/image.png".to_string(),
                    mime: "image/png".to_string(),
                    bytes: vec![137, 80, 78, 71, 13, 10, 26, 10],
                }],
                document: None,
                diff_page: None,
                page_cut_by_size: false,
                notice_lines: 0,
                document_gap: false,
            },
            1,
            None,
        );

        assert!(response.success);
        assert_eq!(response.data["content"], "canonical text\n");
        let attachment = first_attachment(&response.data);
        assert_eq!(
            attachment["source_url"],
            "https://github.com/user-attachments/files/7/image.png"
        );
        assert_eq!(attachment["mime"], "image/png");
        assert_eq!(attachment["bytes"], 8);
        assert_eq!(
            decoded_attachment_bytes(attachment),
            vec![137, 80, 78, 71, 13, 10, 26, 10]
        );
    }

    #[test]
    fn github_image_result_budget_attaches_prefix_and_lists_omitted_links() {
        let _decoder_guard = image_decoder_test_guard();
        let request = RawRequest {
            id: "github-budget".into(),
            command: "read".into(),
            lsp_hints: None,
            session_id: None,
            params: json!({"file":"issue://7"}),
        };
        let mut state = 0x12345678u32;
        let image = image::ImageBuffer::<image::Rgba<u16>, Vec<u16>>::from_fn(256, 256, |_, _| {
            let mut channel = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u16
            };
            image::Rgba([channel(), channel(), channel(), channel()])
        });
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::ImageRgba16(image)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let images: Vec<_> = (0..8)
            .map(|index| crate::github_read::GithubImageAttachment {
                source_url: format!("https://github.com/user-attachments/files/{index}/image.png"),
                mime: "image/png".into(),
                bytes: encoded.get_ref().clone(),
            })
            .collect();
        let completion = || GithubReadCompletion {
            content: "canonical text\n".into(),
            total_lines: 1,
            freshness: crate::github_read::GithubReadFreshness::Fetched,
            attachments: images.clone(),
            document: None,
            diff_page: None,
            page_cut_by_size: false,
            notice_lines: 0,
            document_gap: false,
        };
        let legacy = github_read_response(&request, completion(), 1, None);
        assert!(legacy.success);
        assert_eq!(legacy.data["attachments"].as_array().unwrap().len(), 8);
        assert_eq!(legacy.data["content"], "canonical text\n");
        let _budget = aft_net::secret::call_context::enter(true);
        let bounded = github_read_response(&request, completion(), 1, None);
        assert!(bounded.success, "{:?}", bounded.data);
        let attached = bounded.data["attachments"].as_array().unwrap();
        assert_eq!(attached.len(), 2);
        for (index, attachment) in attached.iter().enumerate() {
            assert_eq!(attachment["source_url"], images[index].source_url);
            assert_eq!(attachment["width"], 256);
            assert_eq!(attachment["height"], 256);
            assert_eq!(attachment["encoding"], "png");
            assert_eq!(
                decoded_attachment_bytes(attachment.as_object().unwrap()),
                images[index].bytes
            );
        }
        let expected_links = images[2..]
            .iter()
            .map(|image| image.source_url.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            bounded.data["content"],
            format!("canonical text\n\n\n6 more images not attached: {expected_links}")
        );
        assert_eq!(
            bounded.data["complete"], true,
            "image omission does not truncate page text"
        );
        let image_bytes: usize = attached
            .iter()
            .map(|image| image["data"].as_str().unwrap().len())
            .sum();
        assert!(image_bytes * 2 + 64 * 1024 < crate::response_finalize::MAX_RESULT_BYTES);
    }

    #[test]
    fn github_image_budget_refuses_when_page_text_itself_cannot_fit() {
        let request = RawRequest {
            id: "github-text-budget".into(),
            command: "read".into(),
            lsp_hints: None,
            session_id: None,
            params: json!({"file":"issue://7"}),
        };
        let completion = || GithubReadCompletion {
            content: "x".repeat(1024 * 1024),
            total_lines: 1,
            freshness: crate::github_read::GithubReadFreshness::Fetched,
            attachments: Vec::new(),
            document: None,
            diff_page: None,
            page_cut_by_size: false,
            notice_lines: 0,
            document_gap: false,
        };
        assert!(github_read_response(&request, completion(), 1, None).success);
        let _budget = aft_net::secret::call_context::enter(true);
        let response = github_read_response(&request, completion(), 1, None);
        assert!(!response.success);
        assert_eq!(response.data["code"], "response_too_large");
        assert!(response.data["message"]
            .as_str()
            .unwrap()
            .ends_with("; read a page with fewer or smaller images"));
    }

    #[test]
    fn github_image_fitting_keeps_the_reserved_return_window() {
        let request = RawRequest {
            id: "github-return-window".into(),
            command: "read".into(),
            lsp_hints: None,
            session_id: None,
            params: json!({"file":"issue://7"}),
        };
        let completion = GithubReadCompletion {
            content: "page".into(),
            total_lines: 1,
            freshness: crate::github_read::GithubReadFreshness::Fetched,
            attachments: vec![crate::github_read::GithubImageAttachment {
                source_url: "https://github.com/user-attachments/files/7/image.png".into(),
                mime: "image/png".into(),
                bytes: encode_png(&rgba_image(8, 8, false)).unwrap(),
            }],
            document: None,
            diff_page: None,
            page_cut_by_size: false,
            notice_lines: 0,
            document_gap: false,
        };
        let _budget = aft_net::secret::call_context::enter(true);
        let _io = crate::bounded_io::enter(Some(crate::bounded_io::Budget::after(
            Duration::from_millis(1),
        )));
        let response = github_read_response(&request, completion, 1, None);
        assert!(response.success);
        assert!(response.data["attachments"].as_array().unwrap().is_empty());
        assert_eq!(
            response.data["content"],
            "page\n\n1 image not attached: https://github.com/user-attachments/files/7/image.png"
        );
    }

    #[test]
    fn test_is_binary_detects_null_bytes() {
        assert!(is_binary(&[0x48, 0x65, 0x6c, 0x00, 0x6f]));
        assert!(!is_binary(b"Hello, world!"));
        assert!(!is_binary(b""));
    }

    #[test]
    fn test_is_binary_checks_first_8kb() {
        let mut data = vec![0x41u8; 16384]; // 16KB of 'A'
        data[10000] = 0; // null byte after 8KB boundary
        assert!(!is_binary(&data)); // should not detect — null is past 8KB

        data[100] = 0; // null byte within 8KB
        assert!(is_binary(&data));
    }

    fn ctx_for(root: &Path) -> AppContext {
        let config = Config {
            project_root: Some(root.to_path_buf()),
            ..Default::default()
        };
        crate::test_context(default_language_provider_factory(), config)
    }

    fn request(file: &Path, extra: Value) -> RawRequest {
        let mut params = extra.as_object().cloned().unwrap_or_default();
        params.insert(
            "file".to_string(),
            Value::String(file.to_string_lossy().to_string()),
        );
        RawRequest {
            id: "test".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params: Value::Object(params),
        }
    }

    fn read_response(root: &Path, file: &Path, extra: Value) -> Response {
        let ctx = ctx_for(root);
        handle_read(&request(file, extra), &ctx)
    }

    fn first_attachment(data: &Value) -> &serde_json::Map<String, Value> {
        data["attachments"]
            .as_array()
            .and_then(|attachments| attachments.first())
            .and_then(Value::as_object)
            .unwrap_or_else(|| panic!("first attachment object: {data}"))
    }

    /// Image decoding admits at most `MAX_IMAGE_DECODERS` process-wide. Tests
    /// that decode images run serially so a parallel test holding the slots
    /// cannot turn an expected attachment into a capacity omission.
    pub(super) fn image_decoder_test_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait_for_image_decoder_queue(count: usize) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let queued = IMAGE_DECODERS.state.lock().waiters.len();
            if queued == count {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} waiters, got {queued}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn repeat_read_image_rewrite_with_same_summary_restarts_guidance_count() {
        use crate::run_tool_call::RepeatObservation;

        let _decoder_guard = image_decoder_test_guard();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("image.png");
        let ctx = ctx_for(dir.path());
        let req = request(&file, serde_json::json!({}));
        let args = serde_json::json!({ "path": file });
        let start = Instant::now();
        let write_image = |channels| {
            image::RgbImage::from_pixel(1, 1, image::Rgb(channels))
                .save(&file)
                .unwrap();
        };
        let read = || {
            let response = handle_read(&req, &ctx);
            assert!(response.success, "{response:?}");
            assert_eq!(response.data["attachments"][0]["mime"], "image/png");
            crate::run_tool_call::finish_tool_call_response(
                "read",
                &Default::default(),
                response,
                false,
                None,
                None,
            )
        };
        let observe = |result: &mut crate::run_tool_call::ToolCallResult, seconds| {
            RepeatObservation::for_agent_call("image-repeat", "read", &args, false, true, true)
                .unwrap()
                .observe_at(
                    &ctx,
                    &mut result.response,
                    &mut result.text,
                    start + Duration::from_secs(seconds),
                );
        };

        write_image([1, 2, 3]);
        let mut first = read();
        observe(&mut first, 0);
        let mut second = read();
        observe(&mut second, 20);
        assert_eq!(first.text, second.text);

        write_image([4, 5, 6]);
        let mut rewritten = read();
        assert_ne!(
            first.response.data["attachments"][0]["data"],
            rewritten.response.data["attachments"][0]["data"],
            "the read must return the new PNG payload",
        );
        assert_eq!(
            first.text, rewritten.text,
            "the image summary did not change"
        );
        observe(&mut rewritten, 40);
        assert_eq!(
            first.text, rewritten.text,
            "new pixels must not trigger guidance"
        );

        let mut repeated = read();
        observe(&mut repeated, 60);
        assert_eq!(rewritten.text, repeated.text);
        let mut unchanged = read();
        observe(&mut unchanged, 80);
        assert!(
            unchanged
                .text
                .contains("This call has returned the same output"),
            "{}",
            unchanged.text
        );
    }

    #[test]
    fn image_decoder_reads_beyond_capacity_wait_and_all_attach() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let png = encode_png(&rgba_image(160, 144, true)).unwrap();
        let paths = std::array::from_fn::<_, { MAX_IMAGE_DECODERS + 2 }, _>(|i| {
            write_fixture(root, &format!("{i}.png"), &png)
        });

        std::thread::scope(|scope| {
            let (entered, decoding) = crossbeam_channel::unbounded();
            let (release, hold) = crossbeam_channel::bounded::<()>(0);
            let (done, responses) = crossbeam_channel::unbounded();
            for path in &paths[..MAX_IMAGE_DECODERS] {
                let (entered, hold, done) = (entered.clone(), hold.clone(), done.clone());
                scope.spawn(move || {
                    HOLD_IMAGE_DECODER.set(Some((entered, hold)));
                    let _body = aft_net::secret::call_context::enter(true);
                    let _ = done.send(read_response(root, path, json!({})));
                });
            }
            for _ in 0..MAX_IMAGE_DECODERS {
                decoding.recv_timeout(Duration::from_secs(30)).unwrap();
            }
            for path in &paths[MAX_IMAGE_DECODERS..] {
                let done = done.clone();
                scope.spawn(move || {
                    let _body = aft_net::secret::call_context::enter(true);
                    let _ = done.send(read_response(root, path, json!({})));
                });
            }
            // Wait for both later reads to queue before freeing the decoders.
            wait_for_image_decoder_queue(2);
            if let Ok(response) = responses.try_recv() {
                panic!(
                    "a saturated image read returned before a decoder was released: {}",
                    response.data
                );
            }
            drop(release);
            for _ in &paths {
                let response = responses.recv_timeout(Duration::from_secs(30)).unwrap();
                assert!(response.success, "{}", response.data);
                assert_eq!(
                    decoded_attachment_bytes(first_attachment(&response.data)),
                    png
                );
            }
        });
    }

    #[test]
    fn image_decoder_saturation_refuses_after_wait_limit() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let png = encode_png(&rgba_image(32, 16, false)).unwrap();
        let path = &write_fixture(root, "image.png", &png);
        let slots: [_; MAX_IMAGE_DECODERS] =
            std::array::from_fn(|_| IMAGE_DECODERS.acquire(None).unwrap());

        let (response, elapsed) = std::thread::scope(|scope| {
            let (done, responses) = crossbeam_channel::bounded(1);
            scope.spawn(move || {
                let start = Instant::now();
                let response = read_response(root, path, json!({}));
                let _ = done.send((response, start.elapsed()));
            });
            let result = responses.recv_timeout(Duration::from_secs(60));
            // Release the slots before joining so a read still waiting for capacity can finish.
            drop(slots);
            result.expect("saturated image read did not return within 60s")
        });
        assert!(
            elapsed >= Duration::from_secs(10),
            "capacity refusal after {elapsed:?}, before the 10s wait limit"
        );
        assert!(response.success);
        assert_eq!(response.data["attachments"], json!([]));
        assert_eq!(
            response.data["content"],
            "Attachment omitted: image decoder capacity reached (4/4 active); retry after existing image reads finish"
        );
        assert!(IMAGE_DECODERS.state.lock().waiters.is_empty());
    }

    #[test]
    fn image_decoder_cancelled_waiter_leaves_remaining_reads_in_fifo_order() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let png = encode_png(&rgba_image(32, 16, false)).unwrap();
        let path = &write_fixture(root, "image.png", &png);
        let first_slot = IMAGE_DECODERS.acquire(None).unwrap();
        let _other_slots: [_; MAX_IMAGE_DECODERS - 1] =
            std::array::from_fn(|_| IMAGE_DECODERS.acquire(None).unwrap());
        let cancellation = crate::executor::JobCancellation::new();

        std::thread::scope(|scope| {
            let (done, responses) = crossbeam_channel::unbounded();
            let (first_entered, first_decoding) = crossbeam_channel::bounded(1);
            let (second_entered, second_decoding) = crossbeam_channel::bounded(1);
            let (first_release, first_hold) = crossbeam_channel::bounded::<()>(0);
            let (second_release, second_hold) = crossbeam_channel::bounded::<()>(0);
            let timeout = Duration::from_secs(5);

            for (i, hold) in [
                None,
                Some((first_entered, first_hold)),
                Some((second_entered, second_hold)),
            ]
            .into_iter()
            .enumerate()
            {
                let token = (i == 0).then(|| cancellation.clone());
                let done = done.clone();
                scope.spawn(move || {
                    let _cancellation = token.map(crate::executor::install_job_cancellation);
                    HOLD_IMAGE_DECODER.set(hold);
                    let _ = done.send((i, read_response(root, path, json!({}))));
                });
                wait_for_image_decoder_queue(i + 1);
            }

            cancellation.request_cancel();
            let (i, response) = responses.recv_timeout(timeout).unwrap();
            assert_eq!(i, 0);
            assert!(!response.success);
            assert_eq!(response.data["code"], "request_cancelled");
            assert_eq!(IMAGE_DECODERS.state.lock().waiters.len(), 2);

            // Free only one slot so the order in which decoders start is the admission order.
            drop(first_slot);
            first_decoding.recv_timeout(timeout).unwrap();
            assert!(matches!(
                second_decoding.try_recv(),
                Err(crossbeam_channel::TryRecvError::Empty)
            ));
            drop(first_release);
            second_decoding.recv_timeout(timeout).unwrap();
            drop(second_release);

            for _ in 0..2 {
                let (_, response) = responses.recv_timeout(timeout).unwrap();
                assert_eq!(
                    decoded_attachment_bytes(first_attachment(&response.data)),
                    png
                );
            }
            assert!(IMAGE_DECODERS.state.lock().waiters.is_empty());
        });
    }

    fn noisy_fit_fixture(transparent: bool) -> Vec<u8> {
        let mut state = 0x12345678u32;
        let image = image::RgbaImage::from_fn(1024, 1024, |_, _| {
            let mut channel = || {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            };
            image::Rgba([
                channel(),
                channel(),
                channel(),
                if transparent { channel() % 255 } else { 255 },
            ])
        });
        let mut bytes = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn tool_result_noisy_image_already_at_1024_shrinks_to_fit() {
        let _decoder_guard = image_decoder_test_guard();
        let bytes = noisy_fit_fixture(false);
        assert!(base64_len(bytes.len()).unwrap() > image_base64_budget());
        let legacy = process_image_with_budget_timeout(
            bytes.clone(),
            ImageKind::Png,
            None,
            Some(Instant::now() + IMAGE_PROCESS_TIMEOUT),
        )
        .unwrap();
        assert_eq!(legacy.bytes, bytes);
        assert_eq!(legacy.width, 1024);
        assert!(!legacy.resized);
        let _budget = aft_net::secret::call_context::enter(true);
        let image = process_image_with_timeout(bytes, ImageKind::Png).unwrap();
        assert!(image.width < 1024 && image.width >= MIN_FITTED_IMAGE_DIMENSION);
        assert_eq!(image.height, image.width);
        assert!(image.resized);
        assert_eq!(image.mime, "image/jpeg");
        assert_eq!(
            image::guess_format(&image.bytes).unwrap(),
            image::ImageFormat::Jpeg
        );
        assert_eq!(
            image::load_from_memory(&image.bytes).unwrap().dimensions(),
            (image.width, image.height)
        );
        assert!(base64_len(image.bytes.len()).unwrap() <= image_base64_budget());
        let response = image_attachment_response("fitted", image);
        assert!(response.success);
        assert_eq!(first_attachment(&response.data)["encoding"], "jpeg");
    }

    #[test]
    fn tool_result_transparent_image_is_never_lossy_encoded() {
        let _decoder_guard = image_decoder_test_guard();
        let image = process_image_with_budget_timeout(
            noisy_fit_fixture(true),
            ImageKind::Png,
            Some(512 * 1024),
            Some(Instant::now() + IMAGE_PROCESS_TIMEOUT),
        )
        .unwrap();
        assert_eq!(image.mime, "image/png");
        assert!(image.resized);
        assert!(image.width < 1024);
        let decoded = image::load_from_memory(&image.bytes).unwrap();
        assert_eq!(decoded.dimensions(), (image.width, image.height));
        assert!(decoded.color().has_alpha());
        assert!(decoded.to_rgba8().pixels().any(|pixel| pixel.0[3] < 255));
        assert!(base64_len(image.bytes.len()).unwrap() <= 512 * 1024);
        let almost_opaque = DynamicImage::ImageRgba16(image::ImageBuffer::from_pixel(
            1,
            1,
            image::Rgba([0, 0, 0, 65534]),
        ));
        assert!(
            !image_is_opaque(&almost_opaque),
            "16-bit alpha must not be rounded to opaque"
        );
    }

    #[test]
    fn tool_result_image_floor_that_still_exceeds_budget_refuses() {
        let _decoder_guard = image_decoder_test_guard();
        // A private one-byte budget makes the otherwise unreachable floor refusal
        // testable without changing the provider's real three-MiB contract.
        let image = process_image_with_budget_timeout(
            noisy_fit_fixture(true),
            ImageKind::Png,
            Some(1),
            Some(Instant::now() + IMAGE_PROCESS_TIMEOUT),
        )
        .unwrap();
        assert_eq!(image.width.max(image.height), 256);
        assert_eq!(image.mime, "image/png");
        let response = image_attachment_response_with_budget("floor", image, Some(1));
        assert!(!response.success);
        assert_eq!(response.data["code"], "response_too_large");
        let text = response.data["message"].as_str().unwrap();
        assert!(text.starts_with("reply too large to send ("));
        assert!(text.ends_with(" MiB, limit 3 MiB); read a smaller image"));
    }

    fn decoded_attachment_bytes(attachment: &serde_json::Map<String, Value>) -> Vec<u8> {
        BASE64
            .decode(attachment["data"].as_str().expect("attachment data"))
            .expect("valid base64 attachment")
    }

    fn rgba_image(width: u32, height: u32, noisy: bool) -> DynamicImage {
        let mut state = 0x1234_5678u32;
        let image = ImageBuffer::from_fn(width, height, |x, y| {
            if noisy {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let r = (state >> 24) as u8;
                let g = (state >> 16) as u8;
                let b = (state >> 8) as u8;
                Rgba([r, g, b, 255])
            } else {
                Rgba([(x % 251) as u8, (y % 251) as u8, ((x + y) % 251) as u8, 255])
            }
        });
        DynamicImage::ImageRgba8(image)
    }

    fn jpeg_with_orientation(image: &DynamicImage, orientation: u16) -> Vec<u8> {
        let jpeg = encode_jpeg(image).unwrap();
        // One TIFF orientation entry in an APP1 segment exercises the decoder's
        // real EXIF handling without depending on an external fixture file.
        let mut exif = Vec::new();
        exif.extend_from_slice(b"Exif\0\0");
        exif.extend_from_slice(b"II");
        exif.extend_from_slice(&42u16.to_le_bytes());
        exif.extend_from_slice(&8u32.to_le_bytes());
        exif.extend_from_slice(&1u16.to_le_bytes());
        exif.extend_from_slice(&0x0112u16.to_le_bytes());
        exif.extend_from_slice(&3u16.to_le_bytes());
        exif.extend_from_slice(&1u32.to_le_bytes());
        exif.extend_from_slice(&orientation.to_le_bytes());
        exif.extend_from_slice(&0u16.to_le_bytes());
        exif.extend_from_slice(&0u32.to_le_bytes());

        let app1_len = u16::try_from(exif.len() + 2).unwrap();
        let mut bytes = Vec::with_capacity(jpeg.len() + exif.len() + 4);
        bytes.extend_from_slice(&jpeg[..2]);
        bytes.extend_from_slice(&[0xff, 0xe1]);
        bytes.extend_from_slice(&app1_len.to_be_bytes());
        bytes.extend_from_slice(&exif);
        bytes.extend_from_slice(&jpeg[2..]);
        bytes
    }

    fn write_fixture(root: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(name);
        fs::write(&path, bytes).expect("write fixture");
        path
    }

    #[test]
    fn media_sniff_supports_images_and_passthrough_for_small_files() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let small = rgba_image(32, 16, false);
        let fixtures = [
            (
                "small.png",
                ImageKind::Png.mime(),
                encode_png(&small).unwrap(),
            ),
            (
                "small.jpg",
                ImageKind::Jpeg.mime(),
                encode_jpeg(&small).unwrap(),
            ),
            (
                "small.gif",
                ImageKind::Gif.mime(),
                encode_gif(&small).unwrap(),
            ),
            (
                "small.webp",
                ImageKind::WebP.mime(),
                encode_webp_lossless(&small).unwrap(),
            ),
        ];

        for (name, mime, bytes) in fixtures {
            let path = write_fixture(temp.path(), name, &bytes);
            let response = read_response(temp.path(), &path, json!({}));
            assert!(response.success, "{name} should read successfully");
            let attachment = first_attachment(&response.data);
            assert_eq!(attachment["kind"], "image");
            assert_eq!(attachment["mime"], mime);
            assert_eq!(attachment["width"], 32);
            assert_eq!(attachment["height"], 16);
            assert_eq!(attachment["resized"], false);
            assert_eq!(attachment["animation"], "none");
            assert_eq!(attachment["orientation_applied"], false);
            assert_eq!(attachment["bytes"], bytes.len());
            assert!(attachment.get("source_width").is_none());
            assert!(attachment.get("source_height").is_none());
            assert_eq!(decoded_attachment_bytes(attachment), bytes);
            let expected = format!(
                "Read image attachment ({mime}, 32×16, {}).",
                attachment_size_note(bytes.len())
            );
            assert_eq!(response.data["content"].as_str(), Some(expected.as_str()));
        }
    }

    #[test]
    fn media_sniff_happens_before_explicit_range_and_resizes_large_images() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let large = rgba_image(2048, 512, false);
        let bytes = encode_png(&large).unwrap();
        let path = write_fixture(temp.path(), "large.png", &bytes);

        let response = read_response(temp.path(), &path, json!({ "start_line": 1 }));

        assert!(response.success);
        let attachment = first_attachment(&response.data);
        assert_eq!(attachment["kind"], "image");
        assert_eq!(attachment["mime"], ImageKind::Png.mime());
        assert_eq!(attachment["width"], 1024);
        assert_eq!(attachment["height"], 256);
        assert_eq!(attachment["resized"], true);
        assert_eq!(attachment["source_width"], 2048);
        assert_eq!(attachment["source_height"], 512);
        assert_eq!(attachment["source_mime"], ImageKind::Png.mime());
        let expected = format!(
            "Read image attachment (image/png, 1024×256, scaled from 2048×512, {}).",
            attachment_size_note(attachment["bytes"].as_u64().unwrap() as usize)
        );
        assert_eq!(response.data["content"].as_str(), Some(expected.as_str()));
        assert!(response.data.get("binary").is_none());
    }

    #[test]
    fn resized_jpeg_reports_oriented_source_dimensions() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let large = rgba_image(2048, 512, false);
        let bytes = jpeg_with_orientation(&large, 6);
        let path = write_fixture(temp.path(), "rotated.jpg", &bytes);

        let response = read_response(temp.path(), &path, json!({}));

        assert!(response.success);
        let attachment = first_attachment(&response.data);
        assert_eq!(attachment["mime"], ImageKind::Jpeg.mime());
        assert_eq!(attachment["width"], 256);
        assert_eq!(attachment["height"], 1024);
        assert_eq!(attachment["resized"], true);
        assert_eq!(attachment["source_width"], 512);
        assert_eq!(attachment["source_height"], 2048);
        assert_eq!(attachment["orientation_applied"], true);
        let expected = format!(
            "Read image attachment (image/jpeg, 256×1024, scaled from 512×2048, {}).",
            attachment_size_note(attachment["bytes"].as_u64().unwrap() as usize)
        );
        assert_eq!(response.data["content"].as_str(), Some(expected.as_str()));
    }

    #[test]
    fn resized_webp_reencodes_with_source_mime() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let large = rgba_image(2048, 512, false);
        let bytes = encode_webp_lossless(&large).unwrap();
        let path = write_fixture(temp.path(), "large.webp", &bytes);

        let response = read_response(temp.path(), &path, json!({}));

        assert!(response.success);
        let attachment = first_attachment(&response.data);
        assert_eq!(attachment["kind"], "image");
        assert!(matches!(
            attachment["mime"].as_str(),
            Some("image/webp" | "image/png" | "image/jpeg")
        ));
        assert_eq!(attachment["resized"], true);
        assert_eq!(attachment["source_mime"], ImageKind::WebP.mime());
        assert_eq!(attachment["width"], 1024);
        assert_ne!(decoded_attachment_bytes(attachment), bytes);
    }

    #[test]
    fn corrupt_images_are_omitted_with_reason() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let path = write_fixture(temp.path(), "corrupt.png", b"\x89PNG\r\n\x1a\nnot a png");

        let response = read_response(temp.path(), &path, json!({}));

        assert!(response.success);
        assert_eq!(response.data["attachments"].as_array().unwrap().len(), 0);
        assert!(response.data["attachment_omitted_reason"]
            .as_str()
            .unwrap()
            .contains("image decode failed"));
        assert!(response.data["content"]
            .as_str()
            .unwrap()
            .contains("Attachment omitted"));
    }

    #[test]
    fn pdf_returns_raw_attachment() {
        let temp = tempfile::tempdir().expect("tempdir");
        let bytes = b"%PDF-1.4\n1 0 obj<</Type/Catalog>>endobj\n%%EOF\n";
        let path = write_fixture(temp.path(), "doc.pdf", bytes);

        let response = read_response(temp.path(), &path, json!({}));

        assert!(response.success);
        let attachment = first_attachment(&response.data);
        assert_eq!(attachment["kind"], "pdf");
        assert_eq!(attachment["mime"], "application/pdf");
        assert_eq!(attachment["bytes"], bytes.len());
        assert_eq!(decoded_attachment_bytes(attachment), bytes);
    }

    #[test]
    fn non_media_binary_and_utf8_svg_keep_existing_paths() {
        let temp = tempfile::tempdir().expect("tempdir");
        let zip_path = write_fixture(temp.path(), "archive.zip", b"PK\x03\x04\x00\x00\x00\x00");
        let zip_response = read_response(temp.path(), &zip_path, json!({}));
        assert!(zip_response.success);
        assert_eq!(zip_response.data["binary"], true);
        assert!(zip_response.data.get("attachments").is_none());

        let svg_path = write_fixture(
            temp.path(),
            "vector.svg",
            br#"<svg xmlns="http://www.w3.org/2000/svg"><rect width="10" height="10"/></svg>"#,
        );
        let svg_response = read_response(temp.path(), &svg_path, json!({}));
        assert!(svg_response.success);
        assert!(svg_response.data["content"]
            .as_str()
            .unwrap()
            .starts_with("1: <svg"));
        assert!(svg_response.data.get("attachments").is_none());
        assert!(svg_response.data.get("binary").is_none());
    }

    #[test]
    fn oversized_image_after_resize_is_omitted_with_reason() {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        // An opaque 8-bit PNG shrunk to 1024 now drops alpha and fits under the
        // inline base64 cap. Incompressible 16-bit samples keep all 16 bits in
        // PNG and still exceed that cap after resizing to 1024.
        let mut state = 0x1234_5678u32;
        let noisy = image::ImageBuffer::from_fn(1536, 1536, |_, _| {
            let mut channel = || {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as u16
            };
            image::Rgb([channel(), channel(), channel()])
        });
        let mut encoded = Cursor::new(Vec::new());
        DynamicImage::ImageRgb16(noisy)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let path = write_fixture(temp.path(), "noisy.png", &encoded.into_inner());

        let response = read_response(temp.path(), &path, json!({}));

        assert!(response.success, "{response:?}");
        assert_eq!(response.data["attachments"].as_array().unwrap().len(), 0);
        assert!(response.data["attachment_omitted_reason"]
            .as_str()
            .unwrap()
            .contains("too large to inline"));
    }

    fn image_read_beyond_filesystem_deadline(hashline: bool) {
        let _decoder_guard = image_decoder_test_guard();
        let temp = tempfile::tempdir().expect("tempdir");
        let bytes = encode_png(&rgba_image(2, 2, false)).unwrap();
        let path = write_fixture(temp.path(), "small.png", &bytes);
        let ctx = ctx_for(temp.path());
        let req = request(&path, json!({}));
        if hashline {
            assert!(
                ctx.hashline_bindings()
                    .register(
                        temp.path(),
                        req.session().to_string(),
                        crate::hashline::integration::RegistrationRequest {
                            configured_enabled: true,
                            edit_slot_survives: true,
                            read_slot_survives: true,
                        },
                    )
                    .effective
            );
        }
        crate::hashline::snapshot::SOURCE_READS.with(|reads| reads.set(0));
        let budget = crate::bounded_io::Budget::after(Duration::from_secs(1));
        // Simulate slow decoding without adding CPU load. Filesystem access must
        // finish within its budget, but image processing has a separate timeout.
        let response = crate::bounded_io::with_budget(Some(budget), || {
            let previous =
                IMAGE_PROCESSING_DELAY.with(|delay| delay.replace(Duration::from_millis(1100)));
            let response = handle_read(&req, &ctx);
            IMAGE_PROCESSING_DELAY.with(|delay| delay.set(previous));
            response
        });

        assert!(response.success, "{response:?}");
        let attachment = first_attachment(&response.data);
        assert_eq!(attachment["kind"], "image");
        assert_eq!(decoded_attachment_bytes(attachment), bytes);
        if hashline {
            assert!(response.data["hashline_tag_unavailable_reason"]
                .as_str()
                .unwrap()
                .contains("binary"));
            assert_eq!(
                crate::hashline::snapshot::SOURCE_READS.with(|reads| reads.get()),
                1
            );
        }
    }

    #[test]
    fn image_processing_does_not_consume_filesystem_deadline() {
        image_read_beyond_filesystem_deadline(false);
    }

    #[test]
    fn registered_image_processing_does_not_consume_filesystem_deadline() {
        image_read_beyond_filesystem_deadline(true);
    }

    /// Render a read response through the agent-facing text formatter, the same
    /// path the plugins use. `agent_specified_range` mirrors whether the caller
    /// passed a range parameter (startLine/endLine or offset/limit).
    fn render_read(response: &Response, agent_specified_range: bool) -> String {
        crate::subc_format::format_response("read", response, agent_specified_range)
    }

    #[test]
    fn read_requested_window_reports_complete() {
        let temp = tempfile::tempdir().expect("tempdir");
        let content: String = (1..=24).map(|n| format!("line {n}\n")).collect();
        let path = write_fixture(temp.path(), "window.txt", content.as_bytes());

        for (params, start, end, total) in [
            (json!({"start_line": 3, "end_line": 20}), 3, 20, None),
            (json!({"end_line": 20}), 1, 20, None),
            (json!({"limit": 20}), 1, 20, None),
            (json!({"start_line": 3}), 3, 24, Some(24)),
            (json!({"start_line": 3, "end_line": 99}), 3, 24, Some(24)),
        ] {
            let response = read_response(temp.path(), &path, params.clone());
            assert!(response.success, "{params}: {response:?}");
            let width = end.to_string().len();
            let mut text: String = (start..=end)
                .map(|n| format!("{n:>width$}: line {n}\n"))
                .collect();
            if let Some(total) = total {
                text.push_str(&format!("\n(End of file - total {total} lines)"));
            }
            assert_eq!(render_read(&response, true), text, "{params}");
            assert_eq!(response.data["lines_read"], end - start + 1);
            assert_eq!(response.data["total_lines"].as_u64(), total);
            assert_eq!(response.data["complete"], true, "{params}: {response:?}");
            assert_eq!(response.data["truncated"], false, "{params}");
        }

        let past_end = read_response(temp.path(), &path, json!({"start_line": 25}));
        assert!(!past_end.success);
        assert_eq!(past_end.data["code"], "invalid_range");
    }

    #[test]
    fn read_requested_window_with_a_clipped_line_is_incomplete() {
        let temp = tempfile::tempdir().expect("tempdir");
        let content = format!("{}\n", "x".repeat(MAX_LINE_LENGTH + 1));
        let path = write_fixture(temp.path(), "long-line.txt", content.as_bytes());

        for params in [json!({"end_line": 1}), json!({})] {
            let ranged = params.get("end_line").is_some();
            let response = read_response(temp.path(), &path, params);
            assert!(response.success);
            assert!(render_read(&response, ranged).contains("... (truncated)"));
            assert_eq!(response.data["complete"], false, "{response:?}");
            assert_eq!(response.data["truncated"], true);
        }
    }

    #[test]
    fn read_clipped_line_names_the_line_without_suggesting_a_range_retry() {
        let temp = tempfile::tempdir().unwrap();
        let content = format!("first\n{}\nlast\n", "é".repeat(MAX_LINE_LENGTH));
        let path = write_fixture(temp.path(), "long-line.txt", content.as_bytes());
        let response = read_response(temp.path(), &path, json!({"start_line": 1, "end_line": 3}));
        assert_eq!(response.data["lines_read"], 3, "{response:?}");
        assert_eq!(response.data["complete"], false, "{response:?}");
        let text = render_read(&response, true);
        assert!(text.contains("All lines in range shown"), "{text}");
        assert!(text.contains("line 2 clipped at 2,000 bytes"), "{text}");
        assert!(text.contains("grep"), "{text}");
        assert!(!text.contains("narrow:"), "{text}");

        let content = format!("{}\n", "x".repeat(MAX_LINE_LENGTH + 100)).repeat(30);
        let path = write_fixture(temp.path(), "long-lines.txt", content.as_bytes());
        let response = read_response(temp.path(), &path, json!({"start_line": 1, "end_line": 30}));
        assert!(response.data["lines_read"].as_u64().unwrap() < 30);
        let text = render_read(&response, true);
        assert!(text.contains("narrow: startLine/endLine"), "{text}");
        assert!(text.contains("Lines 1, 2, 3"), "{text}");
        assert!(!text.contains("All lines in range shown"), "{text}");
    }

    #[test]
    fn default_read_window_is_incomplete_when_a_file_exceeds_the_line_cap() {
        let temp = tempfile::tempdir().expect("tempdir");
        let content = "line\n".repeat(DEFAULT_LIMIT as usize + 1);
        let path = write_fixture(temp.path(), "many-lines.txt", content.as_bytes());
        for params in [json!({}), json!({"start_line": 0, "limit": 0})] {
            let response = read_response(temp.path(), &path, params);
            assert!(response.success);
            assert_eq!(response.data["lines_read"], DEFAULT_LIMIT);
            assert_eq!(response.data["complete"], false);
            assert_eq!(response.data["truncated"], true);
        }
    }

    /// Build a text fixture whose rendered line-numbered output exceeds
    /// `MAX_BYTES` (50KB) so a whole-file read truncates.
    fn oversized_text_fixture(root: &Path, name: &str) -> PathBuf {
        let line = "x".repeat(80);
        let mut content = String::new();
        // ~2000 lines * ~85 bytes/line ≈ 170KB, well past the 50KB cap.
        for i in 1..=2000 {
            content.push_str(&format!("line-{i}-{line}\n"));
        }
        write_fixture(root, name, content.as_bytes())
    }

    #[test]
    fn truncated_read_carries_footer_and_structured_truncation_fields() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = oversized_text_fixture(temp.path(), "big.txt");

        let response = read_response(temp.path(), &path, json!({}));

        assert!(response.success);
        // Expose truncation in the structured response fields so callers can
        // tell when content was omitted, not just from the rendered footer.
        assert_eq!(response.data["truncated"], json!(true));
        assert!(response.data["total_lines"].as_u64().unwrap() >= 2000);
        assert!(response.data["lines_read"].as_u64().unwrap() < 2000);

        let text = render_read(&response, false);
        assert!(
            text.contains("Use startLine/endLine or offset/limit to read other sections."),
            "truncated read should carry the narrowing footer, got: {text}"
        );
        assert!(
            text.contains("Showing lines"),
            "footer should state the range: {text}"
        );
    }

    #[test]
    fn a_read_that_shows_the_last_line_names_the_end_of_the_file() {
        let temp = tempfile::tempdir().expect("tempdir");
        // Build a file that is large (>20KB soft threshold) yet still fits
        // under the 50KB truncation cap when read whole.
        let end = "\n(End of file - total 600 lines)";
        let line = "y".repeat(40);
        let mut content = String::new();
        // ~600 lines * ~45 bytes ≈ 27KB: over the 20KB soft threshold, under
        // the 50KB truncation cap.
        for i in 1..=600 {
            content.push_str(&format!("line-{i}-{line}\n"));
        }
        let path = write_fixture(temp.path(), "medium.txt", content.as_bytes());

        // Whole read: complete, and large enough to doubt it.
        let whole = read_response(temp.path(), &path, json!({}));
        assert!(whole.success);
        assert_eq!(whole.data["truncated"], json!(false));
        let whole_text = render_read(&whole, false);
        assert!(
            whole_text.ends_with(end) && !whole_text.contains("startLine"),
            "a complete large read must name its end and no ranges, got: {whole_text}"
        );

        // The last line of a document with a missing part is not its end.
        let mut gap = whole;
        gap.data["complete"] = json!(false);
        assert!(!render_read(&gap, false).contains("End of file"));
        assert!(!render_read(&gap, true).contains("End of file"));

        // Ranged read of the same file: no soft note, no truncation footer.
        let ranged = read_response(
            temp.path(),
            &path,
            json!({ "start_line": 1, "end_line": 10 }),
        );
        assert!(ranged.success);
        let ranged_text = render_read(&ranged, true);
        assert!(
            !ranged_text.contains("End of file"),
            "lines follow this range, got: {ranged_text}"
        );
        // A range up to the last line, or over it.
        for last in [600, 900] {
            let tail = read_response(
                temp.path(),
                &path,
                json!({ "start_line": 590, "end_line": last }),
            );
            let tail_text = render_read(&tail, true);
            assert!(tail_text.ends_with(end), "to line {last}: {tail_text}");
        }
        assert!(
            !ranged_text.contains("Use startLine/endLine"),
            "ranged read must not carry the truncation footer, got: {ranged_text}"
        );
    }

    #[test]
    fn small_read_carries_no_footer() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = write_fixture(temp.path(), "small.txt", b"hello\nworld\n");

        let response = read_response(temp.path(), &path, json!({}));
        assert!(response.success);
        assert_eq!(response.data["truncated"], json!(false));

        let text = render_read(&response, false);
        assert!(
            !text.contains("File is large") && !text.contains("Use startLine/endLine"),
            "small read should carry no footer, got: {text}"
        );
    }

    #[test]
    fn ranged_read_of_oversized_fixture_carries_no_footer() {
        // Negative control: the truncation footer must NOT appear when the
        // caller already picked a range on the same oversized fixture.
        let temp = tempfile::tempdir().expect("tempdir");
        let path = oversized_text_fixture(temp.path(), "big.txt");

        let response = read_response(
            temp.path(),
            &path,
            json!({ "start_line": 1, "end_line": 5 }),
        );
        assert!(response.success);

        let text = render_read(&response, true);
        assert!(
            !text.contains("Use startLine/endLine"),
            "ranged read of oversized fixture must not carry the footer, got: {text}"
        );
        assert!(
            !text.contains("File is large"),
            "ranged read must not carry the soft note, got: {text}"
        );
    }

    #[test]
    fn ranged_read_retries_requested_offset_when_scan_returns_no_rows() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("long-prefix.txt");
        let mut file = fs::File::create(&path).unwrap();
        // The first line uses up the input scan budget before line 10 is reached.
        let line = vec![b'x'; usize::try_from(MAX_FILE_READ_BYTES).unwrap() + 1];
        std::io::Write::write_all(&mut file, &line).unwrap();
        drop(file);

        let response = read_response(temp.path(), &path, json!({"start_line": 10}));
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["lines_read"], 0);
        assert_eq!(response.data["start_line"], 10);
        assert_eq!(response.data["end_line"], 9);
        assert_eq!(response.data["truncated"], true);
        assert_eq!(response.data["complete"], false);
        assert_eq!(
            render_read(&response, true),
            response.data["content"].as_str().unwrap()
        );
    }

    #[test]
    fn ranged_read_cut_by_response_byte_cap_is_incomplete() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = oversized_text_fixture(temp.path(), "big.txt");
        let response = read_response(
            temp.path(),
            &path,
            json!({"start_line": 3, "end_line": 2000}),
        );
        assert!(response.success);
        assert!(response.data["lines_read"].as_u64().unwrap() < 1998);
        assert_eq!(response.data["complete"], false);
        assert_eq!(response.data["truncated"], true);
        assert!(render_read(&response, true).contains("line or response scan budget"));
    }
}

#[cfg(test)]
mod audit_regressions {
    use super::*;
    use crate::hashline::snapshot::ReadSelection;

    #[test]
    fn zero_read_parameters_select_the_physical_read_window() {
        let response = Response::success("selection", serde_json::json!({"total_lines": 2}));
        let request = serde_json::from_value(
            serde_json::json!({"id": "selection", "command": "read", "start_line": 0, "limit": 2}),
        )
        .unwrap();
        assert!(matches!(
            read_selection(&request, &response),
            ReadSelection::Range { start: 1, end: 2 }
        ));
        let request = serde_json::from_value(
            serde_json::json!({"id": "selection", "command": "read", "limit": 0}),
        )
        .unwrap();
        assert!(
            matches!(read_selection(&request, &response), ReadSelection::Head(lines) if lines == DEFAULT_LIMIT as usize)
        );
    }

    #[test]
    fn oversized_read_parameters_do_not_wrap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lines.txt");
        std::fs::write(&path, "first\nsecond\n").unwrap();
        for field in ["start_line", "end_line", "limit"] {
            let mut value = serde_json::json!({"id": "oversized", "command": "read"});
            value[field] = serde_json::json!(u64::from(u32::MAX) + 2);
            let request = serde_json::from_value(value).unwrap();
            let response = handle_text_or_binary_read(&request, &path, 13, false, &mut None);
            assert!(
                !response.success,
                "{field} must be rejected: {:?}",
                response.data
            );
        }
    }

    #[test]
    fn zero_directory_limit_uses_default_window() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("entry.txt"), "text").unwrap();
        let request = serde_json::from_value(
            serde_json::json!({"id": "directory", "command": "read", "limit": 0}),
        )
        .unwrap();
        let response = handle_directory(&request, dir.path());
        assert!(response.success);
        assert_eq!(response.data["entries"][0], "entry.txt");
    }
}

#[cfg(test)]
mod hashline_wiring_tests {
    use super::*;
    use serde_json::json;

    use crate::config::Config;
    use crate::context::{default_language_provider_factory, AppContext};
    use crate::hashline::integration::RegistrationRequest;
    use crate::protocol::{RawRequest, DEFAULT_SESSION_ID};

    fn context(root: &Path) -> AppContext {
        crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(root.to_path_buf()),
                ..Default::default()
            },
        )
    }

    fn request_for(path: &Path) -> RawRequest {
        RawRequest {
            id: "hashline-read-test".to_string(),
            command: "read".to_string(),
            lsp_hints: None,
            session_id: None,
            params: json!({ "file": path.to_string_lossy() }),
        }
    }

    fn registered_context(root: &Path) -> AppContext {
        let ctx = context(root);
        assert!(
            ctx.hashline_bindings()
                .register(
                    root,
                    DEFAULT_SESSION_ID.to_string(),
                    RegistrationRequest {
                        configured_enabled: true,
                        edit_slot_survives: true,
                        read_slot_survives: true,
                    }
                )
                .effective
        );
        ctx
    }

    fn snapshots(
        ctx: &AppContext,
        root: &Path,
    ) -> Vec<(std::path::PathBuf, crate::hashline::snapshot::Snapshot)> {
        ctx.hashline_bindings()
            .capture(root.to_path_buf(), DEFAULT_SESSION_ID.to_string())
            .unwrap()
            .with_binding(|binding| {
                let mut snapshots: Vec<_> = binding
                    .snapshots()
                    .iter()
                    .map(|(path, snapshot)| (path.to_path_buf(), snapshot.clone()))
                    .collect();
                snapshots.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.tag.cmp(&b.1.tag)));
                snapshots
            })
    }

    #[test]
    fn zero_gap_reads_do_not_publish_hashline_rows() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let path = root.join("output.log");
        std::fs::write(&path, [vec![0; 16], b"after\nnext\n".to_vec()].concat()).unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        req.params["raw_text"] = json!("hashline");
        for expected in ["1: [16 zero bytes]after\n2: next\n", "2: next\n"] {
            let reply = handle_read(&req, &ctx);
            assert_eq!(reply.data["content"], expected);
            assert!(reply.data.get("hashline_tag").is_none());
            assert!(reply.data.get("hashline_raw_text").is_none());
            assert!(snapshots(&ctx, &root).is_empty());
            req.params["start_line"] = json!(2);
        }
    }

    #[test]
    fn hashline_whole_read_uses_one_source_and_matches_legacy_responses_and_snapshots() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let fixtures = [
            ("normal", b"alpha\nbeta\n".to_vec(), false),
            ("crlf", b"alpha\r\nbeta\r\nlast".to_vec(), false),
            ("empty", Vec::new(), false),
            ("readonly", b"readonly\r\n".to_vec(), true),
            ("binary", b"a\0b".to_vec(), false),
            ("invalid_utf8", vec![0xff, 0xfe], false),
            (
                "large",
                "line with realistic log output\n"
                    .repeat(20000)
                    .into_bytes(),
                false,
            ),
            (
                "wide",
                format!("{}\r\nlast\n", "🦀".repeat(1000)).into_bytes(),
                false,
            ),
        ];
        for (name, bytes, readonly) in fixtures {
            let path = root.join(name);
            std::fs::write(&path, &bytes).unwrap();
            let permissions = std::fs::metadata(&path).unwrap().permissions();
            if readonly {
                let mut changed = permissions.clone();
                changed.set_readonly(true);
                std::fs::set_permissions(&path, changed).unwrap();
            }
            let legacy_ctx = registered_context(&root);
            let actual_ctx = registered_context(&root);
            let req = request_for(&path);
            LEGACY_HASHLINE_READ.with(|legacy| legacy.set(true));
            crate::hashline::snapshot::SOURCE_READS.with(|reads| reads.set(0));
            LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.set(0));
            let reference = handle_read(&req, &legacy_ctx);
            let before = crate::hashline::snapshot::SOURCE_READS.with(|reads| reads.get());
            let rendered_before = LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.get());
            LEGACY_HASHLINE_READ.with(|legacy| legacy.set(false));
            crate::hashline::snapshot::SOURCE_READS.with(|reads| reads.set(0));
            LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.set(0));
            let actual = handle_read(&req, &actual_ctx);
            let after = crate::hashline::snapshot::SOURCE_READS.with(|reads| reads.get());
            assert_eq!(
                serde_json::to_vec(&actual).unwrap(),
                serde_json::to_vec(&reference).unwrap(),
                "{name}"
            );
            assert_eq!(
                snapshots(&actual_ctx, &root),
                snapshots(&legacy_ctx, &root),
                "{name}"
            );
            assert_eq!(after, 1, "{name}: reuse the legacy read's source");
            assert_eq!(
                LEGACY_READ_RENDER_BYTES.with(|bytes| bytes.get()),
                0,
                "{name}: no discarded legacy rendering"
            );
            eprintln!("hashline {name}: source reads {before} -> {after}, discarded render bytes {rendered_before} -> 0");
            std::fs::set_permissions(&path, permissions).unwrap();
        }
        // Refused paths must remain store-neutral and keep their error response.
        let path = root.join("missing");
        let legacy_ctx = registered_context(&root);
        let actual_ctx = registered_context(&root);
        let req = request_for(&path);
        LEGACY_HASHLINE_READ.with(|legacy| legacy.set(true));
        let reference = handle_read(&req, &legacy_ctx);
        LEGACY_HASHLINE_READ.with(|legacy| legacy.set(false));
        let actual = handle_read(&req, &actual_ctx);
        assert!(!actual.success);
        assert_eq!(
            serde_json::to_vec(&actual).unwrap(),
            serde_json::to_vec(&reference).unwrap()
        );
        assert!(snapshots(&actual_ctx, &root).is_empty());
    }

    #[test]
    fn hashline_raw_text_preserves_plain_range_and_tagged_display() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("sample.txt");
        std::fs::write(&path, "skip\r\n  alpha\r\nlast").unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        req.params["start_line"] = json!(2);
        req.params["end_line"] = json!(3);

        let display = handle_read(&req, &ctx);
        assert!(display.data.get("hashline_raw_text").is_none());
        req.params["raw_text"] = json!("hashline");
        let tagged = handle_read(&req, &ctx);
        assert!(tagged.success, "{tagged:?}");
        assert_eq!(tagged.data["hashline_raw_text"], "  alpha\r\nlast");
        assert_eq!(tagged.data["content"], display.data["content"]);
        assert_eq!(tagged.data["hashline_tag"], display.data["hashline_tag"]);
        assert!(tagged.data["hashline_tag"].is_string());

        let inactive = handle_read(&req, &context(&root));
        assert!(inactive.success, "{inactive:?}");
        assert!(inactive.data.get("hashline_raw_text").is_none());
    }

    #[test]
    fn hashline_raw_text_stops_at_the_published_rows() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("sample.txt");
        let payload = "x".repeat(95);
        let rows: Vec<_> = (1..=500)
            .map(|line| format!("{line:03} {payload}\n"))
            .collect();
        std::fs::write(&path, rows.concat()).unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        req.params["raw_text"] = json!("hashline");

        let tagged = handle_read(&req, &ctx);
        assert!(tagged.success, "{tagged:?}");
        assert!(tagged.data["hashline_tag"].is_string());
        let shown = tagged.data["end_line"].as_u64().unwrap() as usize;
        assert!((1..500).contains(&shown));
        let raw = tagged.data["hashline_raw_text"].as_str().unwrap();
        assert_eq!(
            raw.lines().filter(|line| line.ends_with(&payload)).count(),
            shown
        );
        let content = tagged.data["content"].as_str().unwrap();
        let notice = content.lines().next_back().unwrap();
        assert!(notice.ends_with("are not addressable)"));
        assert_eq!(raw, format!("{}{notice}\n", rows[..shown].concat()));
    }

    #[test]
    fn hashline_raw_text_stops_at_the_first_skipped_row() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("gap.txt");
        let prefix = format!("{}\n", "x".repeat(1_950)).repeat(20);
        std::fs::write(
            &path,
            format!("outside\noutside\n{prefix}{}\nshort\n", "w".repeat(3_000)),
        )
        .unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        req.params["raw_text"] = json!("hashline");
        req.params["start_line"] = json!(3);
        req.params["_hashline_requested_path"] = json!("gap.txt");

        let tagged = handle_read(&req, &ctx);
        assert!(tagged.success, "{tagged:?}");
        assert!(tagged.data["hashline_tag"].is_string());
        let content = tagged.data["content"].as_str().unwrap();
        assert!(!content.contains("\n23:"));
        assert!(!content.contains("\n24:short\n"));
        let notice = content.lines().next_back().unwrap();
        assert!(notice.ends_with("lines 23-24 are not addressable)"));
        let raw = tagged.data["hashline_raw_text"].as_str().unwrap();
        assert_eq!(raw.len(), prefix.len() + notice.len() + 1);
        assert_eq!(raw, format!("{prefix}{notice}\n"));
    }

    const RAW_HASHLINE_BUDGET_NOTE: &str =
        "... (output truncated at 1024KB, use startLine/endLine to read sections)";

    #[test]
    fn hashline_raw_text_omits_an_oversized_first_row() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("oversized.txt");
        std::fs::write(&path, "x".repeat(4 * 1024 * 1024)).unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        let display = handle_read(&req, &ctx);
        req.params["raw_text"] = json!("hashline");

        let tagged = handle_read(&req, &ctx);
        assert!(tagged.success, "read failed: {}", tagged.data["code"]);
        assert!(tagged.data["hashline_tag"].is_string());
        assert_eq!(tagged.data["hashline_tag"], display.data["hashline_tag"]);
        assert!(!tagged.data["content"].as_str().unwrap().contains("\n1:"));
        assert_eq!(tagged.data["lines_read"], 0);
        assert_eq!(tagged.data["start_line"], 1);
        assert_eq!(tagged.data["end_line"], 0);
        assert_eq!(
            crate::subc_format::format_read_footer(false, &tagged.data),
            ""
        );
        let raw = tagged.data["hashline_raw_text"].as_str().unwrap();
        assert_eq!(raw.len(), RAW_HASHLINE_BUDGET_NOTE.len());
        assert_eq!(raw, RAW_HASHLINE_BUDGET_NOTE);
        assert!(serde_json::to_vec(&tagged).unwrap().len() < 64 * 1024);
    }

    #[test]
    fn hashline_raw_text_preserves_continuation_when_no_row_fits_at_offset() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("oversized.txt");
        let wide = "x".repeat(2 * 1024 * 1024);
        std::fs::write(&path, format!("{}{wide}\nafter\n", "before\n".repeat(9))).unwrap();
        let mut req = request_for(&path);
        req.params["start_line"] = json!(10);
        req.params["end_line"] = json!(10);
        let ordinary = handle_read(&req, &context(&root));
        assert!(ordinary.success);
        assert_eq!(ordinary.data["lines_read"], 1); // The ordinary display clips the row.
        assert_eq!(ordinary.data["truncated"], true);
        assert_eq!(ordinary.data["complete"], false);

        req.params["raw_text"] = json!("hashline");
        let tagged = handle_read(&req, &registered_context(&root));
        assert!(tagged.success);
        assert_eq!(tagged.data["hashline_raw_text"], RAW_HASHLINE_BUDGET_NOTE);
        assert_eq!(tagged.data["lines_read"], 0);
        assert_eq!(tagged.data["start_line"], 10);
        assert_eq!(tagged.data["end_line"], 9);
        assert_eq!(tagged.data["truncated"], ordinary.data["truncated"]);
        assert_eq!(tagged.data["complete"], ordinary.data["complete"]);
        assert_eq!(
            crate::subc_format::format_read_footer(true, &tagged.data),
            ""
        );
    }

    #[test]
    fn hashline_empty_clamped_read_footer_keeps_its_display_range() {
        let data = json!({
            "lines_read": 0, "start_line": 1, "end_line": 0, "total_lines": 2, "truncated": true,
        });
        assert_eq!(
            crate::subc_format::format_read_footer(false, &data),
            "\n(Showing lines 1-1 of 2. Use startLine/endLine or offset/limit to read other sections.)"
        );
    }

    #[test]
    fn hashline_raw_text_stops_before_a_row_that_exceeds_the_remaining_budget() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("middle.txt");
        // The middle row fits by itself: its CRLF adds four escaped bytes.
        let wide = "w".repeat(1024 * 1024 - 4);
        std::fs::write(&path, format!("before\r\n{wide}\r\nafter\n")).unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        req.params["raw_text"] = json!("hashline");

        let tagged = handle_read(&req, &ctx);
        assert!(tagged.success, "read failed: {}", tagged.data["code"]);
        assert!(tagged.data["hashline_tag"].is_string());
        let content = tagged.data["content"].as_str().unwrap();
        assert!(!content.contains("\n2:ww"));
        assert!(!content.contains("\n3:after\n"));
        let raw = tagged.data["hashline_raw_text"].as_str().unwrap();
        assert_eq!(
            raw.len(),
            "before\r\n".len() + RAW_HASHLINE_BUDGET_NOTE.len()
        );
        assert_eq!(raw, format!("before\r\n{RAW_HASHLINE_BUDGET_NOTE}"));
        // Continuation starts after the text's last row, not after rows that
        // only the numbered display and tag retained.
        assert_eq!(tagged.data["start_line"], 1);
        assert_eq!(tagged.data["end_line"], 1);
        assert_eq!(tagged.data["lines_read"], 1);
        assert_eq!(tagged.data["truncated"], true);
        assert_eq!(tagged.data["complete"], false);
    }

    #[test]
    fn hashline_raw_text_keeps_an_exact_budget_row_under_the_result_limit() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("exact.txt");
        // Each quote and the newline take two bytes in JSON.
        let prefix = format!("{}\n", "\"".repeat(512 * 1024 - 1));
        std::fs::write(&path, format!("{prefix}after\n")).unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        req.params["raw_text"] = json!("hashline");

        let tagged = handle_read(&req, &ctx);
        assert!(tagged.success, "read failed: {}", tagged.data["code"]);
        assert!(tagged.data["hashline_tag"].is_string());
        let raw = tagged.data["hashline_raw_text"].as_str().unwrap();
        assert_eq!(raw.len(), prefix.len() + RAW_HASHLINE_BUDGET_NOTE.len());
        assert!(raw.starts_with(&prefix));
        assert!(raw.ends_with(RAW_HASHLINE_BUDGET_NOTE));
        assert!(serde_json::to_vec(&tagged).unwrap().len() < 1024 * 1024 + 64 * 1024);
    }

    #[test]
    fn hashline_raw_text_budgets_for_escaped_control_characters() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("controls.txt");
        // Half a MiB on disk, but three MiB as a JSON string even before the envelope.
        std::fs::write(&path, "\x01".repeat(512 * 1024)).unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        let display = handle_read(&req, &ctx);
        req.params["raw_text"] = json!("hashline");

        let tagged = handle_read(&req, &ctx);
        assert!(tagged.success, "read failed: {}", tagged.data["code"]);
        assert!(tagged.data["hashline_tag"].is_string());
        assert_eq!(tagged.data["hashline_tag"], display.data["hashline_tag"]);
        assert!(!tagged.data["content"].as_str().unwrap().contains("\n1:"));
        let raw = tagged.data["hashline_raw_text"].as_str().unwrap();
        assert_eq!(raw.len(), RAW_HASHLINE_BUDGET_NOTE.len());
        assert_eq!(raw, RAW_HASHLINE_BUDGET_NOTE);
        assert!(serde_json::to_vec(&tagged).unwrap().len() < 64 * 1024);
    }

    #[test]
    fn hashline_raw_text_keeps_a_wide_published_row_whole_and_editable() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let path = root.join("wide.txt");
        let body = format!("{}\n", "x".repeat(100 * 1024));
        std::fs::write(&path, &body).unwrap();
        let ctx = registered_context(&root);
        let mut req = request_for(&path);
        req.params["raw_text"] = json!("hashline");
        req.params["_hashline_requested_path"] = json!("wide.txt");

        let tagged = handle_read(&req, &ctx);
        assert!(tagged.success, "{tagged:?}");
        let tag = tagged.data["hashline_tag"].as_str().unwrap();
        let raw = tagged.data["hashline_raw_text"].as_str().unwrap();
        assert_eq!(raw.len(), body.len());
        assert_eq!(raw, body);
        assert!(tagged.data["content"].as_str().unwrap().len() < raw.len());

        let edit = RawRequest {
            id: "hashline-edit-test".into(),
            command: "hashline_edit".into(),
            session_id: None,
            lsp_hints: None,
            params: json!({"patch": format!("[wide.txt#{tag}]\nPUT 1:\n+after")}),
        };
        let response = crate::commands::hashline::handle_edit(&edit, &ctx);
        assert!(response.success, "{response:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
    }

    #[test]
    fn unregistered_read_is_byte_identical_to_legacy_rendering() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("sample.txt");
        std::fs::write(&path, "alpha\nbeta\n").expect("fixture write");
        let ctx = context(temp.path());
        let req = request_for(&path);

        let legacy = handle_read_legacy(&req, &ctx);
        let wrapped = handle_read(&req, &ctx);
        assert_eq!(wrapped.success, legacy.success);
        assert_eq!(wrapped.data, legacy.data);
    }

    #[test]
    fn effective_hashline_read_mints_snapshot_and_preserves_requested_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let canonical_root = std::fs::canonicalize(temp.path()).expect("canonical root");
        let path = canonical_root.join("sample.txt");
        std::fs::write(&path, "alpha\nbeta\n").expect("fixture write");
        let ctx = context(&canonical_root);
        let registration = ctx.hashline_bindings().register(
            &canonical_root,
            DEFAULT_SESSION_ID.to_string(),
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );
        assert!(registration.effective);

        let mut req = request_for(&path);
        req.params["_hashline_requested_path"] = Value::String("sample.txt".to_string());
        let response = handle_read(&req, &ctx);
        assert!(response.success);
        assert_eq!(response.data["requested_path"], "sample.txt");
        let content = response.data["content"].as_str().expect("tagged content");
        assert!(content.starts_with("[sample.txt#"), "{content}");
        assert!(content.contains("1:alpha\n2:beta\n"), "{content}");
        assert!(response.data["hashline_tag"]
            .as_str()
            .is_some_and(|tag| tag.len() == 4));
    }
}

#[cfg(test)]
mod github_deferred_deadline_tests {
    use super::*;
    use crate::db::github_read_cache::{GithubReadCacheEntry, GithubReadCacheKey};
    use crate::github_read::{
        DownloadedGithubImage, GithubDocument, GithubFetchRequest, GithubFetcher,
        GithubImageDownloader, GithubReadCacheStore, GithubReadClock, GithubReadError,
        GithubReadFreshness, GithubReadRequest, GithubResourceKind,
    };

    /// A cache that always holds a copy of the requested resource.
    struct CachedCopy;

    impl GithubReadCacheStore for CachedCopy {
        fn lookup(
            &self,
            _key: &GithubReadCacheKey,
        ) -> Result<Option<GithubReadCacheEntry>, String> {
            Ok(Some(GithubReadCacheEntry {
                canonical_text: "# Cached issue\n".to_string(),
                document_gap: Some(false),
                fetched_at_ms: 1_234,
                updated_at_ms: 1_234,
            }))
        }

        fn upsert(
            &self,
            _key: &GithubReadCacheKey,
            _text: &str,
            _at: i64,
            _document_gap: bool,
        ) -> Result<(), String> {
            Ok(())
        }

        fn invalidate(
            &self,
            _kind: GithubResourceKind,
            _repository: &str,
            _number: u64,
            _identity: Option<&str>,
        ) -> Result<usize, String> {
            Ok(0)
        }
    }

    /// A live fetch that stands in for a `gh` that never answers: it runs
    /// until the test lets it finish.
    struct HangingFetch(Mutex<std::sync::mpsc::Receiver<()>>);

    impl GithubFetcher for HangingFetch {
        fn fetch(&self, _request: &GithubFetchRequest) -> Result<GithubDocument, GithubReadError> {
            let _ = self
                .0
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .recv();
            Err(GithubReadError::FetchFailed(
                "released by the test".to_string(),
            ))
        }
    }

    struct NoImages;

    impl GithubImageDownloader for NoImages {
        fn download(
            &self,
            _url: &url::Url,
            _maximum_bytes: usize,
        ) -> Result<Option<DownloadedGithubImage>, String> {
            Ok(None)
        }
    }

    struct FixedClock;

    impl GithubReadClock for FixedClock {
        fn now_ms(&self) -> i64 {
            2_000
        }
    }

    struct FixtureFetch(Result<GithubDocument, GithubReadError>);

    impl GithubFetcher for FixtureFetch {
        fn fetch(&self, _request: &GithubFetchRequest) -> Result<GithubDocument, GithubReadError> {
            self.0.clone()
        }
    }

    fn assert_cached_read_completeness(
        document: GithubDocument,
        live_complete: bool,
        legacy_rewrite: Option<&str>,
        cached_complete: bool,
    ) {
        let storage = tempfile::tempdir().unwrap();
        let database = storage.path().join("aft.db");
        let config = crate::config::GithubConfig {
            read: true,
            ..Default::default()
        };
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "cached-read",
            "command": "read",
            "file": "pr://owner/repo/1",
        }))
        .unwrap();
        let start = |result| {
            let engine = GithubReadEngine::new(
                sqlite_cache_store(&database),
                Arc::new(FixtureFetch(result)),
                Arc::new(NoImages),
                Arc::new(FixedClock),
            );
            let request =
                GithubReadRequest::parse("pr://owner/repo/1", "/fixture", "identity", None)
                    .unwrap();
            let GithubReadStart::Deferred(deferred) = engine
                .start(&config, request, GithubReadSelector::default())
                .unwrap()
            else {
                panic!("read must attempt a live fetch");
            };
            deferred
        };
        let assert_response = |completion: GithubReadCompletion, freshness, expected_complete| {
            assert_eq!(completion.freshness, freshness);
            let response = github_read_response(&req, completion, 1, None);
            assert!(response.success, "{:?}", response.data);
            assert_eq!(response.data["truncated"], false);
            assert_eq!(response.data["complete"], expected_complete);
            response
        };

        // The fixture fetcher answers at once. These waits only bound a hang;
        // a slow hosted Windows runner has needed more than 5 s to start the
        // read and write its cache row.
        let live = start(Ok(document))
            .wait_until(std::time::Instant::now() + Duration::from_secs(60))
            .unwrap();
        assert_response(live, GithubReadFreshness::Fetched, live_complete);

        if let Some(text) = legacy_rewrite {
            // The older upsert updates canonical_text without refreshing its gap metadata.
            let conn = crate::db::open(&database).unwrap();
            assert_eq!(
                conn.execute("UPDATE github_read_cache SET canonical_text = ?1", [text])
                    .unwrap(),
                1,
            );
        }

        let (receiver, late) =
            start(Err(GithubReadError::FetchFailed("offline".into()))).into_parts();
        for cached in [
            receiver
                .recv_timeout(Duration::from_secs(60))
                .unwrap()
                .unwrap(),
            late.answer(Duration::from_secs(60)).unwrap(),
        ] {
            let response =
                assert_response(cached, GithubReadFreshness::CachedFallback, cached_complete);
            if let Some(text) = legacy_rewrite {
                assert!(response.data["content"].as_str().unwrap().ends_with(text));
            }
        }
    }

    fn fixture_pull_request() -> GithubDocument {
        GithubDocument {
            repository: "owner/repo".into(),
            kind: crate::github_read::GithubDocumentKind::PullRequest,
            number: 1,
            title: "Fixture pull request".into(),
            state: "OPEN".into(),
            ..Default::default()
        }
    }

    #[test]
    fn github_read_cached_fallback_keeps_fetch_gaps_incomplete() {
        assert_cached_read_completeness(
            GithubDocument {
                timeline_cut_at_bytes: Some(100),
                ..fixture_pull_request()
            },
            false,
            None,
            false,
        );
        assert_cached_read_completeness(
            GithubDocument {
                review_pages_cut_after: Some(1),
                ..fixture_pull_request()
            },
            false,
            None,
            false,
        );
    }

    #[test]
    fn github_read_cached_fallback_keeps_whole_documents_complete() {
        assert_cached_read_completeness(fixture_pull_request(), true, None, true);
    }

    #[test]
    fn github_read_cached_fallback_rejects_metadata_after_an_older_write() {
        assert_cached_read_completeness(
            fixture_pull_request(),
            true,
            Some("# Pull request cached by an older build\n"),
            false,
        );
    }

    #[test]
    fn a_cached_page_holds_the_lines_of_the_live_page_below_its_notice() {
        let config = crate::config::GithubConfig {
            read: true,
            ..Default::default()
        };
        for (resource, notice_lines) in [("issue://owner/repo/1", 1), ("pr://owner/repo/1", 2)] {
            let storage = tempfile::tempdir().unwrap();
            let database = storage.path().join("aft.db");
            let document = GithubDocument {
                kind: if notice_lines == 1 {
                    crate::github_read::GithubDocumentKind::Issue
                } else {
                    crate::github_read::GithubDocumentKind::PullRequest
                },
                body: (1..=2_500).map(|row| format!("row {row}\n")).collect(),
                ..fixture_pull_request()
            };
            let start = |result, range: Option<(usize, usize)>| {
                let mut params = serde_json::json!({
                    "id": "cached-page", "command": "read", "file": resource,
                });
                if let Some((start, end)) = range {
                    params["start_line"] = start.into();
                    params["end_line"] = end.into();
                }
                let req: RawRequest = serde_json::from_value(params).unwrap();
                let engine = GithubReadEngine::new(
                    sqlite_cache_store(&database),
                    Arc::new(FixtureFetch(result)),
                    Arc::new(NoImages),
                    Arc::new(FixedClock),
                );
                let request =
                    GithubReadRequest::parse(resource, "/fixture", "identity", None).unwrap();
                let (selector, start_line) = github_read_selector(&req);
                let GithubReadStart::Deferred(deferred) =
                    engine.start(&config, request, selector).unwrap()
                else {
                    panic!("read must attempt a live fetch");
                };
                (req, start_line, deferred.into_parts())
            };
            let limit = Duration::from_secs(60);
            // The first page of a long document, a page inside it, and a start
            // past its end.
            for range in [None, Some((10, 12)), Some((9_000, 9_010))] {
                let (req, start_line, (receiver, _)) = start(Ok(document.clone()), range);
                let live = receiver.recv_timeout(limit).unwrap().unwrap();
                let live = github_read_response(&req, live, start_line, None);

                let offline = GithubReadError::FetchFailed("offline".into());
                let (req, start_line, (receiver, late)) = start(Err(offline), range);
                for cached in [
                    receiver.recv_timeout(limit).unwrap().unwrap(),
                    late.answer(limit).unwrap(),
                ] {
                    assert_eq!(cached.notice_lines, notice_lines, "{resource} {range:?}");
                    let cached = github_read_response(&req, cached, start_line, None);
                    assert_eq!(cached.success, live.success);
                    if !live.success {
                        let message = cached.data["message"].as_str().unwrap();
                        let live = live.data["message"].as_str().unwrap();
                        assert!(message.starts_with(live), "{message}");
                        assert!(message.contains("\n[cached copy from "), "{message}");
                        continue;
                    }
                    let content = cached.data["content"].as_str().unwrap();
                    let notice = content
                        .strip_suffix(live.data["content"].as_str().unwrap())
                        .unwrap_or_else(|| panic!("{resource} {range:?}: other lines: {content}"));
                    assert!(notice.starts_with("[cached copy from "), "{notice}");
                    assert_eq!(notice.lines().count(), notice_lines);
                    for field in [
                        "total_lines",
                        "lines_read",
                        "start_line",
                        "end_line",
                        "truncated",
                    ] {
                        assert_eq!(cached.data[field], live.data[field], "{field}");
                    }
                    // The footer names the line to go on from.
                    assert_eq!(
                        crate::subc_format::format_read_footer(range.is_some(), &cached.data),
                        crate::subc_format::format_read_footer(range.is_some(), &live.data),
                    );
                }
                match range {
                    None => {
                        assert_eq!(live.data["end_line"], 2_000);
                        assert!(crate::subc_format::format_read_footer(false, &live.data)
                            .contains("(Showing lines 1-2000 of "));
                    }
                    Some((10, _)) => {
                        assert_eq!(live.data["end_line"], 12);
                        assert!(live.data["content"].as_str().unwrap().contains("row "));
                    }
                    Some(_) => assert!(!live.success),
                }
            }
        }
    }

    #[test]
    fn native_read_with_a_hanging_gh_answers_from_the_cache_within_the_call_budget() {
        let storage = tempfile::tempdir().unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                storage_dir: Some(storage.path().to_path_buf()),
                github: crate::config::GithubConfig {
                    read: true,
                    ..Default::default()
                },
                ..Default::default()
            },
        );
        let (release, hold) = std::sync::mpsc::channel();
        GITHUB_READ_ENGINES
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(
                ctx.storage_dir().join("aft.db"),
                Arc::new(GithubReadEngine::new(
                    Arc::new(CachedCopy),
                    Arc::new(HangingFetch(Mutex::new(hold))),
                    Arc::new(NoImages),
                    Arc::new(FixedClock),
                )),
            );
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "native-read",
            "command": "read",
            "file": "issue://owner/repo/1",
        }))
        .unwrap();

        // A 1.5 s call budget: the wait ends one reply margin earlier.
        let budget = Duration::from_millis(1_500);
        let _call = crate::bounded_io::enter(Some(crate::bounded_io::Budget::after(budget)));
        let started = std::time::Instant::now();
        // As in the daemon, the result channel has a completion wake, so the
        // only timer is the one the read sets for its own deadline.
        let completion_wake = crate::response_finalize::DeferredResponseWake::default();
        let outcome = {
            let _scope = completion_wake.install();
            build_read_outcome(req, &ctx)
        };
        let DispatchOutcome::Deferred(mut pending) = outcome else {
            panic!("a live read with a running fetch is deferred");
        };
        let wake = pending
            .poll_interval()
            .expect("the deferred read has a timer for its deadline");
        // The deadline is one reply margin before the end of the budget, 500 ms
        // after `started`. A slow runner can spend most of that before the
        // timer is armed, so check where the wake lands, not how long it is.
        let armed_after = started.elapsed();
        assert!(
            wake <= Duration::from_millis(500) && wake + armed_after >= Duration::from_millis(490),
            "the timer wakes at the deadline: {wake:?} after {armed_after:?}"
        );
        assert!((pending.poll)(&ctx).is_none(), "nothing to answer yet");

        // Poll on the read's own timer, as the transport does.
        let response = loop {
            std::thread::sleep(wake);
            if let Some(response) = (pending.poll)(&ctx) {
                break response;
            }
            assert!(
                started.elapsed() < budget * 2,
                "the deferred read never gave its late answer"
            );
        };
        let elapsed = started.elapsed();
        let _ = release.send(());

        assert!(response.success, "{:?}", response.data);
        let content = response.data["content"].as_str().unwrap();
        assert!(
            content.starts_with("[cached copy from 1970-01-01T00:00:01.234Z; live fetch failed: GitHub did not answer within 1s;"),
            "{content}"
        );
        assert!(content.ends_with("# Cached issue\n"), "{content}");
        assert!(
            elapsed < budget,
            "the answer came {elapsed:?} into a {budget:?} call"
        );
    }
}

#[cfg(test)]
#[path = "github_read_cache_tests.rs"]
mod github_read_cache_tests;

#[cfg(test)]
#[path = "runtime_drain_tests.rs"]
mod runtime_drain_tests;
