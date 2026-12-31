//! Host permission questions for a person's own harness.

use super::*;
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use subc_protocol::scope::ScopeStamp;
pub(super) mod file;
mod questions;
#[cfg(test)]
mod tests;

const CAPABILITY: &str = "asks_person/v1";
const META: &str = "cortexkit/harness-permission";
const UNREADABLE_COMMAND: &str = "unreadable_command";
const TERMINAL_TEXT: &str = "terminal_text";
pub(super) const QUESTION_LIMIT: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Tool {
    Read,
    Edit,
    Arguments,
    Bash,
    Observe,
    Companion,
}

pub(super) fn tool(name: &str) -> Option<Tool> {
    Some(match name {
        "read" => Tool::Read,
        "write" | "edit" | "patch" | "safety" => Tool::Edit,
        "grep" | "glob" | "search" | "delete" | "move" | "ast_replace" | "bash_write" => {
            Tool::Arguments
        }
        "bash" | "powershell" => Tool::Bash,
        "outline" | "zoom" | "callgraph" | "inspect" | "conflicts" | "ast_search" => Tool::Observe,
        "bash_status" | "bash_watch" | "bash_kill" => Tool::Companion,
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
    title: Option<&'static str>,
    rules_only: bool,
    /// Set where the app must not answer from a general rule for this kind.
    about: Option<&'static str>,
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
        if let Some(title) = self.title {
            body["params"]["_meta"][META]["title"] = title.into();
        }
        if self.rules_only {
            body["params"]["_meta"][META]["rules_only"] = true.into();
        }
        if let Some(about) = self.about {
            body["params"]["_meta"][META]["about"] = about.into();
        }
        body
    }

    pub(super) fn allow_without_screen(&self, harness: &str) -> bool {
        harness == "pi" && self.permission == "external_directory"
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

pub(super) fn outside_reply_is_allow_on_pi(body: &[u8]) -> bool {
    reply_is_allow(body)
        || serde_json::from_slice::<Value>(body).is_ok_and(|value| {
            let result = &value["result"];
            let meta = &result["_meta"][META];
            result["action"] == "cancel" && meta["version"] == 1 && meta["outcome"] == "unavailable"
        })
}

fn reply_is_rule_denial(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body).is_ok_and(|value| {
        let result = &value["result"];
        let meta = &result["_meta"][META];
        result["action"] == "decline" && meta["version"] == 1 && meta["outcome"] == "denied_by_rule"
    })
}

pub(super) fn outside_question(
    grant: &AccessGrant,
    written: &Path,
    harness: &str,
    rules_only: bool,
) -> Question {
    let path = grant.path.as_path();
    let resource = |path: &Path| permission_path(Path::new(""), Path::new(""), path);
    let parent = if grant.kind == GrantKind::Subtree {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let written_resource = resource(written);
    let distinct = grant.kind == GrantKind::File
        && !aft_base::read_rules::same_permission_path(&written_resource, &resource(path));
    // Saving a pair of aliases should not authorize an entire directory on
    // either side of a link. The grant itself still uses the resolved identity.
    let offered = if rules_only || distinct {
        grant.clone()
    } else {
        crate::access_policy::directory_scope(grant)
    };
    let pattern = resource(&match offered.kind {
        GrantKind::File => offered.path,
        GrantKind::Subtree => offered.path.join("*"),
    });
    let patterns = if distinct {
        vec![written_resource, pattern]
    } else {
        vec![pattern]
    };
    let always = if aft_base::path_resolution::resolved_differs_per_process(path) {
        Vec::new()
    } else {
        patterns.clone()
    };
    let shown = if distinct { written } else { path };
    let shown_parent = if distinct {
        shown.parent().unwrap_or(shown)
    } else {
        parent
    };
    let operation = match grant.operation {
        AccessOperation::Read => "Read",
        AccessOperation::Write => "Write",
    };
    let pi = harness == "pi";
    Question {
        permission: "external_directory",
        patterns,
        always,
        metadata: json!({"filepath": shown, "parentDir": shown_parent}),
        message: if pi {
            format!("{}: {}", operation.to_ascii_lowercase(), shown.display())
        } else {
            format!(
                "{operation} a file outside the project: {}",
                shown.display()
            )
        },
        exception: true,
        title: pi.then_some("Allow outside access?"),
        rules_only,
        about: None,
    }
}

use aft_base::read_rules::permission_path;

pub(super) fn read_rule_paths(request: &RawRequest) -> Vec<&str> {
    questions::read_rule_paths(request)
}

pub(super) fn file_question(
    root: &Path,
    canonical_root: &Path,
    path: &Path,
    resolved: &Path,
    diff: Option<&str>,
) -> Question {
    let permission = if diff.is_some() { "edit" } else { "read" };
    let named = permission_path(root, canonical_root, path);
    let resolved = permission_path(root, canonical_root, resolved);
    let mut patterns = vec![named];
    if Path::new(&resolved).is_absolute()
        && !aft_base::read_rules::same_permission_path(&patterns[0], &resolved)
    {
        patterns.push(resolved);
    }
    Question {
        permission,
        always: if patterns.len() == 1 {
            vec!["*".into()]
        } else {
            patterns.clone()
        },
        patterns,
        metadata: diff.map_or_else(|| json!({}), |diff| json!({"filepath": path, "diff": diff})),
        message: format!("Allow {permission} of {}?", path.display()),
        exception: false,
        title: None,
        rules_only: false,
        about: None,
    }
}

pub(super) fn allowed_arguments(name: &str, arguments: &Value) -> bool {
    if arguments
        .as_object()
        .is_some_and(|args| args.keys().any(|key| unoffered_argument(key)))
    {
        return false;
    }
    tool(name).is_some()
}

pub(super) fn is_file_tool(name: &str) -> bool {
    matches!(
        tool(name),
        Some(Tool::Read | Tool::Edit | Tool::Arguments | Tool::Observe)
    )
}

pub(super) fn is_read_only_file_call(name: &str, arguments: &Value) -> bool {
    is_file_tool(name) && !manifest::tool_call_is_mutating(name, arguments)
}

pub(super) fn outside_rules_only(
    ctx: &AppContext,
    identity: &RouteIdentity,
    id: &str,
    tool: &str,
    arguments: &Value,
) -> bool {
    use crate::access_policy::OutsideRoots;
    use crate::config::OutsideProject;

    identity.personal_permissions()
        && matches!(identity.harness.as_str(), "opencode" | "opencode2")
        && match ctx.request_outside_roots(id) {
            OutsideRoots::Allow => true,
            OutsideRoots::Ask => {
                ctx.config().file_access.outside_project == OutsideProject::AskToChange
                    && is_read_only_file_call(tool, arguments)
            }
            OutsideRoots::Deny => false,
        }
}

pub(super) fn unoffered_argument(key: &str) -> bool {
    matches!(
        key,
        "sudo"
            | "runon"
            | "return_paths"
            | "returnPaths"
            | "escape_sandbox"
            | "escapeSandbox"
            | "permissions_granted"
            | "permissions_requested"
            | "local_secrets"
            | "localSecrets"
            | "host_fallback"
            | "hostFallback"
    )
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
                    title: None,
                    rules_only: false,
                    about: None,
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
            title: None,
            rules_only: false,
            about: (!external && ask.unreadable).then_some(UNREADABLE_COMMAND),
        });
    }
    // The host must not see the command's ordinary question before any of
    // the outside-directory permissions for that command.
    result
        .make_contiguous()
        .sort_by_key(|question| question.permission != "external_directory");
    result
}

pub(super) fn shell_questions(
    plan: &bash::BashElicitationPlan,
    harness: &str,
    shell: &str,
    outside: crate::access_policy::OutsideRoots,
) -> VecDeque<Question> {
    use crate::access_policy::OutsideRoots;
    let mut questions = bash_questions(plan);
    if outside == OutsideRoots::Allow && harness == "pi" {
        questions.retain(|question| question.permission != "external_directory");
    }
    for question in &mut questions {
        if question.permission == "external_directory" {
            question.rules_only = outside == OutsideRoots::Allow;
            if harness == "pi" {
                question.title = Some("Allow outside access?");
                question.message = format!("access: {}", question.patterns.join(", "));
            }
        } else if shell == "powershell" {
            question.exception = true;
            question.title = Some("Allow PowerShell command?");
            if harness == "pi" {
                question.message = format!("PowerShell commands are conservatively approved one at a time because AFT's POSIX shell scanner cannot safely interpret PowerShell syntax.\n\nExact command:\n{}", plan.command);
            }
        }
        if question.permission == "bash" && matches!(harness, "opencode" | "opencode2") {
            question.permission = "shell";
        }
    }
    questions
}

pub(super) fn shell_floor_refusal(
    ctx: &AppContext,
    id: &str,
    plan: &bash::BashElicitationPlan,
) -> Result<(), Response> {
    let policy = ctx.access_policy(id)?;
    for grant in plan.asks.iter().flat_map(|ask| &ask.targets) {
        if policy
            .capability_floor(grant.operation, grant.kind, &grant.path)
            .is_some()
        {
            return Err(Response::error(
                id,
                "denied_floor",
                policy.floor_denial_message(grant.operation, &grant.path, &grant.path, false),
            ));
        }
    }
    Ok(())
}

/// The daemon's word that the scope belongs to a chat in a person's own app.
pub(super) fn marked(scope: Option<&ScopeStamp>) -> bool {
    scope.is_some_and(|stamp| stamp.attributes.personal == Some(true))
}

/// Whether AFT asks the person in their own app for this bind. The app has to
/// say that it can ask; without that the bind is refused, never treated as a
/// managed chat.
pub(super) fn for_bind(scope: Option<&ScopeStamp>, capabilities: Option<&[String]>) -> bool {
    scope.is_some_and(aft_base::scope_policy::is_personal_chat)
        && capabilities.is_some_and(|caps| caps.iter().any(|cap| cap == CAPABILITY))
}
