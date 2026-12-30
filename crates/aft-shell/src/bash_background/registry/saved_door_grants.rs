use super::{BgTask, BgTaskRegistry};
use crate::late_result_bus::grant_revokes::{Gate, ProgramHandoff};
use crate::local_secret::helper::Connection;
use crate::local_secret::program_door::results::{StartAudit, StartReason};
use crate::local_secret::program_door::{OmittedNames, PreparedStart};
use crate::sandbox_spawn::sandbox_escape::is_registered_worktree_of;
use aft_base::project_permission::ProjectLookup;
use aft_db::db::door_grants::{self, Coverage, Pin};
use aft_db::db::{DbGuard, DbMutex};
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
        let Some(pin) = start.grant_pin() else {
            return Ok(SavedDoorStart::NotCovered {
                start: Box::new(start),
                pin_changed: false,
            });
        };
        // Ask before anything runs, while a card is still possible.
        if let Err(coverage) = grants.hold_if_covered(&pin).map(drop) {
            return Ok(SavedDoorStart::NotCovered {
                start: Box::new(start),
                pin_changed: coverage == Coverage::Changed,
            });
        }
        let audit = StartAudit {
            reason: StartReason::Saved,
            received_at,
            report: None,
        };
        // Preparing the start takes a while and must not hold up everyone who
        // needs the database. So the approval is checked again at the end, and
        // a revoke can only come before that or after the program was let go.
        self.start_door_program_with(task, start, connection, omitted, audit, || {
            grants
                .hold_if_covered(&pin)
                .map_err(|_| io::ErrorKind::PermissionDenied.into())
        })?;
        Ok(SavedDoorStart::HandedOff)
    }
}

/// While this lives, the approval that covered a start can't be taken back.
struct HeldGrant<'a> {
    _gate: ProgramHandoff<'a>,
    _db: DbGuard<'a>,
}

impl<'a> SavedDoorGrants<'a> {
    fn hold_if_covered(&self, pin: &Pin) -> Result<HeldGrant<'a>, Coverage> {
        let mut waited = false;
        loop {
            let Ok(conn) = self.db.lock() else {
                return Err(Coverage::None);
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
                return Err(coverage);
            }
            if let Some(gate) = self.revoke_gate.hold_programs() {
                return Ok(HeldGrant {
                    _gate: gate,
                    _db: conn,
                });
            }
            drop(conn);
            if waited
                || !self
                    .revoke_gate
                    .wait_for_drain(aft_base::bounded_io::current().map(|budget| budget.deadline))
            {
                return Err(Coverage::None);
            }
            waited = true;
        }
    }
}

#[cfg(test)]
#[path = "saved_door_grants_tests.rs"]
mod tests;
