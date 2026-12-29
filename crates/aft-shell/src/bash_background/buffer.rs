use std::io;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::{Mutex, OnceLock};

use super::persistence::{
    open_task_artifact_once, replace_artifact_with_tail, retry_artifact_read, TaskArtifact,
    TaskPaths, ValidatedArtifact,
};

#[cfg(test)]
static TAIL_READS: OnceLock<Mutex<std::collections::HashMap<PathBuf, usize>>> = OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    pub(crate) static ARTIFACT_OPENS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

pub const DISK_LIMIT_BYTES: u64 = 100 * 1024 * 1024;
pub(super) const RUNNING_DISK_LIMIT_BYTES: u64 = 1024 * 1024 * 1024;
pub(super) const OUTPUT_LIMIT_REASON: &str = "Command stopped: output exceeded the 1 GiB limit.";

pub(super) fn running_disk_limit_bytes(_session_dir: &Path) -> u64 {
    #[cfg(test)]
    if let Some(limit) = TEST_LIMITS.lock().unwrap().get(_session_dir) {
        return *limit;
    }
    #[cfg(feature = "test-hooks")]
    if let Some(limit) = std::env::var("AFT_TEST_BASH_OUTPUT_LIMIT_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return limit;
    }
    RUNNING_DISK_LIMIT_BYTES
}

#[cfg(test)]
static TEST_LIMITS: std::sync::LazyLock<Mutex<std::collections::HashMap<PathBuf, u64>>> =
    std::sync::LazyLock::new(Mutex::default);

#[cfg(test)]
pub(super) fn limit_for_test(session_dir: PathBuf, bytes: u64) -> impl Drop {
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_LIMITS.lock().unwrap().remove(&self.0);
        }
    }
    assert!(TEST_LIMITS
        .lock()
        .unwrap()
        .insert(session_dir.clone(), bytes)
        .is_none());
    Restore(session_dir)
}

struct RecoveredReadDiagnostics {
    task_id: String,
    #[cfg(feature = "test-timing-hooks")]
    fail_stdout: bool,
    #[cfg(test)]
    messages: Vec<String>,
}

thread_local! {
    static RECOVERED_READ_DIAGNOSTICS: std::cell::RefCell<Option<RecoveredReadDiagnostics>> = const { std::cell::RefCell::new(None) };
}

/// Log reads of stored stdout/stderr while rebuilding a shell reply after restart.
/// Diagnostics leave the reply unchanged: read errors still follow the existing
/// empty-output fallback.
pub(crate) fn with_recovered_read_diagnostics<T>(task_id: &str, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<RecoveredReadDiagnostics>);
    impl Drop for Restore {
        fn drop(&mut self) {
            RECOVERED_READ_DIAGNOSTICS.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let scope = RecoveredReadDiagnostics {
        task_id: task_id.to_string(),
        #[cfg(feature = "test-timing-hooks")]
        fail_stdout: std::env::var_os("AFT_TEST_RECOVERED_STDOUT_READ_FAILURE_FILE")
            .is_some_and(|path| Path::new(&path).exists()),
        #[cfg(test)]
        messages: Vec::new(),
    };
    let _restore = Restore(RECOVERED_READ_DIAGNOSTICS.with(|slot| slot.replace(Some(scope))));
    run()
}

#[derive(Debug, Clone, Copy)]
pub enum StreamKind {
    Stdout,
    Stderr,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundedRead {
    pub text: String,
    pub truncated: bool,
    pub total_bytes: u64,
    /// One disclosure line per capture that could not be opened or read, so a
    /// failed read is never mistaken for a command that printed nothing.
    pub read_gaps: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskTruncation {
    pub stdout_prefix_bytes: u64,
    pub stderr_prefix_bytes: u64,
    pub combined_prefix_bytes: u64,
}

impl DiskTruncation {
    pub fn total_prefix_bytes(self) -> u64 {
        self.stdout_prefix_bytes
            .saturating_add(self.stderr_prefix_bytes)
            .saturating_add(self.combined_prefix_bytes)
    }
}

#[path = "buffer_types.rs"]
pub(crate) mod buffer_types;
pub(crate) use buffer_types::{ArtifactSource, BgBuffer};
#[path = "buffer_structured.rs"]
mod structured;
pub use structured::StructuredOutput;
impl ArtifactSource {
    fn open(&self) -> io::Result<ValidatedArtifact> {
        retry_artifact_read(|| self.open_once())
    }

    fn open_once(&self) -> io::Result<ValidatedArtifact> {
        #[cfg(any(test, feature = "test-support"))]
        ARTIFACT_OPENS.with(|count| count.set(count.get() + 1));
        #[cfg(feature = "test-timing-hooks")]
        if matches!(
            self,
            Self::Registered {
                artifact: TaskArtifact::Stdout,
                ..
            }
        ) && RECOVERED_READ_DIAGNOSTICS.with(|slot| {
            slot.borrow()
                .as_ref()
                .is_some_and(|scope| scope.fail_stdout)
        }) {
            return self.record_result(
                "open",
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected recovered stdout read failure",
                )),
                |_| None,
            );
        }
        let result = match self {
            Self::Registered { paths, artifact } => open_task_artifact_once(paths, *artifact),
            #[cfg(test)]
            Self::Exact(path) => super::persistence::open_unregistered_artifact(path),
        };
        self.record_result("open", result, |_| None)
    }

    fn record_result<T>(
        &self,
        operation: &str,
        result: io::Result<T>,
        bytes: impl FnOnce(&T) -> Option<u64>,
    ) -> io::Result<T> {
        RECOVERED_READ_DIAGNOSTICS.with(|slot| {
            if let Some(scope) = slot.borrow_mut().as_mut() {
                let outcome = match &result {
                    Ok(value) => format!("ok bytes={:?}", bytes(value)),
                    Err(error) => format!("error kind={:?} detail={error}", error.kind()),
                };
                let message = format!("recovered artifact read task={} artifact={} operation={operation} result={outcome}", scope.task_id, self.path().display());
                crate::slog_info!("{message}");
                #[cfg(test)]
                scope.messages.push(message);
            }
        });
        result
    }

    fn len(&self, file: &ValidatedArtifact) -> io::Result<u64> {
        self.record_result("stat", file.len(), |len| Some(*len))
    }

    fn read_range(
        &self,
        file: &mut ValidatedArtifact,
        start: u64,
        len: u64,
    ) -> io::Result<Vec<u8>> {
        self.record_result("read_range", file.read_range(start, len), |bytes| {
            Some(bytes.len() as u64)
        })
    }

    fn sampled(&self) -> io::Result<(ValidatedArtifact, u64)> {
        let (file, len) = retry_artifact_read(|| {
            let file = self.open_once()?;
            let len = self.len(&file)?;
            Ok((file, len))
        })?;
        #[cfg(test)]
        GROW_AFTER_STAT.with(|hook| {
            if let Some(bytes) = hook.borrow_mut().take() {
                use std::io::Write;
                std::fs::OpenOptions::new()
                    .append(true)
                    .open(self.path())
                    .unwrap()
                    .write_all(&bytes)
                    .unwrap();
            }
        });
        Ok((file, len))
    }

    fn path(&self) -> &Path {
        match self {
            Self::Registered { paths, artifact } => paths.artifact_path(*artifact),
            #[cfg(test)]
            Self::Exact(path) => path,
        }
    }

    fn replace_with_tail(&self, retain_bytes: u64) -> io::Result<u64> {
        let result = match self {
            Self::Registered { paths, artifact } => {
                replace_artifact_with_tail(paths, *artifact, retain_bytes)
            }
            #[cfg(test)]
            Self::Exact(path) => {
                super::persistence::replace_unregistered_with_tail(path, retain_bytes)
            }
        };
        self.record_result("cap_removed_prefix", result, |bytes| Some(*bytes))
    }
}

#[cfg(test)]
thread_local! {
    static GROW_AFTER_STAT: std::cell::RefCell<Option<Vec<u8>>> = const { std::cell::RefCell::new(None) };
}

impl BgBuffer {
    pub fn registered(paths: &TaskPaths, mode: super::persistence::BgMode) -> Self {
        let paths = std::sync::Arc::new(paths.clone());
        match mode {
            super::persistence::BgMode::Pipes => Self::Pipes {
                stdout: ArtifactSource::Registered {
                    paths: paths.clone(),
                    artifact: TaskArtifact::Stdout,
                },
                stderr: ArtifactSource::Registered {
                    paths,
                    artifact: TaskArtifact::Stderr,
                },
            },
            super::persistence::BgMode::Pty => Self::Pty {
                combined: ArtifactSource::Registered {
                    paths,
                    artifact: TaskArtifact::Pty,
                },
            },
        }
    }

    #[cfg(test)]
    pub fn new(stdout_path: PathBuf, stderr_path: PathBuf) -> Self {
        Self::Pipes {
            stdout: ArtifactSource::Exact(stdout_path),
            stderr: ArtifactSource::Exact(stderr_path),
        }
    }

    pub fn stderr_path(&self) -> Option<&Path> {
        match self {
            Self::Pipes { stderr, .. } => Some(stderr.path()),
            Self::Pty { .. } => None,
        }
    }

    pub(super) fn task_paths(&self) -> Option<&TaskPaths> {
        match self {
            Self::Pipes {
                stdout: ArtifactSource::Registered { paths, .. },
                ..
            }
            | Self::Pty {
                combined: ArtifactSource::Registered { paths, .. },
            } => Some(paths),
            #[cfg(test)]
            _ => None,
        }
    }

    pub fn read_tail(&self, max_bytes: usize) -> (String, bool) {
        let (mut text, truncated, gaps) = self.read_tail_with_gaps(max_bytes);
        let incomplete = push_read_gaps(&mut text, &gaps);
        (text, truncated || incomplete)
    }

    /// The last `max_bytes` of the output, whether that cut anything, and one
    /// line per capture that could not be read (see [`BoundedRead::read_gaps`]).
    pub(crate) fn read_tail_with_gaps(&self, max_bytes: usize) -> (String, bool, Vec<String>) {
        #[cfg(test)]
        bump_tail_read_count(self);
        match self {
            Self::Pipes { stdout, stderr } => read_two_file_tails(stdout, stderr, max_bytes),
            Self::Pty { combined } => match read_source_tail_with_notice(combined, max_bytes, true)
            {
                Ok((bytes, truncated)) => (
                    String::from_utf8_lossy(&bytes).into_owned(),
                    truncated,
                    Vec::new(),
                ),
                Err(error) => (String::new(), false, vec![read_gap("pty", &error)]),
            },
        }
    }

    pub fn read_combined_head_tail(
        &self,
        max_bytes: usize,
        head_bytes: usize,
        tail_bytes: usize,
    ) -> BoundedRead {
        self.read_combined_head_tail_with_boundary(max_bytes, head_bytes, tail_bytes)
            .0
    }

    /// Keep the stdout boundary for compression. The captures are concatenated,
    /// not chronological: stderr's last build message may precede stdout's
    /// final script verdict in real time.
    pub(crate) fn read_combined_head_tail_with_boundary(
        &self,
        max_bytes: usize,
        head_bytes: usize,
        tail_bytes: usize,
    ) -> (BoundedRead, usize) {
        match self {
            Self::Pipes { stdout, stderr } => {
                read_two_file_head_tail(stdout, stderr, max_bytes, head_bytes, tail_bytes, None)
            }
            Self::Pty { combined } => {
                let read = read_single_file_head_tail(combined, max_bytes, head_bytes, tail_bytes)
                    .unwrap_or_else(|_| empty_bounded_read());
                let boundary = read.text.len();
                (read, boundary)
            }
        }
    }

    pub(super) fn project_pipe_head_tail(
        &self,
        (max, head, tail): (usize, usize, usize),
        project: &dyn Fn(StreamKind, &mut ValidatedArtifact, u64, std::ops::Range<u64>) -> String,
    ) -> (BoundedRead, usize) {
        let Self::Pipes { stdout, stderr } = self else {
            return (empty_bounded_read(), 0);
        };
        let stdout_project = |file: &mut _, len, kept| project(StreamKind::Stdout, file, len, kept);
        let stderr_project = |file: &mut _, len, kept| project(StreamKind::Stderr, file, len, kept);
        read_two_file_head_tail(
            stdout,
            stderr,
            max,
            head,
            tail,
            Some([&stdout_project, &stderr_project]),
        )
    }

    pub fn read_stream_bounded(&self, stream: StreamKind, max_bytes: usize) -> BoundedRead {
        self.source(stream)
            .and_then(|source| read_source_bounded(source, max_bytes).ok())
            .unwrap_or_else(empty_bounded_read)
    }

    /// Count the retained lines when a terminal preview did not read the full capture.
    pub(super) fn retained_piped_line_count(&self) -> Option<usize> {
        let Self::Pipes { stdout, stderr } = self else {
            return None;
        };
        Some(count_source_lines(stdout).ok()? + count_source_lines(stderr).ok()?)
    }

    pub(super) fn stderr_reader(&self) -> Option<impl io::BufRead> {
        let source = self.source(StreamKind::Stderr)?;
        #[cfg(any(test, feature = "test-support"))]
        record_stderr_scan(source.path(), 0, true);
        source.open().ok().map(|file| {
            io::BufReader::new(ScanReader {
                inner: file,
                #[cfg(any(test, feature = "test-support"))]
                path: source.path().to_path_buf(),
            })
        })
    }

    /// Notice redaction needs contiguous input: a head/tail join could cut an
    /// opaque credential into fragments that no format matcher can recognize.
    /// Returns stdout and stderr separately so a caller can find each stream's
    /// final lines; join them with [`combine_streams`] for the display body.
    pub(crate) fn read_complete_for_notice(&self) -> Option<(String, String)> {
        let read = |stream| {
            let source = self.source(stream)?;
            let read = read_source_bounded(source, DISK_LIMIT_BYTES as usize).ok()?;
            (!read.truncated).then_some(read.text)
        };
        Some((read(StreamKind::Stdout)?, read(StreamKind::Stderr)?))
    }

    pub fn stream_len(&self, stream: StreamKind) -> u64 {
        self.stream_len_checked(stream).unwrap_or(0)
    }

    /// The stream's current length, or the error that kept it from being read.
    pub(crate) fn stream_len_checked(&self, stream: StreamKind) -> io::Result<u64> {
        let source = self.source(stream).ok_or(io::ErrorKind::NotFound)?;
        source.sampled().map(|(_, len)| len)
    }

    /// Pin the file used by all display reads and report its discarded prefix.
    pub(crate) fn sample_for_display(
        &self,
        stream: StreamKind,
    ) -> io::Result<(ValidatedArtifact, u64, u64)> {
        let source = self.source(stream).ok_or(io::ErrorKind::NotFound)?;
        match source {
            ArtifactSource::Registered { paths, artifact } => {
                super::capture_cut::sample_with_cut(paths, *artifact)
            }
            #[cfg(test)]
            ArtifactSource::Exact(_) => source.sampled().map(|(file, len)| (file, len, 0)),
        }
    }

    /// Raw bytes `start..start + len` of one stream, fewer at end of file,
    /// without the UTF-8 alignment the text readers apply.
    pub(crate) fn read_stream_bytes(
        &self,
        stream: StreamKind,
        start: u64,
        len: u64,
    ) -> io::Result<Vec<u8>> {
        let source = self.source(stream).ok_or(io::ErrorKind::NotFound)?;
        let mut file = source.open()?;
        source.read_range(&mut file, start, len)
    }

    pub fn read_for_token_count(&self, max_bytes_per_stream: usize) -> TokenCountInput {
        match self {
            Self::Pipes { stdout, stderr } => {
                let stdout = read_source_tail(stdout, max_bytes_per_stream);
                let stderr = read_source_tail(stderr, max_bytes_per_stream);
                match (stdout, stderr) {
                    (Ok((stdout, _)), Ok((stderr, _))) => TokenCountInput::Text(combine_streams(
                        String::from_utf8_lossy(&stdout).as_ref(),
                        String::from_utf8_lossy(&stderr).as_ref(),
                    )),
                    (Ok((stdout, _)), Err(_)) => TokenCountInput::Text(combine_streams(
                        String::from_utf8_lossy(&stdout).as_ref(),
                        "",
                    )),
                    (Err(_), Ok((stderr, _))) => TokenCountInput::Text(combine_streams(
                        "",
                        String::from_utf8_lossy(&stderr).as_ref(),
                    )),
                    (Err(_), Err(_)) => TokenCountInput::Skipped,
                }
            }
            Self::Pty { .. } => TokenCountInput::Skipped,
        }
    }

    pub fn output_path(&self) -> Option<PathBuf> {
        match self {
            Self::Pipes { stdout, .. } => Some(stdout.path().to_path_buf()),
            Self::Pty { combined } => Some(combined.path().to_path_buf()),
        }
    }

    pub fn enforce_terminal_cap(&mut self) -> DiskTruncation {
        match self {
            Self::Pipes { stdout, stderr } => DiskTruncation {
                stdout_prefix_bytes: stdout.replace_with_tail(DISK_LIMIT_BYTES).unwrap_or(0),
                stderr_prefix_bytes: stderr.replace_with_tail(DISK_LIMIT_BYTES).unwrap_or(0),
                combined_prefix_bytes: 0,
            },
            Self::Pty { combined } => DiskTruncation {
                stdout_prefix_bytes: 0,
                stderr_prefix_bytes: 0,
                combined_prefix_bytes: combined.replace_with_tail(DISK_LIMIT_BYTES).unwrap_or(0),
            },
        }
    }

    pub(super) fn running_disk_bytes(&self) -> u64 {
        let len = |source: &ArtifactSource| {
            std::fs::symlink_metadata(source.path())
                .ok()
                .filter(|metadata| metadata.is_file())
                .map_or(0, |metadata| metadata.len())
        };
        match self {
            Self::Pipes { stdout, stderr } => len(stdout).saturating_add(len(stderr)),
            Self::Pty { combined } => len(combined),
        }
    }

    fn source(&self, stream: StreamKind) -> Option<&ArtifactSource> {
        match (self, stream) {
            (Self::Pipes { stdout, .. }, StreamKind::Stdout) => Some(stdout),
            (Self::Pipes { stderr, .. }, StreamKind::Stderr) => Some(stderr),
            (Self::Pty { combined }, _) => Some(combined),
        }
    }
}

fn empty_bounded_read() -> BoundedRead {
    BoundedRead {
        text: String::new(),
        truncated: false,
        total_bytes: 0,
        read_gaps: Vec::new(),
    }
}

#[cfg(test)]
fn tail_reads() -> &'static Mutex<std::collections::HashMap<PathBuf, usize>> {
    TAIL_READS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

#[cfg(test)]
fn tail_read_key(buffer: &BgBuffer) -> &Path {
    match buffer {
        BgBuffer::Pipes { stdout, .. } => stdout.path(),
        BgBuffer::Pty { combined } => combined.path(),
    }
}

#[cfg(test)]
fn bump_tail_read_count(buffer: &BgBuffer) {
    bump_tail_read_count_for_path(tail_read_key(buffer));
}

#[cfg(test)]
pub(super) fn bump_tail_read_count_for_path(path: &Path) {
    if let Ok(mut reads) = tail_reads().lock() {
        *reads.entry(path.to_path_buf()).or_default() += 1;
    }
}

#[cfg(test)]
pub(crate) fn reset_tail_read_count(path: &Path) {
    if let Ok(mut reads) = tail_reads().lock() {
        reads.remove(path);
    }
}

#[cfg(test)]
pub(crate) fn tail_read_count(path: &Path) -> usize {
    tail_reads()
        .lock()
        .ok()
        .and_then(|reads| reads.get(path).copied())
        .unwrap_or_default()
}

/// A stderr capture opened for a whole-stream scan. Tests count its opens and
/// the bytes read through it.
struct ScanReader<R> {
    inner: R,
    #[cfg(any(test, feature = "test-support"))]
    path: PathBuf,
}

impl<R: io::Read> io::Read for ScanReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        #[cfg(any(test, feature = "test-support"))]
        record_stderr_scan(&self.path, read as u64, false);
        Ok(read)
    }
}

#[cfg(any(test, feature = "test-support"))]
static STDERR_SCANS: std::sync::OnceLock<
    std::sync::Mutex<std::collections::HashMap<PathBuf, (usize, u64)>>,
> = std::sync::OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
fn record_stderr_scan(path: &Path, bytes: u64, opened: bool) {
    if let Ok(mut scans) = STDERR_SCANS.get_or_init(Default::default).lock() {
        let entry = scans.entry(path.to_path_buf()).or_default();
        entry.0 += usize::from(opened);
        entry.1 += bytes;
    }
}

/// Opens of `path` for a stderr scan, and the bytes read through them.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn take_stderr_scans(path: &Path) -> (usize, u64) {
    STDERR_SCANS
        .get_or_init(Default::default)
        .lock()
        .ok()
        .and_then(|mut scans| scans.remove(path))
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenCountInput {
    Text(String),
    Skipped,
}

pub fn combine_streams(stdout: &str, stderr: &str) -> String {
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => String::new(),
        (false, true) => stdout.to_string(),
        (true, false) => stderr.to_string(),
        (false, false) => format!("{stdout}\n{stderr}"),
    }
}

fn read_source_tail(source: &ArtifactSource, max_bytes: usize) -> io::Result<(Vec<u8>, bool)> {
    read_source_tail_with_notice(source, max_bytes, false)
}

fn read_source_tail_with_notice(
    source: &ArtifactSource,
    max_bytes: usize,
    keep_notice: bool,
) -> io::Result<(Vec<u8>, bool)> {
    retry_artifact_read(|| {
        let mut file = source.open_once()?;
        if max_bytes == 0 {
            return Ok((Vec::new(), source.len(&file)? > 0));
        }
        let context_bytes = max_bytes.saturating_mul(2);
        let (mut bytes, more) =
            source.record_result("read_tail", file.tail(context_bytes), |(bytes, _)| {
                Some(bytes.len() as u64)
            })?;
        let truncated = more || bytes.len() > max_bytes;
        if truncated {
            let mut first = if keep_notice {
                source
                    .read_range(&mut file, 0, super::escape_output::MAX_HEADER_BYTES)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            let header = super::escape_output::header_len(&first);
            let capacity = max_bytes.saturating_sub(header);
            let from = bytes.len().saturating_sub(capacity);
            let from = aft_base::text_boundary::preserve_token_boundaries(
                &bytes,
                from..bytes.len(),
                capacity,
            )
            .start;
            bytes.drain(..from);
            bytes = align_start_to_utf8(bytes);
            if header > 0 {
                first.truncate(header);
                first.extend(bytes);
                bytes = first;
            }
        }
        Ok((bytes, truncated))
    })
}

#[cfg(test)]
pub(crate) fn read_file_tail(path: &Path, max_bytes: usize) -> io::Result<(Vec<u8>, bool)> {
    read_source_tail(&ArtifactSource::Exact(path.to_path_buf()), max_bytes)
}

fn count_source_lines(source: &ArtifactSource) -> io::Result<usize> {
    use std::io::{BufRead, Read};

    let (file, len) = source.sampled()?;
    let mut reader = io::BufReader::new(file.take(len));
    let mut lines = 0;
    let mut last = None;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        lines += chunk.iter().filter(|&&byte| byte == b'\n').count();
        last = chunk.last().copied();
        let count = chunk.len();
        reader.consume(count);
    }
    if reader.get_ref().limit() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(lines + usize::from(last.is_some_and(|byte| byte != b'\n')))
}

fn read_source_bounded(source: &ArtifactSource, max_bytes: usize) -> io::Result<BoundedRead> {
    let (mut file, total_bytes) = source.sampled()?;
    if total_bytes > max_bytes as u64 {
        if max_bytes == 0 {
            return Ok(BoundedRead {
                text: String::new(),
                truncated: true,
                total_bytes,
                read_gaps: Vec::new(),
            });
        }
        return read_single_file_head_tail(
            source,
            max_bytes,
            max_bytes / 2,
            max_bytes - max_bytes / 2,
        );
    }
    let bytes = source.read_range(&mut file, 0, total_bytes)?;
    Ok(BoundedRead {
        text: String::from_utf8_lossy(&bytes).into_owned(),
        truncated: false,
        total_bytes,
        read_gaps: Vec::new(),
    })
}

#[cfg(test)]
fn read_file_bounded(path: &Path, max_bytes: usize) -> io::Result<BoundedRead> {
    read_source_bounded(&ArtifactSource::Exact(path.to_path_buf()), max_bytes)
}

fn read_single_file_head_tail(
    source: &ArtifactSource,
    max_bytes: usize,
    head_bytes: usize,
    tail_bytes: usize,
) -> io::Result<BoundedRead> {
    let (file, total_bytes) = source.sampled()?;
    read_sampled_head_tail(
        source,
        file,
        total_bytes,
        (max_bytes, head_bytes, tail_bytes),
        None,
    )
}

type ProjectSample<'a> = &'a dyn Fn(&mut ValidatedArtifact, u64, std::ops::Range<u64>) -> String;

fn read_sampled_head_tail(
    source: &ArtifactSource,
    mut file: ValidatedArtifact,
    total_bytes: u64,
    (max_bytes, head_bytes, tail_bytes): (usize, usize, usize),
    project: Option<ProjectSample<'_>>,
) -> io::Result<BoundedRead> {
    if total_bytes <= max_bytes as u64 {
        let text = if let Some(project) = project {
            project(&mut file, total_bytes, 0..total_bytes)
        } else {
            String::from_utf8_lossy(&source.read_range(&mut file, 0, total_bytes)?).into_owned()
        };
        return Ok(BoundedRead {
            text,
            truncated: false,
            total_bytes,
            read_gaps: Vec::new(),
        });
    }
    let head_len = head_bytes.min(max_bytes) as u64;
    let tail_len = tail_bytes.min(max_bytes.saturating_sub(head_len as usize)) as u64;
    let mut head =
        source.read_range(&mut file, 0, (head_len + max_bytes as u64).min(total_bytes))?;
    let tail_context = (tail_len + max_bytes as u64).min(total_bytes);
    let mut tail = if tail_len == 0 {
        Vec::new()
    } else {
        source.read_range(&mut file, total_bytes - tail_context, tail_context)?
    };
    let head_end = (head_len as usize).min(head.len());
    let tail_start = ((tail_context - tail_len) as usize).min(tail.len());
    let head_end =
        aft_base::text_boundary::preserve_token_boundaries(&head, 0..head_end, max_bytes).end;
    let tail_start = aft_base::text_boundary::preserve_token_boundaries(
        &tail,
        tail_start..tail.len(),
        max_bytes,
    )
    .start;
    head.truncate(head_end);
    tail.drain(..tail_start);
    if let Some(project) = project {
        let head = align_end_to_utf8(head);
        let tail = align_start_to_utf8(tail);
        let tail_start = total_bytes - tail.len() as u64;
        let omitted = tail_start.saturating_sub(head.len() as u64);
        let head = project(&mut file, total_bytes, 0..head.len() as u64);
        let tail = project(&mut file, total_bytes, tail_start..total_bytes);
        return Ok(BoundedRead {
            text: join_head_tail_bytes(head.into_bytes(), tail.into_bytes(), omitted),
            truncated: true,
            total_bytes,
            read_gaps: Vec::new(),
        });
    }
    let omitted = total_bytes.saturating_sub((head.len() + tail.len()) as u64);
    Ok(BoundedRead {
        text: join_head_tail_bytes(align_end_to_utf8(head), align_start_to_utf8(tail), omitted),
        truncated: true,
        total_bytes,
        read_gaps: Vec::new(),
    })
}

fn read_two_file_head_tail(
    first: &ArtifactSource,
    second: &ArtifactSource,
    max_bytes: usize,
    head_bytes: usize,
    tail_bytes: usize,
    project: Option<[ProjectSample<'_>; 2]>,
) -> (BoundedRead, usize) {
    // `first` is stdout and `second` stderr. A failed open or read still
    // renders as an empty stream, but is named in `read_gaps`.
    let mut gaps: [Option<String>; 2] = [None, None];
    let mut note = |index: usize, error: &io::Error| {
        gaps[index].get_or_insert_with(|| read_gap(["stdout", "stderr"][index], error));
    };
    let (mut first_file, first_len) = match first.sampled() {
        Ok((file, len)) => (Some(file), len),
        Err(error) => {
            note(0, &error);
            (None, 0)
        }
    };
    let (mut second_file, second_len) = match second.sampled() {
        Ok((file, len)) => (Some(file), len),
        Err(error) => {
            note(1, &error);
            (None, 0)
        }
    };
    let total_bytes = first_len.saturating_add(second_len);
    if total_bytes <= max_bytes as u64 {
        let mut read_all = |index: usize,
                            source: &ArtifactSource,
                            file: Option<&mut ValidatedArtifact>,
                            len: u64| {
            let Some(file) = file else {
                return String::new();
            };
            if let Some(project) = project {
                return project[index](file, len, 0..len);
            }
            Some(source.read_range(file, 0, len))
                .transpose()
                .unwrap_or_else(|error| {
                    note(index, &error);
                    None
                })
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default()
        };
        let first_text = read_all(0, first, first_file.as_mut(), first_len);
        let second_text = read_all(1, second, second_file.as_mut(), second_len);
        let boundary = first_text.len();
        // Like the capped join, never let stderr continue stdout's unfinished
        // last line; a stdout that ends its line needs no separator.
        let separator =
            if !first_text.is_empty() && !second_text.is_empty() && !first_text.ends_with('\n') {
                "\n"
            } else {
                ""
            };
        return (
            BoundedRead {
                text: format!("{first_text}{separator}{second_text}"),
                truncated: false,
                total_bytes,
                read_gaps: gaps.into_iter().flatten().collect(),
            },
            boundary,
        );
    }
    let head_budget = head_bytes.min(max_bytes);
    let (first_head, second_head) = split_stream_budget(first_len, second_len, head_budget);
    let tail_budget = tail_bytes.min(max_bytes.saturating_sub(first_head + second_head));
    let first_remaining = first_len.saturating_sub(first_head as u64);
    let second_remaining = second_len.saturating_sub(second_head as u64);
    let (first_tail, second_tail) =
        split_stream_budget(first_remaining, second_remaining, tail_budget);
    let mut read = |index: usize, source: &ArtifactSource, file, len, head, tail| {
        let result = if let Some(project) = project {
            let Some(file) = file else {
                return empty_bounded_read();
            };
            read_sampled_head_tail(
                source,
                file,
                len,
                (head + tail, head, tail),
                Some(project[index]),
            )
        } else {
            read_single_file_head_tail(source, head + tail, head, tail)
        };
        result.unwrap_or_else(|error| {
            note(index, &error);
            empty_bounded_read()
        })
    };
    let first_read = read(0, first, first_file, first_len, first_head, first_tail);
    let second_read = read(1, second, second_file, second_len, second_head, second_tail);
    let boundary = first_read.text.len();
    (
        BoundedRead {
            text: combine_streams(&first_read.text, &second_read.text),
            truncated: true,
            total_bytes,
            read_gaps: gaps.into_iter().flatten().collect(),
        },
        boundary,
    )
}

/// The line that names a capture that could not be read, so a failed read is
/// never mistaken for a command that printed nothing.
pub(super) fn read_gap(stream: &str, error: &io::Error) -> String {
    format!("[{stream} could not be read ({error}); the output above may be incomplete]")
}

/// Append one line per capture that could not be read after `text`. Returns
/// whether any was, which makes the output incomplete.
pub(crate) fn push_read_gaps(text: &mut String, gaps: &[String]) -> bool {
    for gap in gaps {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(gap);
    }
    !gaps.is_empty()
}

/// The tails of stdout (`first`) and stderr (`second`) within `max_bytes`,
/// whether that cut anything, and a line naming each capture that could not
/// be read. An unreadable capture contributes no text.
fn read_two_file_tails(
    first: &ArtifactSource,
    second: &ArtifactSource,
    max_bytes: usize,
) -> (String, bool, Vec<String>) {
    let mut gaps: [Option<String>; 2] = [None, None];
    let mut note = |index: usize, error: &io::Error| {
        gaps[index].get_or_insert_with(|| read_gap(["stdout", "stderr"][index], error));
    };
    let mut sample = |index: usize, source: &ArtifactSource| match source.sampled() {
        Ok((file, len)) => (Some(file), len),
        Err(error) => {
            note(index, &error);
            (None, 0)
        }
    };
    let (mut first_file, first_len) = sample(0, first);
    let (mut second_file, second_len) = sample(1, second);
    let total_bytes = first_len.saturating_add(second_len);
    if total_bytes <= max_bytes as u64 {
        let mut read_all = |index: usize,
                            source: &ArtifactSource,
                            file: Option<&mut ValidatedArtifact>,
                            len: u64| {
            file.map(|file| source.read_range(file, 0, len))
                .transpose()
                .unwrap_or_else(|error| {
                    note(index, &error);
                    None
                })
                .unwrap_or_default()
        };
        let first_bytes = read_all(0, first, first_file.as_mut(), first_len);
        let second_bytes = read_all(1, second, second_file.as_mut(), second_len);
        return (
            combine_streams(
                String::from_utf8_lossy(&first_bytes).as_ref(),
                String::from_utf8_lossy(&second_bytes).as_ref(),
            ),
            false,
            gaps.into_iter().flatten().collect(),
        );
    }
    let (first_budget, second_budget) = split_stream_budget(first_len, second_len, max_bytes);
    let (first_bytes, first_truncated) = read_source_tail_with_notice(first, first_budget, true)
        .unwrap_or_else(|error| {
            note(0, &error);
            (Vec::new(), first_len > first_budget as u64)
        });
    let (second_bytes, second_truncated) =
        read_source_tail(second, second_budget).unwrap_or_else(|error| {
            note(1, &error);
            (Vec::new(), second_len > second_budget as u64)
        });
    (
        combine_streams(
            String::from_utf8_lossy(&first_bytes).as_ref(),
            String::from_utf8_lossy(&second_bytes).as_ref(),
        ),
        first_truncated || second_truncated || total_bytes > max_bytes as u64,
        gaps.into_iter().flatten().collect(),
    )
}

pub(super) fn split_stream_budget(
    first_len: u64,
    second_len: u64,
    total_budget: usize,
) -> (usize, usize) {
    if total_budget == 0 {
        return (0, 0);
    }
    match (first_len > 0, second_len > 0) {
        (false, false) => (0, 0),
        (true, false) => (total_budget, 0),
        (false, true) => (0, total_budget),
        (true, true) => {
            let mut first_budget = total_budget / 2;
            let mut second_budget = total_budget - first_budget;
            redistribute_unused_budget(first_len, &mut first_budget, &mut second_budget);
            redistribute_unused_budget(second_len, &mut second_budget, &mut first_budget);
            (first_budget, second_budget)
        }
    }
}

fn redistribute_unused_budget(len: u64, own_budget: &mut usize, other_budget: &mut usize) {
    let needed = len.min(usize::MAX as u64) as usize;
    if needed < *own_budget {
        let spare = own_budget.saturating_sub(needed);
        *own_budget = needed;
        *other_budget = other_budget.saturating_add(spare);
    }
}

#[cfg(test)]
fn read_source_range(source: &ArtifactSource, start: u64, len: u64) -> io::Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let mut file = source.open()?;
    let mut bytes = source.read_range(&mut file, start, len)?;
    if start > 0 {
        bytes = align_start_to_utf8(bytes);
    }
    Ok(align_end_to_utf8(bytes))
}

#[cfg(test)]
fn read_file_range(path: &Path, start: u64, len: u64) -> io::Result<Vec<u8>> {
    read_source_range(&ArtifactSource::Exact(path.to_path_buf()), start, len)
}

fn join_head_tail_bytes(head: Vec<u8>, tail: Vec<u8>, truncated_bytes: u64) -> String {
    let mut output = String::from_utf8_lossy(&head).into_owned();
    if !output.ends_with('\n') {
        output.push('\n');
    }
    output.push_str("...<truncated ");
    output.push_str(&truncated_bytes.to_string());
    output.push_str(" bytes>...\n");
    output.push_str(&String::from_utf8_lossy(&tail));
    output
}

#[cfg(test)]
fn truncate_front(path: &Path, retain_bytes: u64) -> io::Result<u64> {
    super::persistence::replace_unregistered_with_tail(path, retain_bytes)
}

fn align_start_to_utf8(mut bytes: Vec<u8>) -> Vec<u8> {
    let mut start = 0;
    while start < bytes.len() && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    if start > 0 {
        bytes.drain(..start);
    }
    bytes
}

fn align_end_to_utf8(bytes: Vec<u8>) -> Vec<u8> {
    align_end_to_utf8_with(bytes, || {})
}

fn align_end_to_utf8_with(mut bytes: Vec<u8>, mut visit: impl FnMut()) -> Vec<u8> {
    while !bytes.is_empty() {
        visit();
        let last = bytes.len() - 1;
        if bytes[last] < 0x80 {
            break;
        }
        let lead_pos = if (bytes[last] & 0xC0) == 0x80 {
            let mut pos = last;
            while pos > 0 && (bytes[pos] & 0xC0) == 0x80 {
                visit();
                pos -= 1;
            }
            if (bytes[pos] & 0xC0) == 0xC0 {
                pos
            } else {
                // No lead byte exists for this continuation run. Discard the
                // whole run rather than rescanning it after each popped byte.
                bytes.truncate(if bytes[pos] < 0x80 { pos + 1 } else { pos });
                continue;
            }
        } else {
            last
        };
        let lead = bytes[lead_pos];
        debug_assert!(lead >= 0xC0, "lead byte must be >= 0xC0, got {lead:#x}");
        let expected = if lead < 0xE0 {
            1
        } else if lead < 0xF0 {
            2
        } else {
            3
        };
        if last - lead_pos >= expected {
            break;
        }
        bytes.truncate(lead_pos);
    }
    bytes
}
#[cfg(test)]
mod tests {
    #[test]
    fn token_boundaries_protect_live_capture_tails_and_both_input_edges() {
        use super::*;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("output");
        let token = "Az-012345_6789+/=BCDef";
        let input = format!(
            "head {}{token}{}{token}{} tail",
            " ".repeat(49),
            " ".repeat(200),
            " ".repeat(48)
        );
        std::fs::write(&path, input).unwrap();
        let source = ArtifactSource::Exact(path);
        let read = read_single_file_head_tail(&source, 128, 64, 64).unwrap();
        let (tail, truncated) = read_source_tail(&source, 64).unwrap();
        assert!(truncated);
        assert!(read.text.starts_with("head "));
        assert!(read.text.ends_with(" tail"));
        assert!(tail.ends_with(b" tail"));
        for piece in token.as_bytes().windows(8) {
            assert!(!read.text.as_bytes().windows(8).any(|bytes| bytes == piece));
            assert!(!tail.windows(8).any(|bytes| bytes == piece));
        }
    }

    use super::*;

    #[test]
    fn lifecycle_bounded_reads_ignore_growth_after_stat() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("stdout");
        let second = dir.path().join("stderr");
        std::fs::write(&first, "abcd").unwrap();
        std::fs::write(&second, "efgh").unwrap();
        let source = ArtifactSource::Exact(first.clone());
        let other = ArtifactSource::Exact(second);
        for operation in 0..4 {
            std::fs::write(&first, "abcd").unwrap();
            GROW_AFTER_STAT.with(|hook| *hook.borrow_mut() = Some(vec![b'x'; 1024]));
            let text = match operation {
                0 => read_source_bounded(&source, 8).unwrap().text,
                1 => read_single_file_head_tail(&source, 8, 4, 4).unwrap().text,
                2 => {
                    read_two_file_head_tail(&source, &other, 8, 4, 4, None)
                        .0
                        .text
                }
                _ => read_two_file_tails(&source, &other, 8).0,
            };
            assert!(
                !text.contains('x'),
                "operation {operation} read past its sampled length"
            );
        }
    }

    #[test]
    fn lifecycle_utf8_alignment_visits_invalid_suffix_once() {
        for prefix in [vec![], b"ascii".to_vec(), vec![0xff, 0xfe]] {
            let mut input = prefix.clone();
            input.extend(std::iter::repeat_n(0x80, 1024));
            let mut visits = 0;
            let output = align_end_to_utf8_with(input.clone(), || visits += 1);
            assert!(
                visits <= input.len() * 2,
                "invalid suffix was rescanned {visits} times"
            );
            let expected = if prefix.is_empty() {
                vec![]
            } else if prefix[0] == b'a' {
                prefix
            } else {
                input
            };
            assert_eq!(output, expected);
        }
    }

    // --- Regression tests for UTF-8 splitting at byte boundaries ---
    // CORRECT behavior: read_file_tail should not split UTF-8 characters.
    // These tests FAIL when the bug is present.

    #[test]
    fn read_file_tail_should_not_split_utf8_character() {
        // "AAAA€" = 7 bytes (4 ASCII + 3-byte €).
        // 2-byte tail reads bytes [5,6] = 0x82 0xAC - incomplete trailing
        // bytes of €. from_utf8_lossy produces U+FFFD.
        // CORRECT: no replacement character should appear.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout");
        std::fs::write(&path, "AAAA€".as_bytes()).unwrap();
        let (bytes, _truncated) = read_file_tail(&path, 2).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains('\u{FFFD}'),
            "read_file_tail should not produce replacement characters, got: {:?}",
            text
        );
    }

    #[test]
    fn truncate_front_should_not_split_utf8_character() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout");
        std::fs::write(&path, "AAAA€".as_bytes()).unwrap();
        truncate_front(&path, 2).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains('\u{FFFD}'),
            "truncate_front should not produce replacement characters, got: {:?}",
            text
        );
    }

    #[test]
    fn read_file_tail_should_not_split_4byte_utf8() {
        // "AAAA😀" = 4 + 4 = 8 bytes. 2-byte tail reads bytes [6,7] = incomplete.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout");
        std::fs::write(&path, "AAAA😀".as_bytes()).unwrap();
        let (bytes, _truncated) = read_file_tail(&path, 2).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains('\u{FFFD}'),
            "read_file_tail should not produce replacement characters for 4-byte chars, got: {:?}",
            text
        );
    }

    #[test]
    fn read_file_range_end_boundary_should_not_split_utf8() {
        // "AAAA€" = 7 bytes. read_file_range(path, 0, 5) reads bytes [0..5].
        // byte 4 = 0xE2 (lead of €), byte 5 = 0x82 (continuation) — not included.
        // End at byte 5 splits after the lead byte. align_end_to_utf8 should trim it.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout");
        std::fs::write(&path, "AAAA€".as_bytes()).unwrap();
        let bytes = read_file_range(&path, 0, 5).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains('\u{FFFD}'),
            "read_file_range should not produce replacement characters at end boundary, got: {:?}",
            text
        );
    }

    #[test]
    fn ascii_content_unaffected_by_alignment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout");
        let content = b"hello world\nline two\n";
        std::fs::write(&path, content).unwrap();
        let (bytes, truncated) = read_file_tail(&path, 10).unwrap();
        assert!(truncated);
        assert_eq!(bytes, b"\nline two\n");
    }

    #[test]
    fn read_file_range_start_boundary_should_not_split_utf8() {
        // "Hello€World" = 5 + 3 + 5 = 13 bytes.
        // read_file_range(path, 5, 4) reads bytes [5..9]:
        // bytes 5-7 = € (0xE2 0x82 0xAC), byte 8 = 'W'.
        // Start at byte 5 = 0xE2 (lead byte) — aligned, no split.
        // End at byte 9 = 'o' — aligned, no split.
        // But read_file_range(path, 6, 2) reads bytes [6..8]:
        // byte 6 = 0x82 (continuation), byte 7 = 0xAC (continuation).
        // Start at byte 6 splits inside €. align_start_to_utf8 should skip.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout");
        std::fs::write(&path, b"Hello\xe2\x82\xacWorld").unwrap();
        let bytes = read_file_range(&path, 6, 2).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains('\u{FFFD}'),
            "read_file_range with start>0 should not produce replacement characters, got: {:?}",
            text
        );
    }

    // --- Regression test for stdout/stderr interleaving ---
    // This test documents the limitation: stdout always comes before stderr
    // in the combined output, regardless of temporal write order.
    // It does not assert correct interleaving (that would require a redesign)
    // but verifies the current behavior is what we expect.

    #[test]
    fn read_tail_names_an_unreadable_capture_instead_of_an_empty_preview() {
        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("stdout");
        let stderr_path = dir.path().join("stderr");
        // stdout is missing, so it cannot be opened.
        std::fs::write(&stderr_path, b"warning: kept\n").unwrap();
        let buffer = BgBuffer::new(stdout_path.clone(), stderr_path.clone());
        // Both the whole-output and the over-budget tail reads.
        for budget in [1024, 8] {
            let (text, truncated) = buffer.read_tail(budget);
            assert!(
                text.contains("[stdout could not be read (")
                    && text.ends_with("); the output above may be incomplete]"),
                "budget {budget}: {text:?}"
            );
            assert!(
                truncated,
                "budget {budget}: a gap makes the preview incomplete"
            );
        }
        assert!(buffer.read_tail(1024).0.starts_with("warning: kept\n"));

        std::fs::write(&stdout_path, b"").unwrap();
        let (text, truncated) = buffer.read_tail(1024);
        assert_eq!(text, "warning: kept\n", "an empty capture is not a gap");
        assert!(!truncated);
    }

    #[test]
    fn read_tail_names_an_unreadable_pty_capture() {
        let dir = tempfile::tempdir().unwrap();
        let buffer = BgBuffer::Pty {
            combined: ArtifactSource::Exact(dir.path().join("pty")),
        };
        let (text, truncated) = buffer.read_tail(1024);
        assert!(
            text.starts_with("[pty could not be read (")
                && text.ends_with("); the output above may be incomplete]"),
            "{text:?}"
        );
        assert!(truncated);
    }

    #[test]
    fn read_tail_puts_stdout_before_stderr() {
        // Write stdout and stderr to separate files, then verify
        // the combined output has stdout content before stderr content.
        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("stdout");
        let stderr_path = dir.path().join("stderr");
        std::fs::write(&stdout_path, b"stdout-line\n").unwrap();
        std::fs::write(&stderr_path, b"stderr-line\n").unwrap();
        let buffer = BgBuffer::new(stdout_path, stderr_path);
        let (text, _) = buffer.read_tail(1024);
        let stdout_pos = text.find("stdout-line").unwrap();
        let stderr_pos = text.find("stderr-line").unwrap();
        assert!(
            stdout_pos < stderr_pos,
            "stdout should come before stderr in combined output"
        );
    }

    #[test]
    fn read_tail_preserves_each_stream_tail_when_combined_cap_truncates() {
        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("stdout");
        let stderr_path = dir.path().join("stderr");
        std::fs::write(
            &stdout_path,
            format!(
                "{}
error: stdout boom
",
                "stdout noise
"
                .repeat(20)
            ),
        )
        .unwrap();
        std::fs::write(
            &stderr_path,
            format!(
                "{}
stderr tail
",
                "stderr noise
"
                .repeat(200)
            ),
        )
        .unwrap();
        let buffer = BgBuffer::new(stdout_path, stderr_path);

        let (text, truncated) = buffer.read_tail(160);

        assert!(truncated);
        assert!(text.contains("error: stdout boom"));
        assert!(text.contains("stderr tail"));
    }

    #[test]
    fn read_combined_head_tail_preserves_each_stream_tail() {
        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("stdout");
        let stderr_path = dir.path().join("stderr");
        std::fs::write(
            &stdout_path,
            format!(
                "stdout head
{}
ERROR: stdout final
",
                "x".repeat(512)
            ),
        )
        .unwrap();
        std::fs::write(
            &stderr_path,
            format!(
                "stderr head
{}
stderr final
",
                "y".repeat(2048)
            ),
        )
        .unwrap();
        let buffer = BgBuffer::new(stdout_path, stderr_path);

        let read = buffer.read_combined_head_tail(256, 64, 192);

        assert!(read.truncated);
        assert!(read.text.contains("ERROR: stdout final"));
        assert!(read.text.contains("stderr final"));
        let (split_read, boundary) = buffer.read_combined_head_tail_with_boundary(256, 64, 192);
        assert_eq!(split_read, read);
        assert!(split_read.text[..boundary].ends_with("ERROR: stdout final\n"));
        assert!(split_read.text[boundary..].ends_with("stderr final\n"));
    }

    /// The two captures are concatenated, so stderr must start on its own line
    /// when stdout's last record has no newline, whether or not the combined
    /// read is capped. A stdout that already ends its line gets no blank line.
    #[test]
    fn combined_read_keeps_stderr_on_its_own_line() {
        let dir = tempfile::tempdir().unwrap();
        let stdout_path = dir.path().join("stdout");
        let stderr_path = dir.path().join("stderr");
        std::fs::write(&stdout_path, "one").unwrap();
        std::fs::write(&stderr_path, "two\n").unwrap();
        let buffer = BgBuffer::new(stdout_path.clone(), stderr_path.clone());

        let (read, boundary) = buffer.read_combined_head_tail_with_boundary(1024, 512, 512);
        assert!(!read.truncated);
        assert_eq!(read.text, "one\ntwo\n");
        assert_eq!(&read.text[..boundary], "one");

        std::fs::write(&stderr_path, format!("two\n{}\nlast\n", "y".repeat(256))).unwrap();
        let capped = buffer.read_combined_head_tail(64, 32, 32);
        assert!(capped.truncated);
        assert!(capped.text.starts_with("one\n"), "{:?}", capped.text);

        std::fs::write(&stdout_path, "one\n").unwrap();
        std::fs::write(&stderr_path, "two\n").unwrap();
        let read = buffer.read_combined_head_tail(1024, 512, 512);
        assert_eq!(read.text, "one\ntwo\n");
    }

    #[test]
    fn read_file_bounded_returns_head_and_tail_for_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout");
        std::fs::write(
            &path,
            format!(
                "HEAD
{}
TAIL",
                "x".repeat(256)
            ),
        )
        .unwrap();

        let read = read_file_bounded(&path, 64).unwrap();

        assert!(read.truncated);
        assert!(read.text.contains("HEAD"));
        assert!(read.text.contains("TAIL"));
        assert!(read.text.contains("...<truncated "));
    }

    #[test]
    fn truncate_front_reports_prefix_bytes_removed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stdout");
        std::fs::write(
            &path,
            b"early root cause
late tail
",
        )
        .unwrap();

        let removed = truncate_front(&path, 10).unwrap();
        let retained = std::fs::read_to_string(&path).unwrap();

        assert!(removed > 0);
        assert!(!retained.contains("early root cause"));
        assert!(retained.contains("late tail"));
    }
    #[test]
    fn recovered_read_diagnostics_preserve_output_and_report_missing_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let stdout = dir.path().join("stdout");
        let stderr = dir.path().join("missing-stderr");
        std::fs::write(&stdout, b"recovered-output").unwrap();
        let buffer = BgBuffer::new(stdout.clone(), stderr.clone());
        with_recovered_read_diagnostics("diagnostic-task", || {
            let read = buffer.read_combined_head_tail(1024, 512, 512);
            assert_eq!(read.text, "recovered-output");
            let messages = RECOVERED_READ_DIAGNOSTICS
                .with(|slot| slot.borrow().as_ref().unwrap().messages.clone());
            assert!(
                messages.iter().any(
                    |message| message.contains("operation=read_range result=ok bytes=Some(16)")
                ),
                "successful stdout read was not logged: {messages:?}"
            );
            assert!(
                messages
                    .iter()
                    .any(|message| message.contains(&stderr.display().to_string())
                        && message.contains("operation=open result=error kind=NotFound")),
                "missing stderr read was not logged: {messages:?}"
            );
        });
        assert!(
            RECOVERED_READ_DIAGNOSTICS.with(|slot| slot.borrow().is_none()),
            "recovered-read scope leaked to the next render"
        );
    }
}
