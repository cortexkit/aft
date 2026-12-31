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
            // A higher layer's base value wins over an earlier layer's
            // harness override. Overrides from the same layer still win.
            if let Some(harnesses) = target.get_mut("harnesses").and_then(Value::as_object_mut) {
                for block in harnesses.values_mut() {
                    for key in ["env", "filters"] {
                        if let (Some(higher), Some(earlier)) = (
                            bash_map(&layer.value, key),
                            block
                                .get_mut("bash")
                                .and_then(|bash| bash.get_mut(key))
                                .and_then(Value::as_object_mut),
                        ) {
                            earlier.retain(|name, _| !higher.contains_key(name));
                        }
                    }
                }
            }
            copy_maps(target, &layer.value);
            if let Some(harnesses) = layer.value.get("harnesses").and_then(Value::as_object) {
                for (name, block) in harnesses {
                    if bash_map(block, "env").is_some() || bash_map(block, "filters").is_some() {
                        copy_maps(&mut target["harnesses"][name], block);
                    }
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
        let Some(entries) = bash_map(source, key) else {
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

fn bash_map<'a>(value: &'a Value, key: &str) -> Option<&'a serde_json::Map<String, Value>> {
    value.get("bash")?.get(key)?.as_object()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_project_bash_uses_contributing_files_not_the_merged_user_tier() {
        let layers = [
            LayerValue::new(
                Layer::User,
                json!({
                    "bash":{"env":{"TZ":"user"},"filters":{"shared":{"cap":{"max_lines":5}}}},
                    "harnesses":{"opencode":{"bash":{"env":{"WORKSPACE_ONLY":"user override"}}}}
                }),
            ),
            LayerValue::new(
                Layer::Workspace,
                json!({"bash":{"env":{"WORKSPACE_ONLY":"workspace"}}}),
            ),
            LayerValue::new(
                Layer::Project,
                json!({
                    "bash":{"env":{"TZ":"project"},"filters":{"shared":{"cap":{"max_lines":1}}}},
                    "harnesses":{
                        "opencode":{"bash":{"env":{"PROJECT_ONLY":"project"}}},
                        "pi":{"format_on_edit":false}
                    }
                }),
            ),
        ];
        let mut effective =
            json!({"bash":{"env":{"TZ":"project","NOT_IN_A_FILE":"ignore"},"rewrite":false}});
        let project = separate(&mut effective, &layers, true);
        let harness = crate::harness::Harness::Opencode;
        let tier = validate_user(&effective).unwrap();
        let mut config = crate::config_resolve::resolve_config_for_mode(
            &[tier],
            Some(&harness),
            crate::config_resolve::ConfigMode::Subc(None),
        )
        .config;
        project.apply(&mut config, Some(&harness));
        assert_eq!(config.bash.env.get("TZ").map(String::as_str), Some("user"));
        assert_eq!(
            config.bash.env.get("WORKSPACE_ONLY").map(String::as_str),
            Some("workspace")
        );
        assert!(!config.bash.env.contains_key("NOT_IN_A_FILE"));
        assert!(!config.bash.env.contains_key("PROJECT_ONLY"));
        assert_eq!(
            config
                .bash
                .project_env
                .get("PROJECT_ONLY")
                .map(String::as_str),
            Some("project")
        );
        assert_eq!(config.bash.filters["shared"]["cap"]["max_lines"], 5);
        assert_eq!(
            config.bash.project_filter_settings["shared"]["cap"]["max_lines"],
            1
        );
        assert!(config.bash.project_settings_stamped);
        assert!(!config.experimental_bash_rewrite);
    }
}
