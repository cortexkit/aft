use super::*;

/// The catalog entries `preset` serves, in manifest order, with a worker-only
/// tool placed after the head tool it accompanies.
///
/// A session that may run commands on the remote runner (`runon`) also sees
/// bash's `runon` argument; no other session does. Likewise only a session
/// whose `revision_reads` is on sees the `ref` argument of read, outline and
/// zoom.
pub(in crate::subc) fn tools_for_session(
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
) -> Vec<CatalogTool> {
    tools_for_session_with_local_secrets(
        preset,
        disabled,
        powershell_available,
        runon,
        revision_reads,
        false,
    )
}

pub(in crate::subc) fn tools_for_session_with_local_secrets(
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
    local_secrets: bool,
) -> Vec<CatalogTool> {
    served_tools(preset)
        .iter()
        .filter(|tool| powershell_available || tool.catalog.name != "powershell")
        .filter(|tool| crate::tool_gate::catalog_keeps(&tool.catalog.name, disabled))
        .filter(|tool| {
            tool.catalog.name != "bash_watch" || crate::tool_gate::catalog_keeps("bash", disabled)
        })
        .map(|tool| tool.selected(runon, revision_reads, local_secrets).clone())
        .collect()
}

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
