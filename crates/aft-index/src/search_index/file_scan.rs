//! The parallel pattern scan over a given list of files, shared by the search
//! that takes its files from a trigram index and the search of a project
//! that has none.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Instant, SystemTime};

use rayon::prelude::*;

use super::{
    decompose_grep_pattern, io_error_means_missing_on_disk, is_binary_bytes,
    matching_lines_in_content, matching_lines_streamed, GrepExaminationLimits, GrepFileCollection,
    GrepFileMatches, GrepMatch, IndexStatus, SearchMatcher,
};
use crate::pattern_compile::CompiledPattern;

/// A grep input the way its scan will read it.
pub(crate) enum GrepFileRead {
    /// The whole file.
    Whole(Vec<u8>),
    /// A large text file to read in steps.
    Large(LargeGrepFile),
}

/// A large grep input opened through the grep opener, its first bytes read.
pub(crate) struct LargeGrepFile {
    pub(crate) reader: crate::bounded_io::Reader,
    /// The bytes the binary check read; the scan starts with them.
    pub(crate) head: Vec<u8>,
}

/// Open a grep input and check its first 1,024 bytes for binary data before
/// reserving the rest of the file. A text file is then read whole, except
/// that one whose size at open is a large read, when `stream` says the scan
/// can read it in steps, is returned open instead. Admission, the binary
/// check and the deadline are the same either way.
pub(crate) fn open_grep_file(
    path: &Path,
    deadline: Option<Instant>,
    authorized_task_artifact: bool,
    site: crate::large_read::Site,
    stream: impl FnOnce() -> bool,
) -> std::io::Result<GrepFileRead> {
    open_grep_file_after_open(
        path,
        deadline,
        authorized_task_artifact,
        site,
        stream,
        || {},
        false,
    )
}

pub(crate) fn open_named_grep_file(
    path: &Path,
    deadline: Option<Instant>,
    authorized_task_artifact: bool,
    site: crate::large_read::Site,
    stream: impl FnOnce() -> bool,
) -> std::io::Result<GrepFileRead> {
    open_grep_file_after_open(
        path,
        deadline,
        authorized_task_artifact,
        site,
        stream,
        || {},
        true,
    )
}

#[derive(Debug)]
struct BinaryGrepInput;

impl std::fmt::Display for BinaryGrepInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("binary grep input")
    }
}

impl std::error::Error for BinaryGrepInput {}

pub(crate) fn is_binary_grep_input(error: &std::io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|cause| cause.is::<BinaryGrepInput>())
}

pub(super) fn open_grep_file_after_open(
    path: &Path,
    deadline: Option<Instant>,
    authorized_task_artifact: bool,
    site: crate::large_read::Site,
    stream: impl FnOnce() -> bool,
    after_open: impl FnOnce(),
    named: bool,
) -> std::io::Result<GrepFileRead> {
    let mut reader = if named || authorized_task_artifact {
        crate::project_content::reader_bounded(path, deadline, authorized_task_artifact)?
    } else {
        crate::project_content::reader_bounded_local(path, deadline)?
    };
    after_open();
    let sniff_bytes = reader.size_at_open().min(aft_documents::HEAD_BYTES as u64) as usize;
    let prefix = reader.chunk(Vec::new(), sniff_bytes)?;
    #[cfg(test)]
    container_tests::record_bytes(prefix.len());
    // Broad grep handles extracted document text separately. An actual
    // container is not raw text, even if its first block contains no NUL.
    // A plain text file with the same suffix remains eligible.
    let container = !named
        && !authorized_task_artifact
        && aft_documents::Format::from_name(path).is_some_and(|format| !format.is_mail())
        && aft_documents::Format::detect(path, &prefix).is_some_and(|format| !format.is_mail());
    if container
        || crate::zero_gaps::binary_prefix(&prefix, prefix.len() as u64 == reader.size_at_open())
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            BinaryGrepInput,
        ));
    }
    if prefix.len() < aft_documents::HEAD_BYTES {
        return Ok(GrepFileRead::Whole(prefix));
    }
    if crate::large_read::is_large(reader.size_at_open()) && stream() {
        return Ok(GrepFileRead::Large(LargeGrepFile {
            reader,
            head: prefix,
        }));
    }
    crate::large_read::allow_whole(site, path, reader.size_at_open())?;
    // Bound the small branch too: a log can grow after its descriptor opens.
    let remaining = reader.size_at_open().saturating_sub(prefix.len() as u64) as usize;
    #[cfg(test)]
    let prefix_bytes = prefix.len();
    let bytes = reader.append(prefix, remaining)?;
    #[cfg(test)]
    container_tests::record_bytes(bytes.len().saturating_sub(prefix_bytes));
    Ok(GrepFileRead::Whole(bytes))
}

#[cfg(test)]
mod container_tests;

/// What [`scan_files`] found and how far it got.
#[derive(Debug, Default)]
#[doc(hidden)]
pub struct FileScan {
    /// Files with at least one match, in the order given.
    pub files: Vec<GrepFileMatches>,
    /// Files the scan finished with, a failed read included.
    pub files_examined: usize,
    /// Text files read to the end and checked against the pattern.
    pub files_searched: usize,
    /// Files whose bytes are binary, so no line of them can match.
    pub binary_files: usize,
    pub missing_on_disk: usize,
    /// The time budget or a cancellation left files unread.
    pub stopped_early: bool,
}

/// Every matching line in `files` (path and modification time), read in
/// parallel. `limits.budget` bounds the time; `limits.max_files` is for the
/// caller to apply.
#[doc(hidden)]
pub fn scan_files(
    pattern: &CompiledPattern,
    files: &[(&Path, SystemTime)],
    limits: GrepExaminationLimits,
    keep_past_limit: &(dyn Fn(&GrepMatch) -> bool + Sync),
) -> FileScan {
    scan_files_with_skips(pattern, files, limits, keep_past_limit, &|_| {})
}

/// Report each candidate the scan could not verify, other than binary files,
/// which are outside the text corpus. Called from the scan's workers.
#[doc(hidden)]
pub fn scan_files_with_skips(
    pattern: &CompiledPattern,
    files: &[(&Path, SystemTime)],
    limits: GrepExaminationLimits,
    keep_past_limit: &(dyn Fn(&GrepMatch) -> bool + Sync),
    skipped: &(dyn Fn(&Path) + Sync),
) -> FileScan {
    let matcher = match pattern {
        CompiledPattern::Literal(literal) => SearchMatcher::Literal(literal.clone()),
        CompiledPattern::Regex { compiled, .. } => SearchMatcher::Regex(compiled.clone()),
    };
    let job_cancellation = crate::executor::current_job_cancellation();
    let started = Instant::now();
    let stopped_early = AtomicBool::new(false);
    let io_budget = crate::bounded_io::capture();
    let alloc_label = crate::alloc_trace::carry();
    let files_examined = AtomicUsize::new(0);
    let files_searched = AtomicUsize::new(0);
    let binary_files = AtomicUsize::new(0);
    let missing_on_disk = AtomicUsize::new(0);
    // Rayon tasks run on other threads, where the request's file set is
    // not current: take it here and hand it to them.
    let request_files = crate::search_state::request_files::current();
    let request_files = request_files.as_deref();
    let matched: Vec<GrepFileMatches> = files
        .par_iter()
        .map_init(
            || {
                (
                    crate::bounded_io::enter(io_budget.clone()),
                    alloc_label.enter(),
                )
            },
            |_scope, &(path, modified)| {
                if started.elapsed() >= limits.budget
                    || job_cancellation
                        .as_ref()
                        .is_some_and(|token| token.cancel_requested_before_commit())
                {
                    stopped_early.store(true, Ordering::Relaxed);
                    skipped(path);
                    return None;
                }
                let deadline = started.checked_add(limits.budget);
                // A large file with a line-local pattern is scanned in
                // steps instead, and the request's file set never keeps
                // it. The set's budget is 32 MiB, so a file of 4 to 32
                // MiB that a whole read would have left there is now
                // read again by any later phase that wants it.
                let mut large = None;
                let fetched =
                    crate::search_state::request_files::read_through(request_files, path, |path| {
                        match open_grep_file(
                            path,
                            deadline,
                            false,
                            crate::large_read::Site::GrepCollect,
                            || matcher.line_matcher().is_some(),
                        )? {
                            GrepFileRead::Whole(bytes) => Ok((bytes, None)),
                            GrepFileRead::Large(opened) => {
                                large = Some(opened);
                                Err(std::io::Error::other("read in steps"))
                            }
                        }
                    });
                if let Some(large) = large {
                    let line_matcher = matcher
                        .line_matcher()
                        .expect("a large grep read is opened only for a line-local pattern");
                    let (matches, matched_lines, end) = matching_lines_streamed(
                        path,
                        large,
                        &line_matcher,
                        limits.max_lines_per_file,
                        keep_past_limit,
                        job_cancellation.as_ref(),
                    );
                    // I/O failures give no rows. A ceiling skip keeps the
                    // earlier, complete lines and discloses the missing tail.
                    files_examined.fetch_add(1, Ordering::Relaxed);
                    match end {
                        Ok(crate::large_read::ScanEnd::Finished) => {
                            files_searched.fetch_add(1, Ordering::Relaxed);
                        }
                        Ok(crate::large_read::ScanEnd::Interrupted(_)) => {
                            stopped_early.store(true, Ordering::Relaxed);
                            skipped(path);
                            return None;
                        }
                        Ok(_) => skipped(path),
                        Err(error) if crate::large_read::is_ceiling_error(&error) => skipped(path),
                        Err(error) => {
                            if error.kind() == std::io::ErrorKind::TimedOut {
                                stopped_early.store(true, Ordering::Relaxed);
                            }
                            if io_error_means_missing_on_disk(&error) {
                                missing_on_disk.fetch_add(1, Ordering::Relaxed);
                            }
                            skipped(path);
                            return None;
                        }
                    }
                    return (matched_lines > 0).then(|| GrepFileMatches {
                        path: path.to_path_buf(),
                        modified,
                        matches,
                        matched_lines,
                    });
                }
                let fetched = match fetched {
                    Err(error) if aft_base::cloud_files::is_cloud_only_error(&error) => {
                        aft_base::cloud_files::note_omission(path);
                        skipped(path);
                        return None;
                    }
                    Ok(fetched) => fetched,
                    Err(error) => {
                        if error.kind() == std::io::ErrorKind::TimedOut {
                            stopped_early.store(true, Ordering::Relaxed);
                        }
                        if io_error_means_missing_on_disk(&error) {
                            missing_on_disk.fetch_add(1, Ordering::Relaxed);
                        }
                        if is_binary_grep_input(&error) {
                            binary_files.fetch_add(1, Ordering::Relaxed);
                        } else {
                            skipped(path);
                        }
                        files_examined.fetch_add(1, Ordering::Relaxed);
                        return None;
                    }
                };
                files_examined.fetch_add(1, Ordering::Relaxed);
                let content = fetched.file.bytes();
                if fetched.fresh {
                    crate::large_read::record_whole(
                        crate::large_read::Site::GrepCollect,
                        content.len(),
                    );
                }
                let release = || {
                    // Read only for this check, and it found nothing:
                    // later phases are not expected to want the file.
                    if let (Some(files), true) = (request_files, fetched.fresh) {
                        files.release(path);
                    }
                };
                if is_binary_bytes(content) {
                    binary_files.fetch_add(1, Ordering::Relaxed);
                    release();
                    return None;
                }
                let (matches, matched_lines) = matching_lines_in_content(
                    path,
                    content,
                    &matcher,
                    limits.max_lines_per_file,
                    keep_past_limit,
                );
                files_searched.fetch_add(1, Ordering::Relaxed);
                if matched_lines == 0 {
                    release();
                }
                (matched_lines > 0).then(|| GrepFileMatches {
                    path: path.to_path_buf(),
                    modified,
                    matches,
                    matched_lines,
                })
            },
        )
        .filter_map(|file| file)
        .collect();

    FileScan {
        files: matched,
        files_examined: files_examined.load(Ordering::Relaxed),
        files_searched: files_searched.load(Ordering::Relaxed),
        binary_files: binary_files.load(Ordering::Relaxed),
        missing_on_disk: missing_on_disk.load(Ordering::Relaxed),
        stopped_early: stopped_early.load(Ordering::Relaxed),
    }
}

/// [`scan_files`] over a project without an index, in the form the ranked
/// search takes. Here a binary file counts as verified: every file was a
/// candidate, and nothing in a binary one can match.
#[doc(hidden)]
pub fn collect_grep_matches_in_files(
    pattern: &CompiledPattern,
    files: &[(&Path, SystemTime)],
    limits: GrepExaminationLimits,
    keep_past_limit: &(dyn Fn(&GrepMatch) -> bool + Sync),
) -> GrepFileCollection {
    let scan = scan_files(pattern, files, limits, keep_past_limit);
    let query = decompose_grep_pattern(pattern);
    GrepFileCollection {
        files: scan.files,
        candidate_files: files.len(),
        files_examined: scan.files_examined,
        files_verified: scan.files_searched + scan.binary_files,
        examination_capped: scan.stopped_early,
        fully_degraded: query.and_trigrams.is_empty() && query.or_groups.is_empty(),
        index_status: IndexStatus::Ready,
        missing_on_disk: scan.missing_on_disk,
    }
}
