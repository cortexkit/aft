use serde_json::Value;
use std::sync::Arc;

/// Runner delivery supplied by the host; lower response types retain only its handle.
pub trait NoticeSink: std::fmt::Debug + Send + Sync {
    fn send(&self, notice: &Notice);
}

/// Acknowledges written task notices without coupling base responses to the task registry.
pub trait NoticeAcknowledgment: std::fmt::Debug + Send + Sync {
    fn commit_written_text(&self, text: &str);
    fn commit_written_frame(&self, body: &[u8]) -> Option<tokio::task::JoinHandle<()>>;
}

/// Queued decisions. An absent route uses standalone output delivery.
#[derive(Debug, Clone, Default)]
pub struct PendingNotices {
    pub route: Option<Arc<dyn NoticeSink>>,
    /// Reply metadata needed if transport sizing adds a saved-output hint later.
    pub reply_availability: Option<crate::tool_gate::ReplyToolAvailability>,
    pub items: Vec<Notice>,
    pub cancelled_calls: Option<Arc<dyn NoticeAcknowledgment>>,
    /// Settles a launch failure only when the reply that carries it is written.
    pub launch_failure: Option<Arc<dyn NoticeAcknowledgment>>,
    /// Keeps a task's completion notice pending until its watch reply is finalized or dropped.
    pub terminal_watch: Option<Arc<dyn std::fmt::Debug + Send + Sync>>,
    /// Settings protection was known to be on when the command changed settings.
    pub settings_protection: bool,
    /// The graph describes another checkout, not the session's watched root.
    pub side_copy_callgraph: bool,
    /// Every searched file was read from disk for this answer, so changes that
    /// an index hasn't taken in yet can't be missing from it.
    pub read_from_disk: bool,
    /// A search is incomplete only because of files in languages that neither
    /// the request nor a hit concerns, so its text doesn't call it partial.
    pub search_gaps_unrelated: bool,
    /// Optional drawing data for the service writer, not a native reply field.
    pub harness_display: Option<Box<Value>>,
    /// Masked command spelling for display; the native status record carries raw input.
    pub masked_shell_command: Option<Box<str>>,
}

impl PendingNotices {
    #[doc(hidden)]
    pub fn acknowledge_written_text(&self, text: &str) {
        if let Some(receipt) = &self.cancelled_calls {
            receipt.commit_written_text(text);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Notice {
    pub text: String,
    pub template: Option<(&'static str, Value)>,
    pub target: Target,
}

#[derive(Debug, Clone, Copy)]
pub enum Target {
    RewriteFooter,
    BashOutput,
    Text,
}

impl Notice {
    pub fn template(id: &'static str, slots: Value, text: String, target: Target) -> Self {
        Self {
            text,
            template: Some((id, slots)),
            target,
        }
    }

    pub fn diagnostic(text: String) -> Self {
        Self {
            text,
            template: None,
            target: Target::Text,
        }
    }
}
