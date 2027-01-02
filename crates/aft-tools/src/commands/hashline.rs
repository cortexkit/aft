use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use lsp_types::FileChangeType;
use serde_json::Value;

use crate::context::{edit_diagnostics::PostWriteFile, AppContext};
use crate::harness::Harness;
use crate::hashline::apply::{plan_apply, MutationState, SectionPlanInput};
use crate::hashline::integration::{
    display_files_from_envelope, effective_for_capture, hashline_preflight_from_args,
    render_mutation_response_with, render_rejection_response, BindingGuard, DisplayFileBytes,
    MutationRenderInput, TransportKind,
};
use crate::hashline::syntax::{
    parse_hashline_patch, resolve_patch_sections_with_error as resolve_patch_sections, Baseline,
    HashlineRejection, Operation, Patch, PatchSection,
};
use crate::hashline::transaction::{
    execute_with_replacements, plan_transaction, preview_transaction, BinaryReplacement,
    ExecuteContext, FileOutcome, FileRole, MvDestinationInput, PlannedStep, TransactionEnvelope,
    TransactionSectionInput,
};
use crate::protocol::{RawRequest, Response};

use super::edit_target;
use super::github_comments::{is_github_resource_path, load_comment_edit_target};
use super::patch_diagnostics;

mod post_write;
#[cfg(all(test, unix))]
mod post_write_tests;

const COMMENT_PATCH_SCOPE: &str = "edit: A patch on a GitHub comment can change only that one comment, and only with PUT and CUT. Put other files in a separate edit.";

struct OwnedMvDestination {
    canonical_path: PathBuf,
    write_path: Option<PathBuf>,
    requested_path: String,
}

#[derive(Debug)]
enum EditFailure {
    Rejection(HashlineRejection),
    Access(Response),
}

impl From<HashlineRejection> for EditFailure {
    fn from(rejection: HashlineRejection) -> Self {
        Self::Rejection(rejection)
    }
}

/// Keep native request controls out of the agent's strict `{patch}` arguments.
fn strip_envelope_fields(arguments: &mut serde_json::Map<String, Value>) {
    arguments.remove(crate::host_tool_names::HOST_TOOL_NAMES_FIELD);
    arguments.remove(crate::protocol::WORKER_SESSION_FIELD);
    arguments.remove("diagnostics");
    arguments.remove("wait_ms");
    arguments.remove("validate");
}

pub fn handle_preflight(req: &RawRequest, ctx: &AppContext) -> Response {
    let Some((_guard, root)) = effective_binding(req, ctx) else {
        return rejection_response(
            req,
            &HashlineRejection::parse("hashline edit is not enabled for this session"),
            ctx,
        );
    };
    let mut agent_arguments = req.params.clone();
    if let Some(arguments) = agent_arguments.as_object_mut() {
        strip_envelope_fields(arguments);
    }
    match hashline_preflight_from_args(&agent_arguments, Some(&root)) {
        Ok(result) => Response::success(&req.id, result.to_json()),
        Err(rejection) => rejection_response(req, &rejection, ctx),
    }
}

pub fn handle_edit(req: &RawRequest, ctx: &AppContext) -> Response {
    let Some((guard, root)) = effective_binding(req, ctx) else {
        return rejection_response(
            req,
            &HashlineRejection::parse("hashline edit is not enabled for this session"),
            ctx,
        );
    };
    let preview = req
        .params
        .get("preview")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut agent_arguments = req.params.clone();
    if let Some(arguments) = agent_arguments.as_object_mut() {
        arguments.remove("preview");
        strip_envelope_fields(arguments);
    }
    let patch_text = match crate::hashline::syntax::validate_raw_arguments(&agent_arguments) {
        Ok(request) => request.patch,
        Err(rejection) => {
            return rejection_response(req, &rejection, ctx);
        }
    };
    let patch = match parse_hashline_patch(&patch_text) {
        Ok(patch) => patch,
        Err(rejection) => {
            return rejection_response(req, &rejection, ctx);
        }
    };

    if let Some(address) = patch
        .sections
        .iter()
        .map(|section| section.header.requested_path.as_str())
        .find(|path| is_github_resource_path(path))
    {
        return handle_comment_patch(req, ctx, &guard, &patch, address);
    }

    let config = ctx.config();
    let defer_tag = |path: &Path| {
        crate::format::format_on_write_target(path, &config)
            || crate::edit::full_validation_requested(&config, &req.params)
    };
    let result = guard.with_binding_mut(|binding| -> Result<_, EditFailure> {
        let mut baselines = BTreeMap::<PathBuf, Baseline>::new();
        let mut documents = BTreeMap::new();
        let resolved = resolve_patch_sections(binding.snapshots_mut(), &patch, |requested| {
            // Deleting a file or moving it away always needs the usual permission.
            let _usual = patch
                .sections
                .iter()
                .any(|section| {
                    section.header.requested_path == requested && removal_action(section).is_some()
                })
                .then(aft_base::settings_approval::usual_permission);
            let path = resolve_write_path(req, ctx, &root, requested)?;
            if !baselines.contains_key(&path) {
                if aft_documents::Format::from_name(&path).is_some() {
                    let source = edit_target::read(ctx, &path)
                        .map_err(|error| EditFailure::Access(error.response(req, requested)))?;
                    baselines.insert(path.clone(), Baseline::from_bytes(source.text.into_bytes()));
                    if let Some(document) = source.document {
                        documents.insert(path.clone(), (document, source.observation));
                    }
                } else if let Ok(bytes) = crate::edit::mutation::read_regular(&path) {
                    baselines.insert(path.clone(), Baseline::from_bytes(bytes));
                }
            }
            if _usual.is_some() && documents.contains_key(&path) {
                let error = edit_target::refused("Use line tags to edit this document in place. Move or remove the file separately.");
                return Err(EditFailure::Access(Response::from_error(&req.id, &error)));
            }
            let writes_text = patch.sections.iter().any(|section| {
                section.header.requested_path == requested && removal_action(section).is_none()
            });
            if let Some(baseline) = baselines.get(&path).filter(|_| writes_text) {
                crate::edit::text_target::require_text(&path, &baseline.bytes)
                    .map_err(|error| EditFailure::Access(Response::from_error(&req.id, &error)))?;
            }
            Ok::<_, EditFailure>(path)
        })?;

        for section in &patch.sections {
            refuse_symlink_removal(&root, section)?;
        }

        for section in &resolved {
            let fingerprint = documents.get(&section.canonical_path)
                .map(|(document, _)| *blake3::hash(document.bytes()).as_bytes());
            if section.snapshot.container_fingerprint != fingerprint {
                return Err(HashlineRejection::stale_verification("The file changed since the tagged read. Read it again before editing.").into());
            }
            if !baselines.contains_key(&section.canonical_path) {
                let bytes = crate::edit::mutation::read_regular(&section.canonical_path).map_err(
                    |error| {
                        HashlineRejection::untaggable_path(format!(
                            "failed to load {}: {error}",
                            section.canonical_path.display()
                        ))
                    },
                )?;
                if removal_action(&patch.sections[section.section_index]).is_none() {
                    crate::edit::text_target::require_text(&section.canonical_path, &bytes)
                        .map_err(|error| {
                            EditFailure::Access(Response::from_error(&req.id, &error))
                        })?;
                }
                baselines.insert(section.canonical_path.clone(), Baseline::from_bytes(bytes));
            }
        }

        let mut destinations = Vec::with_capacity(patch.sections.len());
        for (section, resolved_source) in patch.sections.iter().zip(&resolved) {
            let destination = section
                .operations
                .iter()
                .find_map(|operation| match operation {
                    Operation::Mv(mv) => Some(mv.destination.as_str()),
                    _ => None,
                });
            let owned = if let Some(requested_path) = destination {
                let canonical_path = resolve_write_path(req, ctx, &root, requested_path)?;
                let write_path = if canonical_path != resolved_source.canonical_path
                    || Path::new(&section.header.requested_path).file_name()
                        != Path::new(requested_path).file_name()
                {
                    // Match an earlier REM by canonical identity, but keep the
                    // requested case when recreating or renaming the entry.
                    let requested = crate::subc_translate::resolve_path_from_project_root(
                        &root,
                        requested_path,
                    );
                    requested.file_name().and_then(|leaf| {
                        let spelling = canonical_path.with_file_name(leaf);
                        (crate::edit::case_rename::is_case_only_alias(&canonical_path, &spelling)
                            && !fs::symlink_metadata(&requested)
                                .is_ok_and(|metadata| metadata.file_type().is_symlink()))
                        .then_some(spelling)
                    })
                } else {
                    None
                };
                Some(OwnedMvDestination {
                    canonical_path,
                    write_path,
                    requested_path: requested_path.to_string(),
                })
            } else {
                None
            };
            destinations.push(owned);
        }

        // Include existing paths even when empty, but not missing move destinations.
        let mut display_baselines = Vec::<(String, Vec<u8>)>::new();
        let inputs = resolved
            .iter()
            .zip(patch.sections.iter())
            .zip(destinations.iter())
            .map(|((resolved, section), destination)| {
                let baseline = baselines
                    .get(&resolved.canonical_path)
                    .expect("every resolved source has one baseline");
                display_baselines.push((
                    section.header.requested_path.clone(),
                    baseline.bytes.clone(),
                ));
                let mv_destination = destination.as_ref().map(|destination| {
                    MvDestinationInput::observe(
                        &resolved.canonical_path,
                        &destination.canonical_path,
                        destination.write_path.as_deref(),
                        &destination.requested_path,
                    )
                });
                TransactionSectionInput {
                    canonical_path: resolved.canonical_path.as_path(),
                    requested_path: section.header.requested_path.as_str(),
                    baseline,
                    snapshot: &resolved.snapshot,
                    operations: section.operations.as_slice(),
                    resolved: resolved.operations.as_slice(),
                    mv_destination,
                }
            })
            .collect::<Vec<_>>();

        let register_snapshot = binding.registers().clone();
        let (snapshots, registers) = binding.stores_mut();
        let mut plan = plan_transaction(&inputs, &register_snapshot)?;
        let planned_content = super::edit_approval::active().then(|| {
            plan.steps.iter().map(|step| match step {
                PlannedStep::Mutate(file) => blake3::hash(&file.final_bytes),
                PlannedStep::Mv(file) => blake3::hash(&file.final_bytes),
            }).collect()
        });
        let mut replacements = BTreeMap::new();
        let mut authors = BTreeMap::new();
        for step in &mut plan.steps {
            if let PlannedStep::Mutate(file) = step {
                if let Some((document, _)) = documents.get(&file.canonical_path) {
                    let wanted = std::str::from_utf8(&file.final_bytes).map_err(|_| {
                        let error = edit_target::refused("Document text must be valid UTF-8.");
                        EditFailure::Access(Response::from_error(&req.id, &error))
                    })?;
                    let edited = document.prepare(
                        &file.canonical_path,
                        wanted,
                        &file.line_changes,
                        (!preview).then(|| authors.entry(file.canonical_path.clone()).or_default()),
                    )
                        .map_err(|error| EditFailure::Access(Response::from_error(&req.id, &error)))?;
                    if preview {
                        file.final_bytes = edited.text.text.as_bytes().to_vec();
                    }
                    replacements.insert(file.canonical_path.clone(), edited);
                }
            }
        }
        let paths = inputs.iter().flat_map(|input| {
            std::iter::once(input.canonical_path)
                .chain(input.mv_destination.as_ref().map(|dest| dest.write_path))
        });
        // Other edit tools acquire file locks before accessing the backup store.
        let _admission = (!preview).then(|| {
            let paths: Vec<_> = paths.clone().collect();
            for path in &paths {
                crate::edit::mutation::before_check(path);
            }
            crate::edit::mutation::lock_files(&paths)
        });
        if super::edit_approval::active() {
            let versions = paths
                .clone()
                .map(|path| {
                    let version = if let Some((_, observation)) = documents.get(path) {
                        observation.seen().clone()
                    } else {
                        baselines.get(path).map_or_else(
                            || crate::edit::mutation::Version::read(path),
                            |baseline| crate::edit::mutation::Version::existing(
                                path, std::sync::Arc::from(baseline.bytes.as_slice()),
                            ),
                        )
                    };
                    (path, version)
                })
                .collect::<Vec<_>>();
            super::edit_approval::versions(
                &req.id,
                versions.iter().map(|(path, version)| (*path, version)),
            )
            .map_err(EditFailure::Access)?;
            super::edit_approval::planned_content(&req.id, planned_content.expect("approval is active"))
                .map_err(EditFailure::Access)?;
            super::edit_approval::remember_targets(inputs.iter().flat_map(|input| {
                std::iter::once((Path::new(input.requested_path), input.canonical_path)).chain(
                    input
                        .mv_destination
                        .as_ref()
                        .map(|dest| (Path::new(dest.requested_path), dest.write_path)),
                )
            }));
        }
        let mut backups = ctx.backup().lock();
        let mut execute = ExecuteContext {
            session: req.session(),
            backups: &mut backups,
            snapshots,
            registers,
            fault: None,
        };
        let mutation =
            (!preview).then(|| crate::runtime_drain::record_leaf_file_mutation(ctx, paths));
        let envelope = if preview {
            preview_transaction(plan)
        } else {
            let check_ready = edit_target::check_office_lock;
            execute_with_replacements(plan, &mut execute,
                &|path| !documents.contains_key(path) && defer_tag(path),
                &|path| {
                    let (document, observed) = documents.get(path)?;
                    let edited = replacements.get(path)?;
                    Some(BinaryReplacement {
                        original: document.bytes(), observed: observed.seen(),
                        replacement: &edited.bytes, text: edited.text.text.as_bytes(),
                        check_ready: &check_ready,
                    })
                })
        };
        let mut document_files = Vec::new();
        for file in &envelope.files {
            if let Some(edited) = replacements.get(&file.canonical_path) {
                if !preview && file.mutation_state == MutationState::Applied {
                    edit_target::keep(ctx, edited);
                } else if !preview {
                    continue;
                }
                let mut details = serde_json::json!({"path": file.requested_path});
                edit_target::attach_report(&mut details, &documents[&file.canonical_path].0, edited);
                document_files.push(details);
            }
        }
        // Keep the file-mutation record open until formatting finishes, so the
        // index sees the final text. Do not retain it while a checker or LSP runs.
        let mutation = mutation.filter(|_| envelope.files.iter().any(post_write::pending));
        Ok((envelope, display_baselines, mutation, documents, document_files))
    });

    match result {
        Ok((mut envelope, baselines, mutation, documents, document_files)) => {
            if envelope.preview && super::edit_approval::previewing() {
                return Response::success(
                    &req.id,
                    serde_json::json!({
                        "preview_diff": question_diff(&envelope, &baselines, &documents),
                    }),
                );
            }
            let post_write = mutation.map(|mutation| {
                post_write::finish(
                    ctx,
                    &guard,
                    &root,
                    &req.params,
                    &config,
                    &mut envelope,
                    &baselines,
                    mutation,
                )
            });
            let display_files = display_files_from_envelope(&envelope, &baselines);
            if !envelope.preview {
                report_display_files(&envelope, &display_files);
            }
            let input = MutationRenderInput {
                envelope: &envelope,
                display_files: &display_files,
                project_root: Some(&root),
                transport: transport_kind(ctx),
            };
            let mut payload = render_mutation_response_with(
                input,
                &|index| post_write.as_ref()?.tag_context(index),
                |payload| {
                    if let Some(post_write) = &post_write {
                        post_write.append_to(payload, &envelope, &display_files);
                    }
                    if !envelope.preview {
                        post_write::append_syntax(ctx, &root, &envelope, &display_files, payload);
                    }
                },
            );
            if let (Some(object), Some(reason)) =
                (payload.as_object_mut(), envelope.backup_skipped_reason())
            {
                object.insert(
                    "backup_skipped_reason".to_string(),
                    Value::String(reason.as_str().to_string()),
                );
            }
            // A slow server must not hold the binding, file or backup-store locks.
            if !document_files.is_empty() {
                if let Some(rows) = payload
                    .pointer_mut("/metadata/files")
                    .and_then(Value::as_array_mut)
                {
                    let by_path: BTreeMap<_, _> = document_files
                        .iter()
                        .filter_map(|details| Some((details["path"].as_str()?, details)))
                        .collect();
                    // The renderer emits one metadata row for each display
                    // file in order, even when the diff exceeds its budget.
                    for (row, file) in rows.iter_mut().zip(&display_files) {
                        if let Some(details) = by_path.get(file.requested_path.as_str()) {
                            row["document_edits"] = serde_json::json!([details]);
                        }
                    }
                }
                payload["document_files"] = serde_json::json!(document_files);
            }
            if !envelope.preview {
                if let Some(lsp) =
                    notify_language_servers(ctx, &req.params, &envelope, &root, &|path| {
                        documents.contains_key(path)
                    })
                {
                    lsp.append_to(&mut payload);
                }
            }
            response_from_payload(&req.id, payload)
        }
        Err(EditFailure::Rejection(rejection)) => rejection_response(req, &rejection, ctx),
        Err(EditFailure::Access(response)) => response,
    }
}

fn question_diff(
    envelope: &TransactionEnvelope,
    baselines: &[(String, Vec<u8>)],
    documents: &BTreeMap<PathBuf, (edit_target::Document, crate::edit::EditObservation)>,
) -> String {
    let before: BTreeMap<_, _> = baselines
        .iter()
        .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
        .collect();
    let mut diff = super::edit_approval::QuestionDiff::default();
    let mut files = envelope.files.iter();
    while let Some(file) = files.next() {
        let source = if file.role == FileRole::MvDestination {
            files
                .next()
                .expect("each preview move has a source and destination")
        } else {
            file
        };
        diff.bytes(
            Path::new(&source.requested_path),
            Path::new(&file.requested_path),
            before.get(source.requested_path.as_str()).copied(),
            file.final_bytes.as_deref().filter(|_| !file.remove_file),
            documents.contains_key(&file.canonical_path),
        );
    }
    diff.finish()
}

fn language_link_for_file(ctx: &AppContext, root: &Path, file: &FileOutcome) -> Option<PathBuf> {
    if file.role == FileRole::MvDestination {
        return None;
    }
    let named = crate::subc_translate::resolve_path_from_project_root(root, &file.requested_path);
    super::content_target::language_link(ctx, &named, &file.canonical_path)
}

fn notify_language_servers(
    ctx: &AppContext,
    params: &Value,
    envelope: &TransactionEnvelope,
    root: &Path,
    is_document: &dyn Fn(&Path) -> bool,
) -> Option<patch_diagnostics::PatchDiagnostics> {
    let wants_diagnostics = patch_diagnostics::wants_diagnostics(params);
    let mut final_writes = BTreeMap::new();
    for file in &envelope.files {
        if file.mutation_state != MutationState::Applied
            || (!file.remove_file && file.final_bytes.is_none())
        {
            continue;
        }
        let path = file.canonical_path.as_path();
        if is_document(path) {
            continue;
        }
        // The mutation guard publishes final membership. Config files also
        // need notifications for changes that keep the same path present.
        let change = if file.remove_file {
            final_writes.remove(path);
            FileChangeType::DELETED
        } else if file.role == FileRole::MvDestination {
            FileChangeType::CREATED
        } else {
            FileChangeType::CHANGED
        };
        ctx.lsp_notify_watched_config_file(path, change);
        if let Some(content) = file
            .final_bytes
            .as_deref()
            .and_then(|b| std::str::from_utf8(b).ok())
        {
            final_writes.insert(
                path,
                (
                    language_link_for_file(ctx, root, file),
                    Path::new(&file.requested_path),
                    content,
                ),
            );
        }
    }
    let documents = final_writes.iter().map(|(path, (link, named, content))| {
        (PostWriteFile::new(path, link.as_deref(), named), *content)
    });
    if wants_diagnostics {
        ctx.add_pending_tier2_paths(final_writes.keys().map(|path| path.to_path_buf()));
        patch_diagnostics::collect(ctx, params, documents)
    } else {
        for (file, content) in documents {
            let _ = ctx.lsp_post_write(file, content, params);
        }
        None
    }
}

fn report_display_files(envelope: &TransactionEnvelope, files: &[DisplayFileBytes]) {
    let mut outcomes = envelope.files.iter();
    for file in files {
        // The display file list folds the source row into a completed move. Use
        // the transaction's canonical paths, not the spellings in the patch.
        let outcome = outcomes
            .next()
            .expect("display file has a transaction outcome");
        if file.unconfirmed.is_some() {
            continue;
        }
        let old_path = file.move_from.as_ref().map(|_| {
            outcomes
                .next()
                .expect("a completed move has a source outcome")
                .canonical_path
                .to_string_lossy()
        });
        let (change, before) = if old_path.is_some() {
            ("moved", file.before.as_deref())
        } else if file.remove_file {
            ("deleted", file.before.as_deref())
        } else if outcome.role == FileRole::MvDestination || file.before.is_none() {
            // An unpaired destination was created, even if an earlier removal
            // removed a different file at that path in the same patch.
            ("created", Some(b"".as_slice()))
        } else {
            ("modified", file.before.as_deref())
        };
        let after = if file.remove_file {
            Some(b"".as_slice())
        } else {
            file.after.as_deref()
        };
        crate::edit::report_file(
            &outcome.canonical_path.to_string_lossy(),
            old_path.as_deref(),
            before.and_then(|bytes| std::str::from_utf8(bytes).ok()),
            after.and_then(|bytes| std::str::from_utf8(bytes).ok()),
            change,
        );
    }
}

fn handle_comment_patch(
    req: &RawRequest,
    ctx: &AppContext,
    guard: &BindingGuard,
    patch: &Patch,
    address: &str,
) -> Response {
    if patch.sections.iter().any(|section| {
        section.header.requested_path != address
            || section
                .operations
                .iter()
                .any(|op| !matches!(op, Operation::Put(_) | Operation::Cut(_)))
    }) {
        return Response::error(&req.id, "invalid_request", COMMENT_PATCH_SCOPE);
    }
    let target = match load_comment_edit_target(req, ctx, address) {
        Ok(target) => target,
        Err(response) => return response,
    };
    let key = target.snapshot_key();
    let baseline = Baseline::from_bytes(target.body.as_bytes());
    let replacements = patch
        .sections
        .iter()
        .map(|section| section.operations.len())
        .sum();
    guard.with_binding_mut(|binding| {
        let plan = (|| -> Result<_, HashlineRejection> {
            let resolved =
                resolve_patch_sections(binding.snapshots_mut(), patch, |_| Ok(key.clone()))?;
            let inputs = resolved
                .iter()
                .zip(&patch.sections)
                .map(|(resolved, section)| SectionPlanInput {
                    canonical_path: &key,
                    requested_path: address,
                    baseline: &baseline,
                    snapshot: &resolved.snapshot,
                    operations: &section.operations,
                    resolved: &resolved.operations,
                })
                .collect::<Vec<_>>();
            plan_apply(&inputs, binding.registers())
        })();
        let mut plan = match plan {
            Ok(plan) => plan,
            Err(error) => return rejection_response(req, &error, ctx),
        };
        let bytes = plan
            .files
            .pop()
            .expect("one comment was planned")
            .final_bytes;
        let body = String::from_utf8(bytes).expect("GitHub body and patch text are UTF-8");
        let response = target.send(req, ctx, address, &body, replacements);
        if response.success && !crate::edit::wants_preview(&req.params) {
            crate::edit::report_file(
                address,
                None,
                std::str::from_utf8(&baseline.bytes).ok(),
                Some(&body),
                "modified",
            );
            binding.registers_mut().commit(plan.staged_registers);
        }
        response
    })
}

pub(super) fn effective_binding(
    req: &RawRequest,
    ctx: &AppContext,
) -> Option<(crate::hashline::integration::BindingGuard, PathBuf)> {
    let root = ctx
        .canonical_cache_root_opt()
        .or_else(|| ctx.config().project_root.clone())?;
    let guard = ctx
        .hashline_bindings()
        .capture(&root, req.session().to_string())?;
    effective_for_capture(Some(&guard)).then_some((guard, root))
}

/// Refuse REM and MV when the last part of the section's path is a symlink.
///
/// Sections work on the file a link resolves to, so both would delete that
/// file and leave the link dangling. Files reached through a linked folder and
/// line edits through a link do not remove a link's target and stay allowed.
fn refuse_symlink_removal(project_root: &Path, section: &PatchSection) -> Result<(), EditFailure> {
    let Some(action) = removal_action(section) else {
        return Ok(());
    };
    let requested = section.header.requested_path.as_str();
    let path = crate::subc_translate::resolve_path_from_project_root(project_root, requested);
    if fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
        return Err(HashlineRejection::untaggable_path(format!(
            "edit: refusing to {action} symlink '{requested}'; symlink undo is not supported"
        ))
        .into());
    }
    Ok(())
}

/// How a section takes its file away, if it does.
fn removal_action(section: &PatchSection) -> Option<&'static str> {
    section
        .operations
        .iter()
        .find_map(|operation| match operation {
            Operation::Rem(_) => Some("delete"),
            Operation::Mv(_) => Some("move"),
            _ => None,
        })
}

fn resolve_write_path(
    req: &RawRequest,
    ctx: &AppContext,
    project_root: &Path,
    requested: &str,
) -> Result<PathBuf, EditFailure> {
    // Checked on the raw spelling: once joined onto the project root below,
    // `issue://7` no longer looks like a GitHub address.
    if crate::commands::github_comments::is_github_resource_path(requested) {
        return Err(HashlineRejection::untaggable_path(
            crate::commands::github_comments::github_resource_not_file_message("edit", requested),
        )
        .into());
    }
    let path = crate::subc_translate::resolve_path_from_project_root(project_root, requested);
    // Hashline handles are keyed by the symlink-resolved file identity. Following
    // the final component here keeps two requested spellings of one existing file
    // in the same verification and transaction unit while still validating the
    // resolved target against the project boundary.
    let validated = super::content_target::validate_content_path(ctx, &req.id, &path)
        .map_err(EditFailure::Access)?;
    let canonical = std::fs::canonicalize(&validated).unwrap_or(validated);
    ctx.validate_path(&req.id, &canonical)
        .map_err(EditFailure::Access)
}

fn transport_kind(ctx: &AppContext) -> TransportKind {
    match ctx.harness_opt() {
        Some(Harness::Opencode) => TransportKind::OpenCode,
        Some(Harness::Pi) => TransportKind::Pi,
        Some(Harness::Mcp { .. }) => TransportKind::Mcp,
        Some(Harness::Runner | Harness::Fed { .. }) | None => TransportKind::Ndjson,
    }
}

fn rejection_response(
    req: &RawRequest,
    rejection: &HashlineRejection,
    ctx: &AppContext,
) -> Response {
    // The steering table names the patch tool by its default name; a caller
    // whose host registered it under another name (OpenCode 2's `patch`) gets
    // that name. The names are the request's own, never the project's.
    let mut rejection = rejection.clone();
    rejection.steering = req
        .host_tool_names()
        .name_patch_tool_in(&rejection.steering);
    response_from_payload(
        &req.id,
        render_rejection_response(&rejection, transport_kind(ctx)),
    )
}

fn response_from_payload(id: &str, mut payload: Value) -> Response {
    let success = payload
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if let Some(object) = payload.as_object_mut() {
        object.remove("success");
    }
    Response {
        id: id.to_string(),
        success,
        data: payload,
        notices: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    use crate::config::Config;
    use crate::context::default_language_provider_factory;
    use crate::hashline::integration::RegistrationRequest;
    use crate::hashline::snapshot::{MAX_SNAPSHOT_PATHS, MAX_VERSIONS_PER_PATH};
    use crate::protocol::{RawRequest, DEFAULT_SESSION_ID};

    fn request(command: &str, params: Value) -> RawRequest {
        request_in_session(command, params, None)
    }

    fn request_in_session(
        command: &str,
        params: Value,
        session_id: impl Into<Option<String>>,
    ) -> RawRequest {
        RawRequest {
            id: format!("hashline-{command}-test"),
            command: command.to_string(),
            lsp_hints: None,
            session_id: session_id.into(),
            params,
        }
    }

    fn registered_fixture(
        contents: &str,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, AppContext, String) {
        registered_named_fixture("sample.txt", contents)
    }

    fn registered_named_fixture(
        name: &str,
        contents: &str,
    ) -> (tempfile::TempDir, PathBuf, PathBuf, AppContext, String) {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(temp.path()).expect("canonical root");
        let path = root.join(name);
        std::fs::write(&path, contents).expect("fixture write");
        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let registration = ctx.hashline_bindings().register(
            &root,
            DEFAULT_SESSION_ID.to_string(),
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );
        assert!(registration.effective);
        let tag = read_tag(&ctx, &path, name);
        (temp, root, path, ctx, tag)
    }

    fn read_tag(ctx: &AppContext, path: &Path, name: &str) -> String {
        let mut read = request("read", json!({ "file": path }));
        read.params["_hashline_requested_path"] = json!(name);
        let response = crate::commands::read::handle_read(&read, ctx);
        response.data["hashline_tag"]
            .as_str()
            .expect("tagged read")
            .to_string()
    }

    #[test]
    fn host_tool_names_envelope_field_is_not_a_patch_argument() {
        let (_temp, _root, path, ctx, tag) = registered_fixture("alpha\nbeta\n");
        let patch = format!("*** Begin Patch\n[sample.txt#{tag}]\nPUT 1:\n+omega\n*** End Patch");
        let names = json!({ "bash": "shell", "apply_patch": "patch" });
        let preflight = handle_preflight(
            &request(
                "hashline_preflight",
                json!({ "patch": patch, "host_tool_names": names }),
            ),
            &ctx,
        );
        assert!(preflight.success, "{}", preflight.data);
        let applied = handle_edit(
            &request(
                "hashline_edit",
                json!({ "patch": patch, "host_tool_names": names }),
            ),
            &ctx,
        );
        assert!(applied.success, "{}", applied.data);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "omega\nbeta\n");
    }

    #[test]
    fn worker_envelope_flag_is_not_a_patch_argument() {
        // The pipeline adds `worker_session: true` to a worker's native
        // request params; it must not reach the `{patch}`-only validator.
        let (_temp, _root, path, ctx, tag) = registered_fixture("alpha\nbeta\n");
        let patch = format!("*** Begin Patch\n[sample.txt#{tag}]\nPUT 1:\n+omega\n*** End Patch");
        let params = json!({ "patch": patch, "worker_session": true });
        assert!(params.get(crate::protocol::WORKER_SESSION_FIELD).is_some());
        let preflight = handle_preflight(&request("hashline_preflight", params.clone()), &ctx);
        assert!(preflight.success, "{}", preflight.data);
        let applied = handle_edit(&request("hashline_edit", params), &ctx);
        assert!(applied.success, "{}", applied.data);
        assert_eq!(std::fs::read_to_string(path).unwrap(), "omega\nbeta\n");
    }

    #[test]
    fn an_edit_and_a_move_of_a_settings_file_give_one_note_each() {
        use aft_base::settings_notes::{Note, Recording, Reporter};
        #[derive(Default)]
        struct Notes(std::sync::Mutex<Vec<Note>>);
        impl Reporter for Notes {
            fn report(&self, note: Note) {
                self.0.lock().unwrap().push(note);
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        ctx.hashline_bindings().register(
            &root,
            DEFAULT_SESSION_ID.to_string(),
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );
        let edit = |name: &str, operations: &str| {
            let mut read = request("read", json!({ "file": root.join(name) }));
            read.params["_hashline_requested_path"] = json!(name);
            let tagged = crate::commands::read::handle_read(&read, &ctx);
            let tag = tagged.data["hashline_tag"].as_str().unwrap();
            let notes = std::sync::Arc::new(Notes::default());
            let recording = Recording::start(notes.clone(), root.clone());
            let patch = format!("[{name}#{tag}]\n{operations}");
            let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
            assert!(response.success, "{}", response.data);
            drop(recording);
            let notes = std::mem::take(&mut *notes.0.lock().unwrap());
            notes
        };
        std::fs::write(root.join("aft.jsonc"), "{}\n// old\n").unwrap();
        let edited = edit("aft.jsonc", "PUT 2:\n+// new");
        assert_eq!(edited.len(), 1, "{edited:?}");
        assert_eq!(edited[0].path, root.join("aft.jsonc"));

        let mut moved = edit("aft.jsonc", "MV subc.jsonc");
        moved.sort_by(|a, b| a.path.cmp(&b.path));
        assert_eq!(moved.len(), 2, "{moved:?}");
        assert_eq!(moved[0].path, root.join("aft.jsonc"));
        assert_eq!(moved[0].before, edited[0].after);
        assert_eq!(moved[0].after, None);
        assert_eq!(moved[1].path, root.join("subc.jsonc"));
        assert_eq!(moved[1].before, None);
        assert_eq!(moved[1].after, edited[0].after);
    }

    #[test]
    fn preflight_then_apply_mutates_bytes_and_records_undo() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(temp.path()).expect("canonical root");
        let path = root.join("sample.txt");
        std::fs::write(&path, "alpha\nbeta\n").expect("fixture write");
        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        let registration = ctx.hashline_bindings().register(
            &root,
            DEFAULT_SESSION_ID.to_string(),
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );
        assert!(registration.effective);

        let mut read = request("read", json!({ "file": path }));
        read.params["_hashline_requested_path"] = Value::String("sample.txt".to_string());
        let read_response = crate::commands::read::handle_read(&read, &ctx);
        let tag = read_response.data["hashline_tag"]
            .as_str()
            .expect("tagged read")
            .to_string();
        let patch = format!("*** Begin Patch\n[sample.txt#{tag}]\nPUT 1:\n+omega\n*** End Patch");

        let preflight = handle_preflight(
            &request("hashline_preflight", json!({ "patch": patch.clone() })),
            &ctx,
        );
        assert!(preflight.success, "{}", preflight.data);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "alpha\nbeta\n");

        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(response.success, "{}", response.data);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "omega\nbeta\n");
        assert!(response.data["op_id"].as_str().is_some());
        assert_eq!(
            ctx.backup()
                .lock()
                .try_history(DEFAULT_SESSION_ID, &path)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn two_session_residency_churn_cannot_evict_another_sessions_fresh_baseline() {
        const SESSION_A: &str = "session-a";
        const SESSION_B: &str = "session-b";

        let temp = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(temp.path()).expect("canonical root");
        let primary = root.join("primary.py");
        let primary_contents = (1..=130)
            .map(|line| format!("line_{line} = {line}\n"))
            .collect::<String>();
        std::fs::write(&primary, &primary_contents).expect("primary fixture");
        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        for session in [SESSION_A, SESSION_B] {
            let registration = ctx.hashline_bindings().register(
                &root,
                session,
                RegistrationRequest {
                    configured_enabled: true,
                    edit_slot_survives: true,
                    read_slot_survives: true,
                },
            );
            assert!(registration.effective);
        }

        let mut primary_read = request_in_session(
            "read",
            json!({ "file": primary.clone() }),
            Some(SESSION_A.to_string()),
        );
        primary_read.params["_hashline_requested_path"] = Value::String("primary.py".into());
        let primary_response = crate::commands::read::handle_read(&primary_read, &ctx);
        let primary_tag = primary_response.data["hashline_tag"]
            .as_str()
            .expect("session A tagged read")
            .to_string();
        assert!(primary_response.data["content"]
            .as_str()
            .is_some_and(|content| content.contains("16:line_16 = 16")));

        for index in 0..=MAX_SNAPSHOT_PATHS {
            let b_path = root.join(format!("b-{index}.py"));
            std::fs::write(&b_path, format!("b_{index} = {index}\n")).expect("B fixture");
            let b_read = request_in_session(
                "read",
                json!({ "file": b_path }),
                Some(SESSION_B.to_string()),
            );
            assert!(crate::commands::read::handle_read(&b_read, &ctx).success);

            if index < MAX_SNAPSHOT_PATHS - 1 {
                let a_path = root.join(format!("a-{index}.py"));
                std::fs::write(&a_path, format!("a_{index} = {index}\n")).expect("A fixture");
                let a_read = request_in_session(
                    "read",
                    json!({ "file": a_path }),
                    Some(SESSION_A.to_string()),
                );
                assert!(crate::commands::read::handle_read(&a_read, &ctx).success);
            }
        }

        let churn_path = root.join("b-churn.py");
        for version in 0..=MAX_VERSIONS_PER_PATH {
            std::fs::write(&churn_path, format!("version = {version}\n")).expect("version fixture");
            let churn_read = request_in_session(
                "read",
                json!({ "file": churn_path }),
                Some(SESSION_B.to_string()),
            );
            assert!(crate::commands::read::handle_read(&churn_read, &ctx).success);
        }

        let a = ctx
            .hashline_bindings()
            .peek(&root, SESSION_A)
            .expect("session A binding");
        a.with_binding(|binding| {
            assert_eq!(binding.snapshots().path_count(), MAX_SNAPSHOT_PATHS);
            assert!(binding.snapshots().contains(&primary, &primary_tag));
        });
        let b = ctx
            .hashline_bindings()
            .peek(&root, SESSION_B)
            .expect("session B binding");
        b.with_binding(|binding| {
            assert_eq!(binding.snapshots().path_count(), MAX_SNAPSHOT_PATHS);
        });

        let patch = format!("[primary.py#{primary_tag}]\nPUT 16:\n+line_16 = 160");
        let response = handle_edit(
            &request_in_session(
                "hashline_edit",
                json!({ "patch": patch }),
                Some(SESSION_A.to_string()),
            ),
            &ctx,
        );
        assert!(response.success, "{}", response.data);
        assert_eq!(
            std::fs::read_to_string(primary)
                .expect("edited primary")
                .lines()
                .nth(15),
            Some("line_16 = 160")
        );
    }

    #[test]
    fn same_path_section_composition_pinned_oracle_rejection_control() {
        // The pinned oracle runs assertUniqueCanonicalPaths before apply. Lock its
        // rejection for the exact duplicate-canonical-path class AFT composes.
        let canonical_paths = [PathBuf::from("/same-file"), PathBuf::from("/same-file")];
        let mut unique = std::collections::BTreeSet::new();
        let outcome = canonical_paths
            .iter()
            .find(|path| !unique.insert((*path).clone()))
            .map(|path| {
                format!(
                    "assertUniqueCanonicalPaths rejected duplicate canonical path {}",
                    path.display()
                )
            });

        assert_eq!(
            outcome.as_deref(),
            Some("assertUniqueCanonicalPaths rejected duplicate canonical path /same-file")
        );
    }

    #[test]
    fn same_path_section_composition_aft_outcome_control() {
        let (_temp, _root, path, ctx, tag) =
            registered_fixture("alpha\nbeta\ngamma\ndelta\nepsilon\n");
        let original = std::fs::read(&path).unwrap();
        let patch = format!("[sample.txt#{tag}]\nCUT 1\n[sample.txt#{tag}]\nCUT 5");

        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(response.success, "{}", response.data);
        assert_eq!(std::fs::read(&path).unwrap(), b"beta\ngamma\ndelta\n");
        assert!(response.data["output"]
            .as_str()
            .unwrap_or_default()
            .starts_with("1 of 1 files applied"));
        assert_eq!(
            response.data["classifications"].as_array().unwrap().len(),
            1
        );
        assert_eq!(response.data["final_tags"].as_array().unwrap().len(), 1);
        assert_eq!(
            ctx.backup()
                .lock()
                .try_history(DEFAULT_SESSION_ID, &path)
                .unwrap()
                .len(),
            1
        );

        let undo = crate::commands::undo::handle_undo(&request("undo", json!({})), &ctx);
        assert!(undo.success, "{}", undo.data);
        assert_eq!(undo.data["restored_count"], json!(1));
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn stale_address_in_one_same_path_section_rejects_the_whole_unit() {
        let (_temp, _root, path, ctx, tag) =
            registered_fixture("alpha\nbeta\ngamma\ndelta\nepsilon\n");
        std::fs::write(&path, "alpha\nbeta\ngamma\ndelta\nexternal\n").unwrap();
        let patch = format!("[sample.txt#{tag}]\nCUT 1\n[sample.txt#{tag}]\nCUT 5");

        let rejection = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(!rejection.success, "{}", rejection.data);
        assert_eq!(rejection.data["code"], json!("hashline_stale_tag"));
        assert_eq!(
            std::fs::read(&path).unwrap(),
            b"alpha\nbeta\ngamma\ndelta\nexternal\n"
        );
        assert!(ctx
            .backup()
            .lock()
            .try_history(DEFAULT_SESSION_ID, &path)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn same_path_overlaps_compose_in_order_but_deleted_addresses_reject_both_ops() {
        let (_temp, _root, path, ctx, tag) = registered_fixture("alpha\nbeta\ngamma\n");
        let replacement_patch =
            format!("[sample.txt#{tag}]\nPUT 1:\n+first\n[sample.txt#{tag}]\nPUT 1:\n+second");
        let replacement = handle_edit(
            &request("hashline_edit", json!({ "patch": replacement_patch })),
            &ctx,
        );
        assert!(replacement.success, "{}", replacement.data);
        assert_eq!(std::fs::read(&path).unwrap(), b"second\nbeta\ngamma\n");

        let undo = crate::commands::undo::handle_undo(&request("undo", json!({})), &ctx);
        assert!(undo.success, "{}", undo.data);
        let cut_then_put =
            format!("[sample.txt#{tag}]\nCUT 1\n[sample.txt#{tag}]\nPUT 1:\n+forbidden");
        let rejection = handle_edit(
            &request("hashline_edit", json!({ "patch": cut_then_put })),
            &ctx,
        );
        assert!(!rejection.success, "{}", rejection.data);
        let message = rejection.data["message"].as_str().unwrap_or_default();
        assert!(message.contains("PUT at patch line 4"), "{message}");
        assert!(message.contains("CUT at patch line 2"), "{message}");
        assert_eq!(std::fs::read(&path).unwrap(), b"alpha\nbeta\ngamma\n");
    }

    #[test]
    fn mv_can_finish_a_same_source_composition_and_undo_as_one_operation() {
        let (_temp, root, source, ctx, tag) = registered_fixture("alpha\nbeta\n");
        let destination = root.join("moved.txt");
        let patch = format!("[sample.txt#{tag}]\nPUT 1:\n+omega\n[sample.txt#{tag}]\nMV moved.txt");

        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(response.success, "{}", response.data);
        assert!(!source.exists());
        assert_eq!(std::fs::read(&destination).unwrap(), b"omega\nbeta\n");
        assert!(response.data["output"]
            .as_str()
            .unwrap_or_default()
            .starts_with("1 of 1 files applied"));

        let undo = crate::commands::undo::handle_undo(&request("undo", json!({})), &ctx);
        assert!(undo.success, "{}", undo.data);
        assert_eq!(std::fs::read(&source).unwrap(), b"alpha\nbeta\n");
        assert!(!destination.exists());
    }

    #[test]
    fn mv_and_another_edit_each_report_one_changed_line() {
        assert_move_and_edit_previews("two\nthree\n");
    }

    #[test]
    fn mv_of_80_kb_file_keeps_both_edit_previews() {
        use std::fmt::Write as _;

        let mut tail = String::new();
        let padding = "a".repeat(74);
        for i in 1..=1000 {
            writeln!(tail, "{i:04} {padding}").unwrap();
        }
        assert_move_and_edit_previews(&tail);
    }

    fn assert_move_and_edit_previews(source_tail: &str) {
        let (_temp, root, source, ctx, a_tag) =
            registered_named_fixture("a.txt", &format!("one\n{source_tail}"));
        // A large source crosses the read reply cap. Cover it in tagged pages
        // so MV has read evidence for every line of the same version.
        let total_lines = 1 + source_tail.lines().count();
        if total_lines > 400 {
            for start in (1..=total_lines).step_by(400) {
                let read = request(
                    "read",
                    json!({
                        "file": source,
                        "_hashline_requested_path": "a.txt",
                        "start_line": start,
                        "end_line": (start + 399).min(total_lines),
                    }),
                );
                let tagged = crate::commands::read::handle_read(&read, &ctx);
                assert_eq!(tagged.data["hashline_tag"], a_tag);
            }
        }
        let other = root.join("b.txt");
        let dest = root.join("c.txt");
        fs::write(&other, "one\ntwo\nthree\n").unwrap();
        let b_tag = read_tag(&ctx, &other, "b.txt");
        let patch = format!("[a.txt#{a_tag}]\nPUT 1:\n+X\nMV c.txt\n[b.txt#{b_tag}]\nPUT 1:\n+X");

        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(response.success, "{}", response.data);
        assert!(!source.exists());
        assert_eq!(
            fs::read_to_string(&dest).unwrap(),
            format!("X\n{source_tail}")
        );
        assert_eq!(fs::read(&other).unwrap(), b"X\ntwo\nthree\n");
        assert!(response.data["output"]
            .as_str()
            .unwrap()
            .starts_with("2 of 2 files applied\nmv_destination c.txt: applied (applied)"));
        assert!(response.data.get("diff_preview_omitted").is_none());

        let metadata = &response.data["metadata"];
        let rows = metadata["files"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["type"], "move");
        assert_eq!(rows[0]["sourcePath"], "a.txt");
        assert_eq!(rows[0]["movePath"], "a.txt");
        assert_eq!(rows[0]["relativePath"], "c.txt");
        assert_eq!(rows[1]["relativePath"], "b.txt");
        let mut patches = Vec::new();
        for row in rows {
            assert_eq!(row["additions"], 1);
            assert_eq!(row["deletions"], 1);
            let patch = row["patch"].as_str().unwrap();
            assert!(patch.contains("\n-one\n+X\n"), "{patch}");
            patches.push(patch);
        }
        assert_eq!(metadata["diff"], patches.join("\n"));
    }

    #[test]
    fn pure_mv_reports_no_changed_lines() {
        let contents = "one\ntwo\nthree\n";
        let (_temp, root, source, ctx, tag) = registered_named_fixture("a.txt", contents);
        let patch = format!("[a.txt#{tag}]\nMV c.txt");

        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(response.success, "{}", response.data);
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(root.join("c.txt")).unwrap(), contents);
        let rows = response.data["metadata"]["files"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["type"], "move");
        assert_eq!(rows[0]["sourcePath"], "a.txt");
        assert_eq!(rows[0]["relativePath"], "c.txt");
        assert_eq!(rows[0]["additions"], 0);
        assert_eq!(rows[0]["deletions"], 0);
        let patch = rows[0]["patch"].as_str().unwrap();
        assert!(!patch.lines().any(|line| line.starts_with("@@")), "{patch}");
    }

    #[test]
    fn github_address_mv_destination_rejects_before_mutation() {
        let (_temp, root, source, ctx, tag) = registered_fixture("alpha\n");
        let patch = format!("[sample.txt#{tag}]\nMV issue://7");

        let rejection = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(!rejection.success, "{}", rejection.data);
        assert!(
            rejection.data["message"]
                .as_str()
                .unwrap_or_default()
                .contains("Nothing changed: this tool requires a local file."),
            "{}",
            rejection.data
        );
        assert_eq!(std::fs::read(&source).unwrap(), b"alpha\n");
        assert!(!root.join("issue:").exists());
        let edit_request = request("hashline_edit", json!({}));
        assert!(resolve_write_path(&edit_request, &ctx, &root, "pr://3").is_err());
    }

    #[test]
    fn mv_destination_edited_by_another_section_rejects_before_mutation() {
        let (_temp, root, source, ctx, source_tag) = registered_fixture("source\n");
        let destination = root.join("destination.txt");
        std::fs::write(&destination, "destination\n").unwrap();
        let mut read = request("read", json!({ "file": destination }));
        read.params["_hashline_requested_path"] = Value::String("destination.txt".to_string());
        let destination_read = crate::commands::read::handle_read(&read, &ctx);
        let destination_tag = destination_read.data["hashline_tag"].as_str().unwrap();
        let patch = format!(
            "[destination.txt#{destination_tag}]\nPUT 1:\n+changed\n[sample.txt#{source_tag}]\nMV destination.txt"
        );

        let rejection = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(!rejection.success, "{}", rejection.data);
        assert_eq!(rejection.data["message"], "edit: MV destination already exists: destination.txt. Nothing was changed; remove it first with REM if you mean to replace it.");
        assert_eq!(std::fs::read(&source).unwrap(), b"source\n");
        assert_eq!(std::fs::read(&destination).unwrap(), b"destination\n");
    }

    #[test]
    fn hashline_mv_occupied_destination_refuses_entire_request() {
        let (_temp, root, source, ctx, source_tag) = registered_fixture("source\n");
        let dest = root.join("dest.txt");
        let other = root.join("other.txt");
        fs::write(&dest, "destination\n").unwrap();
        fs::write(&other, "original\n").unwrap();
        let mut read = request("read", json!({ "file": other }));
        read.params["_hashline_requested_path"] = json!("other.txt");
        let tagged = crate::commands::read::handle_read(&read, &ctx);
        let other_tag = tagged.data["hashline_tag"].as_str().unwrap();
        let patch = format!(
            "[other.txt#{other_tag}]\nPUT 1:\n+changed\n[sample.txt#{source_tag}]\nMV dest.txt"
        );

        for preview in [true, false] {
            let response = handle_edit(
                &request(
                    "hashline_edit",
                    json!({ "patch": patch, "preview": preview }),
                ),
                &ctx,
            );
            assert!(!response.success, "{}", response.data);
            assert_eq!(response.data["message"], "edit: MV destination already exists: dest.txt. Nothing was changed; remove it first with REM if you mean to replace it.");
        }
        assert_eq!(fs::read(&other).unwrap(), b"original\n");
        assert_eq!(fs::read(&source).unwrap(), b"source\n");
        assert_eq!(fs::read(&dest).unwrap(), b"destination\n");
    }

    #[test]
    fn hashline_mv_after_rem_replaces_destination_and_is_undoable() {
        let (_temp, root, source, ctx, source_tag) = registered_fixture("source\n");
        let dest = root.join("dest.txt");
        fs::write(&dest, "destination\n").unwrap();
        let mut read = request("read", json!({ "file": dest }));
        read.params["_hashline_requested_path"] = json!("dest.txt");
        let tagged = crate::commands::read::handle_read(&read, &ctx);
        let dest_tag = tagged.data["hashline_tag"].as_str().unwrap();
        let case_insensitive = root.join("DEST.txt").exists();
        if std::env::var_os("AFT_REQUIRE_CASE_INSENSITIVE_TEST_VOLUME").is_some() {
            assert!(case_insensitive, "test volume must be case insensitive");
        }
        let move_path = if case_insensitive {
            "DEST.txt"
        } else {
            "dest.txt"
        };
        let has_entry = |name| {
            fs::read_dir(&root)
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == name)
        };
        let move_section = format!("[sample.txt#{source_tag}]\nMV {move_path}");
        let rem_section = format!("[dest.txt#{dest_tag}]\nREM");

        let patch = format!("{move_section}\n{rem_section}");
        let refused = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(!refused.success, "{}", refused.data);
        assert_eq!(refused.data["message"], format!("edit: MV destination already exists: {move_path}. Nothing was changed; remove it first with REM if you mean to replace it."));
        assert_eq!(fs::read(&source).unwrap(), b"source\n");
        assert_eq!(fs::read(&dest).unwrap(), b"destination\n");

        let patch =
            format!("[sample.txt#{source_tag}]\nPUT 1:\n+edited\n{rem_section}\n{move_section}");
        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(response.success, "{}", response.data);
        assert!(!source.exists());
        assert!(
            has_entry(move_path),
            "move must create the requested spelling: {move_path}"
        );
        assert_eq!(fs::read(root.join(move_path)).unwrap(), b"edited\n");

        let undo = crate::commands::undo::handle_undo(&request("undo", json!({})), &ctx);
        assert!(undo.success, "{}", undo.data);
        if !case_insensitive {
            // Nothing finished the step, as after a crash, but the content the
            // move wrote where REM had removed the file is still recognised.
            assert!(
                undo.data["external_change_checkpoint"].is_null(),
                "{}",
                undo.data
            );
        }
        assert_eq!(fs::read(&source).unwrap(), b"source\n");
        assert!(has_entry("dest.txt"));
        assert!(!has_entry("DEST.txt"));
        assert_eq!(fs::read(&dest).unwrap(), b"destination\n");
    }

    #[test]
    fn hashline_mv_case_only_rename_is_undoable() {
        let (_temp, root, _source, ctx, tag) = registered_fixture("source\n");
        if std::env::var_os("AFT_REQUIRE_CASE_INSENSITIVE_TEST_VOLUME").is_some() {
            assert!(
                root.join("SAMPLE.txt").exists(),
                "test volume must be case insensitive"
            );
        }
        let patch = format!("[sample.txt#{tag}]\nPUT 1:\n+edited\nMV SAMPLE.txt");
        let has_entry = |name| {
            fs::read_dir(&root)
                .unwrap()
                .any(|entry| entry.unwrap().file_name() == name)
        };

        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(response.success, "{}", response.data);
        assert!(has_entry("SAMPLE.txt"));
        assert!(!has_entry("sample.txt"));
        assert_eq!(fs::read(root.join("SAMPLE.txt")).unwrap(), b"edited\n");
        let rows = response.data["metadata"]["files"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["type"], "move");
        assert_eq!(rows[0]["sourcePath"], "sample.txt");
        assert_eq!(rows[0]["relativePath"], "SAMPLE.txt");
        assert_eq!(rows[0]["additions"], 1);
        assert_eq!(rows[0]["deletions"], 1);
        assert!(rows[0]["patch"]
            .as_str()
            .unwrap()
            .contains("\n-source\n+edited\n"));

        let undo = crate::commands::undo::handle_undo(&request("undo", json!({})), &ctx);
        assert!(undo.success, "{}", undo.data);
        assert!(has_entry("sample.txt"));
        assert!(!has_entry("SAMPLE.txt"));
        assert_eq!(fs::read(root.join("sample.txt")).unwrap(), b"source\n");
    }

    #[test]
    fn mv_duplicate_destinations_reject_before_mutation() {
        let (_temp, root, source, ctx, source_tag) = registered_fixture("source\n");
        let other = root.join("other.txt");
        let destination = root.join("destination.txt");
        fs::write(&other, "other\n").unwrap();
        let mut read = request("read", json!({ "file": other }));
        read.params["_hashline_requested_path"] = json!("other.txt");
        let other_read = crate::commands::read::handle_read(&read, &ctx);
        let other_tag = other_read.data["hashline_tag"].as_str().unwrap();
        let patch = format!(
            "[sample.txt#{source_tag}]\nMV destination.txt\n[other.txt#{other_tag}]\nMV destination.txt"
        );

        let rejection = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(!rejection.success, "{}", rejection.data);
        // The duplicate-destination refusal names the destination as the agent
        // wrote it and points at the second move when sections are ordered by canonical source path.
        assert_eq!(
            rejection.data["message"].as_str().unwrap_or_default(),
            "MV at patch line 2 moves a file to destination.txt, and another MV section moves a file there too; give each move its own destination."
        );
        assert_eq!(fs::read(&source).unwrap(), b"source\n");
        assert_eq!(fs::read(&other).unwrap(), b"other\n");
        assert!(!destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn hashline_patch_refuses_a_dangling_symlink() {
        use std::os::unix::fs::symlink;

        let (_temp, root, path, ctx, tag) = registered_fixture("one\ntwo\n");
        let link = root.join("alias.txt");
        symlink(&path, &link).unwrap();
        std::fs::remove_file(&path).unwrap();
        let patch = format!("[alias.txt#{tag}]\nCUT 1");

        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);

        assert!(!response.success, "{}", response.data);
        assert_eq!(response.data["code"], "dangling_symlink");
        assert!(link.is_symlink());
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_and_real_path_sections_share_one_canonical_transaction_unit() {
        use std::os::unix::fs::symlink;

        let (_temp, root, path, ctx, tag) = registered_fixture("one\ntwo\nthree\n");
        symlink(&path, root.join("alias.txt")).unwrap();
        let edit_request = request("hashline_edit", json!({}));
        assert_eq!(
            resolve_write_path(&edit_request, &ctx, &root, "sample.txt").unwrap(),
            resolve_write_path(&edit_request, &ctx, &root, "alias.txt").unwrap()
        );
        let patch = format!("[sample.txt#{tag}]\nCUT 1\n[alias.txt#{tag}]\nCUT 3");

        let response = handle_edit(&request("hashline_edit", json!({ "patch": patch })), &ctx);
        assert!(response.success, "{}", response.data);
        assert_eq!(std::fs::read(&path).unwrap(), b"two\n", "{}", response.data);
        assert_eq!(
            response.data["classifications"].as_array().unwrap().len(),
            1
        );
        assert_eq!(
            ctx.backup()
                .lock()
                .try_history(DEFAULT_SESSION_ID, &path)
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn server_preview_flag_is_not_validated_as_an_agent_argument() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = std::fs::canonicalize(temp.path()).expect("canonical root");
        let path = root.join("sample.txt");
        std::fs::write(&path, "alpha\nbeta\n").expect("fixture write");
        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(root.clone()),
                ..Default::default()
            },
        );
        ctx.hashline_bindings().register(
            &root,
            DEFAULT_SESSION_ID.to_string(),
            RegistrationRequest {
                configured_enabled: true,
                edit_slot_survives: true,
                read_slot_survives: true,
            },
        );

        let mut read = request("read", json!({ "file": path }));
        read.params["_hashline_requested_path"] = Value::String("sample.txt".to_string());
        let read_response = crate::commands::read::handle_read(&read, &ctx);
        let tag = read_response.data["hashline_tag"]
            .as_str()
            .expect("tagged read");
        let patch = format!("[sample.txt#{tag}]\nPUT 1:\n+omega");

        let preview = handle_edit(
            &request("hashline_edit", json!({ "patch": patch, "preview": true })),
            &ctx,
        );
        assert!(preview.success, "{}", preview.data);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "alpha\nbeta\n");
        assert!(preview.data["preview"].as_bool().unwrap_or(false));
    }

    #[test]
    fn unregistered_hashline_handler_refuses_direct_invocation() {
        let temp = tempfile::tempdir().expect("tempdir");
        let ctx = crate::test_context(
            default_language_provider_factory(),
            Config {
                project_root: Some(temp.path().to_path_buf()),
                ..Default::default()
            },
        );
        let response = handle_edit(&request("hashline_edit", json!({ "patch": "x" })), &ctx);
        assert!(!response.success);
        assert_eq!(response.data["code"], "hashline_parse_error");
    }
}
