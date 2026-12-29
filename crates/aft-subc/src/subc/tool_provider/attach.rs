//! Replay keyed call results, waiting on the ledger if the call is still running.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::db::call_ledger::{self as ledger, Key, Row, State};
use crate::path_identity::ProjectRootId;
use crate::subc::wire::{ToolResponsePolicy, WriterFrame};

/// The most repeats of one running call that may wait on it at once. Each
/// waiting repeat reads its row on the root's CallLedger lane, which runs one
/// job at a time; the cap keeps one key's repeats from filling that lane ahead
/// of admissions and the settlements that hold terminal replies.
pub(super) const MAX_ATTACHERS_PER_KEY: usize = 16;

/// How long a waiting repeat sleeps when no settlement wakes it before it
/// reads its row again anyway.
pub(super) const ATTACH_RECHECK: Duration = Duration::from_secs(5);

type AttacherCounts = Arc<Mutex<HashMap<(ProjectRootId, Key), usize>>>;

/// Counts the repeats waiting on each running call.
#[derive(Default)]
pub(super) struct Attachers(AttacherCounts);

/// One waiting repeat's place under [`MAX_ATTACHERS_PER_KEY`]; released on drop.
pub(super) struct Attached {
    counts: AttacherCounts,
    key: (ProjectRootId, Key),
}

impl Attachers {
    /// `None` when the call already has the most waiting repeats allowed.
    pub(super) fn join(&self, root: &ProjectRootId, key: &Key) -> Option<Attached> {
        let key = (root.clone(), key.clone());
        let mut counts = self.0.lock().unwrap();
        let count = counts.entry(key.clone()).or_default();
        if *count >= MAX_ATTACHERS_PER_KEY {
            return None;
        }
        *count += 1;
        Some(Attached {
            counts: self.0.clone(),
            key,
        })
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        let mut counts = self.counts.lock().unwrap();
        if let Some(count) = counts.get_mut(&self.key) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.key);
            }
        }
    }
}

/// What one read of a waiting repeat's row found.
pub(super) enum AttachRead {
    /// The ledger could not be read.
    Unavailable,
    /// The row this repeat attached to no longer exists: it was acknowledged
    /// and deleted, and its key may since name another call.
    Gone,
    Running,
    Settled(Box<Row>),
}

pub(super) fn replay_frame(
    (mut frame, retained): (subc_protocol::Frame, bool),
    policy: Option<ToolResponsePolicy>,
    image_alt: Option<&str>,
    source: Option<Vec<u8>>,
    outcome: Option<String>,
) -> WriterFrame {
    let mut outgoing = if let Some(policy) = policy {
        WriterFrame::retained_tool_response_with_source(frame, policy, image_alt, source)
    } else {
        super::super::harness_display_wire::take_from_frame(&mut frame);
        WriterFrame::plain(frame)
    };
    outgoing.retained_call_replay = retained;
    // The retained body may have omitted the error code. Restore it only as
    // writer metadata, without altering the answer sent to the caller.
    if outgoing.native_error_code.is_none() {
        outgoing.native_error_code = outcome
            .filter(|code| code != "ok")
            .map(String::into_boxed_str);
    }
    outgoing
}

/// Reads the row admitted as `event_id`; any other row under `key` is a later
/// call and never this repeat's result.
pub(super) fn read(
    ctx: &crate::context::AppContext,
    key: &Key,
    event_id: &str,
    include_tool_result_body: bool,
) -> AttachRead {
    let Some(db) = ctx.db() else {
        return AttachRead::Unavailable;
    };
    let Ok(conn) = db.lock() else {
        return AttachRead::Unavailable;
    };
    let row = if include_tool_result_body {
        ledger::get_for_replay(&conn, key)
    } else {
        ledger::get(&conn, key)
    };
    match row {
        Err(_) => AttachRead::Unavailable,
        Ok(Some(row)) if row.event_id == event_id => {
            if row.state == State::Settled {
                AttachRead::Settled(Box::new(row))
            } else {
                AttachRead::Running
            }
        }
        Ok(_) => AttachRead::Gone,
    }
}
