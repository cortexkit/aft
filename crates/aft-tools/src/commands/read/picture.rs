use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_documents::{process::ScanInput, DocumentReader, DocumentText, Format, PartSource};
use aft_store::ContentKey;

use crate::context::AppContext;
use crate::protocol::Response;

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests;

const MAX_WAIT: Duration = Duration::from_millis(300);
const MAX_TEXT: usize = 8 * 1024;
const MAX_PAGES: usize = 5;
static PENDING: AtomicUsize = AtomicUsize::new(0);

pub(super) fn format(path: &Path, bytes: &[u8]) -> Option<Format> {
    Format::detect_candidate(
        path,
        &bytes[..bytes.len().min(aft_documents::HEAD_BYTES)],
        true,
    )
    .filter(|format| format.is_picture())
}

pub(super) fn media(
    ctx: &AppContext,
    id: &str,
    bytes: Vec<u8>,
    kind: super::ImageKind,
    format: Option<Format>,
) -> Response {
    let text = format.map(|format| start(ctx, format, &bytes));
    let answer = super::handle_image_media(id, bytes, kind);
    match text {
        Some(text) => text.finish(answer),
        None => answer,
    }
}

pub(super) struct Reading(Option<(Instant, mpsc::Receiver<Arc<DocumentText>>)>);

struct Slot;

impl Slot {
    fn acquire() -> Option<Self> {
        let mut pending = PENDING.load(Ordering::Acquire);
        while pending < 2 {
            match PENDING.compare_exchange_weak(
                pending,
                pending + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(Self),
                Err(current) => pending = current,
            }
        }
        None
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        PENDING.fetch_sub(1, Ordering::Release);
    }
}

pub(super) fn start(ctx: &AppContext, format: Format, bytes: &[u8]) -> Reading {
    let end = (Instant::now() + MAX_WAIT).min(crate::commands::document::deadline());
    let config = ctx.config();
    if bytes.is_empty() || bytes.len() as u64 > format.file_limit() || !config.documents_scans {
        return Reading(None);
    }
    let Some(slot) = Slot::acquire() else {
        return Reading(None);
    };
    let cache = crate::root_cache::cache_root(&config);
    #[cfg(any(target_os = "linux", windows))]
    let storage = ctx.storage_dir();
    let bytes = bytes.to_vec();
    let (send, receive) = mpsc::sync_channel(1);
    let started = std::thread::Builder::new()
        .name("picture-text".into())
        .spawn(move || {
            let _slot = slot;
            let deadline = Instant::now() + Duration::from_secs(21);
            let reader = DocumentReader::global();
            let content = ContentKey::of(&bytes);
            let base = match reader.known(&cache, format, &content) {
                Some(Ok(base)) => base,
                Some(Err(_)) => return,
                None => match reader.read(&cache, format, content, bytes.clone(), deadline) {
                    Ok(Some(base)) => base,
                    _ => return,
                },
            };
            let saved = reader.with_saved_scans(&cache, content, Arc::clone(&base));
            let publish = |text: Arc<DocumentText>| {
                if text
                    .parts
                    .iter()
                    .any(|part| part.source == Some(PartSource::Scan))
                {
                    let _ = send.try_send(text);
                    true
                } else {
                    false
                }
            };
            let already_shown = publish(Arc::clone(&saved));
            for page in saved
                .scan_candidates()
                .take(MAX_PAGES)
                .map(|page| page.number)
            {
                let Some(text) = reader.read_scan(ScanInput {
                    root: &cache,
                    content,
                    bytes: &bytes,
                    base: Arc::clone(&base),
                    page,
                    idle: false,
                    deadline,
                    #[cfg(any(target_os = "linux", windows))]
                    prepare: aft_index::scan_models::prepare,
                    #[cfg(any(target_os = "linux", windows))]
                    model_storage: &storage,
                }) else {
                    break;
                };
                if !already_shown {
                    publish(text);
                }
            }
        })
        .is_ok();
    Reading(started.then_some((end, receive)))
}

impl Reading {
    pub(super) fn finish(self, mut response: Response) -> Response {
        if response.success {
            if let Some((end, receiver)) = self.0 {
                if let Ok(doc) =
                    receiver.recv_timeout(end.saturating_duration_since(Instant::now()))
                {
                    append(&mut response, &doc);
                }
            }
        }
        response
    }
}

fn append(response: &mut Response, doc: &DocumentText) {
    let mut text = String::new();
    let mut scanned = false;
    let mut parts = doc.parts.iter().peekable();
    for (index, line) in doc.text.lines().enumerate() {
        if let Some(part) = parts.next_if(|part| part.first_line as usize == index + 1) {
            scanned = part.source == Some(PartSource::Scan);
        }
        if scanned {
            if text.len() + line.len() + 1 > MAX_TEXT {
                if text.is_empty() {
                    return;
                }
                text.push_str("More scan text is available with zoom.\n");
                break;
            }
            text.push_str(line);
            text.push('\n');
        }
    }
    if text.is_empty() {
        return;
    }
    let field = if response.data["content"].is_string() {
        "content"
    } else {
        "message"
    };
    crate::commands::document::scans::append(
        &mut response.data,
        field,
        aft_documents::SCAN_TEXT_WARNING,
    );
    crate::commands::document::scans::append(&mut response.data, field, text.trim_end());
}
