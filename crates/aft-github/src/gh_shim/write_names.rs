//! How refusals and audit lines name a write.

use super::*;

/// The name a write goes by in its refusal and audit line.
pub(super) fn write_command(args: &[OsString]) -> String {
    let Some((verb, subcommand, head_index)) = command_head(args) else {
        return "this invocation".to_string();
    };
    if verb == "api" {
        return match api_request_shape(&args[head_index..]) {
            Some(shape) => format!("api:{}:{}", shape.effective_method(), shape.path),
            None => verb,
        };
    }
    verb_tuple(verb, subcommand)
}

pub(super) fn account_write_description(tuple: &str, named: Option<&str>) -> String {
    match (tuple, named) {
        ("repo create", Some(named)) => format!("creates the new repository {named}"),
        ("repo create", None) => "creates a new repository".to_string(),
        ("repo fork", Some(named)) => format!("forks {named} into the caller's account"),
        ("repo fork", None) => "creates a fork in the caller's account".to_string(),
        _ if tuple.starts_with("gist ") => "acts on the caller's gists".to_string(),
        _ if tuple.starts_with("project ") => {
            "acts on a project owned by a user or organization".to_string()
        }
        _ => "changes the caller's account keys".to_string(),
    }
}
