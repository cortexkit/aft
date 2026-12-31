//! Translate only old names the service supplies from an approved snapshot.

use super::*;
use aft_base::{config_fix::migrate_user_config_text, feature_config};
use subc_config::{Layer, RefusalCode};
use subc_protocol::config::left_out_codes;

#[cfg(test)]
pub(super) mod tests;

/// Add a known setting without replacing an approved member on the way down.
fn insert(value: &mut Value, path: &str, setting: Value) -> bool {
    let parts: Vec<_> = path.split('.').collect();
    let (leaf, parents) = parts.split_last().expect("setting name");
    let mut at = value;
    for parent in parents {
        let Some(fields) = at.as_object_mut() else {
            return false;
        };
        at = fields.entry(*parent).or_insert_with(|| json!({}));
    }
    let Some(fields) = at.as_object_mut() else {
        return false;
    };
    if fields.contains_key(*leaf) {
        return false;
    }
    fields.insert((*leaf).into(), setting);
    true
}

fn pointer(name: &str) -> String {
    format!("/{}", name.replace('.', "/"))
}

/// An omitted group (for example `views`) can contain a renamed setting.
/// Read just the named descendant, not the rest of the omitted group.
fn at_omitted_path<'a>(row: &'a str, value: &'a Value, name: &str) -> Option<&'a Value> {
    let rest = name.strip_prefix(row)?;
    if rest.is_empty() || rest.starts_with('/') {
        value.pointer(rest)
    } else {
        None
    }
}

fn fits_old_name(name: &str, value: &Value) -> bool {
    match name {
        "tool_surface" => value
            .as_str()
            .and_then(feature_config::surface_disables)
            .is_some(),
        "views.idle_checkout_hours" | "idle.lsp_ttl_minutes" => value.is_number(),
        "experimental.bash" => value.as_object().is_some_and(|fields| {
            fields.iter().all(|(name, value)| match name.as_str() {
                "rewrite" | "compress" | "background" | "long_running_reminder_enabled" => {
                    value.is_boolean()
                }
                "long_running_reminder_interval_ms" => value.as_u64().is_some(),
                _ => true,
            })
        }),
        _ => value.is_boolean(),
    }
}

fn renames() -> impl Iterator<Item = (&'static str, &'static str)> {
    feature_config::RETIRED_PATHS.into_iter().chain([
        feature_config::RETIRED_IDLE_CHECKOUT_HOURS,
        feature_config::REMOVED_INSPECT_LSP_PATHS[0],
        ("gh_read.enabled", "github.read"),
        ("gh_shim.enabled", "github.shim"),
        ("bash.runon_enabled", "remote_exec.enabled"),
    ])
}

struct Renamed {
    harness: Option<String>,
    old: &'static str,
    new: &'static str,
}

fn block<'a>(root: &'a Value, harness: Option<&str>) -> Option<&'a Value> {
    match harness {
        Some(harness) => root.get("harnesses")?.get(harness),
        None => Some(root),
    }
}

fn block_mut<'a>(root: &'a mut Value, harness: Option<&str>) -> &'a mut Value {
    match harness {
        Some(harness) => {
            let overrides = root["harnesses"].as_object_mut().expect("harness object");
            overrides.entry(harness).or_insert_with(|| json!({}))
        }
        None => root,
    }
}

fn collect(view: &ConfigView, draft: &mut Value, notes: &mut Vec<String>) -> Vec<Renamed> {
    let mut renames_found = Vec::new();
    for row in &view.left_out {
        let Some(value) = row
            .value
            .as_ref()
            .filter(|_| row.layer == ConfigLayer::User && row.code == left_out_codes::UNKNOWN)
        else {
            continue;
        };
        let (harness, path) = match row.path.strip_prefix("/harnesses/") {
            Some(path) => {
                let Some((name, path)) = path.split_once('/') else {
                    continue;
                };
                (
                    Some(name.replace("~1", "/").replace("~0", "~")),
                    format!("/{path}"),
                )
            }
            None => (None, row.path.clone()),
        };
        for (old, new) in renames() {
            let Some(setting) = at_omitted_path(&path, &value.0, &pointer(old)) else {
                continue;
            };
            if !fits_old_name(old, setting) {
                notes.push(format!("AFT ignored `{old}` because its value has the wrong type or format. Use `{new}` instead."));
                continue;
            }
            if harness.is_some() && draft.get("harnesses").is_none() {
                draft["harnesses"] = json!({});
            }
            if insert(block_mut(draft, harness.as_deref()), old, setting.clone()) {
                renames_found.push(Renamed {
                    harness: harness.clone(),
                    old,
                    new,
                });
            }
        }
        for &(name, note) in &feature_config::NO_EFFECT_RETIRED_NOTES {
            if at_omitted_path(&path, &value.0, &pointer(name)).is_some() {
                notes.push(note.into());
            }
        }
    }
    renames_found
}

/// Copy only the successors, never the omitted values or other changes the file
/// migration might make. Explicit canonical user settings win.
fn copy_renamed(user: &mut Value, translated: &Value, rename: &Renamed) -> bool {
    let harness = rename.harness.as_deref();
    let Some(translated) = block(translated, harness) else {
        return false;
    };
    if harness.is_some() && user.get("harnesses").is_none() {
        user["harnesses"] = json!({});
    }
    let user = block_mut(user, harness);
    let mut copied = false;
    let destinations = match rename.new {
        "sandbox.profile" => "sandbox.profile.head,sandbox.profile.worker",
        "bash" => "bash.rewrite,bash.compress,bash.background,bash.long_running_reminder_enabled,bash.long_running_reminder_interval_ms",
        new => new,
    };
    for destination in destinations.split(',') {
        if let Some(value) = translated.pointer(&pointer(destination)) {
            copied |= insert(user, destination, value.clone());
        }
    }
    copied
}

fn approved_layers(view: &ConfigView) -> Result<Vec<LayerValue>, startup::Waiting> {
    let mut layers = Vec::new();
    for snapshot in &view.layers {
        if let Some(bytes) = &snapshot.bytes {
            let layer = snapshot
                .layer
                .known_layer()
                .ok_or(startup::Waiting::InvalidSettingsView)?;
            let value =
                review::parse_snapshot(bytes).ok_or(startup::Waiting::InvalidSettingsView)?;
            layers.push(LayerValue::new(layer, value));
        }
    }
    layers.sort_by_key(|layer| layer.layer);
    Ok(layers)
}

fn remove_member(value: &mut Value, path: &str) -> bool {
    let Some((parent, key)) = path.rsplit_once('/') else {
        return false;
    };
    value
        .pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .and_then(|object| object.remove(&key.replace("~1", "/").replace("~0", "~")))
        .is_some()
}

fn keep_within_bounds(
    schema: &Schema,
    layers: &mut [LayerValue],
    context: &ValidationContext,
) -> Result<(), startup::Waiting> {
    let invalid = startup::Waiting::InvalidSettingsView;
    loop {
        let upper = layers.last().ok_or(invalid)?.layer;
        let path = match schema.review_tuple_attributed(layers, context) {
            Ok(_) => match review::validate_harness_bounds(schema, layers, context) {
                Ok(()) => return Ok(()),
                Err(path) => path,
            },
            Err(error)
                if error.layer == Some(upper)
                    && error.refusal.code == RefusalCode::BoundViolated =>
            {
                error.refusal.path
            }
            Err(_) => return Err(invalid),
        };
        // Keep the rest of the approved layer, including unrelated limits.
        if !remove_member(&mut layers.last_mut().ok_or(invalid)?.value, &path) {
            return Err(invalid);
        }
    }
}

/// A project setting fitted against the daemon's default may be too loose for
/// the translated user setting. Fit the approved upper layers against the new
/// lower layers before using them again.
fn rebuild(
    view: &mut ConfigView,
    schema: &Schema,
    layers: Vec<LayerValue>,
    context: &ValidationContext,
) -> Result<(), startup::Waiting> {
    let mut fitted = Vec::new();
    for layer in layers {
        let value = match layer.layer {
            Layer::Project => schema.fit_project(&fitted, &layer.value, context, &|_| false),
            Layer::Workspace => schema.fit_local_layer(layer.layer, &fitted, &layer.value, context),
            _ => {
                fitted.push(layer);
                continue;
            }
        };
        let value = value.map_err(|_| startup::Waiting::InvalidSettingsView)?;
        fitted.push(LayerValue::new(layer.layer, value.document));
        keep_within_bounds(schema, &mut fitted, context)?;
    }
    let tuple = schema
        .review_tuple(&fitted, context)
        .map_err(|_| startup::Waiting::InvalidSettingsView)?;
    view.effective = tuple.effective;
    view.sources = tuple.sources;
    Ok(())
}

/// Applies approved settings that are written under an older name, and returns
/// what the health report says about them.
///
/// AFT ran without these settings before it could read them, so a view that
/// can't be translated is used as it came. An old name must not stop AFT.
pub(super) fn apply(view: &mut ConfigView, schema: &Schema) -> Vec<String> {
    if !matches!(view.status, ConfigStatus::Active | ConfigStatus::Pending)
        || !view.left_out.iter().any(|row| {
            row.layer == ConfigLayer::User
                && row.code == left_out_codes::UNKNOWN
                && row.value.is_some()
        })
    {
        return Vec::new();
    }
    let mut translated = view.clone();
    match translate(&mut translated, schema) {
        Ok(notes) => {
            *view = translated;
            notes
        }
        Err(reason) => {
            tracing::warn!(
                reason = reason.as_str(),
                "AFT could not apply settings written under older names"
            );
            vec!["AFT did not use the settings that your file has under older names. All other settings count.".into()]
        }
    }
}

fn translate(view: &mut ConfigView, schema: &Schema) -> Result<Vec<String>, startup::Waiting> {
    let mut layers = approved_layers(view)?;
    let Some(user) = layers.iter_mut().find(|layer| layer.layer == Layer::User) else {
        return Ok(Vec::new());
    };
    let mut draft = user.value.clone();
    let mut notes = Vec::new();
    let mut found = collect(view, &mut draft, &mut notes);
    if found.is_empty() {
        return Ok(notes);
    }
    let context = ValidationContext::new("aft", view.project_id.clone());
    let translated = migrate_user_config_text(&draft.to_string())
        .ok()
        .and_then(|migration| review::parse_snapshot(migration.text.as_bytes()))
        .ok_or(startup::Waiting::InvalidSettingsView)?;
    // When two old index names set the same field, give credit to the newer
    // spelling, as the file migration does, regardless of the daemon's order.
    found.sort_by_key(|rename| renames().position(|(old, _)| old == rename.old));
    let mut changed = false;
    for rename in found {
        let Renamed { old, new, .. } = rename;
        let mut candidate = user.value.clone();
        if copy_renamed(&mut candidate, &translated, &rename) {
            if schema
                .validate_layer(Layer::User, &candidate, &context)
                .is_err()
            {
                notes.push(format!(
                    "AFT ignored `{old}` because it is not valid as `{new}`."
                ));
                continue;
            }
            changed = true;
            user.value = candidate;
            notes.push(format!(
                "AFT applied the current equivalent of `{old}`: `{new}`."
            ));
        } else {
            notes.push(format!(
                "AFT did not use `{old}`. Its current equivalent is `{new}`."
            ));
        }
    }
    if changed {
        rebuild(view, schema, layers, &context)?;
    }
    notes.sort();
    notes.dedup();
    Ok(notes)
}
