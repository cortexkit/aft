use super::*;
use aft_tools::harness_display::{self as display, Harness};

static PI_OUTPUT_SCHEMAS: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../../subc_pi_output_schemas.json"))
        .expect("the embedded Pi output schemas are JSON")
});

fn schema_name(tool: &str) -> &str {
    match tool {
        "powershell" => "bash",
        "aft_search" => "search",
        _ => tool,
    }
}

pub(in crate::subc) fn decorate_catalog(form: Option<Harness>, answer: &mut Value) {
    if form != Some(Harness::Pi) {
        return;
    }
    if let Some(tools) = answer["tools"].as_array_mut() {
        for tool in tools {
            let schema = tool["name"]
                .as_str()
                .and_then(|name| PI_OUTPUT_SCHEMAS.get(schema_name(name)));
            if let Some(schema) = schema {
                tool["_meta"][display::KEY]["output_schema"] = schema.clone();
            }
        }
    }
}

/// A handoff built on the frame loop has no native output to project. Its
/// task ID is already in the authorized reply text.
pub(in crate::subc) fn attach_running_bash(identity: &RouteIdentity, result: &mut ToolCallResult) {
    if identity.harness_display() != Some(Harness::Pi)
        || !result.response.success
        || result.response.data["status"] != "running"
    {
        return;
    }
    if let Some(task_id) = result.response.data["task_id"]
        .as_str()
        .filter(|id| !id.is_empty())
    {
        result.response.notices.harness_display = Some(Box::new(json!({
            "structured": {"task_id": task_id, "status": "running"},
        })));
    }
}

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
                    match (key, value.as_str()) {
                        ("patch", Some(_)) => json!(""),
                        ("command", Some(command)) => {
                            json!(aft_base::log_redact::redact_command(command))
                        }
                        ("description", Some(description)) => {
                            json!(aft_base::log_redact::redact_output(description))
                        }
                        ("path" | "filePath", Some(path)) if path.starts_with('~') => {
                            json!(crate::git_root_resolution::expand_tilde(path))
                        }
                        _ => value.clone(),
                    },
                ))
            })
            .collect(),
    )
}

pub(in crate::subc) fn enabled(ctx: &AppContext, identity: &RouteIdentity) -> Option<Harness> {
    let harness = identity.harness_display()?;
    if crate::context::confinement::active()
        || remote_policy::confinement_from_memory(ctx, identity) != Some(Ok(false))
    {
        return None;
    }
    Some(harness)
}

pub(in crate::subc) fn replay_policy(
    executor: &Executor,
    identity: &RouteIdentity,
) -> wire::ToolResponsePolicy {
    let mut policy = identity.reply_policy();
    policy.harness_display = policy.harness_display.and_then(|_| {
        let ctx = executor.actor_context(&identity.root)?;
        enabled(&ctx, identity)
    });
    policy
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
    if !result.response.success
        || !result.response.data.is_object()
        || !display::supports(harness, tool)
    {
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
    if matches!(tool, "bash_status" | "bash_kill" | "bash_write") && reply.get("command").is_some()
    {
        // The native field remains raw for compatibility. Display only the
        // spelling the task registry masked with the credentials used at launch.
        if let Some(command) = &result.response.notices.masked_shell_command {
            reply["command"] = json!(command);
        } else if let Some(reply) = reply.as_object_mut() {
            reply.remove("command");
        }
    }
    if let Some(input) = input {
        if let Some(diff) = input.diff {
            reply["diff"] = diff;
        }
        if let Some(preview) = input.preview {
            reply["preview_diff"] = json!(preview);
        }
    }
    // Bash's native output fields have already crossed the same shell
    // projection as the reply text. Never look up or reopen its raw capture.
    let mut value = display::project(harness, tool, args, &reply, &root.to_string_lossy());
    if harness == Harness::Pi && consent::requested_ask(&result.response).is_none() {
        let name = schema_name(tool);
        if let Some(structured) = PI_OUTPUT_SCHEMAS
            .get(name)
            .and_then(|schema| display::project_structured(name, &reply, schema))
        {
            value.get_or_insert_with(|| json!({}))["structured"] = structured;
        }
    }
    result.response.notices.harness_display = value.map(Box::new);
}
