//! Channel-0 restore bodies shared with registered modules.

use std::{collections::BTreeMap, path::PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use cortexkit_causes::{Cause, Group as CauseGroup, Value as CauseValue};
pub use cortexkit_restore::run::{
    Phase, RestoreActiveReply, RestoreActiveRequest, RestoreRunReply, RestoreRunRequest, RunState,
    Step, OP_RESTORE_ACTIVE as RESTORE_ACTIVE, OP_RESTORE_RUN as RESTORE_RUN, STEP_REMOVE_LOST,
    STEP_SETTINGS,
};
pub use cortexkit_restore::{manifest, plan};

pub const RESTORE_RUN_CAPABILITY: &str = "restore-run/v1";
pub const RESTORING: &str = "restoring";
pub const RESTORE_PREPARED: &str = "restore.prepared";
pub const RESTORE_BACKUP_READY: &str = "restore.backup_ready";
pub const RESTORE_FORMATS: &str = "restore.formats";

macro_rules! op_tag {
    ($name:ident, $wire:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        enum $name {
            #[serde(rename = $wire)]
            Op,
        }
    };
}

op_tag!(PreparedOp, "restore.prepared");
op_tag!(BackupReadyOp, "restore.backup_ready");
op_tag!(FormatsOp, "restore.formats");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RestorePreparedRequest {
    op: PreparedOp,
    pub run: String,
    pub module: String,
    pub folder: PathBuf,
    pub document_sha256: String,
}

impl RestorePreparedRequest {
    pub const OP: &'static str = RESTORE_PREPARED;

    pub fn new(run: String, module: String, folder: PathBuf, document_sha256: String) -> Self {
        Self {
            op: PreparedOp::Op,
            run,
            module,
            folder,
            document_sha256,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RestoreBackupReadyRequest {
    op: BackupReadyOp,
    pub run: String,
    pub manifest_id: String,
    pub commit_hash: String,
}

impl RestoreBackupReadyRequest {
    pub const OP: &'static str = RESTORE_BACKUP_READY;

    pub fn new(run: String, manifest_id: String, commit_hash: String) -> Self {
        Self {
            op: BackupReadyOp::Op,
            run,
            manifest_id,
            commit_hash,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreFormatsRequest {
    op: FormatsOp,
}

impl RestoreFormatsRequest {
    pub const OP: &'static str = RESTORE_FORMATS;

    pub const fn new() -> Self {
        Self { op: FormatsOp::Op }
    }
}

impl Default for RestoreFormatsRequest {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreFormatsReply {
    op: FormatsOp,
    pub modules: Vec<RestoreModuleFormats>,
}

impl RestoreFormatsReply {
    pub fn new(modules: Vec<RestoreModuleFormats>) -> Self {
        Self {
            op: FormatsOp::Op,
            modules,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreModuleFormats {
    pub module: String,
    pub version: String,
    pub stores: BTreeMap<String, u32>,
    pub formats: BTreeMap<String, u32>,
}

/// A durable result reported by `restore.run`. Refusal details stay in the
/// service's record, so readers only need the code to decide whether to retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreFinishedStep {
    pub module: String,
    pub phase: Phase,
    pub counts: bool,
    #[serde(flatten)]
    pub result: RestoreFinishedResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RestoreFinishedResult {
    Done,
    Refused { code: String },
}

pub fn finished_steps(reply: &RestoreRunReply) -> serde_json::Result<Vec<RestoreFinishedStep>> {
    reply.extra.get("finished").map_or_else(
        || Ok(Vec::new()),
        |steps| serde_json::from_value(steps.clone()),
    )
}

/// Keep the original plan members (including explicit defaults) in a run reply.
/// Changing those members would break the digest checked by a stopped program.
pub fn run_reply_body(reply: &RestoreRunReply) -> serde_json::Result<Value> {
    let mut body = serde_json::to_value(reply)?;
    if let Some(plan) = &reply.plan {
        body["plan"] = plan_body(plan).map_err(serde::ser::Error::custom)?;
    }
    Ok(body)
}

pub fn plan_body(plan: &plan::Plan) -> Result<Value, plan::PlanError> {
    let bytes = plan.canonical_bytes()?;
    serde_json::from_slice(&bytes).map_err(|error| plan::PlanError::Invalid {
        message: error.to_string(),
    })
}
