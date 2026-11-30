use super::*;

pub(super) struct RustCheckBegin {
    pub(super) ordinal: u64,
    pub(super) receive_order: Option<u64>,
}

#[derive(Default)]
pub(super) struct RustCheckInputFence {
    dispatch_order: Option<u64>,
    begins_read: u64,
}

/// Notifications that can change what rust-analyzer's next check reads, or
/// restart a check that is running. In rust-analyzer 1.100, `didSave` (with
/// check on save) and `runFlycheck` restart flycheck: rust-analyzer cancels the
/// running `cargo check`, which sends the same unlabelled `$/progress` END as
/// a finished one, then sends BEGIN only if the replacement starts. A document
/// change does not restart a check, but AFT sends one when it has changed the
/// file, so a check already running read the older text.
///
/// `workspace/didChangeWatchedFiles` is left out. A watched change to a Rust
/// source makes AFT owe a save ([`LspClient::owe_rust_save`]), which keeps the
/// check owed until a run begins after that save is sent, and marking every
/// watched notification would also catch build outputs a check writes itself.
pub(super) fn is_rust_check_input(method: &str) -> bool {
    matches!(
        method,
        "textDocument/didChange" | "textDocument/didSave" | "rust-analyzer/runFlycheck"
    )
}

impl LspClient {
    /// Compare the writer's dispatch order with the reader's BEGIN order. A
    /// fast BEGIN can arrive before the sender handles the acknowledgement.
    /// A BEGIN emitted before rust-analyzer received the input but read after
    /// dispatch can also pass this fence; the 300 ms post-reply settle gives a
    /// quick replacement run time to announce itself. When either order is
    /// unavailable, conservatively exclude all BEGINs already read.
    pub(super) fn note_rust_check_input(&mut self, dispatch_order: Option<u64>) {
        if matches!(&self.kind, ServerKind::Rust) {
            self.rust_check_input_fence = RustCheckInputFence {
                dispatch_order,
                begins_read: self.rust_check_begins_read.load(Ordering::SeqCst),
            };
        }
    }

    /// Whether the END of the run that began with ordinal `begin` can make
    /// rust-analyzer's compiler results current. rust-analyzer cannot tell
    /// AFT whether an END finished or cancelled its run, so this uses AFT's own
    /// evidence: a run that began before AFT's latest check input may have
    /// been cancelled by it, and even if it finished it read the files from
    /// before it. An END whose message names a cancel or failure does not
    /// certify either.
    pub(super) fn rust_check_end_certifies(
        &self,
        begin: &RustCheckBegin,
        end_message: Option<&str>,
    ) -> bool {
        let unsuccessful = end_message.is_some_and(|message| {
            let message = message.to_lowercase();
            message.contains("cancel") || message.contains("fail")
        });
        let fence = &self.rust_check_input_fence;
        !unsuccessful
            && match fence.dispatch_order.zip(begin.receive_order) {
                Some((sent, received)) => received > sent,
                None => begin.ordinal > fence.begins_read,
            }
    }

    /// After an END that cannot certify the current inputs, keep a check owed
    /// until a later run begins and ends, and drop any evidence of the earlier
    /// run: its fingerprint capture, its barrier and its settle time.
    pub(super) fn owe_rust_check_after_uncertified_end(&mut self) {
        #[cfg(feature = "test-hooks")]
        super::super::completed_rust_check::trace::record(
            &self.root,
            format_args!("check end does not certify the latest inputs"),
        );
        if let Some(cache) = self.completed_rust_check.as_mut() {
            cache.abort();
        }
        self.discard_rust_check_barrier();
        self.rust_flycheck_finished_at = None;
        // A save that no run has begun after is already owed. Otherwise owe
        // a workspace check: a later BEGIN clears it, and if none comes the
        // state turns unreported and a caller asks for one with runFlycheck.
        if self.rust_save.is_none() {
            self.rust_workspace_check_owed_since = Some(Instant::now());
        }
    }
}
