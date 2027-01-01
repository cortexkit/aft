// The build and daemon use the same embedded inputs. A file missing from this
// list is a build error, not a silently unadvertised tool. Each path is written
// out, because `scripts/check-crate-source-paths.py` reads only literal ones.
pub(super) const SOURCES: &[(&str, &str)] = &[
    (
        "ast_replace",
        include_str!("../../tool_definitions/ast_replace.json"),
    ),
    (
        "ast_search",
        include_str!("../../tool_definitions/ast_search.json"),
    ),
    ("bash", include_str!("../../tool_definitions/bash.json")),
    (
        "bash_kill",
        include_str!("../../tool_definitions/bash_kill.json"),
    ),
    (
        "bash_status",
        include_str!("../../tool_definitions/bash_status.json"),
    ),
    (
        "bash_watch",
        include_str!("../../tool_definitions/bash_watch.json"),
    ),
    (
        "bash_write",
        include_str!("../../tool_definitions/bash_write.json"),
    ),
    (
        "callgraph",
        include_str!("../../tool_definitions/callgraph.json"),
    ),
    (
        "conflicts",
        include_str!("../../tool_definitions/conflicts.json"),
    ),
    ("delete", include_str!("../../tool_definitions/delete.json")),
    ("edit", include_str!("../../tool_definitions/edit.json")),
    ("glob", include_str!("../../tool_definitions/glob.json")),
    ("grep", include_str!("../../tool_definitions/grep.json")),
    (
        "inspect",
        include_str!("../../tool_definitions/inspect.json"),
    ),
    ("move", include_str!("../../tool_definitions/move.json")),
    (
        "outline",
        include_str!("../../tool_definitions/outline.json"),
    ),
    ("patch", include_str!("../../tool_definitions/patch.json")),
    ("read", include_str!("../../tool_definitions/read.json")),
    ("safety", include_str!("../../tool_definitions/safety.json")),
    ("search", include_str!("../../tool_definitions/search.json")),
    ("write", include_str!("../../tool_definitions/write.json")),
    ("zoom", include_str!("../../tool_definitions/zoom.json")),
];
