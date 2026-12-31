use cortexkit_role_tool_display::{NoticeBody, MAX_NOTICE_RECORD_BYTES};
use serde_json::json;

use super::{bounded_prefix, pull, PullRecord, WRITER_CAPABILITY};
use crate::{bash_background::BgTaskRegistry, log_redact};

#[derive(Clone, Copy)]
pub(in crate::subc) enum MessageKind {
    Hint,
    Warning,
}

impl MessageKind {
    pub(super) const ALL: [Self; 2] = [Self::Hint, Self::Warning];

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Hint => "hint",
            Self::Warning => "warning",
        }
    }

    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Hint => "Hint about tools",
            Self::Warning => "Warning about tools",
        }
    }
}

const ELLIPSIS: &str = "…";
// The row uses the same one-line layout as the bash notices. Bound the text
// sent to that layout as well, so it leaves room for the full page text.
const ROW_BYTES: usize = 300;

fn first_sentence(text: &str) -> &str {
    let line = text.trim_start().lines().next().unwrap_or_default();
    let end = line
        .char_indices()
        .find_map(|(offset, ch)| {
            let end = offset + ch.len_utf8();
            match ch {
                '。' | '！' | '？' => Some(end),
                '.' | '!' | '?' if line[end..].starts_with(char::is_whitespace) => Some(end),
                _ => None,
            }
        })
        .unwrap_or(line.len());
    line[..end].trim_end()
}

pub(super) fn message_body(kind: MessageKind, text: &str) -> Option<NoticeBody> {
    let sentence = first_sentence(text);
    let summary = if sentence.len() <= ROW_BYTES {
        sentence.to_owned()
    } else {
        format!(
            "{}{ELLIPSIS}",
            bounded_prefix(sentence, ROW_BYTES - ELLIPSIS.len())
        )
    };
    let body = |text: &str, cut| {
        NoticeBody::new(
            format!("{}:1", kind.name()),
            None,
            super::super::records::object(
                json!({"summary": summary, "text": text, "output_cut": cut}),
            ),
        )
    };
    let fits = |body: &NoticeBody| {
        body.check()
            .is_ok_and(|bytes| bytes.len() <= MAX_NOTICE_RECORD_BYTES)
    };
    if text.len() <= MAX_NOTICE_RECORD_BYTES {
        let full = body(text, false);
        if fits(&full) {
            return Some(full);
        }
    }
    // The limit is on serialized bytes, not source bytes: quotes, newlines
    // and control characters can take more space than their input lengths.
    let mut low = 0;
    let mut high = text.len().min(MAX_NOTICE_RECORD_BYTES);
    let cut = |cap| body(&format!("{}{ELLIPSIS}", bounded_prefix(text, cap)), true);
    if !fits(&cut(low)) {
        return None;
    }
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if fits(&cut(mid)) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    Some(cut(low))
}

pub(in crate::subc) fn for_message(
    kind: MessageKind,
    registry: Option<&BgTaskRegistry>,
    runner: &str,
    session: &str,
    send_id: &str,
    text: &str,
) -> Option<PullRecord> {
    WRITER_CAPABILITY?;
    let masked = match registry {
        Some(registry) => registry.mask_session_notice_text(session, text),
        None => log_redact::SecretValues::default()
            .redact(text)
            .into_owned(),
    };
    pull(runner, session, send_id, message_body(kind, &masked)?)
}
