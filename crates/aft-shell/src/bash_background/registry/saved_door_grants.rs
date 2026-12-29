use super::{BgTask, BgTaskRegistry};
use crate::late_result_bus::grant_revokes::Gate;
use crate::local_secret::helper::Connection;
use crate::local_secret::program_door::results::{StartAudit, StartReason};
use crate::local_secret::program_door::{OmittedNames, PreparedStart};
use crate::sandbox_spawn::sandbox_escape::is_registered_worktree_of;
use aft_base::project_permission::ProjectLookup;
use aft_db::db::door_grants::{self, Coverage, Pin};
use aft_db::db::DbMutex;
use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

#[derive(Clone, Copy)]
pub struct SavedDoorGrants<'a> {
    pub db: &'a DbMutex,
    pub revoke_gate: &'a Gate,
    pub project_root: &'a Path,
    pub project: &'a ProjectLookup,
}

pub enum SavedDoorStart {
    HandedOff,
    NotCovered {
        start: Box<PreparedStart>,
        pin_changed: bool,
    },
}

impl BgTaskRegistry {
    /// For a program that offers Always, try saved approval at the front of the decision queue,
    /// after run-inside and remembered declines, before `sandbox.escape: allow`
    /// or filing a card. Take the program identity from the current file, not
    /// a grant row. Call on a blocking thread; no grant is reserved while queued.
    pub fn try_start_saved_door_program(
        &self,
        task: &Arc<BgTask>,
        grants: SavedDoorGrants<'_>,
        start: PreparedStart,
        connection: &Connection,
        omitted: &OmittedNames,
        received_at: Instant,
    ) -> io::Result<SavedDoorStart> {
        let pin = start.grant_pin();
        match grants.handoff_if_covered(&pin, start, |start| {
            let audit = StartAudit {
                reason: StartReason::Saved,
                received_at,
                report: None,
            };
            self.start_door_program(task, start, connection, omitted, audit)
        }) {
            Ok(result) => result.map(|()| SavedDoorStart::HandedOff),
            Err((coverage, start)) => Ok(SavedDoorStart::NotCovered {
                start: Box::new(start),
                pin_changed: coverage == Coverage::Changed,
            }),
        }
    }
}

impl SavedDoorGrants<'_> {
    fn handoff_if_covered<T, R>(
        &self,
        pin: &Pin,
        start: T,
        handoff: impl FnOnce(T) -> R,
    ) -> Result<R, (Coverage, T)> {
        let mut waited = false;
        loop {
            let Ok(conn) = self.db.lock() else {
                return Err((Coverage::None, start));
            };
            let mut worktrees = BTreeMap::new();
            let coverage =
                door_grants::coverage(&conn, self.project_root, self.project, pin, |root| {
                    *worktrees
                        .entry(root.to_owned())
                        .or_insert_with(|| is_registered_worktree_of(root, self.project_root))
                })
                .unwrap_or(Coverage::None);
            if coverage != Coverage::Covered {
                return Err((coverage, start));
            }
            if let Some(_gate) = self.revoke_gate.hold_programs() {
                // Both guards stay live until the supervisor owns the start.
                return Ok(handoff(start));
            }
            drop(conn);
            if waited
                || !self
                    .revoke_gate
                    .wait_for_drain(aft_base::bounded_io::current().map(|budget| budget.deadline))
            {
                return Err((Coverage::None, start));
            }
            waited = true;
        }
    }
}

#[cfg(test)]
#[path = "saved_door_grants_tests.rs"]
mod tests;
