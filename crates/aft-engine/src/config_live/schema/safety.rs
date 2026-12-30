use serde_json::{json, Map, Value};
use subc_config::Bound;

const LEVELS: [&str; 4] = ["open", "balanced", "careful", "locked"];

pub(super) fn set(node: &mut Map<String, Value>, path: &str) {
    // The profiles already get their project-tier bounds and orderings from layers::set.
    let (ordering, cells): (Option<Value>, [(Value, &str); 4]) = match path {
        "sandbox.profile.worker" => {
            let standard = "Workers' commands also can't touch CortexKit's data or start-up files";
            (
                None,
                [
                    (
                        "credentials".into(),
                        "Workers' commands can't read passwords or keys",
                    ),
                    ("standard".into(), standard),
                    ("standard".into(), standard),
                    (
                        "strict".into(),
                        "Workers' commands write only in the project and other allowed locations",
                    ),
                ],
            )
        }
        "sandbox.profile.head" => {
            let credentials = "Main agents' commands can't read passwords or keys";
            (
                None,
                [
                    ("off".into(), "Main agents' commands run without a sandbox"),
                    ("credentials".into(), credentials),
                    ("credentials".into(), credentials),
                    (
                        "strict".into(),
                        "Main agents' commands write only in the project and other allowed locations",
                    ),
                ],
            )
        }
        "sandbox.escape" => {
            let ask = "A command that leaves the sandbox asks you";
            (
                Some(json!(["allow", "ask"])),
                [
                    ("allow".into(), "Commands leave the sandbox without asking"),
                    ("ask".into(), ask),
                    ("ask".into(), ask),
                    ("ask".into(), ask),
                ],
            )
        }
        "file_access.outside_project" => (
            Some(json!(["allow", "ask_to_change", "ask", "refuse"])),
            [
                ("allow".into(), "File tools reach any folder without asking"),
                (
                    "ask_to_change".into(),
                    "File tools read outside the project without asking, and ask before a change",
                ),
                ("ask".into(), "File tools ask before leaving the project"),
                ("refuse".into(), "File tools stay inside the project"),
            ],
        ),
        "bash.project_filters" => {
            let trusted = "A project's output filters run only if the project is trusted. This version has no command to trust a project yet.";
            (
                Some(json!(["always", "trusted_only"])),
                [
                    (
                        "always".into(),
                        "A project's output filters run without asking",
                    ),
                    ("trusted_only".into(), trusted),
                    ("trusted_only".into(), trusted),
                    ("trusted_only".into(), trusted),
                ],
            )
        }
        _ => return,
    };

    if let Some(ordering) = ordering {
        // The validator needs a bound to compare safety levels, even on user-only settings.
        node.insert("x-ck-bound".into(), json!(Bound::RaiseOnly));
        node.insert("x-ck-ordering".into(), ordering);
    }
    let marks = LEVELS
        .into_iter()
        .zip(cells)
        .map(|(level, (value, line))| (level.into(), json!({"value": value, "line": line})))
        .collect();
    node.insert("x-ck-safety".into(), Value::Object(marks));
}
