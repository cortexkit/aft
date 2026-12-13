use super::*;

impl TaskSink {
    pub(super) fn progress(
        &mut self,
        seq: u64,
        stream: Option<OutputStream>,
        len: u64,
    ) -> io::Result<()> {
        let previous = self.output_progress;
        let renders_output = stream.is_some();
        match stream {
            Some(OutputStream::Stdout) => self.output_progress.stdout_len = len,
            Some(OutputStream::Stderr) => self.output_progress.stderr_len = len,
            None => self.output_progress.unknown_len = len,
            Some(_) => unreachable!("unknown streams use unknown_output"),
        }
        self.output_progress.last_seq = Some(seq);
        let became_running = {
            let mut state = self
                .task
                .state
                .lock()
                .map_err(|_| io::Error::other("task lock poisoned"))?;
            // The output file has been updated, even though the next durable
            // cursor checkpoint might still be pending.
            if renders_output && terminal_proof::awaiting_proof(&state.metadata) {
                state.invalidate_terminal_preview();
            }
            let remote = state.metadata.remote.as_mut().unwrap();
            let was_running = remote.started.is_some() || remote.output_received;
            if was_running {
                remote.output_received |= renders_output;
            }
            !was_running && renders_output
        };
        let result = if became_running {
            // Older runners omit Started. Their first output is still a
            // running transition, saved durably at once like Started is.
            self.commit(|remote| {
                remote.output_received = true;
                remote.execution_observed_at_ms = Some(unix_millis());
            })
        } else if self.progress_elapsed() < PROGRESS_CHECKPOINT_INTERVAL {
            return Ok(());
        } else {
            self.checkpoint_progress()
        };
        if result.is_err() {
            // The stream consumer has not advanced past this record and will
            // deliver it again, so its bytes are written again at the same offset.
            self.output_progress = previous;
        }
        result
    }
}
