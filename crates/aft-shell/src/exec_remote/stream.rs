use super::*;
use std::{collections::BTreeMap, io};
use types::{
    Accepted, AttachRequest, Output, OutputStream, ReturnChunk, ReturnManifest, RunRequest,
    Started, StreamRecord, Uuid,
};

/// Durable resume cursor. `last_seq` is the last contiguous record committed
/// by the sink, not the largest sequence observed on the connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumePoint {
    pub job_id: Uuid,
    pub last_seq: Option<u64>,
    pub gap_recovery: Option<GapRecovery>,
    /// The seq of the last output (or start) record committed. An expired
    /// replay's missing seqs are counted from it.
    pub last_output_seq: Option<u64>,
}

/// An executor terminal received while output has a gap. Persist its outcome,
/// buffered later records and retries without contiguous cursor progress. Keep
/// it separate from a committed terminal until output is drained, recovering
/// missing records for up to three attaches before declaring only output lost.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GapRecovery {
    pub from_seq: u64,
    pub reattaches: u8,
    pub terminal: TerminalRecord,
    pending: BTreeMap<u64, Pending>,
}

#[cfg(unix)]
impl GapRecovery {
    pub(crate) fn observed_execution(&self) -> bool {
        self.pending.values().any(Pending::indicates_execution)
    }
}

// The original terminal starts recovery; three attaches without cursor progress
// are enough to establish missing output without discarding a transient gap.
const MAX_GAP_REATTACHES: u8 = 3;

// Independent of the file-return allowance: a missing sequence must not keep
// an entire large return in memory while later chunks wait for replay.
pub(super) const MAX_PENDING_BYTES: usize = 8 * 1024 * 1024;

// Bound both tiny-record work before the worker can cancel and the bytes buffered
// across a burst. Oversized records still take the ordinary single-record path.
const MAX_OUTPUT_PASS_RECORDS: usize = 128;
const MAX_OUTPUT_PASS_BYTES: usize = 256 * 1024;

#[cfg(test)]
thread_local! {
    /// Pending records visited by full re-sums of the buffered byte total.
    static PENDING_RECOUNT_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn reset_pending_recount_visits() {
    PENDING_RECOUNT_VISITS.with(|visits| visits.set(0));
}

#[cfg(test)]
pub(super) fn pending_recount_visits() -> usize {
    PENDING_RECOUNT_VISITS.with(std::cell::Cell::get)
}

impl ResumePoint {
    pub fn attach_request(&self) -> Result<AttachRequest, super::Error> {
        let from_seq = match self.last_seq {
            None => 0,
            Some(seq) => seq
                .checked_add(1)
                .ok_or_else(|| Error::Protocol("sequence exhausted".into()))?,
        };
        Ok(AttachRequest::new(self.job_id, from_seq))
    }
}

/// Raw byte sink; task files can implement this without decoding output text.
/// Persist submission identity and acceptance before returning. Output checkpoints
/// must commit byte lengths and sequence together so restart can discard an
/// uncheckpointed tail and replay it from ResumePoint. Terminal proof must be
/// durable before success.
pub trait OutputSink {
    /// Save the effective return request before receiving files, and before a
    /// safe cap-refusal resubmit. False withholds a retry already used earlier.
    fn return_request(&mut self, _request: &RunRequest, _retry: bool) -> io::Result<bool> {
        Ok(true)
    }
    /// Save the runner's pre-acceptance job id for cancellation and recovery.
    /// It does not prove input capture or advance an output cursor.
    fn submission_job(&mut self, _job_id: Uuid) -> io::Result<()> {
        Ok(())
    }
    /// When the producer finished copying the job's inputs, in Unix
    /// milliseconds. Display only; it can arrive on any progress record.
    fn inputs_captured(&mut self, _at_ms: u64) {}
    /// Display-only pre-acceptance status, with no durable cursor or timer effect.
    fn admission_progress(&mut self, _progress: &types::Progress) {}
    /// Display-only status of an accepted job, before or after its command
    /// starts. It advances no cursor and proves nothing about execution.
    fn accepted_progress(&mut self, _progress: &types::Progress) {}
    fn accepted(&mut self, accepted: &Accepted) -> io::Result<()>;
    /// A start or nonempty output was seen, even if a gap delays its delivery.
    fn observed_execution(&mut self) {}
    fn started(&mut self, started: &Started) -> io::Result<()> {
        self.unknown_output(started.seq, &[])
    }
    fn output(&mut self, seq: u64, stream: OutputStream, bytes: &[u8]) -> io::Result<()>;
    /// Deliver a nonempty run of contiguous stdout/stderr records. Return the
    /// number of records delivered, or an error without advancing over any of
    /// them. A sink can stop at an output limit and deliver the rest separately.
    fn output_pass(&mut self, records: &[Output]) -> io::Result<usize> {
        let first = &records[0];
        self.output(first.seq, first.stream.clone(), &first.bytes.0)?;
        Ok(1)
    }
    fn truncated(&mut self, before_seq: u64) -> io::Result<()>;
    /// Commit terminal proof and the retry count before dropping a gapped stream.
    fn gap_recovery(&mut self, _recovery: &GapRecovery) -> io::Result<()> {
        Ok(())
    }
    /// Output absent after repeated recovery is lost, even when the executor
    /// did not advertise a retained-history truncation cursor.
    fn undelivered(&mut self, before_seq: u64) -> io::Result<()> {
        self.truncated(before_seq)
    }
    /// Returned-file records in this range could not be recovered. Discard the
    /// entire return rather than placing files from an incomplete stream.
    fn return_gap(&mut self, _from_seq: u64, _before_seq: u64) -> io::Result<()> {
        Ok(())
    }
    /// A future stream record or output descriptor is not attributed to stdout
    /// or stderr. Checkpoint its sequence and raw bytes together, without
    /// attributing an unknown descriptor's bytes to either known stream.
    fn unknown_output(&mut self, seq: u64, bytes: &[u8]) -> io::Result<()>;
    /// One piece of a file the request asked the runner to copy back. A sink
    /// that does not place returned files only advances its cursor.
    fn return_chunk(&mut self, chunk: &ReturnChunk) -> io::Result<()> {
        self.unknown_output(chunk.seq, &[])
    }
    /// The runner's per-path outcome for the requested files, sent once just
    /// before the terminal record.
    /// `expired_replay` is the seq of the last output record before the
    /// manifest, given when the manifest is a replay after the runner stopped
    /// keeping the job's files (it names an `expired` entry).
    fn return_manifest(
        &mut self,
        manifest: &ReturnManifest,
        _expired_replay: Option<u64>,
    ) -> io::Result<()> {
        self.unknown_output(manifest.seq, &[])
    }
    /// Report missing seqs whose relationship to expired returned files could
    /// not be established, without claiming that only output was missing.
    fn expired_gap_unverified(&mut self, before_seq: u64) -> io::Result<()> {
        self.undelivered(before_seq)
    }
    fn terminal(&mut self, record: &TerminalRecord, verdict: &Verdict) -> io::Result<()>;
}

#[derive(Default)]
pub struct StreamConsumer {
    #[cfg(unix)]
    pub(super) capture: Option<crate::bash_background::registry::runon_capture::Copy>,
    submission_job_id: Option<Uuid>,
    /// Read from the frame being consumed, until its record is handled.
    inputs_captured_at_ms: Option<u64>,
    run_cursor: Option<u64>,
    point: Option<ResumePoint>,
    accepted: bool,
    pending: BTreeMap<u64, Pending>,
    pending_bytes: usize,
    terminal: Option<Verdict>,
    recovering_gap: bool,
    logged_gap: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
enum Pending {
    Output(Output),
    Started(Started),
    ReturnChunk(ReturnChunk),
    ReturnManifest(ReturnManifest),
    // A payload evicted at the byte cap, not a committed record. Replay must
    // replace it before the contiguous cursor can advance over it.
    DroppedReturnChunk([u8; 32]),
    Unknown,
}

impl Pending {
    fn indicates_execution(&self) -> bool {
        match self {
            Self::Started(_) => true,
            Self::Output(output) => !output.bytes.0.is_empty(),
            _ => false,
        }
    }

    fn buffer_bytes(&self) -> usize {
        // Charge map/enum overhead too, so zero-byte records cannot bypass the
        // budget. Metadata is charged conservatively without building JSON.
        let payload = match self {
            Self::Output(output) => output
                .bytes
                .0
                .capacity()
                .saturating_add(json_bytes(&output.stream)),
            Self::ReturnChunk(chunk) => chunk.data().len(),
            Self::Started(started) => json_bytes(started).saturating_mul(8),
            Self::ReturnManifest(manifest) => json_bytes(manifest).saturating_mul(8),
            Self::Unknown | Self::DroppedReturnChunk(_) => 0,
        };
        payload.saturating_add(std::mem::size_of::<Self>() + 128)
    }
}

fn chunk_fingerprint(chunk: &ReturnChunk) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::new()
        .chain_update(chunk.path_index.to_le_bytes())
        .chain_update(chunk.offset.to_le_bytes())
        .chain_update(chunk.data())
        .finalize()
        .into()
}

fn json_bytes(value: &impl serde::Serialize) -> usize {
    struct Counter(usize);
    impl io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    if serde_json::to_writer(&mut counter, value).is_err() {
        return usize::MAX;
    }
    counter.0
}

/// The time a progress frame gives for its job's finished input copy. Read from
/// the frame because the pinned types crate drops the field when it decodes. Its
/// 0.2.26 release has `Progress::inputs_captured_at_ms`, which replaces this.
fn inputs_captured_at_ms(frame: &serde_json::Value) -> Option<u64> {
    (frame.get("type")? == "progress")
        .then(|| frame.get("inputs_captured_at_ms")?.as_u64())
        .flatten()
}

impl StreamConsumer {
    pub fn new() -> Self {
        Self::default()
    }
    pub(crate) fn keyed_run(run_cursor: Option<u64>) -> Self {
        Self {
            run_cursor,
            ..Self::default()
        }
    }
    /// Let a stream that a test feeds by hand track which local commands ran
    /// while the job's files were being copied.
    #[cfg(all(test, unix))]
    pub(crate) fn observe_copy_for_test(
        &mut self,
        copy: crate::bash_background::registry::runon_capture::Copy,
    ) {
        self.capture = Some(copy);
    }
    pub fn resume(mut point: ResumePoint) -> Self {
        if let Some(gap) = point.gap_recovery.as_mut() {
            let bytes = gap
                .pending
                .values()
                .fold(0usize, |n, record| n.saturating_add(record.buffer_bytes()));
            if bytes > MAX_PENDING_BYTES {
                // Older checkpoints may exceed the budget. Fetch their records
                // again from the committed cursor instead of cloning the buffer.
                gap.pending.clear();
            }
        }
        let mut pending = point
            .gap_recovery
            .as_ref()
            .map_or_else(BTreeMap::new, |gap| gap.pending.clone());
        if let Some(last) = point.last_seq {
            pending.retain(|seq, _| *seq > last);
        }
        Self {
            recovering_gap: point.gap_recovery.is_some(),
            pending_bytes: pending.values().map(Pending::buffer_bytes).sum(),
            pending,
            point: Some(point),
            ..Self::default()
        }
    }
    pub fn resume_point(&self) -> Option<ResumePoint> {
        self.point.clone()
    }
    pub(super) fn known_job_id(&self) -> Option<Uuid> {
        self.point
            .as_ref()
            .map(|point| point.job_id)
            .or(self.submission_job_id)
    }
    /// Decode a caller StreamData payload, keeping the raw sequence for future
    /// StreamRecord variants. Unknown records are never terminal; they advance
    /// the same contiguous resume cursor as output records.
    pub fn consume_bytes<S: OutputSink>(
        &mut self,
        bytes: &[u8],
        sink: &mut S,
    ) -> Result<(), Error> {
        self.consume_frame(bytes, sink).map(|_| ())
    }

    /// False means display-only data, not evidence for a recovery-budget reset.
    pub(super) fn consume_frame<S: OutputSink>(
        &mut self,
        bytes: &[u8],
        sink: &mut S,
    ) -> Result<bool, Error> {
        let (seq, record) = self.decode_frame(bytes, true)?;
        self.consume_decoded_frame(seq, record, sink)
    }

    fn decode_frame(
        &mut self,
        bytes: &[u8],
        log_gap: bool,
    ) -> Result<(Option<u64>, StreamRecord), Error> {
        let value: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Protocol(e.to_string()))?;
        let seq = value.get("seq").and_then(serde_json::Value::as_u64);
        if log_gap && !self.logged_gap {
            if let (Some(seq), Ok(expected)) = (seq, self.next_seq()) {
                if seq > expected {
                    let record_type = value.get("type").and_then(serde_json::Value::as_str);
                    crate::slog_warn!(
                        "runon: remote stream sequence gap job_id={:?} first_missing_seq={expected} record_seq={seq} record_type={record_type:?}",
                        self.known_job_id(),
                    );
                    self.logged_gap = true;
                }
            }
        }
        self.inputs_captured_at_ms = inputs_captured_at_ms(&value);
        let record: StreamRecord =
            serde_json::from_value(value).map_err(|e| Error::Protocol(e.to_string()))?;
        Ok((seq, record))
    }

    fn consume_decoded_frame<S: OutputSink>(
        &mut self,
        seq: Option<u64>,
        record: StreamRecord,
        sink: &mut S,
    ) -> Result<bool, Error> {
        let progress = matches!(record, StreamRecord::Progress(_));
        match record {
            StreamRecord::Progress(_)
            | StreamRecord::Accepted(_)
            | StreamRecord::Started(_)
            | StreamRecord::Output(_)
            | StreamRecord::ReturnChunk(_)
            | StreamRecord::ReturnManifest(_)
            | StreamRecord::Terminal(_) => self.consume(record, sink),
            _ => self.consume_unknown(seq, sink),
        }
        .map(|_| !progress)
    }

    pub(crate) fn consume_frame_pass<F: AsRef<[u8]>, S: OutputSink>(
        &mut self,
        first: F,
        mut next_ready: impl FnMut() -> Option<F>,
        lookahead: &mut Option<F>,
        sink: &mut S,
    ) -> Result<bool, Error> {
        fn joins_pass(output: &Output, expected: u64, remaining: usize) -> bool {
            output.seq == expected
                && output.seq != u64::MAX
                && output.truncated_before_seq.is_none()
                && matches!(output.stream, OutputStream::Stdout | OutputStream::Stderr)
                && output.bytes.0.capacity() <= remaining
        }

        let (seq, record) = self.decode_frame(first.as_ref(), true)?;
        let first = match record {
            StreamRecord::Output(output)
                if self.pending.is_empty()
                    && self.terminal.is_none()
                    && joins_pass(&output, self.next_seq()?, MAX_OUTPUT_PASS_BYTES) =>
            {
                output
            }
            record => return self.consume_decoded_frame(seq, record, sink),
        };

        let mut bytes = first.bytes.0.capacity();
        let mut next = first.seq + 1;
        let mut first = Some(first);
        let mut batch = Vec::new();
        while bytes < MAX_OUTPUT_PASS_BYTES && batch.len() < MAX_OUTPUT_PASS_RECORDS {
            let Some(frame) = next_ready() else { break };
            match self.decode_frame(frame.as_ref(), false) {
                Ok((_, StreamRecord::Output(output)))
                    if joins_pass(&output, next, MAX_OUTPUT_PASS_BYTES - bytes) =>
                {
                    bytes += output.bytes.0.capacity();
                    next += 1;
                    if let Some(first) = first.take() {
                        batch.push(first);
                    }
                    batch.push(output);
                }
                _ => {
                    // Finish the output before processing a control record,
                    // a gap, or a protocol error. Process that frame normally next.
                    *lookahead = Some(frame);
                    break;
                }
            }
        }
        let mut records = match &first {
            Some(first) => std::slice::from_ref(first),
            None => &batch,
        };
        if records.iter().any(|output| !output.bytes.0.is_empty()) {
            sink.observed_execution();
        }
        while !records.is_empty() {
            let delivered = sink.output_pass(records)?;
            if delivered == 0 || delivered > records.len() {
                return Err(Error::Protocol("invalid output pass length".into()));
            }
            let seq = records[delivered - 1].seq;
            let point = self.point.as_mut().unwrap();
            point.last_seq = Some(seq);
            point.last_output_seq = Some(seq);
            records = &records[delivered..];
        }
        Ok(true)
    }

    /// First-seen wins for duplicate seqs, including conflicting duplicates.
    /// An evicted return payload can only be restored by an identical chunk.
    /// Out-of-order records wait until every preceding job-wide seq is present;
    /// each stream's bytes therefore retain seq order. Already committed seqs
    /// are ignored, also after restart. Bytes are never decoded chunk by chunk.
    pub fn consume<S: OutputSink>(
        &mut self,
        record: StreamRecord,
        sink: &mut S,
    ) -> Result<(), super::Error> {
        if let StreamRecord::Progress(progress) = record {
            let captured_at_ms = self.inputs_captured_at_ms.take();
            if !self.accepted && self.terminal.is_none() {
                if let Some(job_id) = progress.job_id() {
                    self.check_job(job_id)?;
                }
                // Mark the window before publishing progress to the caller. It
                // stays open until the runner says the copy is finished.
                #[cfg(unix)]
                if captured_at_ms.is_some() {
                    drop(self.capture.take());
                } else if let Some(capture) = &self.capture {
                    capture.progress_seen();
                }
                if let Some(at_ms) = captured_at_ms {
                    sink.inputs_captured(at_ms);
                }
                if let Some(job_id) = progress.job_id().filter(|_| self.point.is_none()) {
                    sink.submission_job(job_id)?;
                    self.submission_job_id = Some(job_id);
                }
                sink.admission_progress(&progress);
            } else {
                if let Some(at_ms) = captured_at_ms {
                    sink.inputs_captured(at_ms);
                }
                // A record that names another job is dropped, not an error: a
                // display-only record must not end an accepted job's stream.
                let this_job = progress
                    .job_id()
                    .is_none_or(|job_id| self.known_job_id() == Some(job_id));
                if self.terminal.is_none() && this_job {
                    sink.accepted_progress(&progress);
                }
            }
            return Ok(());
        }
        if self.terminal.is_some() {
            return Err(Error::Protocol("record after terminal".into()));
        }
        match record {
            StreamRecord::Accepted(accepted) => {
                if self.accepted
                    || !self.pending.is_empty()
                    || self.point.as_ref().is_some_and(|p| p.last_seq.is_some())
                {
                    return Err(Error::Protocol("acceptance is not first".into()));
                }
                self.check_job(accepted.job_id)?;
                #[cfg(unix)]
                drop(self.capture.take());
                sink.accepted(&accepted)?;
                self.point = Some(ResumePoint {
                    job_id: accepted.job_id,
                    last_seq: self.run_cursor,
                    gap_recovery: None,
                    last_output_seq: None,
                });
                self.accepted = true;
                Ok(())
            }
            StreamRecord::Started(started) => {
                self.enqueue(started.seq, Pending::Started(started), sink)
            }
            StreamRecord::Output(output) => {
                if let Some(before) = output.truncated_before_seq {
                    if before > output.seq {
                        return Err(Error::Protocol("invalid truncation cursor".into()));
                    }
                    if before > self.next_seq()? {
                        sink.truncated(before)?;
                        if let Some(point) = self.point.as_mut() {
                            point.last_seq = before.checked_sub(1);
                        }
                        self.pending.retain(|seq, _| *seq >= before);
                        self.recount_pending();
                    }
                }
                let seq = output.seq;
                self.enqueue(seq, Pending::Output(output), sink)
            }
            StreamRecord::Terminal(record) => {
                self.check_job(record.job_id)?;
                #[cfg(unix)]
                drop(self.capture.take());
                if !self.pending.is_empty() {
                    let from_seq = self.next_seq()?;
                    let previous = self.point.as_ref().and_then(|p| p.gap_recovery.as_ref());
                    let reattaches = previous
                        .filter(|gap| gap.from_seq == from_seq)
                        .map_or(0, |gap| {
                            gap.reattaches.saturating_add(u8::from(self.recovering_gap))
                        });
                    let recovery = GapRecovery {
                        from_seq,
                        reattaches,
                        terminal: previous
                            .map_or_else(|| record.clone(), |gap| gap.terminal.clone()),
                        pending: self.pending.clone(),
                    };
                    sink.gap_recovery(&recovery)?;
                    self.point.as_mut().unwrap().gap_recovery = Some(recovery);
                    if reattaches < MAX_GAP_REATTACHES {
                        return Err(self.recovery("output sequence gap before terminal"));
                    }
                    // Only output is uncertain: the executor already supplied
                    // the outcome. Skip each hole, preserving later seq order.
                    self.lose_pending(sink)?;
                }
                if self.point.is_none() {
                    // The executor can refuse before acceptance. Lost/expired
                    // history is also a valid lone response to an attach.
                    self.point = Some(ResumePoint {
                        job_id: record.job_id,
                        last_seq: None,
                        gap_recovery: None,
                        last_output_seq: None,
                    });
                }
                let record = self
                    .point
                    .as_ref()
                    .and_then(|p| p.gap_recovery.as_ref())
                    .map_or(record, |gap| gap.terminal.clone());
                let verdict = grade(&record);
                sink.terminal(&record, &verdict)?;
                self.point.as_mut().unwrap().gap_recovery = None;
                self.terminal = Some(verdict);
                Ok(())
            }
            StreamRecord::ReturnChunk(chunk) => {
                self.check_job(chunk.job_id)?;
                let seq = chunk.seq;
                self.enqueue(seq, Pending::ReturnChunk(chunk), sink)
            }
            StreamRecord::ReturnManifest(manifest) => {
                self.check_job(manifest.job_id)?;
                let seq = manifest.seq;
                if self.skip_expired_return_chunks(&manifest)? {
                    // A retained manifest buffered for gap recovery may sit at
                    // this seq; by this reconnect the runner no longer keeps
                    // the files and replays the manifest as expired. That
                    // expired version is the one to deliver. Only this
                    // transition replaces a buffered record: a later retained
                    // replay never overwrites an expired one, and an identical
                    // duplicate stays a no-op.
                    if let Some(Pending::ReturnManifest(buffered)) = self.pending.get(&seq) {
                        if !has_expired_entry(buffered) {
                            self.insert_pending(seq, Pending::ReturnManifest(manifest))?;
                            return self.drain(sink);
                        }
                    }
                }
                self.enqueue(seq, Pending::ReturnManifest(manifest), sink)
            }
            StreamRecord::Unknown { seq, .. } => self.consume_unknown(seq, sink),
            _ => Err(Error::Protocol(
                "unknown typed record requires consume_bytes for its sequence".into(),
            )),
        }
    }

    fn check_job(&self, job_id: Uuid) -> Result<(), Error> {
        if self.known_job_id().is_some_and(|known| known != job_id) {
            Err(Error::Protocol("record belongs to another job".into()))
        } else {
            Ok(())
        }
    }

    /// A replay after the runner stopped keeping a job's returned bytes sends
    /// the manifest at its original seq and no chunks, so its seq jumps over
    /// the chunks it used to send. The contract asks the caller to accept that
    /// one gap: directly before the manifest, with nothing received inside
    /// it. When a manifest still returns bytes, the missing seqs held those
    /// bytes, so the ordinary gap recovery re-attaches to fetch them.
    ///
    /// The contract verifies explicit per-file chunk counts against the seqs
    /// after the last output and before the manifest. Counting from the last
    /// output handles chunks committed before reconnecting without concealing
    /// a lost final output record. Missing counts are never guessed from file
    /// sizes; any unverified gap goes through bounded recovery instead.
    /// Returns whether the gap was skipped.
    fn skip_expired_return_chunks(&mut self, manifest: &ReturnManifest) -> Result<bool, Error> {
        let next = self.next_seq()?;
        if manifest.total_bytes != 0
            || manifest.seq <= next
            || self.pending.range(..manifest.seq).next().is_some()
            || !has_expired_entry(manifest)
        {
            return Ok(false);
        }
        let Some(last_output_seq) = self.point.as_ref().and_then(|p| p.last_output_seq) else {
            return Ok(false);
        };
        if !expired_gap_matches(manifest, last_output_seq) {
            return Ok(false);
        }
        if let Some(point) = self.point.as_mut() {
            point.last_seq = Some(manifest.seq - 1);
        }
        Ok(true)
    }

    fn next_seq(&self) -> Result<u64, Error> {
        self.point
            .as_ref()
            .ok_or_else(|| Error::Protocol("output before acceptance or attach".into()))?
            .attach_request()
            .map(|request| request.from_seq)
    }

    fn consume_unknown<S: OutputSink>(
        &mut self,
        seq: Option<u64>,
        sink: &mut S,
    ) -> Result<(), Error> {
        if self.terminal.is_some() {
            return Err(Error::Protocol("record after terminal".into()));
        }
        if let Some(seq) = seq {
            self.enqueue(seq, Pending::Unknown, sink)?;
        }
        Ok(())
    }

    fn enqueue<S: OutputSink>(
        &mut self,
        seq: u64,
        record: Pending,
        sink: &mut S,
    ) -> Result<(), Error> {
        let next = self.next_seq()?;
        if record.indicates_execution() {
            sink.observed_execution();
        }
        if seq < next {
            return Ok(());
        }
        let restore = match (self.pending.get(&seq), &record) {
            (Some(Pending::DroppedReturnChunk(fingerprint)), Pending::ReturnChunk(chunk)) => {
                *fingerprint == chunk_fingerprint(chunk)
            }
            _ => false,
        };
        if !self.pending.contains_key(&seq) || restore {
            self.insert_pending(seq, record)?;
        }
        self.drain(sink)
    }

    fn recount_pending(&mut self) {
        #[cfg(test)]
        PENDING_RECOUNT_VISITS.with(|visits| visits.set(visits.get() + self.pending.len()));
        self.pending_bytes = self.pending.values().map(Pending::buffer_bytes).sum();
    }

    fn insert_pending(&mut self, seq: u64, record: Pending) -> Result<(), Error> {
        let previous = self.pending.get(&seq).map_or(0, Pending::buffer_bytes);
        let mut bytes = self
            .pending_bytes
            .saturating_sub(previous)
            .saturating_add(record.buffer_bytes());
        if bytes > MAX_PENDING_BYTES {
            if self
                .pending
                .values()
                .any(|pending| matches!(pending, Pending::ReturnChunk(_)))
            {
                // Keep reading to terminal proof even when a large file return
                // follows a hole. Evicted payloads remain holes themselves:
                // only a later replay or bounded loss recovery may pass them.
                for pending in self.pending.values_mut() {
                    if let Pending::ReturnChunk(chunk) = pending {
                        *pending = Pending::DroppedReturnChunk(chunk_fingerprint(chunk));
                    }
                }
                self.recount_pending();
                bytes = self
                    .pending_bytes
                    .saturating_sub(self.pending.get(&seq).map_or(0, Pending::buffer_bytes))
                    .saturating_add(record.buffer_bytes());
            }
        }
        if bytes > MAX_PENDING_BYTES {
            // Use the existing gap-recovery path, which closes this stream and
            // reattaches from the committed cursor without installing any file.
            return Err(self.recovery("output sequence gap before terminal"));
        }
        self.pending.insert(seq, record);
        self.pending_bytes = bytes;
        Ok(())
    }

    fn drain<S: OutputSink>(&mut self, sink: &mut S) -> Result<(), Error> {
        loop {
            let next = self.next_seq()?;
            let Some(record) = self.pending.get(&next) else {
                break;
            };
            match record {
                Pending::Output(output) => match &output.stream {
                    OutputStream::Stdout | OutputStream::Stderr => {
                        sink.output(next, output.stream.clone(), &output.bytes.0)?
                    }
                    _ => sink.unknown_output(next, &output.bytes.0)?,
                },
                Pending::ReturnChunk(chunk) => sink.return_chunk(chunk)?,
                Pending::ReturnManifest(manifest) => {
                    let anchor = has_expired_entry(manifest)
                        .then(|| self.point.as_ref().and_then(|p| p.last_output_seq))
                        .flatten();
                    sink.return_manifest(manifest, anchor)?
                }
                Pending::Unknown => sink.unknown_output(next, &[])?,
                Pending::Started(started) => sink.started(started)?,
                Pending::DroppedReturnChunk(_) => break,
            }
            let output = matches!(record, Pending::Output(_) | Pending::Started(_));
            self.pending_bytes -= record.buffer_bytes();
            self.pending.remove(&next);
            if let Some(point) = self.point.as_mut() {
                point.last_seq = Some(next);
                if output {
                    point.last_output_seq = Some(next);
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish_recovery<S: OutputSink>(
        &mut self,
        sink: &mut S,
    ) -> Result<Verdict, Error> {
        if self.terminal.is_none() {
            if let Some(gap) = self.point.as_ref().and_then(|p| p.gap_recovery.clone()) {
                // An attach need not repeat terminal proof. Its end still
                // demonstrates that this attempt did not recover the saved gap.
                self.consume(StreamRecord::Terminal(gap.terminal), sink)?;
            }
        }
        self.finish()
    }

    fn lose_pending<S: OutputSink>(&mut self, sink: &mut S) -> Result<(), Error> {
        self.drain(sink)?;
        let return_start = self.counted_return_start();
        while let Some((&before, record)) = self.pending.first_key_value() {
            let next = self.next_seq()?;
            if next < before {
                // Any unrecovered record invalidates the all-or-nothing file
                // return, even if its missing bytes might have been output.
                sink.return_gap(next, before)?;
            }
            if matches!(record, Pending::DroppedReturnChunk(_)) {
                let end = before
                    .checked_add(1)
                    .ok_or_else(|| Error::Protocol("sequence exhausted".into()))?;
                sink.return_gap(before, end)?;
                if next < before && !return_start.is_some_and(|start| next >= start) {
                    sink.undelivered(before)?;
                }
                sink.unknown_output(before, &[])?;
                self.point.as_mut().unwrap().last_seq = Some(before);
                // Subtract this record alone; re-summing the remaining map per
                // removal made settling many markers quadratic.
                if let Some(removed) = self.pending.remove(&before) {
                    self.pending_bytes -= removed.buffer_bytes();
                }
                self.drain(sink)?;
                continue;
            }
            if !return_start.is_some_and(|start| next >= start) {
                sink.undelivered(before)?;
            }
            self.point.as_mut().unwrap().last_seq = before.checked_sub(1);
            self.drain(sink)?;
        }
        Ok(())
    }

    /// Explicit chunk counts prove that the region after the last output and
    /// before the manifest contains only returned files, not missing output.
    /// Without those counts a hole remains output loss, even beside chunks.
    fn counted_return_start(&self) -> Option<u64> {
        let start = self.point.as_ref()?.last_output_seq?.checked_add(1)?;
        for (&seq, record) in &self.pending {
            match record {
                Pending::ReturnChunk(_) | Pending::DroppedReturnChunk(_) => {}
                Pending::ReturnManifest(manifest) => {
                    let count = manifest
                        .files
                        .iter()
                        .try_fold(0u64, |n, file| n.checked_add(u64::from(file.chunks?)))?;
                    return (seq.checked_sub(start)? == count).then_some(start);
                }
                _ => return None,
            }
        }
        None
    }

    #[cfg(unix)]
    pub(crate) fn finish_lost_output<S: OutputSink>(
        &mut self,
        sink: &mut S,
    ) -> Result<Verdict, Error> {
        let terminal = self
            .point
            .as_ref()
            .and_then(|p| p.gap_recovery.as_ref())
            .ok_or_else(|| self.recovery("no terminal proof for output recovery"))?
            .terminal
            .clone();
        self.lose_pending(sink)?;
        self.consume(StreamRecord::Terminal(terminal), sink)?;
        self.finish()
    }

    pub(crate) fn recovery(&self, reason: impl Into<String>) -> Error {
        Error::RecoveryRequired {
            resume: self.resume_point(),
            reason: reason.into(),
        }
    }
    pub fn finish(&self) -> Result<Verdict, super::Error> {
        self.terminal.clone().ok_or_else(|| {
            self.recovery("stream ended without a known terminal record; re-attach to the job")
        })
    }
}

/// Whether `manifest` is a replay after the runner stopped keeping the job's
/// files: an `expired` entry appears only then.
fn has_expired_entry(manifest: &ReturnManifest) -> bool {
    use super::types::{ReturnManifestOutcome, ReturnPathsFailureCause};
    manifest.files.iter().any(|entry| {
        matches!(
            &entry.outcome,
            ReturnManifestOutcome::Failed {
                cause: ReturnPathsFailureCause::Expired,
                ..
            }
        )
    })
}

/// Whether the seqs between `last_output_seq` and the expired replay's
/// manifest are exactly the chunks the runner no longer sends.
///
/// Only explicit per-file counts and the contract's own check may establish
/// this exception to contiguous delivery.
fn expired_gap_matches(manifest: &ReturnManifest, last_output_seq: u64) -> bool {
    use super::types::ReturnAssembler;
    if manifest.files.iter().any(|entry| entry.chunks.is_none()) {
        return false;
    }
    // A fresh assembler: the check concerns the replayed seqs, not chunks
    // received before a reconnect.
    let paths: Vec<String> = manifest
        .files
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    ReturnAssembler::new(&paths, manifest.cap_bytes)
        .finish_expired_replay(manifest, last_output_seq)
        .is_ok()
}
