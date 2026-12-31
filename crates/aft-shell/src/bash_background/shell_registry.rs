//! Verified capture reads and the checked masker used by the operator surface.
use super::*;

// One default output chunk of context covers ordinary credential headers and
// complete log lines without buffering an arbitrarily long line or key block.
// Longer undecidable formats are withheld; exact secrets add their full length.
const SHELL_MASK_CONTEXT_BYTES: usize = 16 * 1024;
#[doc(hidden)]
pub const SHELL_MASK_WITHHELD: &str = "[output withheld: masking context unavailable]";

#[derive(Default)]
struct FormatScan {
    length: u64,
    possible: bool,
    quotes: bool,
    private_key: bool,
}

#[derive(Clone)]
#[doc(hidden)]
pub struct ShellSnapshot {
    pub metadata: PersistedTask,
    pub stdout: u64,
    pub stderr: u64,
    pub last_output_at_ms: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    regular: bool,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

impl FileStamp {
    fn read(path: &Path) -> Option<Self> {
        #[cfg(any(test, feature = "test-support"))]
        crate::bash_background::persistence::work_counts::record_stat();
        let metadata = fs::symlink_metadata(path).ok()?;
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
            created: metadata.created().ok(),
            regular: metadata.is_file(),
            #[cfg(unix)]
            identity: {
                use std::os::unix::fs::MetadataExt;
                (
                    metadata.dev(),
                    metadata.ino(),
                    metadata.ctime(),
                    metadata.ctime_nsec(),
                )
            },
        })
    }
}

/// The last stamps of one task's output files. Children write to the
/// capture files directly, so file stamps are the only sign of new output.
/// While an app watches the shell feed, the watchdog stamps every task it
/// polls once per pass and advances `revision` on a change, which lets the
/// feed compare a number in memory instead of stamping those tasks on every
/// collection. Otherwise each read stamps the files itself.
#[derive(Default)]
pub(crate) struct ShellOutputWatch {
    stamps: Option<Vec<Option<FileStamp>>>,
    revision: u64,
    /// The [`ShellViewers`] generation of the watchdog's last stamps. Only
    /// the watchdog sets it: it alone comes back to stamp the task again.
    polled: Option<u64>,
}

impl ShellOutputWatch {
    /// `None` until the task has been stamped at least once.
    #[cfg(any(test, feature = "test-support"))]
    fn revision(&self) -> Option<u64> {
        self.stamps.as_ref().map(|_| self.revision)
    }
}

impl BgTask {
    // Only the test-support bridge reads output revisions; no test in this
    // crate calls it directly, so plain test builds leave it unused.
    #[cfg(feature = "test-support")]
    pub(crate) fn shell_output_revision(&self) -> Option<u64> {
        self.shell_output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .revision()
    }
}

/// What a cached live snapshot's output sizes were sampled against.
#[derive(Clone, PartialEq, Eq)]
enum OutputKey {
    /// The task's output revision, for a task the watchdog polls.
    Watched(u64),
    /// File stamps the collection took itself, for every other task.
    Stamped(Vec<Option<FileStamp>>),
}

/// The tasks the watchdog polls, and which of its stamps are current.
struct WatchedShells {
    tasks: HashSet<*const BgTask>,
    /// The viewers' generation while an app watches. `None` means the
    /// watchdog takes no stamps, so none of the earlier ones are current.
    generation: Option<u64>,
}

impl BgTask {
    fn shell_output_key(&self, watched: &WatchedShells, mode: &BgMode) -> OutputKey {
        if !watched.tasks.contains(&(self as *const BgTask)) {
            return OutputKey::Stamped(output_stamps(&self.paths, mode));
        }
        if watched.generation.is_some() {
            let watch = self
                .shell_output
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if watch.polled == watched.generation {
                return OutputKey::Watched(watch.revision);
            }
        }
        OutputKey::Watched(self.stamp_shell_output(mode, None))
    }

    /// Stamp the output files and return the output revision. An advance wakes
    /// the shell feed, whoever took the stamps. `polled` is the viewers'
    /// generation read before this call, when the watchdog takes them.
    fn stamp_shell_output(&self, mode: &BgMode, polled: Option<u64>) -> u64 {
        let stamps = output_stamps(&self.paths, mode);
        let mut watch = self
            .shell_output
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if polled.is_some() {
            watch.polled = polled;
        }
        if watch.stamps.as_ref() == Some(&stamps) {
            return watch.revision;
        }
        watch.stamps = Some(stamps);
        watch.revision = watch.revision.wrapping_add(1);
        let revision = watch.revision;
        drop(watch);
        crate::bash_background::shell_metadata::changed();
        revision
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct ShellSnapshotCache {
    live: HashMap<String, (Vec<u8>, OutputKey, ShellSnapshot)>,
    saved: HashMap<
        String,
        (
            BashTaskRow,
            Vec<Option<FileStamp>>,
            ShellSnapshot,
            ShellReader,
        ),
    >,
    /// Saved rows the last collection could keep no sample of, with what it
    /// saw: a task that still runs without a registry here, or `None` for one
    /// whose files could not be read.
    unsettled: HashMap<String, Option<Vec<u8>>>,
}

impl ShellSnapshotCache {
    /// Forget the tasks a collection did not visit: `ids` are the ones it
    /// lists, `saved_rows` the ones the database still offers it.
    ///
    /// A saved row can stay unlisted, for example because its files say the
    /// task ended longer ago than the database does. Its sample is kept, so
    /// that its files are not opened again as long as they don't change.
    #[doc(hidden)]
    pub fn retain(&mut self, ids: &HashMap<String, ShellReader>, saved_rows: &HashSet<&str>) {
        self.live
            .retain(|id, _| ids.get(id).is_some_and(|reader| !reader.is_persisted()));
        let visited =
            |id: &str| saved_rows.contains(id) && ids.get(id).is_none_or(ShellReader::is_persisted);
        self.saved.retain(|id, _| visited(id));
        self.unsettled.retain(|id, _| visited(id));
    }

    /// Whether a collection would now see something else in this saved row's
    /// files than the last one did.
    ///
    /// This looks only at file stamps, except for an unsettled row. Nothing
    /// but reading that one again tells whether its process still runs.
    #[doc(hidden)]
    pub fn saved_row_changed(&self, row: &BashTaskRow) -> bool {
        if let Some((_, stamps, _, reader)) = self.saved.get(&row.task_id) {
            return *stamps != saved_stamps(&reader.paths, &reader.metadata.mode);
        }
        self.unsettled.get(&row.task_id).is_none_or(|last| {
            let now = ShellReader::persisted_observed(row).map(|(snapshot, ..)| snapshot.encoded());
            *last != now
        })
    }

    /// Whether a task that the last collection found in a registry, and that
    /// `retained` still keeps, is not among the `seen` ones any more.
    #[doc(hidden)]
    pub fn live_task_gone(
        &self,
        seen: &HashSet<String>,
        retained: impl Fn(&PersistedTask) -> bool,
    ) -> bool {
        self.live
            .iter()
            .any(|(id, (_, _, snapshot))| retained(&snapshot.metadata) && !seen.contains(id))
    }
}

impl ShellSnapshot {
    /// Everything in the snapshot, for comparing two of them.
    fn encoded(&self) -> Vec<u8> {
        serde_json::to_vec(&(
            &self.metadata,
            self.stdout,
            self.stderr,
            self.last_output_at_ms,
        ))
        .expect("task metadata serializes")
    }
}

/// What the shells list shows of a task and can change while the task is
/// registered. Reading it copies nothing.
fn shown_state(metadata: &PersistedTask) -> impl PartialEq + '_ {
    (
        &metadata.status,
        metadata.finished_at,
        metadata.exit_code,
        metadata.status_reason.as_deref(),
        metadata.local_fallback_started,
        metadata.shell_remote_job_id.as_deref(),
        metadata.shell_remote_host.as_deref(),
        metadata
            .remote
            .as_ref()
            .map(|remote| (remote.job_id, super::remote::RemotePhase::of(remote).tag())),
    )
}

fn output_stamps(paths: &TaskPaths, mode: &BgMode) -> Vec<Option<FileStamp>> {
    let output = if *mode == BgMode::Pty {
        &paths.pty
    } else {
        &paths.stdout
    };
    [output, &paths.stderr]
        .into_iter()
        .map(|path| FileStamp::read(path))
        .collect()
}

fn saved_stamps(paths: &TaskPaths, mode: &BgMode) -> Vec<Option<FileStamp>> {
    let mut stamps = output_stamps(paths, mode);
    stamps.push(FileStamp::read(&paths.json));
    stamps.push(FileStamp::read(&paths.exit));
    stamps
}

#[derive(Clone)]
#[doc(hidden)]
pub struct ShellReader {
    live: Option<BgTaskRegistry>,
    /// Shared by the reader's copies, so that a cached reader can be handed
    /// out and dropped again without copying the task's record.
    metadata: Arc<PersistedTask>,
    paths: TaskPaths,
    order: Arc<DbWriteOrder>,
    format_scans: Arc<Mutex<HashMap<TaskArtifact, FormatScan>>>,
    stop: Option<tokio_util::sync::CancellationToken>,
    persisted_terminal: bool,
}

impl ShellReader {
    #[doc(hidden)]
    pub fn persisted_cached(
        row: &BashTaskRow,
        cache: &mut ShellSnapshotCache,
    ) -> Option<(ShellSnapshot, Self)> {
        if let Some((saved, stamps, snapshot, reader)) = cache.saved.get(&row.task_id) {
            if saved == row && *stamps == saved_stamps(&reader.paths, &reader.metadata.mode) {
                return Some((snapshot.clone(), reader.clone()));
            }
        }
        let Some((snapshot, reader, stamps)) = Self::persisted_observed(row) else {
            cache.saved.remove(&row.task_id);
            cache.unsettled.insert(row.task_id.clone(), None);
            return None;
        };
        // A running process can disappear without writing an exit marker. Its
        // liveness still needs the recovery checks on every observation.
        if snapshot.metadata.is_terminal()
            && stamps == saved_stamps(&reader.paths, &reader.metadata.mode)
        {
            cache.unsettled.remove(&row.task_id);
            cache.saved.insert(
                row.task_id.clone(),
                (row.clone(), stamps, snapshot.clone(), reader.clone()),
            );
        } else {
            cache.saved.remove(&row.task_id);
            cache
                .unsettled
                .insert(row.task_id.clone(), Some(snapshot.encoded()));
        }
        Some((snapshot, reader))
    }
    #[doc(hidden)]
    pub fn with_stop(mut self, stop: tokio_util::sync::CancellationToken) -> Self {
        self.stop = Some(stop);
        self
    }

    #[doc(hidden)]
    pub fn stopped(&self) -> bool {
        self.stop.as_ref().is_some_and(|stop| stop.is_cancelled())
    }
    #[doc(hidden)]
    pub fn is_persisted(&self) -> bool {
        self.live.is_none()
    }

    /// Only a live registry may stop its task. A persisted row is an
    /// observation, not authority to signal a process or cancel a remote job.
    pub fn stop_by_person(&self) -> Option<super::ShellStop> {
        self.live.as_ref()?.stop_by_person(&self.metadata.task_id)
    }

    pub fn live_snapshot(&self) -> Option<ShellSnapshot> {
        let registry = self.live.as_ref()?;
        let task = registry.task(&self.metadata.task_id)?;
        registry
            .sample_shell_tasks([task], &mut ShellSnapshotCache::default(), |_| true)
            .pop()
    }

    // Only the test-support bridge rebuilds readers from rows; no test in
    // this crate calls it directly, so plain test builds leave it unused.
    #[cfg(feature = "test-support")]
    pub(crate) fn persisted(row: BashTaskRow) -> Option<(ShellSnapshot, Self)> {
        Self::persisted_observed(&row).map(|(snapshot, reader, _)| (snapshot, reader))
    }

    fn persisted_observed(
        row: &BashTaskRow,
    ) -> Option<(ShellSnapshot, Self, Vec<Option<FileStamp>>)> {
        let output = Path::new(row.stdout_path.as_deref()?);
        let parent = output.parent()?;
        let session_dir = if parent.file_name()? == "io" {
            parent.parent()?.parent()?
        } else {
            parent
        };
        if session_dir.file_name()?.to_str()? != crate::backup::hash_session(&row.session_id) {
            return None;
        }
        let task = resolve_task_layout(session_dir, &row.task_id).ok()?;
        let mut metadata = read_task_at(&task).ok()?;
        if metadata.task_id != row.task_id
            || metadata.session_id != row.session_id
            || metadata
                .harness
                .as_deref()
                .is_some_and(|harness| harness != row.harness)
        {
            return None;
        }
        let persisted_terminal = metadata.is_terminal();
        if !metadata.is_terminal() {
            let _ = super::remote::terminal_metadata_from_proof(&mut metadata);
        }
        if !metadata.is_terminal() {
            if let Some(marker) = read_exit_marker(&task.paths).ok().flatten() {
                metadata = terminal_metadata_from_found_marker(metadata, &task.paths, marker, None);
            } else if metadata.remote.is_none()
                && !BgTaskRegistry::persisted_task_process_is_alive(&metadata)
            {
                let reason = restart_fate_unknown_reason(&metadata, &task.paths);
                metadata.mark_terminal(BgTaskStatus::FateUnknown, None, Some(reason));
            }
        }
        let stamps = saved_stamps(&task.paths, &metadata.mode);
        let buffer = BgBuffer::registered(&task.paths, metadata.mode.clone());
        let stdout = buffer.stream_len(StreamKind::Stdout);
        let stderr = if metadata.mode == BgMode::Pty {
            0
        } else {
            buffer.stream_len(StreamKind::Stderr)
        };
        let last_output_at_ms = [&task.paths.stdout, &task.paths.stderr, &task.paths.pty]
            .iter()
            .filter_map(|path| {
                std::fs::metadata(path)
                    .ok()
                    .filter(|m| m.len() > 0)?
                    .modified()
                    .ok()?
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|duration| duration.as_millis() as u64)
            })
            .max();
        let reader = Self {
            live: None,
            order: DbWriteOrder::for_task(&metadata.session_id, &metadata.task_id),
            metadata: Arc::new(metadata.clone()),
            paths: task.paths,
            format_scans: Default::default(),
            stop: None,
            persisted_terminal,
        };
        metadata.command = if metadata.has_safe_completion_redaction_after_restart() {
            crate::log_redact::redact_command(&metadata.command).into_owned()
        } else {
            crate::log_redact::SECRET_PLACEHOLDER.into()
        };
        Some((
            ShellSnapshot {
                metadata,
                stdout,
                stderr,
                last_output_at_ms,
            },
            reader,
            stamps,
        ))
    }

    pub(crate) fn shell_revision(&self, task_id: &str, fingerprint: &str) -> Result<u64, String> {
        if let Some(live) = &self.live {
            return live.shell_revision(task_id, fingerprint);
        }
        let mut order = self.order.lock_json_writes();
        let layout = resolve_task_layout(&self.paths.session_dir, task_id)
            .map_err(|error| error.to_string())?;
        let current = read_task_at(&layout).map_err(|error| error.to_string())?;
        if current.shell_fingerprint.as_deref() == Some(fingerprint)
            && (current.is_terminal() || !self.metadata.is_terminal())
        {
            return Ok(current.shell_revision);
        }
        let mut updated = current;
        if !updated.is_terminal() && self.metadata.is_terminal() {
            updated.status = self.metadata.status.clone();
            updated.finished_at = self.metadata.finished_at;
            updated.exit_code = self.metadata.exit_code;
            updated.status_reason = self.metadata.status_reason.clone();
            updated.duration_ms = self.metadata.duration_ms;
        }
        if updated.shell_fingerprint.as_deref() != Some(fingerprint) {
            updated.shell_revision = updated.shell_revision.saturating_add(1);
            updated.shell_fingerprint = Some(fingerprint.to_owned());
        }
        write_task_at(&layout, &updated).map_err(|error| error.to_string())?;
        *order += 1;
        Ok(updated.shell_revision)
    }

    #[doc(hidden)]
    pub fn shell_revision_if_changed(
        &self,
        task_id: &str,
        fingerprint: &str,
    ) -> Result<u64, String> {
        if self.persisted_terminal
            && self.metadata.shell_fingerprint.as_deref() == Some(fingerprint)
        {
            return Ok(self.metadata.shell_revision);
        }
        self.shell_revision(task_id, fingerprint)
    }

    #[doc(hidden)]
    pub fn shell_read(
        &self,
        _task_id: &str,
        artifact: TaskArtifact,
        from: u64,
        limit: u64,
    ) -> Result<Vec<u8>, String> {
        if self.stopped() {
            return Err("shell output read cancelled".into());
        }
        let mut file =
            open_task_artifact(&self.paths, artifact).map_err(|error| error.to_string())?;
        file.read_range(from, limit)
            .map_err(|error| error.to_string())
    }

    #[doc(hidden)]
    pub fn shell_longest_secret(&self, task_id: &str) -> usize {
        self.live
            .as_ref()
            .map_or(crate::log_redact::TICKET_HALO_BYTES + 1, |live| {
                live.shell_longest_secret(task_id)
            })
    }

    #[doc(hidden)]
    pub fn shell_dimensions(&self, _task_id: &str) -> Option<(u16, u16)> {
        Some((self.metadata.pty_rows?, self.metadata.pty_cols?))
    }

    #[doc(hidden)]
    pub fn shell_masked_range(
        &self,
        task_id: &str,
        artifact: TaskArtifact,
        from: u64,
        to: u64,
    ) -> String {
        let masked = (|| {
            if self.stopped() {
                return None;
            }
            let mut file = open_task_artifact(&self.paths, artifact).ok()?;
            let length = file.len().ok()?;
            if from > to || to > length {
                return None;
            }
            let (possible, quotes, private_key) =
                self.format_context_possible(artifact, length).ok()?;
            let no_format_context = !possible;
            let context = self
                .shell_longest_secret(task_id)
                .max(SHELL_MASK_CONTEXT_BYTES) as u64;
            let start = from.saturating_sub(context);
            let end = to.saturating_add(context).min(length);
            let bytes = file.read_range(start, end - start).ok()?;
            let range = (from - start) as usize..(to - start) as usize;
            if let Some(live) = &self.live {
                let task = live.task(task_id)?;
                let (digest, restart_safe) = {
                    let state = task.lock_state().ok()?;
                    (
                        state.metadata.completion_ticket_digest.clone(),
                        state.metadata.has_safe_completion_redaction_after_restart(),
                    )
                };
                let values = task.completion_secrets.lock().ok()?;
                let empty = crate::log_redact::SecretValues::default();
                let values = live.with_chat_output_masks(
                    &task.session_id,
                    values
                        .as_ref()
                        .or_else(|| restart_safe.then_some(&empty))?
                        .clone(),
                );
                BgTaskRegistry::shell_mask_window_with_values(
                    &bytes,
                    range,
                    start == 0,
                    end == length,
                    no_format_context,
                    (quotes && start > 0, private_key && start > 0),
                    &values,
                    digest.as_deref(),
                )
            } else {
                if !self.metadata.has_safe_completion_redaction_after_restart() {
                    return None;
                }
                BgTaskRegistry::shell_mask_window_with_values(
                    &bytes,
                    range,
                    start == 0,
                    end == length,
                    no_format_context,
                    (quotes && start > 0, private_key && start > 0),
                    &crate::log_redact::SecretValues::default(),
                    self.metadata.completion_ticket_digest.as_deref(),
                )
            }
        })();
        masked.unwrap_or_else(|| SHELL_MASK_WITHHELD.into())
    }

    fn format_context_possible(
        &self,
        artifact: TaskArtifact,
        length: u64,
    ) -> Result<(bool, bool, bool), String> {
        let mut scans = self
            .format_scans
            .try_lock()
            .map_err(|_| "mask scan unavailable")?;
        let scan = scans.entry(artifact).or_default();
        if length < scan.length {
            *scan = FormatScan::default();
        }
        if scan.quotes && scan.private_key {
            return Ok((true, true, true));
        }
        let overlap = crate::log_redact::shells_format_scan_overlap() as u64;
        let mut offset = scan.length.saturating_sub(overlap);
        let mut file =
            open_task_artifact(&self.paths, artifact).map_err(|error| error.to_string())?;
        while offset < length {
            if self.stopped() {
                return Err("shell output read cancelled".into());
            }
            let bytes = file
                .read_range(
                    offset,
                    (SHELL_MASK_CONTEXT_BYTES as u64).min(length - offset),
                )
                .map_err(|error| error.to_string())?;
            if bytes.is_empty() {
                return Err("capture changed during masking scan".into());
            }
            let text = String::from_utf8_lossy(&bytes);
            scan.possible |= crate::log_redact::shells_may_need_format_context(&text);
            scan.quotes |= text.contains('"');
            scan.private_key |= text.contains("PRIVATE KEY-----");
            if scan.quotes && scan.private_key {
                scan.length = length;
                return Ok((true, true, true));
            }
            let next = offset + bytes.len() as u64;
            if next == length {
                break;
            }
            offset = next.saturating_sub(overlap);
        }
        scan.length = length;
        Ok((scan.possible, scan.quotes, scan.private_key))
    }
}

impl BgTaskRegistry {
    // Only the test-support bridge plants shell fixtures; in-crate tests read
    // snapshots through the live registry, so plain test builds leave these unused.
    #[cfg(feature = "test-support")]
    pub(crate) fn insert_shell_fixture(
        &self,
        metadata: PersistedTask,
        paths: TaskPaths,
    ) -> Result<(), String> {
        self.insert_rehydrated_task(metadata, paths, false)
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn update_shell_fixture(
        &self,
        task_id: &str,
        update: impl FnOnce(&mut PersistedTask),
    ) -> Result<(), String> {
        let task = self
            .task(task_id)
            .ok_or("shell fixture is not registered")?;
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task.lock_state().map_err(|_| "task lock poisoned")?;
        update(&mut state.metadata);
        self.persist_task_locked(&task, &state.metadata, &mut db)
            .map_err(|error| error.to_string())
    }

    #[doc(hidden)]
    pub fn shell_reader(&self, task_id: &str) -> Option<ShellReader> {
        let task = self.task(task_id)?;
        let state = task.lock_state().ok()?;
        Some(ShellReader {
            live: Some(self.clone()),
            metadata: Arc::new(state.metadata.clone()),
            paths: task.paths.clone(),
            order: task.db_write_order.clone(),
            format_scans: Default::default(),
            stop: None,
            persisted_terminal: false,
        })
    }
    #[cfg(any(feature = "test-support", test))]
    pub(crate) fn shell_snapshots(&self) -> Vec<ShellSnapshot> {
        let tasks: Vec<_> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        tasks
            .into_iter()
            .filter_map(|task| {
                let state = task.lock_state().ok()?;
                let stdout = state.buffer.stream_len(StreamKind::Stdout);
                let stderr = if state.metadata.mode == BgMode::Pty {
                    0
                } else {
                    state.buffer.stream_len(StreamKind::Stderr)
                };
                let path = if state.metadata.mode == BgMode::Pty {
                    &task.paths.pty
                } else {
                    &task.paths.stdout
                };
                let last_output_at_ms = (stdout + stderr > 0)
                    .then(|| {
                        [path, &task.paths.stderr]
                            .iter()
                            .filter_map(|path| {
                                std::fs::metadata(path)
                                    .ok()?
                                    .modified()
                                    .ok()?
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .ok()
                                    .map(|duration| duration.as_millis() as u64)
                            })
                            .max()
                    })
                    .flatten();
                let mut metadata = state.metadata.clone();
                let secrets = task
                    .completion_secrets
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                metadata.command = match secrets.as_ref() {
                    Some(secrets) => {
                        crate::log_redact::redact_command(&secrets.redact(&metadata.command))
                            .into_owned()
                    }
                    None if metadata.has_safe_completion_redaction_after_restart() => {
                        crate::log_redact::redact_command(&metadata.command).into_owned()
                    }
                    None => crate::log_redact::SECRET_PLACEHOLDER.into(),
                };
                Some(ShellSnapshot {
                    metadata,
                    stdout,
                    stderr,
                    last_output_at_ms,
                })
            })
            .collect()
    }

    fn shell_viewers(&self) -> Option<Arc<ShellViewers>> {
        self.inner
            .shell_viewers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Let this registry's watchdog passes see who watches the shells list.
    #[doc(hidden)]
    pub fn share_shell_viewers(&self, viewers: &Arc<ShellViewers>) {
        if self
            .shell_viewers()
            .is_some_and(|shared| Arc::ptr_eq(&shared, viewers))
        {
            return;
        }
        *self
            .inner
            .shell_viewers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Arc::clone(viewers));
    }

    /// Whether an app is watching the shells list now.
    #[doc(hidden)]
    pub fn shells_watched(&self) -> bool {
        self.shell_viewers()
            .is_some_and(|viewers| viewers.watched())
    }

    fn shell_watched_tasks(&self) -> WatchedShells {
        WatchedShells {
            tasks: self
                .inner
                .watchdog_tasks
                .lock()
                .map(|tasks| tasks.values().map(Arc::as_ptr).collect())
                .unwrap_or_default(),
            generation: self
                .shell_viewers()
                .filter(|viewers| viewers.watched())
                .map(|viewers| viewers.generation()),
        }
    }

    /// Check the output of retained live rows without opening their capture
    /// or metadata files. Reuse the watchdog's current revisions.
    #[doc(hidden)]
    pub fn shell_outputs_changed(
        &self,
        cache: &ShellSnapshotCache,
        retained: impl Fn(&PersistedTask) -> bool,
    ) -> bool {
        let cached: Vec<_> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .filter_map(|task| {
                let (_, output, snapshot) = cache.live.get(&task.task_id)?;
                retained(&snapshot.metadata)
                    .then(|| (task.clone(), output, &snapshot.metadata.mode))
            })
            .collect();
        let watched = self.shell_watched_tasks();
        cached
            .into_iter()
            .any(|(task, output, mode)| task.shell_output_key(&watched, mode) != *output)
    }

    /// Whether a collection would now find another task, another state or
    /// other output in this registry than the last one did. Copies no task's
    /// record and opens no file. Adds the tasks it looked at to `seen`; those
    /// are all that `retained` keeps, unless the answer is yes.
    #[doc(hidden)]
    pub fn shell_tasks_changed(
        &self,
        cache: &ShellSnapshotCache,
        retained: impl Fn(&PersistedTask) -> bool,
        seen: &mut HashSet<String>,
    ) -> bool {
        let tasks: Vec<_> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        let watched = self.shell_watched_tasks();
        tasks.into_iter().any(|task| {
            // A collection skips a task whose lock is poisoned.
            let Ok(state) = task.lock_state() else {
                return false;
            };
            if !retained(&state.metadata) {
                return false;
            }
            seen.insert(task.task_id.clone());
            let Some((_, output, snapshot)) = cache.live.get(&task.task_id) else {
                return true;
            };
            if shown_state(&state.metadata) != shown_state(&snapshot.metadata) {
                return true;
            }
            drop(state);
            task.shell_output_key(&watched, &snapshot.metadata.mode) != *output
        })
    }

    /// Snapshot every task that `retained` keeps, reusing cached snapshots
    /// of tasks whose metadata and output have not changed. `retained` sees
    /// the task's metadata before any redaction or file access: finished
    /// tasks stay in the registry far longer than the shell feed shows them,
    /// and the ones it no longer shows must cost nothing per collection.
    #[doc(hidden)]
    pub fn shell_snapshots_cached(
        &self,
        cache: &mut ShellSnapshotCache,
        retained: impl Fn(&PersistedTask) -> bool,
    ) -> Vec<ShellSnapshot> {
        let tasks: Vec<_> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .values()
            .cloned()
            .collect();
        self.sample_shell_tasks(tasks, cache, retained)
    }

    fn sample_shell_tasks(
        &self,
        tasks: impl IntoIterator<Item = Arc<BgTask>>,
        cache: &mut ShellSnapshotCache,
        retained: impl Fn(&PersistedTask) -> bool,
    ) -> Vec<ShellSnapshot> {
        // While an app watches, the watchdog stamps the output of every task
        // in its index on each pass (`note_shell_output`), so those tasks need
        // no stamps here once it has seen the latest watch or request.
        let watched = self.shell_watched_tasks();
        tasks
            .into_iter()
            .filter_map(|task| {
                let state = task.lock_state().ok()?;
                if !retained(&state.metadata) {
                    return None;
                }
                let mut metadata = state.metadata.clone();
                let secrets = task
                    .completion_secrets
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                metadata.command = match secrets.as_ref() {
                    Some(secrets) => {
                        crate::log_redact::redact_command(&secrets.redact(&metadata.command))
                            .into_owned()
                    }
                    None if metadata.has_safe_completion_redaction_after_restart() => {
                        crate::log_redact::redact_command(&metadata.command).into_owned()
                    }
                    None => crate::log_redact::SECRET_PLACEHOLDER.into(),
                };
                drop(secrets);
                let revision = metadata.shell_revision;
                let fingerprint = metadata.shell_fingerprint.take();
                metadata.shell_revision = 0;
                let key = serde_json::to_vec(&metadata).expect("task metadata serializes");
                metadata.shell_revision = revision;
                metadata.shell_fingerprint = fingerprint;
                // Children write directly to capture handles, without updating
                // task metadata. The output key is the output part of a task's
                // sampling revision; unchanged tasks need no validated opens.
                let output = task.shell_output_key(&watched, &metadata.mode);
                if let Some((old_key, old_output, snapshot)) = cache.live.get(&metadata.task_id) {
                    if *old_key == key && *old_output == output {
                        let mut snapshot = snapshot.clone();
                        snapshot.metadata = metadata;
                        return Some(snapshot);
                    }
                }
                let stdout = state.buffer.stream_len(StreamKind::Stdout);
                let stderr = if state.metadata.mode == BgMode::Pty {
                    0
                } else {
                    state.buffer.stream_len(StreamKind::Stderr)
                };
                let path = if state.metadata.mode == BgMode::Pty {
                    &task.paths.pty
                } else {
                    &task.paths.stdout
                };
                let last_output_at_ms = (stdout + stderr > 0)
                    .then(|| {
                        [path, &task.paths.stderr]
                            .iter()
                            .filter_map(|path| {
                                std::fs::metadata(path)
                                    .ok()?
                                    .modified()
                                    .ok()?
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .ok()
                                    .map(|duration| duration.as_millis() as u64)
                            })
                            .max()
                    })
                    .flatten();
                let snapshot = ShellSnapshot {
                    metadata,
                    stdout,
                    stderr,
                    last_output_at_ms,
                };
                cache.live.insert(
                    snapshot.metadata.task_id.clone(),
                    (key, output, snapshot.clone()),
                );
                Some(snapshot)
            })
            .collect()
    }

    /// Stamp a polled task's output files, and wake the shell feed only when
    /// they changed since the last pass. Metadata changes wake it on their
    /// own when they are persisted.
    pub(crate) fn note_shell_output(&self, task: &BgTask) {
        let Ok(mode) = task.lock_state().map(|state| state.metadata.mode.clone()) else {
            return;
        };
        // Read before the files: a request arriving meanwhile starts a newer
        // generation, and these stamps must not pass for current in it.
        let polled = self.shell_viewers().map(|viewers| viewers.generation());
        task.stamp_shell_output(&mode, polled);
    }

    // Only the test-support bridge plants shell fixtures (see above).
    #[cfg(feature = "test-support")]
    pub(crate) fn watchdog_started_for_test(&self) -> bool {
        self.inner.watchdog_started.load(Ordering::SeqCst)
    }

    pub(crate) fn shell_revision(&self, task_id: &str, fingerprint: &str) -> Result<u64, String> {
        let task = self.task(task_id).ok_or("shell no longer registered")?;
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task.lock_state().map_err(|_| "task lock poisoned")?;
        if state.metadata.shell_fingerprint.as_deref() != Some(fingerprint) {
            state.metadata.shell_revision = state.metadata.shell_revision.saturating_add(1);
            state.metadata.shell_fingerprint = Some(fingerprint.to_owned());
            self.persist_task_locked(&task, &state.metadata, &mut db)
                .map_err(|error| error.to_string())?;
        }
        Ok(state.metadata.shell_revision)
    }

    pub(crate) fn shell_longest_secret(&self, task_id: &str) -> usize {
        self.task(task_id)
            .and_then(|task| {
                task.completion_secrets.lock().ok().map(|secrets| {
                    self.with_chat_output_masks(
                        &task.session_id,
                        secrets.clone().unwrap_or_default(),
                    )
                    .longest_value_len()
                })
            })
            .unwrap_or(0)
            .max(crate::log_redact::TICKET_HALO_BYTES + 1)
    }
}

#[cfg(test)]
#[path = "shell_viewers_tests.rs"]
mod viewers_tests;
