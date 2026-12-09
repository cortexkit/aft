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
                        "Workers' commands write only inside the project",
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
                        "Main agents' commands write only inside the project",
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
        "file_access.outside_project" => {
            let ask = "File tools ask before leaving the project";
            (
                Some(json!(["allow", "ask", "refuse"])),
                [
                    ("allow".into(), "File tools reach any folder without asking"),
                    ("ask".into(), ask),
                    ("ask".into(), ask),
                    ("refuse".into(), "File tools stay inside the project"),
                ],
            )
        }
        "approvals.card_check" => {
            let tap = "AFT's approval cards need a tap";
            let tap_and_check = "Cards need a tap and a check that it's you";
            (
                Some(json!(["tap", "tap_and_check"])),
                [
                    ("tap".into(), tap),
                    ("tap".into(), tap),
                    ("tap_and_check".into(), tap_and_check),
                    ("tap_and_check".into(), tap_and_check),
                ],
            )
        }
        "github.shim" => {
            let bot = "Agents post on GitHub as their own bot";
            (
                Some(json!([false, true])),
                [
                    (false.into(), "Agents use GitHub with your own sign-in"),
                    (true.into(), bot),
                    (true.into(), bot),
                    (true.into(), bot),
                ],
            )
        }
        "bash.project_filters" => {
            let trusted = "A project's output filters run after you trust it";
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
