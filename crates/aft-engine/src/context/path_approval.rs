use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use super::{path_error_response, AppContext, WorkerSearchTool};
use crate::access_policy::{self, AccessGrant, AccessOperation, AccessPolicy, AskRoute, GrantKind};
use crate::protocol::{Response, ERROR_PERMISSION_REQUIRED};

pub(super) struct ReadAsk<'a> {
    pub path: &'a Path,
    pub search_tool: Option<WorkerSearchTool>,
}

#[derive(PartialEq, Eq)]
enum AskTarget {
    Missing,
    File,
    Directory,
}

fn inspect_target(identity: &Path, read_path: Option<&Path>) -> io::Result<AskTarget> {
    if let Some(path) = read_path {
        // Probe the path the tool would open, not the policy identity, which
        // may already have followed a symlink or normalized away components.
        // Rejoin the last component so a trailing slash cannot force the OS
        // to follow the final symlink.
        let entry = path
            .parent()
            .zip(path.file_name())
            .map(|(parent, name)| parent.join(name));
        match std::fs::symlink_metadata(entry.as_deref().unwrap_or(path)) {
            Ok(entry) if identity == path && !entry.is_symlink() => {
                return Ok(if entry.is_dir() {
                    AskTarget::Directory
                } else {
                    AskTarget::File
                });
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(AskTarget::Missing),
            Err(_) => return Ok(AskTarget::File),
        }
    }
    // A symlink is present even if its target is missing. The approval still
    // covers the resolved directory or exact file, as for any existing path.
    match std::fs::metadata(identity) {
        Ok(metadata) if metadata.is_dir() => Ok(AskTarget::Directory),
        Ok(_) => Ok(AskTarget::File),
        Err(error) if read_path.is_some() || error.kind() == ErrorKind::NotFound => {
            Ok(AskTarget::File)
        }
        Err(error) => Err(error),
    }
}

fn worker_checkout_refusal(
    req_id: &str,
    requested: &Path,
    policy: &AccessPolicy,
) -> Option<Response> {
    // A `..` after a symlinked entry climbs from the link's target, not from
    // the checkouts folder, so the lexical checkout name below could be wrong.
    // Such a path keeps the normal outside-path handling.
    if requested
        .components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
    {
        return None;
    }
    let spelled = crate::path_identity::normalize_path(requested);
    let (own_checkout, requested_checkout) = policy.outside_worker_checkout(&spelled)?;
    let missing = crate::bounded_io::run(&requested_checkout, None, |folder| {
        // A dangling link is an existing entry, and an unreadable folder
        // is not proof of a typo. Only replace the ask on a definite miss.
        Ok(std::fs::symlink_metadata(folder)
            .is_err_and(|error| error.kind() == ErrorKind::NotFound))
    })
    .ok()?;
    missing.then(|| {
        Response::error(
            req_id,
            "path_outside_checkout",
            format!(
                "{} is not in your checkout, and its checkout folder does not exist. Your checkout is {}; use a path inside it.",
                requested.display(),
                own_checkout.display()
            ),
        )
    })
}

pub fn missing_read_response(
    req_id: &str,
    path: &Path,
    search_tool: Option<WorkerSearchTool>,
) -> Response {
    let prefix = match search_tool {
        Some(WorkerSearchTool::Grep) => "grep: search ",
        Some(WorkerSearchTool::Glob) => "glob: search ",
        Some(WorkerSearchTool::AstGrepSearch) => "ast_search: search ",
        Some(WorkerSearchTool::AftSearch) | None => "",
    };
    Response::error(
        req_id,
        "path_not_found",
        format!("{prefix}path does not exist: {}", path.display()),
    )
}

impl AppContext {
    pub fn mark_standalone_plugin_host(&self) {
        self.standalone_plugin_host
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// The route that counts for the call on this thread, see
    /// [`access_policy::CallHost`].
    pub fn ask_route(&self) -> access_policy::AskRoute {
        self.app
            .call_host()
            .effective_route(access_policy::current_ask_route())
    }

    /// Whether the call on this thread should have a route but lost it: every
    /// call in the daemon, and a plugin's in the standalone process.
    #[doc(hidden)]
    pub fn missing_ask_route(&self) -> bool {
        self.ask_route() == access_policy::AskRoute::Missing || self.missing_plugin_route()
    }

    #[doc(hidden)]
    pub fn missing_plugin_route(&self) -> bool {
        matches!(
            self.ask_route(),
            access_policy::AskRoute::Missing | access_policy::AskRoute::Lowered
        ) && (self
            .standalone_plugin_host
            .load(std::sync::atomic::Ordering::Acquire)
            || matches!(
                self.config().harness,
                Some(crate::harness::Harness::Opencode | crate::harness::Harness::Pi)
            ))
    }

    pub(crate) fn standalone_approval_scope(&self, session: &str) -> access_policy::plugin::Scope {
        access_policy::plugin::Scope::new(&self.standalone_approval_route, session)
    }

    pub(super) fn check_existing_member_grant(
        &self,
        req_id: &str,
        original: &Path,
        identity: PathBuf,
        purpose: super::ReadPathPurpose,
    ) -> Result<PathBuf, Response> {
        // Reuse a plugin's existing approval for a directory, but never ask
        // for approval to read a member the caller did not name.
        if matches!(purpose, super::ReadPathPurpose::IndexMember(_)) {
            if let AskRoute::Plugin { once, .. } = access_policy::current_ask_route() {
                if once.iter().any(|grant| {
                    grant.covers(AccessOperation::Read, &identity)
                        && (grant.kind == GrantKind::Subtree
                            || crate::bounded_io::metadata(&identity)
                                .is_ok_and(|meta| meta.is_file()))
                }) {
                    return crate::bounded_io::probe_access(req_id, &identity).map(|()| identity);
                }
            }
        }
        let root = self.config().project_root.clone().unwrap_or_default();
        Err(path_error_response(req_id, original, &root))
    }

    /// Handle a policy `Ask` decision. Legacy CLI/library calls can proceed,
    /// but a host must either supply approval for the exact grant or receive
    /// a response carrying the path, operation and grant kind to request.
    /// Routes that forbid asking still refuse before any existence check.
    pub(super) fn answer_ask(
        &self,
        req_id: &str,
        original: &Path,
        identity: &Path,
        operation: AccessOperation,
        read: Option<ReadAsk<'_>>,
        policy: &AccessPolicy,
    ) -> Result<(), Response> {
        #[cfg(any(test, all(unix, feature = "test-support")))]
        super::confinement::note_ask();
        if let Some(answer) = self.answer_without_question(req_id, original, identity, operation) {
            return answer;
        }
        let route = access_policy::current_ask_route();
        // A directory is asked for as a subtree so one answer covers what the
        // tool reads beneath it. Keep the filesystem probe on the bounded helper.
        let read_path = read.as_ref().map(|read| read.path);
        let target = if crate::bounded_io::current().is_some() {
            let read_path = read_path.map(Path::to_path_buf);
            crate::bounded_io::run(identity, None, move |path| {
                inspect_target(&path, read_path.as_deref())
            })
            .map_err(|error| {
                Response::error(
                    req_id,
                    crate::bounded_io::timeout_code(&error),
                    error.to_string(),
                )
            })?
        } else {
            inspect_target(identity, read_path).unwrap_or(AskTarget::File)
        };
        let is_dir = target == AskTarget::Directory;
        let kind = if is_dir {
            GrantKind::Subtree
        } else {
            GrantKind::File
        };
        let grant = AccessGrant {
            path: identity.to_path_buf(),
            kind,
            operation,
        };
        if let AskRoute::Consent { once, .. } | AskRoute::Elicitation { once } = &route {
            if once
                .iter()
                .any(|approved| approved.covers_kind(operation, identity, kind))
            {
                return Ok(());
            }
        }
        // While settings approval is on, the person approves the change of a
        // settings file itself, so no card asks about writing it.
        if matches!(route, AskRoute::Consent { .. })
            && operation == AccessOperation::Write
            && aft_base::settings_approval::admit(identity)
        {
            return Ok(());
        }
        if matches!(route, AskRoute::Consent { .. }) {
            let requested = self.resolve_relative_path(original);
            if let Some(refusal) = worker_checkout_refusal(req_id, &requested, policy) {
                return Err(refusal);
            }
        }
        // Prefer a checkout correction for missing paths when one is available.
        if read.is_none() || target == AskTarget::Missing {
            if let Some(suggestion) = self.checkout_path_suggestion(req_id, original, operation) {
                return Err(Response::error(
                    req_id,
                    "path_not_found_did_you_mean",
                    format!(
                        "path not found: {}; did you mean {}?",
                        original.display(),
                        crate::path_identity::normalize_path(&suggestion).display()
                    ),
                ));
            }
        }
        if let Some(read) = read.filter(|_| target == AskTarget::Missing) {
            // Refuse here instead of admitting the read: a file could appear
            // after the probe but before the tool reaches its own stat or open.
            return Err(missing_read_response(req_id, read.path, read.search_tool));
        }

        self.question_response(req_id, original, grant)
    }

    /// The answer on a route that puts no question to anyone, or `None` when
    /// the host has to be asked.
    pub(super) fn answer_without_question(
        &self,
        req_id: &str,
        original: &Path,
        identity: &Path,
        operation: AccessOperation,
    ) -> Option<Result<(), Response>> {
        let route = self.ask_route();
        // Codemode programs and fork calls cannot put a question to anyone.
        if let Some(refusal) =
            access_policy::unasked_refusal(&route, req_id, original, identity, operation)
        {
            return Some(Err(refusal));
        }
        match &route {
            AskRoute::Lowered => Some(Ok(())),
            AskRoute::Missing => Some(Err(super::path_access::route_missing_response(
                self, req_id,
            ))),
            AskRoute::Deny => {
                let root = self.config().project_root.clone().unwrap_or_default();
                Some(Err(path_error_response(req_id, original, &root)))
            }
            _ => None,
        }
    }

    /// The response that makes the host ask for `grant`, unless the host has
    /// already approved it for this call.
    pub(super) fn question_response(
        &self,
        req_id: &str,
        original: &Path,
        grant: AccessGrant,
    ) -> Result<(), Response> {
        let AccessGrant {
            path: identity,
            kind,
            operation,
        } = &grant;
        let (operation, kind) = (*operation, *kind);
        if let AskRoute::Plugin { scope, once } = access_policy::current_ask_route() {
            // A file approval must not become a tree approval if the target
            // changed into a directory while the host prompt was open.
            if once
                .iter()
                .any(|approved| approved.covers_kind(operation, identity, kind))
            {
                return Ok(());
            }
            let id = access_policy::plugin::issue(&scope, &grant);
            // OpenCode's `*` includes every descendant. Use the same folder
            // eligibility as consent cards so saving a file approval cannot
            // silently approve home, a volume root, or a system tree.
            let saved_scope = access_policy::directory_scope(&grant);
            let pattern = match saved_scope.kind {
                GrantKind::File => saved_scope.path,
                GrantKind::Subtree => saved_scope.path.join("*"),
            };
            // `/proc/<pid>` belongs to another process once this one ends, so
            // the host gets nothing to save for it.
            let always = (!aft_base::path_resolution::resolved_differs_per_process(identity))
                .then_some(&pattern);
            let mut ask = serde_json::json!({
                "kind": "external_directory", "patterns": [pattern],
                "always": always.into_iter().collect::<Vec<_>>(),
                "grant_id": id, "path": identity, "operation": operation,
                "parentDir": if kind == GrantKind::Subtree { identity } else { identity.parent().unwrap_or(identity) },
            });
            // Expiry and route replacement invalidate the old approval, not
            // the request. The host can ask again for the new route's token.
            if let Some(reason) = scope.retry_refusal_reason(&grant, !once.is_empty()) {
                scope.log_retry_refusal(operation, identity, reason);
                if matches!(reason, "approval_expired" | "approval_route_replaced") {
                    ask["reason"] = serde_json::json!(reason);
                }
            }
            return Err(Response::error_with_data(
                req_id,
                ERROR_PERMISSION_REQUIRED,
                format!(
                    "path '{}' needs outside-access permission",
                    original.display()
                ),
                serde_json::json!({"asks": [ask]}),
            ));
        }
        let path = original.display();
        let message = if super::path_access::current_call_is_worker(self) {
            format!("path '{path}' is outside this worker's worktree and needs permission")
        } else {
            format!("path '{path}' needs outside-access permission")
        };
        let mut data = serde_json::json!({"ask": grant});
        if matches!(
            access_policy::current_ask_route(),
            AskRoute::Elicitation { .. }
        ) {
            data["ask_as_written"] = serde_json::json!(original);
        }
        Err(Response::error_with_data(
            req_id,
            access_policy::ACCESS_ASK_REQUIRED,
            message,
            data,
        ))
    }
}

#[cfg(test)]
mod access_policy_tests {
    use super::*;

    #[test]
    fn missing_worker_checkout_checks_the_entry_not_the_requested_file() {
        let temp = tempfile::tempdir().unwrap();
        let home = crate::path_identity::canonicalize_normalized(temp.path());
        let base = home.join(".local/share/cortexkit/alfonso/worktrees/repo/hash");
        let own = base.join("own");
        let sibling = base.join("sibling");
        std::fs::create_dir_all(&own).unwrap();
        let mut policy = AccessPolicy::from_config(
            &crate::config::Config::default(),
            &home.join("storage"),
            vec![own],
            &home,
        );
        policy.install_scope_grants(Vec::new(), crate::db::access_grants::ScopeRole::Worker);

        let missing_file = sibling.join("src/file.rs");
        let refusal = worker_checkout_refusal("test", &missing_file, &policy).unwrap();
        assert_eq!(refusal.data["code"], "path_outside_checkout");
        std::fs::create_dir(&sibling).unwrap();
        assert!(worker_checkout_refusal("test", &missing_file, &policy).is_none());

        #[cfg(unix)]
        {
            std::fs::remove_dir(&sibling).unwrap();
            std::os::unix::fs::symlink(base.join("gone"), &sibling).unwrap();
            assert!(worker_checkout_refusal("test", &missing_file, &policy).is_none());
        }
    }

    #[cfg(unix)]
    #[test]
    fn missing_worker_checkout_does_not_refuse_a_symlinked_sibling() {
        let temp = tempfile::tempdir().unwrap();
        let home = crate::path_identity::canonicalize_normalized(temp.path());
        let worktrees = home.join(".local/share/cortexkit/alfonso/worktrees");
        let group = worktrees.join("repo/hash");
        let own = group.join("own");
        let sibling = group.join("sibling");
        let shared = worktrees.join("shared");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir(&shared).unwrap();
        std::os::unix::fs::symlink(&shared, &sibling).unwrap();

        let mut policy = AccessPolicy::from_config(
            &crate::config::Config::default(),
            &home.join("storage"),
            vec![own],
            &home,
        );
        policy.install_scope_grants(Vec::new(), crate::db::access_grants::ScopeRole::Worker);

        let missing_file = sibling.join("src/new.rs");
        assert!(worker_checkout_refusal("test", &missing_file, &policy).is_none());

        // `sibling/..` is the link target's parent, not the checkouts group.
        let through_link = sibling.join("../typo/file.rs");
        assert!(worker_checkout_refusal("test", &through_link, &policy).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn missing_worker_checkout_is_refused_through_a_symlinked_data_folder() {
        let temp = tempfile::tempdir().unwrap();
        let home = crate::path_identity::canonicalize_normalized(temp.path());
        let data = home.join(".local/share/cortexkit");
        let relocated_data = home.join("relocated-data");
        let grouping = "alfonso/worktrees/repo/hash";
        let real_base = relocated_data.join(grouping);
        let own = real_base.join("own");
        std::fs::create_dir_all(&own).unwrap();
        std::fs::create_dir_all(data.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&relocated_data, &data).unwrap();

        let alias_base = data.join(grouping);
        let typo = alias_base.join("typo/src/file.rs");
        for root in [&own, &alias_base.join("own")] {
            let mut policy = AccessPolicy::from_config(
                &crate::config::Config::default(),
                &home.join("storage"),
                vec![root.clone()],
                &home,
            );
            policy.install_scope_grants(Vec::new(), crate::db::access_grants::ScopeRole::Worker);

            let refusal = worker_checkout_refusal("test", &typo, &policy).unwrap();
            assert_eq!(refusal.data["code"], "path_outside_checkout");
            assert_eq!(refusal.data["message"], format!(
                "{} is not in your checkout, and its checkout folder does not exist. Your checkout is {}; use a path inside it.",
                typo.display(), root.display()
            ));
            let missing_in_own = alias_base.join("own/src/file.rs");
            assert!(policy.outside_worker_checkout(&missing_in_own).is_none());
        }
    }
}
