use super::*;
use aft_tools::harness_display::{self as display, Harness};

pub(in crate::subc) fn arguments(tool: &str, args: &Value) -> Value {
    let fields: &[&str] = match tool {
        "edit" | "write" | "read" => &["path", "filePath", "patch"],
        "bash" | "powershell" => &["command", "description"],
        "zoom" => &["batch", "ref", "contextLines", "callgraph"],
        _ => &[],
    };
    Value::Object(
        fields
            .iter()
            .filter_map(|&key| {
                let value = args.get(key)?;
                Some((
                    key.into(),
                    if key == "patch" && value.is_string() {
                        json!("")
                    } else {
                        value.clone()
                    },
                ))
            })
            .collect(),
    )
}

pub(in crate::subc) fn enabled(ctx: &AppContext, identity: &RouteIdentity) -> Option<Harness> {
    let harness = identity.harness_display()?;
    if crate::context::confinement::active() || remote_policy::confined(ctx, identity) != Ok(false)
    {
        return None;
    }
    Some(harness)
}

pub(in crate::subc) fn attach(
    harness: Option<Harness>,
    tool: &str,
    args: &Value,
    result: &mut ToolCallResult,
    root: &Path,
    input: Option<crate::edit::display_diff::Input>,
) {
    let Some(harness) = harness else { return };
    if !result.response.success || !result.response.data.is_object() {
        return;
    }
    let mut reply = result.response.data.clone();
    // The bridge includes these envelope fields in the record it gives the plugins.
    if reply.get("id").is_none() {
        reply["id"] = json!(result.response.id);
    }
    if reply.get("success").is_none() {
        reply["success"] = json!(result.response.success);
    }
    reply["text"] = json!(result.text);
    if let Some(input) = input {
        reply["diff"] = input.diff;
        if let Some(preview) = input.preview {
            reply["preview_diff"] = json!(preview);
        }
    }
    // Bash's native output fields have already crossed the same shell
    // projection as the reply text. Never look up or reopen its raw capture.
    if let Some(value) = display::project(harness, tool, args, &reply, &root.to_string_lossy()) {
        result.response.notices.harness_display = Some(Box::new(value));
    }
}
