use super::{BgTaskSnapshot, BgTaskStatus, WaitReason, Waited};
use crate::capture::{Facts, Slot};

pub struct BashWatchFacts {
    pub task_id: String,
    pub description: Option<String>,
    pub state: BgTaskStatus,
    pub exit_code: Option<i64>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub watch_end: &'static str,
    pub scan_incomplete: bool,
    pub output_dropped: bool,
    pub command: Option<String>,
    pub command_omitted: bool,
    /// The whole masked command when it is short enough for a record label,
    /// whatever the detail budget, so a row can show it under its line.
    pub record_command: Option<String>,
    pub matched: Option<MaskedMatch>,
}

pub struct MaskedMatch {
    pub text: String,
    pub offset: u64,
    pub stream: Option<&'static str>,
}

pub(super) fn store(slot: &Slot, snapshot: &mut BgTaskSnapshot, waited: &mut Waited) {
    let mut command = snapshot.display_command.take();
    let record_command = crate::capture::record_command(command.as_deref());
    // Measure the masked text, not the withheld input. Escaping and other
    // detail members are budgeted by the body builder.
    let command_omitted = command
        .as_ref()
        .is_some_and(|text| text.len() > slot.detail_limit());
    if command_omitted {
        command = None;
    }
    let matched = waited.masked_match.take().zip(waited.matched.as_ref()).map(
        |(text, (_, offset, stream))| MaskedMatch {
            text,
            offset: *offset,
            stream: *stream,
        },
    );
    let terminal = snapshot.info.status.is_terminal();
    slot.store(Facts::BashWatch(BashWatchFacts {
        task_id: snapshot.info.task_id.clone(),
        description: snapshot.description.take(),
        state: snapshot.info.status.clone(),
        exit_code: snapshot.exit_code.filter(|_| terminal),
        started_at: snapshot.info.started_at,
        finished_at: snapshot.finished_at.filter(|_| terminal),
        watch_end: match waited.reason {
            WaitReason::Matched => "matched",
            WaitReason::Exited => "finished",
            WaitReason::Timeout => "wait_timeout",
        },
        scan_incomplete: waited.scan_incomplete || waited.output_skipped,
        output_dropped: waited.output_skipped,
        command,
        command_omitted,
        record_command,
        matched,
    }));
}
