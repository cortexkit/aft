use super::*;

impl BgTaskRegistry {
    /// Records the display identity of the task that an original `bash` reply
    /// started. A later `bash_status` or `bash_watch` does not own that display.
    pub fn capture_display_reply(&self, response: &serde_json::Value) {
        let Some(task_id) = response.get("task_id").and_then(serde_json::Value::as_str) else {
            return;
        };
        self.capture_display_reply_for_task(
            task_id,
            response.get("status").and_then(serde_json::Value::as_str),
        );
    }

    /// Capture against the status in the selected reply, even if the task has
    /// already advanced to a terminal state while the reply was being sent.
    pub fn capture_display_reply_for_task(&self, task_id: &str, status: Option<&str>) {
        use crate::bash_background::frames;

        if !frames::enabled() {
            return;
        }
        let Some(task) = self.task(task_id) else {
            return;
        };
        let deferred = !Self::response_status_is_terminal(status);
        // A foreground poll may capture an exit before the caller is told
        // that the task is running in the background. When the selected reply
        // hands back a task ID, record both the launch and its later completion.
        let already_captured = |display: &frames::TaskDisplay| {
            display.reply_produced && (display.deferred || !deferred)
        };
        let (mut metadata, buffer) = {
            let Ok(state) = task.lock_state() else {
                return;
            };
            if state.metadata.display.as_ref().is_none_or(already_captured) {
                return;
            }
            (state.metadata.clone(), state.buffer.clone())
        };
        let mut bodies = self.display_bodies(&task, &metadata, &buffer);
        if deferred {
            // A handoff can be captured after the process has already exited.
            bodies.facts["taskId"] = serde_json::json!(task_id);
        }
        let Some(display) = metadata.display.as_mut() else {
            return;
        };
        frames::bash_reply(display, bodies, deferred);
        let (handoff, terminal) = {
            let mut db = DeferredDbWrites::new(self, &task);
            let Ok(mut state) = task.lock_state() else {
                return;
            };
            if let Some(current) = state.metadata.display.as_mut() {
                if !already_captured(current) {
                    // A terminal worker may already have claimed completion;
                    // copying reply facts must never reset its durable marker.
                    current.reply_produced = display.reply_produced;
                    current.deferred = display.deferred;
                    current.held_ms = display.held_ms;
                }
            }
            let persisted = self
                .persist_task_locked(&task, &state.metadata, &mut db)
                .is_ok();
            let terminal = state
                .metadata
                .is_terminal()
                .then(|| (state.metadata.clone(), state.buffer.clone()));
            let handoff = persisted.then(|| state.metadata.display.clone()).flatten();
            (handoff, terminal)
        };
        if let Some((metadata, buffer)) = terminal {
            self.capture_display_terminal(&task, &metadata, &buffer);
        }
        if let Some(display) = handoff.filter(|display| display.reply_produced && display.deferred)
        {
            frames::bash_reply_persisted(&display);
        }
    }

    pub(super) fn display_bodies(
        &self,
        task: &Arc<BgTask>,
        metadata: &PersistedTask,
        buffer: &BgBuffer,
    ) -> crate::bash_background::frames::BashBodies {
        use crate::bash_background::buffer::StreamKind;
        use crate::bash_background::frames::bash_bodies;
        let bytes = metadata
            .remote
            .as_ref()
            .filter(|_| !metadata.local_fallback_started)
            .map(|remote| {
                remote
                    .stdout_len
                    .saturating_add(remote.stderr_len)
                    .saturating_add(remote.unknown_len)
            })
            .unwrap_or_else(|| {
                let stdout = buffer.stream_len(StreamKind::Stdout);
                if metadata.mode == BgMode::Pty {
                    stdout
                } else {
                    stdout.saturating_add(buffer.stream_len(StreamKind::Stderr))
                }
            });
        let mut bodies =
            match completion_preview::capture_reads::masked_display_streams(task, metadata, buffer)
            {
                Some(read) => {
                    let mut bodies = bash_bodies(
                        metadata,
                        Some(bytes),
                        Some((read.stdout.start, read.stderr.start)),
                    );
                    bodies.tail = read.tail;
                    let omitted_bytes = read.stdout.omitted_bytes + read.stderr.omitted_bytes;
                    if omitted_bytes > 0 {
                        use serde_json::json;
                        let omitted_lines = read.stdout.omitted_lines + read.stderr.omitted_lines;
                        bodies.detail["truncated"] = json!(true);
                        bodies.detail["omittedBytes"] = json!(omitted_bytes);
                        bodies.detail["omittedLines"] = json!(omitted_lines);
                        let mut add_end = |member, unavailable, end, count| {
                            if let Some(end) = end {
                                bodies.detail[member] = json!(end);
                            } else if count > 0 {
                                bodies.detail[unavailable] = json!("not_retained");
                            }
                        };
                        let (start, end, unavailable) = if metadata.mode == BgMode::Pty {
                            ("pty", "ptyEnd", "ptyEndUnavailable")
                        } else {
                            ("stdout", "stdoutEnd", "stdoutEndUnavailable")
                        };
                        add_end(end, unavailable, read.stdout.end, read.stdout.omitted_bytes);
                        add_end(
                            "stderrEnd",
                            "stderrEndUnavailable",
                            read.stderr.end,
                            read.stderr.omitted_bytes,
                        );
                        let detail = bodies.detail.as_object_mut().unwrap();
                        if read.stdout.start_unavailable {
                            detail.remove(start);
                        }
                        if read.stderr.start_unavailable {
                            detail.remove("stderr");
                        }
                    }
                    bodies
                }
                None => bash_bodies(metadata, Some(bytes), None),
            };
        if let Some(refusal) = (!metadata.local_fallback_started)
            .then(|| remote::remote_refusal(metadata))
            .flatten()
        {
            bodies.facts["reason"] = serde_json::json!(refusal.code);
            bodies.facts.as_object_mut().unwrap().remove("endReason");
            bodies.facts.as_object_mut().unwrap().remove("exitCode");
        }
        bodies
    }

    pub(super) fn capture_display_terminal(
        &self,
        task: &Arc<BgTask>,
        metadata: &PersistedTask,
        buffer: &BgBuffer,
    ) {
        if metadata
            .display
            .as_ref()
            .is_none_or(|display| display.attempted)
        {
            return;
        }
        let bodies = self.display_bodies(task, metadata, buffer);
        // The handler can release its reply while the terminal snapshot is
        // being built. Claim from live task metadata, not that older snapshot.
        let display = {
            let mut db = DeferredDbWrites::new(self, task);
            let Ok(mut state) = task.lock_state() else {
                return;
            };
            let Some(display) = state
                .metadata
                .display
                .as_ref()
                .filter(|display| !display.attempted)
                .cloned()
            else {
                return;
            };
            if display.reply_produced && display.deferred {
                state.metadata.display.as_mut().unwrap().attempted = true;
                if self
                    .persist_task_locked(task, &state.metadata, &mut db)
                    .is_err()
                {
                    return;
                }
                // The whole task was written, with what the finish collected.
                task.terminal_persist_dirty.store(false, Ordering::SeqCst);
            }
            display
        };
        #[cfg(test)]
        super::display_finish::tests::observe_display(&metadata.task_id, &bodies);
        crate::bash_background::frames::bash_terminal(
            &display,
            bodies,
            &metadata.task_id,
            metadata.duration_ms,
        );
    }
}
