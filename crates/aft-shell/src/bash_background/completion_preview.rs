use super::*;
use crate::bash_background::sandbox_refusal;
use crate::log_redact::aft_redactor;
use aft_base::text_boundary::{ceil_char_boundary, floor_char_boundary, preserve_token_boundaries};
use std::borrow::Cow;

pub(super) const RAN_REMOTELY_NOTE: &str = "ran remotely on ck-motor";
pub(super) const NEVER_STARTED_NOTE: &str = "command never started on ck-motor";

pub(super) fn remote_refusal_heading(job_id: Option<crate::exec_remote::types::Uuid>) -> String {
    job_id.map_or_else(
        || "remote executor refused before start".into(),
        |job_id| format!("remote executor refused before start (job {job_id})"),
    )
}

pub(super) fn windows_pause_never_started(metadata: &PersistedTask) -> bool {
    metadata.status == BgTaskStatus::Killed
        && metadata.status_reason.as_deref() == Some(OWNER_PAUSED_REASON)
        && metadata.remote.as_ref().is_some_and(|job| {
            job.accepted
                && !remote::platform_acknowledged(job)
                && job
                    .terminal
                    .as_ref()
                    .is_some_and(|record| record.ran == Some(crate::exec_remote::types::Ran::None))
        })
}

pub(super) fn correct_no_start_heading(preview: &mut String) {
    // Replace only the generated execution heading, preserving the rest of the
    // already-rendered and masked preview.
    if let Some((start, _)) = preview
        .match_indices(RAN_REMOTELY_NOTE)
        .find(|(offset, _)| *offset == 0 || preview.as_bytes()[*offset - 1] == b'\n')
    {
        preview.replace_range(start..start + RAN_REMOTELY_NOTE.len(), NEVER_STARTED_NOTE);
    }
}

pub(super) fn rendered_execution_note(metadata: &PersistedTask) -> Option<String> {
    let warning = metadata
        .remote
        .as_ref()
        .and_then(|remote| remote.output_incomplete.as_ref())
        .map(remote::RemoteOutputIncomplete::warning_line);
    let mut note = match (warning, metadata.execution_note.as_deref()) {
        (Some(warning), Some(note)) if !note.is_empty() => Some(format!("{warning}\n{note}")),
        (Some(warning), _) => Some(warning),
        (None, Some(note)) => Some(note.to_owned()),
        (None, None) => None,
    };
    if metadata.output_withheld {
        let withheld = crate::local_secret::refusal::OUTPUT_WITHHELD_NOTICE;
        note = Some(match note {
            Some(note) => format!("{withheld}\n{note}"),
            None => withheld.to_owned(),
        });
    }
    for path in &metadata.omitted_windows_siblings {
        let note = note.get_or_insert_with(String::new);
        if !note.is_empty() {
            note.push('\n');
        }
        note.push_str(&format!(
            "the remote job does not receive the sibling checkout {path}: Windows build servers can't carry sibling checkouts."
        ));
    }
    // Disk recovery can render the task's terminal result before the finalizer has
    // saved its execution note. Keep the same memory advice on that path.
    if let Some(oom) = remote::remote_oom_kill(metadata) {
        let message = oom.message();
        if !note.as_ref().is_some_and(|note| note.contains(&message)) {
            note = Some(match note {
                Some(note) => format!("{note}\n{message}"),
                None => message,
            });
        }
    }
    let note = if metadata.status == BgTaskStatus::Killed
        && metadata.status_reason.as_deref() == Some(OWNER_PAUSED_REASON)
    {
        let cancellation = "[killed (cancelled by owner); expected stop, not a command failure]";
        Some(match note {
            Some(note) => format!("{cancellation}\n{note}"),
            None => cancellation.to_owned(),
        })
    } else {
        note
    };
    let note = runon_capture::render_warning(metadata, note);
    if metadata.status == BgTaskStatus::Completed && metadata.exit_code == Some(0) {
        return note;
    }
    match (metadata.memory_policy.as_ref(), note) {
        (Some(policy), Some(note)) => Some(format!("{}\n{note}", policy.note())),
        (Some(policy), None) => Some(policy.note()),
        (None, note) => note,
    }
}

pub(super) fn completion_note(metadata: &PersistedTask) -> Option<String> {
    let note = rendered_execution_note(metadata);
    if metadata.status == BgTaskStatus::FateUnknown {
        if let Some(label) = person_stop_label(metadata.status_reason.as_deref()) {
            return Some(match note {
                Some(note) => format!("[{label}]\n{note}"),
                None => format!("[{label}]"),
            });
        }
    }
    note
}

impl PersistedTask {
    /// There is no payload output to render. Use only the reason that was
    /// masked when AFT ended the launch, even when replaying this record.
    #[doc(hidden)]
    pub fn no_start_completion_text(&self) -> Option<String> {
        self.command_not_started.then(|| {
            let reason = self.status_reason.as_deref().unwrap_or("launch aborted");
            let first_words = reason.to_ascii_lowercase();
            let first_words = first_words.strip_prefix("the ").unwrap_or(&first_words);
            if [
                "command didn't run",
                "command did not run",
                "command didn't start",
                "command did not start",
                "command was not started",
            ]
            .iter()
            .any(|prefix| first_words.starts_with(prefix))
            {
                reason.to_owned()
            } else {
                format!("Command did not run: {reason}")
            }
        })
    }

    pub(super) fn completion_status_reason(&self) -> Option<String> {
        // Notice renderers print both fields. The preview already explains a
        // failed start; bash_status still uses the reason from the task record.
        if self.command_not_started {
            None
        } else {
            self.status_reason.clone()
        }
    }
}

/// Add AFT's own lines about how the command ended after its output is masked,
/// so their wording stays intact. The list trailer remains the last line.
pub(super) fn append_ending_notices(
    metadata: &PersistedTask,
    output_preview: &mut String,
    envelope: Option<&ListEnvelope>,
) {
    let trailer = envelope.map(aft_compress::bash_list_surface::envelope_trailer);
    if let Some(note) = approval_ending_note(
        &metadata.status,
        metadata.timeout_waiting_on_local_approval,
        metadata.ssh_disconnect_after_question,
    ) {
        crate::local_secret::refusal::append_ending_line(output_preview, note, trailer.as_deref());
    }
    if let Some(refusal) = &metadata.sudo_refusal {
        refusal.append_notice(output_preview, trailer.as_deref());
    }
    sandbox_refusal::append_notices(
        output_preview,
        metadata.app_launch_blocked,
        crate::bash_background::closed_login::EscapeAdvice::for_task(metadata),
        metadata.missed_login.as_ref(),
        metadata.sandbox_saved_key_raised && metadata.saved_key_write_refused,
        metadata.macos_exec_refusal,
        metadata.windows_msys_refusal,
        metadata.secret_restart_notice_at(),
        trailer.as_deref(),
    );
    secret_custody::append_lines(output_preview, &metadata.approval_lines, envelope);
    secret_custody::append_lines(output_preview, &metadata.saved_key_lines, envelope);
    if metadata.settings_protection_notice {
        crate::local_secret::refusal::append_ending_line(
            output_preview,
            aft_base::settings_notes::PROTECTION_NOTICE,
            trailer.as_deref(),
        );
    }
}

pub(super) fn approval_ending_note(
    status: &BgTaskStatus,
    waiting: bool,
    ssh_disconnect: bool,
) -> Option<&'static str> {
    match status {
        BgTaskStatus::TimedOut if waiting => Some("It was still waiting for the person's answer to the card."),
        BgTaskStatus::Failed if ssh_disconnect => Some("SSH reported a lost connection after the sign-in question. Check what ran before trying again."),
        _ => None,
    }
}

impl BgCompletion {
    pub(super) fn with_timeout_cleanup_warning(mut self, metadata: &PersistedTask) -> Self {
        if let Some(warning) = timeout_cleanup_warning(&metadata.status, metadata.timeout_cleanup) {
            // Add the warning after redacting command output so its wording stays intact.
            self.output_preview = if self.output_preview.is_empty() {
                warning.to_owned()
            } else {
                format!("{warning}\n{}", self.output_preview)
            };
        }
        self
    }

    pub(super) fn with_single_remote_refusal(
        mut self,
        registry: &BgTaskRegistry,
        metadata: &PersistedTask,
    ) -> Self {
        if self.status == BgTaskStatus::Failed {
            registry.deduplicate_remote_refusal(
                metadata,
                &mut self.output_preview,
                &mut self.status_reason,
                false,
            );
        }
        self
    }
}

impl BgTaskRegistry {
    fn recovered_capture_can_preview(
        &self,
        metadata: &PersistedTask,
        paths: Option<&TaskPaths>,
    ) -> bool {
        #[cfg(unix)]
        return paths.is_some_and(|paths| {
            super::super::detached_output::preview_is_complete(metadata, paths)
                && self
                    .inner
                    .local_secret_masks
                    .can_preview_recovered_capture(&metadata.session_id, &paths.control_dir)
        });
        #[cfg(not(unix))]
        {
            let _ = (metadata, paths);
            false
        }
    }

    /// If the launcher saw the command end, it need not leave a checkpoint on
    /// detach. But the checkpoint cannot vouch for output from the sudo relay.
    fn requires_recovered_capture_proof(metadata: &PersistedTask) -> bool {
        if metadata.program_door_blocks_restart_preview() {
            return true;
        }
        if metadata.launcher_saw_end {
            return false;
        }
        metadata.detached_output
            || metadata.secret_helpers.is_some()
            || metadata.execution_mode.as_deref() == Some("host_sudo")
    }

    pub(super) fn deduplicate_remote_refusal(
        &self,
        metadata: &PersistedTask,
        output_preview: &mut String,
        status_reason: &mut Option<String>,
        preview_only: bool,
    ) {
        let Some(remote) = metadata.remote.as_ref() else {
            return;
        };
        let refused_terminal = remote.terminal.as_ref().filter(|record| {
            matches!(
                crate::exec_remote::grade(record),
                crate::exec_remote::Verdict::RunLocally { .. }
            )
        });
        let pre_dispatch =
            remote.explicit_runon && remote.job_id.is_none() && remote.terminal.is_none();
        if !(pre_dispatch || refused_terminal.is_some()) {
            return;
        }
        let Some(reason) = status_reason.as_deref().filter(|reason| !reason.is_empty()) else {
            return;
        };

        // Match the masked text. Watches display only the preview, while a
        // notice can display a runner-proven refusal separately as its reason.
        let keep_in_preview = preview_only || pre_dispatch;
        let mut masked_reason = reason.to_owned();
        self.mask_completion_text(&metadata.task_id, &mut masked_reason);
        let text = &*output_preview;
        let mut copies =
            text.match_indices(masked_reason.as_str())
                .filter_map(|(start, matched)| {
                    let end = start + matched.len();
                    let newline = text.as_bytes().get(end) == Some(&b'\n');
                    ((start == 0 || text.as_bytes()[start - 1] == b'\n')
                        && (end == text.len() || newline))
                        .then_some((start, end + usize::from(newline)))
                });
        let Some(first) = copies.next() else {
            // After restart the live secret values may not be available. The
            // comparison is safe, but publishing the reason must fail closed.
            if !preview_only {
                *status_reason = Some(self.mask_notice_text(metadata, reason));
            }
            return;
        };
        let mut preview = String::new();
        let mut offset = 0;
        for (start, end) in (!keep_in_preview)
            .then_some(first)
            .into_iter()
            .chain(copies)
        {
            preview.push_str(&text[offset..start]);
            offset = end;
        }
        if offset != 0 {
            preview.push_str(&text[offset..]);
            *output_preview = preview;
        }
        if let Some(record) = refused_terminal {
            let job_id = remote.job_id.unwrap_or(record.job_id);
            // The generic heading adds nothing when the detailed refusal
            // already names this job. Older saved previews can have both.
            if reason.contains(&job_id.to_string()) {
                let mut heading = remote_refusal_heading(Some(job_id));
                self.mask_completion_text(&metadata.task_id, &mut heading);
                if heading != masked_reason {
                    *output_preview = output_preview
                        .split_inclusive('\n')
                        .filter(|line| line.strip_suffix('\n').unwrap_or(line) != heading)
                        .collect();
                }
            }
        }
        if !preview_only {
            *status_reason = (!keep_in_preview).then_some(masked_reason);
        }
    }
}

/// Print what a remote run's report says about the workspace after the
/// command's output, where a reader looks once the output ends.
pub(super) fn append_remote_report(output: &mut String, metadata: &PersistedTask) {
    if let Some(report) = remote::remote_report(metadata) {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&report);
    }
}

#[path = "capture_reads.rs"]
pub(super) mod capture_reads;

// Every host displays this Rust-owned text verbatim instead of reconstructing
// an unsafe preview from bash_status or the capture files after a restart.
pub(super) const RESTART_PREVIEW_WITHHELD: &str =
    "Output preview withheld: this task's secret values aren't available after the daemon restarted; read the output with bash_status.";
/// The watch-match form of [`RESTART_PREVIEW_WITHHELD`]. A watch usually
/// fires while its task still runs, and `bash_status` shows no output for a
/// running task, so the notice names the output file to read instead.
pub(super) const RESTART_WATCH_PREVIEW_WITHHELD: &str =
    "Output preview withheld: this task's secret values aren't available after the daemon restarted.";

pub(super) fn restart_preview_withheld() -> &'static str {
    if aft_base::tool_gate::reply_tool_available("bash_status") {
        RESTART_PREVIEW_WITHHELD
    } else {
        RESTART_WATCH_PREVIEW_WITHHELD
    }
}
pub(super) const TRUNCATED_PREVIEW_WITHHELD: &str =
    "Part of the output is left out here, because it could show part of a password or key. Read it again when the command has written more or has ended.";

/// Prefer whole lines for masking. At a cut, this much surrounding context
/// covers the bounded formats and exact values, including JSON secret values.
/// Longer JSON values are not credentials for this projection; if a field
/// seen in the window is still open at its end, withhold the intersecting
/// range. Private-key blocks use their own marker and body-line checks.
pub(super) const WATCH_PREVIEW_LINE_CAP_BYTES: usize =
    super::super::watch_lines::MASKING_LINE_CAP_BYTES;

#[derive(Clone, Copy, Debug)]
pub(super) struct UnavailablePreview {
    pub line_limit: bool,
    /// The task's secret values are gone after a daemon restart. A watch
    /// notice then shows [`restart_watch_notice`] instead of `reason`.
    pub restart: bool,
    pub reason: &'static str,
}

impl UnavailablePreview {
    pub(super) fn context(reason: &'static str) -> Self {
        Self {
            line_limit: false,
            restart: false,
            reason,
        }
    }
    pub(super) fn line_limit() -> Self {
        Self {
            line_limit: true,
            restart: false,
            reason: TRUNCATED_PREVIEW_WITHHELD,
        }
    }
    pub(super) fn restart() -> Self {
        Self {
            line_limit: false,
            restart: true,
            reason: restart_preview_withheld(),
        }
    }
}

/// What a watch notice shows in place of output withheld after a restart:
/// [`RESTART_WATCH_PREVIEW_WITHHELD`] and, when known, the capture file the
/// match was found in, so the agent can read it directly.
pub(super) fn restart_watch_notice(output_file: Option<&std::path::Path>) -> String {
    let mut notice = RESTART_WATCH_PREVIEW_WITHHELD.to_string();
    if let Some(path) = output_file {
        notice.push_str("\nOutput file: ");
        notice.push_str(&aft_redactor(&path.to_string_lossy()));
    }
    notice
}

/// `masked`, the masked form of the output line `raw`, with `needle` (a
/// substring watch's own pattern) shown wherever masking hid it, at most once
/// per placeholder. Masking can swallow the pattern into a placeholder when
/// it is part of a credential, or is one; the agent supplied it, so showing
/// it reveals nothing the agent does not have.
///
/// The result is built only from `masked`'s own text, its placeholders and
/// parts of `needle`, so no other raw byte can reach it. Each placeholder is
/// matched to the raw bytes it replaced by aligning the visible text around
/// it; where a placeholder hid part of the pattern, that part of the pattern
/// is shown once and the rest of the hidden bytes stay behind placeholders. If
/// the alignment fails, `masked` is returned unchanged.
pub(super) fn keep_pattern_visible(raw: &str, masked: &str, needle: &str) -> String {
    use crate::log_redact::{SECRET_PLACEHOLDER, URL_CREDENTIAL_PLACEHOLDER};
    // Without a placeholder nothing was hidden. (A pattern can itself appear
    // inside placeholder text, so occurrences are not compared by count.)
    if needle.is_empty()
        || (!masked.contains(SECRET_PLACEHOLDER) && !masked.contains(URL_CREDENTIAL_PLACEHOLDER))
    {
        return masked.to_string();
    }
    // Split `masked` into visible text and placeholders, in order.
    let mut tokens: Vec<(bool, &str)> = Vec::new();
    let mut rest = masked;
    while !rest.is_empty() {
        let next = [SECRET_PLACEHOLDER, URL_CREDENTIAL_PLACEHOLDER]
            .iter()
            .filter_map(|placeholder| rest.find(placeholder).map(|at| (at, *placeholder)))
            .min_by_key(|(at, placeholder)| (*at, std::cmp::Reverse(placeholder.len())));
        match next {
            Some((at, placeholder)) => {
                if at > 0 {
                    tokens.push((false, &rest[..at]));
                }
                tokens.push((true, placeholder));
                rest = &rest[at + placeholder.len()..];
            }
            None => {
                tokens.push((false, rest));
                rest = "";
            }
        }
    }
    // The raw byte range each token stands for. A placeholder replaced at
    // least one byte and ends where the next visible text resumes.
    let mut spans = Vec::with_capacity(tokens.len());
    let mut position = 0;
    let mut pending: Option<usize> = None;
    for (index, (placeholder, text)) in tokens.iter().enumerate() {
        if *placeholder {
            if pending.is_some() {
                // Two adjacent placeholders cannot be told apart.
                return masked.to_string();
            }
            pending = Some(spans.len());
            spans.push(position..position);
            continue;
        }
        let found = match pending.take() {
            None => raw[position..].starts_with(text).then_some(position),
            Some(slot) => {
                // The placeholder replaced at least one whole character.
                let Some(earliest) = raw[position..]
                    .chars()
                    .next()
                    .map(|first| position + first.len_utf8())
                else {
                    return masked.to_string();
                };
                let found = if index + 1 == tokens.len() {
                    raw.ends_with(text)
                        .then(|| raw.len() - text.len())
                        .filter(|at| *at >= earliest)
                } else {
                    raw.get(earliest..)
                        .and_then(|tail| tail.find(text))
                        .map(|at| earliest + at)
                };
                if let Some(at) = found {
                    spans[slot] = position..at;
                }
                found
            }
        };
        let Some(at) = found else {
            return masked.to_string();
        };
        spans.push(at..at + text.len());
        position = at + text.len();
    }
    if let Some(slot) = pending {
        if position >= raw.len() {
            return masked.to_string();
        }
        spans[slot] = position..raw.len();
    } else if position != raw.len() {
        return masked.to_string();
    }
    let occurrences: Vec<std::ops::Range<usize>> = raw
        .match_indices(needle)
        .map(|(at, _)| at..at + needle.len())
        .collect();
    let mut out = String::with_capacity(masked.len() + needle.len());
    for ((placeholder, text), span) in tokens.iter().zip(spans) {
        if !*placeholder {
            out.push_str(text);
            continue;
        }
        // Show at most one occurrence per placeholder. Repeating a short
        // pattern across a credential would spell out its structure.
        let mut cursor = span.start;
        if let Some(occurrence) = occurrences
            .iter()
            .find(|occurrence| occurrence.start < span.end && occurrence.end > span.start)
        {
            let from = occurrence.start.max(span.start);
            let to = occurrence.end.min(span.end);
            if from > cursor {
                out.push_str(text);
            }
            out.push_str(&needle[from - occurrence.start..to - occurrence.start]);
            cursor = to;
        }
        if cursor < span.end {
            out.push_str(text);
        }
    }
    out
}
/// Bytes read beyond the largest maskable region on each side, so a JSON field
/// or private-key block that crosses a line break into the region can be seen
/// whole and the region widened to include it.
const WATCH_CROSS_LINE_HALO_BYTES: usize = 8 * 1024;
pub(super) const WATCH_PREVIEW_SOURCE_BYTES: usize =
    2 * (WATCH_PREVIEW_LINE_CAP_BYTES + WATCH_CROSS_LINE_HALO_BYTES);

impl BgTaskRegistry {
    /// Project the cached terminal render for a completion notice or watch reply.
    pub(super) fn completion_output(
        &self,
        metadata: &PersistedTask,
        render: Option<&TerminalOutputCache>,
        paths: Option<&TaskPaths>,
    ) -> crate::bash_background::persistence::PersistedCompletionPreview {
        if let Some(output_preview) = metadata.no_start_completion_text() {
            return crate::bash_background::persistence::PersistedCompletionPreview {
                output_preview,
                output_truncated: false,
                bash_output_list_envelope: None,
            };
        }
        let (mut output_preview, output_truncated, blob_lines) = render
            .map(|cache| self.completion_preview_for_notice(metadata, cache, paths))
            .unwrap_or_else(|| (String::new(), false, None));
        if let Some(note) = completion_note(metadata) {
            output_preview = format!("{note}\n{output_preview}");
        }
        append_remote_report(&mut output_preview, metadata);
        let note = render.and_then(|cache| cache.read_only_note.as_deref());
        push_read_only_note(&mut output_preview, note);
        if matches!(
            metadata.status,
            BgTaskStatus::Failed | BgTaskStatus::FateUnknown
        ) {
            if let Some(reason) = metadata
                .status_reason
                .as_deref()
                .filter(|reason| *reason != STOPPED_BY_PERSON_REASON)
            {
                output_preview = if output_preview.is_empty() {
                    reason.to_string()
                } else {
                    format!("{reason}\n{output_preview}")
                };
            }
        }
        self.append_db_hint(&metadata.task_id, &mut output_preview);
        let bash_output_list_envelope = render
            .and_then(|cache| append_bash_output_envelope(cache, &mut output_preview, blob_lines));
        self.mask_completion_text(&metadata.task_id, &mut output_preview);
        append_ending_notices(
            metadata,
            &mut output_preview,
            bash_output_list_envelope.as_ref(),
        );
        crate::bash_background::persistence::PersistedCompletionPreview {
            output_preview,
            output_truncated,
            bash_output_list_envelope,
        }
    }

    pub(super) fn saved_completion_preview(
        &self,
        metadata: &PersistedTask,
    ) -> Option<crate::bash_background::persistence::PersistedCompletionPreview> {
        let task = self.task(&metadata.task_id);
        if !Self::can_reuse_door_completion(metadata, task.as_deref())
            || (!metadata.command_not_started
                && metadata.completion_has_non_ticket_env_secrets.is_none())
        {
            return None;
        }
        task.and_then(|task| task.lock_state().ok()?.metadata.completion_preview.clone())
            .or_else(|| metadata.completion_preview.clone())
    }

    fn can_reuse_door_completion(metadata: &PersistedTask, task: Option<&BgTask>) -> bool {
        // A saved notice must not bypass the password gate when replayed.
        metadata.command_not_started
            || !metadata.program_door_blocks_restart_preview()
            || task.is_some_and(|task| task.launched_here.load(Ordering::Acquire))
    }

    pub(super) fn save_completion_preview(
        &self,
        task_id: &str,
        output_preview: &str,
        output_truncated: bool,
        bash_output_list_envelope: &Option<crate::list_envelope::ListEnvelope>,
    ) -> crate::bash_background::persistence::PersistedCompletionPreview {
        let preview = crate::bash_background::persistence::PersistedCompletionPreview {
            output_preview: output_preview.to_string(),
            output_truncated,
            bash_output_list_envelope: bash_output_list_envelope.clone(),
        };
        let Some(task) = self.task(task_id) else {
            return preview;
        };
        let mut db = DeferredDbWrites::new(self, &task);
        let Ok(mut state) = task.lock_state() else {
            return preview;
        };
        if !Self::can_reuse_door_completion(&state.metadata, Some(&task)) {
            return preview;
        }
        if state
            .metadata
            .completion_has_non_ticket_env_secrets
            .is_some()
        {
            if let Some(saved) = &state.metadata.completion_preview {
                return saved.clone();
            }
        }
        // An owner pause may have rendered this preview before the build server
        // confirmed the command never started.
        let preview = {
            let mut preview = preview;
            if windows_pause_never_started(&state.metadata) {
                correct_no_start_heading(&mut preview.output_preview);
            }
            preview
        };
        state.metadata.completion_preview = Some(preview.clone());
        match self.persist_task_locked(&task, &state.metadata, &mut db) {
            // The whole task was written, with what the finish collected.
            Ok(()) => task.terminal_persist_dirty.store(false, Ordering::SeqCst),
            Err(error) => crate::slog_warn!(
                "failed to persist masked completion preview for {task_id}: {error}"
            ),
        }
        preview
    }

    /// Render a watch match over `bytes`, the task's complete capture.
    #[cfg(test)]
    pub(super) fn render_watch_preview(
        &self,
        task_id: &str,
        bytes: &[u8],
        range: std::ops::Range<usize>,
    ) -> (String, String) {
        let Some(source) = watch_preview_source_range(range.clone(), bytes.len()) else {
            return withheld_watch_preview();
        };
        let range = range.start.min(bytes.len()).saturating_sub(source.start)
            ..range.end.min(bytes.len()).saturating_sub(source.start);
        self.render_watch_preview_window(
            task_id,
            &bytes[source.clone()],
            range,
            source.start == 0,
            source.end == bytes.len(),
            None,
        )
    }

    /// Render a watch match from `bytes`, a window of the capture read with
    /// [`watch_preview_source_range`]. `starts_capture` and `ends_capture` say
    /// whether the window reaches the capture's first or last byte.
    /// `output_file` is the capture file the match was found in, named when
    /// the preview has to be withheld after a restart.
    pub(super) fn render_watch_preview_window(
        &self,
        task_id: &str,
        bytes: &[u8],
        range: std::ops::Range<usize>,
        starts_capture: bool,
        ends_capture: bool,
        output_file: Option<&std::path::Path>,
    ) -> (String, String) {
        self.render_watch_preview_window_checked(
            task_id,
            bytes,
            range,
            starts_capture,
            ends_capture,
        )
        .unwrap_or_else(|unavailable| {
            let context = if unavailable.restart {
                restart_watch_notice(output_file)
            } else {
                unavailable.reason.to_string()
            };
            (crate::log_redact::SECRET_PLACEHOLDER.to_string(), context)
        })
    }

    pub(super) fn render_watch_preview_window_checked(
        &self,
        task_id: &str,
        bytes: &[u8],
        range: std::ops::Range<usize>,
        starts_capture: bool,
        ends_capture: bool,
    ) -> Result<(String, String), UnavailablePreview> {
        self.render_watch_preview_window_with_source(
            task_id,
            bytes,
            range,
            starts_capture,
            ends_capture,
        )
        .map(|(text, _)| text)
    }

    /// Mask a match from the watch's existing scan window without reopening the
    /// artifact. If redaction cannot be established, there is no display text.
    #[doc(hidden)]
    pub fn masked_watch_match(
        &self,
        task_id: &str,
        session_id: &str,
        bytes: &[u8],
        range: std::ops::Range<usize>,
        capture_boundaries: (bool, bool),
        capture_offset: u64,
    ) -> Option<String> {
        if range.len() > WATCH_PREVIEW_LINE_CAP_BYTES {
            return None;
        }
        // A byte regex can match inside a character. The preview masker would
        // expand that span for display, but only the match itself is eligible.
        std::str::from_utf8(bytes.get(range.clone())?).ok()?;
        if range.is_empty()
            && bytes
                .get(range.start)
                .is_some_and(|byte| byte & 0xC0 == 0x80)
        {
            return None;
        }
        let task = self.task_for_session(task_id, session_id)?;
        let (ticket_digest, restart_safe) = {
            let state = task.lock_state().ok()?;
            (
                state.metadata.completion_ticket_digest.clone(),
                state.metadata.has_safe_completion_redaction_after_restart(),
            )
        };
        let (starts_capture, ends_capture) = capture_boundaries;
        if !watch_starts_after_cut_fragment(capture_offset, bytes, range.start, starts_capture) {
            return None;
        }
        let guard = task.completion_secrets.lock().ok()?;
        let empty = crate::log_redact::SecretValues::default();
        let secrets = self.with_chat_output_masks(
            session_id,
            guard
                .as_ref()
                .or_else(|| restart_safe.then_some(&empty))?
                .clone(),
        );
        Self::mask_window_with_values(
            bytes,
            range,
            starts_capture,
            ends_capture,
            &secrets,
            ticket_digest.as_deref(),
        )
        .ok()
        .map(|(matched, _)| matched)
    }

    /// Project the match while its scan context is intact. Matching itself
    /// always runs against the original capture.
    #[doc(hidden)]
    pub fn agent_watch_match(
        &self,
        task_id: &str,
        session_id: &str,
        storage: &Path,
        bytes: &[u8],
        range: std::ops::Range<usize>,
        capture_boundaries: (bool, bool),
        capture_offset: u64,
    ) -> String {
        let task = self.task_for_session(task_id, session_id);
        let metadata = task
            .as_ref()
            .and_then(|task| task.lock_state().ok().map(|state| state.metadata.clone()))
            .or_else(|| {
                let resolved =
                    resolve_task_layout(&session_tasks_dir(storage, session_id), task_id).ok()?;
                let metadata = read_task_at(&resolved).ok()?;
                (metadata.task_id == task_id
                    && metadata.session_id == session_id
                    && super::super::TaskIdentity::allows_current(
                        metadata.launching_identity.as_ref(),
                    ))
                .then_some(metadata)
            });
        let incomplete = !capture_boundaries.1
            && range.end == bytes.len()
            && crate::log_redact::unfinished_key_word_at_end(&String::from_utf8_lossy(bytes));
        let result = metadata
            .ok_or_else(|| UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD))
            .and_then(|metadata| {
                let values =
                    super::agent_output::agent_secret_values(self, &metadata, task.as_deref())?;
                if !watch_starts_after_cut_fragment(
                    capture_offset,
                    bytes,
                    range.start,
                    capture_boundaries.0,
                ) {
                    return Err(UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD));
                }
                Self::mask_bounded_preview(
                    bytes,
                    range,
                    capture_boundaries,
                    &values,
                    metadata.completion_ticket_digest.as_deref(),
                    WATCH_PREVIEW_LINE_CAP_BYTES,
                )
            });
        match result {
            Ok((matched, _)) => matched,
            Err(error) if incomplete && !error.restart => {
                crate::log_redact::SECRET_PLACEHOLDER.into()
            }
            Err(error) => error.reason.into(),
        }
    }

    pub(super) fn render_watch_preview_window_with_source(
        &self,
        task_id: &str,
        bytes: &[u8],
        range: std::ops::Range<usize>,
        starts_capture: bool,
        ends_capture: bool,
    ) -> Result<((String, String), Arc<BgTask>), UnavailablePreview> {
        let task = self.task(task_id).ok_or_else(UnavailablePreview::restart)?;
        let (ticket_digest, restart_safe) = task
            .lock_state()
            .ok()
            .map(|state| {
                (
                    state.metadata.completion_ticket_digest.clone(),
                    state.metadata.has_safe_completion_redaction_after_restart(),
                )
            })
            .unwrap_or_default();
        let empty = crate::log_redact::SecretValues::default();
        let guard = task
            .completion_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let secrets = if let Some(secrets) = guard.as_ref() {
            secrets
        } else {
            if !restart_safe {
                return Err(UnavailablePreview::restart());
            }
            // Pushed notices keep the whole-line requirement after restart;
            // an explicit watch reply can still use a bounded amount of
            // surrounding output to check for credentials.
            let text = String::from_utf8_lossy(bytes);
            let shown = lossy_watch_offset(bytes, range.start, false)
                ..lossy_watch_offset(bytes, range.end, true);
            if whole_lines(&text, shown, starts_capture, ends_capture)
                .is_none_or(|line| line.len() > WATCH_PREVIEW_LINE_CAP_BYTES)
            {
                return Err(UnavailablePreview::line_limit());
            }
            &empty
        };
        let secrets = self.with_chat_output_masks(&task.session_id, secrets.clone());
        let rendered = Self::mask_window_with_values(
            bytes,
            range,
            starts_capture,
            ends_capture,
            &secrets,
            ticket_digest.as_deref(),
        )?;
        drop(guard);
        Ok((rendered, task))
    }

    pub(super) fn mask_window_with_values(
        bytes: &[u8],
        range: std::ops::Range<usize>,
        starts_capture: bool,
        ends_capture: bool,
        secrets: &crate::log_redact::SecretValues,
        ticket_digest: Option<&str>,
    ) -> Result<(String, String), UnavailablePreview> {
        Self::mask_bounded_preview(
            bytes,
            range,
            (starts_capture, ends_capture),
            secrets,
            ticket_digest,
            WATCH_PREVIEW_LINE_CAP_BYTES,
        )
    }

    pub(super) fn mask_bounded_preview(
        bytes: &[u8],
        range: std::ops::Range<usize>,
        (starts_capture, ends_capture): (bool, bool),
        secrets: &crate::log_redact::SecretValues,
        ticket_digest: Option<&str>,
        line_cap: usize,
    ) -> Result<(String, String), UnavailablePreview> {
        let text = String::from_utf8_lossy(bytes);
        // Extra masking context may end inside a character outside the
        // displayed range; decode the whole source neighborhood first.
        let mut range = lossy_watch_offset(bytes, range.start, false)
            ..lossy_watch_offset(bytes, range.end, true);
        align_watch_range(&text, &mut range);
        if secrets.longest_value_len() > WATCH_PREVIEW_LINE_CAP_BYTES {
            return Err(UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD));
        }
        let region = agent_mask_region(
            &text,
            &range,
            secrets,
            (starts_capture, ends_capture),
            line_cap,
        )?;
        let mut range = range.start - region.start..range.end - region.start;
        let text = &text[region];
        // Exact environment values need their complete spelling before the
        // smaller ticket-only window is selected.
        let masked_values = secrets.redact_output_range(text, Some(&mut range));
        let text = masked_values.as_ref();
        // Hash the displayed context plus 31 bytes on either side, enough to
        // include any 32-hex ticket crossing a display boundary.
        let context = super::super::watches::context_range(text, range.start, range.end);
        let start = floor_char_boundary(
            text,
            context
                .start
                .saturating_sub(crate::log_redact::TICKET_HALO_BYTES),
        );
        let end = ceil_char_boundary(
            text,
            context
                .end
                .saturating_add(crate::log_redact::TICKET_HALO_BYTES)
                .min(text.len()),
        );
        range = range.start - start..range.end - start;
        let text = &text[start..end];
        // The scanner finds the watch on raw bytes. Only its presentation is
        // masked, before the context window can split a credential.
        let Ok(masked) =
            crate::log_redact::redact_ticket_digest_range(text, &mut range, ticket_digest)
        else {
            return Err(UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD));
        };
        align_watch_range(&masked, &mut range);
        let Some(matched) = masked.get(range.clone()) else {
            return Err(UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD));
        };
        Ok((
            matched.to_string(),
            super::super::watches::context_snippet(&masked, range.start, range.end),
        ))
    }

    pub(super) fn mask_agent_stream_window(
        bytes: &[u8],
        range: std::ops::Range<usize>,
        capture_boundaries: (bool, bool),
        secrets: &crate::log_redact::SecretValues,
        ticket: Option<&str>,
    ) -> Result<String, UnavailablePreview> {
        let text = String::from_utf8_lossy(bytes);
        let mut range = lossy_watch_offset(bytes, range.start, false)
            ..lossy_watch_offset(bytes, range.end, true);
        align_page_range(&text, &mut range);
        let region = agent_mask_region(
            &text,
            &range,
            secrets,
            capture_boundaries,
            WATCH_PREVIEW_LINE_CAP_BYTES,
        )?;
        let mut range = range.start - region.start..range.end - region.start;
        let values = secrets.redact_stream_range(&text[region], &mut range);
        align_page_range(&values, &mut range);
        crate::log_redact::shells_ticket_range(&values, range, ticket)
            .map_err(|_| UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD))
    }

    /// Project a retained terminal sample before combining its pieces or
    /// compressing them. Each input already has the credential halo at its cuts.
    pub(super) fn mask_sample_window(
        bytes: &[u8],
        range: std::ops::Range<usize>,
        starts_capture: bool,
        ends_capture: bool,
        secrets: &crate::log_redact::SecretValues,
        ticket: Option<&str>,
    ) -> Option<String> {
        let text = String::from_utf8_lossy(bytes);
        let range = if matches!(text, Cow::Borrowed(_)) {
            range
        } else {
            lossy_watch_offset(bytes, range.start, true)
                ..lossy_watch_offset(bytes, range.end, false)
        };
        let start = ceil_char_boundary(&text, range.start);
        let mut range = start..floor_char_boundary(&text, range.end).max(start);
        let needs_format = crate::log_redact::shells_may_need_format_context(&text);
        if needs_format && crate::log_redact::json_secret_value_open_at_end(&text, range.end) {
            // A whole finished stream can mask through EOF. If the file was
            // cut here, the visible part cannot be released on its own.
            return (starts_capture && ends_capture && range == (0..text.len()))
                .then(|| {
                    super::agent_output::mask_text_bounded_ticket(&text, secrets, ticket)
                        .ok()
                        .map(Cow::into_owned)
                })
                .flatten();
        }
        if !starts_capture && !crate::log_redact::has_private_key_marker(&text[..range.start]) {
            let first_line = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
            let last_line = text[range.end..]
                .find('\n')
                .map_or(text.len(), |i| range.end + i);
            let shown_lines = &text[first_line..last_line];
            let unmarked = shown_lines
                .split_once("PRIVATE KEY-----")
                .map_or(shown_lines, |(before, _)| before);
            if unmarked
                .lines()
                .any(crate::log_redact::looks_like_private_key_body)
            {
                return None;
            }
        }
        let values = if needs_format || !secrets.is_empty() {
            secrets.redact_stream_range(&text, &mut range)
        } else {
            Cow::Borrowed(text.as_ref())
        };
        crate::log_redact::shells_ticket_range(&values, range, ticket).ok()
    }

    pub(super) fn shell_mask_window_with_values(
        bytes: &[u8],
        range: std::ops::Range<usize>,
        starts_capture: bool,
        ends_capture: bool,
        no_format_context: bool,
        prior_multiline: (bool, bool),
        secrets: &crate::log_redact::SecretValues,
        ticket_digest: Option<&str>,
    ) -> Option<String> {
        let text = String::from_utf8_lossy(bytes);
        let mut range = lossy_watch_offset(bytes, range.start, false)
            ..lossy_watch_offset(bytes, range.end, true);
        align_watch_range(&text, &mut range);
        if !multiline_prefix_is_known(&text[..range.start], prior_multiline) {
            return None;
        }
        if crate::log_redact::json_secret_value_open_at_end(&text, range.end) {
            return None;
        }
        let region = if no_format_context {
            0..text.len()
        } else {
            watch_mask_region(
                &text,
                &range,
                secrets,
                starts_capture,
                ends_capture,
                usize::MAX,
            )?
        };
        range = range.start - region.start..range.end - region.start;
        // Watch matches expand to include every secret they touch. A stream
        // instead owns a replacement only in the range containing its first
        // raw byte; otherwise a long secret repeats its placeholder in every
        // chunk. Stream mapping preserves unchanged header prefixes and
        // suffixes while leaving the existing watch behavior unchanged.
        let values = secrets.redact_stream_range(&text[region], &mut range);
        align_watch_range(&values, &mut range);
        crate::log_redact::shells_ticket_range(&values, range, ticket_digest).ok()
    }

    /// Shell replies keep the terminal render's cap and can use the credentials
    /// currently known after a restart. Notices require the launch's context.
    pub(super) fn terminal_preview_for_reply(
        &self,
        metadata: &PersistedTask,
        cache: &TerminalOutputCache,
        paths: Option<&TaskPaths>,
    ) -> (String, bool) {
        if cache.output_preview.is_empty() {
            return (String::new(), cache.output_truncated);
        }
        if cache.kind == TerminalOutputKind::Structured && cache.output_truncated {
            // This branch contains only the generated artifact pointer.
            return (cache.output_preview.clone(), true);
        }
        let task = self.task(&metadata.task_id);
        let paths = task.as_ref().map(|task| &task.paths).or(paths);
        let withhold = |reason| {
            let (text, truncated, _) = withheld_preview(reason, cache);
            (text, truncated)
        };
        let has_live_values = task.as_ref().is_some_and(|task| {
            task.completion_secrets
                .lock()
                .is_ok_and(|values| values.is_some())
        });
        let secrets = if !has_live_values && self.recovered_capture_can_preview(metadata, paths) {
            Default::default()
        } else if !has_live_values && Self::requires_recovered_capture_proof(metadata) {
            return withhold(restart_preview_withheld());
        } else {
            match super::agent_output::agent_secret_values(self, metadata, task.as_deref()) {
                Ok(values) => values,
                Err(error) => return withhold(error.reason),
            }
        };
        let Some(paths) = paths else {
            return withhold(TRUNCATED_PREVIEW_WITHHELD);
        };
        let buffer = BgBuffer::registered(paths, BgMode::Pipes);
        self.project_terminal_reply(metadata, cache, paths, &buffer, &secrets)
    }

    pub(super) fn completion_preview_for_notice(
        &self,
        metadata: &PersistedTask,
        cache: &TerminalOutputCache,
        paths: Option<&TaskPaths>,
    ) -> (String, bool, Option<usize>) {
        let task = self.task(&metadata.task_id);
        let paths = task.as_ref().map(|task| &task.paths).or(paths);
        let live_values = task.as_ref().and_then(|task| {
            task.completion_secrets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        let empty_secrets = crate::log_redact::SecretValues::default();
        let secrets = live_values.as_ref().or_else(|| {
            (self.recovered_capture_can_preview(metadata, paths)
                || (!Self::requires_recovered_capture_proof(metadata)
                    && metadata.has_safe_completion_redaction_after_restart()))
            .then_some(&empty_secrets)
        });
        let Some(secrets) = secrets else {
            return withheld_preview(restart_preview_withheld(), cache);
        };
        let secrets = &self.with_chat_output_masks(&metadata.session_id, secrets.clone());
        if cache.output_preview.is_empty() {
            let blob_lines =
                matches!(cache.kind, TerminalOutputKind::PlainBlob { .. }).then_some(0);
            return (String::new(), cache.output_truncated, blob_lines);
        }
        let Some(paths) = paths else {
            return withheld_preview(TRUNCATED_PREVIEW_WITHHELD, cache);
        };
        let buffer = BgBuffer::registered(paths, BgMode::Pipes);
        let mut capture = capture_reads::Combined::open(&buffer);
        let prefixes = capture.as_ref().map_or_else(
            || super::agent_output::capture_prefixes(&buffer),
            |capture| capture.removed,
        );
        let capture_lost_prefix = prefixes != [0, 0]
            || cache
                .recovery
                .as_ref()
                .is_some_and(|recovery| recovery.disk_truncated_prefix_bytes() > 0);
        if capture_lost_prefix {
            return withheld_preview(TRUNCATED_PREVIEW_WITHHELD, cache);
        }
        let plain_blob = matches!(cache.kind, TerminalOutputKind::PlainBlob { .. });
        let partial_preview = || withheld_preview(TRUNCATED_PREVIEW_WITHHELD, cache);
        // Most captures hold nothing to mask. A scan of bounded windows proves
        // that without holding the whole capture in memory; only a capture
        // that may hold a credential is read whole and masked as one text.
        let needs_mask = capture.as_mut().and_then(|capture| {
            capture_reads::sampled_capture_needs_full_mask(capture, secrets, plain_blob, None)
        });
        let mut full = match needs_mask {
            None => return partial_preview(),
            Some(false) => None,
            Some(true) => match buffer.read_complete_for_notice() {
                Some(streams) => Some(streams),
                None => return partial_preview(),
            },
        };
        let scanned_clean = full.is_none();
        let mut raw = full
            .as_ref()
            .map(|(stdout, stderr)| combine_streams(stdout, stderr))
            .unwrap_or_default();
        let mut changed_before_normalizing = false;
        if !plain_blob && raw.contains('\r') {
            match super::agent_output::mask_text(&raw, secrets, None) {
                Ok(Cow::Owned(text)) => {
                    raw = text;
                    changed_before_normalizing = true;
                }
                Ok(Cow::Borrowed(_)) => {}
                Err(_) => return partial_preview(),
            }
        }
        if !plain_blob {
            normalize_piped_display_output(&mut raw);
        }
        let Ok(masked_raw) = super::agent_output::mask_text(&raw, secrets, None) else {
            return partial_preview();
        };
        let secret_redaction_changed =
            changed_before_normalizing || matches!(&masked_raw, Cow::Owned(_));
        let mut safe_cache = cache.clone();
        if let Some(recovery) = &mut safe_cache.recovery {
            for line in &mut recovery.final_lines {
                *line = match super::agent_output::mask_text(line, secrets, None) {
                    Ok(line) => line.into_owned(),
                    Err(_) => return partial_preview(),
                };
            }
        }
        if secret_redaction_changed {
            let masked = masked_raw.to_string();
            // Re-render only credential-bearing output. Ordinary completions
            // reuse the terminal cache and never invoke the compressor twice.
            let body = if cache.kind == TerminalOutputKind::Compressed {
                // Repeat the terminal render's per-stream ending repair, or a
                // compressor that keeps stderr's last line can drop stdout's
                // verdict. Each stream is masked the same way as the body, so
                // a restored line carries placeholders, never the credential.
                let (stdout, stderr) = full.take().unwrap_or_default();
                let [stdout, stderr] = [stdout, stderr].map(|stream| {
                    let mut stream =
                        super::agent_output::mask_text(&stream, secrets, None)?.into_owned();
                    normalize_piped_display_output(&mut stream);
                    super::agent_output::mask_text(&stream, secrets, None).map(Cow::into_owned)
                });
                let (Ok(stdout), Ok(stderr)) = (stdout, stderr) else {
                    return partial_preview();
                };
                let endings = stream_endings([&stdout, &stderr]);
                let mut compressed =
                    self.compress_output(&metadata.command, masked, metadata.exit_code);
                let final_lines = restore_stream_endings(&mut compressed, &endings);
                if let Some(recovery) = &mut safe_cache.recovery {
                    recovery.final_lines = final_lines;
                }
                compressed.text
            } else {
                masked
            };
            // Replacing the body also removes terminal-rendering trailers.
            // Restore recovery notes and pipeline warnings before the smaller
            // completion cap, including when the new body fits under that cap.
            safe_cache.output_preview = if let Some(recovery) = &mut safe_cache.recovery {
                let (preview, truncated) = match cache.kind {
                    TerminalOutputKind::Raw => {
                        render_raw_body_with_recovery_marker(&body, recovery)
                    }
                    TerminalOutputKind::PlainBlob { .. } => {
                        let (preview, truncated, shown_lines) =
                            git_blob::cap_git_blob_prefix(&body, recovery);
                        safe_cache.kind = TerminalOutputKind::PlainBlob { shown_lines };
                        (preview, truncated)
                    }
                    _ => render_body_with_recovery_marker(&body, recovery),
                };
                safe_cache.output_truncated |= truncated;
                preview
            } else {
                body
            };
            if !plain_blob {
                normalize_piped_display_output(&mut safe_cache.output_preview);
            }
            append_pipeline_warning(
                &mut safe_cache,
                metadata,
                task.as_ref().map(|task| &task.paths),
            );
        }
        let masked_values = secrets.redact_output(&safe_cache.output_preview);
        safe_cache.output_preview = masked_values.into_owned();
        let (preview, truncated) =
            completion_preview_pieces_for_cache(&safe_cache, metadata.exit_code);
        let blob_lines = match safe_cache.kind {
            TerminalOutputKind::PlainBlob { shown_lines } => Some(
                if safe_cache.output_preview.len()
                    > completion_preview_threshold(metadata.exit_code == Some(0))
                {
                    git_blob::notice_line_count(&preview.text)
                } else {
                    shown_lines
                },
            ),
            _ => None,
        };
        let Some(digest) = metadata.completion_ticket_digest.as_deref() else {
            return (preview.text, truncated, blob_lines);
        };
        let intact_cache = !safe_cache
            .recovery
            .as_ref()
            .is_some_and(|recovery| recovery.byte_truncated);
        // Ticket masking compares the preview with the capture's two ends. A
        // capture the scan found clean is unchanged by masking, so its ends
        // are read alone rather than the whole capture.
        // A notice can show the end of the blob's cached prefix, not the end
        // of the capture. Read through that prefix, including its masking halo.
        let width = if plain_blob {
            safe_cache.output_preview.len()
        } else {
            preview.text.len()
        } + crate::log_redact::TICKET_HALO_BYTES;
        let edges = scanned_clean
            .then(|| capture_reads::read_raw_edges(&buffer, width, plain_blob))
            .flatten();
        let mut whole = String::new();
        if scanned_clean && edges.is_none() {
            let Some((stdout, stderr)) = buffer.read_complete_for_notice() else {
                return withheld_preview(TRUNCATED_PREVIEW_WITHHELD, cache);
            };
            whole = combine_streams(&stdout, &stderr);
            if !plain_blob {
                normalize_piped_display_output(&mut whole);
            }
        }
        let raw = match &edges {
            Some(capture_reads::RawEdges::Ends { head, tail }) => RawSlices {
                head,
                more_after_head: true,
                tail,
                more_before_tail: true,
            },
            Some(capture_reads::RawEdges::Whole(text)) => RawSlices::of(text, width),
            None if scanned_clean => RawSlices::of(&whole, width),
            None => RawSlices::of(&masked_raw, width),
        };
        match mask_rendered_ticket_preview(
            raw,
            &safe_cache.output_preview,
            intact_cache,
            safe_cache
                .recovery
                .as_ref()
                .map(|recovery| recovery.final_lines.as_slice())
                .unwrap_or(&[]),
            &preview,
            digest,
            plain_blob,
        ) {
            Ok(preview) => (preview, truncated, blob_lines),
            Err(RenderedTicketPreviewError::UnmappedEdge(remaining)) if scanned_clean => {
                raw_ending_notice(
                    &buffer,
                    paths,
                    metadata,
                    &safe_cache,
                    secrets,
                    digest,
                    remaining,
                )
                .map(|preview| {
                    let blob_lines = plain_blob.then(|| git_blob::notice_line_count(&preview));
                    (preview, true, blob_lines)
                })
                .unwrap_or_else(|| withheld_preview(TRUNCATED_PREVIEW_WITHHELD, cache))
            }
            Err(_) => withheld_preview(TRUNCATED_PREVIEW_WITHHELD, cache),
        }
    }

    #[doc(hidden)]
    pub fn mask_notice_text(&self, metadata: &PersistedTask, text: &str) -> String {
        if text.is_empty() {
            return String::new();
        }
        let task = self.task(&metadata.task_id);
        let guard = task.as_ref().map(|task| {
            task.completion_secrets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let values = match guard.as_deref().and_then(Option::as_ref) {
            Some(secrets) => secrets.clone(),
            None if metadata.has_safe_completion_redaction_after_restart() => Default::default(),
            None => return crate::log_redact::SECRET_PLACEHOLDER.into(),
        };
        let values = self.with_chat_output_masks(&metadata.session_id, values);
        let masked = values.redact(text);
        crate::log_redact::redact_ticket_digest(
            &masked,
            metadata.completion_ticket_digest.as_deref(),
        )
        .map(|text| text.into_owned())
        .unwrap_or_else(|_| crate::log_redact::SECRET_PLACEHOLDER.into())
    }

    pub(super) fn mask_completion_text(&self, task_id: &str, text: &mut String) {
        let task = self.task(task_id);
        let ticket_digest = task.as_ref().and_then(|task| {
            task.lock_state()
                .ok()
                .and_then(|state| state.metadata.completion_ticket_digest.clone())
        });
        let guard = task.as_ref().map(|task| {
            task.completion_secrets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let values = guard
            .as_deref()
            .and_then(Option::as_ref)
            .cloned()
            .unwrap_or_default();
        let values = task.as_ref().map_or_else(
            || values.clone(),
            |task| self.with_chat_output_masks(&task.session_id, values.clone()),
        );
        let masked = values.redact(text);
        let secret_redaction_changed = matches!(&masked, Cow::Owned(_));
        let Ok(masked) = crate::log_redact::redact_ticket_digest(&masked, ticket_digest.as_deref())
        else {
            *text = TRUNCATED_PREVIEW_WITHHELD.to_string();
            if let Some(task) = task.as_ref() {
                for path in [&task.paths.stdout, &task.paths.stderr] {
                    text.push_str("\nOutput file: ");
                    text.push_str(&aft_redactor(&path.to_string_lossy()));
                }
            }
            return;
        };
        let ticket_redaction_changed = matches!(&masked, Cow::Owned(_));
        if secret_redaction_changed || ticket_redaction_changed {
            *text = masked.into_owned();
        }
    }
}

pub(super) fn multiline_prefix_is_known(prefix: &str, prior: (bool, bool)) -> bool {
    if prior.0 {
        // Three unescaped quotes close any value or field opening that could
        // have begun before this source window.
        let mut known = false;
        let mut escaped = false;
        let mut quotes = 0;
        for byte in prefix.bytes() {
            if !known {
                known = byte != b'\\';
                continue;
            }
            if byte == b'\\' {
                escaped = !escaped;
                continue;
            }
            if byte == b'"' && !escaped {
                quotes += 1;
            }
            escaped = false;
        }
        if quotes < 3 {
            return false;
        }
    }
    !prior.1 || crate::log_redact::shells_private_boundary_before(prefix, prefix.len())
}

fn watch_starts_after_cut_fragment(
    from: u64,
    bytes: &[u8],
    match_start: usize,
    starts_capture: bool,
) -> bool {
    if starts_capture || from != 0 {
        return true;
    }
    let limit = WATCH_PREVIEW_LINE_CAP_BYTES.min(bytes.len());
    let skipped = bytes[..limit]
        .iter()
        .position(|&b| b == b'\n')
        .map_or(limit, |i| i + 1);
    match_start >= skipped
}

/// The window of the capture to read for rendering a watch match at `range`:
/// enough to find the whole lines of the largest maskable region around it
/// plus a halo for credentials that cross a line break. `None` when the match
/// alone is larger than that region.
pub(super) fn watch_preview_source_range(
    range: std::ops::Range<usize>,
    len: usize,
) -> Option<std::ops::Range<usize>> {
    let start = range.start.min(len);
    let end = range.end.min(len).max(start);
    if end - start > WATCH_PREVIEW_LINE_CAP_BYTES {
        return None;
    }
    // Any region of at most the cap that contains the match lies between
    // end - cap and start + cap.
    let reach = WATCH_PREVIEW_LINE_CAP_BYTES + WATCH_CROSS_LINE_HALO_BYTES;
    let window = end.saturating_sub(reach)..start.saturating_add(reach).min(len);
    Some(window)
}

fn agent_mask_region(
    text: &str,
    range: &std::ops::Range<usize>,
    secrets: &crate::log_redact::SecretValues,
    (starts_capture, ends_capture): (bool, bool),
    line_cap: usize,
) -> Result<std::ops::Range<usize>, UnavailablePreview> {
    let unavailable = || UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD);
    if secrets.longest_value_len() > WATCH_PREVIEW_LINE_CAP_BYTES {
        return Err(unavailable());
    }
    if whole_lines(text, range.clone(), starts_capture, ends_capture)
        .is_some_and(|lines| lines.len() <= line_cap)
    {
        return watch_mask_region(text, range, secrets, starts_capture, ends_capture, line_cap)
            .ok_or_else(unavailable);
    }
    let shown = text[range.clone()]
        .strip_suffix('\n')
        .unwrap_or(&text[range.clone()]);
    if shown.contains('\n') {
        return Err(UnavailablePreview::line_limit());
    }
    let halo = WATCH_PREVIEW_LINE_CAP_BYTES;
    let start = floor_char_boundary(text, range.start.saturating_sub(halo));
    let end = ceil_char_boundary(text, (range.end + halo).min(text.len()));
    if (!starts_capture && range.start - start < halo && !text[start..range.start].contains('\n'))
        || (!ends_capture
            && end - range.end < halo
            && !text[range.end..end].contains('\n')
            && !text[range.clone()].ends_with('\n'))
        || crate::log_redact::json_secret_value_open_at_end(&text[start..end], end - start)
        || !multiline_prefix_is_known(
            &text[start..range.start],
            (
                false,
                crate::log_redact::has_private_key_marker(&text[..start]),
            ),
        )
    {
        return Err(unavailable());
    }
    // Key bodies occupy lines of their own. Retain the whole-line check if
    // the fallback was only needed for a neighbouring long line.
    let line_start = text[..range.start].rfind('\n').map_or(0, |i| i + 1);
    let line_end = text[range.end..]
        .find('\n')
        .map_or(text.len(), |i| range.end + i);
    if !starts_capture
        && !crate::log_redact::has_private_key_marker(&text[..line_start])
        && text
            .get(line_start..line_end)
            .is_some_and(crate::log_redact::looks_like_private_key_body)
    {
        return Err(unavailable());
    }
    Ok(start..end)
}

/// The part of `text` (a capture window) to mask for a watch preview of
/// `matched`. Masking a cut slice can miss a credential whose label or start
/// lies outside it, and the displayed context would then show the rest of the
/// value. So the region covers the displayed context extended to whole lines:
/// every redactor pattern but two stops at a newline (see `log_redact`). The
/// region is widened further for the two that do not, JSON secret fields and
/// private-key blocks, and for exact credential values containing a newline.
/// `None` means the preview must be withheld: the lines holding the match
/// would exceed the caller's line limit or reach past the window, or
/// the window cannot show whether the region starts inside a key block or ends
/// inside a JSON secret value. Context lines that cannot be included this way
/// are left out of the preview instead.
fn watch_mask_region(
    text: &str,
    matched: &std::ops::Range<usize>,
    secrets: &crate::log_redact::SecretValues,
    starts_capture: bool,
    ends_capture: bool,
    line_limit: usize,
) -> Option<std::ops::Range<usize>> {
    let shown = super::super::watches::context_range(text, matched.start, matched.end);
    // Prefer the full displayed context, side by side; a context side whose
    // line runs out of the window falls back to the match's own line.
    let start = if whole_lines(text, shown.start..matched.end, starts_capture, true).is_some() {
        shown.start
    } else {
        matched.start
    };
    let end = if whole_lines(text, matched.start..shown.end, true, ends_capture).is_some() {
        shown.end
    } else {
        matched.end
    };
    let spanning = {
        let mut spans = crate::log_redact::json_secret_field_spans(text);
        spans.extend(secrets.cross_line_spans(text));
        spans
    };
    let key_blocks = crate::log_redact::private_key_spans(text);
    [start..end, matched.clone()].into_iter().find_map(|seed| {
        mask_region_from(
            text,
            seed,
            &spanning,
            &key_blocks,
            starts_capture,
            ends_capture,
            line_limit,
        )
    })
}

fn mask_region_from(
    text: &str,
    mut region: std::ops::Range<usize>,
    spanning: &[std::ops::Range<usize>],
    key_blocks: &[std::ops::Range<usize>],
    starts_capture: bool,
    ends_capture: bool,
    line_limit: usize,
) -> Option<std::ops::Range<usize>> {
    loop {
        region = whole_lines(text, region, starts_capture, ends_capture)?;
        if region.len() > line_limit {
            return None;
        }
        let mut widened = region.clone();
        for span in spanning {
            if span.start < widened.start && span.end > widened.start {
                widened.start = span.start;
            }
            if span.start < widened.end && span.end > widened.end {
                widened.end = span.end;
            }
        }
        // A key block that opens inside the region and runs past its end is
        // still masked to the region's end, so only its start matters.
        for span in key_blocks {
            if span.start < widened.start && span.end > widened.start {
                widened.start = span.start;
            }
        }
        if widened == region {
            break;
        }
        region = widened;
    }
    // A JSON secret value still open at the window's end may close beyond it;
    // its visible part would not be recognized.
    if !ends_capture && crate::log_redact::json_secret_value_open_at_end(text, region.end) {
        return None;
    }
    // With no BEGIN or END line before the region in the window, a key block
    // that began before the window could still be open. Its body lines are the
    // secret, so withhold a region showing a body-shaped line before any marker.
    if !starts_capture && !crate::log_redact::has_private_key_marker(&text[..region.start]) {
        let unmarked = &text[region.clone()];
        let unmarked = unmarked
            .find("PRIVATE KEY-----")
            .map_or(unmarked, |marker| &unmarked[..marker]);
        if unmarked
            .lines()
            .any(crate::log_redact::looks_like_private_key_body)
        {
            return None;
        }
    }
    Some(region)
}

/// Extend `range` to the start and end of the lines it touches, including the
/// last line's newline. `None` when a needed newline lies outside the window
/// and the window does not reach that end of the capture.
fn whole_lines(
    text: &str,
    range: std::ops::Range<usize>,
    starts_capture: bool,
    ends_capture: bool,
) -> Option<std::ops::Range<usize>> {
    let start = match text[..range.start].rfind('\n') {
        Some(newline) => newline + 1,
        None if starts_capture => 0,
        None => return None,
    };
    let end = if range.end > range.start && text.as_bytes()[range.end - 1] == b'\n' {
        range.end
    } else {
        match text[range.end..].find('\n') {
            Some(newline) => range.end + newline + 1,
            None if ends_capture => text.len(),
            None => return None,
        }
    };
    Some(start..end.max(start))
}

#[cfg(test)]
fn withheld_watch_preview() -> (String, String) {
    (
        crate::log_redact::SECRET_PLACEHOLDER.to_string(),
        TRUNCATED_PREVIEW_WITHHELD.to_string(),
    )
}

/// When compression obscures the source of a displayed line, use the two
/// original stream endings instead. The intact capture must already have been
/// checked for credential patterns and exact secret values. Include preceding
/// bytes so a ticket crossing the start of a displayed range can still be masked.
fn raw_ending_notice(
    buffer: &BgBuffer,
    paths: &TaskPaths,
    metadata: &PersistedTask,
    cache: &TerminalOutputCache,
    secrets: &crate::log_redact::SecretValues,
    digest: &str,
    mut remaining: usize,
) -> Option<String> {
    use crate::log_redact::{redact_ticket_digest_range, ticket_digest_windows, TICKET_HALO_BYTES};

    let exit_ok = metadata.exit_code == Some(0);
    let width = completion_preview_threshold(exit_ok);
    let mut mask = |text: &str, mut range: std::ops::Range<usize>| {
        remaining = remaining.checked_sub(ticket_digest_windows(text))?;
        let masked = redact_ticket_digest_range(text, &mut range, Some(digest)).ok()?;
        masked.get(range).map(str::to_owned)
    };
    let mut stream_end = |stream| {
        let text = capture_reads::read_notice_stream_end(
            buffer,
            stream,
            width + width.max(TICKET_HALO_BYTES),
        )?;
        let start = text.ceil_char_boundary(text.len().saturating_sub(width));
        let range = preserve_token_boundaries(text.as_bytes(), start..text.len(), width);
        mask(&text, range)
    };
    let stdout = stream_end(StreamKind::Stdout)?;
    let stderr = stream_end(StreamKind::Stderr)?;
    let (stdout, stderr) = (stdout.trim_end(), stderr.trim_end());
    let final_lines: Vec<_> = [&stdout, &stderr]
        .into_iter()
        .filter_map(|text| text.lines().last().map(str::to_owned))
        .collect();
    let mut body = combine_streams(stdout, stderr);

    let mut warning = cache.clone();
    warning.output_preview.clear();
    append_pipeline_warning(&mut warning, metadata, Some(paths));
    if !warning.output_preview.is_empty() {
        let note = secrets.redact(&warning.output_preview);
        body = combine_streams(body.trim_end(), &mask(&note, 0..note.len())?);
    }
    let marker = recovery_marker(cache.recovery.as_ref()?)?;
    let marker = secrets.redact(&marker);
    let marker = mask(&marker, 0..marker.len())?;
    Some(
        super::super::output::cap_completion_output_preserving(
            &body,
            Some(&marker),
            exit_ok,
            &final_lines,
        )
        .text,
    )
}

#[derive(Debug)]
enum RenderedTicketPreviewError {
    UnmappedEdge(usize),
    MaskingUnavailable,
}

impl From<crate::log_redact::TicketRedactionBudgetExceeded> for RenderedTicketPreviewError {
    fn from(_: crate::log_redact::TicketRedactionBudgetExceeded) -> Self {
        Self::MaskingUnavailable
    }
}

/// The start and end of the displayed capture that ticket masking locates in
/// a rendered preview, and whether more of the capture lies past each.
struct RawSlices<'a> {
    head: &'a str,
    more_after_head: bool,
    tail: &'a str,
    more_before_tail: bool,
}

impl<'a> RawSlices<'a> {
    /// The first and last `width` bytes of `raw`, widened to char boundaries.
    fn of(raw: &'a str, width: usize) -> Self {
        let head_end = ceil_char_boundary(raw, width.min(raw.len()));
        let tail_start = floor_char_boundary(raw, raw.len().saturating_sub(width));
        Self {
            head: &raw[..head_end],
            more_after_head: head_end < raw.len(),
            tail: &raw[tail_start..],
            more_before_tail: tail_start > 0,
        }
    }
}

fn mask_rendered_ticket_preview(
    raw: RawSlices<'_>,
    cache: &str,
    intact_cache: bool,
    final_lines: &[String],
    preview: &super::super::output::PiecedText,
    digest: &str,
    plain_blob: bool,
) -> Result<String, RenderedTicketPreviewError> {
    use super::super::output::CapPiece;
    use crate::log_redact::{
        TicketRedactionBudgetExceeded, TICKET_HALO_BYTES, TICKET_REDACTION_BYTES,
        TICKET_REDACTION_WINDOWS,
    };
    if preview.text.len() > TICKET_REDACTION_BYTES || cache.len() > TICKET_REDACTION_BYTES {
        return Err(RenderedTicketPreviewError::MaskingUnavailable);
    }
    // Locate whole bounded raw head/tail slices in the terminal cache first.
    // A displayed line inside one of them has its raw neighbors at a known
    // offset. A line elsewhere can use its cache neighbors only if no byte cut
    // destroyed them; otherwise withhold rather than guess. The caller cut the
    // slices at the preview's length plus the halo.
    let sources = [
        (raw.head, false, raw.more_after_head),
        (raw.tail, raw.more_before_tail, false),
    ];
    let mappings = if plain_blob {
        // The cache starts at capture byte zero, but the capture head extends
        // past the cache's recovery marker to supply the undisplayed halo.
        let common = raw
            .head
            .bytes()
            .zip(cache.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        [
            Some((raw.head, 0, common, false, raw.more_after_head)),
            None,
        ]
    } else {
        sources.map(|(source, cut_start, cut_end)| {
            cache
                .find(source)
                .map(|start| (source, start, source.len(), cut_start, cut_end))
        })
    };
    let mut remaining = TICKET_REDACTION_WINDOWS;
    let mut output = String::new();
    let mut mask = |slice: &str,
                    mut range: std::ops::Range<usize>,
                    output: &mut String|
     -> Result<(), TicketRedactionBudgetExceeded> {
        remaining = remaining
            .checked_sub(crate::log_redact::ticket_digest_windows(slice))
            .ok_or(TicketRedactionBudgetExceeded)?;
        let masked =
            crate::log_redact::redact_ticket_digest_range(slice, &mut range, Some(digest))?;
        output.push_str(&masked[range]);
        Ok(())
    };
    for piece in &preview.pieces {
        let piece_range = match piece {
            CapPiece::Input(range) => range.clone(),
            // Markers and separators the cap wrote have no capture neighbors.
            CapPiece::Inserted(text) => {
                mask(text, 0..text.len(), &mut output)?;
                continue;
            }
        };
        let Some(copied) = cache.get(piece_range.clone()) else {
            return Err(RenderedTicketPreviewError::MaskingUnavailable);
        };
        // Each displayed line is checked at the cache position it was copied
        // from, so an identical line elsewhere never decides its masking.
        let mut cache_start = piece_range.start;
        for line in copied.split_inclusive('\n') {
            let line_start = cache_start;
            cache_start += line.len();
            let newline = line.ends_with('\n');
            let line = line.strip_suffix('\n').unwrap_or(line);
            if !line.is_empty() {
                let edge_hex = line.as_bytes()[0].is_ascii_hexdigit()
                    || line.as_bytes()[line.len() - 1].is_ascii_hexdigit();
                let origin = mappings.iter().flatten().find_map(
                    |(source, mapped_start, mapped_len, cut_start, cut_end)| {
                        let start = line_start.checked_sub(*mapped_start)?;
                        let end = start + line.len();
                        if end > *mapped_len
                            || (*cut_start && start < TICKET_HALO_BYTES)
                            || (*cut_end && end + TICKET_HALO_BYTES > source.len())
                        {
                            return None;
                        }
                        Some((*source, start))
                    },
                );
                // Compression can remove lines before the stream ending, leaving
                // no complete tail slice in the cache. If a displayed line matches
                // a saved final line and a complete line at the raw output's end,
                // its displayed bytes can still be located in the raw tail.
                let ending_origin = final_lines
                    .iter()
                    .any(|final_line| final_line == line)
                    .then(|| {
                        let tail = raw.tail;
                        let prefix = tail.trim_end_matches('\n').strip_suffix(line)?;
                        (prefix.ends_with('\n') || (!raw.more_before_tail && prefix.is_empty()))
                            .then_some((tail, prefix.len()))
                    })
                    .flatten();
                let (source, start) = match origin.or(ending_origin) {
                    Some(origin) => origin,
                    None if intact_cache || !edge_hex => (cache, line_start),
                    None => return Err(RenderedTicketPreviewError::UnmappedEdge(remaining)),
                };
                let from = floor_char_boundary(source, start.saturating_sub(TICKET_HALO_BYTES));
                let to = ceil_char_boundary(
                    source,
                    (start + line.len() + TICKET_HALO_BYTES).min(source.len()),
                );
                mask(
                    &source[from..to],
                    start - from..start - from + line.len(),
                    &mut output,
                )?;
            }
            if newline {
                output.push('\n');
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
mod shells_stream_tests {
    use super::*;

    #[test]
    fn shells_v1_service_key_crossing_a_chunk_cut_is_masked_once() {
        let token = format!("npm_{}", "Ab2c".repeat(9));
        let raw = format!("before {token} after\n");
        let cut = raw.find(&token).unwrap() + 16;
        let values = crate::log_redact::SecretValues::default();
        let render = |range| {
            BgTaskRegistry::shell_mask_window_with_values(
                raw.as_bytes(),
                range,
                true,
                true,
                false,
                (false, false),
                &values,
                None,
            )
            .unwrap()
        };
        assert_eq!(
            render(0..cut) + &render(cut..raw.len()),
            format!("before {} after\n", crate::log_redact::SECRET_PLACEHOLDER),
        );
    }

    #[test]
    fn shells_v1_generic_header_replacement_is_owned_by_one_raw_chunk() {
        let prefix = format!("{}\n", "x".repeat(61));
        let spaces = " ".repeat(200);
        let raw = format!(
            "{prefix}Authorization:{spaces}Bearer {}\nafter",
            "q".repeat(100)
        );
        let values = crate::log_redact::SecretValues::default();
        let first = BgTaskRegistry::shell_mask_window_with_values(
            raw.as_bytes(),
            0..64,
            true,
            true,
            false,
            (false, false),
            &values,
            None,
        )
        .unwrap();
        assert!(
            first.len() <= 64,
            "unchanged header prefixes must not expand a chunk"
        );
        let second = BgTaskRegistry::shell_mask_window_with_values(
            raw.as_bytes(),
            64..raw.len(),
            true,
            true,
            false,
            (false, false),
            &values,
            None,
        )
        .unwrap();
        assert_eq!(
            first + &second,
            format!(
                "{prefix}Authorization:{spaces}Bearer {}\nafter",
                crate::log_redact::SECRET_PLACEHOLDER
            )
        );
    }
}

#[cfg(test)]
mod ticket_preview_tests {
    use super::*;

    #[test]
    fn completion_ticket_fragment_requires_cache_source_mapping() {
        let ticket = "d34db33f89ab01cd7654ef2098ac1357";
        let fragment = &ticket[16..];
        let raw = format!("{fragment}\n{}{ticket}\n", "x".repeat(10_000));
        let cache = format!("unrelated compressed head\n[cut]\n{fragment}\n");
        let digest = blake3::hash(ticket.as_bytes()).to_hex().to_string();
        let at = cache.find(fragment).unwrap();
        let preview = crate::bash_background::output::PiecedText {
            text: fragment.to_string(),
            pieces: vec![crate::bash_background::output::CapPiece::Input(
                at..at + fragment.len(),
            )],
        };
        // A matching fragment at the start of raw output is not evidence for
        // the bytes neighboring the displayed, already-truncated occurrence.
        assert!(mask_rendered_ticket_preview(
            ticket_ends(&raw, &preview),
            &cache,
            false,
            &[],
            &preview,
            &digest,
            false
        )
        .is_err());
    }

    /// The raw ends `masked_terminal_preview` hands to ticket masking.
    fn ticket_ends<'a>(
        raw: &'a str,
        preview: &crate::bash_background::output::PiecedText,
    ) -> RawSlices<'a> {
        RawSlices::of(
            raw,
            preview.text.len() + crate::log_redact::TICKET_HALO_BYTES,
        )
    }

    #[test]
    fn completion_ticket_fragment_is_checked_where_it_was_copied_from() {
        use crate::bash_background::output::{CapPiece, PiecedText};
        let ticket = "d34db33f89ab01cd7654ef2098ac1357";
        let fragment = &ticket[16..];
        // The same 16 hex digits stand alone on the first line and end the
        // ticket on the second.
        let cache = format!("{fragment}\n{}{fragment}\n", &ticket[..16]);
        let digest = blake3::hash(ticket.as_bytes()).to_hex().to_string();
        let copied_from = |at: usize| PiecedText {
            text: fragment.to_string(),
            pieces: vec![CapPiece::Input(at..at + fragment.len())],
        };
        let in_ticket = cache.rfind(fragment).unwrap();
        assert_eq!(
            mask_rendered_ticket_preview(
                ticket_ends(&cache, &copied_from(in_ticket)),
                &cache,
                true,
                &[],
                &copied_from(in_ticket),
                &digest,
                false
            )
            .unwrap(),
            crate::log_redact::SECRET_PLACEHOLDER
        );
        assert_eq!(
            mask_rendered_ticket_preview(
                ticket_ends(&cache, &copied_from(0)),
                &cache,
                true,
                &[],
                &copied_from(0),
                &digest,
                false
            )
            .unwrap(),
            fragment
        );
    }
}

#[cfg(test)]
mod keep_pattern_tests {
    use super::keep_pattern_visible;
    use crate::log_redact::SECRET_PLACEHOLDER as HIDDEN;

    #[test]
    fn a_pattern_masked_as_part_of_a_credential_stays_visible() {
        let token = format!("ghp_{}", "A".repeat(36));
        let raw = format!("token {token} done");
        let masked = format!("token {HIDDEN} done");
        // The rest of the credential stays hidden behind a placeholder.
        assert_eq!(
            keep_pattern_visible(&raw, &masked, "ghp_"),
            format!("token ghp_{HIDDEN} done")
        );
        // A pattern that is the whole credential is shown as given.
        assert_eq!(keep_pattern_visible(&raw, &masked, &token), raw);
        // Only the hidden part of a pattern that starts in visible text is
        // restored, so the visible part is not repeated.
        assert_eq!(
            keep_pattern_visible(&raw, &masked, "n ghp_AA"),
            format!("token ghp_AA{HIDDEN} done")
        );
        // A pattern in the middle of a credential keeps both sides hidden.
        assert_eq!(
            keep_pattern_visible(&raw, &masked, "AAAA"),
            format!("token {HIDDEN}AAAA{HIDDEN} done")
        );
    }

    #[test]
    fn every_hidden_occurrence_and_trailing_credential_is_handled() {
        let raw = "a=SECRETVALUE b=SECRETVALUE";
        let masked = format!("a={HIDDEN} b={HIDDEN}");
        assert_eq!(keep_pattern_visible(raw, &masked, "SECRETVALUE"), raw);
        assert_eq!(
            keep_pattern_visible(raw, &masked, "SECRET"),
            format!("a=SECRET{HIDDEN} b=SECRET{HIDDEN}")
        );
    }

    #[test]
    fn visible_patterns_and_unalignable_text_are_left_as_masked() {
        let raw = "READY token ghp_x";
        let masked = format!("READY token {HIDDEN}");
        assert_eq!(keep_pattern_visible(raw, &masked, "READY"), masked);
        // Masked text that does not line up with the raw line is never
        // patched with guessed raw bytes.
        let unrelated = format!("other {HIDDEN}");
        assert_eq!(keep_pattern_visible(raw, &unrelated, "ghp_"), unrelated);
    }
}

fn withheld_preview(reason: &str, cache: &TerminalOutputCache) -> (String, bool, Option<usize>) {
    let mut text = reason.to_string();
    for path in [&cache.output_path, &cache.stderr_path]
        .into_iter()
        .flatten()
    {
        text.push_str("\nOutput file: ");
        text.push_str(&aft_redactor(path));
    }
    let blob_lines = matches!(cache.kind, TerminalOutputKind::PlainBlob { .. }).then_some(0);
    (text, true, blob_lines)
}

fn align_watch_range(text: &str, range: &mut std::ops::Range<usize>) {
    range.start = text.floor_char_boundary(range.start.min(text.len()));
    range.end = text.ceil_char_boundary(range.end.min(text.len()).max(range.start));
}

/// Move both ends of a page to whole characters. A caller can ask for any byte
/// offset, so a page can start or end inside a character. The page where a
/// character starts shows all of it and the next page leaves it out; widening
/// the start as `align_watch_range` does would show it on both.
fn align_page_range(text: &str, range: &mut std::ops::Range<usize>) {
    range.start = text.ceil_char_boundary(range.start.min(text.len()));
    range.end = text.ceil_char_boundary(range.end.min(text.len()).max(range.start));
}

fn lossy_watch_offset(bytes: &[u8], offset: usize, round_up: bool) -> usize {
    let mut source_start = 0;
    let mut text_start = 0;
    // utf8_chunks groups invalid bytes exactly as from_utf8_lossy does, so an
    // invalid sequence contributes one replacement character in both mappings.
    for chunk in bytes.utf8_chunks() {
        let valid_end = source_start + chunk.valid().len();
        if offset <= valid_end {
            return text_start + offset.saturating_sub(source_start);
        }
        text_start += chunk.valid().len();
        source_start = valid_end + chunk.invalid().len();
        if offset < source_start {
            return text_start + if round_up { '\u{FFFD}'.len_utf8() } else { 0 };
        }
        if !chunk.invalid().is_empty() {
            text_start += '\u{FFFD}'.len_utf8();
        }
    }
    text_start
}
