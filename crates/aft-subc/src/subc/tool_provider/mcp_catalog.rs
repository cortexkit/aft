use cortexkit_role_tool_provider::errors;
use subc_protocol::ErrorBody;

const HOST_TOOLS: &[(&str, &[&str])] = &[
    // Claude Code already has its own file, shell, grep and glob tools.
    (
        "mcp:claude-code",
        &[
            "search",
            "outline",
            "zoom",
            "callgraph",
            "inspect",
            "ast_search",
            "ast_replace",
        ],
    ),
];

pub(super) fn presetless_tools(
    harness: &str,
    preset: Option<&str>,
) -> Option<&'static [&'static str]> {
    if preset.is_some() {
        return None;
    }
    HOST_TOOLS
        .iter()
        .find_map(|&(host, tools)| (host == harness).then_some(tools))
}

pub(in crate::subc) fn admit_host_catalog(
    harness: &str,
    preset: Option<&str>,
    name: &str,
) -> Result<(), ErrorBody> {
    let canonical = super::head_catalog_name(name).unwrap_or(name);
    if presetless_tools(harness, preset).is_some_and(|tools| !tools.contains(&canonical)) {
        return Err(errors::unknown_tool(name));
    }
    Ok(())
}
