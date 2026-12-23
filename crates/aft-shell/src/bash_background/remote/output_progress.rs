use super::*;
use crate::bash_background::buffer::running_disk_limit_bytes;
use std::io::{Seek, SeekFrom, Write};

/// File lengths can be ahead of the logical cursor after a failed checkpoint.
pub(super) struct WrittenOutput {
    pub(super) stdout: Option<u64>,
    pub(super) stderr: Option<u64>,
    pub(super) unknown: Option<u64>,
}

fn write_output_at(
    file: &mut fs::File,
    written: &mut Option<u64>,
    dirty: &mut bool,
    offset: u64,
    bytes: &[u8],
    mask: Option<&crate::local_secret::scrub::Sink>,
) -> io::Result<u64> {
    let old_len = match *written {
        Some(len) => len,
        None => file.metadata()?.len(),
    };
    if bytes.is_empty() && offset == old_len {
        return Ok(offset);
    }
    file.seek(SeekFrom::Start(offset))?;
    // A partial write or failed truncate leaves the length unknown. On replay,
    // inspect the file before deciding whether an old tail needs truncating.
    *written = None;
    *dirty = true;
    // A local-secret mask can hold back or replace bytes, so the file position
    // after the write, not the input length, is the stream's new length.
    let end = if let Some(mask) = mask {
        mask.write(file, bytes)?;
        file.stream_position()?
    } else {
        file.write_all(bytes)?;
        offset + bytes.len() as u64
    };
    if end < old_len {
        file.set_len(end)?;
    }
    *written = Some(end);
    Ok(end)
}

impl OutputProgress {
    pub(super) fn retains(self, bytes: u64, limit: u64) -> bool {
        bytes == 0
            || (self.output_limit_dropped_bytes == 0
                && self
                    .stdout_len
                    .saturating_add(self.stderr_len)
                    .saturating_add(self.unknown_len)
                    .saturating_add(bytes)
                    <= limit)
    }
}

impl TaskSink {
    /// Returns the stream's length after the write.
    fn write_known_output(&mut self, stdout: bool, bytes: &[u8]) -> io::Result<u64> {
        if stdout {
            write_output_at(
                &mut self.stdout,
                &mut self.written.stdout,
                &mut self.dirty.stdout,
                self.output_progress.stdout_len,
                bytes,
                self.stdout_mask.as_ref(),
            )
        } else {
            write_output_at(
                &mut self.stderr,
                &mut self.written.stderr,
                &mut self.dirty.stderr,
                self.output_progress.stderr_len,
                bytes,
                self.stderr_mask.as_ref(),
            )
        }
    }

    pub(super) fn write_single_output(
        &mut self,
        seq: u64,
        stream: OutputStream,
        bytes: &[u8],
    ) -> io::Result<()> {
        let stdout = stream == OutputStream::Stdout;
        let offset = if stdout {
            self.output_progress.stdout_len
        } else {
            self.output_progress.stderr_len
        };
        if self.drop_output_over_limit(seq, Some(&stream), offset, bytes.len() as u64)? {
            return Ok(());
        }
        let end = self.write_known_output(stdout, bytes)?;
        self.progress(seq, Some(stream), end)?;
        let _ = self.registry.inner.wake_tx.try_send(());
        Ok(())
    }

    pub(super) fn write_output_pass(&mut self, records: &[Output]) -> io::Result<usize> {
        let first = &records[0];
        if records.len() == 1 {
            self.write_single_output(first.seq, first.stream.clone(), &first.bytes.0)?;
            return Ok(1);
        }

        let limit = running_disk_limit_bytes(&self.task.paths.session_dir);
        let mut next = self.output_progress;
        let (mut stdout, mut stderr) = (None, None);
        let mut delivered = 0;
        for record in records {
            let bytes = &record.bytes.0;
            if !next.retains(bytes.len() as u64, limit) {
                // Publish the retained prefix before the next record saves the
                // output-limit marker and requests cancellation of the remote job.
                break;
            }
            let (buffer, len) = if record.stream == OutputStream::Stdout {
                (&mut stdout, &mut next.stdout_len)
            } else {
                (&mut stderr, &mut next.stderr_len)
            };
            buffer.get_or_insert_with(Vec::new).extend_from_slice(bytes);
            *len += bytes.len() as u64;
            next.last_seq = Some(record.seq);
            delivered += 1;
        }
        if delivered == 0 {
            self.write_single_output(first.seq, first.stream.clone(), &first.bytes.0)?;
            return Ok(1);
        }
        if let Some(stdout) = stdout {
            next.stdout_len = self.write_known_output(true, &stdout)?;
        }
        if let Some(stderr) = stderr {
            next.stderr_len = self.write_known_output(false, &stderr)?;
        }
        self.publish_output_progress(next, true)?;
        let _ = self.registry.inner.wake_tx.try_send(());
        Ok(delivered)
    }

    /// Returns the unknown stream's length after the write.
    pub(super) fn write_unknown_output(&mut self, offset: u64, bytes: &[u8]) -> io::Result<u64> {
        if self.unknown.is_none() {
            let layout = resolve_task_layout(&self.task.paths.session_dir, &self.task.task_id)?;
            let name = OsStr::new("remote-unknown-output");
            let file = match layout.dirs.io.open_new_file(name) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    self.written.unknown = None;
                    layout.dirs.io.open_file(name, true)?
                }
                Err(error) => return Err(error),
            };
            self.unknown = Some(file);
        }
        write_output_at(
            self.unknown.as_mut().unwrap(),
            &mut self.written.unknown,
            &mut self.dirty.unknown,
            offset,
            bytes,
            self.unknown_mask.as_ref(),
        )
    }

    pub(super) fn progress(
        &mut self,
        seq: u64,
        stream: Option<OutputStream>,
        len: u64,
    ) -> io::Result<()> {
        let mut next = self.output_progress;
        let renders_output = stream.is_some();
        match stream {
            Some(OutputStream::Stdout) => next.stdout_len = len,
            Some(OutputStream::Stderr) => next.stderr_len = len,
            None => next.unknown_len = len,
            Some(_) => unreachable!("unknown streams use unknown_output"),
        }
        next.last_seq = Some(seq);
        self.publish_output_progress(next, renders_output)
    }

    fn publish_output_progress(
        &mut self,
        next: OutputProgress,
        renders_output: bool,
    ) -> io::Result<()> {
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
        let previous = std::mem::replace(&mut self.output_progress, next);
        let result = if became_running {
            // Older runners omit Started. Their first output is still a
            // running transition, saved durably at once like Started is.
            let now = admission_now_ms(Some(&self.task.project_root));
            self.commit(|remote| {
                remote.output_received = true;
                remote.execution_observed_at_ms = Some(now);
            })
        } else if self.progress_elapsed() < PROGRESS_CHECKPOINT_INTERVAL {
            return Ok(());
        } else {
            self.checkpoint_progress()
        };
        if result.is_err() {
            // The consumer has not advanced past these records. Replay starts
            // at their original offsets even though the files have more bytes.
            self.output_progress = previous;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::persistence::{read_task, with_task_io_fault, TaskIoFault};
    use crate::exec_remote::wire_fixture::id;

    fn frame(seq: u64, stream: OutputStream, bytes: &[u8]) -> Vec<u8> {
        serde_json::to_vec(&StreamRecord::Output(Output::new(
            seq,
            stream,
            BytePayload(bytes.to_vec()),
        )))
        .unwrap()
    }

    fn running_sink(
        registry: &BgTaskRegistry,
        task: Arc<BgTask>,
    ) -> (exec::StreamConsumer, TaskSink) {
        let mut sink = TaskSink::new(registry, task.clone()).unwrap();
        sink.started(&Started::new(0, 123, 1)).unwrap();
        let point = task
            .state
            .lock()
            .unwrap()
            .metadata
            .remote
            .as_ref()
            .unwrap()
            .point()
            .unwrap();
        (exec::StreamConsumer::resume(point), sink)
    }

    #[test]
    fn failed_output_pass_checkpoint_replays_both_streams_from_the_same_offsets() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) = fixture::persist_accepted_with_snapshot(
            dir.path(),
            dir.path().join("unused"),
            "printf remote",
        );
        let (mut consumer, mut sink) = running_sink(&registry, registry.task(&task_id).unwrap());
        consumer
            .consume_bytes(&frame(1, OutputStream::Stdout, b"prefix"), &mut sink)
            .unwrap();
        sink.checkpoint_progress().unwrap();
        sink.last_progress_persist = Instant::now() - PROGRESS_CHECKPOINT_INTERVAL;
        let mut ready = [
            frame(3, OutputStream::Stderr, b"old stderr"),
            frame(4, OutputStream::Stdout, b" stdout tail"),
        ]
        .into_iter();
        let result = with_task_io_fault(TaskIoFault::RunningEnospc, || {
            consumer.consume_frame_pass(
                frame(2, OutputStream::Stdout, b" old"),
                || ready.next(),
                &mut None,
                &mut sink,
            )
        });
        assert!(result.is_err());
        assert_eq!(consumer.resume_point().unwrap().last_seq, Some(1));
        assert_eq!(
            read_task(&paths.json).unwrap().remote.unwrap().last_seq,
            Some(1)
        );
        assert_eq!(fs::read(&paths.stdout).unwrap(), b"prefix old stdout tail");
        assert_eq!(fs::read(&paths.stderr).unwrap(), b"old stderr");

        let mut ready = [
            frame(3, OutputStream::Stderr, b"!"),
            frame(4, OutputStream::Stdout, b"B"),
        ]
        .into_iter();
        consumer
            .consume_frame_pass(
                frame(2, OutputStream::Stdout, b"A"),
                || ready.next(),
                &mut None,
                &mut sink,
            )
            .unwrap();
        assert_eq!(fs::read(&paths.stdout).unwrap(), b"prefixAB");
        assert_eq!(fs::read(&paths.stderr).unwrap(), b"!");
        let saved = read_task(&paths.json).unwrap().remote.unwrap();
        assert_eq!(
            (saved.last_seq, saved.stdout_len, saved.stderr_len),
            (Some(4), 8, 1)
        );
    }

    #[test]
    fn output_pass_keeps_whole_records_and_stops_at_the_first_overflow() {
        use crate::bash_background::buffer::limit_for_test;

        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) = fixture::persist_accepted_with_snapshot(
            dir.path(),
            dir.path().join("unused"),
            "printf remote",
        );
        let task = registry.task(&task_id).unwrap();
        let _limit = limit_for_test(task.paths.session_dir.clone(), 4);
        let (mut consumer, mut sink) = running_sink(&registry, task);
        let mut ready = [
            frame(2, OutputStream::Stderr, b"b"),
            frame(3, OutputStream::Stdout, b"big"),
            frame(4, OutputStream::Stderr, b"c"),
        ]
        .into_iter();
        consumer
            .consume_frame_pass(
                frame(1, OutputStream::Stdout, b"a"),
                || ready.next(),
                &mut None,
                &mut sink,
            )
            .unwrap();
        let saved = read_task(&paths.json).unwrap().remote.unwrap();
        assert!(saved.cancel_requested);
        assert_eq!(
            (saved.last_seq, saved.stdout_len, saved.stderr_len),
            (Some(3), 1, 1)
        );
        assert_eq!(saved.output_limit_dropped_bytes, 3);
        assert_eq!(sink.output_progress.output_limit_dropped_bytes, 4);
        assert_eq!(consumer.resume_point().unwrap().last_seq, Some(4));
        assert_eq!(fs::read(&paths.stdout).unwrap(), b"a");
        assert_eq!(fs::read(&paths.stderr).unwrap(), b"b");
    }

    #[test]
    fn output_pass_delivers_the_ready_prefix_before_terminal_proof() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) = fixture::persist_accepted_with_snapshot(
            dir.path(),
            dir.path().join("unused"),
            "printf remote",
        );
        let (mut consumer, mut sink) = running_sink(&registry, registry.task(&task_id).unwrap());
        let terminal = TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 1, 1, 0);
        let mut ready = [
            frame(2, OutputStream::Stderr, b"b"),
            serde_json::to_vec(&StreamRecord::Terminal(terminal)).unwrap(),
        ]
        .into_iter();
        let mut lookahead = None;
        consumer
            .consume_frame_pass(
                frame(1, OutputStream::Stdout, b"a"),
                || ready.next(),
                &mut lookahead,
                &mut sink,
            )
            .unwrap();
        assert!(consumer.finish().is_err());
        assert_eq!(consumer.resume_point().unwrap().last_seq, Some(2));
        assert_eq!(fs::read(&paths.stdout).unwrap(), b"a");
        assert_eq!(fs::read(&paths.stderr).unwrap(), b"b");
        consumer
            .consume_bytes(&lookahead.unwrap(), &mut sink)
            .unwrap();
        assert!(consumer.finish().is_ok());
        let saved = read_task(&paths.json).unwrap().remote.unwrap();
        assert_eq!(
            (saved.last_seq, saved.stdout_len, saved.stderr_len),
            (Some(2), 1, 1)
        );
    }
}
