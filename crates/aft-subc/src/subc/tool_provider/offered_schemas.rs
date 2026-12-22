use super::{served_tools, CatalogPreset, CatalogTool, ServedTool};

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
    offered_tools(
        preset,
        disabled,
        powershell_available,
        runon,
        revision_reads,
        false,
        false,
    )
}

/// The same catalog with the local-secret bash schema when `local_secrets`
/// is on, for a session that cannot escape the sandbox.
#[cfg(test)]
pub(super) fn tools_for_session_with_local_secrets(
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
    local_secrets: bool,
) -> Vec<CatalogTool> {
    offered_tools(
        preset,
        disabled,
        powershell_available,
        runon,
        revision_reads,
        false,
        local_secrets,
    )
}

/// Bash's sandbox-escape argument is offered only when `escape_sandbox` is on,
/// and its `sudo` argument only when local secrets are on.
pub(super) fn offered_tools(
    preset: CatalogPreset,
    disabled: &[String],
    powershell_available: bool,
    runon: bool,
    revision_reads: bool,
    escape_sandbox: bool,
    local_secrets: bool,
) -> Vec<CatalogTool> {
    served_tools(preset)
        .iter()
        .filter(|tool| powershell_available || tool.catalog.name != "powershell")
        .filter(|tool| crate::tool_gate::catalog_keeps(&tool.catalog.name, disabled))
        .filter(|tool| {
            tool.catalog.name != "bash_watch" || crate::tool_gate::catalog_keeps("bash", disabled)
        })
        .map(|tool| {
            tool.selected(runon, revision_reads, escape_sandbox, local_secrets)
                .clone()
        })
        .collect()
}

impl ServedTool {
    fn selected(
        &self,
        runon: bool,
        revision_reads: bool,
        escape_sandbox: bool,
        local_secrets: bool,
    ) -> &CatalogTool {
        if local_secrets {
            let variants = if escape_sandbox {
                &self.with_local_secrets
            } else {
                &self.without_escape_local_secrets
            };
            if let Some(tool) = variants[usize::from(runon)].as_ref() {
                return tool;
            }
        }
        if let Some((local, remote)) = self.without_escape.as_ref().filter(|_| !escape_sandbox) {
            return remote.as_ref().filter(|_| runon).unwrap_or(local);
        }
        runon
            .then_some(self.with_runon.as_ref())
            .flatten()
            .or_else(|| revision_reads.then_some(self.with_ref.as_ref()).flatten())
            .unwrap_or(&self.catalog)
    }
}
