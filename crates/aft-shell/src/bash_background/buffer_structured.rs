//! The structured result of a finished shell task, for callers that consume
//! it as data (Pi's code-mode scripts) rather than show it to a model.
//!
//! `output` is stdout followed by stderr, joined the way the combined preview
//! joins them, up to a byte limit. A longer output keeps its first and last
//! halves around an omission line in the same form Pi's own shell tool uses,
//! and names one file that holds the whole output.

use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::path::PathBuf;

use super::{ArtifactSource, BgBuffer, DiskTruncation, ValidatedArtifact};

/// Bytes copied per read while writing the combined file.
const COPY_CHUNK_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredOutput {
    pub output: String,
    pub truncated: bool,
    /// The file holding the whole output, set only when `output` was cut.
    pub full_output_path: Option<String>,
    /// Why no such file can be named, set only when `output` was cut.
    pub full_output_error: Option<String>,
}

impl StructuredOutput {
    /// Return a shorter prefix that fits the JSON string budget, excluding
    /// the enclosing quotes. Cut at a line ending when one fits, or at a
    /// character boundary when the first line alone is over budget.
    pub fn json_prefix(output: &str, budget: usize) -> Option<&str> {
        let mut used = 0;
        let mut line_end = None;
        for (index, ch) in output.char_indices() {
            used += match ch {
                '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => 2,
                '\0'..='\x1f' => 6,
                _ => ch.len_utf8(),
            };
            if used > budget {
                return Some(&output[..line_end.unwrap_or(index)]);
            }
            if ch == '\n' {
                line_end = Some(index + 1);
            }
        }
        None
    }
}

/// One part of the logical output stream.
enum Segment<'a> {
    File {
        source: &'a ArtifactSource,
        file: ValidatedArtifact,
        len: u64,
        removed: u64,
    },
    /// The newline that keeps stderr from continuing stdout's unfinished last line.
    Separator,
}

type ProjectCapture<'a> = &'a dyn Fn(&mut ValidatedArtifact, u64, Range<u64>, bool) -> String;

impl Segment<'_> {
    fn len(&self) -> u64 {
        match self {
            Self::File { len, .. } => *len,
            Self::Separator => 1,
        }
    }

    fn read(&mut self, start: u64, len: u64) -> io::Result<Vec<u8>> {
        match self {
            Self::File { source, file, .. } => source.read_range(file, start, len),
            Self::Separator => Ok(b"\n"[start as usize..(start + len) as usize].to_vec()),
        }
    }
}

impl BgBuffer {
    /// Build the structured result within `max_bytes`.
    ///
    /// `dropped_prefix_bytes` is how much of the saved output the disk cap has
    /// already removed; a cut output then names that instead of a file, since
    /// no file still holds all of it. `combined` provides the file that joins
    /// both streams when each of them has output: it is called with the
    /// joined length and a writer that copies the joined bytes into a file,
    /// and returns the file's path, or `None` when the task has nowhere to
    /// keep one.
    #[cfg(test)]
    pub(crate) fn structured_output(
        &self,
        max_bytes: usize,
        dropped_prefix_bytes: u64,
        combined: impl FnOnce(
            u64,
            &mut dyn FnMut(&mut File) -> io::Result<()>,
        ) -> io::Result<Option<PathBuf>>,
    ) -> io::Result<StructuredOutput> {
        self.structured_output_for_reply(
            max_bytes,
            DiskTruncation {
                combined_prefix_bytes: dropped_prefix_bytes,
                ..DiskTruncation::default()
            },
            combined,
            None,
            None,
        )
    }

    pub(crate) fn structured_output_for_reply(
        &self,
        max_bytes: usize,
        disk_truncation: DiskTruncation,
        combined: impl FnOnce(
            u64,
            &mut dyn FnMut(&mut File) -> io::Result<()>,
        ) -> io::Result<Option<PathBuf>>,
        project: Option<ProjectCapture<'_>>,
        json_prefix: Option<(usize, &dyn Fn(String) -> String)>,
    ) -> io::Result<StructuredOutput> {
        let dropped_prefix_bytes = disk_truncation.total_prefix_bytes();
        let mut segments = self.output_segments(disk_truncation)?;
        let total: u64 = segments.iter().map(Segment::len).sum();
        let max = max_bytes as u64;
        if let Some((mask_lookahead, mask_joined)) = json_prefix {
            // Look past the budget by one maximum-width UTF-8 character so
            // the decoder does not replace a character cut at the byte cap.
            // Look farther for a secret split across the stdout/stderr join.
            let lookahead = mask_lookahead + 4;
            let end = total.min(max + lookahead as u64);
            let output = mask_joined(project_logical(
                &mut segments,
                0..end,
                project.expect("service projection is masked"),
            ));
            let prefix = StructuredOutput::json_prefix(&output, max_bytes).unwrap_or(&output);
            if end < total || prefix.len() < output.len() {
                // Masking can shrink the capture. Leave the lookahead out of
                // the reply; it may end inside the next line or credential.
                let keep = if end < total {
                    prefix.len().min(output.len().saturating_sub(lookahead))
                } else {
                    prefix.len()
                };
                let prefix = &output[..output.floor_char_boundary(keep)];
                let prefix = prefix
                    .rsplit_once('\n')
                    .map_or(prefix, |(lines, _)| &prefix[..lines.len() + 1]);
                return finish_cut(segments, dropped_prefix_bytes, combined, prefix.to_owned());
            }
            return Ok(StructuredOutput {
                output,
                truncated: dropped_prefix_bytes > 0,
                full_output_path: None,
                full_output_error: None,
            });
        }
        if total <= max {
            let output = if let Some(project) = project {
                project_logical(&mut segments, 0..total, project)
            } else {
                String::from_utf8_lossy(&read_logical(&mut segments, 0, total)?).into_owned()
            };
            return Ok(StructuredOutput {
                output,
                truncated: dropped_prefix_bytes > 0,
                full_output_path: None,
                full_output_error: None,
            });
        }
        let head_len = max / 2;
        let tail_len = max - head_len;
        let (head, tail) = if let Some(project) = project {
            (
                project_logical(&mut segments, 0..head_len, project),
                project_logical(&mut segments, total - tail_len..total, project),
            )
        } else {
            let head = read_logical(&mut segments, 0, head_len)?;
            let tail = read_logical(&mut segments, total - tail_len, tail_len)?;
            (decode_head(&head), decode_tail(&tail))
        };
        finish_cut(
            segments,
            dropped_prefix_bytes,
            combined,
            format!(
                "{head}\n\n[... {} bytes omitted ...]\n\n{tail}",
                total - max
            ),
        )
    }

    fn output_segments(&self, disk_truncation: DiskTruncation) -> io::Result<Vec<Segment<'_>>> {
        match self {
            Self::Pty { combined } => Ok(vec![open_segment(
                combined,
                disk_truncation.combined_prefix_bytes,
            )?]),
            Self::Pipes { stdout, stderr } => {
                let mut stdout = open_segment(stdout, disk_truncation.stdout_prefix_bytes)?;
                let stderr = open_segment(stderr, disk_truncation.stderr_prefix_bytes)?;
                let stdout_len = stdout.len();
                let separate =
                    stdout_len > 0 && stderr.len() > 0 && stdout.read(stdout_len - 1, 1)? != b"\n";
                let mut segments = vec![stdout];
                if separate {
                    segments.push(Segment::Separator);
                }
                segments.push(stderr);
                Ok(segments)
            }
        }
    }
}

fn finish_cut(
    mut segments: Vec<Segment<'_>>,
    dropped_prefix_bytes: u64,
    combined: impl FnOnce(
        u64,
        &mut dyn FnMut(&mut File) -> io::Result<()>,
    ) -> io::Result<Option<PathBuf>>,
    output: String,
) -> io::Result<StructuredOutput> {
    let mut result = StructuredOutput {
        output,
        truncated: true,
        full_output_path: None,
        full_output_error: None,
    };
    if dropped_prefix_bytes > 0 {
        result.full_output_error = Some(format!(
            "truncated {dropped_prefix_bytes} bytes from saved output prefix"
        ));
        return Ok(result);
    }
    let files: Vec<&ArtifactSource> = segments
        .iter()
        .filter_map(|segment| match segment {
            Segment::File { source, len, .. } if *len > 0 => Some(*source),
            _ => None,
        })
        .collect();
    if let [only] = files.as_slice() {
        result.full_output_path = Some(only.path().display().to_string());
        return Ok(result);
    }
    let total = segments.iter().map(Segment::len).sum();
    let mut copy = |file: &mut File| write_combined(&mut segments, file);
    match combined(total, &mut copy) {
        Ok(Some(path)) => result.full_output_path = Some(path.display().to_string()),
        Ok(None) => {}
        Err(error) => result.full_output_error = Some(error.to_string()),
    }
    Ok(result)
}

/// Project just the head or tail of the logical output, keeping the capture
/// boundaries so the masker can read its halo before adding a separator.
fn project_logical(
    segments: &mut [Segment<'_>],
    range: Range<u64>,
    project: ProjectCapture<'_>,
) -> String {
    let mut output = String::new();
    let mut offset = 0;
    for segment in segments {
        let end = offset + segment.len();
        let from = range.start.max(offset);
        let to = range.end.min(end);
        if from < to {
            match segment {
                Segment::File {
                    file, len, removed, ..
                } => {
                    output.push_str(&project(
                        file,
                        *len,
                        from - offset..to - offset,
                        *removed > 0,
                    ));
                }
                Segment::Separator => output.push('\n'),
            }
        }
        offset = end;
        if offset >= range.end {
            break;
        }
    }
    output
}

/// Open one capture and note its length now, so a later read cannot see more.
fn open_segment(source: &ArtifactSource, cached_removed: u64) -> io::Result<Segment<'_>> {
    let (file, len, removed) = match source {
        ArtifactSource::Registered { paths, artifact } => {
            super::super::capture_cut::sample_with_cut(paths, *artifact)?
        }
        #[cfg(test)]
        ArtifactSource::Exact(_) => source.sampled().map(|(file, len)| (file, len, 0))?,
    };
    Ok(Segment::File {
        source,
        file,
        len,
        removed: removed.max(cached_removed),
    })
}

/// Read `len` bytes of the concatenated segments starting at `start`.
fn read_logical(segments: &mut [Segment<'_>], start: u64, len: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::with_capacity(len as usize);
    let mut offset = 0u64;
    let end = start + len;
    for segment in segments.iter_mut() {
        let segment_len = segment.len();
        let from = start.max(offset);
        let to = end.min(offset + segment_len);
        if from < to {
            bytes.extend(segment.read(from - offset, to - from)?);
        }
        offset += segment_len;
        if offset >= end {
            break;
        }
    }
    Ok(bytes)
}

fn write_combined(segments: &mut [Segment<'_>], file: &mut File) -> io::Result<()> {
    for segment in segments.iter_mut() {
        let len = segment.len();
        let mut at = 0;
        while at < len {
            let chunk = COPY_CHUNK_BYTES.min(len - at);
            let bytes = segment.read(at, chunk)?;
            if bytes.is_empty() {
                break;
            }
            file.write_all(&bytes)?;
            at += bytes.len() as u64;
        }
    }
    file.flush()
}

/// Decode a head cut, dropping a character the cut split at its end.
fn decode_head(bytes: &[u8]) -> String {
    let mut end = bytes.len();
    if let Some(lead) = bytes
        .iter()
        .rposition(|byte| byte & 0xc0 != 0x80)
        .filter(|lead| bytes.len() - *lead <= 4)
    {
        let width = match bytes[lead] {
            byte if byte >= 0xf0 => 4,
            byte if byte >= 0xe0 => 3,
            byte if byte >= 0xc0 => 2,
            _ => 1,
        };
        if lead + width > bytes.len() {
            end = lead;
        }
    }
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

/// Decode a tail cut, skipping the rest of a character the cut split at its start.
fn decode_tail(bytes: &[u8]) -> String {
    let start = bytes
        .iter()
        .position(|byte| byte & 0xc0 != 0x80)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(dir: &std::path::Path, stdout: &[u8], stderr: &[u8]) -> BgBuffer {
        let out = dir.join("stdout");
        let err = dir.join("stderr");
        std::fs::write(&out, stdout).unwrap();
        std::fs::write(&err, stderr).unwrap();
        BgBuffer::new(out, err)
    }

    fn no_combined(
        _: u64,
        _: &mut dyn FnMut(&mut File) -> io::Result<()>,
    ) -> io::Result<Option<PathBuf>> {
        panic!("a combined file is only needed when both streams fill a cut output")
    }

    #[test]
    fn structured_service_counts_escapes_and_keeps_complete_lines_or_characters() {
        assert_eq!(StructuredOutput::json_prefix("é\n\tfin\n", 8), Some("é\n"));
        assert_eq!(StructuredOutput::json_prefix("é🌱x", 5), Some("é"));
        assert_eq!(StructuredOutput::json_prefix("é\n", 4), None);
    }

    #[test]
    fn short_output_joins_stdout_then_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let result = buffer(dir.path(), b"ok", b"warn\n")
            .structured_output(1024, 0, no_combined)
            .unwrap();
        assert_eq!(result.output, "ok\nwarn\n");
        assert!(!result.truncated);
        assert_eq!(result.full_output_path, None);
        let result = buffer(dir.path(), b"ok\n", b"")
            .structured_output(1024, 0, no_combined)
            .unwrap();
        assert_eq!(result.output, "ok\n");
    }

    #[test]
    fn long_output_keeps_head_and_tail_around_the_omission_line() {
        let dir = tempfile::tempdir().unwrap();
        let stdout = format!("{}{}", "a".repeat(60), "b".repeat(60));
        let result = buffer(dir.path(), stdout.as_bytes(), b"")
            .structured_output(100, 0, no_combined)
            .unwrap();
        assert!(result.truncated);
        assert_eq!(
            result.output,
            format!(
                "{}\n\n[... 20 bytes omitted ...]\n\n{}",
                "a".repeat(50),
                "b".repeat(50)
            )
        );
        // One stream holds everything, so its own file is the full output.
        assert_eq!(
            result.full_output_path.as_deref(),
            Some(dir.path().join("stdout").display().to_string().as_str())
        );
    }

    #[test]
    fn both_streams_in_a_cut_output_are_written_to_one_combined_file() {
        let dir = tempfile::tempdir().unwrap();
        let combined = dir.path().join("combined");
        let target = combined.clone();
        let result = buffer(
            dir.path(),
            "o".repeat(80).as_bytes(),
            "e".repeat(80).as_bytes(),
        )
        .structured_output(100, 0, move |expected_len, copy| {
            assert_eq!(expected_len, 161);
            copy(&mut File::create(&target)?)?;
            Ok(Some(target.clone()))
        })
        .unwrap();
        assert!(result.truncated);
        assert!(result.output.starts_with(&"o".repeat(50)));
        assert!(result.output.ends_with(&"e".repeat(50)));
        assert!(result.output.contains("\n\n[... 61 bytes omitted ...]\n\n"));
        assert_eq!(
            std::fs::read_to_string(&combined).unwrap(),
            format!("{}\n{}", "o".repeat(80), "e".repeat(80))
        );
        assert_eq!(
            result.full_output_path,
            Some(combined.display().to_string())
        );
    }

    #[test]
    fn a_failed_combined_write_or_a_dropped_prefix_is_named_instead_of_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let both = buffer(
            dir.path(),
            "o".repeat(80).as_bytes(),
            "e".repeat(80).as_bytes(),
        );
        let result = both
            .structured_output(100, 0, |_, _| Err(io::Error::other("disk full")))
            .unwrap();
        assert_eq!(result.full_output_error.as_deref(), Some("disk full"));
        assert_eq!(result.full_output_path, None);
        let result = both.structured_output(100, 42, no_combined).unwrap();
        assert_eq!(
            result.full_output_error.as_deref(),
            Some("truncated 42 bytes from saved output prefix")
        );
    }

    #[test]
    fn cuts_never_split_a_character() {
        assert_eq!(decode_head("aé".as_bytes()[..2].as_ref()), "a");
        assert_eq!(decode_head("aé".as_bytes()), "aé");
        assert_eq!(decode_tail(&"éb".as_bytes()[1..]), "b");
    }
}
