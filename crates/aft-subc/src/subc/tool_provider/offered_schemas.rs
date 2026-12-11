use super::{served_tools, CatalogPreset, CatalogTool};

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
    tools_for_session_with_escape(
        preset,
        disabled,
        powershell_available,
        runon,
        revision_reads,
        false,
    )
}

pub(super) fn tools_for_session_with_escape(
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
    escape_sandbox: bool,
) -> Vec<CatalogTool> {
    served_tools(preset)
        .iter()
        .filter(|tool| powershell_available || tool.catalog.name != "powershell")
        .filter(|tool| crate::tool_gate::catalog_keeps(&tool.catalog.name, disabled))
        .filter(|tool| {
            tool.catalog.name != "bash_watch" || crate::tool_gate::catalog_keeps("bash", disabled)
        })
        .map(|tool| {
            if let Some((local, remote)) = tool.without_escape.as_ref().filter(|_| !escape_sandbox)
            {
                return remote.as_ref().filter(|_| runon).unwrap_or(local).clone();
            }
            match (&tool.with_runon, runon, &tool.with_ref, revision_reads) {
                (Some(with_runon), true, _, _) => with_runon.clone(),
                (_, _, Some(with_ref), true) => with_ref.clone(),
                _ => tool.catalog.clone(),
            }
        })
        .collect()
}
