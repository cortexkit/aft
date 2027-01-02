use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_base::native_stat::NativeStat;
use aft_documents::{process::ScanInput, DocumentReader, DocumentText, Format, PartSource};
use aft_store::ContentKey;

use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests;

const MAX_WAIT: Duration = Duration::from_millis(300);
const MAX_TEXT: usize = 4 * 1024;
const MORE_TEXT: &str = "More scan text is available with zoom.";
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
    req: &RawRequest,
    bytes: Vec<u8>,
    kind: super::ImageKind,
    format: Option<Format>,
    stamp: Option<Stamp>,
) -> Response {
    let text = format.map(|format| start(ctx, format, &bytes, stamp));
    let answer = super::handle_image_media(&req.id, bytes, kind);
    match text {
        Some(text) => text.finish(req, answer),
        None => answer,
    }
}

pub(super) struct Stamp {
    path: PathBuf,
    stat: NativeStat,
}

impl Stamp {
    pub(super) fn verified(
        path: &Path,
        file: &std::fs::File,
        before: Option<NativeStat>,
        size: u64,
    ) -> Option<Self> {
        let stat = before.filter(|stat| stat.size == size)?;
        (NativeStat::read_open_file(file, path).ok().as_ref() == Some(&stat)).then(|| Self {
            path: path.to_path_buf(),
            stat,
        })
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

pub(super) fn start(
    ctx: &AppContext,
    format: Format,
    bytes: &[u8],
    stamp: Option<Stamp>,
) -> Reading {
    let end = (Instant::now() + MAX_WAIT).min(crate::commands::document::deadline());
    let config = ctx.config();
    if bytes.is_empty() || bytes.len() as u64 > format.file_limit() || !config.documents_scans {
        return Reading(None);
    }
    let Some(slot) = Slot::acquire() else {
        return Reading(None);
    };
    let cache = crate::root_cache::cache_root(&config);
    let root = stamp.as_ref().and_then(|_| {
        ctx.canonical_cache_root_opt()
            .or_else(|| config.project_root.clone())
    });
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
            if let Some((stamp, root)) = stamp.zip(root) {
                aft_index::document_list::DocumentList::remember_picture(
                    &cache,
                    &root,
                    &stamp.path,
                    stamp.stat,
                    content,
                    &base,
                );
            }
            let (saved, retry) =
                reader.with_saved_scans_for_open(&cache, content, Arc::clone(&base));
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
                .map(|page| page.number)
                .chain(retry)
                .take(MAX_PAGES)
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
    pub(super) fn finish(self, req: &RawRequest, mut response: Response) -> Response {
        let visible_full_size = req.params["vision_capability"].as_bool() != Some(false)
            && response.data["attachments"][0]["data"].is_string()
            && response.data["attachments"][0]["resized"] == false;
        if response.success && !visible_full_size {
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
            if text.len() + line.len() + 1 > MAX_TEXT - MORE_TEXT.len() {
                text.push_str(MORE_TEXT);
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
