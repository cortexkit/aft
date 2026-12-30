use serde_json::Value;
use std::any::Any;
use std::fmt;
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
#[derive(Clone, Default)]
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
    /// In-process continuation of a held response, separate from its notices.
    pub internal_plan: InternalPlan,
}

/// A checked continuation for the local daemon. Its payload is not response data.
#[derive(Clone, Default)]
pub struct InternalPlan(Option<Arc<dyn Any + Send + Sync>>);

impl InternalPlan {
    pub fn new<T: Any + Send + Sync>(plan: T) -> Self {
        Self(Some(Arc::new(plan)))
    }

    pub fn get<T: Any + Send + Sync>(&self) -> Option<&T> {
        self.0.as_ref()?.downcast_ref()
    }
}

impl fmt::Debug for PendingNotices {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PendingNotices")
            .field("route", &self.route)
            .field("reply_availability", &self.reply_availability)
            .field("items", &self.items)
            .field("cancelled_calls", &self.cancelled_calls)
            .field("launch_failure", &self.launch_failure)
            .field("terminal_watch", &self.terminal_watch)
            .field("settings_protection", &self.settings_protection)
            .field("side_copy_callgraph", &self.side_copy_callgraph)
            .field("read_from_disk", &self.read_from_disk)
            .field("search_gaps_unrelated", &self.search_gaps_unrelated)
            .field("harness_display", &self.harness_display)
            .field("masked_shell_command", &self.masked_shell_command)
            .finish()
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_plan_is_neither_a_wire_nor_debug_field() {
        let mut response = crate::protocol::Response::success("id", serde_json::json!({}));
        response.notices.internal_plan = InternalPlan::new("private plan");
        assert_eq!(
            response.notices.internal_plan.get::<&str>(),
            Some(&"private plan")
        );
        assert!(!format!("{response:?}").contains("internal_plan"));
        assert!(!format!("{response:?}").contains("private plan"));
        let wire = serde_json::to_value(response).unwrap();
        assert_eq!(wire, serde_json::json!({"id":"id", "success":true}));
    }
}
