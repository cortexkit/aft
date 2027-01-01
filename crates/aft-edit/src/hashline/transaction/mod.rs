//! Hashline cross-file transactions: mutation-free Phase 1, preview, and
//! patch-ordered Phase 2 with backups, baseline recheck, durability, and MV.
//!
//! The line-apply engine plans PUT/CUT/REM bytes. This module owns everything
//! that touches the filesystem or the undo journal: rollback-availability
//! checks, ordered execution, destination-before-source MV reporting, final-byte
//! observation, register commit gating, and `op_id` emission.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use aft_base::call_places;

use crate::backup::{new_op_id, BackupStore};
use crate::edit::guarded::{remove_seen, replace_bytes_seen, replace_text_seen, ReplaceError};
use crate::hashline::apply::{
    commit_registers_if_complete, plan_apply, ApplyPlan, FileClassification, FileResult,
    MutationState, PlannedFile, RegisterStore, SectionPlanInput, StagedRegisters,
};
use crate::hashline::scan::Snapshot;
use crate::hashline::snapshot::{
    invalidate_removed_source, publish_edit_response_snapshot, publish_edit_response_view,
    AffectedRegion, EditResponseSnapshot, SnapshotStore,
};
use crate::hashline::syntax::{
    Baseline, HashlineRejection, MvOperation, Operation, ResolvedOperation,
};

/// Destination coordinates for a section that ends with MV.
#[derive(Clone, Debug)]
pub struct MvDestinationInput<'a> {
    canonical_path: &'a Path,
    pub requested_path: &'a str,
    /// Path of the entry to create, including its requested casing.
    pub write_path: &'a Path,
    observation: MvDestinationObservation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MvDestinationObservation {
    Vacant,
    Occupied,
    CaseOnlyAlias,
}

impl<'a> MvDestinationInput<'a> {
    /// Observe the destination before waiting for admission, like the source
    /// baseline. A writer that fills a vacancy while we wait causes baseline
    /// drift, not an occupied-destination validation refusal. A write-path
    /// override keeps the requested spelling of a case alias for the new entry.
    pub fn observe(
        source: &Path,
        canonical_path: &'a Path,
        write_path: Option<&'a Path>,
        requested_path: &'a str,
    ) -> Self {
        let write_path = write_path.unwrap_or(canonical_path);
        let observation = if fs::symlink_metadata(canonical_path)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
        {
            MvDestinationObservation::Vacant
        } else if crate::edit::case_rename::is_case_only_alias(source, write_path) {
            MvDestinationObservation::CaseOnlyAlias
        } else {
            MvDestinationObservation::Occupied
        };
        Self {
            canonical_path,
            requested_path,
            write_path,
            observation,
        }
    }
}

/// One patch section ready for transaction planning.
#[derive(Clone, Debug)]
pub struct TransactionSectionInput<'a> {
    pub canonical_path: &'a Path,
    pub requested_path: &'a str,
    pub baseline: &'a Baseline,
    pub snapshot: &'a Snapshot,
    pub operations: &'a [Operation],
    pub resolved: &'a [ResolvedOperation],
    pub mv_destination: Option<MvDestinationInput<'a>>,
}

/// Ordered Phase-1 plan. No disk, backup, snapshot, or session-register mutation.
#[derive(Clone, Debug)]
pub struct TransactionPlan {
    pub steps: Vec<PlannedStep>,
    pub staged_registers: StagedRegisters,
}

/// One patch-ordered execution unit.
#[derive(Clone, Debug)]
pub enum PlannedStep {
    /// In-place PUT/CUT/REM against one path.
    Mutate(PlannedFile),
    /// Write planned bytes at the destination, then unlink the source.
    Mv(PlannedMv),
}

/// MV plan: destination content is the post-line-op source bytes (or the
/// untouched baseline when the section is a pure move).
#[derive(Clone, Debug)]
pub struct PlannedMv {
    pub source_canonical: PathBuf,
    pub source_requested: String,
    pub source_baseline_bytes: Vec<u8>,
    pub dest_canonical: PathBuf,
    pub dest_requested: String,
    dest_kind: MvDestinationKind,
    pub final_bytes: Vec<u8>,
    pub affected: AffectedRegion,
    pub warnings: Vec<String>,
    pub repair_layers: Vec<&'static str>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum MvDestinationKind {
    New,
    RemovedEarlier,
    CaseOnlyAlias,
}

/// Role of one ordered per-file outcome row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileRole {
    Primary,
    MvDestination,
    MvSource,
}

impl FileRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::MvDestination => "mv_destination",
            Self::MvSource => "mv_source",
        }
    }
}

/// One file row in the mutation-result envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileOutcome {
    pub canonical_path: PathBuf,
    pub requested_path: String,
    pub role: FileRole,
    pub classification: FileClassification,
    pub mutation_state: MutationState,
    pub final_bytes: Option<Vec<u8>>,
    pub final_tag: Option<String>,
    pub affected: AffectedRegion,
    pub warnings: Vec<String>,
    pub format_skipped_reason: Option<String>,
    pub backup_id: Option<String>,
    pub remove_file: bool,
    pub tag_notice: Option<String>,
}

/// Complete Phase-2 (or preview) envelope.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransactionEnvelope {
    pub success: bool,
    pub complete: bool,
    pub files: Vec<FileOutcome>,
    /// Present exactly when the undo journal retained at least one record.
    pub op_id: Option<String>,
    pub(crate) backup_skipped_reason: Option<crate::backup::BackupSkippedReason>,
    pub stop_reason: Option<&'static str>,
    pub registers_committed: bool,
    pub preview: bool,
    /// Agent-visible lead-in so hosts that strip structured fields still see counts.
    pub summary_text: String,
}

impl TransactionEnvelope {
    #[doc(hidden)]
    pub fn backup_skipped_reason(&self) -> Option<crate::backup::BackupSkippedReason> {
        self.backup_skipped_reason
    }

    /// Convert to the apply-layer envelope shape (without `op_id` / roles).
    pub fn to_apply_envelope(&self) -> crate::hashline::apply::ApplyResultEnvelope {
        crate::hashline::apply::ApplyResultEnvelope {
            success: self.success,
            complete: self.complete,
            files: self
                .files
                .iter()
                .filter(|file| file.role != FileRole::MvSource || file.remove_file)
                .map(|file| FileResult {
                    canonical_path: file.canonical_path.clone(),
                    requested_path: file.requested_path.clone(),
                    classification: file.classification,
                    mutation_state: file.mutation_state,
                    final_bytes: file.final_bytes.clone(),
                    affected: file.affected.clone(),
                    warnings: file.warnings.clone(),
                    remove_file: file.remove_file,
                })
                .collect(),
            registers_committed: self.registers_committed,
        }
    }
}

/// Test and integration fault injection points for Phase 2.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExecuteFault {
    BaselineDrift {
        step: usize,
    },
    Backup {
        step: usize,
    },
    Write {
        step: usize,
    },
    #[cfg(test)]
    CaseOnlyWriteAndRestore {
        step: usize,
    },
    Durability {
        step: usize,
    },
    SourceUnlink {
        step: usize,
    },
    FinalTagUnavailable {
        step: usize,
    },
    ValidationFailure {
        step: usize,
    },
}

/// Runtime handles required to execute (or preview) a plan.
pub struct ExecuteContext<'a> {
    pub session: &'a str,
    pub backups: &'a mut BackupStore,
    pub snapshots: &'a mut SnapshotStore,
    pub registers: &'a mut RegisterStore,
    pub fault: Option<ExecuteFault>,
}

/// Plan every section without mutating disk, backups, snapshots, or registers.
pub fn plan_transaction(
    sections: &[TransactionSectionInput<'_>],
    session_registers: &RegisterStore,
) -> Result<TransactionPlan, HashlineRejection> {
    if sections.is_empty() {
        return Err(HashlineRejection::parse(
            "transaction plan requires at least one section",
        ));
    }

    // Phase 1 lowers every section through the apply planner first. That planner
    // collapses repeated canonical paths into one final byte image, so Phase 2
    // can journal, baseline-check, write, tag, and count the path exactly once.
    let mut line_sections = Vec::with_capacity(sections.len());
    let mut source_paths = BTreeMap::<PathBuf, usize>::new();
    let mut moves = BTreeMap::<PathBuf, MergedMove<'_>>::new();
    let mut rem_paths = BTreeMap::<PathBuf, usize>::new();

    for (index, section) in sections.iter().enumerate() {
        let path = section.canonical_path.to_path_buf();
        source_paths.entry(path.clone()).or_insert(index);
        if let Some(previous) = moves.get(&path) {
            return Err(HashlineRejection::parse(format!(
                "{} is followed by another section for the same canonical source; MV must be the final same-path operation",
                previous.operation_label
            )));
        }

        let (line_ops, line_resolved, mv_op) = split_mv(section.operations, section.resolved)?;
        if mv_op.is_some() && section.mv_destination.is_none() {
            return Err(HashlineRejection::parse(
                "MV section is missing resolved destination coordinates",
            ));
        }
        if mv_op.is_none() && section.mv_destination.is_some() {
            return Err(HashlineRejection::parse(
                "destination coordinates supplied without an MV operation",
            ));
        }
        if line_ops
            .iter()
            .any(|operation| matches!(operation, Operation::Rem(_)))
        {
            rem_paths.entry(path.clone()).or_insert(index);
        }

        if let (Some(mv), Some(destination)) = (mv_op, section.mv_destination.as_ref()) {
            moves.insert(
                path.clone(),
                MergedMove {
                    destination: destination.clone(),
                    operation_label: format!("MV at patch line {}", mv.line),
                    section_index: index,
                    dest_kind: MvDestinationKind::New,
                },
            );
        }
        line_sections.push(SectionPlanInput {
            canonical_path: section.canonical_path,
            requested_path: section.requested_path,
            baseline: section.baseline,
            snapshot: section.snapshot,
            operations: line_ops,
            resolved: line_resolved,
        });
    }

    let mut destinations = BTreeSet::new();
    for (source, mv) in &mut moves {
        if rem_paths.contains_key(source) {
            return Err(HashlineRejection::parse(format!(
                "{} cannot follow REM sections for the same canonical source",
                mv.operation_label
            )));
        }
        let destination = mv.destination.canonical_path;
        let case_only = mv.destination.observation == MvDestinationObservation::CaseOnlyAlias;
        if destination == source && !case_only {
            return Err(HashlineRejection::parse(format!(
                "{} resolves its destination to the same canonical path as its source",
                mv.operation_label
            )));
        }
        mv.dest_kind = if case_only {
            MvDestinationKind::CaseOnlyAlias
        } else if rem_paths
            .get(destination)
            .is_some_and(|&index| index < mv.section_index)
        {
            MvDestinationKind::RemovedEarlier
        } else if mv.destination.observation == MvDestinationObservation::Occupied {
            return Err(HashlineRejection::parse(format!(
                "edit: MV destination already exists: {}. Nothing was changed; remove it first with REM if you mean to replace it.",
                mv.destination.requested_path
            )));
        } else {
            MvDestinationKind::New
        };
        if destination != source
            && source_paths.contains_key(destination)
            && mv.dest_kind != MvDestinationKind::RemovedEarlier
        {
            return Err(HashlineRejection::parse(format!(
                "{} targets a canonical path that is also edited by another patch section; split the move and destination edit into separate requests",
                mv.operation_label
            )));
        }
        if !destinations.insert(mv.destination.canonical_path) {
            return Err(HashlineRejection::parse(format!(
                "{} moves a file to {}, and another MV section moves a file there too; give each move its own destination.",
                mv.operation_label, mv.destination.requested_path
            )));
        }
    }

    let ApplyPlan {
        files,
        staged_registers,
    } = plan_apply(&line_sections, session_registers)?;
    let mut steps = Vec::with_capacity(files.len());
    for planned_source in files {
        let mut order = source_paths[&planned_source.canonical_path];
        let step = if let Some(mv) = moves.remove(&planned_source.canonical_path) {
            let destination = mv.destination;
            // Composed sections usually run at the first section for the source.
            // If that is before the destination's REM, run the move at its own
            // section instead so it cannot overwrite the file ahead of REM.
            if mv.dest_kind == MvDestinationKind::RemovedEarlier
                && order < source_paths[destination.canonical_path]
            {
                order = mv.section_index;
            }
            PlannedStep::Mv(PlannedMv {
                source_canonical: planned_source.canonical_path,
                source_requested: planned_source.requested_path,
                source_baseline_bytes: planned_source.baseline_bytes,
                dest_canonical: destination.write_path.to_path_buf(),
                dest_requested: destination.requested_path.to_string(),
                dest_kind: mv.dest_kind,
                final_bytes: planned_source.final_bytes,
                affected: planned_source.affected,
                warnings: planned_source.warnings,
                repair_layers: planned_source.repair_layers,
            })
        } else {
            PlannedStep::Mutate(planned_source)
        };
        steps.push((order, step));
    }
    steps.sort_by_key(|(order, _)| *order);

    Ok(TransactionPlan {
        steps: steps.into_iter().map(|(_, step)| step).collect(),
        staged_registers,
    })
}

#[derive(Clone, Debug)]
struct MergedMove<'a> {
    destination: MvDestinationInput<'a>,
    operation_label: String,
    section_index: usize,
    dest_kind: MvDestinationKind,
}

/// Preview reuses Phase 1 and renders the planned envelope without any mutation.
///
/// No `op_id`, backup, snapshot mint, undo record, or register commit.
pub fn preview_transaction(plan: TransactionPlan) -> TransactionEnvelope {
    let files = plan
        .steps
        .iter()
        .flat_map(preview_step_files)
        .collect::<Vec<_>>();
    let summary_text = summary_counts(&files);
    // Drop staged registers — preview never commits.
    RegisterStore::discard(plan.staged_registers);
    TransactionEnvelope {
        success: true,
        complete: true,
        files,
        op_id: None,
        backup_skipped_reason: None,
        stop_reason: None,
        registers_committed: false,
        preview: true,
        summary_text,
    }
}

/// Execute a Phase-1 plan in patch order under one optional `op_id`.
///
/// Order per file: journal → baseline recheck → write → (optional format /
/// validate markers) → durability barrier → final tag from post-barrier bytes.
/// MV writes and durably commits the destination before unlinking the source.
pub fn execute_transaction(
    plan: TransactionPlan,
    ctx: &mut ExecuteContext<'_>,
) -> TransactionEnvelope {
    execute_with_deferred_tags(plan, ctx, &|_| false)
}

/// Leave writes selected by `defer_tag` untagged until the caller has finished
/// post-write processing. Their `final_bytes` are the bytes AFT installed, not
/// a read of what might now be someone else's save.
#[doc(hidden)]
pub fn execute_with_deferred_tags(
    plan: TransactionPlan,
    ctx: &mut ExecuteContext<'_>,
    defer_tag: &dyn Fn(&Path) -> bool,
) -> TransactionEnvelope {
    execute_with_replacements(plan, ctx, defer_tag, &|_| None)
}

/// A checked replacement for a file whose editable text differs from its bytes.
/// The caller prepares every replacement before execution can touch history.
pub struct BinaryReplacement<'a> {
    pub original: &'a [u8],
    pub observed: &'a crate::edit::mutation::Version,
    pub replacement: &'a [u8],
    pub text: &'a [u8],
    pub check_ready: &'a dyn Fn(&Path) -> Result<(), crate::error::AftError>,
}

pub fn execute_with_replacements<'a>(
    plan: TransactionPlan,
    ctx: &mut ExecuteContext<'_>,
    defer_tag: &dyn Fn(&Path) -> bool,
    replacement: &dyn Fn(&Path) -> Option<BinaryReplacement<'a>>,
) -> TransactionEnvelope {
    let TransactionPlan {
        steps,
        staged_registers,
    } = plan;

    let op_id = new_op_id();
    let mut journaled = false;
    let mut files = Vec::new();
    let mut stopped = false;
    let mut stop_reason: Option<&'static str> = None;

    for (step_index, step) in steps.into_iter().enumerate() {
        if stopped {
            files.extend(not_attempted_for_step(&step));
            continue;
        }

        match execute_step(
            step_index,
            step,
            &op_id,
            &mut journaled,
            ctx,
            defer_tag,
            replacement,
        ) {
            StepExec::Applied(mut outcomes) => files.append(&mut outcomes),
            StepExec::Stopped {
                mut outcomes,
                reason,
            } => {
                files.append(&mut outcomes);
                stopped = true;
                stop_reason = Some(reason);
            }
        }
    }

    // Successful MV source-removal companion rows are not independent planned
    // files. Failed source-unlink rows do count so a partial MV is not complete.
    let classifications: Vec<FileClassification> = files
        .iter()
        .filter(|file| counts_toward_completion(file))
        .map(|file| file.classification)
        .collect();
    let registers_committed =
        commit_registers_if_complete(ctx.registers, staged_registers, &classifications);

    let applied = classifications
        .iter()
        .filter(|classification| classification.is_applied_star())
        .count();
    let planned_primary = classifications.len();
    let success = applied > 0;
    let complete = applied == planned_primary && planned_primary > 0;
    let summary_text = summary_counts(&files);
    let backup_skipped_reason = ctx
        .backups
        .skipped_reason_for_operation(ctx.session, &op_id, None);

    TransactionEnvelope {
        success,
        complete,
        files,
        op_id: journaled.then_some(op_id),
        backup_skipped_reason,
        stop_reason,
        registers_committed,
        preview: false,
        summary_text,
    }
}

/// Convenience: plan then either preview or execute.
pub fn run_transaction(
    sections: &[TransactionSectionInput<'_>],
    session_registers: &RegisterStore,
    ctx: &mut ExecuteContext<'_>,
    preview: bool,
) -> Result<TransactionEnvelope, HashlineRejection> {
    let plan = plan_transaction(sections, session_registers)?;
    if preview {
        Ok(preview_transaction(plan))
    } else {
        Ok(execute_transaction(plan, ctx))
    }
}

// ── Phase 1 helpers ──────────────────────────────────────────────────────────

fn split_mv<'a>(
    operations: &'a [Operation],
    resolved: &'a [ResolvedOperation],
) -> Result<
    (
        &'a [Operation],
        &'a [ResolvedOperation],
        Option<&'a MvOperation>,
    ),
    HashlineRejection,
> {
    if operations.len() != resolved.len() {
        return Err(HashlineRejection::parse(
            "resolved operation count does not match the parsed section",
        ));
    }
    if let Some(Operation::Mv(mv)) = operations.last() {
        let line_len = operations.len() - 1;
        if operations[..line_len]
            .iter()
            .any(|operation| matches!(operation, Operation::Mv(_)))
        {
            return Err(HashlineRejection::parse(
                "MV must occur once and after all line operations",
            ));
        }
        return Ok((&operations[..line_len], &resolved[..line_len], Some(mv)));
    }
    if operations
        .iter()
        .any(|operation| matches!(operation, Operation::Mv(_)))
    {
        return Err(HashlineRejection::parse(
            "MV must occur once and after all line operations",
        ));
    }
    Ok((operations, resolved, None))
}

fn preview_step_files(step: &PlannedStep) -> Vec<FileOutcome> {
    match step {
        PlannedStep::Mutate(file) => {
            vec![FileOutcome {
                canonical_path: file.canonical_path.clone(),
                requested_path: file.requested_path.clone(),
                role: FileRole::Primary,
                classification: FileClassification::Applied,
                mutation_state: MutationState::Unmutated,
                final_bytes: Some(file.final_bytes.clone()),
                final_tag: None,
                affected: file.affected.clone(),
                warnings: file.warnings.clone(),
                format_skipped_reason: None,
                backup_id: None,
                remove_file: file.remove_file,
                tag_notice: Some("preview: no final tag or undo identity".into()),
            }]
        }
        PlannedStep::Mv(mv) => vec![
            FileOutcome {
                canonical_path: mv.dest_canonical.clone(),
                requested_path: mv.dest_requested.clone(),
                role: FileRole::MvDestination,
                classification: FileClassification::Applied,
                mutation_state: MutationState::Unmutated,
                final_bytes: Some(mv.final_bytes.clone()),
                final_tag: None,
                affected: mv.affected.clone(),
                warnings: mv.warnings.clone(),
                format_skipped_reason: None,
                backup_id: None,
                remove_file: false,
                tag_notice: Some("preview: no final tag or undo identity".into()),
            },
            FileOutcome {
                canonical_path: mv.source_canonical.clone(),
                requested_path: mv.source_requested.clone(),
                role: FileRole::MvSource,
                classification: FileClassification::Applied,
                mutation_state: MutationState::Unmutated,
                final_bytes: None,
                final_tag: None,
                affected: AffectedRegion::default(),
                warnings: Vec::new(),
                format_skipped_reason: None,
                backup_id: None,
                remove_file: true,
                tag_notice: Some("preview: source removal not performed".into()),
            },
        ],
    }
}

// ── Phase 2 execution ────────────────────────────────────────────────────────

enum StepExec {
    Applied(Vec<FileOutcome>),
    Stopped {
        outcomes: Vec<FileOutcome>,
        reason: &'static str,
    },
}

fn execute_step<'a>(
    step_index: usize,
    step: PlannedStep,
    op_id: &str,
    journaled: &mut bool,
    ctx: &mut ExecuteContext<'_>,
    defer_tag: &dyn Fn(&Path) -> bool,
    replacement: &dyn Fn(&Path) -> Option<BinaryReplacement<'a>>,
) -> StepExec {
    match step {
        PlannedStep::Mutate(file) => {
            let defer_tag = !file.remove_file && defer_tag(&file.canonical_path);
            let replacement = replacement(&file.canonical_path);
            execute_mutate(
                step_index,
                file,
                op_id,
                journaled,
                ctx,
                defer_tag,
                replacement,
            )
        }
        PlannedStep::Mv(mv) => {
            let defer_tag = defer_tag(&mv.dest_canonical);
            execute_mv(step_index, mv, op_id, journaled, ctx, defer_tag)
        }
    }
}

fn execute_mutate(
    step_index: usize,
    mut file: PlannedFile,
    op_id: &str,
    journaled: &mut bool,
    ctx: &mut ExecuteContext<'_>,
    defer_tag: bool,
    replacement: Option<BinaryReplacement<'_>>,
) -> StepExec {
    if fault_is(ctx, ExecuteFault::Backup { step: step_index }) {
        return StepExec::Stopped {
            outcomes: vec![failed_outcome(
                &file.canonical_path,
                &file.requested_path,
                FileRole::Primary,
                FileClassification::FailedBackup,
                file.remove_file,
                file.warnings.clone(),
            )],
            reason: "failed_backup",
        };
    }

    let path = &file.canonical_path;
    if let Some(replacement) = &replacement {
        debug_assert!(!file.remove_file && !defer_tag);
        let readiness = replacement
            .observed
            .check_exact_bytes(path)
            .and_then(|()| (replacement.check_ready)(path));
        if let Err(error) = readiness {
            file.warnings.push(error.to_string());
            return StepExec::Stopped {
                outcomes: vec![failed_outcome(
                    path,
                    &file.requested_path,
                    FileRole::Primary,
                    FileClassification::FailedBaselineDrift,
                    false,
                    file.warnings,
                )],
                reason: "hashline_baseline_drift",
            };
        }
    }
    // Journal before any destructive write.
    let mut journal = || {
        journal_existing_or_skip(
            ctx,
            op_id,
            &file.canonical_path,
            file.remove_file,
            "hashline: pre-mutation backup",
        )
    };
    let journal_result = if file.remove_file {
        journal()
    } else {
        let expected = replacement
            .as_ref()
            .map_or(file.final_bytes.as_slice(), |binary| binary.replacement);
        crate::backup::with_expected_content(expected, journal)
    };
    let backup_id = match journal_result {
        Ok(id) => id,
        Err(_) => {
            return StepExec::Stopped {
                outcomes: vec![failed_outcome(
                    &file.canonical_path,
                    &file.requested_path,
                    FileRole::Primary,
                    FileClassification::FailedBackup,
                    file.remove_file,
                    file.warnings.clone(),
                )],
                reason: "failed_backup",
            };
        }
    };

    let drift_fault = fault_is(ctx, ExecuteFault::BaselineDrift { step: step_index });
    let write_fault = fault_is(ctx, ExecuteFault::Write { step: step_index });
    let drift = |ctx: &mut ExecuteContext<'_>, journaled: &mut bool| {
        // A drift stop never wrote the file. Its snapshot must not become the
        // user's next undo, or hide an earlier successful step's snapshot.
        if backup_id.is_some() {
            if let Err(error) = ctx.backups.try_discard_latest_operation_entry_for_path(
                ctx.session,
                op_id,
                &file.canonical_path,
            ) {
                *journaled = true;
                log::warn!("hashline: could not discard stale undo snapshot: {error}");
            }
        }
        StepExec::Stopped {
            outcomes: vec![failed_outcome(
                &file.canonical_path,
                &file.requested_path,
                FileRole::Primary,
                FileClassification::FailedBaselineDrift,
                file.remove_file,
                file.warnings.clone(),
            )],
            reason: "hashline_baseline_drift",
        }
    };
    let seen = if !path.exists() {
        crate::edit::mutation::Version::missing(path)
    } else {
        crate::edit::mutation::Version::existing(path, file.baseline_bytes.as_slice().into())
    };
    let original = replacement
        .as_ref()
        .map_or(file.baseline_bytes.as_slice(), |binary| binary.original);
    if drift_fault || !baseline_matches(path, original) {
        return drift(ctx, journaled);
    }

    if write_fault {
        *journaled |= backup_id.is_some();
        return StepExec::Stopped {
            outcomes: vec![failed_outcome(
                &file.canonical_path,
                &file.requested_path,
                FileRole::Primary,
                FileClassification::FailedWrite,
                file.remove_file,
                file.warnings.clone(),
            )],
            reason: "failed_write",
        };
    }

    if file.remove_file {
        let removed = match remove_seen(path, &seen) {
            Err(ReplaceError::Changed(_)) => return drift(ctx, journaled),
            Err(ReplaceError::Failed(error)) => Err(error),
            Ok(()) => Ok(()),
        };
        *journaled |= backup_id.is_some();
        if let Err(error) = removed {
            if error.kind() != io::ErrorKind::NotFound {
                return StepExec::Stopped {
                    outcomes: vec![failed_outcome(
                        &file.canonical_path,
                        &file.requested_path,
                        FileRole::Primary,
                        FileClassification::FailedWrite,
                        true,
                        file.warnings.clone(),
                    )],
                    reason: "failed_write",
                };
            }
        }
        invalidate_removed_source(ctx.snapshots, &file.canonical_path);
        return StepExec::Applied(vec![FileOutcome {
            canonical_path: file.canonical_path,
            requested_path: file.requested_path,
            role: FileRole::Primary,
            classification: FileClassification::Applied,
            mutation_state: MutationState::Applied,
            final_bytes: None,
            final_tag: None,
            affected: AffectedRegion::default(),
            warnings: file.warnings,
            format_skipped_reason: None,
            backup_id,
            remove_file: true,
            tag_notice: Some("source path removed; no final tag".into()),
        }]);
    }

    let written = match ensure_parent_dirs(path)
        .map_err(ReplaceError::Failed)
        .and_then(|()| match &replacement {
            Some(binary) => replace_bytes_seen(path, binary.replacement, binary.observed, || {
                (binary.check_ready)(path)
            }),
            None => replace_text_seen(path, &file.final_bytes, &seen),
        }) {
        Ok(write) => Ok(write.warnings),
        Err(ReplaceError::Changed(_)) => return drift(ctx, journaled),
        Err(ReplaceError::Failed(error)) => Err(error),
    };
    *journaled |= backup_id.is_some();
    if let Ok(write_warnings) = written.as_ref() {
        file.warnings.extend(write_warnings.iter().cloned());
    }
    if let Err(error) = written {
        let classification = if error.to_string().contains("durability") {
            FileClassification::FailedDurability
        } else {
            FileClassification::FailedWrite
        };
        return StepExec::Stopped {
            outcomes: vec![failed_outcome(
                &file.canonical_path,
                &file.requested_path,
                FileRole::Primary,
                classification,
                false,
                file.warnings.clone(),
            )],
            reason: classification.as_str(),
        };
    }

    if fault_is(ctx, ExecuteFault::Durability { step: step_index }) {
        return StepExec::Stopped {
            outcomes: vec![failed_outcome(
                &file.canonical_path,
                &file.requested_path,
                FileRole::Primary,
                FileClassification::FailedDurability,
                false,
                file.warnings.clone(),
            )],
            reason: "failed_durability",
        };
    }

    // Authoritative post-barrier bytes.
    let on_disk = if let Some(binary) = &replacement {
        binary.text.to_vec()
    } else if defer_tag {
        std::mem::take(&mut file.final_bytes)
    } else {
        match call_places::read(&file.canonical_path) {
            Ok(bytes) => bytes,
            Err(_) => {
                return StepExec::Applied(vec![FileOutcome {
                    canonical_path: file.canonical_path,
                    requested_path: file.requested_path,
                    role: FileRole::Primary,
                    classification: FileClassification::AppliedTagUnavailable,
                    mutation_state: MutationState::Applied,
                    final_bytes: Some(file.final_bytes),
                    final_tag: None,
                    affected: file.affected,
                    warnings: file.warnings,
                    format_skipped_reason: None,
                    backup_id,
                    remove_file: false,
                    tag_notice: Some("final bytes could not be re-read for tagging".into()),
                }]);
            }
        }
    };

    let mut classification = FileClassification::Applied;
    if fault_is(ctx, ExecuteFault::ValidationFailure { step: step_index }) {
        classification = FileClassification::AppliedWithValidationFailure;
    }

    let (final_tag, tag_notice, classification) =
        if fault_is(ctx, ExecuteFault::FinalTagUnavailable { step: step_index }) {
            (
                None,
                Some("final tag unavailable; re-read before chaining".into()),
                FileClassification::AppliedTagUnavailable,
            )
        } else if defer_tag {
            (None, None, classification)
        } else {
            let published = publish_edit_response_view(
                ctx.snapshots,
                &file.canonical_path,
                file.requested_path.clone(),
                &on_disk,
                &file.affected,
                replacement
                    .as_ref()
                    .map(|binary| *blake3::hash(binary.replacement).as_bytes()),
            );
            tag_from_publish(published, classification)
        };

    StepExec::Applied(vec![FileOutcome {
        canonical_path: file.canonical_path,
        requested_path: file.requested_path,
        role: FileRole::Primary,
        classification,
        mutation_state: classification.mutation_state(),
        final_bytes: Some(on_disk),
        final_tag,
        affected: file.affected,
        warnings: file.warnings,
        format_skipped_reason: None,
        backup_id,
        remove_file: false,
        tag_notice,
    }])
}

fn execute_mv(
    step_index: usize,
    mut mv: PlannedMv,
    op_id: &str,
    journaled: &mut bool,
    ctx: &mut ExecuteContext<'_>,
    defer_tag: bool,
) -> StepExec {
    if fault_is(ctx, ExecuteFault::Backup { step: step_index }) {
        return StepExec::Stopped {
            outcomes: mv_failed_pair(
                &mv,
                FileClassification::FailedBackup,
                FileClassification::NotAttempted,
            ),
            reason: "failed_backup",
        };
    }

    // REM already backed up a removed destination. A case-only move backs up
    // the same entry under its original spelling, not as a separate path.
    let dest_backup = if mv.dest_kind == MvDestinationKind::New {
        ctx.backups.snapshot_move_destination(
            ctx.session,
            op_id,
            &mv.dest_canonical,
            &mv.source_canonical,
            "hashline: MV created destination",
        )
    } else {
        Ok(None)
    };
    let Ok(mut dest_backup_id) = dest_backup else {
        return StepExec::Stopped {
            outcomes: mv_failed_pair(
                &mv,
                FileClassification::FailedBackup,
                FileClassification::NotAttempted,
            ),
            reason: "failed_backup",
        };
    };

    // Source content backup so undo can restore it after unlink.
    let source_backup_id = match ctx.backups.snapshot_with_op(
        ctx.session,
        &mv.source_canonical,
        "hashline: MV source backup",
        Some(op_id),
    ) {
        Ok(id) => id,
        Err(_) => {
            if dest_backup_id.is_some() {
                discard_mv_undo_entry(ctx, op_id, &mv.dest_canonical);
            }
            return StepExec::Stopped {
                outcomes: mv_failed_pair(
                    &mv,
                    FileClassification::FailedBackup,
                    FileClassification::NotAttempted,
                ),
                reason: "failed_backup",
            };
        }
    };

    if source_backup_id.is_none() {
        // The moved file is about to be the only copy. Undo must not remove it,
        // nor put back a file that an earlier step removed there over it.
        if dest_backup_id.take().is_some() {
            discard_mv_undo_entry(ctx, op_id, &mv.dest_canonical);
        } else if mv.dest_kind == MvDestinationKind::RemovedEarlier {
            ctx.backups
                .preserve_before_undo(ctx.session, op_id, &mv.dest_canonical);
        }
    } else if mv.dest_kind == MvDestinationKind::RemovedEarlier
        && ctx
            .backups
            .mark_move_destination(ctx.session, op_id, &mv.dest_canonical, &mv.source_canonical)
            .is_err()
    {
        discard_mv_undo_entry(ctx, op_id, &mv.source_canonical);
        return StepExec::Stopped {
            outcomes: mv_failed_pair(
                &mv,
                FileClassification::FailedBackup,
                FileClassification::NotAttempted,
            ),
            reason: "failed_backup",
        };
    }

    // Recheck the source and destination while holding the file locks. The
    // version is taken first, so that a save after the check is noticed right
    // before the source is removed.
    let source_version = crate::edit::mutation::Version::without_content(&mv.source_canonical);
    let case_only = mv.dest_kind == MvDestinationKind::CaseOnlyAlias;
    if case_only {
        ctx.backups
            .mark_case_change(ctx.session, op_id, &mv.source_canonical, &mv.dest_canonical);
    }
    let dest_matches = if case_only {
        crate::edit::case_rename::is_case_only_alias(&mv.source_canonical, &mv.dest_canonical)
    } else {
        fs::symlink_metadata(&mv.dest_canonical)
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    };
    let mut renamed = false;
    let written = if fault_is(ctx, ExecuteFault::BaselineDrift { step: step_index })
        || !baseline_matches(&mv.source_canonical, &mv.source_baseline_bytes)
        || !dest_matches
    {
        Err(FileClassification::FailedBaselineDrift)
    } else if fault_is(ctx, ExecuteFault::Write { step: step_index }) {
        Err(FileClassification::FailedWrite)
    } else {
        if mv.dest_kind == MvDestinationKind::RemovedEarlier {
            // The step was saved for the removal; now the same path is written.
            ctx.backups.expect_content_in_step(
                ctx.session,
                op_id,
                &mv.dest_canonical,
                &mv.final_bytes,
            );
        }
        // Destination durability precedes source unlink.
        let written = if case_only {
            crate::edit::case_rename::rename(&mv.source_canonical, &mv.dest_canonical).and_then(
                |()| {
                    renamed = true;
                    #[cfg(test)]
                    if fault_is(
                        ctx,
                        ExecuteFault::CaseOnlyWriteAndRestore { step: step_index },
                    ) {
                        // Model an in-place write whose own byte rollback also failed.
                        fs::write(&mv.dest_canonical, b"partial")?;
                        return Err(io::Error::other("injected write and restore failure"));
                    }
                    durable_write(
                        &mv.dest_canonical,
                        &mv.final_bytes,
                        &mv.source_baseline_bytes,
                    )
                },
            )
        } else {
            ensure_parent_dirs(&mv.dest_canonical)
                .and_then(|_| {
                    crate::edit::atomic_create_source(
                        &mv.dest_canonical,
                        &mv.final_bytes,
                        &mv.source_canonical,
                    )
                })
                .map(|outcome| outcome.warnings)
        };
        written.map_err(|error| {
            if case_only {
                mv.warnings.push(error.to_string());
            }
            if error.kind() == io::ErrorKind::AlreadyExists
                || error
                    .get_ref()
                    .and_then(|error| error.downcast_ref::<crate::error::AftError>())
                    .is_some_and(|error| {
                        matches!(error, crate::error::AftError::FileChangedSinceRead { .. })
                    })
            {
                FileClassification::FailedBaselineDrift
            } else if error.to_string().contains("durability") {
                FileClassification::FailedDurability
            } else {
                FileClassification::FailedWrite
            }
        })
    };
    match written {
        Ok(write_warnings) => {
            *journaled |= dest_backup_id.is_some() || source_backup_id.is_some();
            mv.warnings.extend(write_warnings);
        }
        Err(classification) => {
            let filename_restore_failed = renamed
                && crate::edit::case_rename::rename(&mv.dest_canonical, &mv.source_canonical)
                    .is_err_and(|error| {
                        mv.warnings
                            .push(format!("could not restore the original filename: {error}"));
                        true
                    });
            // Undo should still target the most recent change that was applied.
            if dest_backup_id.is_some() {
                discard_mv_undo_entry(ctx, op_id, &mv.dest_canonical);
            }
            // Renaming back does not repair bytes left by a failed in-place write.
            if filename_restore_failed
                || (renamed
                    && classification != FileClassification::FailedBaselineDrift
                    && !call_places::read(&mv.source_canonical)
                        .is_ok_and(|bytes| bytes == mv.source_baseline_bytes))
            {
                *journaled |= source_backup_id.is_some();
            } else if source_backup_id.is_some() {
                discard_mv_undo_entry(ctx, op_id, &mv.source_canonical);
            }
            return StepExec::Stopped {
                outcomes: mv_failed_pair(&mv, classification, FileClassification::NotAttempted),
                reason: if classification == FileClassification::FailedBaselineDrift {
                    "hashline_baseline_drift"
                } else {
                    classification.as_str()
                },
            };
        }
    }

    if fault_is(ctx, ExecuteFault::Durability { step: step_index }) {
        return StepExec::Stopped {
            outcomes: mv_failed_pair(
                &mv,
                FileClassification::FailedDurability,
                FileClassification::NotAttempted,
            ),
            reason: "failed_durability",
        };
    }

    let dest_on_disk = if defer_tag {
        std::mem::take(&mut mv.final_bytes)
    } else {
        call_places::read(&mv.dest_canonical).unwrap_or_else(|_| mv.final_bytes.clone())
    };

    let source_removed = if case_only {
        Ok(())
    } else if fault_is(ctx, ExecuteFault::SourceUnlink { step: step_index }) {
        Err(ReplaceError::Failed(io::Error::other(
            "injected unlink failure",
        )))
    } else {
        remove_seen(&mv.source_canonical, &source_version)
    };
    if let Err(error) = source_removed {
        let notice = match error {
            ReplaceError::Changed(_) => {
                "destination written; the source was saved during the move, so it was kept, and the destination may hold an older version — partial MV under shared op_id"
            }
            ReplaceError::Failed(_) => {
                "destination written; source unlink failed — partial MV under shared op_id"
            }
        };
        // Destination stands; source intact. Shared op_id remains for recovery.
        let (final_tag, tag_notice, dest_class) =
            observe_dest_tag(ctx, &mv, &dest_on_disk, step_index, defer_tag);
        return StepExec::Stopped {
            outcomes: vec![
                FileOutcome {
                    canonical_path: mv.dest_canonical,
                    requested_path: mv.dest_requested,
                    role: FileRole::MvDestination,
                    classification: dest_class,
                    mutation_state: dest_class.mutation_state(),
                    final_bytes: Some(dest_on_disk),
                    final_tag,
                    affected: mv.affected,
                    warnings: mv.warnings,
                    format_skipped_reason: None,
                    backup_id: dest_backup_id,
                    remove_file: false,
                    tag_notice,
                },
                FileOutcome {
                    canonical_path: mv.source_canonical,
                    requested_path: mv.source_requested,
                    role: FileRole::MvSource,
                    classification: FileClassification::FailedSourceUnlink,
                    mutation_state: MutationState::PartialMv,
                    final_bytes: Some(mv.source_baseline_bytes),
                    final_tag: None,
                    affected: AffectedRegion::default(),
                    warnings: Vec::new(),
                    format_skipped_reason: None,
                    backup_id: source_backup_id,
                    remove_file: false,
                    tag_notice: Some(notice.into()),
                },
            ],
            reason: "failed_source_unlink",
        };
    }

    invalidate_removed_source(ctx.snapshots, &mv.source_canonical);

    let (final_tag, tag_notice, dest_class) =
        observe_dest_tag(ctx, &mv, &dest_on_disk, step_index, defer_tag);

    StepExec::Applied(vec![
        FileOutcome {
            canonical_path: mv.dest_canonical,
            requested_path: mv.dest_requested,
            role: FileRole::MvDestination,
            classification: dest_class,
            mutation_state: dest_class.mutation_state(),
            final_bytes: Some(dest_on_disk),
            final_tag,
            affected: mv.affected,
            warnings: mv.warnings,
            format_skipped_reason: None,
            backup_id: dest_backup_id,
            remove_file: false,
            tag_notice,
        },
        FileOutcome {
            canonical_path: mv.source_canonical,
            requested_path: mv.source_requested,
            role: FileRole::MvSource,
            classification: FileClassification::Applied,
            mutation_state: MutationState::Applied,
            final_bytes: None,
            final_tag: None,
            affected: AffectedRegion::default(),
            warnings: Vec::new(),
            format_skipped_reason: None,
            backup_id: source_backup_id,
            remove_file: true,
            tag_notice: Some("source path removed; no final tag".into()),
        },
    ])
}

fn discard_mv_undo_entry(ctx: &mut ExecuteContext<'_>, op_id: &str, path: &Path) {
    if let Err(error) =
        ctx.backups
            .try_discard_latest_operation_entry_for_path(ctx.session, op_id, path)
    {
        log::warn!("hashline: could not discard stale undo snapshot: {error}");
    }
}

fn observe_dest_tag(
    ctx: &mut ExecuteContext<'_>,
    mv: &PlannedMv,
    dest_on_disk: &[u8],
    step_index: usize,
    defer_tag: bool,
) -> (Option<String>, Option<String>, FileClassification) {
    if fault_is(ctx, ExecuteFault::FinalTagUnavailable { step: step_index }) {
        return (
            None,
            Some("final tag unavailable; re-read before chaining".into()),
            FileClassification::AppliedTagUnavailable,
        );
    }
    let mut classification = FileClassification::Applied;
    if fault_is(ctx, ExecuteFault::ValidationFailure { step: step_index }) {
        classification = FileClassification::AppliedWithValidationFailure;
    }
    if defer_tag {
        return (None, None, classification);
    }
    let published = publish_edit_response_snapshot(
        ctx.snapshots,
        &mv.dest_canonical,
        mv.dest_requested.clone(),
        dest_on_disk,
        &mv.affected,
    );
    tag_from_publish(published, classification)
}

fn tag_from_publish(
    published: EditResponseSnapshot,
    classification: FileClassification,
) -> (Option<String>, Option<String>, FileClassification) {
    if let Some(snapshot) = published.snapshot {
        (Some(snapshot.tag.clone()), published.notice, classification)
    } else {
        (
            None,
            published
                .notice
                .or_else(|| Some("final tag unavailable; re-read before chaining".into())),
            FileClassification::AppliedTagUnavailable,
        )
    }
}

fn journal_existing_or_skip(
    ctx: &mut ExecuteContext<'_>,
    op_id: &str,
    path: &Path,
    _remove_file: bool,
    description: &str,
) -> Result<Option<String>, ()> {
    if !path_exists(path) {
        // Creating a brand-new path via PUT is out of v1; treat as no-op journal.
        return Ok(None);
    }
    match ctx
        .backups
        .snapshot_with_op(ctx.session, path, description, Some(op_id))
    {
        Ok(id) => Ok(id),
        Err(_) => Err(()),
    }
}

// ── Disk helpers ─────────────────────────────────────────────────────────────

fn path_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

fn baseline_matches(path: &Path, expected: &[u8]) -> bool {
    match call_places::read(path) {
        Ok(bytes) => bytes == expected,
        Err(error) if error.kind() == io::ErrorKind::NotFound => expected.is_empty(),
        Err(_) => false,
    }
}

fn ensure_parent_dirs(path: &Path) -> io::Result<()> {
    aft_base::held_entry::HeldEntry::create_folders_above(path)
}

/// Write the content of a file that a change of case just renamed to `path`,
/// with the access checks, temporary file and recovery of an ordinary edit.
/// Returns the write's warnings.
fn durable_write(path: &Path, bytes: &[u8], original: &[u8]) -> io::Result<Vec<String>> {
    crate::edit::atomic_write_renamed(path, bytes, original).map(|outcome| outcome.warnings)
}

// ── Outcome helpers ──────────────────────────────────────────────────────────

fn failed_outcome(
    path: &Path,
    requested: &str,
    role: FileRole,
    classification: FileClassification,
    remove_file: bool,
    warnings: Vec<String>,
) -> FileOutcome {
    FileOutcome {
        canonical_path: path.to_path_buf(),
        requested_path: requested.to_string(),
        role,
        classification,
        mutation_state: classification.mutation_state(),
        final_bytes: None,
        final_tag: None,
        affected: AffectedRegion::default(),
        warnings,
        format_skipped_reason: None,
        backup_id: None,
        remove_file,
        tag_notice: None,
    }
}

fn mv_failed_pair(
    mv: &PlannedMv,
    dest_class: FileClassification,
    source_class: FileClassification,
) -> Vec<FileOutcome> {
    vec![
        failed_outcome(
            &mv.dest_canonical,
            &mv.dest_requested,
            FileRole::MvDestination,
            dest_class,
            false,
            mv.warnings.clone(),
        ),
        failed_outcome(
            &mv.source_canonical,
            &mv.source_requested,
            FileRole::MvSource,
            source_class,
            false,
            Vec::new(),
        ),
    ]
}

fn not_attempted_for_step(step: &PlannedStep) -> Vec<FileOutcome> {
    match step {
        PlannedStep::Mutate(file) => vec![failed_outcome(
            &file.canonical_path,
            &file.requested_path,
            FileRole::Primary,
            FileClassification::NotAttempted,
            file.remove_file,
            Vec::new(),
        )],
        PlannedStep::Mv(mv) => mv_failed_pair(
            mv,
            FileClassification::NotAttempted,
            FileClassification::NotAttempted,
        ),
    }
}

fn fault_is(ctx: &ExecuteContext<'_>, want: ExecuteFault) -> bool {
    ctx.fault.as_ref() == Some(&want)
}

fn counts_toward_completion(file: &FileOutcome) -> bool {
    // Successful source removal is a companion row on an already-counted MV dest.
    !(file.role == FileRole::MvSource && file.classification.is_applied_star())
}

fn summary_counts(files: &[FileOutcome]) -> String {
    let primary: Vec<_> = files
        .iter()
        .filter(|file| counts_toward_completion(file))
        .collect();
    let applied = primary
        .iter()
        .filter(|file| file.classification.is_applied_star())
        .count();
    let total = primary.len();
    format!("{applied} of {total} files applied")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::{BackupPolicy, BackupSkippedReason};
    use crate::hashline::scan::scan_bytes;
    use crate::hashline::snapshot::{capture_taggable_read, ReadPublication, ReadSelection};
    use crate::hashline::syntax::{
        parse_address, resolve_address, resolve_snapshot, CutOperation, PutOperation, PutSource,
        RegisterRef, ResolvedAddress,
    };

    const SESSION: &str = "hashline-tx-test";

    fn whole_snapshot(bytes: &[u8]) -> Snapshot {
        scan_bytes(bytes)
    }

    fn put_text(address: &str, body: &[&str]) -> Operation {
        Operation::Put(PutOperation {
            address: parse_address(address).unwrap(),
            source: PutSource::Text(body.iter().map(|line| (*line).to_string()).collect()),
            line: 1,
        })
    }

    fn resolve_one(snapshot: &Snapshot, operation: &Operation) -> ResolvedOperation {
        let address = match operation.address() {
            Some(address) => resolve_address(address, snapshot).unwrap(),
            None => ResolvedAddress::WholeFile,
        };
        ResolvedOperation {
            operation_index: 0,
            address,
        }
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn backup_store(dir: &Path) -> BackupStore {
        let mut store = BackupStore::new();
        store.set_storage_dir(dir.to_path_buf());
        store
    }

    fn ctx<'a>(
        backups: &'a mut BackupStore,
        snapshots: &'a mut SnapshotStore,
        registers: &'a mut RegisterStore,
        fault: Option<ExecuteFault>,
    ) -> ExecuteContext<'a> {
        ExecuteContext {
            session: SESSION,
            backups,
            snapshots,
            registers,
            fault,
        }
    }

    #[test]
    fn last_moment_save_survives_hashline_write_and_rem() {
        use crate::edit::mutation::{lock_files, set_before_last_look};

        for remove_file in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let path = temp.path().join("file.txt");
            fs::write(&path, "old\n").unwrap();
            let _locks = lock_files(&[&path]);
            let mut backups = backup_store(&temp.path().join("backups"));
            let mut snapshots = SnapshotStore::new();
            let mut registers = RegisterStore::new();
            let mut execution = ctx(&mut backups, &mut snapshots, &mut registers, None);
            let plan = PlannedFile {
                canonical_path: path.clone(),
                requested_path: "file.txt".into(),
                baseline_bytes: b"old\n".to_vec(),
                final_bytes: if remove_file {
                    Vec::new()
                } else {
                    b"new\n".to_vec()
                },
                affected: AffectedRegion::default(),
                line_changes: Vec::new(),
                remove_file,
                warnings: Vec::new(),
                repair_layers: Vec::new(),
            };
            let saved = path.clone();
            set_before_last_look(
                &path,
                Some(std::sync::Arc::new(move || {
                    fs::write(&saved, "saved meanwhile\n").unwrap();
                })),
            );
            let mut journaled = false;
            let outcome = execute_mutate(
                0,
                plan,
                "last-moment",
                &mut journaled,
                &mut execution,
                false,
                None,
            );
            set_before_last_look(&path, None);
            assert_eq!(fs::read_to_string(&path).unwrap(), "saved meanwhile\n");
            assert!(matches!(
                outcome,
                StepExec::Stopped {
                    reason: "hashline_baseline_drift",
                    ..
                }
            ));
            assert!(!journaled);
            assert!(backups.try_history(SESSION, &path).unwrap().is_empty());
        }
    }

    fn section_put<'a>(
        path: &'a Path,
        requested: &'a str,
        baseline: &'a Baseline,
        snapshot: &'a Snapshot,
        ops: &'a [Operation],
        resolved: &'a [ResolvedOperation],
    ) -> TransactionSectionInput<'a> {
        TransactionSectionInput {
            canonical_path: path,
            requested_path: requested,
            baseline,
            snapshot,
            operations: ops,
            resolved,
            mv_destination: None,
        }
    }

    fn put_after_reads(
        selections: impl IntoIterator<Item = ReadSelection>,
    ) -> Result<Vec<u8>, HashlineRejection> {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("reread.txt");
        let original = b"one\ntwo\nthree\nfour\n";
        write_file(&path, original);

        let mut snapshots = SnapshotStore::new();
        let mut tag = None;
        for selection in selections {
            let publication =
                capture_taggable_read(&mut snapshots, &path, "reread.txt", selection).unwrap();
            let ReadPublication::Tagged { snapshot, .. } = publication else {
                panic!("fixture read must publish a tagged snapshot");
            };
            tag.get_or_insert(snapshot.tag);
        }

        let snapshot = resolve_snapshot(
            &mut snapshots,
            &path,
            tag.as_deref().expect("at least one read selection"),
        )?;
        let baseline = Baseline::from_bytes(original.to_vec());
        let operations = vec![put_text("2", &["TWO"])];
        let resolved = vec![resolve_one(&snapshot, &operations[0])];
        let sections = [section_put(
            &path,
            "reread.txt",
            &baseline,
            &snapshot,
            &operations,
            &resolved,
        )];
        let session_registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &session_registers)?;
        let mut backups = backup_store(&temp.path().join("backups"));
        let mut execution_registers = RegisterStore::new();
        let mut execution = ctx(&mut backups, &mut snapshots, &mut execution_registers, None);
        let envelope = execute_transaction(plan, &mut execution);
        assert!(envelope.success);
        assert!(envelope.complete);
        Ok(fs::read(path).unwrap())
    }

    #[cfg(unix)]
    #[test]
    fn hashline_edit_keeps_backslash_and_directory_result_paths_distinct() {
        use crate::hashline::integration::{
            display_files_from_envelope, hashline_preflight, render_mutation_response,
            MutationRenderInput, TransportKind,
        };
        use crate::hashline::syntax::{parse_hashline_patch, resolve_patch_sections};

        for absolute in [true, false] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let original = b"one\ntwo\nthree\n";
            let names = [r"u\e.txt", "u/e.txt"];
            let mut snapshots = SnapshotStore::new();
            let mut patch = String::new();
            let mut baselines = Vec::new();

            for (name, replacement) in names.into_iter().zip(["first", "second"]) {
                let path = root.join(name);
                write_file(&path, original);
                let requested = if absolute {
                    path.to_str().unwrap()
                } else {
                    name
                };
                let publication = capture_taggable_read(
                    &mut snapshots,
                    &path,
                    requested,
                    ReadSelection::WholeFile,
                )
                .unwrap();
                let ReadPublication::Tagged { snapshot, .. } = publication else {
                    panic!("fixture read must publish a tagged snapshot");
                };
                patch.push_str(&format!(
                    "[{requested}#{}]\nPUT 1:\n+{replacement}\n",
                    snapshot.tag
                ));
                baselines.push((requested.to_owned(), original.to_vec()));
            }

            let preflight = hashline_preflight(&patch, Some(&root)).unwrap();
            assert_eq!(preflight.affected_rel_paths, names);

            let patch = parse_hashline_patch(&patch).unwrap();
            let resolved =
                resolve_patch_sections(&mut snapshots, &patch, |path| Ok(root.join(path))).unwrap();
            let baseline = Baseline::from_bytes(original.to_vec());
            let sections = resolved
                .iter()
                .map(|section| {
                    let parsed = &patch.sections[section.section_index];
                    section_put(
                        &section.canonical_path,
                        &parsed.header.requested_path,
                        &baseline,
                        &section.snapshot,
                        &parsed.operations,
                        &section.operations,
                    )
                })
                .collect::<Vec<_>>();
            let mut backups = backup_store(&root.join("backups"));
            let mut registers = RegisterStore::new();
            let plan = plan_transaction(&sections, &registers).unwrap();
            let envelope = execute_transaction(
                plan,
                &mut ctx(&mut backups, &mut snapshots, &mut registers, None),
            );
            assert!(envelope.complete, "{envelope:?}");
            assert_eq!(
                fs::read(root.join(names[0])).unwrap(),
                b"first\ntwo\nthree\n"
            );
            assert_eq!(
                fs::read(root.join(names[1])).unwrap(),
                b"second\ntwo\nthree\n"
            );

            let display = display_files_from_envelope(&envelope, &baselines);
            let payload = render_mutation_response(MutationRenderInput {
                envelope: &envelope,
                display_files: &display,
                project_root: Some(&root),
                transport: TransportKind::Pi,
            });
            let files = payload["metadata"]["files"].as_array().unwrap();
            assert_eq!(files.len(), names.len());
            for (file, name) in files.iter().zip(names) {
                assert_eq!(file["relativePath"], name);
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn hashline_edit_preserves_existing_unix_file_modes() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        for (name, mode) in [("secret.txt", 0o600), ("script.sh", 0o755)] {
            let path = temp.path().join(name);
            let original = b"one\ntwo\n";
            write_file(&path, original);
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();

            let mut snapshots = SnapshotStore::new();
            let publication =
                capture_taggable_read(&mut snapshots, &path, name, ReadSelection::WholeFile)
                    .unwrap();
            let ReadPublication::Tagged { snapshot, .. } = publication else {
                panic!("fixture read must publish a tagged snapshot");
            };
            let baseline = Baseline::from_bytes(original.to_vec());
            let operations = vec![put_text("2", &["TWO"])];
            let resolved = vec![resolve_one(&snapshot, &operations[0])];
            let sections = [section_put(
                &path,
                name,
                &baseline,
                &snapshot,
                &operations,
                &resolved,
            )];
            let mut backups = backup_store(&temp.path().join("backups"));
            let mut registers = RegisterStore::new();
            let plan = plan_transaction(&sections, &registers).unwrap();
            let envelope = {
                let mut execution = ctx(&mut backups, &mut snapshots, &mut registers, None);
                execute_transaction(plan, &mut execution)
            };

            assert!(envelope.success, "hashline edit failed for {name}");
            assert_eq!(fs::read(&path).unwrap(), b"one\nTWO\n");
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o7777,
                mode
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn hashline_temp_symlink_is_not_followed() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("target.txt");
        let sentinel = temp.path().join("sentinel.txt");
        let old_temp = temp.path().join(".aft-hashline-target.txt.tmp");
        write_file(&target, b"old target");
        write_file(&sentinel, b"keep sentinel");
        symlink(&sentinel, &old_temp).unwrap();

        durable_write(&target, b"new target", b"old target").unwrap();

        assert_eq!(fs::read(&sentinel).unwrap(), b"keep sentinel");
        assert_eq!(fs::read(&target).unwrap(), b"new target");
        assert!(fs::symlink_metadata(old_temp)
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[test]
    fn failed_transaction_preserves_baseline_for_reread_then_edit() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("after-failure.py");
        let original = (1..=130)
            .map(|line| format!("line_{line} = {line}\n"))
            .collect::<String>();
        write_file(&path, original.as_bytes());

        let mut snapshots = SnapshotStore::new();
        let publication = capture_taggable_read(
            &mut snapshots,
            &path,
            "after-failure.py",
            ReadSelection::WholeFile,
        )
        .unwrap();
        let ReadPublication::Tagged { snapshot, .. } = publication else {
            panic!("fixture read must publish a tagged snapshot");
        };
        let tag = snapshot.tag.clone();
        let baseline = Baseline::from_bytes(original.as_bytes().to_vec());
        let operations = vec![put_text("16", &["line_16 = 160"])];
        let resolved = vec![resolve_one(&snapshot, &operations[0])];
        let sections = [section_put(
            &path,
            "after-failure.py",
            &baseline,
            &snapshot,
            &operations,
            &resolved,
        )];
        let mut backups = backup_store(&temp.path().join("backups"));
        let mut registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();
        let failed = {
            let mut execution = ctx(
                &mut backups,
                &mut snapshots,
                &mut registers,
                Some(ExecuteFault::Write { step: 0 }),
            );
            execute_transaction(plan, &mut execution)
        };
        assert!(!failed.success);
        assert_eq!(fs::read(&path).unwrap(), original.as_bytes());
        assert!(snapshots
            .lookup(&path, &tag)
            .expect("failed apply must preserve the baseline snapshot")
            .is_seen(16));

        let reread = capture_taggable_read(
            &mut snapshots,
            &path,
            "after-failure.py",
            ReadSelection::WholeFile,
        )
        .unwrap();
        let ReadPublication::Tagged {
            snapshot: reread_snapshot,
            ..
        } = reread
        else {
            panic!("reread must publish a tagged snapshot");
        };
        assert_eq!(reread_snapshot.tag, tag);
        let next_baseline = Baseline::from_bytes(original.as_bytes().to_vec());
        let next_operations = vec![put_text("16", &["line_16 = 160"])];
        let next_resolved = vec![resolve_one(&reread_snapshot, &next_operations[0])];
        let next_sections = [section_put(
            &path,
            "after-failure.py",
            &next_baseline,
            &reread_snapshot,
            &next_operations,
            &next_resolved,
        )];
        let next_plan = plan_transaction(&next_sections, &registers).unwrap();
        let applied = {
            let mut execution = ctx(&mut backups, &mut snapshots, &mut registers, None);
            execute_transaction(next_plan, &mut execution)
        };
        assert!(applied.success);
        assert!(applied.complete);
        assert_eq!(
            fs::read_to_string(path).unwrap().lines().nth(15),
            Some("line_16 = 160")
        );
    }

    #[test]
    fn two_ranged_reads_of_one_version_then_put_applies() {
        let bytes = put_after_reads([ReadSelection::range(1, 2), ReadSelection::range(3, 4)])
            .expect("same-version ranged reads must resolve");
        assert_eq!(bytes, b"one\nTWO\nthree\nfour\n");
    }

    #[test]
    fn ranged_then_whole_read_of_one_version_then_put_applies() {
        let bytes = put_after_reads([ReadSelection::range(2, 2), ReadSelection::WholeFile])
            .expect("same-version ranged and whole reads must resolve");
        assert_eq!(bytes, b"one\nTWO\nthree\nfour\n");
    }

    #[test]
    fn second_read_without_intervening_mutation_does_not_enter_refusal_loop() {
        let bytes = put_after_reads([ReadSelection::range(1, 1), ReadSelection::range(2, 2)])
            .expect("a second read of unchanged content must leave the tag editable");
        assert_eq!(bytes, b"one\nTWO\nthree\nfour\n");
    }

    /// A8: Phase 1 is mutation-free; Phase 2 is patch-ordered with honest envelopes.
    #[test]
    fn a8_phase1_mutation_free_and_phase2_ordered() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a.txt");
        let b = temp.path().join("b.txt");
        write_file(&a, b"alpha\n");
        write_file(&b, b"beta\n");
        let bytes_a = fs::read(&a).unwrap();
        let bytes_b = fs::read(&b).unwrap();
        let snap_a = whole_snapshot(&bytes_a);
        let snap_b = whole_snapshot(&bytes_b);
        let base_a = Baseline::from_bytes(bytes_a.clone());
        let base_b = Baseline::from_bytes(bytes_b.clone());
        let ops_a = vec![put_text("1", &["ALPHA"])];
        let ops_b = vec![put_text("1", &["BETA"])];
        let res_a = vec![resolve_one(&snap_a, &ops_a[0])];
        let res_b = vec![resolve_one(&snap_b, &ops_b[0])];
        let sections = [
            section_put(&a, "a.txt", &base_a, &snap_a, &ops_a, &res_a),
            section_put(&b, "b.txt", &base_b, &snap_b, &ops_b, &res_b),
        ];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).expect("phase1");
        // Phase 1 left disk untouched.
        assert_eq!(fs::read(&a).unwrap(), b"alpha\n");
        assert_eq!(fs::read(&b).unwrap(), b"beta\n");
        assert_eq!(plan.steps.len(), 2);

        let backup_dir = temp.path().join("backups");
        let mut backups = backup_store(&backup_dir);
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(&mut backups, &mut snapshots, &mut session_regs, None);
        let envelope = execute_transaction(plan, &mut exec);
        assert!(envelope.success);
        assert!(envelope.complete);
        assert!(envelope.op_id.is_some());
        assert_eq!(envelope.files.len(), 2);
        assert_eq!(envelope.files[0].requested_path, "a.txt");
        assert_eq!(envelope.files[1].requested_path, "b.txt");
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::Applied
        );
        assert_eq!(envelope.files[0].mutation_state, MutationState::Applied);
        assert_eq!(fs::read(&a).unwrap(), b"ALPHA\n");
        assert_eq!(fs::read(&b).unwrap(), b"BETA\n");
        assert!(envelope.summary_text.contains("2 of 2 files applied"));

        // One real aft_safety undo restores both files under the shared op_id.
        let op_id = envelope.op_id.clone().unwrap();
        let restored = backups.restore_last_operation(SESSION).unwrap();
        assert_eq!(restored.op_id, op_id);
        assert_eq!(fs::read(&a).unwrap(), b"alpha\n");
        assert_eq!(fs::read(&b).unwrap(), b"beta\n");
    }

    /// A8: all-failed Phase 2 returns success:false with the complete envelope.
    #[test]
    fn a8_all_failed_emits_success_false_with_envelope() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a.txt");
        let b = temp.path().join("b.txt");
        write_file(&a, b"a\n");
        write_file(&b, b"b\n");
        let bytes_a = fs::read(&a).unwrap();
        let bytes_b = fs::read(&b).unwrap();
        let snap_a = whole_snapshot(&bytes_a);
        let snap_b = whole_snapshot(&bytes_b);
        let base_a = Baseline::from_bytes(bytes_a);
        let base_b = Baseline::from_bytes(bytes_b);
        let ops_a = vec![put_text("1", &["A"])];
        let ops_b = vec![put_text("1", &["B"])];
        let res_a = vec![resolve_one(&snap_a, &ops_a[0])];
        let res_b = vec![resolve_one(&snap_b, &ops_b[0])];
        let sections = [
            section_put(&a, "a.txt", &base_a, &snap_a, &ops_a, &res_a),
            section_put(&b, "b.txt", &base_b, &snap_b, &ops_b, &res_b),
        ];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();

        let mut backups = backup_store(&temp.path().join("backups"));
        backups
            .snapshot_with_op(SESSION, &a, "prior edit", Some("prior-op"))
            .unwrap();
        write_file(&a, b"external\n");
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(&mut backups, &mut snapshots, &mut session_regs, None);
        let envelope = execute_transaction(plan, &mut exec);
        assert!(!envelope.success);
        assert!(!envelope.complete);
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::FailedBaselineDrift
        );
        assert_eq!(envelope.files[0].mutation_state, MutationState::Unmutated);
        assert_eq!(
            envelope.files[1].classification,
            FileClassification::NotAttempted
        );
        assert_eq!(envelope.files[1].mutation_state, MutationState::Unmutated);
        assert_eq!(envelope.stop_reason, Some("hashline_baseline_drift"));
        assert!(envelope.summary_text.starts_with("0 of 2 files applied"));
        assert_eq!(fs::read(&a).unwrap(), b"external\n");
        assert_eq!(fs::read(&b).unwrap(), b"b\n");
        assert_eq!(
            backups.restore_last_operation(SESSION).unwrap().op_id,
            "prior-op"
        );
        assert!(envelope.op_id.is_none());
        assert_eq!(fs::read(&a).unwrap(), b"a\n");
    }

    /// A8: partial failure keeps earlier applications under a shared op_id.
    #[test]
    fn a8_partial_failure_keeps_prior_under_shared_op_id() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a.txt");
        let b = temp.path().join("b.txt");
        write_file(&a, b"a\n");
        write_file(&b, b"b\n");
        let bytes_a = fs::read(&a).unwrap();
        let bytes_b = fs::read(&b).unwrap();
        let snap_a = whole_snapshot(&bytes_a);
        let snap_b = whole_snapshot(&bytes_b);
        let base_a = Baseline::from_bytes(bytes_a);
        let base_b = Baseline::from_bytes(bytes_b);
        let ops_a = vec![put_text("1", &["A"])];
        let ops_b = vec![put_text("1", &["B"])];
        let res_a = vec![resolve_one(&snap_a, &ops_a[0])];
        let res_b = vec![resolve_one(&snap_b, &ops_b[0])];
        let sections = [
            section_put(&a, "a.txt", &base_a, &snap_a, &ops_a, &res_a),
            section_put(&b, "b.txt", &base_b, &snap_b, &ops_b, &res_b),
        ];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();

        let mut backups = backup_store(&temp.path().join("backups"));
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(
            &mut backups,
            &mut snapshots,
            &mut session_regs,
            Some(ExecuteFault::Write { step: 1 }),
        );
        let envelope = execute_transaction(plan, &mut exec);
        assert!(envelope.success);
        assert!(!envelope.complete);
        assert!(envelope.op_id.is_some());
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::Applied
        );
        assert_eq!(
            envelope.files[1].classification,
            FileClassification::FailedWrite
        );
        assert_eq!(
            envelope.files[1].mutation_state,
            MutationState::UnknownPossiblyMutated
        );
        assert_eq!(fs::read(&a).unwrap(), b"A\n");
        assert_eq!(fs::read(&b).unwrap(), b"b\n");

        let op_id = envelope.op_id.unwrap();
        let restored = backups.restore_last_operation(SESSION).unwrap();
        assert_eq!(restored.op_id, op_id);
        assert_eq!(fs::read(&a).unwrap(), b"a\n");
    }

    #[test]
    fn mv_to_new_destination_is_undoable() {
        move_and_undo(true);
    }

    #[test]
    fn undo_keeps_the_only_copy_after_an_mv_without_a_source_backup() {
        move_and_undo(false);
    }

    fn move_and_undo(source_backed: bool) {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src.txt");
        let new_dest = temp.path().join("new_dest.txt");
        write_file(&src, b"move-me\n");
        let bytes = fs::read(&src).unwrap();
        let snap = whole_snapshot(&bytes);
        let base = Baseline::from_bytes(bytes.clone());
        let ops = vec![Operation::Mv(MvOperation {
            destination: "new_dest.txt".into(),
            line: 1,
        })];
        // MV has no address; resolved slot is WholeFile.
        let resolved = vec![ResolvedOperation {
            operation_index: 0,
            address: ResolvedAddress::WholeFile,
        }];
        let sections = [TransactionSectionInput {
            canonical_path: &src,
            requested_path: "src.txt",
            baseline: &base,
            snapshot: &snap,
            operations: &ops,
            resolved: &resolved,
            mv_destination: Some(MvDestinationInput::observe(
                &src,
                &new_dest,
                None,
                "new_dest.txt",
            )),
        }];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();
        let mut backups = backup_store(&temp.path().join("backups"));
        if !source_backed {
            backups.set_policy(crate::backup::BackupPolicy {
                max_file_size: Some(bytes.len() as u64 - 1),
                ..Default::default()
            });
        }
        let mut snapshots = SnapshotStore::new();
        // Seed a source snapshot so invalidation is observable.
        snapshots.publish(&src, snap.clone());
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(&mut backups, &mut snapshots, &mut session_regs, None);
        let envelope = execute_transaction(plan, &mut exec);
        assert!(envelope.success && envelope.complete);
        assert_eq!(envelope.files[0].role, FileRole::MvDestination);
        assert_eq!(envelope.files[1].role, FileRole::MvSource);
        assert!(envelope.files[0].final_tag.is_some());
        assert!(envelope.files[1].remove_file);
        assert_eq!(fs::read(&new_dest).unwrap(), b"move-me\n");
        assert!(!src.exists());
        // Source snapshots cleared without eviction history.
        assert!(snapshots.lookup(&src, &snap.tag).is_err());

        if !source_backed {
            backups.record_post_mutation_states();
            assert!(backups.restore_last_operation(SESSION).is_err());
            assert_eq!(fs::read(&new_dest).unwrap(), b"move-me\n");
            return;
        }
        let op_id = envelope.op_id.unwrap();
        backups.record_post_mutation_states();
        let restored = backups.restore_last_operation(SESSION).unwrap();
        assert_eq!(restored.op_id, op_id);
        assert_eq!(fs::read(&src).unwrap(), b"move-me\n");
        assert!(!new_dest.exists(), "created destination removed on undo");
    }

    #[test]
    fn mv_refuses_occupied_destination_during_planning() {
        let temp = tempfile::tempdir().unwrap();
        let src2 = temp.path().join("src2.txt");
        let dest2 = temp.path().join("dest2.txt");
        write_file(&src2, b"from\n");
        write_file(&dest2, b"old-dest\n");
        let bytes2 = fs::read(&src2).unwrap();
        let snap2 = whole_snapshot(&bytes2);
        let base2 = Baseline::from_bytes(bytes2);
        let ops2 = vec![Operation::Mv(MvOperation {
            destination: "dest2.txt".into(),
            line: 1,
        })];
        let resolved2 = vec![ResolvedOperation {
            operation_index: 0,
            address: ResolvedAddress::WholeFile,
        }];
        let sections2 = [TransactionSectionInput {
            canonical_path: &src2,
            requested_path: "src2.txt",
            baseline: &base2,
            snapshot: &snap2,
            operations: &ops2,
            resolved: &resolved2,
            mv_destination: Some(MvDestinationInput::observe(
                &src2,
                &dest2,
                None,
                "dest2.txt",
            )),
        }];
        let refusal = plan_transaction(&sections2, &RegisterStore::new()).unwrap_err();
        assert_eq!(refusal.message, "edit: MV destination already exists: dest2.txt. Nothing was changed; remove it first with REM if you mean to replace it.");
        assert_eq!(fs::read(&src2).unwrap(), b"from\n");
        assert_eq!(fs::read(&dest2).unwrap(), b"old-dest\n");
    }

    fn plan_mv_to_absent_destination(source: &Path, dest: &Path) -> TransactionPlan {
        let bytes = fs::read(source).unwrap();
        let snapshot = whole_snapshot(&bytes);
        let baseline = Baseline::from_bytes(bytes);
        let operation = Operation::Mv(MvOperation {
            destination: "dest.txt".into(),
            line: 1,
        });
        let resolved = resolve_one(&snapshot, &operation);
        let sections = [TransactionSectionInput {
            canonical_path: source,
            requested_path: "src.txt",
            baseline: &baseline,
            snapshot: &snapshot,
            operations: &[operation],
            resolved: &[resolved],
            mv_destination: Some(MvDestinationInput::observe(source, dest, None, "dest.txt")),
        }];
        plan_transaction(&sections, &RegisterStore::new()).unwrap()
    }

    /// Undo puts the removed file back over the moved one. When the moved file's
    /// own backup is gone, it is the only copy and must be saved first.
    #[test]
    fn undo_of_a_move_over_a_removed_file_saves_the_only_copy() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src.txt");
        let dest = temp.path().join("dest.txt");
        write_file(&source, b"moved\n");
        write_file(&dest, b"removed\n");
        let snapshots = [b"removed\n".as_slice(), b"moved\n".as_slice()].map(whole_snapshot);
        let baselines = [b"removed\n".to_vec(), b"moved\n".to_vec()].map(Baseline::from_bytes);
        let operations = [
            Operation::Rem(crate::hashline::syntax::RemOperation { line: 1 }),
            Operation::Mv(MvOperation {
                destination: "dest.txt".into(),
                line: 2,
            }),
        ];
        let resolved = [0, 1].map(|index| resolve_one(&snapshots[index], &operations[index]));
        let sections = [
            section_put(
                &dest,
                "dest.txt",
                &baselines[0],
                &snapshots[0],
                &operations[..1],
                &resolved[..1],
            ),
            TransactionSectionInput {
                mv_destination: Some(MvDestinationInput::observe(
                    &source, &dest, None, "dest.txt",
                )),
                ..section_put(
                    &source,
                    "src.txt",
                    &baselines[1],
                    &snapshots[1],
                    &operations[1..],
                    &resolved[1..],
                )
            },
        ];
        let plan = plan_transaction(&sections, &RegisterStore::new()).unwrap();
        let mut backups = backup_store(&temp.path().join("backups"));
        backups.set_policy(BackupPolicy {
            max_depth: 1,
            ..BackupPolicy::default()
        });
        let result = execute_transaction(
            plan,
            &mut ctx(
                &mut backups,
                &mut SnapshotStore::new(),
                &mut RegisterStore::new(),
                None,
            ),
        );
        assert!(result.success, "{:?}", result.stop_reason);
        backups.finish_undo_steps();
        assert_eq!(fs::read(&dest).unwrap(), b"moved\n");

        // A new file at the old path pushes the moved file's backup out.
        write_file(&source, b"unrelated\n");
        backups
            .snapshot_with_op(SESSION, &source, "later edit", Some("later"))
            .unwrap()
            .unwrap();
        backups.finish_undo_steps();
        assert_eq!(
            backups.restore_last_operation(SESSION).unwrap().op_id,
            "later"
        );
        fs::remove_file(&source).unwrap();

        let mut saved = Vec::new();
        let undone = backups
            .restore_last_operation_preserving(SESSION, &mut |paths| {
                saved.extend(paths.iter().map(|path| fs::read(path).unwrap()));
                Ok("saved".into())
            })
            .unwrap();
        assert_eq!(Some(undone.op_id), result.op_id);
        assert_eq!(saved, [b"moved\n"]);
        assert_eq!(fs::read(&dest).unwrap(), b"removed\n");
    }

    #[test]
    fn mv_refuses_destination_created_after_planning() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src.txt");
        let dest = temp.path().join("dest.txt");
        write_file(&source, b"source\n");
        let plan = plan_mv_to_absent_destination(&source, &dest);
        write_file(&dest, b"independent work\n");
        let mut backups = backup_store(&temp.path().join("backups"));

        let result = execute_transaction(
            plan,
            &mut ctx(
                &mut backups,
                &mut SnapshotStore::new(),
                &mut RegisterStore::new(),
                None,
            ),
        );
        assert_eq!(result.stop_reason, Some("hashline_baseline_drift"));
        assert!(result.op_id.is_none());
        assert!(backups.try_history(SESSION, &dest).unwrap().is_empty());
        assert_eq!(fs::read(&source).unwrap(), b"source\n");
        assert_eq!(fs::read(&dest).unwrap(), b"independent work\n");
    }

    #[test]
    fn mv_noop_stop_leaves_previous_undo_on_top() {
        for fault in [
            ExecuteFault::BaselineDrift { step: 0 },
            ExecuteFault::Write { step: 0 },
        ] {
            let temp = tempfile::tempdir().unwrap();
            let source = temp.path().join("src.txt");
            let dest = temp.path().join("dest.txt");
            let previous = temp.path().join("previous.txt");
            write_file(&source, b"source\n");
            write_file(&previous, b"before\n");
            let plan = plan_mv_to_absent_destination(&source, &dest);
            let mut backups = backup_store(&temp.path().join("backups"));
            assert!(backups
                .snapshot_with_op(SESSION, &previous, "previous edit", Some("previous-op"))
                .unwrap()
                .is_some());
            write_file(&previous, b"after\n");

            let result = execute_transaction(
                plan,
                &mut ctx(
                    &mut backups,
                    &mut SnapshotStore::new(),
                    &mut RegisterStore::new(),
                    Some(fault.clone()),
                ),
            );
            assert!(!result.success, "{fault:?}");
            assert!(result.op_id.is_none(), "{fault:?}: {:?}", result.op_id);
            assert!(backups.try_history(SESSION, &source).unwrap().is_empty());
            assert!(backups.try_history(SESSION, &dest).unwrap().is_empty());
            backups.record_post_mutation_states();
            let undo = backups.restore_last_operation(SESSION).unwrap();
            assert_eq!(undo.op_id, "previous-op");
            assert_eq!(fs::read(&previous).unwrap(), b"before\n");
            assert_eq!(fs::read(&source).unwrap(), b"source\n");
            assert!(!dest.exists());
        }
    }

    #[test]
    fn hashline_mv_case_only_failed_byte_restore_is_undoable() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src.txt");
        let dest = temp.path().join("SRC.txt");
        let link = temp.path().join("link.txt");
        let original = b"source\n";
        write_file(&source, original);
        if !dest.exists() {
            assert!(
                std::env::var_os("AFT_REQUIRE_CASE_INSENSITIVE_TEST_VOLUME").is_none(),
                "test volume must be case insensitive"
            );
            return;
        }
        fs::hard_link(&source, &link).unwrap();
        let snapshot = whole_snapshot(original);
        let baseline = Baseline::from_bytes(original.to_vec());
        let operations = [
            put_text("1", &["replacement"]),
            Operation::Mv(MvOperation {
                destination: "SRC.txt".into(),
                line: 2,
            }),
        ];
        let resolved = [
            resolve_one(&snapshot, &operations[0]),
            ResolvedOperation {
                operation_index: 1,
                address: ResolvedAddress::WholeFile,
            },
        ];
        let sections = [TransactionSectionInput {
            canonical_path: &source,
            requested_path: "src.txt",
            baseline: &baseline,
            snapshot: &snapshot,
            operations: &operations,
            resolved: &resolved,
            mv_destination: Some(MvDestinationInput::observe(
                &source,
                &source,
                Some(&dest),
                "SRC.txt",
            )),
        }];
        let plan = plan_transaction(&sections, &RegisterStore::new()).unwrap();
        let mut backups = backup_store(&temp.path().join("backups"));
        let result = execute_transaction(
            plan,
            &mut ctx(
                &mut backups,
                &mut SnapshotStore::new(),
                &mut RegisterStore::new(),
                Some(ExecuteFault::CaseOnlyWriteAndRestore { step: 0 }),
            ),
        );

        assert_eq!(result.stop_reason, Some("failed_write"));
        assert!(fs::read_dir(temp.path())
            .unwrap()
            .any(|entry| entry.unwrap().file_name() == "src.txt"));
        assert_eq!(fs::read(&source).unwrap(), b"partial");
        assert_eq!(fs::read(&link).unwrap(), b"partial");
        let op_id = result.op_id.expect("undo must remain available");
        backups.record_post_mutation_states();
        assert_eq!(
            backups.restore_last_operation(SESSION).unwrap().op_id,
            op_id
        );
        assert_eq!(fs::read(&source).unwrap(), original);
        assert_eq!(fs::read(&link).unwrap(), original);
    }

    /// A8: failed source unlink leaves destination applied under shared op_id.
    #[test]
    fn a8_mv_source_unlink_failure_is_partial_mv() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src.txt");
        let dest = temp.path().join("dest.txt");
        write_file(&src, b"body\n");
        let bytes = fs::read(&src).unwrap();
        let snap = whole_snapshot(&bytes);
        let base = Baseline::from_bytes(bytes);
        let ops = vec![Operation::Mv(MvOperation {
            destination: "dest.txt".into(),
            line: 1,
        })];
        let resolved = vec![ResolvedOperation {
            operation_index: 0,
            address: ResolvedAddress::WholeFile,
        }];
        let sections = [TransactionSectionInput {
            canonical_path: &src,
            requested_path: "src.txt",
            baseline: &base,
            snapshot: &snap,
            operations: &ops,
            resolved: &resolved,
            mv_destination: Some(MvDestinationInput::observe(&src, &dest, None, "dest.txt")),
        }];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();
        let mut backups = backup_store(&temp.path().join("backups"));
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(
            &mut backups,
            &mut snapshots,
            &mut session_regs,
            Some(ExecuteFault::SourceUnlink { step: 0 }),
        );
        let envelope = execute_transaction(plan, &mut exec);
        assert!(envelope.success);
        assert!(!envelope.complete);
        assert!(envelope.op_id.is_some());
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::Applied
        );
        assert_eq!(
            envelope.files[1].classification,
            FileClassification::FailedSourceUnlink
        );
        assert_eq!(envelope.files[1].mutation_state, MutationState::PartialMv);
        assert_eq!(fs::read(&dest).unwrap(), b"body\n");
        assert!(src.exists(), "source remains after unlink failure");
    }

    #[test]
    fn a_source_saved_during_its_move_is_kept() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("src.txt");
        let dest = temp.path().join("dest.txt");
        write_file(&src, b"body\n");
        let bytes = fs::read(&src).unwrap();
        let snapshot = whole_snapshot(&bytes);
        let baseline = Baseline::from_bytes(bytes);
        let operations = [Operation::Mv(MvOperation {
            destination: "dest.txt".into(),
            line: 1,
        })];
        let resolved = [ResolvedOperation {
            operation_index: 0,
            address: ResolvedAddress::WholeFile,
        }];
        let sections = [TransactionSectionInput {
            canonical_path: &src,
            requested_path: "src.txt",
            baseline: &baseline,
            snapshot: &snapshot,
            operations: &operations,
            resolved: &resolved,
            mv_destination: Some(MvDestinationInput::observe(&src, &dest, None, "dest.txt")),
        }];
        let plan = plan_transaction(&sections, &RegisterStore::new()).unwrap();
        let mut backups = backup_store(&temp.path().join("backups"));
        let saved = src.clone();
        crate::edit::mutation::set_before_check(
            &src,
            Some(std::sync::Arc::new(move || {
                fs::write(&saved, "saved during the move").unwrap();
            })),
        );
        let envelope = execute_transaction(
            plan,
            &mut ctx(
                &mut backups,
                &mut SnapshotStore::new(),
                &mut RegisterStore::new(),
                None,
            ),
        );
        crate::edit::mutation::set_before_check(&src, None);

        assert_eq!(fs::read(&src).unwrap(), b"saved during the move");
        assert_eq!(fs::read(&dest).unwrap(), b"body\n");
        assert!(!envelope.complete);
        assert_eq!(envelope.stop_reason, Some("failed_source_unlink"));
        let source = &envelope.files[1];
        assert_eq!(
            source.classification,
            FileClassification::FailedSourceUnlink
        );
        assert!(source
            .tag_notice
            .as_deref()
            .unwrap()
            .starts_with("destination written; the source was saved during the move"));
    }

    /// A8: registers commit only when every planned primary file is applied*.
    #[test]
    fn a8_register_commit_only_when_all_applied() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a.txt");
        write_file(&a, b"one\ntwo\n");
        let bytes = fs::read(&a).unwrap();
        let snap = whole_snapshot(&bytes);
        let base = Baseline::from_bytes(bytes);
        let ops = vec![Operation::Cut(crate::hashline::syntax::CutOperation {
            address: parse_address("1").unwrap(),
            register: Some(RegisterRef::Named("clip".into())),
            line: 1,
        })];
        let resolved = vec![resolve_one(&snap, &ops[0])];
        let sections = [section_put(&a, "a.txt", &base, &snap, &ops, &resolved)];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();

        let mut backups = backup_store(&temp.path().join("backups"));
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(&mut backups, &mut snapshots, &mut session_regs, None);
        let envelope = execute_transaction(plan, &mut exec);
        assert!(envelope.registers_committed);
        assert_eq!(
            session_regs.get(&RegisterRef::Named("clip".into())),
            Some(["one".to_string()].as_slice())
        );

        // Failure path discards staged captures.
        write_file(&a, b"one\ntwo\n");
        let plan2 = plan_transaction(&sections, &RegisterStore::new()).unwrap();
        let mut session_regs2 = RegisterStore::new();
        let mut exec2 = ctx(
            &mut backups,
            &mut snapshots,
            &mut session_regs2,
            Some(ExecuteFault::Write { step: 0 }),
        );
        let envelope2 = execute_transaction(plan2, &mut exec2);
        assert!(!envelope2.registers_committed);
        assert!(session_regs2
            .get(&RegisterRef::Named("clip".into()))
            .is_none());
    }

    /// A8: applied_with_validation_failure and applied_tag_unavailable.
    #[test]
    fn a8_applied_star_variants() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("v.txt");
        write_file(&path, b"x\n");
        let bytes = fs::read(&path).unwrap();
        let snap = whole_snapshot(&bytes);
        let base = Baseline::from_bytes(bytes);
        let ops = vec![put_text("1", &["Y"])];
        let resolved = vec![resolve_one(&snap, &ops[0])];
        let sections = [section_put(&path, "v.txt", &base, &snap, &ops, &resolved)];
        let registers = RegisterStore::new();

        let mut backups = backup_store(&temp.path().join("backups"));
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();
        let mut exec = ctx(
            &mut backups,
            &mut snapshots,
            &mut session_regs,
            Some(ExecuteFault::ValidationFailure { step: 0 }),
        );
        let envelope = execute_transaction(plan, &mut exec);
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::AppliedWithValidationFailure
        );
        assert_eq!(fs::read(&path).unwrap(), b"Y\n");

        write_file(&path, b"x\n");
        let bytes = fs::read(&path).unwrap();
        let snap = whole_snapshot(&bytes);
        let base = Baseline::from_bytes(bytes);
        let sections = [section_put(&path, "v.txt", &base, &snap, &ops, &resolved)];
        let plan = plan_transaction(&sections, &registers).unwrap();
        let mut exec = ctx(
            &mut backups,
            &mut snapshots,
            &mut session_regs,
            Some(ExecuteFault::FinalTagUnavailable { step: 0 }),
        );
        let envelope = execute_transaction(plan, &mut exec);
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::AppliedTagUnavailable
        );
        assert!(envelope.files[0].final_tag.is_none());
        assert!(envelope.files[0].tag_notice.is_some());
    }

    /// A10: preview mutates nothing — files, snapshots, backups, registers, op_id.
    #[test]
    fn a10_preview_mutates_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("p.txt");
        let dest = temp.path().join("p-dest.txt");
        write_file(&path, b"preview\n");
        let bytes = fs::read(&path).unwrap();
        let snap = whole_snapshot(&bytes);
        let base = Baseline::from_bytes(bytes.clone());
        let ops = vec![
            put_text("1", &["PREVIEWED"]),
            Operation::Mv(MvOperation {
                destination: "p-dest.txt".into(),
                line: 2,
            }),
        ];
        let resolved = vec![
            resolve_one(&snap, &ops[0]),
            ResolvedOperation {
                operation_index: 1,
                address: ResolvedAddress::WholeFile,
            },
        ];
        let sections = [TransactionSectionInput {
            canonical_path: &path,
            requested_path: "p.txt",
            baseline: &base,
            snapshot: &snap,
            operations: &ops,
            resolved: &resolved,
            mv_destination: Some(MvDestinationInput::observe(
                &path,
                &dest,
                None,
                "p-dest.txt",
            )),
        }];
        let mut registers = RegisterStore::new();
        // Seed a register so we can prove preview does not commit staged captures.
        {
            let mut staged = registers.stage();
            staged
                .capture(RegisterRef::Named("keep".into()), vec!["seed".into()])
                .unwrap();
            registers.commit(staged);
        }
        let plan = plan_transaction(&sections, &registers).unwrap();
        let before_reg = registers
            .get(&RegisterRef::Named("keep".into()))
            .map(|lines| lines.to_vec());

        let backups = backup_store(&temp.path().join("backups"));
        let tracked_before = backups.tracked_files(SESSION).unwrap();
        let mut snapshots = SnapshotStore::new();
        snapshots.publish(&path, snap.clone());
        let envelope = preview_transaction(plan);

        assert!(envelope.preview);
        assert!(envelope.op_id.is_none());
        assert!(!envelope.registers_committed);
        assert_eq!(fs::read(&path).unwrap(), b"preview\n");
        assert!(!dest.exists());
        assert_eq!(backups.tracked_files(SESSION).unwrap(), tracked_before);
        assert!(snapshots.lookup(&path, &snap.tag).is_ok());
        assert_eq!(
            registers
                .get(&RegisterRef::Named("keep".into()))
                .map(|lines| lines.to_vec()),
            before_reg
        );
        assert!(envelope.files.iter().all(|f| f.final_tag.is_none()));
        assert!(envelope
            .files
            .iter()
            .all(|f| f.mutation_state == MutationState::Unmutated));
    }

    #[test]
    fn mixed_patch_keeps_distinct_file_independent_and_same_path_pair_atomic() {
        let temp = tempfile::tempdir().unwrap();
        let distinct = temp.path().join("distinct.txt");
        let composed = temp.path().join("composed.txt");
        write_file(&distinct, b"distinct\n");
        write_file(&composed, b"one\ntwo\nthree\n");
        let distinct_bytes = fs::read(&distinct).unwrap();
        let composed_bytes = fs::read(&composed).unwrap();
        let distinct_snapshot = whole_snapshot(&distinct_bytes);
        let composed_snapshot = whole_snapshot(&composed_bytes);
        let distinct_baseline = Baseline::from_bytes(distinct_bytes);
        let composed_baseline = Baseline::from_bytes(composed_bytes);
        let distinct_ops = vec![put_text("1", &["changed"])];
        let first_cut = vec![Operation::Cut(CutOperation {
            address: parse_address("1").unwrap(),
            register: None,
            line: 2,
        })];
        let last_cut = vec![Operation::Cut(CutOperation {
            address: parse_address("3").unwrap(),
            register: None,
            line: 4,
        })];
        let distinct_resolved = vec![resolve_one(&distinct_snapshot, &distinct_ops[0])];
        let first_resolved = vec![resolve_one(&composed_snapshot, &first_cut[0])];
        let last_resolved = vec![resolve_one(&composed_snapshot, &last_cut[0])];
        let sections = [
            section_put(
                &distinct,
                "distinct.txt",
                &distinct_baseline,
                &distinct_snapshot,
                &distinct_ops,
                &distinct_resolved,
            ),
            section_put(
                &composed,
                "composed.txt",
                &composed_baseline,
                &composed_snapshot,
                &first_cut,
                &first_resolved,
            ),
            section_put(
                &composed,
                "composed.txt",
                &composed_baseline,
                &composed_snapshot,
                &last_cut,
                &last_resolved,
            ),
        ];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();
        assert_eq!(plan.steps.len(), 2);

        let mut backups = backup_store(&temp.path().join("backups"));
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(
            &mut backups,
            &mut snapshots,
            &mut session_regs,
            Some(ExecuteFault::BaselineDrift { step: 1 }),
        );
        let envelope = execute_transaction(plan, &mut exec);

        assert!(envelope.success);
        assert!(!envelope.complete);
        assert_eq!(envelope.summary_text, "1 of 2 files applied");
        assert_eq!(envelope.files.len(), 2);
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::Applied
        );
        assert_eq!(
            envelope.files[1].classification,
            FileClassification::FailedBaselineDrift
        );
        assert_eq!(fs::read(&distinct).unwrap(), b"changed\n");
        assert_eq!(fs::read(&composed).unwrap(), b"one\ntwo\nthree\n");
    }

    /// A12: external writer between Phase 1 and Phase 2 write → baseline drift.
    #[test]
    fn a12_baseline_drift_stops_later_files_and_keeps_prior_op_id() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a.txt");
        let b = temp.path().join("b.txt");
        write_file(&a, b"a0\n");
        write_file(&b, b"b0\n");
        let bytes_a = fs::read(&a).unwrap();
        let bytes_b = fs::read(&b).unwrap();
        let snap_a = whole_snapshot(&bytes_a);
        let snap_b = whole_snapshot(&bytes_b);
        let base_a = Baseline::from_bytes(bytes_a);
        let base_b = Baseline::from_bytes(bytes_b);
        let ops_a = vec![put_text("1", &["A1"])];
        let ops_b = vec![put_text("1", &["B1"])];
        let res_a = vec![resolve_one(&snap_a, &ops_a[0])];
        let res_b = vec![resolve_one(&snap_b, &ops_b[0])];
        let sections = [
            section_put(&a, "a.txt", &base_a, &snap_a, &ops_a, &res_a),
            section_put(&b, "b.txt", &base_b, &snap_b, &ops_b, &res_b),
        ];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();

        // External writer mutates b after Phase 1.
        write_file(&b, b"b-EXTERNAL\n");

        let mut backups = backup_store(&temp.path().join("backups"));
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(&mut backups, &mut snapshots, &mut session_regs, None);
        let envelope = execute_transaction(plan, &mut exec);

        assert!(envelope.success);
        assert!(!envelope.complete);
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::Applied
        );
        assert_eq!(
            envelope.files[1].classification,
            FileClassification::FailedBaselineDrift
        );
        assert_eq!(envelope.files[1].mutation_state, MutationState::Unmutated);
        assert_eq!(envelope.stop_reason, Some("hashline_baseline_drift"));
        assert!(envelope.op_id.is_some());
        assert_eq!(fs::read(&a).unwrap(), b"A1\n");
        assert_eq!(fs::read(&b).unwrap(), b"b-EXTERNAL\n");

        let op_id = envelope.op_id.unwrap();
        let restored = backups.restore_last_operation(SESSION).unwrap();
        assert_eq!(restored.op_id, op_id);
        assert_eq!(fs::read(&a).unwrap(), b"a0\n");
    }

    /// PUT and MV both work without an undo journal when history is off.
    #[test]
    fn hashline_history_off_allows_put_and_new_dest_mv() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("t.txt");
        write_file(&path, b"t\n");
        let bytes = fs::read(&path).unwrap();
        let snap = whole_snapshot(&bytes);
        let base = Baseline::from_bytes(bytes);
        let ops = vec![put_text("1", &["T"])];
        let resolved = vec![resolve_one(&snap, &ops[0])];
        let sections = [section_put(&path, "t.txt", &base, &snap, &ops, &resolved)];
        let registers = RegisterStore::new();
        let mut disabled = backup_store(&temp.path().join("disabled"));
        disabled.set_policy(BackupPolicy {
            enabled: false,
            ..BackupPolicy::default()
        });
        let envelope = run_transaction(
            &sections,
            &registers,
            &mut ctx(
                &mut disabled,
                &mut SnapshotStore::new(),
                &mut RegisterStore::new(),
                None,
            ),
            false,
        )
        .unwrap();
        assert!(envelope.success && envelope.complete);
        assert!(envelope.op_id.is_none());
        assert_eq!(
            envelope.backup_skipped_reason(),
            Some(BackupSkippedReason::Disabled)
        );
        assert_eq!(fs::read(&path).unwrap(), b"T\n");

        // With history on, new-destination MV records a real undo identity.
        let src2 = temp.path().join("s2.txt");
        let dest2 = temp.path().join("d2.txt");
        write_file(&src2, b"s2\n");
        let s2_bytes = fs::read(&src2).unwrap();
        let s2_snap = whole_snapshot(&s2_bytes);
        let s2_base = Baseline::from_bytes(s2_bytes);
        let mv2_ops = vec![Operation::Mv(MvOperation {
            destination: "d2.txt".into(),
            line: 1,
        })];
        let mv2_resolved = vec![ResolvedOperation {
            operation_index: 0,
            address: ResolvedAddress::WholeFile,
        }];
        let mv2_sections = [TransactionSectionInput {
            canonical_path: &src2,
            requested_path: "s2.txt",
            baseline: &s2_base,
            snapshot: &s2_snap,
            operations: &mv2_ops,
            resolved: &mv2_resolved,
            mv_destination: Some(MvDestinationInput::observe(&src2, &dest2, None, "d2.txt")),
        }];
        let plan = plan_transaction(&mv2_sections, &registers).expect("new dest MV plans");
        let mut backups = backup_store(&temp.path().join("backups"));
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        // Execution uses a real (enabled) store so the created-file tombstone and
        // source backup produce a genuine undo identity — never a fabricated one.
        let mut exec = ctx(&mut backups, &mut snapshots, &mut session_regs, None);
        let envelope = execute_transaction(plan, &mut exec);
        assert!(envelope.success);
        assert!(envelope.op_id.is_some(), "real journaled op_id required");
        assert_eq!(fs::read(&dest2).unwrap(), b"s2\n");
        assert!(!src2.exists());
        let op_id = envelope.op_id.unwrap();
        backups.record_post_mutation_states();
        let restored = backups.restore_last_operation(SESSION).unwrap();
        assert_eq!(restored.op_id, op_id);
        assert_eq!(fs::read(&src2).unwrap(), b"s2\n");
        assert!(!dest2.exists());

        // A policy skip is not a backup I/O failure: the move proceeds, reports
        // why undo is unavailable, and never advertises an op_id it did not journal.
        write_file(&src2, b"s2\n");
        // Reuse the prior section coordinates; Phase 1 only needs the baseline
        // bytes that still match the restored source contents.
        let plan = plan_transaction(&mv2_sections, &registers).unwrap();
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(&mut disabled, &mut snapshots, &mut session_regs, None);
        let envelope = execute_transaction(plan, &mut exec);
        assert!(envelope.success);
        assert!(envelope.op_id.is_none());
        assert_eq!(fs::read(&dest2).unwrap(), b"s2\n");
        assert!(!src2.exists());
        assert_eq!(
            envelope.backup_skipped_reason,
            Some(crate::backup::BackupSkippedReason::Disabled)
        );
    }

    /// A write failure after journaling keeps the entry and its undo ID.
    #[test]
    fn op_id_present_when_journal_entry_exists_before_failure() {
        let temp = tempfile::tempdir().unwrap();
        let a = temp.path().join("a.txt");
        write_file(&a, b"a\n");
        let bytes = fs::read(&a).unwrap();
        let snap = whole_snapshot(&bytes);
        let base = Baseline::from_bytes(bytes);
        let ops = vec![put_text("1", &["A"])];
        let resolved = vec![resolve_one(&snap, &ops[0])];
        let sections = [section_put(&a, "a.txt", &base, &snap, &ops, &resolved)];
        let registers = RegisterStore::new();
        let plan = plan_transaction(&sections, &registers).unwrap();
        let mut backups = backup_store(&temp.path().join("backups"));
        let mut snapshots = SnapshotStore::new();
        let mut session_regs = RegisterStore::new();
        let mut exec = ctx(
            &mut backups,
            &mut snapshots,
            &mut session_regs,
            Some(ExecuteFault::Write { step: 0 }),
        );
        let envelope = execute_transaction(plan, &mut exec);
        assert!(!envelope.success);
        assert_eq!(
            envelope.files[0].classification,
            FileClassification::FailedWrite
        );
        assert_eq!(fs::read(&a).unwrap(), b"a\n");
        let op_id = envelope.op_id.expect("the write failure kept its journal");
        let undo = backups.plan_last_operation(SESSION).unwrap();
        assert_eq!(undo.op_id, op_id);
        let restored = backups
            .restore_planned_operation(SESSION, &undo, &mut |_| panic!("unexpected drift"))
            .unwrap()
            .unwrap();
        assert_eq!(restored.op_id, op_id);
        assert_eq!(restored.restored.len(), 1);
        assert_eq!(fs::read(&a).unwrap(), b"a\n");
    }
}

#[cfg(all(test, unix))]
mod audit11_regressions {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn durable_write_preserves_mode_and_does_not_touch_shared_temp_name() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script");
        fs::write(&path, b"old\r\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o751)).unwrap();
        let unrelated = dir.path().join(".aft-hashline-script.tmp");
        fs::write(&unrelated, b"unrelated").unwrap();
        let updated = b"\xef\xbb\xbfnew\r\n\xfflast";
        durable_write(&path, updated, b"old\r\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), updated);
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o751
        );
        assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn durable_write_keeps_hard_links_joined() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("script");
        let other_name = dir.path().join("linked");
        fs::write(&path, b"old\n").unwrap();
        fs::hard_link(&path, &other_name).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        durable_write(&path, b"new\n", b"old\n").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new\n");
        assert_eq!(fs::read(&other_name).unwrap(), b"new\n");
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert_eq!(fs::metadata(&path).unwrap().nlink(), 2);
    }
}

/// Hashline writes on every platform: a single-link file is replaced with the
/// new bytes, and a hard-linked file is rewritten so every name sees them.
#[cfg(test)]
mod portable_durable_write_tests {
    use super::*;

    #[test]
    fn durable_write_keeps_a_save_after_the_rename() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("original.txt");
        let renamed = dir.path().join("renamed.txt");
        fs::write(&original, b"old\n").unwrap();
        fs::rename(&original, &renamed).unwrap();
        let external = b"external save\n";
        let path = renamed.clone();
        crate::edit::mutation::set_before_last_look(
            &renamed,
            Some(std::sync::Arc::new(move || {
                fs::write(&path, external).unwrap()
            })),
        );
        let write = durable_write(&renamed, b"new\n", b"old\n");
        crate::edit::mutation::set_before_last_look(&renamed, None);
        let error = write.unwrap_err();
        assert!(
            error
                .get_ref()
                .is_some_and(|error| error.is::<crate::error::AftError>()),
            "{error}"
        );
        assert_eq!(fs::read(&renamed).unwrap(), external);
    }

    fn leftover_sidecars(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(".aft-source-"))
            .collect()
    }

    #[test]
    fn durable_write_replaces_a_single_link_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("single.txt");
        fs::write(&path, b"old\r\n").unwrap();
        let warnings = durable_write(&path, b"\xef\xbb\xbfnew\r\n", b"old\r\n").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(fs::read(&path).unwrap(), b"\xef\xbb\xbfnew\r\n");
        assert_eq!(leftover_sidecars(dir.path()), Vec::<String>::new());
    }

    #[test]
    fn durable_write_rewrites_every_hard_link() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("linked.txt");
        let other_name = dir.path().join("other.txt");
        fs::write(&path, b"old\n").unwrap();
        fs::hard_link(&path, &other_name).unwrap();
        let warnings = durable_write(&path, b"new\n", b"old\n").unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(fs::read(&path).unwrap(), b"new\n");
        assert_eq!(fs::read(&other_name).unwrap(), b"new\n");
        assert_eq!(leftover_sidecars(dir.path()), Vec::<String>::new());
    }
}
