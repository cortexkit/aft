use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::edit::{self, tool_launcher::ToolLauncher};
use crate::format::{self, BatchValidation, WrittenFile};
use crate::hashline::apply::{FileClassification, MutationState};
use crate::hashline::integration::{BindingGuard, DisplayFileBytes};
use crate::hashline::snapshot::{publish_edit_response_snapshot, AffectedRegion, LineRange};
use crate::hashline::transaction::{FileOutcome, FileRole, TransactionEnvelope};
use crate::runtime_drain::FileMutationGuard;

pub(super) fn pending(file: &FileOutcome) -> bool {
    file.mutation_state == MutationState::Applied
        && !file.remove_file
        && file.final_bytes.is_some()
        && file.final_tag.is_none()
        && file.tag_notice.is_none()
}

pub(super) fn append_syntax(
    ctx: &AppContext,
    root: &Path,
    envelope: &TransactionEnvelope,
    display: &[DisplayFileBytes],
    payload: &mut Value,
) {
    let policy = crate::sandbox_spawn::ToolLaunchPolicy::for_request(ctx);
    let mut outcomes = envelope.files.iter();
    let mut all_valid = None;
    let mut notices = String::new();
    if let Some(rows) = payload["metadata"]["files"].as_array_mut() {
        for (row, shown) in rows.iter_mut().zip(display) {
            let file = outcomes
                .next()
                .expect("display file has a transaction outcome");
            if shown.move_from.is_some() {
                outcomes.next();
            }
            let Some(source) = shown
                .after
                .as_deref()
                .and_then(|b| std::str::from_utf8(b).ok())
            else {
                continue;
            };
            let link = super::language_link_for_file(ctx, root, file);
            let path = link.as_deref().unwrap_or(&file.canonical_path);
            let syntax = edit::check_final_edit_syntax(&policy, path, source);
            if let Some(valid) = syntax.valid {
                row["syntax_valid"] = json!(valid);
                all_valid = Some(all_valid.unwrap_or(true) && valid);
                if !valid {
                    notices.push_str(&format!(
                        "\nWarning: the edit produced invalid syntax in {}. The change was kept.",
                        shown.requested_path
                    ));
                }
            }
            if let Some(reason) = syntax.skipped_reason {
                row["syntax_skipped_reason"] = json!(reason);
            }
        }
    }
    if let Some(valid) = all_valid {
        payload["syntax_valid"] = json!(valid);
    }
    if !notices.is_empty() {
        let output = payload["output"].as_str().unwrap_or_default();
        payload["output"] = json!(format!("{output}{notices}"));
    }
}

#[derive(Default)]
struct FileDetails {
    language_link: Option<PathBuf>,
    tag_context: Option<String>,
    format_attempted: bool,
    formatted: bool,
    format_changed_bytes: bool,
}

impl FileDetails {
    fn checked_path<'a>(&'a self, file: &'a FileOutcome) -> &'a Path {
        self.language_link
            .as_deref()
            .unwrap_or(&file.canonical_path)
    }
}

pub(super) struct PostWrite {
    details: BTreeMap<usize, FileDetails>,
    validation: Option<BatchValidation>,
}

pub(super) fn finish(
    ctx: &AppContext,
    guard: &BindingGuard,
    root: &Path,
    params: &Value,
    config: &Config,
    envelope: &mut TransactionEnvelope,
    baselines: &[(String, Vec<u8>)],
    mut mutation: FileMutationGuard<'_>,
) -> PostWrite {
    let tool_policy = &crate::sandbox_spawn::ToolLaunchPolicy::for_request(ctx);
    let baselines: BTreeMap<_, _> = baselines
        .iter()
        .map(|(path, bytes)| (path, bytes))
        .collect();
    let mut details = BTreeMap::new();
    for index in 0..envelope.files.len() {
        let file = &envelope.files[index];
        if !pending(file) {
            continue;
        }
        let moved = file.role == FileRole::MvDestination;
        let baseline_path = if moved {
            &envelope.files[index + 1].requested_path
        } else {
            &file.requested_path
        };
        let baseline = baselines
            .get(baseline_path)
            .and_then(|bytes| std::str::from_utf8(bytes).ok());
        let mut info = FileDetails {
            language_link: super::language_link_for_file(ctx, root, file),
            ..FileDetails::default()
        };
        let file = &mut envelope.files[index];
        if format::format_on_write_target(&file.canonical_path, config) {
            format_file(tool_policy, config, file, &mut info, baseline);
        }
        details.insert(index, info);
    }
    mutation.writes_finished();
    drop(mutation);

    let validation = if envelope.complete && edit::full_validation_requested(config, params) {
        let paths = details
            .iter()
            .filter_map(|(&index, info)| {
                let file = &envelope.files[index];
                (file.final_bytes.is_some() && file.canonical_path.is_file())
                    .then(|| info.checked_path(file).to_path_buf())
            })
            .collect::<Vec<_>>();
        edit::validate_written_files(tool_policy, &paths, config, params)
    } else {
        None
    };

    // Neither the formatter nor the checker runs under binding, path or undo
    // locks. Recheck our bytes under the binding and path locks before tagging.
    guard.with_binding_mut(|binding| {
        for (&index, info) in &mut details {
            let file = &mut envelope.files[index];
            let Some(bytes) = file.final_bytes.as_deref() else { continue };
            let _path_lock = edit::mutation::lock_files(&[&file.canonical_path]);
            if let Some(reason) = no_longer_ours(&file.canonical_path, bytes) {
                overtaken(file, reason, false);
                continue;
            }
            let snapshots = binding.snapshots_mut();
            if info.format_changed_bytes {
                snapshots.retire_formatted_path(&file.canonical_path);
            }
            let published = publish_edit_response_snapshot(
                snapshots, &file.canonical_path, &file.requested_path, bytes, &file.affected,
            );
            if let Some(rendered) = published.rendering {
                if snapshots.contains(&file.canonical_path, &rendered.tag) {
                    file.final_tag = Some(rendered.tag);
                    if info.formatted {
                        info.tag_context = Some(rendered.text);
                    }
                } else {
                    file.tag_notice = Some("Final tag collides with an earlier version; read the file before editing it again.".into());
                }
            } else {
                file.tag_notice = published.notice;
            }
            if file.final_tag.is_none() {
                file.classification = FileClassification::AppliedTagUnavailable;
            }
        }
    });
    PostWrite {
        details,
        validation,
    }
}

fn format_file(
    tool_policy: &dyn ToolLauncher,
    config: &Config,
    file: &mut FileOutcome,
    info: &mut FileDetails,
    baseline: Option<&str>,
) {
    let bytes = file
        .final_bytes
        .as_deref()
        .expect("pending write has bytes");
    info.format_attempted = true;
    if let Some(reason) = no_longer_ours(&file.canonical_path, bytes) {
        overtaken(file, reason, true);
        return;
    }
    let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Format);
    let result = format::auto_format_write_target(
        tool_policy,
        &file.canonical_path,
        config,
        WrittenFile {
            bytes,
            lock_held: false,
            language_link: info.language_link.as_deref(),
        },
    );
    file.format_skipped_reason = result.skipped_reason;
    for warning in result.warnings {
        if !file.warnings.contains(&warning) {
            file.warnings.push(warning);
        }
    }
    let overtaken_reason = match file.format_skipped_reason.as_deref() {
        Some("file_changed") => Some("file_changed"),
        Some("file_deleted") => Some("file_deleted"),
        _ => None,
    };
    if let Some(reason) = overtaken_reason {
        overtaken(file, reason, true);
        return;
    }
    info.formatted = result.formatted;
    if let Some(text) = result.text.filter(|text| text.as_bytes() != bytes) {
        let unformatted = std::str::from_utf8(bytes).unwrap_or_default();
        file.affected = formatted_region(baseline, unformatted, &text);
        file.final_bytes = Some(text.into_bytes());
        info.format_changed_bytes = true;
    }
}

fn formatted_region(baseline: Option<&str>, unformatted: &str, final_text: &str) -> AffectedRegion {
    let mut ranges = Vec::new();
    for before in baseline.into_iter().chain(std::iter::once(unformatted)) {
        let diff = edit::construct_diff(before, final_text);
        for op in diff.ops() {
            if op.tag() != similar::DiffTag::Equal {
                let range = op.new_range();
                // A deletion needs at least one surviving neighbour for a gap edit.
                ranges.push(LineRange::new(
                    range.start + 1,
                    range.end.max(range.start + 1),
                ));
            }
        }
    }
    AffectedRegion::new(ranges)
}

fn no_longer_ours(path: &Path, expected: &[u8]) -> Option<&'static str> {
    match edit::mutation::read_regular_text(path) {
        Ok(text) if text.as_bytes() == expected => None,
        Err(error) if error.kind() == ErrorKind::NotFound => Some("file_deleted"),
        _ => Some("file_changed"),
    }
}

fn overtaken(file: &mut FileOutcome, reason: &str, before_format: bool) {
    let path = file.requested_path.as_str();
    if before_format {
        file.format_skipped_reason = Some(reason.into());
        file.tag_notice = edit::overtaken_edit_notice(Some(reason), Some(path));
    } else {
        file.tag_notice = Some(if reason == "file_deleted" {
            format!("{path} was deleted after the edit, before its final tag could be made.")
        } else {
            format!("{path} changed after the edit, so the newer version was kept. Read it before editing it again.")
        });
    }
    file.classification = FileClassification::AppliedTagUnavailable;
    file.final_bytes = None;
}

impl PostWrite {
    pub(super) fn tag_context(&self, index: usize) -> Option<&str> {
        self.details.get(&index)?.tag_context.as_deref()
    }

    pub(super) fn append_to(
        &self,
        payload: &mut Value,
        envelope: &TransactionEnvelope,
        display: &[DisplayFileBytes],
    ) {
        let mut output = payload["output"].as_str().unwrap_or_default().to_owned();
        let mut by_path = BTreeMap::new();
        for (&index, info) in &self.details {
            let file = &envelope.files[index];
            let path = file.requested_path.as_str();
            by_path.insert(path, (file, info));
            if info.formatted {
                output.push_str(&format!("\nFormatted {path}"));
                if info.format_changed_bytes && file.final_tag.is_some() {
                    output.push_str(
                        "; use the returned tag and line numbers, not the pre-format positions.",
                    );
                }
            }
        }
        if let Some(files) = payload["metadata"]["files"].as_array_mut() {
            for (file, shown) in files.iter_mut().zip(display) {
                if shown.remove_file || (shown.unconfirmed.is_some() && shown.after.is_none()) {
                    continue;
                }
                if let Some((outcome, info)) = by_path.get(shown.requested_path.as_str()) {
                    if info.format_attempted {
                        file["formatted"] = json!(info.formatted);
                        if let Some(reason) = &outcome.format_skipped_reason {
                            file["format_skipped_reason"] = json!(reason);
                        }
                    }
                    if let Some(validation) = &self.validation {
                        validation.append_to(info.checked_path(outcome), file);
                    }
                }
            }
        }
        if let Some(validation) = &self.validation {
            output.push('\n');
            output.push_str(&validation.summary());
        }
        payload["output"] = json!(output);
    }
}
