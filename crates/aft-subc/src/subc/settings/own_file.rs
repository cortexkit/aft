//! AFT's own reading of the user's settings file, for the case that the
//! service refuses that file or leaves out a part of it.
//!
//! The service refuses a whole file for one setting that it doesn't accept, such
//! as a key that is written out. The plugins only warn about such a setting, so
//! the file of a person who comes from them can hold one. AFT must still start:
//! without it no agent can read a file or run a command.
//!
//! For a setting that it doesn't know, a newer service uses the rest of the file
//! and names the setting. That can be an old name, which AFT still understands.
//!
//! While settings approval is off, the service would use the file as it is. AFT
//! may therefore read it itself, and leaves out what the service refuses. While
//! approval is on or its state is unknown, the file can hold a change that
//! nobody has approved, so AFT starts with its standard settings.

use super::super::health::summary::Reason;
use super::*;
use aft_base::settings_approval;
use std::io::Read as _;
use subc_config::{Layer, Refusal};

/// Ends the search in a file where every setting is refused.
const MAX_LEFT_OUT: usize = 256;
/// The bound of AFT's other settings readers. A longer file is cut and so
/// isn't valid.
const READ_LIMIT: u64 = 1024 * 1024;
/// The health line names only the first settings.
const NAMED: usize = 5;

/// Refusals of `config.get` that are about the content of the user's file.
/// `input_unavailable` isn't one: it can pass, and startup asks again.
pub(super) fn is_file_refusal(error: &readiness::ControlError) -> bool {
    matches!(error, readiness::ControlError::Refused { code, .. } if matches!(
        code.as_str(),
        "value_invalid"
            | "bound_violated"
            | "layer_forbidden"
            | "credential_shared"
    ))
}

pub(super) fn is_module_path_refusal(error: &readiness::ControlError, file: &str) -> bool {
    Path::new(file).file_name() == Some(aft_base::subc_config::MODULE_USER_CONFIG_NAME.as_ref())
        && matches!(error, readiness::ControlError::Refused { code, .. } if code == "path_invalid")
}

pub(super) enum Recovery {
    /// Old names in the file now have their current ones; ask the service again.
    Rewritten,
    Own(Box<OwnView>),
}

/// A service that refused the path cannot reread it after a rewrite. Parse the
/// selected file as it stands, without treating it as approved.
pub(super) async fn recover_undeclared(
    approval: Option<bool>,
    file: &str,
    schema: &Arc<Schema>,
) -> (ConfigView, Option<FileNotice>) {
    match recover(approval, file, schema, false).await {
        Recovery::Own(own) => own.into_parts(),
        Recovery::Rewritten => unreachable!("recovery did not request a rewrite"),
    }
}

pub(super) struct OwnView {
    pub(super) view: ConfigView,
    /// What the health report says about the file.
    pub(super) notice: FileNotice,
}

impl OwnView {
    /// Without the notice when AFT uses every setting in the file.
    fn into_parts(self) -> (ConfigView, Option<FileNotice>) {
        let used_all = matches!(
            self.notice.skipped,
            Some(cortexkit_causes::Value::Names { total: 0, .. })
        );
        (self.view, (!used_all).then_some(self.notice))
    }
}

#[derive(Clone)]
pub(super) struct FileNotice {
    pub(super) detail: String,
    pub(super) reason: Reason,
    pub(super) skipped: Option<cortexkit_causes::Value>,
    backup_enabled_omitted: bool,
}

impl FileNotice {
    fn unread(detail: impl Into<String>) -> Self {
        Self {
            detail: detail.into(),
            reason: Reason::SettingsFileUnread,
            skipped: None,
            backup_enabled_omitted: false,
        }
    }
}

pub(super) fn history_provenance(
    notice: Option<&FileNotice>,
) -> crate::subc_config::UserViewProvenance {
    crate::subc_config::UserViewProvenance {
        verified: notice.is_none_or(|notice| notice.reason == Reason::SettingsEntriesSkipped),
        backup_enabled_omitted: notice.is_some_and(|notice| notice.backup_enabled_omitted),
    }
}

fn leaves_out_user_settings(view: &ConfigView) -> bool {
    view.left_out
        .iter()
        .any(|piece| piece.layer == subc_protocol::config::ConfigLayer::User)
}

/// Whether AFT gave old names in the file their current ones, because the
/// service left out a setting. Ask the service again then.
pub(super) async fn renamed_left_out(view: &ConfigView, file: &str) -> bool {
    if view.status != ConfigStatus::Unstamped || !leaves_out_user_settings(view) {
        return false;
    }
    let path = PathBuf::from(file);
    tokio::task::spawn_blocking(move || {
        settings_approval::note_service_state(Some(false));
        rename_old(&path)
    })
    .await
    .unwrap_or(false)
}

fn rename_old(path: &Path) -> bool {
    let Some(migration) = aft_base::config_fix::auto_migrate_user_config(path) else {
        return false;
    };
    crate::slog_warn!("config user: {}", migration.notice());
    true
}

/// Find settings to use after the service refused `file`. `approval` is whether
/// settings approval is on, as far as the service said it.
/// `rewrite` is false once the old names have been tried.
pub(super) async fn recover(
    approval: Option<bool>,
    file: &str,
    schema: &Arc<Schema>,
    rewrite: bool,
) -> Recovery {
    let path = PathBuf::from(file);
    let schema = schema.clone();
    let recovered = tokio::task::spawn_blocking(move || {
        if approval != Some(false) {
            return Recovery::Own(Box::new(standard(
                &schema,
                "The service refused AFT's settings file. AFT uses its standard settings with the strictest limits until the file is corrected and approved.",
            )));
        }
        settings_approval::note_service_state(Some(false));
        if rewrite && rename_old(&path) {
            return Recovery::Rewritten;
        }
        Recovery::Own(Box::new(own_view(&schema, &path)))
    })
    .await;
    recovered.unwrap_or_else(|_| {
        // The task can only fail by a panic. A start with nothing read is
        // still a start.
        Recovery::Own(Box::new(OwnView {
            view: ConfigView::new(
                0,
                json!({}),
                Default::default(),
                vec![],
                ConfigStatus::Unstamped,
            ),
            notice: FileNotice::unread(
                "AFT could not read its settings file and uses its standard settings.",
            ),
        }))
    })
}

/// The served view as it is, or AFT's own reading of the file when AFT refuses
/// a value that the service lets pass, or when the service leaves out a setting.
/// Only while approval is off: an approved view is AFT's to accept or to refuse
/// as a whole.
pub(super) async fn usable(
    view: ConfigView,
    file: &str,
    schema: &Arc<Schema>,
) -> (ConfigView, Option<FileNotice>) {
    if view.status != ConfigStatus::Unstamped
        || (resolve_user(&view).is_ok() && !leaves_out_user_settings(&view))
    {
        return (view, None);
    }
    let (path, schema) = (PathBuf::from(file), schema.clone());
    match tokio::task::spawn_blocking(move || own_view(&schema, &path)).await {
        Ok(own) => own.into_parts(),
        Err(_) => (view, None),
    }
}

fn own_view(schema: &Schema, path: &Path) -> OwnView {
    let read = crate::config::open_config_file(path)
        .and_then(|file| {
            let mut text = String::new();
            std::io::Read::take(file, READ_LIMIT).read_to_string(&mut text)?;
            Ok(text)
        })
        .ok()
        .and_then(|text| {
            // The rewrite may have been impossible, for example in a
            // write-protected folder. The old names count all the same.
            let text = aft_base::config_fix::migrate_user_config_text(&text)
                .map(|migration| migration.text)
                .unwrap_or(text);
            review::parse_snapshot(text.as_bytes())
        })
        .filter(Value::is_object);
    let Some(value) = read else {
        return standard(
            schema,
            "AFT can't read its settings file: it isn't valid. AFT uses its standard settings with the strictest limits until the file is corrected.",
        );
    };
    let (view, left_out) = accepted_part(schema, value);
    let whole_file = left_out.iter().any(|entry| entry == "/");
    OwnView {
        view,
        notice: FileNotice {
            detail: notice(&left_out),
            reason: if whole_file {
                Reason::SettingsFileUnread
            } else {
                Reason::SettingsEntriesSkipped
            },
            skipped: (!whole_file).then(|| skipped_names(&left_out)),
            // Use the full list of refused pointers, not the capped display names.
            backup_enabled_omitted: left_out
                .iter()
                .any(|entry| matches!(entry.as_str(), "/" | "/backup" | "/backup/enabled")),
        },
    }
}

fn skipped_names(left_out: &[String]) -> cortexkit_causes::Value {
    let names = left_out
        .iter()
        .filter_map(|pointer| {
            let name = pointer.trim_start_matches('/').replace('/', ".");
            // A refused key may be arbitrary text. Relaying only dotted identifiers
            // keeps escaped paths, control characters and long strings out of health.
            (!name.is_empty()
                && name.len() <= 128
                && name.split('.').all(|segment| {
                    !segment.is_empty()
                        && segment
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                }))
            .then_some(name)
        })
        .take(cortexkit_causes::MAX_NAMES);
    cortexkit_causes::Value::names(names, left_out.len() as u64)
}

fn notice(left_out: &[String]) -> String {
    let names: Vec<_> = left_out
        .iter()
        .take(NAMED)
        .map(|pointer| pointer.trim_start_matches('/').replace('/', "."))
        .collect();
    let more = left_out.len().saturating_sub(NAMED);
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    let mut notice = format!(
        "AFT doesn't use these settings in its settings file: {}{more}. Correct or remove them.",
        names.join(", ")
    );
    if left_out.iter().any(|pointer| pointer.ends_with("/api_key")) {
        notice.push_str(
            " A key can't stand in this file: save it in the vault and write {vault:<name>} instead.",
        );
    }
    notice
}

/// AFT's standard settings, with the strictest value for each limit that the
/// unread file may have set.
fn standard(schema: &Schema, notice: &str) -> OwnView {
    let mut value = json!({});
    tighten(&mut value, "");
    OwnView {
        view: view_of(schema, &value).unwrap_or_else(|_| {
            ConfigView::new(
                0,
                value,
                Default::default(),
                vec![],
                ConfigStatus::Unstamped,
            )
        }),
        notice: FileNotice::unread(notice),
    }
}

/// The view that the service would make of `value` alone.
fn view_of(schema: &Schema, value: &Value) -> Result<ConfigView, Refusal> {
    let context = ValidationContext::new("aft", None);
    schema.validate_layer(Layer::User, value, &context)?;
    let tuple = schema.review_tuple(&[LayerValue::new(Layer::User, value.clone())], &context)?;
    Ok(ConfigView::new(
        0,
        tuple.effective,
        tuple.sources,
        vec![],
        ConfigStatus::Unstamped,
    ))
}

/// Leave out the settings that the service or AFT refuses, and name them.
fn accepted_part(schema: &Schema, mut value: Value) -> (ConfigView, Vec<String>) {
    let mut left_out = Vec::new();
    // The service refuses an expansion without saying where it stands.
    let mut expansions = Vec::new();
    find_expansions(&value, "", &mut expansions);
    // Later entries of an array first, so the earlier pointers stay valid.
    for pointer in expansions.iter().rev() {
        leave_out(&mut value, pointer, &mut left_out);
    }
    while left_out.len() < MAX_LEFT_OUT {
        let refused = match view_of(schema, &value) {
            Ok(view) => match validate_effective(&view.effective, &view.sources) {
                Ok(_) if resolve_user(&view).is_ok() => return (view, left_out),
                Ok(_) => match culprit(schema, &value) {
                    Some(key) => key,
                    None => break,
                },
                Err(pointer) => pointer,
            },
            Err(refusal) => refusal.path,
        };
        if repair_deny_list(&mut value, &refused) {
            continue;
        }
        let names = refused_variables(&value, &refused);
        let pieces = if names.is_empty() {
            vec![refused]
        } else {
            names
        };
        for piece in &pieces {
            if !leave_out(&mut value, piece, &mut left_out) {
                return whole_file_left_out(schema, left_out);
            }
        }
    }
    whole_file_left_out(schema, left_out)
}

fn whole_file_left_out(schema: &Schema, mut left_out: Vec<String>) -> (ConfigView, Vec<String>) {
    left_out.push("/".into());
    (standard(schema, "").view, left_out)
}

/// A list of closed paths that was written as one path keeps that path closed.
fn repair_deny_list(value: &mut Value, refused: &str) -> bool {
    if !refused.ends_with("/sandbox/read_deny") && !refused.ends_with("/sandbox/write_deny") {
        return false;
    }
    match value.pointer_mut(refused) {
        Some(list @ Value::String(_)) => {
            *list = json!([list.take()]);
            true
        }
        _ => false,
    }
}

/// The variables that AFT refuses, when it refused the map of variables as a
/// whole. A command can depend on the others.
fn refused_variables(value: &Value, refused: &str) -> Vec<String> {
    let Some(variables) = (refused == "/bash/env")
        .then(|| value.pointer(refused)?.as_object())
        .flatten()
    else {
        return Vec::new();
    };
    variables
        .iter()
        .filter(|(name, content)| {
            let one = serde_json::Map::from_iter([((*name).clone(), (*content).clone())]);
            validate_user(&json!({"bash": {"env": one}})).is_err()
        })
        .map(|(name, _)| format!("{refused}/{}", review::pointer_segment(name)))
        .collect()
}

/// The top-level setting without which AFT accepts the rest, for a
/// contradiction between two settings that no single pointer names.
fn culprit(schema: &Schema, value: &Value) -> Option<String> {
    value.as_object()?.keys().find_map(|key| {
        let mut without = value.clone();
        without.as_object_mut()?.remove(key);
        let view = view_of(schema, &without).ok()?;
        resolve_user(&view)
            .is_ok()
            .then(|| format!("/{}", review::pointer_segment(key)))
    })
}

fn find_expansions(value: &Value, pointer: &str, found: &mut Vec<String>) {
    let expands = |text: &str| text.contains("{env:") || text.contains("{file:");
    match value {
        Value::String(text) if expands(text) => found.push(pointer.into()),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                find_expansions(item, &format!("{pointer}/{index}"), found);
            }
        }
        Value::Object(fields) => {
            for (key, item) in fields {
                let child = format!("{pointer}/{}", review::pointer_segment(key));
                if expands(key) {
                    found.push(child);
                } else {
                    find_expansions(item, &child, found);
                }
            }
        }
        _ => {}
    }
}

/// Remove the refused piece, or the nearest piece around it that exists: a
/// pointer can name a member that is missing. False when nothing is left to
/// remove.
fn leave_out(value: &mut Value, pointer: &str, left_out: &mut Vec<String>) -> bool {
    let mut at = pointer;
    loop {
        let Some((parent, name)) = at.rsplit_once('/') else {
            return false;
        };
        let removed = match value.pointer_mut(parent) {
            Some(Value::Object(fields)) => fields
                .remove(&name.replace("~1", "/").replace("~0", "~"))
                .is_some(),
            Some(Value::Array(items)) => match name.parse::<usize>() {
                Ok(index) if index < items.len() => {
                    items.remove(index);
                    true
                }
                _ => false,
            },
            _ => false,
        };
        if removed {
            left_out.push(at.to_owned());
            tighten(value, at);
            return true;
        }
        at = parent;
    }
}

/// A refused value may have been meant as a limit, and AFT can't tell which.
/// So a refused piece of the sandbox, of the access outside the project, of
/// remote runs or of writing on GitHub gives that group its strictest value.
/// An empty pointer means that the whole file couldn't be read.
fn tighten(value: &mut Value, refused: &str) {
    let (block, path) = match refused.strip_prefix("/harnesses/") {
        Some(rest) => match rest.split_once('/') {
            Some((name, path)) => (format!("/harnesses/{name}"), format!("/{path}")),
            None => (String::new(), String::new()),
        },
        None if refused == "/harnesses" => (String::new(), String::new()),
        None => (String::new(), refused.to_owned()),
    };
    let group = path.split('/').nth(1).unwrap_or_default();
    let whole = path.is_empty();
    // A coding app's own block may only override the access outside the project.
    // The other limits are set for all. The block could loosen two of them again,
    // so its own part of those goes away.
    let mut block = block;
    if !block.is_empty() && group != "file_access" && group != "restrict_to_project_root" {
        if !matches!(group, "sandbox" | "remote_exec" | "github") {
            return;
        }
        if group != "sandbox" {
            if let Some(fields) = value.pointer_mut(&block).and_then(Value::as_object_mut) {
                fields.remove(group);
            }
        }
        block.clear();
    }
    let Some(fields) = value.pointer_mut(&block).and_then(Value::as_object_mut) else {
        return;
    };
    let mut set = |group: &str, name: &str, strict: Value| {
        let entry = fields.entry(group).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        entry[name] = strict;
    };
    if whole || group == "sandbox" {
        set(
            "sandbox",
            "profile",
            json!({"head": "strict", "worker": "strict"}),
        );
    }
    if whole || matches!(group, "file_access" | "restrict_to_project_root") {
        set("file_access", "outside_project", json!("refuse"));
    }
    if whole || group == "remote_exec" {
        set("remote_exec", "enabled", json!(false));
    }
    if whole || group == "github" {
        set("github", "write", json!(false));
    }
}

#[cfg(test)]
mod tests;
