use super::*;
use crate::gh_shim::vocabulary;

pub(super) const ACTION_DIGEST_CAPABILITY: &str = "plexus:github.action-digest/v1";
pub(crate) const ACTION_DIGEST_UNSUPPORTED: &str = "action_digest_unsupported";
pub(super) const DESCRIBE: &[u8] = br#"{"name":"role.describe","arguments":{}}"#;

pub(super) fn description(
    reply: Result<Vec<u8>, subc_client_rs::CallError>,
) -> Result<Value, String> {
    let bytes = match reply.map_err(aft_base::protocol::preserve_module_call_error) {
        Ok(bytes) => bytes,
        Err(subc_client_rs::CallError::Module(body)) => {
            return Err(format!("refused: {}", body.code))
        }
        Err(error) => return Err(error.to_string()),
    };
    serde_json::from_slice(&bytes).map_err(|_| "the reply was not JSON".to_string())
}

pub(super) fn action_digest(body: &Value) -> Option<&'static str> {
    if body.pointer("/arguments/op").and_then(Value::as_str) == Some("bot_request") {
        vocabulary::write_digest(body.pointer("/arguments/request")?)
    } else {
        None
    }
}

pub(super) fn advertised_digest(
    description: &Value,
    digest: Option<&'static str>,
) -> Option<&'static str> {
    digest.filter(|_| advertises(description, ACTION_DIGEST_CAPABILITY))
}

pub(super) fn advertises(description: &Value, capability: &str) -> bool {
    description["capabilities"]
        .as_array()
        .is_some_and(|capabilities| capabilities.iter().any(|value| value == capability))
}

pub(super) fn advertises_read_bulk(description: &Value) -> bool {
    advertises(description, READ_BULK_CAPABILITY)
        || description["majors"].as_array().is_some_and(|majors| {
            majors.iter().any(|major| {
                major["version"] == "tool-provider/v1"
                    && major["ops"]
                        .as_array()
                        .is_some_and(|ops| ops.iter().any(|value| value == READ_BULK_OPERATION))
            })
        })
}
