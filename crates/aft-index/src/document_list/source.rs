use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use aft_base::native_stat::NativeStat;
use aft_documents::{DocumentError, DocumentReader, DocumentText, Format, HEAD_BYTES};
use aft_store::ContentKey;

use super::DocumentIdentity;

/// A checked source and the evidence of the file that was opened, not of a
/// later lookup by name. No content is read by this stage.
pub struct OpenDocument {
    file: File,
    pub stamp: Option<NativeStat>,
    size: u64,
}

impl OpenDocument {
    pub fn from_open_file(file: File, path: &Path) -> io::Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        aft_base::cloud_files::require_local_metadata(path, &metadata)?;
        Ok(Self {
            stamp: NativeStat::read_open_file(&file, path).ok(),
            size: metadata.len(),
            file,
        })
    }

    /// Open an already resolved, admitted search candidate without hydrating
    /// cloud-only files. The foreground and background both use this last
    /// content gate in addition to their own path admission.
    pub fn open_search(path: &Path, deadline: Instant) -> io::Result<Self> {
        aft_base::cloud_files::require_local(path)?;
        aft_base::bounded_io::run(path, Some(deadline), |path| {
            let file = aft_base::project_content::open(&path)?;
            Self::from_open_file(file, &path)
        })
    }

    pub fn prepare(mut self, path: &Path, cache: &Path, deadline: Instant) -> io::Result<Prepared> {
        let cache = cache.to_path_buf();
        aft_base::bounded_io::run(path, Some(deadline), move |path| {
            let mut bytes = Vec::new();
            (&mut self.file)
                .take(HEAD_BYTES as u64)
                .read_to_end(&mut bytes)?;
            let Some(format) = Format::detect_candidate(&path, &bytes, true) else {
                return Ok(Prepared::NotDocument);
            };
            let limit = format.file_limit();
            if self.size > limit {
                return Ok(Prepared::Refused(
                    format,
                    DocumentError::FileTooLarge { limit },
                ));
            }
            (&mut self.file)
                .take(self.size.saturating_sub(bytes.len() as u64))
                .read_to_end(&mut bytes)?;
            if bytes.len() as u64 != self.size
                || self.stamp.as_ref().is_some_and(|stamp| {
                    NativeStat::read_open_file(&self.file, &path).as_ref().ok() != Some(stamp)
                })
            {
                return Err(io::Error::other("document changed while it was read"));
            }
            let content = ContentKey::of(&bytes);
            let known = DocumentReader::global().known(&cache, format, &content);
            Ok(Prepared::Document {
                format,
                content,
                bytes,
                known,
            })
        })
    }
}

pub enum Prepared {
    NotDocument,
    Refused(Format, DocumentError),
    Document {
        format: Format,
        content: ContentKey,
        bytes: Vec<u8>,
        known: Option<Result<Arc<DocumentText>, DocumentError>>,
    },
}

impl Prepared {
    /// Search only saved layers unless this call expressly selected pictures.
    /// The budget is debited on a cache miss, not on reuse of a finished scan.
    pub fn search_picture(
        self,
        cache: &Path,
        deadline: Instant,
        _model_storage: &Path,
        remaining: &mut usize,
    ) -> (Outcome, Option<DocumentIdentity>) {
        let (format, content, bytes, known) = match self {
            Self::Document {
                format,
                content,
                bytes,
                known,
            } if format.is_picture() => (format, content, bytes, known),
            Self::Refused(format, reason) => {
                return (
                    Outcome::Failed(reason.clone()),
                    Some(DocumentIdentity::refuse(format, reason)),
                )
            }
            _ => return (Outcome::NotDocument, None),
        };
        let reader = DocumentReader::global();
        let mut start = false;
        let outcome = match known {
            Some(known) => known,
            None if *remaining == 0 || Instant::now() >= deadline => {
                return (Outcome::Pending, None)
            }
            None => {
                *remaining -= 1;
                start = true;
                match reader.read(cache, format, content, bytes.clone(), deadline) {
                    Ok(Some(base)) => Ok(base),
                    Ok(None) => return (Outcome::Pending, None),
                    Err(error) => Err(error),
                }
            }
        };
        let base = match outcome {
            Ok(base) => base,
            Err(error) => {
                let identity = (!matches!(error, DocumentError::ReaderEnded { .. }))
                    .then(|| DocumentIdentity::from_content(format, content, Some(error.clone())));
                return (Outcome::Failed(error), identity);
            }
        };
        let identity = DocumentIdentity::from_content(format, content, None).with_text(&base);
        let mut text = reader.with_saved_scans(cache, content, Arc::clone(&base));
        if !start
            && *remaining > 0
            && text.scan_candidates().next().is_some()
            && Instant::now() < deadline
        {
            *remaining -= 1;
            start = true;
        }
        if start {
            loop {
                let Some(page) = text.scan_candidates().next().map(|page| page.number) else {
                    break;
                };
                let Some(scanned) = reader.read_scan(aft_documents::process::ScanInput {
                    root: cache,
                    content,
                    bytes: &bytes,
                    base: Arc::clone(&base),
                    page,
                    idle: false,
                    deadline,
                    #[cfg(any(target_os = "linux", windows))]
                    prepare: crate::scan_models::prepare,
                    #[cfg(any(target_os = "linux", windows))]
                    model_storage: _model_storage,
                }) else {
                    break;
                };
                text = scanned;
                if text
                    .scan_candidates()
                    .any(|candidate| candidate.number == page)
                {
                    break;
                }
            }
        }
        (Outcome::Text(text), Some(identity))
    }

    pub(crate) fn scan_one(
        &mut self,
        cache: &Path,
        _model_storage: &Path,
        deadline: Instant,
    ) -> IdleScan {
        let Self::Document {
            format,
            content,
            bytes,
            known,
        } = self
        else {
            return IdleScan::Done;
        };
        if !format.supports_scans() {
            return IdleScan::Done;
        }
        let reader = DocumentReader::global();
        let base = match known {
            Some(Ok(base)) => Arc::clone(base),
            Some(Err(_)) => return IdleScan::Done,
            None if format.is_picture() => {
                match reader.read(cache, *format, *content, bytes.clone(), deadline) {
                    Ok(Some(base)) => {
                        *known = Some(Ok(Arc::clone(&base)));
                        base
                    }
                    Ok(None) => return IdleScan::Wait,
                    Err(error) => {
                        *known = Some(Err(error));
                        return IdleScan::Done;
                    }
                }
            }
            None => return IdleScan::Done,
        };
        if base.picture_long_side.is_some_and(|side| side < 600) {
            return IdleScan::Done;
        }
        let text = reader.with_saved_scans(cache, *content, Arc::clone(&base));
        let Some(page) = text.scan_candidates().next().map(|page| page.number) else {
            return IdleScan::Done;
        };
        match reader.read_scan(aft_documents::process::ScanInput {
            root: cache,
            content: *content,
            bytes,
            base: Arc::clone(&base),
            page,
            idle: true,
            deadline,
            #[cfg(any(target_os = "linux", windows))]
            prepare: crate::scan_models::prepare,
            #[cfg(any(target_os = "linux", windows))]
            model_storage: _model_storage,
        }) {
            Some(_) => {
                let saved = reader.with_saved_scans(cache, *content, base);
                let mut remaining = saved.scan_candidates().peekable();
                if remaining.peek().is_some() && !remaining.any(|p| p.number == page) {
                    IdleScan::More
                } else {
                    // A read-only cache must not restart this same page forever.
                    IdleScan::Done
                }
            }
            None => IdleScan::Wait,
        }
    }

    /// Run at most one extraction at a time in each caller. At the deadline the
    /// reader may finish the one in progress and publish its text to the cache.
    pub fn extract(self, cache: &Path, deadline: Instant) -> Option<DocumentIdentity> {
        match self {
            Self::NotDocument => Some(DocumentIdentity::NotDocument),
            Self::Refused(format, reason) => Some(DocumentIdentity::refuse(format, reason)),
            Self::Document {
                format,
                content,
                bytes,
                known,
            } => {
                let reader = DocumentReader::global();
                let answer = match known {
                    Some(known) => known,
                    None if Instant::now() >= deadline => return None,
                    None => match reader.read(cache, format, content, bytes, deadline) {
                        Ok(Some(text)) => Ok(text),
                        Ok(None) => return None,
                        // A reader launch failure says nothing about the document.
                        // Do not turn it into a refusal for all future calls.
                        Err(DocumentError::ReaderEnded { .. }) => {
                            reader.known(cache, format, &content)?
                        }
                        Err(error) => Err(error),
                    },
                };
                Some(match answer {
                    Ok(text) => {
                        DocumentIdentity::from_content(format, content, None).with_text(&text)
                    }
                    // Reader exits expire with their saved result, not with the file stamp.
                    Err(DocumentError::ReaderEnded { .. }) => {
                        DocumentIdentity::from_content(format, content, None)
                    }
                    Err(error) => DocumentIdentity::from_content(format, content, Some(error)),
                })
            }
        }
    }
}

pub(crate) enum IdleScan {
    Done,
    More,
    Wait,
}

pub enum Outcome {
    NotDocument,
    Text(Arc<DocumentText>),
    Pending,
    Failed(DocumentError),
}

/// A checked read may also supply the evidence to reuse its result on a later call.
pub struct ReadOutcome {
    pub answer: Outcome,
    pub remembered: Option<(NativeStat, DocumentIdentity)>,
}

/// A note is admitted by the same final open as an extracted document. Keep
/// its original source lines; a file with a text extension is not necessarily UTF-8.
pub fn read_note(path: &Path, deadline: Instant) -> io::Result<String> {
    read_note_with_stamp(path, deadline).map(|(text, _)| text)
}

pub(crate) fn read_note_with_stamp(
    path: &Path,
    deadline: Instant,
) -> io::Result<(String, Option<NativeStat>)> {
    let mut source = OpenDocument::open_search(path, deadline)?;
    aft_base::bounded_io::run(path, Some(deadline), move |path| {
        const MAX_NOTE_BYTES: u64 = 10 << 20;
        if source.size > MAX_NOTE_BYTES {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
        let mut bytes = Vec::new();
        (&mut source.file)
            .take(source.size + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 != source.size
            || source.stamp.as_ref().is_some_and(|stamp| {
                NativeStat::read_open_file(&source.file, &path)
                    .as_ref()
                    .ok()
                    != Some(stamp)
            })
            || bytes.contains(&0)
        {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        let text =
            String::from_utf8(bytes).map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        Ok((text.replace("\r\n", "\n"), source.stamp))
    })
}

/// The caller has just admitted and opened the original file. Only now can
/// its unchanged stamp stand in for reading and hashing the bytes again.
pub fn known(cache: &Path, identity: &DocumentIdentity, scans: bool) -> Option<Outcome> {
    match identity {
        DocumentIdentity::NotDocument => Some(Outcome::NotDocument),
        DocumentIdentity::Document {
            format,
            content,
            failure,
            ..
        } => {
            if format.is_picture() && !scans {
                return Some(Outcome::NotDocument);
            }
            if let Some(reason) = failure {
                return Some(Outcome::Failed(reason.clone()));
            }
            let key = DocumentIdentity::content_key((*content)?);
            let reader = DocumentReader::global();
            reader
                .known(cache, *format, &key)
                .map(|result| match result {
                    Ok(text) if scans => Outcome::Text(reader.with_saved_scans(cache, key, text)),
                    Ok(text) => Outcome::Text(text),
                    Err(error) => Outcome::Failed(error),
                })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_fill_does_not_save_unfinished_extraction_as_a_failure() {
        let cache = tempfile::tempdir().unwrap();
        let input = Prepared::Document {
            format: Format::Word,
            content: ContentKey::of(b"synthetic"),
            bytes: b"synthetic".to_vec(),
            known: None,
        };
        assert!(input.extract(cache.path(), Instant::now()).is_none());
    }
}
