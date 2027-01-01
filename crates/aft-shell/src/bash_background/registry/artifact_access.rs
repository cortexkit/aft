//! Artifact ownership checks and reads for background tasks.

use super::*;
use crate::bash_background::capture_cut::{self, ArtifactPageSource, SampledArtifactPage};
use crate::bash_background::persistence::ValidatedArtifact;

pub(super) fn canonical_artifact_root(paths: &TaskPaths) -> PathBuf {
    fs::canonicalize(&paths.io_dir).unwrap_or_else(|_| paths.io_dir.clone())
}

/// The artifacts a session may name by their path.
const SESSION_ARTIFACTS: [TaskArtifact; 5] = [
    TaskArtifact::Stdout,
    TaskArtifact::Stderr,
    TaskArtifact::Exit,
    TaskArtifact::Pty,
    TaskArtifact::Combined,
];

fn read_whole_artifact(mut file: ValidatedArtifact) -> Result<Vec<u8>, String> {
    #[cfg(any(test, feature = "test-support"))]
    ARTIFACT_READ_ALL_CALLS.with(|calls| calls.set(calls.get() + 1));
    file.read_all()
        .map_err(|error| format!("artifact_refused: {error}"))
}

impl BgTaskRegistry {
    /// Return whether `path` is an exact artifact registered to `session_id`.
    ///
    /// The requested path is canonicalized and compared with exact artifact
    /// names under the task directory identity captured at registration time.
    /// Deliberately do not grant access by `bash-tasks` directory prefix: a
    /// prefix exception would expose unrelated files and could be widened
    /// through symlinks or directory replacement.
    pub fn is_session_owned_artifact_path(&self, session_id: &str, path: &Path) -> bool {
        if aft_base::network_share::withheld(path) {
            return false;
        }
        let Ok(requested) = fs::canonicalize(path) else {
            return false;
        };
        self.is_session_owned_artifact_at_resolved_path(session_id, &requested)
    }

    /// Check an already canonical path. Recheck a positive match before using it to grant access.
    #[doc(hidden)]
    pub fn is_session_owned_artifact_at_resolved_path(
        &self,
        session_id: &str,
        requested: &Path,
    ) -> bool {
        // A cached permission for an exact path is not a cache of who owns
        // the command. Adoption can transfer a task after that path was seen.
        if let Some((session_dir, task_id)) = task_artifact_location(requested) {
            if self.has_personal_claim(session_id, task_id)
                && !super::super::persistence::resolve_uninitialized_task_layout(
                    session_dir,
                    task_id,
                )
                .and_then(|resolved| read_task_at(&resolved))
                .is_ok_and(|metadata| self.metadata_allows_current(&metadata))
            {
                return false;
            }
        }
        let registered = self.inner.tasks.lock().is_ok_and(|tasks| {
            tasks
                .artifact_owner(session_id, requested, &SESSION_ARTIFACTS)
                .is_some()
        });
        if registered {
            return requested.is_file();
        }
        self.persisted_artifact_owner(session_id, requested)
            .is_some()
    }

    pub fn is_readable_session_owned_artifact_path(&self, session_id: &str, path: &Path) -> bool {
        let Ok(requested) = fs::canonicalize(path) else {
            return false;
        };
        self.is_session_owned_artifact_path(session_id, &requested)
            && fs::symlink_metadata(&requested).is_ok_and(|metadata| {
                metadata.is_file() && !task_access::has_multiple_hard_links(&metadata)
            })
    }

    fn persisted_artifact_owner(&self, session_id: &str, requested: &Path) -> Option<()> {
        let cached = self
            .inner
            .persisted_artifact_owners
            .lock()
            .ok()?
            .get(requested)
            .cloned();
        if let Some((owner, snapshot)) = cached {
            if owner != session_id {
                return None;
            }
            let io = snapshot.reopen().ok()?;
            return io
                .open_file(requested.file_name()?, false)
                .is_ok()
                .then_some(());
        }
        // A task record may not have been loaded since the daemon restarted.
        // Check the record named by the output path, not neighboring tasks or files.
        let (session_dir, task_id) = task_artifact_location(requested)?;
        if session_dir.parent()?.file_name()? != "bash-tasks"
            || session_dir.file_name()?.to_str()? != crate::backup::hash_session(session_id)
        {
            return None;
        }
        let resolved =
            super::super::persistence::resolve_uninitialized_task_layout(session_dir, task_id)
                .ok()?;
        let metadata = read_task_at(&resolved).ok()?;
        if metadata.session_id != session_id {
            return None;
        }
        let allowed = SESSION_ARTIFACTS
            .into_iter()
            .any(|artifact| resolved.paths.artifact_path(artifact) == requested);
        if !allowed
            || resolved
                .dirs
                .io
                .open_file(requested.file_name()?, false)
                .is_err()
        {
            return None;
        }
        let snapshot = resolved.dirs.io.snapshot().ok()?;
        self.inner
            .persisted_artifact_owners
            .lock()
            .ok()?
            .insert(requested.to_path_buf(), (session_id.to_string(), snapshot));
        Some(())
    }

    pub fn read_artifact_path(
        &self,
        session_id: &str,
        path: &Path,
    ) -> Option<Result<Vec<u8>, String>> {
        Some(
            self.open_artifact_path(session_id, path)?
                .and_then(read_whole_artifact),
        )
    }

    /// Open the artifact at `path` for its session, with the same checks as
    /// [`Self::read_artifact`]. `None` when it is no artifact of the session.
    pub fn open_artifact_path(
        &self,
        session_id: &str,
        path: &Path,
    ) -> Option<Result<ValidatedArtifact, String>> {
        let requested = fs::canonicalize(path).ok()?;
        let tasks = self.inner.tasks.lock().ok()?;
        let (task_id, artifact) =
            tasks.artifact_owner(session_id, &requested, &TaskArtifact::ALL)?;
        drop(tasks);
        Some(self.open_artifact(&task_id, session_id, artifact))
    }

    /// Read one bounded raw page. Continue at the returned byte offset; it is
    /// the actual read endpoint, not a promise that the artifact is exhausted.
    pub fn read_artifact_range(
        &self,
        task_id: &str,
        session_id: &str,
        artifact: TaskArtifact,
        offset: u64,
    ) -> Result<(Vec<u8>, u64), String> {
        let page = self.read_artifact_page(task_id, session_id, artifact, offset)?;
        Ok((page.bytes, page.next_offset))
    }

    /// Bound artifact access as well as the scan loop: a slow disk must not
    /// spend the watch's reply-delivery margin inside a single page read.
    pub fn read_artifact_page_until(
        &self,
        task_id: &str,
        session_id: &str,
        artifact: TaskArtifact,
        offset: u64,
        deadline: Instant,
    ) -> std::io::Result<ArtifactPage> {
        let paths = self
            .task_paths_for_session(task_id, session_id)
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "task_not_found"))?;
        let registry = self.clone();
        let task_id = task_id.to_owned();
        let session_id = session_id.to_owned();
        #[cfg(any(test, feature = "test-support"))]
        let delay = ARTIFACT_PAGE_DELAY.with(std::cell::Cell::get);
        crate::bounded_io::run(&paths.dir, Some(deadline), move |_| {
            #[cfg(any(test, feature = "test-support"))]
            let previous = ARTIFACT_PAGE_DELAY.with(|value| value.replace(delay));
            let result = registry
                .read_artifact_page(&task_id, &session_id, artifact, offset)
                .map_err(std::io::Error::other);
            #[cfg(any(test, feature = "test-support"))]
            ARTIFACT_PAGE_DELAY.with(|value| value.set(previous));
            result
        })
    }

    pub fn read_artifact_page(
        &self,
        task_id: &str,
        session_id: &str,
        artifact: TaskArtifact,
        offset: u64,
    ) -> Result<ArtifactPage, String> {
        let mut page = self
            .read_artifact_page_context(task_id, session_id, artifact, offset)?
            .page;
        page.limit_to_one_page();
        Ok(page)
    }

    pub fn read_artifact_page_context(
        &self,
        task_id: &str,
        session_id: &str,
        artifact: TaskArtifact,
        offset: u64,
    ) -> Result<SampledArtifactPage, String> {
        validate_task_id(task_id).map_err(|error| error.to_string())?;
        let paths = self
            .task_paths_for_session(task_id, session_id)
            .ok_or_else(|| "task_not_found".to_string())?;
        let after_sample = || {
            #[cfg(test)]
            ARTIFACT_RANGE_AFTER_STAT.with(|hook| {
                if let Some(run) = hook.borrow_mut().take() {
                    run(&paths);
                }
            });
            #[cfg(any(test, feature = "test-support"))]
            if let Some(delay) = ARTIFACT_PAGE_DELAY.with(std::cell::Cell::get) {
                std::thread::sleep(delay);
            }
        };
        capture_cut::read_page_context_with(&paths, artifact, offset, after_sample)
            .map_err(|error| format!("artifact_refused: {error}"))
    }

    pub fn read_artifact(
        &self,
        task_id: &str,
        session_id: &str,
        artifact: TaskArtifact,
    ) -> Result<Vec<u8>, String> {
        self.open_artifact(task_id, session_id, artifact)
            .and_then(read_whole_artifact)
    }

    fn open_artifact(
        &self,
        task_id: &str,
        session_id: &str,
        artifact: TaskArtifact,
    ) -> Result<ValidatedArtifact, String> {
        validate_task_id(task_id).map_err(|error| error.to_string())?;
        let paths = self
            .task_paths_for_session(task_id, session_id)
            .ok_or_else(|| "task_not_found".to_string())?;
        open_task_artifact(&paths, artifact).map_err(|error| format!("artifact_refused: {error}"))
    }

    pub fn masked_status_page(
        &self,
        task_id: &str,
        artifact: TaskArtifact,
        from: u64,
        bytes: &[u8],
    ) -> String {
        self.masked_status_page_with_display(task_id, artifact, (from, bytes), None, false, None)
            .0
    }

    /// The display record uses the same masked capture text as the reply,
    /// without notices and only when the caller can record that task's text.
    pub fn masked_status_page_with_display(
        &self,
        task_id: &str,
        artifact: TaskArtifact,
        (from, bytes): (u64, &[u8]),
        scope: Option<(&str, Option<&TaskPaths>)>,
        capture_display: bool,
        mut source: Option<&mut ArtifactPageSource>,
    ) -> (String, Option<String>, String) {
        const MASK_CHUNK_BYTES: usize = 4 * 1024;
        let mut text = String::new();
        let mut display = String::new();
        let mut content = String::new();
        let mut shown = bytes.is_empty();
        let mut authorized = capture_display;
        let mut unavailable_lines = 0_u64;
        let mut last_unavailable_line = None;
        let mut context_notice = false;
        let mut append = |start: usize,
                          rendered: Result<
            (String, bool, bool),
            completion_preview::UnavailablePreview,
        >| {
            match rendered {
                Ok((part, same_source, skipped_prefix)) => {
                    if skipped_prefix && !context_notice {
                        text.push_str(completion_preview::TRUNCATED_PREVIEW_WITHHELD);
                        text.push('\n');
                        context_notice = true;
                    }
                    authorized &= same_source;
                    if authorized {
                        display.push_str(&part);
                        shown |= !skipped_prefix || !part.is_empty();
                    }
                    text.push_str(&part);
                    content.push_str(&part);
                }
                Err(unavailable) if unavailable.line_limit => {
                    let line = bytes[..start]
                        .iter()
                        .rposition(|byte| *byte == b'\n')
                        .map_or(0, |index| index + 1);
                    if last_unavailable_line != Some(line) {
                        unavailable_lines = unavailable_lines.saturating_add(1);
                        last_unavailable_line = Some(line);
                    }
                }
                Err(unavailable) if !context_notice => {
                    if !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text.push_str(unavailable.reason);
                    text.push('\n');
                    context_notice = true;
                }
                Err(_) => {}
            }
        };
        let mut render = |start, end| {
            self.masked_agent_page_range(
                task_id,
                artifact,
                from + start as u64..from + end as u64,
                scope,
                source.as_deref_mut(),
            )
        };
        let mut start = 0;
        while start < bytes.len() {
            let limit = (start + MASK_CHUNK_BYTES).min(bytes.len());
            let mut end = bytes[start..limit]
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map(|index| start + index + 1)
                .unwrap_or(limit);
            if end < bytes.len() {
                let mut boundary = end;
                for _ in 0..3 {
                    if boundary > start && bytes[boundary] & 0xc0 == 0x80 {
                        boundary -= 1;
                    } else {
                        break;
                    }
                }
                let width = bytes[boundary].leading_ones() as usize;
                if (2..=4).contains(&width)
                    && boundary < end
                    && boundary + width <= bytes.len()
                    && end < boundary + width
                    && std::str::from_utf8(&bytes[boundary..boundary + width]).is_ok()
                {
                    end = boundary;
                }
            }
            // Source boundaries must not bisect a character: the mask renderer
            // deliberately widens ranges, which would otherwise repeat it.
            let rendered = render(start, end);
            if matches!(&rendered, Err(unavailable) if !unavailable.restart)
                && bytes[start..end]
                    .strip_suffix(b"\n")
                    .unwrap_or(&bytes[start..end])
                    .contains(&b'\n')
            {
                // A chunk may mix a partial or over-limit line with short
                // complete lines. Retry each line with the surrounding bytes
                // needed for masking.
                let mut from = start;
                for line in bytes[start..end].split_inclusive(|byte| *byte == b'\n') {
                    let to = from + line.len();
                    append(from, render(from, to));
                    from = to;
                }
            } else {
                append(start, rendered);
            }
            start = end;
        }
        if unavailable_lines > 0 {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&super::super::watch_lines::unavailable_page_text(
                unavailable_lines,
            ));
        }
        (text, (shown && authorized).then_some(display), content)
    }

    fn masked_agent_page_range(
        &self,
        id: &str,
        artifact: TaskArtifact,
        range: std::ops::Range<u64>,
        scope: Option<(&str, Option<&TaskPaths>)>,
        source: Option<&mut ArtifactPageSource>,
    ) -> Result<(String, bool, bool), completion_preview::UnavailablePreview> {
        use super::completion_preview::{
            watch_preview_source_range, UnavailablePreview, TRUNCATED_PREVIEW_WITHHELD,
            WATCH_PREVIEW_LINE_CAP_BYTES,
        };
        let unavailable = || UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD);
        let task = self.task(id);
        let paths = scope
            .and_then(|(_, paths)| paths)
            .or_else(|| task.as_ref().map(|task| &task.paths))
            .ok_or_else(unavailable)?;
        let live = task.as_deref().filter(|task| task.paths.dir == paths.dir);
        let metadata = if let Some(task) = live {
            task.lock_state()
                .map_err(|_| unavailable())?
                .metadata
                .clone()
        } else {
            let resolved =
                resolve_task_layout(&paths.session_dir, id).map_err(|_| unavailable())?;
            read_task_at(&resolved).map_err(|_| unavailable())?
        };
        if scope.is_some_and(|(session, _)| session != metadata.session_id)
            || metadata.task_id != id
            || !self.metadata_allows_current(&metadata)
        {
            return Err(unavailable());
        }
        let values = super::agent_output::agent_secret_values(self, &metadata, live)?;
        let mut opened;
        let sampled = source.is_some();
        let (file, len, removed) = if let Some(source) = source {
            (&mut source.file, source.len, source.removed_prefix)
        } else {
            opened = capture_cut::sample_with_cut(paths, artifact).map_err(|_| unavailable())?;
            (&mut opened.0, opened.1, opened.2)
        };
        let len = usize::try_from(len).map_err(|_| unavailable())?;
        let (mut from, to) = (
            usize::try_from(range.start).map_err(|_| unavailable())?,
            usize::try_from(range.end).map_err(|_| unavailable())?,
        );
        if to > len || from > to {
            return Err(unavailable());
        }
        let source = watch_preview_source_range(from..to, len).ok_or_else(unavailable)?;
        let bytes = file
            .read_range(source.start as u64, source.len() as u64)
            .map_err(|_| unavailable())?;
        if bytes.len() != source.len() {
            return Err(unavailable());
        }
        let mut skipped_prefix = false;
        if source.start == 0 && removed != 0 {
            // After a disk cut, the leading line may be part of a credential.
            let prefix = &bytes[..bytes.len().min(WATCH_PREVIEW_LINE_CAP_BYTES)];
            let skip = prefix
                .iter()
                .position(|&b| b == b'\n')
                .map_or(prefix.len(), |newline| newline + 1);
            if from < skip {
                skipped_prefix = true;
                if to <= skip {
                    return Ok((String::new(), live.is_some(), true));
                }
                from = skip;
            }
        }
        if source.end == len {
            // The capture can stop inside a credential that no rule for a
            // whole one matches. A finished command may do so only in a JSON
            // value; a running one can still complete any of them.
            let text = String::from_utf8_lossy(&bytes);
            // The task can finish after sampling the page. A sampled end that
            // grew meanwhile is not a terminal boundary for checking secrets.
            let terminal_end = metadata.status.is_terminal()
                && (!sampled || file.len().is_ok_and(|current| current == len as u64));
            let cut = if terminal_end {
                crate::log_redact::open_json_secret_value_start(&text, text.len())
                    .map(|_| super::pipe_tail::ready_end(&bytes, &values))
            } else {
                Some(super::pipe_tail::ready_end(&bytes, &values))
            };
            if cut.is_some_and(|cut| to - source.start > cut) {
                return Err(unavailable());
            }
        }
        let range = from - source.start..to - source.start;
        let boundaries = (source.start == 0, source.end == len);
        let text = Self::mask_agent_stream_window(
            &bytes,
            range,
            boundaries,
            &values,
            metadata.completion_ticket_digest.as_deref(),
        )?;
        Ok((text, live.is_some(), skipped_prefix))
    }

    pub fn masked_watch_range(
        &self,
        task_id: &str,
        artifact: TaskArtifact,
        from: u64,
        to: u64,
    ) -> String {
        self.masked_watch_range_checked(task_id, artifact, from, to)
            .unwrap_or_else(|unavailable| unavailable.reason.to_string())
    }

    pub(super) fn masked_watch_range_checked(
        &self,
        task_id: &str,
        artifact: TaskArtifact,
        from: u64,
        to: u64,
    ) -> Result<String, completion_preview::UnavailablePreview> {
        self.masked_watch_range_with_scope(task_id, artifact, from, to, None)
            .map(|(text, _)| text)
    }

    fn masked_watch_range_with_scope(
        &self,
        task_id: &str,
        artifact: TaskArtifact,
        from: u64,
        to: u64,
        display_scope: Option<(&str, Option<&Path>)>,
    ) -> Result<(String, bool), completion_preview::UnavailablePreview> {
        if to.saturating_sub(from) > completion_preview::WATCH_PREVIEW_LINE_CAP_BYTES as u64 {
            return Err(completion_preview::UnavailablePreview::line_limit());
        }
        let rendered = self.task(task_id).and_then(|task| {
            let mut file = open_task_artifact(&task.paths, artifact).ok()?;
            let len = file.len().ok()?;
            if len >= super::super::buffer::DISK_LIMIT_BYTES || to > len || from > to {
                return None;
            }
            let source = completion_preview::watch_preview_source_range(
                from as usize..to as usize,
                len as usize,
            )?;
            let bytes = file
                .read_range(source.start as u64, source.len() as u64)
                .ok()?;
            if bytes.len() != source.len() {
                return None;
            }
            Some(
                self.render_watch_preview_window_with_source(
                    task_id,
                    &bytes,
                    from as usize - source.start..to as usize - source.start,
                    source.start == 0,
                    source.end == len as usize,
                )
                .map(|((preview, _), masker)| {
                    let authorized = display_scope.is_some_and(|(session, dir)| {
                        task.session_id == session
                            && dir.is_none_or(|dir| dir == task.paths.dir)
                            && super::super::TaskIdentity::allows_current(
                                self.task_effective_owner(&task).as_ref(),
                            )
                            && Arc::ptr_eq(&task, &masker)
                    });
                    (preview, authorized)
                }),
            )
        });
        rendered.unwrap_or_else(|| {
            Err(completion_preview::UnavailablePreview::context(
                completion_preview::TRUNCATED_PREVIEW_WITHHELD,
            ))
        })
    }
}

fn task_artifact_location(path: &Path) -> Option<(&Path, &str)> {
    let parent = path.parent()?;
    if parent.file_name()? == "io" {
        let task = parent.parent()?;
        Some((task.parent()?, task.file_name()?.to_str()?))
    } else {
        Some((parent, path.file_stem()?.to_str()?))
    }
}
