use super::*;
use std::io::Read as _;

// Leave time to plan and serialize the tree after the final filesystem call.
const RETURN_MARGIN: Duration = Duration::from_millis(100);
const SOURCE_RETENTION_BYTES: usize = 40 * 1024 * 1024;

#[cfg(test)]
thread_local! {
    pub(super) static TIMEOUT_DURING_READ_AFTER: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

pub(super) fn deadline() -> Option<Instant> {
    crate::bounded_io::current().and_then(|budget| budget.deadline.checked_sub(RETURN_MARGIN))
}

pub(super) fn near_deadline() -> bool {
    deadline().is_some_and(|at| Instant::now() >= at)
}

#[derive(Default)]
pub(super) struct Reads {
    examined: usize,
    unread: usize,
    retained_bytes: usize,
    prepared: HashMap<PathBuf, (OutlineFileContentStats, bool)>,
    pub(super) cloud_only: HashSet<PathBuf>,
    documents: Option<Arc<document::DocumentSummaries>>,
    pub(super) omitted: usize,
    pub(super) stopped: bool,
    pub(super) sources: HashMap<PathBuf, SmallSource>,
}

pub(super) struct SmallSource {
    pub(super) text: String,
    pub(super) metadata: std::fs::Metadata,
}

impl Reads {
    pub(super) fn new(documents: Arc<document::DocumentSummaries>) -> Self {
        Self {
            documents: Some(documents),
            ..Self::default()
        }
    }

    pub(super) fn admit_leaves(
        &mut self,
        req: &RawRequest,
        ctx: &AppContext,
        discovery: &mut OutlineFileDiscovery,
        listed_files: &HashSet<PathBuf>,
        include_tests: bool,
        skipped_files: &mut Vec<SkippedFile>,
    ) -> Result<(), Box<Response>> {
        let config = ctx.config();
        for file in std::mem::take(&mut discovery.files) {
            let path = Path::new(&file);
            let new_row = !listed_files.contains(path)
                && includes_file(config.project_root.as_deref(), path, include_tests);
            let result = (!near_deadline())
                .then(|| {
                    crate::bounded_io::with_optional_read(|| {
                        ctx.validate_discovered_outline_path(&req.id, req.session(), path)
                            .map_err(Box::new)
                    })
                })
                .flatten();
            match result {
                Some(Ok(_)) => {
                    // Finish each admitted row before starting the next path
                    // check; a slow admission cannot strand all the counts.
                    if new_row {
                        let content = self.read(path, Some(&req.id))?;
                        self.prepared.insert(path.to_path_buf(), content);
                    }
                    discovery.files.push(file);
                }
                Some(Err(response)) if crate::access_policy::closes_path(&response) => {
                    capture::files_problem(false);
                    skipped_files.push(SkippedFile::new(file, "denied_floor"));
                    discovery.ignored_entries += 1;
                }
                Some(Err(response)) => return Err(response),
                None => {
                    // A name from the walk still needs the leaf-policy check.
                    // Account for it without returning an unadmitted name.
                    self.stopped = true;
                    self.omitted += usize::from(new_row);
                }
            }
        }
        Ok(())
    }

    pub(super) fn content(&mut self, path: &Path) -> (OutlineFileContentStats, bool) {
        self.prepared.remove(path).unwrap_or_else(|| {
            // Explicit file targets have already had their reachability probe.
            self.read(path, None).unwrap_or_else(|_| (unknown(), false))
        })
    }

    fn read(
        &mut self,
        path: &Path,
        leaf_request: Option<&str>,
    ) -> Result<(OutlineFileContentStats, bool), Box<Response>> {
        if self.stopped || super::outline_test_deadline(self.examined) || near_deadline() {
            self.stopped = true;
            self.unread += 1;
            return Ok((unknown(), true));
        }
        let at = deadline();
        let retain_source = self.retained_bytes < SOURCE_RETENTION_BYTES
            && detect_language(path).is_some()
            && downloaded_language(path).is_none();
        let leaf_request = leaf_request.map(str::to_owned);
        let documents = self.documents.clone();
        #[cfg(test)]
        let timeout_during_read = TIMEOUT_DURING_READ_AFTER.get() == Some(self.examined);
        let result = crate::bounded_io::with_optional_read(|| {
            crate::bounded_io::run(path, at, move |path| {
                #[cfg(test)]
                if timeout_during_read {
                    if let Some(budget) = crate::bounded_io::current() {
                        crate::bounded_io::check_request_deadline(&path, budget.deadline)?;
                    }
                }
                if leaf_request.is_some()
                    && aft_base::cloud_files::require_local(&path)
                        .is_err_and(|error| aft_base::cloud_files::is_cloud_only_error(&error))
                {
                    aft_base::cloud_files::note_omission(&path);
                    return Ok(Ok((unknown(), None, true)));
                }
                let result = match inspect(
                    &path,
                    at,
                    retain_source,
                    documents.as_deref(),
                    leaf_request.is_some(),
                ) {
                    Ok(content) => Ok(content),
                    Err(error) => {
                        if let Some(id) = leaf_request.filter(|_| {
                            matches!(
                                error.kind(),
                                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
                            )
                        }) {
                            // A leaf whose name can be reached but whose bytes
                            // cannot be read remains a row with an unknown count.
                            crate::bounded_io::probe_access(&id, &path)
                                .map(|()| (unknown(), None))
                                .map_err(Box::new)
                        } else {
                            Ok((unknown(), None))
                        }
                    }
                };
                Ok(result.map(|(stats, source)| (stats, source, false)))
            })
        });
        if result.is_none() {
            self.stopped = true;
            self.unread += 1;
            return Ok((unknown(), true));
        }
        self.examined += 1;
        let (stats, source, cloud_only) = result
            .and_then(Result::ok)
            .unwrap_or_else(|| Ok((unknown(), None, false)))?;
        if cloud_only {
            self.cloud_only.insert(path.to_path_buf());
        }
        if let Some(source) = source
            .filter(|source| self.retained_bytes + source.text.len() <= SOURCE_RETENTION_BYTES)
        {
            self.retained_bytes += source.text.len();
            self.sources.insert(path.to_path_buf(), source);
        }
        Ok((stats, false))
    }

    pub(super) fn disclose(
        &self,
        data: &mut serde_json::Value,
        envelope: &crate::list_envelope::ListEnvelope,
        unchecked_targets: usize,
    ) {
        if let Some(footer) = crate::subc_format::render_envelope_trailer(envelope) {
            let text = data["text"].as_str().unwrap_or_default().trim_end();
            data["text"] = if text.is_empty() {
                footer.clone()
            } else {
                format!("{text}\n\n{footer}")
            }
            .into();
            data["structure_footer"] = footer.into();
        }
        data["deadline_reached"] = true.into();
        data["files_unread"] = (self.unread + self.omitted).into();
        if unchecked_targets > 0 {
            data["targets_unchecked"] = unchecked_targets.into();
        }
        capture::files_analysis_skip(ANALYSIS_INCOMPLETE);
    }
}

pub(super) fn includes_file(project_root: Option<&Path>, path: &Path, include_tests: bool) -> bool {
    include_tests
        || !is_test_file(
            &project_root
                .and_then(|root| relative_path_from_root(path, root))
                .unwrap_or_else(|| path_to_slash(path)),
        )
}

pub(super) fn rows_with_counts(rows: &[OutlineTableRow], entries: &[OutlineFileEntry]) -> usize {
    rows.iter()
        .filter(|row| matches!(row, OutlineTableRow::File(id) if !entries[*id].unread_at_deadline))
        .count()
}

fn unknown() -> OutlineFileContentStats {
    OutlineFileContentStats {
        binary: false,
        lines: None,
        document: None,
    }
}

pub(super) fn outline_file_entry(
    path: &Path,
    display_root: &Path,
    (content, unread_at_deadline): (OutlineFileContentStats, bool),
) -> OutlineFileEntry {
    let rel_path =
        relative_path_from_root(path, display_root).unwrap_or_else(|| path_to_slash(path));
    let ambiguous = crate::parser::downloaded::ambiguous_hdl_path(path);
    let detected_language = if ambiguous {
        None
    } else {
        crate::parser::detect_language_any(path, cfg!(feature = "wasm-grammars"))
    };
    let language = if let Some(summary) = &content.document {
        summary.label()
    } else if content.binary {
        "binary".to_owned()
    } else {
        outline_file_language(path, detected_language).to_owned()
    };
    // Treat hardware description language (HDL) candidates as potential code
    // without claiming a language until the source of a rendered row has been checked.
    let hdl_candidate = ambiguous && !content.binary && downloaded_language(path).is_some();
    let data_doc = content.document.is_some()
        || (!hdl_candidate && is_data_doc_outline_file(path, detected_language));
    OutlineFileEntry {
        path: rel_path,
        language,
        document: content.document,
        symbols: None,
        lines: content.lines,
        absolute_path: path.to_path_buf(),
        data_doc,
        recovery: None,
        parse_failed: false,
        unread_at_deadline,
        cloud_only: false,
    }
}

pub(super) fn inspect(
    path: &Path,
    at: Option<Instant>,
    retain_source: bool,
    documents: Option<&document::DocumentSummaries>,
    discovered: bool,
) -> std::io::Result<(OutlineFileContentStats, Option<SmallSource>)> {
    #[cfg(all(test, unix))]
    crate::bounded_io::tests::note_open(path);
    let (mut file, metadata) = crate::bounded_io::open_walked_content(path, at)?;
    let size = metadata.len();
    let mut sample = [0u8; BINARY_SAMPLE_BYTES];
    // Keep only small sources for the rows that might be expanded. Holding the
    // whole source of every rolled-up file would grow with the size of the tree.
    let sample_size = usize::try_from(size)
        .unwrap_or(usize::MAX)
        .min(sample.len());
    let mut sample_len = 0;
    if let Some(documents) = documents.filter(|_| discovered) {
        let (prefix, document) = documents.discovered(path, &file, &mut sample[..sample_size])?;
        if let Some(document) = document {
            return Ok((document_stats(document), None));
        }
        sample_len = prefix;
    }
    while sample_len < sample_size {
        let read = file.read(&mut sample[sample_len..sample_size])?;
        if read == 0 {
            break;
        }
        sample_len += read;
    }
    let sample = &sample[..sample_len];
    if let Some(documents) = documents.filter(|_| !discovered) {
        use crate::commands::document::Input;
        if let Some(input) = Input::prepare(path, sample, &mut file, Some(size))? {
            return Ok((document_stats(documents.explicit(input)), None));
        }
    }
    if !sample.is_empty() && content_inspector::inspect(sample).is_binary() {
        return Ok((
            OutlineFileContentStats {
                binary: true,
                lines: None,
                document: None,
            },
            None,
        ));
    }
    if size > LINE_COUNT_BYTES {
        return Ok((unknown(), None));
    }
    let mut newline_count = sample.iter().filter(|byte| **byte == b'\n').count();
    let mut total_bytes = sample_len;
    let mut last_byte = sample.last().copied();
    let mut rest = file.take(size.saturating_sub(sample_len as u64));
    let mut buffer = [0; 16 * 1024];
    loop {
        let read = rest.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        newline_count += buffer[..read].iter().filter(|byte| **byte == b'\n').count();
        total_bytes += read;
        last_byte = Some(buffer[read - 1]);
    }
    let lines = newline_count + usize::from(total_bytes > 0 && last_byte != Some(b'\n'));
    let source = (retain_source && total_bytes == sample_len)
        .then(|| {
            std::str::from_utf8(sample).ok().map(|text| SmallSource {
                text: text.into(),
                metadata,
            })
        })
        .flatten();
    Ok((
        OutlineFileContentStats {
            binary: false,
            lines: Some(lines),
            document: None,
        },
        source,
    ))
}

fn document_stats(document: document::DocumentSummary) -> OutlineFileContentStats {
    OutlineFileContentStats {
        binary: false,
        lines: document.lines,
        document: Some(document.summary),
    }
}
