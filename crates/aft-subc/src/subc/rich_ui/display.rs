//! Optional provider-owned display publication, isolated from runner replies.
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, Instant};

use super::{
    outbox::{self, Identity, Outbox},
    records,
};
use crate::bash_background::frames::BashBodies;
use aft_base::protocol::catalog_presence::CatalogPresence;
use aft_base::protocol::module_list::{Listing, ModuleList};
use cortexkit_role_tool_display::{
    schema::{validate_completion, validate_record},
    DisplayKind, DisplayLimits,
};
use serde_json::{json, Value};
use subc_client_rs::{CallError, CallOptions, CloseRouteOptions, RouteHandle, SubcConsumer};
use subc_protocol::{BindIdentity, Principal, RouteTarget};

pub(crate) mod bash_tail;
mod capture;
pub(super) mod counters;
mod diagnostics;
mod edit_hunks;
mod notice_pull;
mod store;
#[cfg(test)]
pub(in crate::subc) use capture::with_detail_byte_limit_for_test;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
pub use capture::{test_record_pin, with_test_resolver};
use counters::{count, Counter::*};
pub(crate) use notice_pull::publish_pending_notice;
#[cfg(all(test, unix))]
pub(in crate::subc) use notice_pull::TestAwaitedCards;
pub(in crate::subc) use notice_pull::{stage_notice, AwaitedCards};

struct Writer {
    outbox: parking_lot::Mutex<Outbox>,
    wake: tokio::sync::mpsc::Sender<()>,
    limits: parking_lot::Mutex<cortexkit_role_tool_display::DisplayLimits>,
    store: store::Store,
}
const ADMISSION_WAIT: Duration = Duration::from_millis(50);
static SENDER: OnceLock<Writer> = OnceLock::new();

#[cfg(test)]
thread_local! {
    /// Replaces the admission wait on the current thread only. A test that
    /// releases a contended lock "soon" uses a long wait, so it doesn't depend
    /// on being scheduled within the 50 ms production window.
    static ADMISSION_WAIT_FOR_TEST: std::cell::Cell<Option<Duration>> =
        const { std::cell::Cell::new(None) };
}

fn admission_wait() -> Duration {
    #[cfg(test)]
    if let Some(wait) = ADMISSION_WAIT_FOR_TEST.with(std::cell::Cell::get) {
        return wait;
    }
    ADMISSION_WAIT
}

#[cfg(test)]
static EMPTY_OUTBOX_SCANNED: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[cfg(test)]
pub(crate) async fn wait_for_empty_outbox_scan_for_test() {
    EMPTY_OUTBOX_SCANNED.notified().await;
}

type Captures = Mutex<HashMap<String, Arc<Mutex<Capture>>>>;
static CALLS: LazyLock<Captures> = LazyLock::new(Default::default);
thread_local! { static ACTIVE: RefCell<Option<Arc<Mutex<Capture>>>> = const { RefCell::new(None) }; }

pub(crate) fn key(key: &crate::db::call_ledger::Key) -> String {
    format!("{}:{}{}", key.carrier.len(), key.carrier, key.call_key)
}

pub(crate) struct Capture {
    identity: Identity,
    capture_key: String,
    tool: String,
    root: PathBuf,
    write_input_path: Option<PathBuf>,
    began: Option<Instant>,
    processing_ms: u64,
    held_at: Option<Instant>,
    held_ms: Option<u64>,
    consent_denied: bool,
    read_side: Option<capture::ReadSideRecord>,
    record_sent: bool,
    launch_admitted: bool,
    deferred_persisted: bool,
    finished: bool,
    files: Vec<FileChange>,
    page_failure: Option<&'static str>,
    patch_misses: HashMap<usize, PatchMissDiagnostic>,
    patch_miss_bytes: usize,
    file_snapshot: Option<(Value, Option<Value>)>,
    bash: Option<BashBodies>,
    terminal_bash: Option<BashBodies>,
    deferred: bool,
    terminal: bool,
    // A bash task can exit before its launch reply is sent. The cached exit
    // facts are published only once this is true: the task's stored record
    // shows a reply was produced for a deferred call and no completion was
    // attempted yet, so the completion is written exactly once.
    completion_claimed: bool,
}

struct PatchMissDiagnostic {
    hunk_index: usize,
    body: Value,
}

#[derive(Clone)]
struct FileChange {
    path: PathBuf,
    remote_resource: bool,
    initial_path: PathBuf,
    old_path: Option<PathBuf>,
    input_path: Option<PathBuf>,
    initial_input_path: Option<PathBuf>,
    before: Option<String>,
    after: Option<String>,
    change: &'static str,
    existed_before: bool,
    exists_after: bool,
}

#[cfg(test)]
#[derive(Clone)]
struct Publication {
    identity: Identity,
    kind: DisplayKind,
    body: Value,
    batch_start: usize,
}
#[cfg(test)]
thread_local! { static TEST_SINK: RefCell<Option<Vec<Publication>>> = const { RefCell::new(None) }; }
#[cfg(all(unix, any(test, feature = "test-hooks")))]
mod routed_test_sink;
#[cfg(all(unix, any(test, feature = "test-hooks")))]
pub use routed_test_sink::RoutedTestSink;

pub(crate) fn enabled() -> bool {
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    if routed_test_sink::active() {
        return true;
    }
    writer_enabled()
}

fn writer_enabled() -> bool {
    #[cfg(test)]
    if TEST_SINK.with(|sink| sink.borrow().is_some()) {
        return true;
    }
    SENDER.get().is_some()
}

/// The most bytes a detail body may hold once published; text past it is cut.
/// Producers can stop reading their output there.
pub(crate) fn detail_byte_limit() -> u64 {
    #[cfg(test)]
    if let Some(limit) = capture::detail_byte_limit_override() {
        return limit;
    }
    SENDER
        .get()
        .and_then(|writer| {
            writer
                .limits
                .try_lock()
                .map(|limits| limits.max_detail_bytes)
        })
        .unwrap_or_else(|| outbox::ceilings().max_detail_bytes)
}

// Module-mode publication is on by default, with an explicit opt-out.
fn display_switch() -> Result<(), &'static str> {
    match std::env::var("AFT_TOOL_DISPLAY").as_deref() {
        Ok("0") => Err("opt_out"),
        _ => Ok(()),
    }
}

pub fn health() -> Value {
    let enabled = SENDER.get().is_some();
    let reason = if enabled {
        None
    } else if let Err(reason) = display_switch() {
        Some(reason)
    } else if std::env::var("SUBC_MODULE_ID").as_deref() != Ok("aft") {
        Some("not_module")
    } else if !crate::subc::registration::identity_ready() {
        Some("consumer_identity_missing")
    } else {
        Some("not_started")
    };
    json!({"enabled": enabled, "reason": reason, "last_error": diagnostics::health(), "zero_counters_omitted": true,
        "counters": counters::snapshot()})
}

pub(in crate::subc) fn register(
    ledger_key: &crate::db::call_ledger::Key,
    route: &crate::subc::RouteIdentity,
    call: &subc_protocol::tool_call::ToolCallRequest,
) {
    register_in(&CALLS, ledger_key, route, call);
}

fn register_in(
    registry: &Captures,
    ledger_key: &crate::db::call_ledger::Key,
    route: &crate::subc::RouteIdentity,
    call: &subc_protocol::tool_call::ToolCallRequest,
) {
    // The outer key is used only by execution's existing replay ledger. An
    // origin-only, keyless forward is display-free until it has durable
    // display-attempt retention independent of execution replay.
    if call.call_key.is_none() {
        count(RegisterNoCallKey);
        return;
    }
    let enabled = writer_enabled();
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    let enabled = enabled || routed_test_sink::contains(&key(ledger_key));
    if !enabled {
        count(RegisterDisabled);
        if display_switch().is_err() {
            count(RegisterOptOut);
        }
        return;
    }
    let candidate_pin = match &call.origin {
        Some(origin) => origin.schema_pin.as_deref(),
        None => call.schema_pin.as_deref(),
    };
    let read_side = capture::resolve_on_registration(&call.name, candidate_pin);
    let shipped_tool = read_side.is_some()
        || matches!(
            call.name.as_str(),
            "bash" | "edit" | "write" | "patch" | "apply_patch"
        );
    if !shipped_tool {
        count(RegisterUnsupportedTool);
        return;
    }
    let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
        principal_id: Some(principal),
        ..
    } = &route.spawn_principal
    else {
        count(RegisterUnattested);
        return;
    };
    // Plugin routes are direct/unverified. The harness name is not evidence:
    // an attested runner can legitimately use the same harness as a plugin.
    let Some(module_id) = principal.strip_prefix("reserved:") else {
        count(RegisterNotReserved);
        return;
    };
    // Basal's inner program calls are not runner tool calls. Only an explicit
    // origin can associate one with a runner's transcript call.
    if (module_id == "basal" || route.run_owner.is_some()) && call.origin.is_none() {
        count(RegisterInnerCall);
        return;
    }
    let (runner, call_key, pin) = if let Some(origin) = &call.origin {
        (
            origin.carrier.clone(),
            Some(origin.call_key.clone()),
            origin.schema_pin.clone(),
        )
    } else {
        (
            Principal::Reserved {
                module_id: module_id.into(),
            },
            call.call_key.clone(),
            call.schema_pin.clone(),
        )
    };
    let (Some(call_key), Some(schema_pin)) = (call_key, pin) else {
        count(RegisterMissingIdentity);
        return;
    };
    if subc_protocol::tool_call::validate_call_key(&call_key).is_err() {
        count(RegisterInvalidCallKey);
        return;
    }
    if subc_protocol::tool_call::validate_schema_pin(&schema_pin).is_err() {
        count(RegisterInvalidPin);
        return;
    }
    // A read-side producer was admitted for this exact pin above.
    let known_view = read_side.is_some() || crate::subc::tool_views::view(&schema_pin).is_some();
    if !known_view {
        count(RegisterUnknownView);
        return;
    }
    let identity = Identity {
        runner,
        call_key,
        schema_pin,
    };
    if let Ok(mut calls) = registry.lock() {
        calls.retain(|_, capture| capture.try_lock().map_or(true, |capture| !capture.finished));
        if calls.len() >= 64 {
            count(RegisterCallCap);
            return;
        }
        if calls.contains_key(&key(ledger_key)) {
            count(RegisterExisting);
            return;
        }
        calls.entry(key(ledger_key)).or_insert_with(|| {
            count(Registered);
            Arc::new(Mutex::new(Capture {
                identity,
                capture_key: key(ledger_key),
                tool: call.name.clone(),
                root: route.project_root.clone(),
                write_input_path: if call.name == "write" {
                    absolute_input_path(call.arguments.get("path").and_then(Value::as_str))
                } else {
                    None
                },
                began: None,
                processing_ms: 0,
                held_at: None,
                held_ms: None,
                consent_denied: false,
                read_side: read_side.map(|entry| {
                    capture::ReadSideRecord::new(
                        entry,
                        &call.arguments,
                        capture::page_detail_limit(&call.name, candidate_pin),
                    )
                }),
                record_sent: false,
                launch_admitted: false,
                deferred_persisted: false,
                finished: false,
                files: Vec::new(),
                page_failure: None,
                patch_misses: HashMap::new(),
                patch_miss_bytes: 0,
                file_snapshot: None,
                bash: None,
                terminal_bash: None,
                deferred: false,
                terminal: false,
                completion_claimed: false,
            }))
        });
    } else {
        count(RegisterLock);
    }
}

struct Guard(Option<Arc<Mutex<Capture>>>);

impl Drop for Guard {
    fn drop(&mut self) {
        ACTIVE.with(|slot| {
            slot.replace(self.0.take());
        });
    }
}

pub(crate) struct ActiveCall {
    _display: Guard,
    _tool_facts: aft_tools::capture::Guard,
}

pub(crate) fn enter(key_value: Option<&crate::db::call_ledger::Key>) -> ActiveCall {
    crate::subc::lower_hooks::register();
    let capture = key_value.and_then(|key_value| CALLS.lock().ok()?.get(&key(key_value)).cloned());
    let mut facts = None;
    if let Some(capture) = &capture {
        if let Ok(mut capture) = capture.lock() {
            capture.began.get_or_insert_with(Instant::now);
            end_person_wait(&mut capture);
            if let Some(read_side) = &capture.read_side {
                facts = Some(read_side.facts.clone());
            }
        }
    }
    ActiveCall {
        _display: Guard(ACTIVE.with(|slot| slot.replace(capture))),
        _tool_facts: aft_tools::capture::enter(facts),
    }
}

pub(crate) fn file(
    file: &str,
    old_path: Option<&str>,
    before: Option<&str>,
    after: Option<&str>,
    change: &'static str,
    input_paths: Option<(&str, Option<&str>)>,
) {
    ACTIVE.with(|slot| {
        let active = slot.borrow();
        let Some(capture) = active.as_ref() else {
            return;
        };
        let Ok(mut capture) = capture.lock() else {
            return;
        };
        let (input_path, old_input_path) = match input_paths {
            Some((path, old)) => (absolute_input_path(Some(path)), absolute_input_path(old)),
            None => (capture.write_input_path.clone(), None),
        };
        // GitHub comment addresses identify remote resources, not local paths.
        let remote_resource = file.starts_with("issue://") || file.starts_with("pr://");
        let path = PathBuf::from(file);
        let path = if path.is_absolute() || remote_resource {
            path
        } else {
            capture.root.join(path)
        };
        let old_path = old_path.map(PathBuf::from).map(|path| {
            if path.is_absolute() {
                path
            } else {
                capture.root.join(path)
            }
        });
        if let Some(entry) = capture.files.iter_mut().find(|entry| {
            // A move into a previously deleted path is a separate change.
            (entry.path == path && (old_path.is_none() || entry.exists_after))
                || old_path.as_ref() == Some(&entry.path)
        }) {
            entry.after = after.map(str::to_owned);
            entry.exists_after = change != "deleted";
            entry.path = path;
            entry.input_path = input_path;
            if change != "modified" {
                entry.change = change;
                if entry.old_path.is_none() {
                    entry.old_path = old_path;
                }
            }
        } else {
            capture.files.push(FileChange {
                initial_path: old_path.as_ref().unwrap_or(&path).clone(),
                initial_input_path: if old_path.is_some() {
                    old_input_path
                } else {
                    input_path.clone()
                },
                input_path,
                path,
                remote_resource,
                old_path,
                before: before.map(str::to_owned),
                after: after.map(str::to_owned),
                change,
                existed_before: change != "created",
                exists_after: change != "deleted",
            });
        }
    });
}

fn absolute_input_path(path: Option<&str>) -> Option<PathBuf> {
    path.map(PathBuf::from).filter(|path| path.is_absolute())
}

fn relative(root: &Path, path: &Path) -> Option<String> {
    // Resolve the nearest existing ancestor too: a newly created file can live
    // under a symlink, and a deleted file no longer canonicalizes by itself.
    let mut ancestor = path;
    let mut suffix = Vec::new();
    let resolved = loop {
        match ancestor.canonicalize() {
            Ok(path) => break path,
            Err(_) => {
                suffix.push(ancestor.file_name()?);
                ancestor = ancestor.parent()?;
            }
        }
    };
    let mut resolved = resolved;
    for component in suffix.into_iter().rev() {
        resolved.push(component);
    }
    let root = root.canonicalize().ok()?;
    let relative = resolved
        .strip_prefix(root)
        .ok()?
        .to_str()?
        .replace('\\', "/");
    cortexkit_role_tool_display::schema::validate_project_path(&relative).then_some(relative)
}

fn file_bodies(capture: &Capture, success: bool) -> (Value, Option<Value>) {
    let mut record = json!({"outcome": if success {"success"} else if capture.files.is_empty() {"error"} else {"partial"}, "fileCount":0,"modifiedCount":0,"createdCount":0,"deletedCount":0,"movedCount":0});
    let mut files = Vec::new();
    let mut hunks = edit_hunks::Hunks::default();
    // Each edited file's place in the shared hunk list: (file index, first hunk, hunk count).
    let mut file_hunks = Vec::new();
    let (mut added, mut removed, mut known) = (0u64, 0u64, true);
    let mut changes = capture.files.clone();
    changes.sort_by(|a, b| a.path.cmp(&b.path));
    for mut change in changes {
        if !change.existed_before && !change.exists_after {
            continue;
        }
        change.change = if !change.existed_before {
            "created"
        } else if !change.exists_after {
            change.path = change.initial_path.clone();
            "deleted"
        } else if change.path != change.initial_path {
            "moved"
        } else {
            "modified"
        };
        if change.change == "modified" && change.before == change.after {
            continue;
        }
        let category = format!("{}Count", change.change);
        record["fileCount"] = json!(record["fileCount"].as_u64().unwrap() + 1);
        record[&category] = json!(record[&category].as_u64().unwrap() + 1);
        let path = if change.remote_resource {
            None
        } else {
            relative(&capture.root, &change.path)
        };
        let old_path = change.old_path.as_ref().map(|old| {
            if crate::edit::case_rename::is_case_only_alias(&change.path, old) {
                // Resolving the old spelling now finds the renamed file.
                // Retain the old leaf after checking the project boundary.
                let mut relative = PathBuf::from(path.as_deref()?);
                relative.set_file_name(old.file_name()?);
                let relative = relative.to_str()?.replace('\\', "/");
                return cortexkit_role_tool_display::schema::validate_project_path(&relative)
                    .then_some(relative);
            }
            relative(&capture.root, old)
        });
        let mut entry = json!({"change":change.change});
        let outside = path.is_none() || old_path.as_ref().is_some_and(Option::is_none);
        let old_path = old_path.flatten().filter(|_| change.change == "moved");
        if outside {
            record["location"] = json!("outside_project");
            entry["location"] = json!("outside_project");
        }
        if !change.remote_resource {
            let native_path = aft_tools::capture::native_path;
            if let Some(path) = path.as_deref().or_else(|| native_path(&change.path)) {
                entry["path"] = json!(path);
            }
            if change.change == "moved" {
                if let Some(path) = old_path
                    .as_deref()
                    .or_else(|| change.old_path.as_deref().and_then(native_path))
                {
                    entry["oldPath"] = json!(path);
                }
            }
        }
        if let (Some(before), Some(after)) = (change.before.as_deref(), change.after.as_deref()) {
            let counts = crate::edit::compute_diff_counts(before, after);
            added += counts["additions"].as_u64().unwrap_or(0);
            removed += counts["deletions"].as_u64().unwrap_or(0);
            if capture.tool == "edit" {
                let first = hunks.items.len();
                edit_hunks::diff(&mut hunks, before, after);
                file_hunks.push((files.len(), first, hunks.items.len() - first));
            } else {
                let relative_paths = path
                    .as_deref()
                    .filter(|_| !outside)
                    .map(|path| (old_path.as_deref().unwrap_or(path), path));
                entry["diff"] = json!(unified_diff(&change, before, after, relative_paths));
            }
        } else {
            known = false;
        }
        files.push(entry);
    }
    if files.len() > 1 {
        // An edit's hunks share one list in file order. With two or more files,
        // each file names its own run of hunks so the page can draw them under
        // that file's name. A page about one file needs no split.
        for (index, first, count) in file_hunks {
            files[index]["firstHunk"] = json!(first);
            files[index]["hunkCount"] = json!(count);
        }
    }
    if !success {
        record["outcome"] = json!(if files.is_empty() { "error" } else { "partial" });
    }
    if known && !files.is_empty() {
        record["addedLines"] = json!(added);
        record["removedLines"] = json!(removed);
    }
    if let [file] = files.as_slice() {
        if let Some(path) = file["path"].as_str() {
            records::fields::set_file_path(
                record.as_object_mut().unwrap(),
                ("path", "absolutePath"),
                path.to_owned(),
            );
        }
    }
    let detail = (!files.is_empty()).then(|| {
        let mut detail = json!({"schema":"aft/files-detail/1","revision":1,"files":files});
        if let Some(location) = record.get("location") {
            detail["location"] = location.clone();
        }
        hunks.attach(&mut detail);
        detail
    });
    let detail = if capture.tool == "edit" {
        detail.and_then(|detail| records::cut_detail(detail, crate::edit::DIFF_RESPONSE_BUDGET))
    } else {
        detail
    };
    (record, detail)
}

fn unified_diff(
    change: &FileChange,
    before: &str,
    after: &str,
    relative_paths: Option<(&str, &str)>,
) -> String {
    // Use the call's absolute spellings for display, not the resolved paths
    // used to track mutations. A relative input has no absolute spelling.
    let old_abs = change
        .initial_input_path
        .as_ref()
        .unwrap_or(&change.initial_path);
    let new_abs = change.input_path.as_ref().unwrap_or(&change.path);
    if change.change == "moved" && before == after {
        return match relative_paths {
            Some((old, new)) => format!("rename from {old}\nrename to {new}\n"),
            None => format!(
                "rename from {}\nrename to {}\n",
                old_abs.display(),
                new_abs.display()
            ),
        };
    }
    let old = match (change.change, relative_paths) {
        ("created", _) => "/dev/null".into(),
        (_, Some((old, _))) => format!("a/{old}").into(),
        (_, None) => old_abs.to_string_lossy(),
    };
    let new = match (change.change, relative_paths) {
        ("deleted", _) => "/dev/null".into(),
        (_, Some((_, new))) => format!("b/{new}").into(),
        (_, None) => new_abs.to_string_lossy(),
    };
    similar::TextDiff::from_lines(before, after)
        .unified_diff()
        .header(&old, &new)
        .to_string()
}

pub(crate) use edit_hunks::capture_no_match as edit_no_match;

pub(crate) fn file_page_failure(failure: crate::commands::FilePageFailure<'_>) {
    use crate::commands::FilePageFailure;
    ACTIVE.with(|slot| {
        let active = slot.borrow();
        let Some(mut capture) = active.as_ref().and_then(|capture| capture.lock().ok()) else {
            return;
        };
        let patch = matches!(capture.tool.as_str(), "patch" | "apply_patch");
        match failure {
            FilePageFailure::WriteDirectory if capture.tool == "write" => {
                capture.page_failure = Some("write_directory");
            }
            FilePageFailure::PatchParse if patch => {
                capture.page_failure = Some("patch_parse");
            }
            FilePageFailure::PatchMiss {
                path,
                failure_index,
                hunk_index,
                miss,
            } if patch && relative(&capture.root, path).is_some() => {
                let mut diagnostic = edit_hunks::patch_miss(miss);
                let bytes = serde_json::to_vec(&diagnostic["hunks"])
                    .expect("patch hunks")
                    .len();
                if capture.patch_miss_bytes + bytes > crate::edit::DIFF_RESPONSE_BUDGET {
                    diagnostic.as_object_mut().unwrap().remove("hunks");
                    diagnostic["truncated"] = json!(true);
                } else {
                    capture.patch_miss_bytes += bytes;
                }
                capture.patch_misses.insert(
                    failure_index,
                    PatchMissDiagnostic {
                        hunk_index,
                        body: diagnostic,
                    },
                );
            }
            _ => {}
        }
    });
}

fn emit(capture: &Capture, kind: DisplayKind, body: Value) -> bool {
    emit_batch(capture, vec![(kind, body)])
}

fn emit_batch(capture: &Capture, mut snapshots: Vec<(DisplayKind, Value)>) -> bool {
    let read_side_schema = capture
        .read_side
        .as_ref()
        .map(capture::ReadSideRecord::schema);
    let schema = if let Some(schema) = read_side_schema.as_ref() {
        schema
    } else {
        let Some(view) = crate::subc::tool_views::view(&capture.identity.schema_pin) else {
            count(EmitUnknownView);
            return false;
        };
        &view.record_schema
    };
    snapshots.retain(|(kind, body)| {
        let Some(map) = body.as_object() else {
            count(EmitNotObject);
            return false;
        };
        let valid = match kind {
            DisplayKind::Record => validate_record(map, schema),
            DisplayKind::Completion => validate_completion(map, schema),
            _ => cortexkit_role_tool_display::schema::validate_detail(map),
        };
        if valid.is_err() {
            count(match kind {
                DisplayKind::Record => EmitInvalidRecord,
                DisplayKind::Completion => EmitInvalidCompletion,
                _ => EmitInvalidDetail,
            });
            return false;
        }
        true
    });
    if snapshots.is_empty() {
        return false;
    }
    #[cfg(all(unix, any(test, feature = "test-hooks")))]
    if routed_test_sink::publish(&capture.capture_key, &snapshots) {
        for _ in &snapshots {
            count(Emitted);
        }
        return true;
    }
    #[cfg(test)]
    if TEST_SINK.with(|sink| {
        if let Some(sink) = sink.borrow_mut().as_mut() {
            let batch_start = sink.len();
            sink.extend(snapshots.iter().map(|(kind, body)| Publication {
                identity: capture.identity.clone(),
                kind: kind.clone(),
                body: body.clone(),
                batch_start,
            }));
            true
        } else {
            false
        }
    }) {
        for _ in &snapshots {
            count(Emitted);
        }
        return true;
    }
    if capture.uses_read_side() && capture::is_test_pin(&capture.tool, &capture.identity.schema_pin)
    {
        count(EmitNoSender);
        return false;
    }
    let Some(writer) = SENDER.get() else {
        count(EmitNoSender);
        return false;
    };
    let admitted = enqueue_batch(writer, capture.identity.clone(), snapshots);
    for _ in 0..admitted {
        count(Emitted);
    }
    admitted != 0
}

fn enqueue_batch(
    writer: &Writer,
    identity: Identity,
    mut snapshots: Vec<(DisplayKind, Value)>,
) -> usize {
    let has_detail = snapshots
        .iter()
        .any(|(kind, _)| *kind == DisplayKind::Detail);
    let lock_failed = |reason, has_detail| {
        count(reason);
        if has_detail {
            count(EnqueueDetailWaitExpired);
        }
        0
    };
    // Both admission locks share one deadline. Snapshot the limits and drop
    // that guard before trying the outbox; no holder needs both locks at once.
    let wait = admission_wait();
    let deadline = Instant::now() + wait;
    let limits = match writer.limits.try_lock_for(wait) {
        Some(guard) => guard.clone(),
        None => return lock_failed(EnqueueLimitsLock, has_detail),
    };
    snapshots.retain_mut(|(kind, body)| {
        if *kind == DisplayKind::Detail {
            let Some(cut) = records::cut_detail(body.take(), limits.max_detail_bytes as usize)
            else {
                count(EnqueueDetailTooLarge);
                return false;
            };
            *body = cut;
        }
        true
    });
    let Some(batch) = outbox::PreparedBatch::new(identity, snapshots, &limits) else {
        return 0;
    };
    let has_detail = batch.contains_detail();
    let Some(mut outbox) = writer
        .outbox
        .try_lock_for(deadline.saturating_duration_since(Instant::now()))
    else {
        return lock_failed(EnqueueOutboxLock, has_detail);
    };
    let admitted = outbox.admit_batch(batch, Instant::now());
    drop(outbox);
    if admitted != 0 {
        crate::late_result_bus::display_committed();
        match writer.wake.try_send(()) {
            Ok(()) => {}
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => count(WakeCoalesced),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => count(WakeClosed),
        }
    }
    admitted
}

/// Called only for newly executed keyed calls, never for ledger replays.
pub(crate) fn reply(
    ledger_key: &crate::db::call_ledger::Key,
    held: bool,
    error: bool,
    reason: Option<&str>,
) {
    reply_in(&CALLS, ledger_key, held, error, reason);
}

fn reply_in(
    registry: &Captures,
    ledger_key: &crate::db::call_ledger::Key,
    held: bool,
    error: bool,
    reason: Option<&str>,
) {
    let capture_key = key(ledger_key);
    let capture = registry
        .lock()
        .ok()
        .and_then(|calls| calls.get(&capture_key).cloned());
    let Some(capture) = capture else {
        return;
    };
    let may_retire = if let Ok(mut capture) = capture.lock() {
        publish_reply(&mut capture, held, error, reason);
        capture.can_retire()
    } else {
        false
    };
    if may_retire {
        retire_capture(registry, &capture_key, false);
    }
}

fn publish_reply(capture: &mut Capture, held: bool, error: bool, reason: Option<&str>) {
    if capture.finished {
        return;
    }
    let duration = capture
        .began
        .map_or(0, |began| began.elapsed().as_millis() as u64)
        .saturating_add(capture.processing_ms);
    if held {
        let running = reason == Some("running");
        if running {
            capture.deferred = true;
        }
        if !capture.record_sent {
            let mut body = if running {
                capture
                    .bash
                    .as_ref()
                    .map(|bodies| bodies.facts.clone())
                    .unwrap_or_else(|| json!({}))
            } else {
                json!({})
            };
            body["durationMs"] = json!(duration);
            body["outcome"] = json!("held");
            body["reason"] = json!(if running { "running" } else { "consent" });
            capture.set_file_origin(&mut body);
            if capture.is_file_tool() {
                records::fields::take_file_origin(&mut body);
            }
            if capture.tool == "bash" {
                body["phase"] = json!(if running {
                    "background_started"
                } else {
                    "held"
                });
                if body.get("execution").is_none() {
                    body["execution"] = json!("local");
                }
                if running {
                    let fields = body.as_object_mut().unwrap();
                    fields.remove("exitCode");
                    fields.remove("endReason");
                    fields.remove("runDurationMs");
                }
            }
            let admitted = emit(capture, DisplayKind::Record, body);
            capture.launch_admitted = running && admitted;
            capture.record_sent = true;
            capture.processing_ms = duration;
            capture.began = None;
        }
        if !running && capture.held_at.is_none() {
            capture.processing_ms = duration;
            capture.began = None;
            capture.held_at = Some(Instant::now());
        }
        if capture.deferred && capture.terminal {
            emit_bash_completion(capture);
        }
        return;
    }
    end_person_wait(capture);
    let completion = capture.record_sent;
    let mut tail = None;
    let (mut body, detail) = if capture.tool == "bash" {
        capture
            .bash
            .as_ref()
            .or(capture.terminal_bash.as_ref())
            .cloned()
            .map(|bodies| {
                let (detail, output_tail) = capture
                    .terminal_bash
                    .as_ref()
                    .map(|terminal| (terminal.detail.clone(), terminal.tail.clone()))
                    .unwrap_or((bodies.detail, bodies.tail));
                tail = output_tail;
                (bodies.facts, Some(detail))
            })
            .unwrap_or_else(|| {
                (
                    json!({"outcome":"error","execution":"local","phase":"foreground_finished"}),
                    None,
                )
            })
    } else if capture.uses_read_side() {
        (
            json!({"outcome": if error { "error" } else { "success" }}),
            None,
        )
    } else {
        capture.file_snapshot.clone().unwrap_or_else(|| {
            if capture.files.is_empty() {
                file_bodies(capture, !error)
            } else {
                (
                    json!({"outcome": if error { "error" } else { "success" }}),
                    None,
                )
            }
        })
    };
    if capture.tool == "bash" && capture.deferred {
        if completion {
            if capture.terminal {
                emit_bash_completion(capture);
            }
            return;
        }
        body["phase"] = json!("background_started");
        body["outcome"] = json!("success");
        if let Some(map) = body.as_object_mut() {
            map.remove("exitCode");
            map.remove("endReason");
            map.remove("reason");
            map.remove("runDurationMs");
        }
    } else if capture.tool == "bash" {
        body.as_object_mut().unwrap().remove("taskId");
        body.as_object_mut().unwrap().remove("runDurationMs");
    }
    body["durationMs"] = json!(duration);
    if let Some(held_ms) = capture.held_ms {
        body["heldMs"] = json!(held_ms);
    }
    if error && body.get("reason").is_none() {
        body["reason"] = json!(if matches!(reason, Some("cancelled")) {
            "cancelled"
        } else if matches!(
            reason,
            Some("consent" | "bash_denied_untrusted" | "bash_denied")
        ) {
            "consent"
        } else if let Some(code) =
            reason.filter(|code| cortexkit_role_tool_display::schema::validate_code(code))
        {
            code
        } else {
            "failed"
        });
    }
    capture.set_file_origin(&mut body);
    let detail = if let Some(read_side) = &capture.read_side {
        match read_side.build(
            &mut body,
            &capture.root,
            error,
            completion && capture.consent_denied,
        ) {
            Ok(detail) => detail,
            Err(()) => {
                // The tool reply is already settled. Drop this call's record
                // rather than publish one a failed producer may have left half
                // written.
                count(ReadSideBuildFailed);
                log::warn!(
                    "tool display dropped a record stage=read_side_build tool={}",
                    capture.tool
                );
                capture.finished = true;
                return;
            }
        }
    } else {
        detail
    };
    let detail = if capture.is_file_tool() {
        let detail = if capture
            .read_side
            .as_ref()
            .is_some_and(capture::ReadSideRecord::is_revision)
        {
            let mut detail = detail.unwrap_or_else(|| json!({}));
            detail["isRevision"] = json!(true);
            Some(detail)
        } else {
            detail
        };
        let limit = if matches!(
            capture.tool.as_str(),
            "grep"
                | "glob"
                | "search"
                | "outline"
                | "zoom"
                | "aft_search"
                | "aft_outline"
                | "aft_zoom"
        ) && !capture::is_test_pin(&capture.tool, &capture.identity.schema_pin)
        {
            detail_byte_limit().min(32 * 1024)
        } else {
            detail_byte_limit()
        };
        records::with_file_origin(&mut body, detail, limit as usize)
    } else {
        detail
    };
    let mut foreground_completion = None;
    if !capture.deferred {
        if let Some(tail) = tail {
            if completion {
                body["tail"] = tail;
            } else {
                let mut body = body.clone();
                body["tail"] = tail;
                foreground_completion = Some(body);
            }
        }
    }
    let kind = if completion {
        DisplayKind::Completion
    } else {
        DisplayKind::Record
    };
    let mut snapshots = vec![(kind, body)];
    if let Some(mut detail) = detail.filter(|_| !capture.deferred) {
        if capture.tool == "bash" {
            detail.as_object_mut().unwrap().remove("taskId");
        }
        snapshots.push((DisplayKind::Detail, detail));
    }
    let admitted = emit_batch(capture, snapshots);
    capture.launch_admitted = capture.deferred && !completion && admitted;
    capture.record_sent = true;
    if capture.deferred && capture.terminal {
        emit_bash_completion(capture);
    }
    if !capture.deferred {
        if let Some(body) = foreground_completion {
            emit(capture, DisplayKind::Completion, body);
        }
        capture.finished = true;
    }
}

pub(crate) fn start(connection_file: &Path, app: &Arc<crate::context::App>, storage_dir: &Path) {
    if display_switch().is_err() {
        count(StartDisabled);
        return;
    }
    if std::env::var("SUBC_MODULE_ID").as_deref() != Ok("aft") {
        count(StartNotModule);
        return;
    }
    if !crate::subc::registration::module_consumer_allowed() {
        count(StartNoIdentity);
        return;
    }
    let (wake, receiver) = tokio::sync::mpsc::channel(1);
    let mut outbox = Outbox::new();
    outbox.staging = Some(Default::default());
    if SENDER
        .set(Writer {
            outbox: parking_lot::Mutex::new(outbox),
            wake,
            limits: parking_lot::Mutex::new(outbox::ceilings()),
            store: store::Store::new(app.clone(), storage_dir.join("aft.db")),
        })
        .is_err()
    {
        count(StartExisting);
        return;
    }
    tokio::spawn(stage_records(SENDER.get().expect("display writer started")));
    tokio::spawn(send_loop(connection_file.to_path_buf(), receiver));
    tokio::spawn(notice_pull::flush_pending());
    tokio::spawn(notice_pull::restore_pending_notices());
    count(Started);
}

/// Write what the display store still collects. Called once the module's
/// connection has ended, before the process exits.
pub(in crate::subc) async fn stop() {
    if let Some(writer) = SENDER.get() {
        let deadline = Instant::now() + store::STOP_WAIT;
        with_staging(writer, |queue| {
            queue.closing = true;
            queue.wake.notify_one();
        });
        let _ = tokio::time::timeout_at(deadline.into(), async {
            while with_staging(writer, |queue| queue.unstored()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        report_staging_loss(with_staging(writer, |queue| {
            queue.report(Instant::now(), true)
        }));
        writer
            .store
            .stop(deadline.saturating_duration_since(Instant::now()));
    }
}

fn with_staging<T>(writer: &Writer, f: impl FnOnce(&mut outbox::staging::Staging) -> T) -> T {
    f(writer
        .outbox
        .lock()
        .staging
        .as_mut()
        .expect("staging enabled"))
}

fn report_staging_loss(record_count: usize) {
    if record_count > 0 {
        counters::count_many(StagingLost, record_count as u64);
        tracing::warn!(
            record_count,
            "display records were lost before they could be announced"
        );
    }
}

async fn stage_records(writer: &Writer) {
    let wake = with_staging(writer, |queue| queue.wake.clone());
    loop {
        let (batch, lost) = with_staging(writer, |queue| {
            let now = Instant::now();
            (queue.batch(now), queue.report(now, false))
        });
        report_staging_loss(lost);
        if batch.is_empty() {
            let _ = tokio::time::timeout(Duration::from_secs(1), wake.notified()).await;
        } else if let Ok(stored @ 1..) = writer.store.stage(batch).await {
            with_staging(writer, |queue| queue.stored(stored));
            crate::late_result_bus::display_committed();
        } else {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

async fn send_loop(connection_file: PathBuf, mut receiver: tokio::sync::mpsc::Receiver<()>) {
    use subc_client_rs::ConsumerOptions;
    let writer = SENDER.get().expect("display writer started");
    let mut consumer = None;
    let mut provider = DisplayProvider::new(ModuleList::of(&connection_file));
    while let Some(entry) = next_display_entry(&writer.outbox, &mut receiver).await {
        if consumer.is_none() {
            let options = ConsumerOptions {
                call_timeout: std::time::Duration::from_secs(5),
                ..Default::default()
            };
            match crate::subc::registration::connect_consumer("display", &connection_file, options)
                .await
            {
                Ok(client) => consumer = Some(Arc::new(client)),
                Err(_) => count(WriterConnect),
            }
        }
        let retry = match consumer.as_ref() {
            Some(client) => provider.send(client, &writer.limits, &entry).await,
            None => true,
        };
        if retry {
            writer.outbox.lock().retry(entry, Instant::now());
        } else {
            writer
                .outbox
                .lock()
                .reads
                .push_finished(&entry.record_id, Instant::now());
        }
    }
}

struct DisplayProvider {
    presence: CatalogPresence,
    catalog_epoch: u64,
    modules: Arc<ModuleList>,
    route: Option<DisplayRoute>,
}

struct DisplayRoute {
    handle: RouteHandle,
    limits: DisplayLimits,
    generation: u64,
}

impl DisplayProvider {
    fn new(modules: Arc<ModuleList>) -> Self {
        Self {
            presence: CatalogPresence::default(),
            catalog_epoch: 0,
            modules,
            route: None,
        }
    }

    async fn send(
        &mut self,
        client: &Arc<SubcConsumer>,
        writer_limits: &parking_lot::Mutex<DisplayLimits>,
        entry: &outbox::Entry,
    ) -> bool {
        let epoch = client.current_epoch();
        if self.catalog_epoch != epoch {
            // The old connection owns the old route. Neither its handle nor
            // its last running declarations carry over to a reconnect.
            self.route = None;
            self.presence = CatalogPresence::default();
            self.catalog_epoch = epoch;
        }
        let announced = self.modules.announced();
        // With the process's catalog watch running this costs no request.
        // Without it, a request for one module proves the list current.
        let listing = match self.modules.watched() {
            Some(listing) => listing,
            None => match self.listing(client, epoch).await {
                Some(listing) => listing,
                None => return true,
            },
        };
        let route = match self.route.take() {
            Some(route) if route.generation == listing.generation => route,
            stale => {
                if let Some(route) = stale {
                    close_display_route(client, &route.handle).await;
                }
                let Some(route) = self.resolve(client, epoch, listing, announced).await else {
                    return true;
                };
                *writer_limits.lock() = route.limits.clone();
                route
            }
        };

        // An admitted body cannot be rebuilt for a smaller store.
        // Lose that optional kind rather than change its first bytes.
        if entry.body.len() as u64 > route.limits.max_bytes(&entry.kind).unwrap_or(0) {
            count(WriterTooLarge);
            self.route = Some(route);
            return false;
        }

        let retry = match client
            .request(&route.handle, entry.frame.clone(), CallOptions::default())
            .await
            .map_err(aft_base::protocol::preserve_module_call_error)
        {
            Ok(bytes) => match write_reply(&bytes) {
                WriteReply::Stored => {
                    self.route = Some(route);
                    return false;
                }
                WriteReply::Refused => false,
                WriteReply::Retry => true,
            },
            Err(CallError::Module(error)) => {
                let warming = error.code == "module_warming";
                count(if warming {
                    WriterModuleWarming
                } else {
                    WriterModuleRefused
                });
                warming
            }
            Err(_) => {
                count(WriterRequest);
                true
            }
        };
        close_display_route(client, &route.handle).await;
        retry
    }

    /// The daemon's list as it is now, or `None` when this record has to wait.
    async fn listing(&mut self, client: &Arc<SubcConsumer>, epoch: u64) -> Option<Listing> {
        let listing = match self.modules.current(client).await {
            Ok(listing) => listing,
            Err(_) => {
                self.presence = CatalogPresence::default();
                count(WriterCatalog);
                return None;
            }
        };
        // The request can reconnect internally; its reply is not tagged with a
        // transport epoch. Retry without projecting this snapshot.
        (client.current_epoch() == epoch).then_some(listing)
    }

    async fn resolve(
        &mut self,
        client: &Arc<SubcConsumer>,
        epoch: u64,
        mut listing: Listing,
        announced: Option<u64>,
    ) -> Option<DisplayRoute> {
        let mut modules = listing.modules.to_vec();
        self.presence.update(&mut modules);
        if announced.is_some() && declared_display(&modules).is_none() {
            // The announcement of a display server that has just started can
            // still be on its way, so ask before holding the record back.
            let current = self.listing(client, epoch).await?;
            if current.generation != listing.generation {
                listing = current;
                modules = listing.modules.to_vec();
                self.presence.update(&mut modules);
            }
        }
        let generation = listing.generation;
        let Some(module_id) = declared_display(&modules) else {
            let present = crate::late_result_bus::display::display_claimants(&modules)
                .next()
                .is_some();
            count(if present {
                WriterAmbiguousDisplay
            } else {
                WriterNoDisplay
            });
            // The catalog can change while a provider starts, without a reconnect.
            return None;
        };
        let handle = match client
            .open_route(
                RouteTarget::ToolProvider { module_id },
                BindIdentity::new("aft", "tool-display"),
                CallOptions::default(),
            )
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                count(WriterOpenRoute);
                diagnostics::route_open(&error);
                return None;
            }
        };
        if client.current_epoch() != epoch {
            close_display_route(client, &handle).await;
            return None;
        }
        let limits = match client
            .request(
                &handle,
                br#"{"name":"role.describe","arguments":{}}"#.to_vec(),
                CallOptions::default(),
            )
            .await
        {
            Ok(bytes) => display_limits(&bytes),
            Err(_) => {
                count(WriterDescribe);
                None
            }
        };
        // A change that was announced meanwhile can mean another provider. An
        // announcement that hasn't arrived yet for this list doesn't.
        let latest = self.modules.announced();
        let unchanged = latest == announced || latest == Some(generation);
        if let Some(limits) = limits.filter(|_| client.current_epoch() == epoch && unchanged) {
            Some(DisplayRoute {
                handle,
                limits,
                generation,
            })
        } else {
            close_display_route(client, &handle).await;
            None
        }
    }
}

async fn close_display_route(client: &SubcConsumer, handle: &RouteHandle) {
    if client
        .close_handle(handle, CloseRouteOptions::default())
        .await
        .is_err()
    {
        count(WriterCloseRoute);
    }
}

async fn next_display_entry(
    outbox: &parking_lot::Mutex<Outbox>,
    receiver: &mut tokio::sync::mpsc::Receiver<()>,
) -> Option<outbox::Entry> {
    loop {
        let next = {
            let mut outbox = outbox.lock();
            if let Some(entry) = outbox.pop_due(tokio::time::Instant::now().into_std()) {
                return Some(entry);
            }
            outbox.next_wake_at()
        };
        // The guard from the empty scan is no longer held. The isolated
        // startup fixture can admit its own record before the sender wakes.
        #[cfg(test)]
        if next.is_none() {
            EMPTY_OUTBOX_SCANNED.notify_one();
        }
        // Adding entries to the outbox signals the channel even during the
        // scan above. One wake is enough to drain all currently due entries.
        let wake = match next {
            Some(next) => tokio::select! {
                wake = receiver.recv() => wake,
                _ = tokio::time::sleep_until(next.into()) => continue,
            },
            None => receiver.recv().await,
        };
        if wake.is_none() {
            count(WriterStopped);
            return None;
        }
    }
}

fn display_limits(bytes: &[u8]) -> Option<DisplayLimits> {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(_) => {
            count(WriterDescriptionJson);
            return None;
        }
    };
    let Some(value) = value.get("tool_display") else {
        count(WriterDescriptionMissing);
        return None;
    };
    match serde_json::from_value::<DisplayLimits>(value.clone()) {
        Ok(limits) if limits.validate().is_ok() => Some(limits),
        _ => {
            count(WriterDescriptionLimits);
            None
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum WriteReply {
    Stored,
    Refused,
    Retry,
}

fn write_reply(bytes: &[u8]) -> WriteReply {
    let Ok(reply) = serde_json::from_slice::<Value>(bytes) else {
        count(WriterReplyJson);
        return WriteReply::Retry;
    };
    if let Some(result @ ("stored" | "already_stored")) = reply["result"].as_str() {
        count(if result == "stored" {
            Stored
        } else {
            AlreadyStored
        });
        return WriteReply::Stored;
    }
    let refused = matches!(
        reply["code"].as_str(),
        Some(
            "display_write_conflict"
                | "invalid_params"
                | "display_writer_unverified"
                | "display_too_large"
        )
    );
    if refused {
        count(WriterReplyRefused);
        WriteReply::Refused
    } else {
        count(WriterReplyUnknown);
        WriteReply::Retry
    }
}

pub(crate) use crate::bash_background::frames::TaskDisplay;

pub(crate) fn current_task() -> Option<TaskDisplay> {
    ACTIVE.with(|slot| {
        let active = slot.borrow();
        let capture = active.as_ref()?.lock().ok()?;
        Some(TaskDisplay {
            identity: capture.identity.clone(),
            capture_key: capture.capture_key.clone(),
            reply_produced: false,
            deferred: false,
            held_ms: capture.held_ms,
            attempted: false,
        })
    })
}

#[cfg(test)]
pub(crate) use aft_engine::test_bridge::bash_remote::bash_bodies;

pub(in crate::subc) fn bash_tail(
    metadata: &crate::bash_background::persistence::PersistedTask,
    stdout: &str,
    stderr: &str,
    remask: &dyn Fn(&str) -> Option<String>,
) -> Option<Value> {
    if metadata.is_terminal()
        && metadata.display.as_ref().is_some_and(|display| {
            crate::subc::tool_views::has_bash_tail(&display.identity.schema_pin)
        })
    {
        bash_tail::from_streams(metadata, stdout, stderr, remask)
    } else {
        None
    }
}

pub(crate) fn bash_reply(display: &mut TaskDisplay, body: BashBodies, deferred: bool) {
    bash_reply_in(&CALLS, display, body, deferred);
}

fn bash_reply_in(registry: &Captures, display: &mut TaskDisplay, body: BashBodies, deferred: bool) {
    let capture = registry
        .lock()
        .ok()
        .and_then(|calls| calls.get(&display.capture_key).cloned());
    let Some(capture) = capture else {
        return;
    };
    let Ok(mut capture) = capture.lock() else {
        return;
    };
    capture.began.get_or_insert_with(Instant::now);
    end_person_wait(&mut capture);
    if capture.bash.is_none() || (deferred && !capture.deferred) {
        capture.bash = Some(body);
    }
    capture.deferred |= deferred;
    display.reply_produced = true;
    display.deferred = capture.deferred;
    display.held_ms = capture.held_ms;
    if let Some(began) = capture.began.take() {
        capture.processing_ms = capture
            .processing_ms
            .saturating_add(began.elapsed().as_millis() as u64);
    }
}

pub(crate) fn bash_reply_persisted(display: &TaskDisplay) {
    bash_reply_persisted_in(&CALLS, display);
}

fn bash_reply_persisted_in(registry: &Captures, display: &TaskDisplay) {
    if display.reply_produced && display.deferred {
        retire_capture(registry, &display.capture_key, true);
    }
}

impl Capture {
    fn is_file_tool(&self) -> bool {
        // Test pins exercise the individual producers without publication metadata.
        !capture::is_test_pin(&self.tool, &self.identity.schema_pin)
            && matches!(
                self.tool.as_str(),
                "read"
                    | "grep"
                    | "search"
                    | "aft_search"
                    | "glob"
                    | "outline"
                    | "aft_outline"
                    | "zoom"
                    | "aft_zoom"
                    | "edit"
                    | "write"
                    | "patch"
                    | "apply_patch"
            )
    }

    fn set_file_origin(&self, body: &mut Value) {
        if self.is_file_tool() {
            records::fields::set_file_origin(body, &self.root);
        }
    }

    fn uses_read_side(&self) -> bool {
        self.read_side.is_some()
    }

    fn can_retire(&self) -> bool {
        if self.deferred {
            // A terminal result seen before the launch record stays in memory
            // until its completion is claimed and emitted.
            self.launch_admitted && self.deferred_persisted && !self.terminal
        } else {
            self.finished
        }
    }
}

fn retire_capture(registry: &Captures, key: &str, deferred_persisted: bool) {
    let Ok(mut calls) = registry.lock() else {
        return;
    };
    let retire = calls
        .get(key)
        .and_then(|capture| capture.lock().ok())
        .is_some_and(|mut capture| {
            capture.deferred_persisted |= deferred_persisted;
            capture.can_retire()
        });
    if retire {
        calls.remove(key);
    }
}

fn emit_bash_completion(capture: &mut Capture) {
    if capture.finished || !capture.completion_claimed {
        return;
    }
    let Some(BashBodies {
        facts: mut record,
        mut detail,
        tail,
    }) = capture.terminal_bash.clone()
    else {
        return;
    };
    record["taskId"] = detail.get("taskId").cloned().unwrap_or(Value::Null);
    record["phase"] = json!("background_finished");
    detail["phase"] = json!("background_finished");
    if let Some(held_ms) = capture.held_ms {
        record["heldMs"] = json!(held_ms);
    }
    if let Some(tail) = tail {
        record["tail"] = tail;
    }
    emit(capture, DisplayKind::Detail, detail);
    emit(capture, DisplayKind::Completion, record);
    capture.finished = true;
}

pub(crate) fn bash_terminal(
    display: &TaskDisplay,
    mut bodies: BashBodies,
    task_id: &str,
    duration_ms: Option<u64>,
) {
    // Losing track of deferred work is not proof that it ended. The initial
    // record stays, but neither a completion nor a terminal detail is written.
    if bodies.facts["reason"] == "fate_unknown" {
        if let Some(capture) = CALLS
            .lock()
            .ok()
            .and_then(|calls| calls.get(&display.capture_key).cloned())
        {
            if let Ok(mut capture) = capture.lock() {
                capture.finished = true;
            }
        }
        return;
    }
    bodies.facts["taskId"] = json!(task_id);
    bodies.detail["taskId"] = json!(task_id);
    if let Some(duration) = duration_ms {
        bodies.facts["runDurationMs"] = json!(duration);
    }
    let capture = CALLS
        .lock()
        .ok()
        .and_then(|calls| calls.get(&display.capture_key).cloned());
    if let Some(capture) = capture {
        if let Ok(mut capture) = capture.lock() {
            if !capture.terminal {
                capture.terminal_bash = Some(bodies);
                capture.terminal = true;
            }
            if display.reply_produced && display.deferred && !display.attempted {
                capture.completion_claimed = true;
            }
            if capture.record_sent && capture.deferred {
                emit_bash_completion(&mut capture);
            }
        }
    } else if display.reply_produced && display.deferred && !display.attempted {
        let mut capture = Capture {
            identity: display.identity.clone(),
            capture_key: display.capture_key.clone(),
            tool: "bash".into(),
            root: PathBuf::new(),
            write_input_path: None,
            began: None,
            processing_ms: 0,
            held_at: None,
            held_ms: display.held_ms,
            consent_denied: false,
            read_side: None,
            record_sent: true,
            launch_admitted: true,
            deferred_persisted: true,
            finished: false,
            files: Vec::new(),
            page_failure: None,
            patch_misses: HashMap::new(),
            patch_miss_bytes: 0,
            file_snapshot: None,
            bash: None,
            terminal_bash: Some(bodies),
            deferred: true,
            terminal: true,
            completion_claimed: true,
        };
        emit_bash_completion(&mut capture);
    }
}

pub(crate) use crate::late_result_bus::display::declared_display;

pub(crate) fn take_due_read() -> Option<(String, Option<Vec<u8>>)> {
    with_outbox(due_read).flatten()
}

fn due_read(outbox: &mut Outbox) -> Option<(String, Option<Vec<u8>>)> {
    let now = Instant::now();
    if let Some(id) = outbox.reads.due(now) {
        let bytes = outbox.reads.read(&id, now)?;
        return Some((id, Some(bytes)));
    }
    Some((outbox.staging.as_ref()?.due(now)?, None))
}

pub(crate) fn mark_read_published(id: &str, published: bool) {
    if let Some(writer) = SENDER.get() {
        read_published(&mut writer.outbox.lock(), id, published);
    }
}

fn read_published(outbox: &mut Outbox, id: &str, published: bool) {
    let now = Instant::now();
    outbox.reads.published(id, published, now);
    if let Some(staging) = &mut outbox.staging {
        staging.published(id, published, now);
    }
}

pub(crate) fn with_outbox<T>(f: impl FnOnce(&mut Outbox) -> T) -> Option<T> {
    let writer = SENDER.get()?;
    let mut outbox = writer.outbox.try_lock()?;
    Some(f(&mut outbox))
}

pub(crate) async fn announce(
    id: String,
    bytes: Option<Vec<u8>>,
    publish: impl std::future::Future<Output = Result<(), &'static str>>,
) -> Result<(), &'static str> {
    let writer = SENDER.get().ok_or("display_store_not_started")?;
    announce_retained(writer, id, bytes, publish).await
}

async fn announce_retained(
    writer: &Writer,
    id: String,
    bytes: impl Into<Option<Vec<u8>>>,
    publish: impl std::future::Future<Output = Result<(), &'static str>>,
) -> Result<(), &'static str> {
    if let Some(bytes) = bytes.into() {
        if !writer.store.persist(id.clone(), bytes).await? {
            return Err("display_store_deferred");
        }
    }
    publish.await?;
    writer.store.acknowledged(id).await
}

pub(crate) fn check_reader(
    principal: Option<&Principal>,
    discovered: Option<&str>,
) -> Result<(), subc_protocol::ErrorBody> {
    match (principal, discovered) {
        (Some(Principal::Reserved { module_id }), Some(reader)) if module_id == reader => Ok(()),
        (Some(Principal::Reserved { .. }), None) => Err(cortexkit_role_tool_display::not_ready()),
        _ => Err(read_denied()),
    }
}

fn read_denied() -> subc_protocol::ErrorBody {
    subc_protocol::ErrorBody::new(
        cortexkit_role_tool_display::DISPLAY_READ_DENIED,
        "display reads are restricted to the discovered display server",
    )
}

pub(crate) async fn read(
    principal: Option<&Principal>,
    arguments: Value,
) -> Result<Vec<u8>, subc_protocol::ErrorBody> {
    if !matches!(principal, Some(Principal::Reserved { .. })) {
        return Err(read_denied());
    }
    let writer = SENDER
        .get()
        .ok_or_else(cortexkit_role_tool_display::not_ready)?;
    let needs_notice = arguments
        .get("record_id")
        .and_then(Value::as_str)
        .is_some_and(super::notices::is_notice_id);
    if needs_notice && super::notices::WRITER_CAPABILITY.is_none() {
        return Err(read_denied());
    }
    let discovered = crate::late_result_bus::display_reader_for_read()?;
    if needs_notice
        && discovered
            .as_ref()
            .is_some_and(|reader| !reader.notice_capable)
    {
        return Err(read_denied());
    }
    read_for_reader(
        writer,
        principal,
        discovered.as_ref().map(|reader| reader.module_id.as_str()),
        arguments,
        Instant::now(),
        crate::db::display_records::now_ms(),
    )
    .await
}

async fn read_for_reader(
    writer: &Writer,
    principal: Option<&Principal>,
    discovered: Option<&str>,
    arguments: Value,
    now: Instant,
    now_ms: i64,
) -> Result<Vec<u8>, subc_protocol::ErrorBody> {
    check_reader(principal, discovered)?;
    let request = read_request(arguments)?;
    if super::notices::is_notice_id(&request.record_id) {
        // Pending notices are not readable from memory before they reach the store.
        return writer.store.read(request.record_id, now_ms).await;
    }
    let memory = writer.outbox.lock().read(&request.record_id, now);
    if let Some(bytes) = memory {
        return Ok(bytes);
    }
    writer.store.read(request.record_id, now_ms).await
}

fn read_request(
    arguments: Value,
) -> Result<cortexkit_role_tool_display::DisplayRead, subc_protocol::ErrorBody> {
    use cortexkit_role_tool_display::{DisplayRead, InvalidParams};
    let request: DisplayRead =
        serde_json::from_value(arguments).map_err(|_| InvalidParams::new("record_id").refusal())?;
    request.validate().map_err(|error| error.refusal())?;
    Ok(request)
}

#[cfg(test)]
#[path = "display/scheduler_tests.rs"]
mod scheduler_tests;
#[cfg(test)]
#[path = "display/tests.rs"]
mod tests;

fn end_person_wait(capture: &mut Capture) {
    if let Some(held_at) = capture.held_at.take() {
        capture.held_ms = Some(
            capture
                .held_ms
                .unwrap_or(0)
                .saturating_add(held_at.elapsed().as_millis() as u64),
        );
    }
}

pub(crate) fn person_answered(ledger_key: &crate::db::call_ledger::Key) {
    let capture = CALLS
        .lock()
        .ok()
        .and_then(|calls| calls.get(&key(ledger_key)).cloned());
    if let Some(capture) = capture {
        if let Ok(mut capture) = capture.lock() {
            end_person_wait(&mut capture);
        }
    }
}

pub(in crate::subc) fn consent_denied(ledger_key: &crate::db::call_ledger::Key) {
    let capture = CALLS
        .lock()
        .ok()
        .and_then(|calls| calls.get(&key(ledger_key)).cloned());
    if let Some(capture) = capture {
        if let Ok(mut capture) = capture.lock() {
            capture.consent_denied = true;
        }
    }
}

pub(crate) fn handler_ready(
    ledger_key: Option<&crate::db::call_ledger::Key>,
    response: &crate::protocol::Response,
) {
    let capture =
        ledger_key.and_then(|ledger_key| CALLS.lock().ok()?.get(&key(ledger_key)).cloned());
    if let Some(capture) = capture {
        if let Ok(mut capture) = capture.lock() {
            if let Some(began) = capture.began.take() {
                capture.processing_ms = capture
                    .processing_ms
                    .saturating_add(began.elapsed().as_millis() as u64);
            }
            if !capture.uses_read_side()
                && capture.tool != "bash"
                && capture.file_snapshot.is_none()
            {
                let (mut record, mut detail) = file_bodies(&capture, response.success);
                let patch = matches!(capture.tool.as_str(), "patch" | "apply_patch");
                let misses = std::mem::take(&mut capture.patch_misses);
                // When an edit skips files, it sets `complete: false` instead of `partial: true`.
                let partial = response.success
                    && (response.data["partial"].as_bool() == Some(true)
                        || (capture.tool == "edit"
                            && response.data["complete"].as_bool() == Some(false)));
                if partial {
                    record["outcome"] = json!("partial");
                } else if !response.success {
                    if let Some(kind) = capture.page_failure {
                        file_detail(&mut detail)["failureKind"] = json!(kind);
                    }
                } else if capture.tool == "write" {
                    if let [file] = capture.files.as_slice() {
                        if let Some(text) = file.after.as_deref() {
                            if text.len() <= detail_byte_limit() as usize {
                                file_detail(&mut detail)["savedText"] = json!(text);
                            }
                        }
                    }
                }
                if patch && (partial || !response.success) {
                    attach_patch_failures(&capture, &mut detail, &response.data, misses);
                }
                if capture.tool == "edit" && response.data["syntax_valid"].as_bool() == Some(false)
                {
                    record["reason"] = json!("invalid_syntax");
                }
                capture.file_snapshot = Some((record, detail));
            }
        }
    }
}

fn file_detail(detail: &mut Option<Value>) -> &mut Value {
    detail.get_or_insert_with(|| json!({"schema":"aft/files-detail/1","revision":1,"files":[]}))
}

fn attach_patch_failures(
    capture: &Capture,
    detail: &mut Option<Value>,
    data: &Value,
    mut misses: HashMap<usize, PatchMissDiagnostic>,
) {
    let Some(failures) = data["failures"]
        .as_array()
        .filter(|items| !items.is_empty())
    else {
        return;
    };
    let root = &capture.root;
    let mut paths: HashSet<_> = capture
        .files
        .iter()
        .map(|file| {
            relative(root, &file.path)
                .map(|name| root.join(name))
                .unwrap_or_else(|| file.path.clone())
        })
        .collect();
    let visible: Vec<_> = failures
        .iter()
        .enumerate()
        .filter_map(|(index, failure)| {
            let attempted = root.join(failure["path"].as_str()?);
            let path = relative(root, &attempted);
            paths.insert(
                path.as_ref()
                    .map(|name| root.join(name))
                    .unwrap_or(attempted),
            );
            let path = path?;
            let mut item = if let Some(PatchMissDiagnostic {
                hunk_index,
                mut body,
            }) = misses.remove(&index)
            {
                body["hunkIndex"] = json!(hunk_index);
                body
            } else {
                json!({})
            };
            item["path"] = json!(path);
            Some(item)
        })
        .collect();
    let detail = file_detail(detail);
    detail["patchFailureCount"] = json!(failures.len());
    detail["patchFileCount"] = json!(paths.len());
    detail["patchFailures"] = json!(visible);
}
