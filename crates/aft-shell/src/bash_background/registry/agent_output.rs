//! Command output projected for callers of the shell tools, not for artifact reads.

use super::completion_preview::{UnavailablePreview, TRUNCATED_PREVIEW_WITHHELD};
use super::*;
use crate::log_redact::{
    mask_open_json_secret_value, mask_private_key_rest, redact_ticket_digest, SecretValues,
};
use std::borrow::Cow;

#[cfg(test)]
#[path = "agent_output_tests.rs"]
mod tests;

pub(super) fn agent_secret_values(
    registry: &BgTaskRegistry,
    metadata: &PersistedTask,
    live: Option<&BgTask>,
) -> Result<SecretValues, UnavailablePreview> {
    if let Some(values) = live.and_then(|task| {
        task.completion_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }) {
        return Ok(registry.with_chat_output_masks(&metadata.session_id, values));
    }
    if metadata.completion_has_secret_placeholders == Some(true)
        || secret_rules::placeholder::contains_placeholder_prefix_loose(&metadata.command)
    {
        return Err(UnavailablePreview::restart());
    }
    // At restart only today's inherited values are available. An opaque value
    // supplied only by a provider or per-call override will not be recognized.
    let environment: Vec<_> = std::env::vars_os()
        .filter(|(key, _)| {
            let Some(name) = key.to_str() else {
                return false;
            };
            !crate::agent_child_env::is_launch_control(name)
                && !crate::agent_child_env::is_subc_credential_env_key(name)
                && !name.eq_ignore_ascii_case(crate::gh_shim_paths::GH_SHIM_TICKET_ENV)
                && (!metadata.sandbox_native
                    || crate::sandbox_spawn::sandbox_base_environment_key(key))
                && (metadata.remote.is_none() || !crate::exec_remote::denied_environment_name(name))
        })
        .collect();
    Ok(registry.with_chat_output_masks(
        &metadata.session_id,
        SecretValues::from_environment(
            environment
                .iter()
                .map(|(key, value)| (key.as_os_str(), value.as_os_str())),
        ),
    ))
}

pub(super) fn mask_text<'a>(
    text: &'a str,
    secrets: &SecretValues,
    ticket: Option<&str>,
) -> Result<Cow<'a, str>, UnavailablePreview> {
    let masked = match secrets.redact_output(text) {
        Cow::Borrowed(text) => mask_open_json_secret_value(text),
        Cow::Owned(text) => Cow::Owned(mask_open_json_secret_value(&text).into_owned()),
    };
    match redact_ticket_digest(&masked, ticket) {
        Ok(Cow::Borrowed(_)) => Ok(masked),
        Ok(Cow::Owned(text)) => Ok(Cow::Owned(text)),
        Err(_) => Err(UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD)),
    }
}

pub(super) fn mask_text_bounded_ticket<'a>(
    text: &'a str,
    secrets: &SecretValues,
    ticket: Option<&str>,
) -> Result<Cow<'a, str>, UnavailablePreview> {
    match mask_text(text, secrets, ticket) {
        Ok(text) => Ok(text),
        Err(_) => {
            let masked = mask_text(text, secrets, None)?;
            let ticket_masked =
                crate::log_redact::shells_ticket_range(&masked, 0..masked.len(), ticket)
                    .map_err(|_| UnavailablePreview::context(TRUNCATED_PREVIEW_WITHHELD))?;
            if ticket_masked == masked {
                Ok(masked)
            } else {
                Ok(Cow::Owned(ticket_masked))
            }
        }
    }
}

pub(super) fn capture_prefixes(buffer: &BgBuffer) -> [u64; 2] {
    [StreamKind::Stdout, StreamKind::Stderr].map(|stream| {
        buffer
            .sample_for_display(stream)
            .map_or(0, |(_, _, removed)| removed)
    })
}

impl BgTaskRegistry {
    #[doc(hidden)]
    pub fn mask_session_notice_text(&self, session: &str, text: &str) -> String {
        self.with_chat_output_masks(session, SecretValues::default())
            .redact(text)
            .into_owned()
    }

    pub(super) fn with_chat_output_masks(
        &self,
        session: &str,
        values: SecretValues,
    ) -> SecretValues {
        #[cfg(unix)]
        return values.with_local_output_masks(self.inner.local_secret_masks.reply_masks(session));
        #[cfg(not(unix))]
        {
            let _ = session;
            values
        }
    }

    #[doc(hidden)]
    pub fn agent_pty_screen(
        &self,
        id: &str,
        session: &str,
        paths: Option<&TaskPaths>,
        screen: &mut aft_base::pty_render::ParsedScreen,
        rows: u16,
        cols: u16,
    ) -> String {
        let task = self.task_for_session(id, session);
        let metadata = task
            .as_ref()
            .and_then(|task| task.lock_state().ok().map(|state| state.metadata.clone()))
            .or_else(|| {
                let resolved = resolve_task_layout(&paths?.session_dir, id).ok()?;
                let metadata = read_task_at(&resolved).ok()?;
                (metadata.task_id == id
                    && metadata.session_id == session
                    && super::super::TaskIdentity::allows_current(
                        metadata.launching_identity.as_ref(),
                    ))
                .then_some(metadata)
            });
        let Some(metadata) = metadata else {
            return TRUNCATED_PREVIEW_WITHHELD.into();
        };
        match agent_secret_values(self, &metadata, task.as_deref()) {
            Ok(values) => {
                // A key's BEGIN line may be above the visible rows, or on an
                // earlier page of a full-screen program.
                screen.set_scrollback(1);
                let hides_earlier_rows = screen.scrollback() != 0 || screen.alternate_screen();
                screen.set_scrollback(0);
                aft_base::pty_render::render_projected_screen(screen, rows, cols, |text| {
                    match mask_text(text, &values, metadata.completion_ticket_digest.as_deref()) {
                        Ok(text) if hides_earlier_rows => mask_private_key_rest(&text).into_owned(),
                        Ok(text) => text.into_owned(),
                        Err(error) => error.reason.into(),
                    }
                })
            }
            Err(error) => error.reason.into(),
        }
    }

    /// Project the capture into a shell reply. The raw snapshot only supplies
    /// task facts: a slice of its preview may have cut a credential in half.
    pub(super) fn agent_snapshot_output(
        &self,
        task: &Arc<BgTask>,
        snapshot: &mut BgTaskSnapshot,
        preview_bytes: usize,
    ) {
        snapshot.output_preview.clear();
        if snapshot.info.mode != BgMode::Pipes {
            self.maybe_compress_snapshot(task, snapshot, false);
        } else if snapshot.info.status.is_terminal() {
            self.maybe_compress_snapshot(task, snapshot, true);
        } else if preview_bytes > 0 {
            let (preview, truncated) =
                self.agent_pipe_preview(&task.task_id, &task.session_id, None, true, preview_bytes);
            snapshot.output_preview = preview;
            snapshot.output_truncated = truncated;
        }
    }

    pub(super) fn agent_pipe_preview(
        &self,
        task_id: &str,
        session_id: &str,
        paths: Option<&TaskPaths>,
        live: bool,
        preview_bytes: usize,
    ) -> (String, bool) {
        match self.pipe_tail(task_id, session_id, paths, live, preview_bytes) {
            Ok((mut text, omitted)) if omitted > 0 => {
                let header = super::super::escape_output::header_len(text.as_bytes());
                text.insert_str(header, &format!("...<truncated {omitted} bytes>...\n"));
                (text, true)
            }
            Ok((text, _)) => (text, false),
            Err(error) => (error.reason.to_owned(), true),
        }
    }

    pub(super) fn cached_agent_terminal_preview(
        &self,
        task: &Arc<BgTask>,
        raw: &TerminalOutputCache,
    ) -> (String, bool) {
        let _render = super::terminal_preview::TerminalRender::acquire(task);
        let use_cache = super::recovery_hints::use_shared_recovery_preview();
        let (metadata, revision) = {
            let Ok(state) = task.lock_state() else {
                return (TRUNCATED_PREVIEW_WITHHELD.into(), true);
            };
            if let Some(output) = state.agent_terminal_preview.as_ref().filter(|_| use_cache) {
                return output.clone();
            }
            (state.metadata.clone(), state.terminal_output_revision)
        };
        let preview = self.terminal_preview_for_reply(&metadata, raw, Some(&task.paths));
        if let Ok(mut state) = task.lock_state() {
            if use_cache
                && state.terminal_output_revision == revision
                && state.terminal_output_cache.as_ref() == Some(raw)
            {
                state.terminal_output_cache_bytes = state
                    .terminal_output_cache_bytes
                    .saturating_add(crate::memory::usize_to_u64(preview.0.capacity()));
                state.agent_terminal_preview = Some(preview.clone());
            }
        }
        preview
    }
}
