use std::collections::BTreeMap;

use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};

use crate::config::SandboxProgramPolicy;

use super::{push_drop, ConfigTier, DroppedKey, TOP_LEVEL_ONLY_REASON, USER_ONLY_REASON};

type Programs = BTreeMap<String, SandboxProgramPolicy>;

const MAX_PROGRAMS: usize = 200;
const MAX_NAME_LEN: usize = 64;
const PRIVILEGED_PROGRAMS: [&str; 4] = ["sudo", "su", "doas", "pkexec"];

/// The names that [`deserialize`] accepts, as a pattern for the Settings page.
pub const SANDBOX_PROGRAM_NAME: &str = "^[A-Za-z0-9._+-]{1,64}$";

/// A program that always asks because it gives a command administrator rights,
/// but that this settings document wants to run inside the sandbox.
pub fn privileged_program_inside(settings: &Value) -> Option<&'static str> {
    let programs = settings.pointer("/sandbox/programs")?;
    PRIVILEGED_PROGRAMS
        .into_iter()
        .find(|name| programs.get(name).is_some_and(|rule| rule == "inside"))
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Programs>, D::Error> {
    let mut programs = Option::<Programs>::deserialize(deserializer)?;
    if let Some(programs) = &mut programs {
        if programs.len() > MAX_PROGRAMS || !programs.keys().all(|name| valid_name(name)) {
            return Err(serde::de::Error::custom(
                "invalid_config_key:sandbox.programs",
            ));
        }
        programs.retain(|name, policy| {
            *policy != SandboxProgramPolicy::Inside || !PRIVILEGED_PROGRAMS.contains(&name.as_str())
        });
    }
    Ok(programs)
}

fn valid_name(name: &str) -> bool {
    (1..=MAX_NAME_LEN).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
}

pub(super) fn schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    use schemars::JsonSchema;

    let mut schema = Programs::json_schema(generator);
    schema.insert(
        "additionalProperties".into(),
        json!({
            "type": "string",
            "oneOf": [
                {"const": SandboxProgramPolicy::Ask, "title": "Ask me"},
                {"const": SandboxProgramPolicy::Inside, "title": "Run inside the sandbox"}
            ]
        }),
    );
    schema.insert("maxProperties".into(), json!(MAX_PROGRAMS));
    schema.insert(
        "propertyNames".into(),
        json!({
            "minLength": 1,
            "maxLength": MAX_NAME_LEN,
            "not": {"pattern": "[^A-Za-z0-9._+-]"}
        }),
    );
    schema.insert(
        "patternProperties".into(),
        json!({(format!("^({})$", PRIVILEGED_PROGRAMS.join("|"))): {"const": "ask"}}),
    );
    schema
}

/// Discard values outside the top-level user settings before validating the
/// sandbox object, so a repository cannot invalidate a user's policy map.
pub(super) fn drop_overrides(
    map: &mut Map<String, Value>,
    tier: &ConfigTier,
    dropped: &mut Vec<DroppedKey>,
) {
    fn remove(block: &mut Map<String, Value>) -> bool {
        block
            .get_mut("sandbox")
            .and_then(Value::as_object_mut)
            .and_then(|sandbox| sandbox.remove("programs"))
            .is_some()
    }

    let user = tier.tier == "user";
    if !user && remove(map) {
        push_drop(dropped, "sandbox.programs", &tier.tier, USER_ONLY_REASON);
    }
    if let Some(blocks) = map.get_mut("harnesses").and_then(Value::as_object_mut) {
        for block in blocks.values_mut().filter_map(Value::as_object_mut) {
            if remove(block) {
                push_drop(
                    dropped,
                    "sandbox.programs",
                    &tier.tier,
                    if user {
                        TOP_LEVEL_ONLY_REASON
                    } else {
                        USER_ONLY_REASON
                    },
                );
            }
        }
    }
}
