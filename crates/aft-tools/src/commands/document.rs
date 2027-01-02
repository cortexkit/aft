//! Extract text only from an opened file supplied by the calling tool.

pub(super) mod cells;
mod render;
pub(super) mod scans;
#[cfg(test)]
mod tests;

pub(super) use render::{
    bounded_label, count_label, gaps_line, outline, zoom, zoom_lines, zoom_range, Summary,
};

use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aft_base::file_identity::FileIdentity;
use aft_documents::{
    DocumentError, DocumentReader, DocumentText, Format, UnsupportedProbe, HEAD_BYTES,
};
use aft_store::ContentKey;

use crate::protocol::Response;

pub(crate) fn deadline() -> Instant {
    let now = Instant::now();
    let ceiling = now + Duration::from_secs(20);
    let ceiling = aft_base::work_deadline::current().map_or(ceiling, |at| {
        at.checked_sub(Duration::from_millis(100))
            .unwrap_or(now)
            .min(ceiling)
    });
    crate::bounded_io::current().map_or(ceiling, |budget| {
        budget
            .deadline_before_reply(Duration::from_millis(500))
            .min(ceiling)
    })
}

pub(super) fn head(file: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut head = Vec::with_capacity(HEAD_BYTES);
    file.take(HEAD_BYTES as u64).read_to_end(&mut head)?;
    Ok(head)
}

pub(crate) struct Input {
    pub format: Format,
    pub bytes: Vec<u8>,
    pub size: u64,
    pub(super) oversized: bool,
}

impl Input {
    /// `prefix` is what the caller already read from this handle; `file` starts
    /// immediately after it. Use the same bytes for the key and for extraction,
    /// so a concurrent write cannot make us cache text under the wrong key.
    pub(crate) fn prepare(
        path: &Path,
        prefix: &[u8],
        file: &mut impl Read,
        size: Option<u64>,
    ) -> io::Result<Option<Self>> {
        Self::prepare_if(path, prefix, file, size, |format| !format.is_picture())
    }

    pub(super) fn prepare_if(
        path: &Path,
        prefix: &[u8],
        file: &mut impl Read,
        size: Option<u64>,
        admit: impl FnOnce(Format) -> bool,
    ) -> io::Result<Option<Self>> {
        let Some(format) =
            Format::detect_candidate(path, &prefix[..prefix.len().min(HEAD_BYTES)], true)
                .filter(|format| admit(*format))
        else {
            return Ok(None);
        };
        Self::collect(format, prefix, file, size).map(Some)
    }

    pub(super) fn prepare_unsupported(
        path: &Path,
        prefix: &[u8],
        file: &mut impl Read,
        size: Option<u64>,
    ) -> io::Result<Option<Self>> {
        let Some(probe) = UnsupportedProbe::from_head(path, prefix) else {
            return Ok(None);
        };
        Self::collect(Format::Unsupported(probe), prefix, file, size).map(Some)
    }

    fn collect(
        format: Format,
        prefix: &[u8],
        file: &mut impl Read,
        size: Option<u64>,
    ) -> io::Result<Self> {
        let limit = format.file_limit();
        if let Some(size) = size.filter(|size| *size > limit) {
            return Ok(Self {
                format,
                size,
                bytes: Vec::new(),
                oversized: true,
            });
        }
        let mut bytes = prefix.to_vec();
        file.take(limit.saturating_sub(bytes.len() as u64) + 1)
            .read_to_end(&mut bytes)?;
        let size = bytes.len() as u64;
        Ok(Self {
            format,
            bytes,
            size,
            oversized: size > limit,
        })
    }

    pub(super) fn conversion_response(self, cache: &Path, id: &str) -> Option<Response> {
        match self.resolve(cache, Mode::Read(deadline())) {
            Outcome::Error(error @ DocumentError::NeedsConversion { .. }) => Some(Response::error(
                id,
                "document_unreadable",
                error.to_string(),
            )),
            _ => None,
        }
    }

    pub(crate) fn resolve(self, root: &Path, mode: Mode) -> Outcome {
        self.resolve_with_saved_scans(root, mode, false)
    }

    pub(crate) fn resolve_with_saved_scans(self, root: &Path, mode: Mode, scans: bool) -> Outcome {
        self.resolve_observing_native(root, mode, scans, |_, _| {})
    }

    pub(crate) fn resolve_observing_native(
        self,
        root: &Path,
        mode: Mode,
        scans: bool,
        observe_native: impl FnOnce(ContentKey, &DocumentText),
    ) -> Outcome {
        if self.oversized {
            return Outcome::Error(DocumentError::FileTooLarge {
                limit: self.format.file_limit(),
            });
        }
        let reader = DocumentReader::global();
        let content = ContentKey::of(&self.bytes);
        let outcome = resolve_base(root, self.format, content, mode, || self.bytes);
        if let Outcome::Text(text) = outcome {
            observe_native(content, &text);
            Outcome::Text(if scans {
                reader.with_saved_scans(root, content, text)
            } else {
                text
            })
        } else {
            outcome
        }
    }
}

fn resolve_base(
    root: &Path,
    format: Format,
    content: ContentKey,
    mode: Mode,
    bytes: impl FnOnce() -> Vec<u8>,
) -> Outcome {
    let reader = DocumentReader::global();
    match reader.known(root, format, &content) {
        Some(Ok(text)) => Outcome::Text(text),
        Some(Err(error)) => Outcome::Error(error),
        None => match mode {
            Mode::Known => Outcome::Pending,
            Mode::Read(deadline) => match reader.read(root, format, content, bytes(), deadline) {
                Ok(Some(text)) => Outcome::Text(text),
                Ok(None) => Outcome::Pending,
                Err(error) => Outcome::Error(error),
            },
        },
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Mode {
    Known,
    Read(Instant),
}

#[derive(Clone)]
pub(crate) enum Outcome {
    Text(Arc<DocumentText>),
    Pending,
    Error(DocumentError),
}

impl Outcome {
    pub(super) fn into_text(self, id: &str, tool: &str) -> Result<Arc<DocumentText>, Response> {
        match self {
            Self::Text(text) => Ok(text),
            Self::Pending => Err(Response::success(
                id,
                serde_json::json!({
                    "content": pending_sentence(tool),
                    "text": pending_sentence(tool),
                    "document_pending": true,
                    "complete": false,
                }),
            )),
            Self::Error(error) => Err(Response::error(
                id,
                "document_unreadable",
                error.to_string(),
            )),
        }
    }
}

pub(crate) fn pending_sentence(tool: &str) -> String {
    format!("This document is still being read. Ask {tool} again to see the result.")
}

/// A checked handle with its stat, before inspecting any bytes. Callers with
/// a saved fingerprint can compare it before deciding whether to read.
pub(crate) struct Opened {
    path: PathBuf,
    file: File,
    metadata: Metadata,
}

impl Opened {
    /// Apply the tool's access rules, then open a regular file. Run this and
    /// `prepare` inside a bounded I/O operation for network and provider paths.
    /// With `allow_cloud: false`, a cloud-only file returns the shared error
    /// recognized by `aft_base::cloud_files::is_cloud_only_error`.
    pub(crate) fn open(
        path: &Path,
        allow_cloud: bool,
        check_access: impl FnOnce(&Path) -> io::Result<()>,
    ) -> io::Result<Self> {
        check_access(path)?;
        if !allow_cloud {
            aft_base::cloud_files::require_local_for_search(path)?;
        }
        let file = crate::task_temp_reads::open(path)?;
        let metadata = file.metadata()?;
        Ok(Self::from_file(path, file, metadata))
    }

    /// Wrap a handle already opened under the tool's access rules. The stat
    /// must come from the handle, not a second lookup of its name.
    pub(crate) fn from_file(path: &Path, file: File, metadata: Metadata) -> Self {
        Self {
            path: path.to_path_buf(),
            file,
            metadata,
        }
    }

    pub(crate) fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// The same open handle that supplies the metadata and the extraction.
    pub(crate) fn file(&self) -> &File {
        &self.file
    }

    #[allow(dead_code, reason = "Used for stat-only checks by document search")]
    pub(crate) fn identity(&self) -> FileIdentity {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            FileIdentity::Known {
                volume: self.metadata.dev(),
                index: self.metadata.ino(),
            }
        }
        #[cfg(not(unix))]
        FileIdentity::of_file(self.file())
    }

    /// Returns `Ok(None)` when the bytes and name don't identify a document,
    /// for example a `.pdf` file with no PDF signature.
    pub(crate) fn prepare(&self) -> io::Result<Option<Input>> {
        self.prepare_for(false, false)
    }

    fn prepare_for(&self, named: bool, scans: bool) -> io::Result<Option<Input>> {
        let mut file = self.file();
        let prefix = head(&mut file)?;
        let size = Some(self.metadata().len());
        let input = Input::prepare_if(&self.path, &prefix, &mut file, size, |format| {
            scans || !format.is_picture()
        })?;
        if named && input.is_none() {
            return Input::prepare_unsupported(&self.path, &prefix, &mut file, size);
        }
        Ok(input)
    }
}

/// A bounded open for outline and zoom, after they have authorized the path.
/// If the probe fails before recognizing a format, the original tool still
/// gets to handle that path, including any access or deadline refusal.
pub(super) fn probe(path: &Path, allow_cloud: bool, scans: bool) -> Option<Input> {
    probe_for(path, allow_cloud, false, scans)
}

pub(super) fn probe_named(path: &Path, allow_cloud: bool, scans: bool) -> Option<Input> {
    probe_for(path, allow_cloud, true, scans)
}

fn probe_for(path: &Path, allow_cloud: bool, named: bool, scans: bool) -> Option<Input> {
    crate::bounded_io::with_optional_read(|| {
        crate::bounded_io::run(path, None, move |path| {
            Opened::open(&path, allow_cloud, |_| Ok(()))?.prepare_for(named, scans)
        })
    })?
    .ok()
    .flatten()
}
