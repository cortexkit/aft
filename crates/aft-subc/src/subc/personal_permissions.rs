//! Host permission questions for a person's own harness.

use super::*;
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use subc_protocol::scope::{ScopeKind, ScopeStamp};
pub(super) mod file;
#[cfg(test)]
mod tests;

const CAPABILITY: &str = "asks_person/v1";
const META: &str = "cortexkit/harness-permission";
pub(super) const QUESTION_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Tool {
    Read,
    Edit,
    Bash,
    Observe,
}

pub(super) fn tool(name: &str) -> Option<Tool> {
    Some(match name {
        "read" => Tool::Read,
        "write" | "edit" => Tool::Edit,
        "bash" => Tool::Bash,
        "conflicts" | "ast_search" => Tool::Observe,
        _ => return None,
    })
}

pub(super) fn unavailable(id: &str) -> Response {
    Response::error(
        id,
        crate::access_policy::PERMISSION_ASK_UNAVAILABLE,
        "Permission denied.",
    )
}

pub(super) fn declined(id: &str, operation: &str, target: &str) -> Response {
    Response::error(
        id,
        "access_declined",
        consent::declined_message(operation, target, None),
    )
}

pub(super) struct Question {
    permission: &'static str,
    patterns: Vec<String>,
    always: Vec<String>,
    metadata: Value,
    message: String,
    exception: bool,
}

impl Question {
    /// `call_key` is what the caller sent with its `tool.call`: its client
    /// doesn't tell it the corr, so two calls on one route differ only by this.
    pub(super) fn body(&self, tool_corr: u64, call_key: Option<&str>) -> Value {
        let mut body = json!({
            "method": BASH_ELICITATION_CREATE_METHOD,
            "params": {
                "mode": "form",
                "message": self.message,
                "requestedSchema": {
                    "type": "object",
                    "properties": {"decision": {"type": "string", "enum": ["allow", "deny"]}},
                    "required": ["decision"],
                    "additionalProperties": false,
                },
                "_meta": { (META): {
                    "version": 1,
                    "in_reply_to": tool_corr,
                    "permission": self.permission,
                    "patterns": self.patterns,
                    "always": self.always,
                    "metadata": self.metadata,
                    "exception": self.exception,
                }},
            },
        });
        if let Some(key) = call_key {
            body["params"]["_meta"][META]["call_key"] = key.into();
        }
        body
    }
}

pub(super) fn reply_is_allow(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let result = &value["result"];
    let meta = &result["_meta"][META];
    result["action"] == "accept"
        && result["content"]["decision"] == "allow"
        && meta["version"] == 1
        && meta["outcome"] == "allowed"
}

pub(super) fn outside_question(grant: &AccessGrant) -> Question {
    let path = grant.path.as_path();
    let parent = if grant.kind == GrantKind::Subtree {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let offered = crate::access_policy::directory_scope(grant);
    let pattern = match offered.kind {
        GrantKind::File => offered.path,
        GrantKind::Subtree => offered.path.join("*"),
    }
    .to_string_lossy()
    .into_owned();
    let always = (!aft_base::path_resolution::resolved_differs_per_process(path))
        .then(|| pattern.clone())
        .into_iter()
        .collect();
    let operation = match grant.operation {
        AccessOperation::Read => "Read",
        AccessOperation::Write => "Write",
    };
    Question {
        permission: "external_directory",
        patterns: vec![pattern.clone()],
        always,
        metadata: json!({"filepath": path, "parentDir": parent}),
        message: format!("{operation} a file outside the project: {}", path.display()),
        exception: true,
    }
}

fn permission_path(root: &Path, path: &Path) -> String {
    if root.parent().is_some() {
        if let Ok(relative) = path.strip_prefix(root) {
            return if relative.as_os_str().is_empty() {
                ".".into()
            } else {
                relative.to_string_lossy().into_owned()
            };
        }
    }
    path.to_string_lossy().into_owned()
}

pub(super) fn file_question(root: &Path, path: &Path, diff: Option<&str>) -> Question {
    let permission = if diff.is_some() { "edit" } else { "read" };
    Question {
        permission,
        patterns: vec![permission_path(root, path)],
        always: vec!["*".into()],
        metadata: diff.map_or_else(|| json!({}), |diff| json!({"filepath": path, "diff": diff})),
        message: format!("Allow {permission} of {}?", path.display()),
        exception: false,
    }
}

pub(super) fn allowed_arguments(name: &str, arguments: &Value) -> bool {
    match tool(name) {
        Some(Tool::Edit) if name == "edit" => {
            arguments
                .get("path")
                .and_then(Value::as_str)
                .is_some_and(|path| !path.contains(['*', '?', '[', '{']))
                && arguments
                    .get("edits")
                    .and_then(Value::as_array)
                    .is_some_and(|edits| {
                        !edits.is_empty()
                            && edits.iter().all(|edit| {
                                edit.get("oldString").is_some_and(Value::is_string)
                                    && ["startLine", "endLine", "content", "line_start", "line_end"]
                                        .iter()
                                        .all(|key| edit.get(key).is_none())
                            })
                    })
                && ["symbol", "patch", "appendContent", "content", "oldString"]
                    .iter()
                    .all(|key| arguments.get(key).is_none())
        }
        Some(Tool::Bash) => [
            "sudo",
            "runon",
            "pty",
            "escape_sandbox",
            "escapeSandbox",
            "permissions_granted",
            "permissions_requested",
            "local_secrets",
        ]
        .iter()
        .all(|key| arguments.get(key).is_none()),
        Some(_) => true,
        None => false,
    }
}

pub(super) fn bash_questions(plan: &bash::BashElicitationPlan) -> VecDeque<Question> {
    use crate::bash_permissions::PermissionKind;
    let mut result = VecDeque::<Question>::new();
    let mut grouped = None;
    for ask in &plan.asks {
        let external = ask.kind == PermissionKind::ExternalDirectory;
        if !external && !ask.unreadable && ask.reason.as_deref().is_none_or(str::is_empty) {
            let index = *grouped.get_or_insert_with(|| {
                result.push_back(Question {
                    permission: "bash",
                    patterns: Vec::new(),
                    always: Vec::new(),
                    metadata: json!({}),
                    message: format!("Allow bash command `{}`?", plan.command),
                    exception: false,
                });
                result.len() - 1
            });
            let group = &mut result[index];
            for pattern in &ask.patterns {
                if !group.patterns.contains(pattern) {
                    group.patterns.push(pattern.clone())
                }
            }
            for pattern in &ask.always {
                if !group.always.contains(pattern) {
                    group.always.push(pattern.clone())
                }
            }
            continue;
        }
        let mut metadata = json!({});
        if let Some(reason) = ask.reason.as_deref().filter(|reason| !reason.is_empty()) {
            let key = if !external && !ask.unreadable {
                "aftReason"
            } else {
                "reason"
            };
            metadata[key] = json!(reason);
        }
        if ask.unreadable && !external {
            metadata["input"] = json!({"command": plan.command});
        }
        result.push_back(Question {
            permission: if external {
                "external_directory"
            } else {
                "bash"
            },
            patterns: ask.patterns.clone(),
            always: ask.always.clone(),
            metadata,
            message: format!("Allow bash command `{}`?", plan.command),
            exception: external || ask.unreadable,
        });
    }
    // The host must not see the command's ordinary question before any of
    // the outside-directory permissions for that command.
    result
        .make_contiguous()
        .sort_by_key(|question| question.permission != "external_directory");
    result
}

/// The daemon's word that the scope belongs to a chat in a person's own app.
pub(super) fn marked(scope: Option<&ScopeStamp>) -> bool {
    scope.is_some_and(|stamp| stamp.attributes.personal == Some(true))
}

/// Whether AFT asks the person in their own app for this bind. The app has to
/// say that it can ask; without that the bind is refused, never treated as a
/// managed chat.
pub(super) fn for_bind(scope: Option<&ScopeStamp>, capabilities: Option<&[String]>) -> bool {
    marked(scope)
        && scope.is_some_and(|stamp| {
        stamp.kind == ScopeKind::Head
            && stamp.owner_authorized
            && matches!(&stamp.owner, Principal::Reserved { module_id } if module_id == "thalamus-harness")
            && stamp.attributes.agent_id.is_none()
            && capabilities.is_some_and(|caps| caps.iter().any(|cap| cap == CAPABILITY))
    })
}
