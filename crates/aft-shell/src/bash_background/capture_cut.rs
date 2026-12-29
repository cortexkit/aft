//! Bytes the terminal cap removed from the front of a capture, and page reads
//! that report them.
//!
//! When a task ends, a capture over the terminal cap is replaced by its last
//! bytes (see `BgBuffer::enforce_terminal_cap`). A reader that paged through
//! the capture before that holds offsets into the old file, which no longer
//! name the same bytes. So the cut records, next to the capture, how many bytes
//! it removed from the front, and every page read reports that count. A reader
//! whose offsets assumed another count can then move them to the file as it is
//! now, and can tell when bytes it had not read yet were removed.
//!
//! The record is written before the capture is replaced, and it also notes the
//! capture's length at the cut. The replacement is always shorter than that,
//! so a reader that sees a shorter capture knows the cut is in effect, and one
//! that sees the full length knows it is not (yet, or at all if the
//! replacement failed). The count a page reports therefore always belongs to
//! the file the page was read from, with no window between the two writes.
//!
//! Only tasks in the directory layout keep a record; a capture without one
//! reports no removed bytes, as before records were kept.

use std::ffi::OsString;
use std::io::{self, Read};

use super::persistence::{
    randomized_atomic_replace, sample_task_artifact_with_layout, ResolvedTask, TaskArtifact,
    TaskLayout, TaskPaths, ValidatedArtifact,
};

pub const ARTIFACT_PAGE_BYTES: usize = 64 * 1024;

/// One bounded page of a capture.
pub struct ArtifactPage {
    pub bytes: Vec<u8>,
    /// Where the next page starts, in the capture as it was read.
    pub next_offset: u64,
    pub has_more: bool,
    /// Bytes the terminal cap removed from the front of the capture this page
    /// was read from. Offsets count from just after them.
    pub removed_prefix: u64,
}

impl ArtifactPage {
    pub(super) fn limit_to_one_page(&mut self) {
        let start = self.next_offset - self.bytes.len() as u64;
        let end = aft_base::text_boundary::preserve_token_boundaries(
            &self.bytes,
            0..ARTIFACT_PAGE_BYTES.min(self.bytes.len()),
            ARTIFACT_PAGE_BYTES,
        )
        .end;
        self.has_more |= end < self.bytes.len();
        self.next_offset = start + end as u64;
        self.bytes.truncate(end);
    }
}

pub struct SampledArtifactPage {
    pub page: ArtifactPage,
    /// Masking can read context on either side of the page. Use the same
    /// handle and EOF as the page so a concurrent cut cannot shift that range.
    pub source: ArtifactPageSource,
}

pub struct ArtifactPageSource {
    pub(super) file: ValidatedArtifact,
    pub(super) len: u64,
    pub(super) removed_prefix: u64,
}

/// A cut's record: the removed count in effect before and after it, and the
/// capture's length when it was cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CutRecord {
    before: u64,
    after: u64,
    cut_len: u64,
}

impl CutRecord {
    /// The removed count for a capture now `len` bytes long.
    fn removed_at(self, len: u64) -> u64 {
        if len < self.cut_len {
            self.after
        } else {
            self.before
        }
    }

    fn encode(self) -> String {
        format!("{} {} {}\n", self.before, self.after, self.cut_len)
    }

    fn decode(text: &str) -> Option<Self> {
        let mut fields = text.split_whitespace().map(str::parse::<u64>);
        let record = Self {
            before: fields.next()?.ok()?,
            after: fields.next()?.ok()?,
            cut_len: fields.next()?.ok()?,
        };
        fields.next().is_none().then_some(record)
    }
}

fn record_name(resolved: &ResolvedTask, artifact: TaskArtifact) -> Option<OsString> {
    (resolved.paths.layout == TaskLayout::Directory)
        .then(|| OsString::from(format!("{}.cut", artifact.file_name())))
}

fn read_record(resolved: &ResolvedTask, artifact: TaskArtifact) -> Option<CutRecord> {
    let name = record_name(resolved, artifact)?;
    let file = resolved.dirs.io.open_file(&name, false).ok()?;
    let mut text = String::new();
    // A record is three numbers; anything longer is not one.
    file.take(128).read_to_string(&mut text).ok()?;
    CutRecord::decode(&text)
}

/// Record that the cut about to replace a capture of `len` bytes removes
/// `removed` bytes from its front. Call it before the replacement.
pub(super) fn record_cut(
    resolved: &ResolvedTask,
    artifact: TaskArtifact,
    len: u64,
    removed: u64,
) -> io::Result<()> {
    let Some(name) = record_name(resolved, artifact) else {
        return Ok(());
    };
    let before = read_record(resolved, artifact).map_or(0, |record| record.removed_at(len));
    let record = CutRecord {
        before,
        after: before.saturating_add(removed),
        cut_len: len,
    };
    randomized_atomic_replace(&resolved.dirs.io, &name, record.encode().as_bytes())
}

#[doc(hidden)]
pub fn sample_with_cut(
    paths: &TaskPaths,
    artifact: TaskArtifact,
) -> io::Result<(ValidatedArtifact, u64, u64)> {
    let (file, len, resolved) = sample_task_artifact_with_layout(paths, artifact)?;
    // Read the removal record beside the sampled capture. Resolving the layout
    // again could pick up a different bundle if the I/O directory was just replaced.
    let removed_prefix =
        read_record(&resolved, artifact).map_or(0, |record| record.removed_at(len));
    Ok((file, len, removed_prefix))
}

/// Read up to [`ARTIFACT_PAGE_BYTES`] of a capture from `offset`, a position
/// in the capture as it is now. `after_sample` runs once the capture's length
/// is known and before its bytes are read.
pub fn read_page_with(
    paths: &TaskPaths,
    artifact: TaskArtifact,
    offset: u64,
    after_sample: impl FnOnce(),
) -> io::Result<ArtifactPage> {
    let mut page = read_page_context_with(paths, artifact, offset, after_sample)?.page;
    page.limit_to_one_page();
    Ok(page)
}

/// A raw page with trailing context for callers that apply their own smaller
/// display budget. The caller must cut at its display endpoint before returning
/// the bytes and set the continuation offset to that endpoint.
pub fn read_page_context_with(
    paths: &TaskPaths,
    artifact: TaskArtifact,
    offset: u64,
    after_sample: impl FnOnce(),
) -> io::Result<SampledArtifactPage> {
    let (mut file, len, removed_prefix) = sample_with_cut(paths, artifact)?;
    after_sample();
    let start = offset.min(len);
    let requested = len
        .saturating_sub(start)
        .min(2 * ARTIFACT_PAGE_BYTES as u64);
    let bytes = file.read_range(start, requested)?;
    let next_offset = start + bytes.len() as u64;
    // A short/empty read reached the handle's current EOF, even if its
    // length shrank after the sample. Do not spin on a stale sampled end.
    let has_more = bytes.len() as u64 == requested && !bytes.is_empty() && next_offset < len;
    Ok(SampledArtifactPage {
        page: ArtifactPage {
            bytes,
            next_offset,
            has_more,
            removed_prefix,
        },
        source: ArtifactPageSource {
            file,
            len,
            removed_prefix,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_counts_only_once_the_capture_is_shorter_than_at_the_cut() {
        let record = CutRecord {
            before: 0,
            after: 300,
            cut_len: 400,
        };
        assert_eq!(record.removed_at(400), 0, "the replacement has not landed");
        assert_eq!(record.removed_at(100), 300);
    }

    #[test]
    fn records_round_trip_and_reject_garbage() {
        let record = CutRecord {
            before: 5,
            after: 105,
            cut_len: 205,
        };
        assert_eq!(CutRecord::decode(&record.encode()), Some(record));
        assert_eq!(CutRecord::decode("1 2"), None);
        assert_eq!(CutRecord::decode("1 2 3 4"), None);
        assert_eq!(CutRecord::decode("1 x 3"), None);
    }
}
