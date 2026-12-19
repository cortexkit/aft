use super::*;

/// Check the process opt-in before general schema admission. The same helper
/// runs off-loop against a worker's frozen choice before dispatch.
pub(in crate::subc) fn local_secret_argument_refusal(
    name: &str,
    arguments: &Value,
    enabled: bool,
) -> Option<ErrorBody> {
    (name == "bash" && !enabled && arguments.get("sudo").is_some())
        .then(|| errors::invalid_request("sudo", "argument is absent from the served schema"))
}
