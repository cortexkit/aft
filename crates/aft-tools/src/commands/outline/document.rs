use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use aft_base::native_stat::NativeStat;
use aft_documents::{Format, HEAD_BYTES};
#[cfg(test)]
use aft_index::document_list::DocumentList;
use aft_index::document_list::{source, DocumentSnapshot};

use crate::commands::document::{self, Input, Mode, Opened, Outcome, Summary};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

pub(super) fn outline_named(
    req: &RawRequest,
    ctx: &AppContext,
    path: &Path,
    file: &str,
) -> Option<Response> {
    let input = document::probe_named(path, false, ctx.config().documents_scans)?;
    if matches!(input.format, Format::Unsupported(_)) {
        return input.conversion_response(&crate::root_cache::cache_root(&ctx.config()), &req.id);
    }
    super::capture::single_file();
    let response = document_outline(req, ctx, input, path, file);
    super::capture::single_done(response.data["complete"] == true);
    Some(response)
}

fn document_outline(
    req: &RawRequest,
    ctx: &AppContext,
    input: Input,
    path: &Path,
    file: &str,
) -> Response {
    let config = ctx.config();
    let root = crate::root_cache::cache_root(&config);
    let local_scans = aft_documents::SCANS_SUPPORTED && config.documents_scans;
    let (outcome, scans) = document::scans::with_budget(|| {
        input.resolve_open(
            &root,
            &ctx.storage_dir(),
            document::deadline(),
            local_scans,
            req.session(),
            None,
            |_, retry| retry.iter().copied().collect(),
        )
    });
    let text = match outcome.into_text(&req.id, "outline") {
        Ok(text) => text,
        Err(response) => return response,
    };
    let mut result = document::outline(&text, file, path, local_scans);
    scans.append(&mut result, "text", &text);
    if super::is_http_url(file) {
        result["content_files"] = serde_json::json!([]);
    }
    Response::success(&req.id, result)
}

fn document_outline_row(
    req: &RawRequest,
    ctx: &AppContext,
    input: Input,
    path: &Path,
    label: &str,
) -> (String, bool) {
    let response = document_outline(req, ctx, input, path, label);
    let text = response.data["text"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "{label}\n{}",
                response.data["message"].as_str().unwrap_or_default()
            )
        });
    (text, response.data["complete"] != true)
}

/// Folder discovery may identify a document from its header. It only uses
/// richer details from an existing list entry for the file it just opened.
pub(super) struct DocumentSummaries {
    cache: PathBuf,
    root: Option<PathBuf>,
    list: OnceLock<DocumentSnapshot>,
    scans: bool,
}

pub(super) struct DocumentSummary {
    pub(super) summary: Summary,
    pub(super) lines: Option<usize>,
}

impl DocumentSummary {
    pub(super) fn from_outcome(format: Format, outcome: Outcome) -> Self {
        let lines = match &outcome {
            Outcome::Text(text) => Some(text.text.lines().count()),
            _ => None,
        };
        Self {
            summary: Summary::from_outcome(format, outcome),
            lines,
        }
    }

    fn row(self, label: &str) -> (String, bool) {
        let title = self
            .summary
            .title
            .as_deref()
            .map(|title| format!(" · {title}"))
            .unwrap_or_default();
        (format!("{label}  {}{title}\n", self.summary.label()), false)
    }
}

/// A list's folder is spelled as Windows resolves it (`\\?\C:\...`), while an
/// outline walks the folder as the caller wrote it.
fn below(root: &Path, path: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    let root = &crate::path_identity::normalize_path(root);
    #[cfg(windows)]
    let path = &crate::path_identity::normalize_path(path);
    path.strip_prefix(root).ok().map(Path::to_path_buf)
}

impl DocumentSummaries {
    pub(super) fn new(ctx: &AppContext) -> Arc<Self> {
        Arc::new(Self {
            cache: crate::root_cache::cache_root(&ctx.config()),
            root: ctx.canonical_cache_root_opt(),
            list: OnceLock::new(),
            scans: ctx.config().documents_scans,
        })
    }

    pub(super) fn explicit(&self, input: Input) -> DocumentSummary {
        DocumentSummary::from_outcome(
            input.format,
            input.resolve_with_saved_scans(&self.cache, Mode::Known, self.scans),
        )
    }

    pub(super) fn batch_row(
        self: &Arc<Self>,
        req: &RawRequest,
        ctx: &AppContext,
        path: &Path,
        label: &str,
        discovered: bool,
    ) -> Option<(String, bool)> {
        if discovered {
            self.probe(path).map(|summary| summary.row(label))
        } else {
            document::probe(path, false, self.scans)
                .map(|input| document_outline_row(req, ctx, input, path, label))
        }
    }

    fn probe(self: &Arc<Self>, path: &Path) -> Option<DocumentSummary> {
        let summaries = Arc::clone(self);
        crate::bounded_io::with_optional_read(|| {
            crate::bounded_io::run(path, None, move |path| {
                let opened = Opened::open(&path, false, |_| Ok(()))?;
                let mut sample = [0; HEAD_BYTES];
                summaries
                    .discovered(&path, opened.file(), &mut sample)
                    .map(|(_, summary)| summary)
            })
        })?
        .ok()
        .flatten()
    }

    /// Return the number of prefix bytes consumed even when the file turns out
    /// to be ordinary text, so its original outline can resume on this handle.
    pub(super) fn discovered(
        &self,
        path: &Path,
        mut file: &File,
        sample: &mut [u8],
    ) -> io::Result<(usize, Option<DocumentSummary>)> {
        let max = sample.len().min(HEAD_BYTES);
        let mut len = 0;
        while len < max {
            let read = file.read(&mut sample[len..max])?;
            if read == 0 {
                break;
            }
            len += read;
        }
        let Some(format) = Format::detect_candidate(path, &sample[..len], self.scans) else {
            return Ok((len, None));
        };
        let outcome = self
            .root
            .as_ref()
            .and_then(|root| {
                let relative = below(root, path)?;
                let list = self
                    .list
                    .get_or_init(|| DocumentSnapshot::load(&self.cache, root));
                let stamp = NativeStat::read_open_file(file, path).ok()?;
                match source::known(&self.cache, &list.known(&relative, &stamp)?, self.scans) {
                    Some(source::Outcome::Text(text)) if text.format == format => {
                        Some(Outcome::Text(text))
                    }
                    _ => None,
                }
            })
            .unwrap_or(Outcome::Pending);
        Ok((len, Some(DocumentSummary::from_outcome(format, outcome))))
    }
}

#[cfg(test)]
mod tests {
    use std::io::Seek;

    use aft_documents::{DocumentReader, Locator, PartKind, TextBuilder};
    use aft_index::document_list::DocumentIdentity;
    use aft_store::ContentKey;

    use super::*;

    #[test]
    fn document_outline_discovery_reads_only_the_header_even_with_saved_text() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path().canonicalize().unwrap();
        let cache_dir = tempfile::tempdir().unwrap();
        let cache = cache_dir.path().to_path_buf();
        let contents = [b"%PDF-1.7\n".as_slice(), &vec![b'x'; 1024 * 1024]].concat();
        let listed = root.join("listed.pdf");
        let unlisted = root.join("unlisted.pdf");
        std::fs::write(&listed, &contents).unwrap();
        std::fs::write(&unlisted, &contents).unwrap();
        let key = ContentKey::of(&contents);
        let mut builder = TextBuilder::new(1_024);
        for number in [1, 2] {
            builder.begin(
                PartKind::Page,
                format!("page {number}"),
                None,
                1,
                Locator::Page { number },
            );
            builder.line("Test page.");
        }
        DocumentReader::global().keep_for_test(
            &cache,
            key,
            builder.finish(Format::Pdf, Some("Fixture".into())),
        );
        let mut list = DocumentList::default();
        let stamp = NativeStat::read(&listed).unwrap();
        list.insert(
            "listed.pdf".into(),
            stamp.clone(),
            DocumentIdentity::from_content(Format::Pdf, key, None),
        );
        list.publish(&cache, &root).unwrap();
        let summaries = DocumentSummaries {
            cache,
            root: Some(root),
            list: OnceLock::new(),
            scans: false,
        };

        for (path, expected) in [
            (listed, stamp.reuse_supported.then_some(2)),
            (unlisted, None),
        ] {
            let mut file = File::open(&path).unwrap();
            let (read, summary) = summaries.discovered(&path, &file, &mut [0; 4096]).unwrap();
            assert_eq!(read, HEAD_BYTES);
            assert_eq!(file.stream_position().unwrap(), HEAD_BYTES as u64);
            let summary = summary.unwrap().summary;
            assert_eq!(summary.format, Format::Pdf);
            assert_eq!(summary.parts, expected);
            assert_eq!(summary.title.as_deref(), expected.map(|_| "Fixture"));
        }
    }
}
