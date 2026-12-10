//! Pollers may reuse an observation, but reads still use the validated layout.

use super::*;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;

#[derive(Default)]
pub(super) struct TaskPollObservations {
    #[cfg(unix)]
    preview: Mutex<Option<Box<Preview>>>,
    #[cfg(unix)]
    watch: Mutex<Option<Box<CaptureStamp>>>,
}

#[cfg(unix)]
struct Preview {
    stamp: CaptureStamp,
    max_bytes: usize,
    result: (String, bool),
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct PathStamp {
    id: (u64, u64),
    changed: (i64, i64),
    modified: (i64, i64),
    len: u64,
}

#[cfg(unix)]
impl PathStamp {
    fn read(path: &Path, directory: bool) -> Option<Self> {
        #[cfg(test)]
        super::super::persistence::work_counts::record_stat();
        let m = fs::symlink_metadata(path).ok()?;
        if !(if directory {
            m.is_dir()
        } else {
            m.is_file() && m.nlink() == 1
        }) {
            return None;
        }
        Some(Self {
            id: (m.dev(), m.ino()),
            changed: (m.ctime(), m.ctime_nsec()),
            modified: (m.mtime(), m.mtime_nsec()),
            len: m.len(),
        })
    }
}

#[cfg(unix)]
#[derive(PartialEq, Eq)]
pub(super) struct CaptureStamp {
    layout: [PathStamp; 5],
    primary: PathStamp,
    stderr: Option<PathStamp>,
}

#[cfg(unix)]
impl CaptureStamp {
    pub(super) fn read(paths: &TaskPaths, mode: &BgMode) -> Option<Self> {
        use super::super::persistence::TaskLayout;

        if paths.layout != TaskLayout::Directory {
            return None;
        }
        let session = PathStamp::read(&paths.session_dir, true)?;
        // The resolver refuses a task with both layouts, even when the marker
        // and captures in its directory haven't changed.
        #[cfg(test)]
        super::super::persistence::work_counts::record_stat();
        if !matches!(
            fs::symlink_metadata(paths.session_dir.join(format!("{}.json", paths.task_id))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        ) {
            return None;
        }
        let layout = [
            session,
            PathStamp::read(&paths.dir, true)?,
            PathStamp::read(&paths.control_dir, true)?,
            PathStamp::read(&paths.io_dir, true)?,
            PathStamp::read(&paths.json, false)?,
        ];
        let (primary, stderr) = match mode {
            BgMode::Pipes => (
                PathStamp::read(&paths.stdout, false)?,
                Some(PathStamp::read(&paths.stderr, false)?),
            ),
            BgMode::Pty => (PathStamp::read(&paths.pty, false)?, None),
        };
        Some(Self {
            layout,
            primary,
            stderr,
        })
    }

    fn cursors_at_end(&self, (stdout, stderr, pty): (u64, u64, u64)) -> bool {
        match &self.stderr {
            Some(file) => stdout == self.primary.len && stderr == file.len,
            None => pty == self.primary.len,
        }
    }
}

impl TaskPollObservations {
    pub(super) fn clear_preview(&self) {
        #[cfg(unix)]
        self.preview
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    }

    fn running_output_preview(
        &self,
        _paths: &TaskPaths,
        buffer: &BgBuffer,
        max_bytes: usize,
    ) -> (String, bool) {
        #[cfg(unix)]
        {
            // Keep at most one ordinary preview per task, never an arbitrarily
            // large buffer from a caller requesting more history.
            if max_bytes <= RUNNING_OUTPUT_PREVIEW_BYTES {
                let before = CaptureStamp::read(_paths, &BgMode::Pipes);
                let mut cached = self
                    .preview
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(preview) = cached.as_deref() {
                    if before.as_ref() == Some(&preview.stamp) && preview.max_bytes == max_bytes {
                        return preview.result.clone();
                    }
                }
                let (mut text, truncated, gaps) = buffer.read_tail_with_gaps(max_bytes);
                let incomplete = super::super::buffer::push_read_gaps(&mut text, &gaps);
                let result = (text, truncated || incomplete);
                // Never remember a refused read or associate bytes with a
                // stamp taken only after a concurrent write/replacement.
                *cached = before
                    .filter(|stamp| {
                        !incomplete
                            && CaptureStamp::read(_paths, &BgMode::Pipes).as_ref() == Some(stamp)
                    })
                    .map(|stamp| {
                        Box::new(Preview {
                            stamp,
                            max_bytes,
                            result: result.clone(),
                        })
                    });
                return result;
            }
        }
        buffer.read_tail(max_bytes)
    }
}

impl BgTask {
    pub(super) fn sandbox_marker_present(&self) -> bool {
        const MARKER: &[u8] = b"sandbox_unavailable";
        // An empty marker is created at launch. Only positive observations
        // need to resolve the layout and read the marker's contents.
        #[cfg(test)]
        super::super::persistence::work_counts::record_stat();
        fs::symlink_metadata(&self.paths.sandbox_unavailable)
            .is_ok_and(|m| m.is_file() && m.len() == MARKER.len() as u64)
            && open_task_artifact(&self.paths, TaskArtifact::SandboxUnavailable)
                .and_then(|mut file| file.read_all())
                .is_ok_and(|bytes| bytes == MARKER)
    }

    pub(super) fn poll_output_preview(
        &self,
        state: &BgTaskState,
        max_bytes: usize,
    ) -> (String, bool) {
        if state.metadata.mode == BgMode::Pty {
            (String::new(), false)
        } else if state.metadata.is_terminal() {
            state
                .terminal_output_cache
                .as_ref()
                .map(|cache| (cache.output_preview.clone(), cache.output_truncated))
                .unwrap_or_default()
        } else if max_bytes == 0 {
            (String::new(), false)
        } else {
            self.poll_artifacts
                .running_output_preview(&self.paths, &state.buffer, max_bytes)
        }
    }

    #[cfg(unix)]
    pub(super) fn watch_captures_unchanged(
        &self,
        stamp: &CaptureStamp,
        cursors: (u64, u64, u64),
    ) -> bool {
        stamp.cursors_at_end(cursors)
            && self
                .poll_artifacts
                .watch
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_deref()
                == Some(stamp)
    }

    #[cfg(unix)]
    pub(super) fn remember_watch_captures(&self, stamp: Option<CaptureStamp>) {
        *self
            .poll_artifacts
            .watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = stamp.map(Box::new);
    }
}
