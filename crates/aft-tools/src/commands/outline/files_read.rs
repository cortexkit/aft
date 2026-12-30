use super::*;

// Leave time to plan and serialize the tree after the final filesystem call.
const RETURN_MARGIN: Duration = Duration::from_millis(100);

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
    pub(super) omitted: usize,
    pub(super) stopped: bool,
    pub(super) sources: HashMap<PathBuf, SmallSource>,
}

pub(super) struct SmallSource {
    pub(super) text: String,
    pub(super) metadata: std::fs::Metadata,
}

impl Reads {
    pub(super) fn read(&mut self, path: &Path) -> (OutlineFileContentStats, bool) {
        if super::outline_test_deadline(self.examined) || near_deadline() {
            self.stopped = true;
            self.unread += 1;
            return (unknown(), true);
        }
        let at = deadline();
        let retain_source = detect_language(path).is_some() && downloaded_language(path).is_none();
        let result = crate::bounded_io::with_optional_read(|| {
            crate::bounded_io::run(path, at, move |path| inspect(&path, at, retain_source))
        });
        if result.is_none() && near_deadline() {
            self.stopped = true;
            self.unread += 1;
            return (unknown(), true);
        }
        self.examined += 1;
        let (stats, source) = result
            .and_then(Result::ok)
            .unwrap_or_else(|| (unknown(), None));
        if let Some(source) = source {
            self.sources.insert(path.to_path_buf(), source);
        }
        (stats, false)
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

pub(super) fn rows_with_counts(rows: &[OutlineTableRow], entries: &[OutlineFileEntry]) -> usize {
    rows.iter()
        .filter(|row| matches!(row, OutlineTableRow::File(id) if !entries[*id].unread_at_deadline))
        .count()
}

fn unknown() -> OutlineFileContentStats {
    OutlineFileContentStats {
        binary: false,
        lines: None,
    }
}

pub(super) fn inspect(
    path: &Path,
    at: Option<Instant>,
    retain_source: bool,
) -> std::io::Result<(OutlineFileContentStats, Option<SmallSource>)> {
    #[cfg(all(test, unix))]
    crate::bounded_io::tests::note_open(path);
    let (mut file, metadata) = crate::bounded_io::open_walked_content(path, at)?;
    let size = metadata.len();
    let mut sample = [0u8; BINARY_SAMPLE_BYTES];
    let mut sample_len = 0;
    // Keep only small sources for the rows that might be expanded. Holding the
    // whole source of every rolled-up file would grow with the size of the tree.
    let sample_size = sample.len().min(size as usize);
    while sample_len < sample_size {
        let read = file.read(&mut sample[sample_len..sample_size])?;
        if read == 0 {
            break;
        }
        sample_len += read;
    }
    let sample = &sample[..sample_len];
    if !sample.is_empty() && content_inspector::inspect(sample).is_binary() {
        return Ok((
            OutlineFileContentStats {
                binary: true,
                lines: None,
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
        },
        source,
    ))
}
