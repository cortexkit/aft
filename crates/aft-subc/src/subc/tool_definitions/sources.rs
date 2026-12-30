// The build and daemon use the same embedded inputs. A file missing from this
// list is a build error, not a silently unadvertised tool.
macro_rules! sources {
    ($($name:literal),+ $(,)?) => {
        &[$(($name, include_str!(concat!("../../tool_definitions/", $name, ".json")))),+]
    };
}

pub(super) const SOURCES: &[(&str, &str)] = sources![
    "ast_replace",
    "ast_search",
    "bash",
    "bash_kill",
    "bash_status",
    "bash_watch",
    "bash_write",
    "callgraph",
    "conflicts",
    "delete",
    "edit",
    "glob",
    "grep",
    "inspect",
    "move",
    "outline",
    "patch",
    "read",
    "safety",
    "search",
    "write",
    "zoom",
];
