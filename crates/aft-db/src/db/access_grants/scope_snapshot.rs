use crate::config::{
    persisted_sandbox, Config, OutsideProject, SandboxConfig, SandboxMode, SandboxRoles,
};
use serde::{Deserialize, Deserializer};
use serde_json::{json, value::RawValue};

pub(super) fn encode(config: &Config) -> serde_json::Result<String> {
    let mut snapshot = serde_json::to_value(config)?;
    let sandbox = &mut snapshot["sandbox"];
    let profile = json!({
        "worker": rollback_mode(config.sandbox.profile.worker),
        "head": rollback_mode(config.sandbox.profile.head),
    });
    let levels = std::mem::replace(&mut sandbox["profile"], profile);
    sandbox["levels"] = levels;
    if config.file_access.outside_project == OutsideProject::AskToChange {
        let access = &mut snapshot["file_access"];
        // A rollback still asks before reading instead of rejecting the whole scope.
        access["outside_project_exact"] = json!(OutsideProject::AskToChange);
        access["outside_project"] = json!(OutsideProject::Ask);
    }
    // Older readers can represent refusal and asking, but not unconditional access.
    snapshot["restrict_to_project_root"] =
        json!(config.file_access.outside_project == OutsideProject::Refuse);
    // Keep the older snapshot's installer fields. The current installer keeps
    // its state separately, so a rollback starts with those collections empty.
    snapshot["lsp_paths_extra"] = json!([]);
    snapshot["lsp_auto_install_binaries"] = json!([]);
    snapshot["lsp_inflight_installs"] = json!([]);
    serde_json::to_string(&snapshot)
}

fn rollback_mode(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::Off => "off",
        SandboxMode::Standard => "relaxed",
        // The old reader has no credentials-only policy. Use strict rather
        // than weakening confinement, and retain the exact level separately.
        SandboxMode::Credentials | SandboxMode::Strict => "strict",
    }
}

pub(super) fn decode(json: &str) -> serde_json::Result<Config> {
    let Snapshot {
        sandbox,
        mut config,
        file_access,
        restrict_to_project_root,
    } = serde_json::from_str(json)?;
    // A stored scope must carry its own policy; the default for an omitted
    // user setting must not replace missing or invalid saved authority.
    let restricted = restrict_to_project_root
        .as_ref()
        .and_then(serde_json::Value::as_bool);
    config.file_access.outside_project = match (file_access, restricted) {
        (Some(access), _) => access
            .outside_project_exact
            .unwrap_or(access.outside_project),
        (None, Some(true)) => OutsideProject::Refuse,
        (None, Some(false)) => OutsideProject::Ask,
        (None, None) => {
            return Err(serde::de::Error::custom(
                "missing stored outside-project policy",
            ))
        }
    };
    config.sandbox = sandbox.config;
    config.sandbox.profile = match (sandbox.levels, sandbox.profile) {
        (Some(levels), _) => SandboxRoles {
            worker: levels.worker,
            head: levels.head,
        },
        (None, Some(profile)) => {
            persisted_sandbox::decode(profile.get(), &[&["worker"], &["head"]])?
        }
        (None, None) => SandboxRoles::default(),
    };
    Ok(config)
}

#[derive(Deserialize)]
struct Snapshot {
    #[serde(default)]
    sandbox: SnapshotSandbox,
    #[serde(default, deserialize_with = "deserialize_present")]
    file_access: Option<SnapshotFileAccess>,
    restrict_to_project_root: Option<serde_json::Value>,
    #[serde(flatten)]
    config: Config,
}

#[derive(Deserialize)]
struct SnapshotFileAccess {
    outside_project: OutsideProject,
    #[serde(default, deserialize_with = "deserialize_present")]
    outside_project_exact: Option<OutsideProject>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct SnapshotSandbox {
    // Keep the rollback profile raw until we know if it is needed.
    #[serde(deserialize_with = "deserialize_present")]
    profile: Option<Box<RawValue>>,
    #[serde(deserialize_with = "deserialize_present")]
    levels: Option<ExactLevels>,
    #[serde(flatten)]
    config: SandboxConfig,
}

#[derive(Deserialize)]
struct ExactLevels {
    worker: SandboxMode,
    head: SandboxMode,
}

// Only absence selects the fallback. A present null still reaches the
// field's typed deserializer (immediately for levels, on use for profile).
fn deserialize_present<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}
