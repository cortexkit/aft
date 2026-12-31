use super::*;
use subc_config::Layer;

/// A merged service view loses the distinction between an environment value a
/// person set and one their project supplies. Rebuild these two Bash maps from
/// the same view's contributing files; other settings keep the service merge.
pub(super) fn separate(
    effective: &mut Value,
    layers: &[LayerValue],
    stamped: bool,
) -> ProjectBashSettings {
    let mut lower = json!({});
    let mut project = json!({});
    for kind in [Layer::Fleet, Layer::User, Layer::Workspace, Layer::Project] {
        for layer in layers.iter().filter(|layer| layer.layer == kind) {
            let target = if kind == Layer::Project {
                &mut project
            } else {
                &mut lower
            };
            copy_maps(target, &layer.value);
            if let Some(harnesses) = layer.value.get("harnesses").and_then(Value::as_object) {
                for (name, block) in harnesses {
                    copy_maps(&mut target["harnesses"][name], block);
                }
            }
        }
    }
    remove_maps(effective);
    if let Some(harnesses) = effective
        .get_mut("harnesses")
        .and_then(Value::as_object_mut)
    {
        for block in harnesses.values_mut() {
            remove_maps(block);
        }
    }
    copy_maps(effective, &lower);
    if let Some(harnesses) = lower.get("harnesses").and_then(Value::as_object) {
        for (name, block) in harnesses {
            copy_maps(&mut effective["harnesses"][name], block);
        }
    }
    ProjectBashSettings {
        tier: ConfigTier {
            tier: "project".into(),
            source: "Subconscious project settings".into(),
            doc: project.to_string(),
        },
        stamped,
    }
}

fn remove_maps(value: &mut Value) {
    if let Some(bash) = value.get_mut("bash").and_then(Value::as_object_mut) {
        bash.remove("env");
        bash.remove("filters");
    }
}

fn copy_maps(target: &mut Value, source: &Value) {
    for key in ["env", "filters"] {
        let Some(entries) = source
            .get("bash")
            .and_then(|bash| bash.get(key))
            .and_then(Value::as_object)
        else {
            continue;
        };
        let target = &mut target["bash"][key];
        if target.is_null() {
            *target = json!({});
        }
        target
            .as_object_mut()
            .expect("Bash map")
            .extend(entries.clone());
    }
}
