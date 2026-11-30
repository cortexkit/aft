use serde_json::Value;

pub(crate) struct CatalogPlatform(Option<Value>);

impl CatalogPlatform {
    pub(crate) fn native() -> Self {
        // Catalog replies have no OS field. The test and the native AFT
        // binary that serves the catalog run on the same platform.
        let overrides = match std::env::consts::OS {
            "linux" => return Self(None),
            "macos" => include_str!("tool_provider_catalog_macos.json"),
            "windows" => include_str!("tool_provider_catalog_windows.json"),
            os => panic!("no catalog goldens for {os}"),
        };
        Self(Some(serde_json::from_str(overrides).unwrap()))
    }

    pub(crate) fn expected(&self, name: &str, linux: &Value) -> Value {
        let Some(overrides) = &self.0 else {
            return linux.clone();
        };
        let entry = overrides
            .get(name)
            .unwrap_or_else(|| panic!("no catalog golden for {}/{name}", std::env::consts::OS));
        apply_overrides(linux.clone(), entry)
    }
}

pub(crate) fn omit_bash_remote(reply: &mut Value) {
    if let Some(bash) = reply["tools"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|tool| tool["name"] == "bash")
    {
        // Keep the serialized order of all the remaining fields.
        bash.as_object_mut()
            .unwrap()
            .retain(|key, _| key != "remote");
    }
}

pub(crate) fn apply_overrides(mut reply: Value, entry: &Value) -> Value {
    omit_bash_remote(&mut reply);
    let digest = entry["digest"].as_str().expect("catalog digest override");
    reply["generation"] = Value::String(digest.into());
    reply["catalog_digest"] = Value::String(digest.into());
    if let Some(text) = entry.get("system_text") {
        reply["system_text"] = text.clone();
    }
    reply
}
