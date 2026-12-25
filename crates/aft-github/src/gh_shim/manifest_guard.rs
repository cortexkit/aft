use std::cell::Cell;
use std::collections::BTreeMap;
use std::ffi::OsString;

use super::{
    api_request_shape, command_head, command_list, graphql_document_shape, invocation_verb,
    is_unbound_safe, live_owners, refuse, Manifest, RefusalCode, StatePaths,
};

pub(super) const POLICY_CHANGED: &str =
    "The list of GitHub bots changed before the command could run. Nothing was sent. Start the command again.";

/// How a refusal names a command that no list declares.
pub(super) fn undeclared_subject(args: &[OsString]) -> String {
    match invocation_verb(args) {
        Some(verb) if verb == "api" => api_refusal_subject(args),
        Some(verb) => format!("verb \"{verb}\""),
        // A non-UTF-8 argument vector has no verb that can be quoted back.
        None => "this invocation".to_string(),
    }
}

pub(super) fn api_refusal_subject(args: &[OsString]) -> String {
    let Some((_, _, index)) = command_head(args) else {
        return "api (uninspectable endpoint)".into();
    };
    let args = &args[index..];
    let Some(shape) = api_request_shape(args) else {
        return "api (uninspectable endpoint)".into();
    };
    if shape.path != "/graphql" {
        return format!("api {} {}", shape.effective_method(), shape.path);
    }
    let mutation = args.iter().filter_map(|arg| arg.to_str()).any(|arg| {
        let field = arg
            .strip_prefix("--field=")
            .or_else(|| arg.strip_prefix("--raw-field="))
            .or_else(|| arg.strip_prefix("-f"))
            .or_else(|| arg.strip_prefix("-F"))
            .unwrap_or(arg);
        let Some(document) = field.strip_prefix("query=") else {
            return false;
        };
        graphql_document_shape(document).has_mutation
    });
    format!(
        "api graphql ({})",
        if mutation {
            "mutation"
        } else {
            "uninspectable query"
        }
    )
}

/// The list of commands and the owners that a command started under.
pub(super) struct ManifestGuard<'a> {
    paths: &'a StatePaths,
    initial: Option<Manifest>,
    /// The owners behind `initial`. The commands can't change while this
    /// process runs, so only the owners can.
    owners: Option<Option<BTreeMap<String, String>>>,
    changed: Cell<bool>,
}

impl<'a> ManifestGuard<'a> {
    pub(super) fn new(paths: &'a StatePaths) -> Self {
        let owners = live_owners::view(paths);
        Self {
            paths,
            initial: command_list::in_force(&owners),
            owners: owners.decision_basis(),
            changed: Cell::new(false),
        }
    }

    pub(super) fn initial(&self) -> Option<&Manifest> {
        self.initial.as_ref()
    }

    /// The list in force now. A difference stays noted, also when the first
    /// owners come back.
    pub(super) fn observe(&self) -> Option<Manifest> {
        let owners = live_owners::view(self.paths);
        if self.owners != owners.decision_basis() {
            self.changed.set(true);
        }
        command_list::in_force(&owners)
    }

    /// Run a command while no list is in force: only one that writes nothing
    /// to GitHub.
    pub(super) fn dispatch_without_a_list(
        &self,
        args: &[OsString],
        delegate: impl FnOnce(&[OsString]) -> i32,
    ) -> i32 {
        without_a_list_refusal(args).unwrap_or_else(|| delegate(args))
    }

    pub(super) fn delegate(
        &self,
        args: &[OsString],
        delegate: impl FnOnce(&[OsString]) -> i32,
    ) -> i32 {
        let current = self.observe();
        if self.changed.get() {
            return refuse(RefusalCode::ManifestUnavailable, POLICY_CHANGED);
        }
        match current {
            Some(_) => delegate(args),
            None => self.dispatch_without_a_list(args, delegate),
        }
    }
}

/// The refusal of a command that no list decides about, if it may write.
///
/// The shim runs here only because the person switched it on, or because a bot
/// is known. Any repository may have a bot then, so no write runs as the
/// person, also not with the operator's prefix. `github.shim: false` lifts it.
pub(super) fn without_a_list_refusal(args: &[OsString]) -> Option<i32> {
    if is_unbound_safe(args) {
        return super::worker_reads::refuse_without_a_list(args);
    }
    Some(refuse(
        RefusalCode::ManifestUnavailable,
        command_list::texts::NO_LIST,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gh_shim_refuses_when_an_owner_changed_even_if_the_first_one_returns() {
        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(temp.path().to_owned());
        let write = |agent: &str| {
            let list = serde_json::json!({
                "format_version": 1,
                "generation": 1,
                "repositories": {"example/project": agent},
            });
            std::fs::write(temp.path().join(live_owners::FILE_NAME), list.to_string()).unwrap();
        };
        write("agent-one");
        let guard = ManifestGuard::new(&paths);
        assert!(guard.initial().is_some());
        let args = [OsString::from("issue"), OsString::from("list")];
        assert_eq!(guard.delegate(&args, |_| 73), 73);
        write("agent-two");
        assert!(guard.observe().is_some());
        write("agent-one");
        assert_eq!(
            guard.delegate(&args, |_| panic!("the command ran under another owner")),
            86
        );
    }
}
