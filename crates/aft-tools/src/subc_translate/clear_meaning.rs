//! Calls whose meaning is clear although an argument isn't one the tool has.
//!
//! A tool that only reads runs without an argument it doesn't have and says
//! so, and it takes the name that a sister tool uses for the same thing. A
//! tool that changes something never comes here: there an unknown argument
//! could have been a condition of the change.

use serde_json::{Map, Value};

use super::{invalid_request, is_null_or_empty_string, resolve_read_range, TranslateError};

/// The tools that only read, each with the arguments its command takes. Beside
/// the published ones these are older spellings and what AFT's hosts add to a
/// call, so none of them is reported as unknown.
const READING_TOOLS: &[(&str, &[&str])] = &[
    (
        "read",
        &[
            "path",
            "filePath",
            "startLine",
            "endLine",
            "limit",
            "offset",
            "ref",
            "raw_text",
            "vision_capability",
        ],
    ),
    (
        "grep",
        &["pattern", "include", "path", "offset", "case_sensitive"],
    ),
    ("glob", &["pattern", "path"]),
    (
        "search",
        &[
            "query",
            "pattern",
            "topK",
            "offset",
            "includeTests",
            "path",
            "hint",
        ],
    ),
    (
        "outline",
        &[
            "target",
            "files",
            "includeTests",
            "include_tests",
            "ref",
            "_exclude_read_paths",
        ],
    ),
    (
        "zoom",
        &[
            "batch",
            "contextLines",
            "callgraph",
            "ref",
            "targets",
            "target",
            "path",
            "filePath",
            "url",
            "symbols",
            "_exclude_read_paths",
        ],
    ),
    (
        "inspect",
        &["sections", "scope", "offset", "topK", "includeTests"],
    ),
    (
        "callgraph",
        &[
            "op",
            "path",
            "filePath",
            "symbol",
            "depth",
            "expression",
            "toSymbol",
            "toPath",
            "toFile",
            "includeTests",
            "includeUnresolved",
        ],
    ),
    ("conflicts", &["path"]),
    (
        "ast_search",
        &["pattern", "lang", "paths", "globs", "contextLines"],
    ),
    (
        "bash_status",
        &[
            "taskId",
            "task_id",
            "params",
            "outputMode",
            "output_mode",
            "outputOffset",
            "output_offset",
            "stderrOffset",
            "stderr_offset",
            "extend_timeout",
            "structured_output",
        ],
    ),
];

/// Approvals that a plugin host adds beside the model's arguments of any tool.
const HOST_APPROVALS: &str = "permissions_granted";

/// A name that a sister tool uses for the same thing: tool, that name, the
/// tool's own name.
const SISTER_NAMES: &[(&str, &str, &str)] = &[
    ("outline", "path", "target"),
    ("search", "limit", "topK"),
    ("bash_status", "stdoutOffset", "outputOffset"),
];

fn reading_tool(tool: &str) -> Option<&'static [&'static str]> {
    READING_TOOLS
        .iter()
        .find(|(name, _)| *name == tool)
        .map(|(_, arguments)| *arguments)
}

/// Whether this call only reads. `bash_status` also moves a command's kill
/// limit when it is asked to.
pub fn call_only_reads(tool: &str, arguments: &Value) -> bool {
    reading_tool(tool).is_some() && !crate::host_tool_names::tool_call_is_mutating(tool, arguments)
}

/// Whether the command of a reading tool takes this argument.
pub fn command_takes(tool: &str, argument: &str) -> bool {
    argument == HOST_APPROVALS
        || reading_tool(tool).is_some_and(|arguments| arguments.contains(&argument))
}

/// Read a sister tool's name for an argument as this tool's own. A call that
/// gives both with different values is refused rather than picking one.
pub fn rename_sister_arguments(
    tool: &str,
    arguments: &mut Map<String, Value>,
) -> Result<(), TranslateError> {
    for (_, sister, own) in SISTER_NAMES.iter().filter(|(name, _, _)| *name == tool) {
        let Some(value) = arguments.remove(*sister) else {
            continue;
        };
        if is_null_or_empty_string(Some(&value)) {
            continue;
        }
        if is_null_or_empty_string(arguments.get(*own)) {
            arguments.insert((*own).to_string(), value);
        } else if arguments[*own] != value {
            return Err(invalid_request(format!(
                "both `{own}` and `{sister}` were sent with different values; they name the same argument, so send only `{own}`"
            )));
        }
    }
    Ok(())
}

/// Take the arguments that `takes` doesn't know out of a reading tool's call.
///
/// A name that only its surrounding blanks make unknown stays: the caller
/// meant the argument, so dropping it would change what the call does.
pub fn drop_unknown_arguments(
    arguments: &mut Map<String, Value>,
    takes: impl Fn(&str) -> bool,
) -> Vec<String> {
    let unknown = arguments
        .keys()
        .filter(|name| !takes(name) && !takes(name.trim()))
        .cloned()
        .collect::<Vec<_>>();
    for name in &unknown {
        arguments.remove(name);
    }
    unknown
}

/// The reply's lines about the arguments a call ran without.
pub(crate) fn ignored_arguments_note(tool: &str, ignored: &[String]) -> Option<String> {
    let tool = crate::tool_gate::canonical_tool_name(tool).unwrap_or(tool);
    let name = crate::host_tool_names::reply_tool_name(tool);
    let lines = ignored
        .iter()
        .map(|argument| {
            if (tool, argument.as_str()) == ("aft_search", "include") {
                let hint = aft_base::tool_gate::reply_hint("grep", " Use grep to limit them.");
                return format!("Ignored: `include` isn't an argument of {name}, so all files were searched.{hint}");
            }
            // The name comes from the call and can be any text of any length.
            let shown = match argument.char_indices().nth(80) {
                Some((end, _)) => format!("{}…", argument[..end].escape_debug()),
                None => argument.escape_debug().to_string(),
            };
            format!("Ignored: `{shown}` isn't an argument of {name}.")
        })
        .collect::<Vec<_>>();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The reply's line about a `read` whose end line was taken as a line count.
pub(crate) fn read_count_note(arguments: &Value) -> Option<String> {
    let counted = resolve_read_range(arguments.as_object()?).ok()?.counted?;
    let (name, start, count) = (counted.start_name, counted.start, counted.count);
    let lines = if count == 1 {
        "this is 1 line".to_string()
    } else {
        format!("these are {count} lines")
    };
    Some(format!(
        "endLine {count} is before {name} {start}, so {lines} from line {start}."
    ))
}

/// The refusal of a `read` that names a web page.
pub(super) fn web_address_refusal() -> TranslateError {
    use crate::host_tool_names::reply_tool_name;
    use aft_base::tool_gate::reply_tool_available;
    let mut message = "read opens local files.".to_owned();
    if reply_tool_available("outline") {
        message.push_str(&format!(
            " For a web page, use {} with this address",
            reply_tool_name("aft_outline")
        ));
        if reply_tool_available("zoom") {
            message.push_str(&format!(
                ", then {} on a heading",
                reply_tool_name("aft_zoom")
            ));
        }
        message.push('.');
    }
    invalid_request(message)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::super::{subc_translate, subc_translate_owned};
    use super::*;
    use crate::host_tool_names::ReplyToolNames;
    use serde_json::json;

    #[test]
    fn a_sister_tools_name_is_taken_as_the_right_one() {
        for (tool, sister, own) in [
            ("outline", json!({"path":"src"}), json!({"target":"src"})),
            (
                "search",
                json!({"query":"q", "limit":5}),
                json!({"query":"q", "topK":5}),
            ),
            (
                "bash_status",
                json!({"taskId":"t", "stdoutOffset":7}),
                json!({"taskId":"t", "outputOffset":7}),
            ),
        ] {
            let translate = |args: &Value| subc_translate(tool, args, Path::new("/project"));
            assert_eq!(translate(&sister).unwrap(), translate(&own).unwrap());

            let mut both = sister.clone();
            for (key, value) in own.as_object().unwrap() {
                both[key.as_str()] = value.clone();
            }
            assert_eq!(translate(&both).unwrap(), translate(&own).unwrap());
            let (_, _, name) = SISTER_NAMES.iter().find(|row| row.0 == tool).unwrap();
            both[*name] = json!(9);
            let refused = translate(&both).unwrap_err();
            assert_eq!(refused.code, "invalid_request");
            assert!(refused.message.contains("send only"), "{}", refused.message);
        }
    }

    #[test]
    fn unknown_arguments_are_dropped_and_named() {
        let mut arguments = json!({"pattern":"x", "limit":5, " path":"src"});
        let ignored = drop_unknown_arguments(arguments.as_object_mut().unwrap(), |name| {
            command_takes("grep", name)
        });
        // " path" names an argument, so it isn't dropped without a word.
        assert_eq!(arguments, json!({"pattern":"x", " path":"src"}));
        let _names = ReplyToolNames::Bare.enter();
        assert_eq!(
            ignored_arguments_note("grep", &ignored).unwrap(),
            "Ignored: `limit` isn't an argument of grep."
        );
        assert_eq!(
            ignored_arguments_note("search", &["include".into()]).unwrap(),
            "Ignored: `include` isn't an argument of search, so all files were searched. Use grep to limit them."
        );
        assert_eq!(ignored_arguments_note("grep", &[]), None);
    }

    #[test]
    fn only_reading_calls_run_without_an_unknown_argument() {
        for tool in ["edit", "write", "bash", "ast_replace", "safety", "delete"] {
            assert!(!call_only_reads(tool, &json!({})), "{tool}");
        }
        assert!(call_only_reads("bash_status", &json!({"taskId":"t"})));
        assert!(!call_only_reads(
            "bash_status",
            &json!({"taskId":"t", "extend_timeout":1000})
        ));
    }

    #[test]
    fn read_with_a_web_address_names_the_tools_for_web_pages() {
        let _names = ReplyToolNames::Bare.enter();
        let refused = subc_translate_owned(
            "read",
            json!({"path":"https://example.com/docs"}),
            Path::new("/project"),
        )
        .unwrap_err();
        assert_eq!(
            refused.message,
            "read opens local files. For a web page, use outline with this address, then zoom on a heading."
        );
    }
}
