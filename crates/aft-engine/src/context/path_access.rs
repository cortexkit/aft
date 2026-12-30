use std::borrow::Cow;
use std::path::{Path, PathBuf};

use crate::access_policy::{
    self, AccessDecision, AccessDenial, AccessOperation, AccessPolicy, GrantKind, OutsideRoots,
};
use crate::config::SandboxMode;
use crate::policy_path::{
    canonicalize_with_link_budget, is_link_loop, resolve_read_path, try_policy_path,
    ReadPathResolution,
};
use crate::protocol::Response;
use aft_base::cortexkit_data::AgentWorkspace;

use super::confinement::read_deny::home_folder;
use super::{
    reject_escaping_symlink, revoke_policy::StoredPolicy, AppContext, PathRestrictionContext,
    ReadPathPurpose,
};
use aft_base::task_temp_reads::{admit_saved_output, is_admitted_saved_output, GeneralTempScope};
use aft_shell::saved_outputs::{self, Saved};

/// A saved tool output that the calling session may read. While this lives,
/// the read policy lets the call open exactly this file.
#[must_use]
pub struct OpenSavedOutput {
    path: PathBuf,
    _opens: GeneralTempScope,
}

impl OpenSavedOutput {
    /// The file with every link resolved. Open this path, not the caller's.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The answer when the runner removed the file in the meantime.
    pub fn gone(req_id: &str) -> Response {
        Response::error(req_id, "not_found", saved_outputs::GONE)
    }
}

impl AppContext {
    /// Validate a read path. Saved tool results, registered bash output and a task's
    /// recorded scratch directory may live outside the project root; their owning
    /// session may read them without an additional permission request. Mutating
    /// tools use [`Self::validate_path`] or [`Self::validate_write_location`]
    /// and never receive this exception.
    pub fn validate_read_path(
        &self,
        req_id: &str,
        session_id: &str,
        path: &Path,
    ) -> Result<PathBuf, Response> {
        self.validate_read_path_with_approval(req_id, session_id, path, ReadPathPurpose::File, true)
    }

    pub(super) fn validate_read_path_with_approval(
        &self,
        req_id: &str,
        session_id: &str,
        path: &Path,
        purpose: ReadPathPurpose,
        allow_approval: bool,
    ) -> Result<PathBuf, Response> {
        let rooted = self.resolve_relative_path(path);
        if !self.on_unapproved_share(req_id, &rooted) {
            self.output_files
                .restore_for_policy(self, session_id, &rooted);
        }
        let result = self.validate_path_with_artifact_session(
            req_id,
            path,
            Some(session_id),
            purpose,
            allow_approval,
        );
        if crate::context::confinement::for_request(req_id) {
            // Canonical targets and symlink destinations are private outside the
            // fence. Always report the caller's spelling, including on failure.
            result.map_err(|_| crate::context::confinement::refusal(req_id, path))
        } else {
            result
        }
    }

    /// Open `path`, which a call names, if a runner saved the whole text of a
    /// cut tool result there for the calling session. `None` for every other
    /// path: the usual rules decide then, and they close the folder of saved
    /// outputs to every tool. Only a tool that reads one named file asks this.
    ///
    /// The person's `sandbox.read_deny` still counts, because the reading tool
    /// checks the path with [`Self::validate_read_path`] as well.
    pub fn open_saved_output(
        &self,
        req_id: &str,
        path: &Path,
    ) -> Option<Result<OpenSavedOutput, Response>> {
        let route = saved_outputs::current()?;
        refuse_by_name(self, req_id, path).ok()?;
        let path = self.resolve_relative_path(path);
        // Looking up a path on another computer would already sign in there.
        if aft_base::confined_read::names_other_network_share(
            &path.to_string_lossy(),
            &home_folder(),
        ) {
            return None;
        }
        let found = crate::bounded_io::run(&path, None, move |path| {
            let found = route.look_up(&path);
            let gone = matches!(&found, Saved::Own(file) if !file.is_file());
            Ok((found, gone))
        });
        match found.ok()? {
            (Saved::Own(_), true) => Some(Err(OpenSavedOutput::gone(req_id))),
            (Saved::Own(path), false) => Some(Ok(OpenSavedOutput {
                _opens: admit_saved_output(path.clone()),
                path,
            })),
            (Saved::OtherSession, _) => Some(Err(Response::error(
                req_id,
                "artifact_refused",
                saved_outputs::OTHER_SESSION,
            ))),
            (Saved::No, _) => None,
        }
    }

    /// Whether `identity` is a tool result that AFT or a runner saved for
    /// `session` and that this call may read.
    pub(super) fn owns_saved_result(&self, session: &str, identity: &Path) -> bool {
        self.output_files.owner_for_policy(identity).as_deref() == Some(session)
            || is_admitted_saved_output(identity)
    }

    /// Keep the paths under `sandbox.read_deny` out of everything the call on
    /// this thread finds by itself, such as the files of a folder walk or of
    /// an index, until the guard is dropped. A path the call names is checked
    /// by [`Self::validate_read_path`].
    #[doc(hidden)]
    #[must_use]
    pub fn read_deny_guard(&self) -> Option<super::confinement::ReadDenyGuard> {
        let config = self.config();
        if config.sandbox.read_deny.is_empty() {
            return None;
        }
        super::confinement::read_deny_guard(&config.sandbox.read_deny, &home_folder())
    }

    /// Let the call on this thread treat its project as ordinary project code
    /// when that is, or lies in, the working folder of an agent without a
    /// project folder. Only the entry points of a call use this: a call can
    /// also search another project's context, and that one must not open its
    /// folder to the caller.
    #[doc(hidden)]
    #[must_use]
    pub fn own_workspace_guard(&self) -> Option<super::confinement::OwnWorkspaceGuard> {
        let config = self.config();
        let own = config.project_root.as_deref().and_then(|root| {
            AgentWorkspace::of_project(
                root,
                || self.resolved_path_restriction_root(root),
                &home_folder(),
            )
        });
        super::confinement::own_workspace_guard(own)
    }

    /// `sandbox.read_deny` as published at the time of asking, not as a
    /// request on the asking thread started with.
    #[doc(hidden)]
    pub fn read_deny_source(&self) -> super::confinement::read_deny::Source {
        let config = std::sync::Arc::clone(&self.config);
        std::sync::Arc::new(move || {
            let config = config
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (config.sandbox.read_deny.clone(), home_folder())
        })
    }

    /// Apply the regular read policy to a discovered outline leaf, reusing its
    /// resolved path for ownership lookups. The caller must probe ordinary
    /// leaves by opening them with the bounded, checked content reader.
    #[doc(hidden)]
    pub fn validate_discovered_outline_path(
        &self,
        req_id: &str,
        session_id: &str,
        path: &Path,
    ) -> Result<PathBuf, Response> {
        self.validate_read_path_with_approval(
            req_id,
            session_id,
            path,
            ReadPathPurpose::OutlineFile,
            true,
        )
    }

    pub(super) fn validate_unrestricted_outline_path(
        &self,
        req_id: &str,
        original: &Path,
        rooted: PathBuf,
        session: &str,
    ) -> Result<PathBuf, Response> {
        let resolution = checked_read_path(req_id, original, &rooted)?;
        if resolution.canonical
            && self
                .bash_background
                .is_session_owned_scratch_at_resolved_path(session, &resolution.target)
        {
            // Revalidate scratch from the caller's spelling. The regular read
            // path returns a canonical path so readers can verify that the
            // opened file stays inside scratch, even when the caller uses an alias.
            return self.validate_path_with_artifact_session(
                req_id,
                original,
                Some(session),
                ReadPathPurpose::File,
                true,
            );
        }
        self.check_path_access(
            req_id,
            original,
            &rooted,
            Some(session),
            ReadPathPurpose::OutlineFile,
            false,
            true,
            Some(resolution),
        )?;
        Ok(rooted)
    }

    pub(super) fn owns_checked_read_artifact(
        &self,
        session: &str,
        identity: &Path,
        canonical_read: Option<&Path>,
        purpose: ReadPathPurpose,
    ) -> bool {
        let registry = &self.bash_background;
        (if matches!(purpose, ReadPathPurpose::OutlineFile) {
            canonical_read.is_some_and(|resolved| {
                (registry.is_session_owned_artifact_at_resolved_path(session, resolved)
                    || registry.is_session_owned_scratch_at_resolved_path(session, resolved))
                    && still_resolves_to(identity, resolved)
            })
        } else {
            registry.is_session_owned_artifact_path(session, identity)
                || registry.is_session_owned_scratch_path(session, identity)
        }) || registry.is_readable_task_path(session, identity)
    }
}

// Recheck positive ownership matches. A replacement link must not inherit
// permission to read the artifact or scratch entry that used to be there.
fn still_resolves_to(path: &Path, resolved: &Path) -> bool {
    std::fs::canonicalize(path).is_ok_and(|current| current == resolved)
}

const PROJECT_CONTROL_CODE: &str = "access_project_control";

fn shell_policy_path(path: &Path) -> Cow<'_, Path> {
    // Keep the scanner's spelling for permission messages, but compare with
    // saved grants and denied paths in their Windows policy spelling.
    #[cfg(windows)]
    return Cow::Owned(crate::windows_path::normalize_windows_path(path));
    #[cfg(not(windows))]
    Cow::Borrowed(path)
}

/// Refuse a path that names its file in a way that can't be compared with
/// the protected files, such as by its number.
fn refuse_unknown_place(req_id: &str, path: &Path) -> Result<(), Response> {
    if aft_base::path_aliases::unknown_place(path) {
        return Err(denied_path(req_id, path));
    }
    Ok(())
}

pub(super) fn denied_path(req_id: &str, path: &Path) -> Response {
    Response::error(
        req_id,
        "path_access_denied",
        format!("path '{}' is denied by the access policy", path.display()),
    )
}

/// Refuse what a path's text alone tells is not a file AFT may open, before
/// anything on disk or on the network is touched.
pub(super) fn refuse_by_name(
    ctx: &super::AppContext,
    req_id: &str,
    path: &Path,
) -> Result<(), Response> {
    super::reject_github_address(req_id, path)?;
    if aft_base::network_share::network_share_of(path).is_some_and(|share| share.is_unclear()) {
        return Err(denied_path(req_id, path));
    }
    if unknown_windows_place(ctx, path) {
        return refuse_unknown_place(req_id, path);
    }
    Ok(())
}

/// Whether a file tool's path reaches this computer through a share of its own
/// (`\\localhost\C$`) or through a device (`\\?\GLOBALROOT`). It can name a
/// protected file in a way no comparison recognises. A project opened under
/// such a name stays usable.
fn unknown_windows_place(ctx: &super::AppContext, path: &Path) -> bool {
    if !cfg!(windows) || !aft_base::path_aliases::unknown_place(path) {
        return false;
    }
    let path = crate::path_identity::normalize_path(path);
    !ctx.config().project_root.as_ref().is_some_and(|root| {
        crate::policy_path::permission_reaches(&path, &crate::path_identity::normalize_path(root))
    })
}

fn shell_escape_floor_refusal(
    req_id: &str,
    policy: &AccessPolicy,
    operation: AccessOperation,
    identity: &Path,
    path: &Path,
) -> Response {
    Response::error(
        req_id,
        "path_access_denied",
        policy.floor_denial_message(operation, identity, path, false),
    )
}

/// What the approval card of a sandbox escape stands for beside the command it
/// shows.
#[derive(Debug, Default)]
pub struct EscapeCardCover {
    /// The known targets outside the project.
    pub outside: Vec<access_policy::AccessGrant>,
    /// AFT couldn't read a part of the command, so there can be other targets.
    pub unread: bool,
    /// The scanner's own scan couldn't read every part of the command's text.
    /// Reported on Approvals' card only, and never beside a program offer;
    /// never changes what the card asks or covers.
    pub partly_read: bool,
}

impl super::AppContext {
    /// A preview for plugin prechecks, not a grant or an authorization to run
    /// the tool. The tool still resolves and checks the path at dispatch.
    pub fn saved_outside_grant_covers(
        &self,
        req_id: &str,
        path: &Path,
        operation: AccessOperation,
        kind: GrantKind,
    ) -> bool {
        if !path.is_absolute()
            || (super::confinement::for_request(req_id) && self.request_force_restrict(req_id))
        {
            return false;
        }
        if self.on_unapproved_share(req_id, path) {
            return false;
        }
        let Ok(resolved) =
            checked_access_paths(req_id, path, path, false, AccessOperation::Read, None)
        else {
            return false;
        };
        let kind = if kind == GrantKind::File {
            let Ok(is_directory) = crate::bounded_io::run(&resolved.identity, None, |path| {
                match std::fs::metadata(path) {
                    Ok(metadata) => Ok(metadata.is_dir()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                    Err(error) => Err(error),
                }
            }) else {
                return false;
            };
            if is_directory {
                GrantKind::Subtree
            } else {
                GrantKind::File
            }
        } else {
            kind
        };
        let Ok(policy) = self.shared_access_policy(req_id) else {
            return false;
        };
        if check_read_link_floor(self, req_id, path, &resolved.links, &policy).is_err()
            || !policy.saved_grant_covers(operation, kind, &resolved.identity)
        {
            return false;
        }
        // A write may act on the final entry itself (delete or rename), not
        // just on the referent. Require coverage for both possible identities.
        if operation == AccessOperation::Write {
            let Ok(entry) = checked_identity(req_id, path, path, true) else {
                return false;
            };
            if entry != resolved.identity && !policy.saved_grant_covers(operation, kind, &entry) {
                return false;
            }
        }
        true
    }

    /// Apply the file-access setting to named targets of a shell scan.
    /// The scanner's command asks and the sandbox's own rules still apply.
    /// `local_shell` is false for `runon` calls and principals that need the
    /// strict sandbox: they keep their asks under `allow`, but `refuse` still
    /// refuses every outside target no saved grant covers. An untrusted call
    /// (one whose route forces restriction) keeps its asks for the host under
    /// `ask` and `allow`, and is refused the same way under `refuse`.
    pub fn filter_bash_outside_asks(
        &self,
        req_id: &str,
        asks: &mut Vec<crate::bash_permissions::PermissionAsk>,
        local_shell: bool,
    ) -> Result<(), Response> {
        use crate::access_policy::AskRoute;
        use crate::bash_permissions::{PermissionAsk, PermissionKind::ExternalDirectory};

        let has_external_targets = asks
            .iter()
            .any(|ask| ask.kind == ExternalDirectory && !ask.targets.is_empty());
        if !has_external_targets && !asks.iter().any(PermissionAsk::has_refusal_only_targets) {
            return Ok(());
        }
        let config = self.config();
        let Some(root) = &config.project_root else {
            return Ok(());
        };
        let rule = OutsideRoots::from_config(&config);
        if self.request_force_restrict(req_id) && rule != OutsideRoots::Deny {
            return Ok(());
        }
        if rule == OutsideRoots::Ask || (!local_shell && rule != OutsideRoots::Deny) {
            return Ok(());
        }
        if rule != OutsideRoots::Deny && !has_external_targets {
            return Ok(());
        }
        if rule == OutsideRoots::Allow
            && matches!(
                self.ask_route(),
                AskRoute::Missing
                    | AskRoute::Plugin { .. }
                    | AskRoute::Unavailable
                    | AskRoute::Fork { .. }
                    | AskRoute::Deny
            )
        {
            // Plugin hosts must still see the external paths to apply their own
            // rules, and nobody answers for a call that lost its route.
            return Ok(());
        }
        let policy = self.access_policy(req_id)?;
        if rule == OutsideRoots::Allow && policy.scope_grants_denial.is_some() {
            return Ok(());
        }
        if rule == OutsideRoots::Deny {
            for target in asks
                .iter()
                .filter(|ask| ask.kind == ExternalDirectory || ask.has_refusal_only_targets())
                .flat_map(|ask| &ask.targets)
            {
                if policy.decide_capability(
                    target.operation,
                    target.kind,
                    &shell_policy_path(&target.path),
                ) != AccessDecision::Allow
                {
                    return Err(super::path_error_response(req_id, &target.path, root));
                }
            }
            asks.retain(|ask| ask.kind != ExternalDirectory || ask.targets.is_empty());
        } else {
            // Only outside targets the policy allows are dropped. Every
            // other ask stays, including the unreadable copy-budget ask: the
            // links past the budget were never compared with the floors
            // (credentials, `sandbox.read_deny`, AFT's data folder), which
            // refuse even under `allow`, and the built-in floors always exist.
            asks.retain_mut(|ask| {
                if ask.kind != ExternalDirectory || ask.targets.is_empty() {
                    return true;
                }
                ask.targets.retain(|target| {
                    policy.decide_command_target(target.operation, &shell_policy_path(&target.path))
                        != AccessDecision::Allow
                });
                !ask.targets.is_empty()
            });
        }
        Ok(())
    }

    /// Remove the questions that the approval card of a sandbox escape stands
    /// for: those about folders outside the project, and those about a command
    /// that AFT can't read. The card shows the exact command and says that it
    /// gets full access, so a session with nobody to answer a separate
    /// question needs only that one approval.
    ///
    /// Nothing is removed on a route that cannot show the card. Folder
    /// questions stay when `outside_project` is not `ask`, and questions about
    /// the command itself stay when the person set `bash_permissions`. An ask
    /// also stays, and refuses the call, if a known target is denied by the
    /// access policy, or is one of the login files that the sandbox protects
    /// or a folder holding one. For a command, the access policy itself covers
    /// only some of those files.
    ///
    /// `other` holds the scan's targets for which it asks nothing, such as
    /// where the links in a zipped folder lead. A login file among them keeps
    /// the questions too, and refuses the call when there are none. The ones
    /// outside the project join the returned targets, so that a link added
    /// while the card waits is new.
    ///
    /// `written` holds the paths found anywhere in the text. When AFT can't
    /// read the command, it can't tell what the command does with a login file
    /// written there, so such a file refuses the call.
    pub fn take_outside_asks_for_escape_card(
        &self,
        req_id: &str,
        asks: &mut Vec<crate::bash_permissions::PermissionAsk>,
        other: &crate::bash_permissions::scan::EscapeTargets,
        written: &[access_policy::AccessGrant],
    ) -> Result<EscapeCardCover, Response> {
        use crate::access_policy::AskRoute;
        use crate::bash_permissions::PermissionAsk;
        use crate::bash_permissions::PermissionKind::{Bash, ExternalDirectory};
        use aft_db::login_files::CredentialList;

        let nothing = EscapeCardCover::default;
        if !matches!(access_policy::current_ask_route(), AskRoute::Consent { .. }) {
            return Ok(nothing());
        }
        let covers_folders = self.request_outside_roots(req_id) == OutsideRoots::Ask;
        let covers_commands = !self.config().bash_permissions;
        // The plain question about a command that AFT read names a pattern
        // that could be allowed always; the others tell that it couldn't.
        let unread = |ask: &PermissionAsk| {
            covers_commands
                && ask.kind == Bash
                && (ask.unreadable || ask.reason.is_some() || ask.always.is_empty())
        };
        let any_unread = asks.iter().any(unread);
        if !covers_folders && !any_unread {
            return Ok(nothing());
        }
        let policy = self.access_policy(req_id)?;
        let outside = |target: &&access_policy::AccessGrant| {
            let path = shell_policy_path(&target.path);
            !policy.roots.iter().any(|root| path.starts_with(root))
                && !aft_base::system_temp::is_system_temp_path(&path)
        };
        let elsewhere: Vec<_> = other
            .omitted
            .iter()
            .filter(|_| covers_folders)
            .filter(outside)
            .collect();
        let questions = asks.iter().any(|ask| ask.kind == ExternalDirectory);
        if !questions && !any_unread && elsewhere.is_empty() {
            return Ok(nothing());
        }
        let home = home_folder();
        let logins = match CredentialList::load(&home, &policy.roots) {
            Ok(logins) => logins,
            Err(error) => {
                log::warn!("permission questions stay beside the escape card: {error}");
                return Ok(nothing());
            }
        };
        if let Some(login) = written
            .iter()
            .filter(|_| any_unread)
            .find(|target| logins.holds(&shell_policy_path(&target.path)))
        {
            return Err(denied_path(req_id, &login.path));
        }
        let login = elsewhere
            .iter()
            .find(|target| logins.touches(&shell_policy_path(&target.path)));
        if let Some(login) = login.filter(|_| !questions) {
            return Err(denied_path(req_id, &login.path));
        }
        if login.is_some() || !(questions || any_unread) {
            return Ok(nothing());
        }
        let mut cover = nothing();
        asks.retain(|ask| {
            let folder = covers_folders
                && ask.kind == ExternalDirectory
                && !ask.unreadable
                && ask.reason.is_none()
                && !ask.targets.is_empty();
            let covered = (folder || unread(ask))
                && ask.targets.iter().all(|target| {
                    let path = shell_policy_path(&target.path);
                    matches!(
                        policy.decide_capability(target.operation, target.kind, &path),
                        AccessDecision::Allow | AccessDecision::Ask
                    ) && !logins.touches(&path)
                });
            if covered {
                cover.outside.extend(ask.targets.iter().cloned());
                cover.unread |= !folder;
            }
            !covered
        });
        if covers_folders && (cover.unread || !cover.outside.is_empty()) {
            cover.outside.extend(elsewhere.into_iter().cloned());
            cover
                .outside
                .extend(other.listed.iter().filter(outside).cloned());
        }
        Ok(cover)
    }

    /// Escape approval is not file access approval. Refuse known policy denials
    /// even when the ordinary shell permission scan omits a project or temp path.
    pub fn check_shell_escape_targets(
        &self,
        req_id: &str,
        asks: &[crate::bash_permissions::PermissionAsk],
        omitted: &[access_policy::AccessGrant],
    ) -> Result<(), Response> {
        let policy = self.access_policy(req_id)?;
        let named = asks
            .iter()
            .filter(|ask| !ask.has_refusal_only_targets())
            .flat_map(|ask| &ask.targets)
            .map(|target| (target, false));
        for (target, captured) in named.chain(omitted.iter().map(|target| (target, true))) {
            let path = target.path.as_path();
            let (operation, kind) = (target.operation, target.kind);
            refuse_unknown_place(req_id, path)?;
            let identity = shell_policy_path(path);
            match policy.decide_capability(operation, kind, &identity) {
                // The ordinary outside-ask filter handles configured outside
                // refusal, without taking away project or temp exemptions.
                AccessDecision::Allow
                | AccessDecision::Ask
                | AccessDecision::Deny(AccessDenial::OutsideRoots) => {}
                AccessDecision::Deny(AccessDenial::Floor) => {
                    return Err(shell_escape_floor_refusal(
                        req_id, &policy, operation, &identity, path,
                    ));
                }
                AccessDecision::Deny(reason) => {
                    return Err(Response::error(
                        req_id,
                        refusal_reason(&reason),
                        format!("path '{}' is denied by the access policy", path.display()),
                    ));
                }
            }
            // Only policies that protect project controls have this extra
            // restriction. Keep ordinary working-directory
            // checks out of the recursive write check.
            if captured && operation == AccessOperation::Write && kind == GrantKind::Subtree {
                match policy.decide_command_tree_write(path, &identity) {
                    AccessDecision::Deny(AccessDenial::ProjectControl) => {
                        return Err(project_control_refusal(self, req_id, path));
                    }
                    AccessDecision::Deny(AccessDenial::ProjectControlTooLarge(folder)) => {
                        return Err(control_too_large(req_id, path, &folder));
                    }
                    AccessDecision::Deny(reason @ AccessDenial::ProjectControlUnverified(..)) => {
                        return Err(Response::error(
                            req_id,
                            refusal_reason(&reason),
                            format!("path '{}' is denied by the access policy", path.display()),
                        ));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Generic arguments only check protected paths. They are not file-access
    /// requests and do not participate in the outside-project policy.
    pub fn check_shell_escape_argument_targets(
        &self,
        req_id: &str,
        targets: &[access_policy::AccessGrant],
    ) -> Result<(), Response> {
        if targets.is_empty() {
            return Ok(());
        }
        let policy = self.access_policy(req_id)?;
        for target in targets {
            let path = target.path.as_path();
            refuse_unknown_place(req_id, path)?;
            let identity = shell_policy_path(path);
            if policy
                .capability_floor(target.operation, target.kind, &identity)
                .is_some()
            {
                return Err(shell_escape_floor_refusal(
                    req_id,
                    &policy,
                    target.operation,
                    &identity,
                    path,
                ));
            }
        }
        Ok(())
    }

    /// Refuse a relative path in an escaping command that names a protected
    /// place from some folder. For paths whose folder can't be known; the
    /// others are resolved and go to `check_shell_escape_argument_targets`.
    pub fn check_shell_escape_unplaced_paths(
        &self,
        req_id: &str,
        written: &std::collections::BTreeSet<String>,
    ) -> Result<(), Response> {
        if written.is_empty() {
            return Ok(());
        }
        let policy = self.access_policy(req_id)?;
        let home = home_folder();
        let mut spelled: Vec<PathBuf> =
            aft_db::login_files::closed_to_escapes(&home, |key| std::env::var_os(key)).collect();
        spelled.extend(
            self.config()
                .sandbox
                .read_deny
                .iter()
                .map(|path| aft_base::read_deny::expand_home(path, &home)),
        );
        for text in written {
            if let Some(place) = policy.place_named_by_tail(&spelled, Path::new(text)) {
                return Err(shell_escape_floor_refusal(
                    req_id,
                    &policy,
                    AccessOperation::Read,
                    &place,
                    &place,
                ));
            }
        }
        Ok(())
    }

    pub(super) fn build_access_policy(
        &self,
        req_id: &str,
    ) -> Result<crate::access_policy::AccessPolicy, crate::protocol::Response> {
        self.build_access_policy_snapshot(req_id, None)
            .map(|(policy, _)| policy)
    }

    pub(super) fn build_access_policy_snapshot(
        &self,
        req_id: &str,
        requested: Option<&access_policy::AccessGrant>,
    ) -> Result<(AccessPolicy, bool), Response> {
        #[cfg(feature = "test-support")]
        super::policy_load_probe::policy(req_id);
        let config = self.config();
        let standalone = matches!(
            crate::access_policy::current_ask_route(),
            crate::access_policy::AskRoute::Plugin { .. }
        );
        let roots = config
            .project_root
            .as_ref()
            .map(|root| vec![self.resolved_path_restriction_root(root)])
            .unwrap_or_default();
        let force_restrict = self.request_force_restrict(req_id);
        // The main checkout and temp scratch exemptions apply under Ask or
        // Allow, but not when outside paths are refused.
        let outside_exemptions =
            OutsideRoots::for_request(&config, force_restrict) != OutsideRoots::Deny;
        let mut main_roots = Vec::new();
        if standalone && outside_exemptions {
            // Frozen when the cache role was set, after the linkage between
            // this worktree and its main checkout was verified. It is never
            // resolved again here, so a later symlink or junction swap of the
            // main checkout's path cannot move it.
            if let Some(main) = self.linked_main_root.lock().clone() {
                if !roots
                    .iter()
                    .any(|root| crate::path_identity::normalize_path(root) == main)
                {
                    main_roots.push(main);
                }
            }
        }
        let home = home_folder();
        let storage = self.storage_dir();
        let StoredPolicy {
            mut grants,
            handed_over,
            mode,
            role,
            person_could_cover,
        } = self.stored_policy_for_revoke_gate(req_id, requested)?;
        let elicitation = matches!(
            crate::access_policy::current_ask_route(),
            crate::access_policy::AskRoute::Elicitation { .. }
        );
        // A known plugin host whose thread lost its route keeps the temp
        // guards too. Without them an in-root path under a system temp
        // directory would skip the database, hard-link and foreign-scratch
        // refusals that the admitted route applies.
        let guarded = standalone || self.missing_plugin_route();
        let temp_override = crate::access_policy::temp::roots_override();
        let attested_worker = access_policy::called_by_attested_worker();
        let project_control_mode = project_control_mode(
            self,
            force_restrict,
            attested_worker || role == crate::db::access_grants::ScopeRole::Worker,
        );
        let route = self.ask_route();
        let route_missing = route == access_policy::AskRoute::Missing;
        let scope_grants_denial = crate::access_policy::scope_grants_denial();
        let head_session = access_policy::linked_worktree::head_session();
        let in_head_scope = head_session.is_some();
        let allow_head_reads = in_head_scope
            && matches!(
                route,
                access_policy::AskRoute::Consent { .. } | access_policy::AskRoute::Unavailable
            )
            && !force_restrict
            && config.file_access.outside_project == aft_base::config::OutsideProject::AskToChange;
        // Published per session for first-party heads with a project only.
        let project_folders = head_session
            .filter(|_| outside_exemptions)
            .map(|session| self.approved_project_folder_identities(&session))
            .unwrap_or_default();
        let linked_worktrees = if outside_exemptions && in_head_scope {
            roots
                .first()
                .map(|root| self.linked_worktree_projects.for_root(root, &home))
        } else {
            None
        };
        // Full access opens the temporary folder already, without the guards
        // that come with this allowance.
        let head_temp = in_head_scope
            && mode != access_policy::ApprovalMode::FullAccess
            && OutsideRoots::for_request(&config, force_restrict) == OutsideRoots::Ask;
        let outside_route = access_policy::capture_outside_route_policy();
        let build = move || {
            let _grants = crate::access_policy::scope_grants_guard(scope_grants_denial);
            let mut policy =
                AccessPolicy::from_config_for_route(&config, &storage, roots, &home, outside_route);
            policy.standalone_main_roots = main_roots;
            policy.set_linked_worktrees(linked_worktrees);
            policy.set_project_folders(access_policy::project_folders::readable(
                &project_folders,
                &home,
            ));
            if guarded {
                policy.standalone_temp_guard_roots =
                    crate::access_policy::temp::guard_roots(temp_override.as_deref());
                policy.standalone_managed_temp_roots = crate::access_policy::temp::managed_roots();
            }
            grants.extend(handed_over.resolve());
            policy.install_scope_grants(grants, role);
            if attested_worker {
                policy.limit_to_worker();
            }
            if allow_head_reads {
                policy.allow_head_file_reads();
            }
            policy.set_project_control_mode(project_control_mode);
            policy.mode = mode;
            if route_missing {
                // Nobody knows who is calling, so what the person allowed
                // main agents doesn't count.
                if policy.mode == access_policy::ApprovalMode::FullAccess {
                    policy.mode = access_policy::ApprovalMode::Ask;
                }
                if policy.outside == AccessDecision::Allow {
                    policy.set_outside(AccessDecision::Ask);
                }
            }
            if standalone && outside_exemptions {
                policy.standalone_temp_roots =
                    crate::access_policy::temp::allowed_roots(temp_override.as_deref());
            }
            if head_temp {
                policy.allow_head_temp(temp_override.as_deref());
            }
            if force_restrict {
                if !elicitation {
                    policy.set_outside(AccessDecision::Deny(AccessDenial::OutsideRoots));
                } else if policy.outside_for_file_call() == AccessDecision::Allow {
                    policy.set_outside(AccessDecision::Ask);
                }
            }
            (policy, person_could_cover)
        };
        if crate::bounded_io::current().is_some() {
            crate::bounded_io::run(Path::new("."), None, move |_| Ok(build())).map_err(|error| {
                crate::protocol::Response::error(
                    req_id,
                    crate::bounded_io::timeout_code(&error),
                    error.to_string(),
                )
            })
        } else {
            Ok(build())
        }
    }

    /// [`AppContext::validate_write_location`], also returning the identity
    /// the access policy judged: the canonical parent plus the final
    /// component as spelled. A caller that holds the parent directory open
    /// can check that the directory it holds is the one that was judged.
    pub fn authorize_write_location(
        &self,
        req_id: &str,
        path: &Path,
    ) -> Result<(PathBuf, PathBuf), Response> {
        self.authorize_location(req_id, path, ReadPathPurpose::File)
    }

    /// [`Self::authorize_write_location`] for a delete. On Linux this admits
    /// SQLite files under the temporary directory. The caller must refuse the
    /// delete when a process uses them.
    pub fn authorize_delete_location(
        &self,
        req_id: &str,
        path: &Path,
    ) -> Result<(PathBuf, PathBuf), Response> {
        self.authorize_location(req_id, path, ReadPathPurpose::Delete)
    }

    fn authorize_location(
        &self,
        req_id: &str,
        path: &Path,
        purpose: ReadPathPurpose,
    ) -> Result<(PathBuf, PathBuf), Response> {
        // Only mutations validate write locations (see `MutationScope`).
        let _io = crate::bounded_io::enter_mutation();
        refuse_by_name(self, req_id, path)?;
        self.check_unrestored_path(
            req_id,
            &crate::path_identity::normalize_path(&self.resolve_relative_path(path)),
            None,
            true,
        )?;
        let _share = self.admit_write_on_network_share(req_id, path)?;
        let Some(PathRestrictionContext {
            raw_root,
            resolved_root,
            path_for_resolution,
        }) = self.path_restriction_context(req_id, path)?
        else {
            // Root restriction is off, so the caller's spelling is kept, but a
            // relative spelling is rooted at the project root (or the working
            // directory when none is configured): that location
            // is what gets checked, and the handler must touch the same one
            // rather than resolve the spelling against the daemon's cwd.
            let rooted = self.resolve_relative_path(path);
            let identity =
                self.check_path_access(req_id, path, &rooted, None, purpose, true, true, None)?;
            return Ok((rooted, identity));
        };
        let Some(file_name) = path_for_resolution.file_name() else {
            let location = self.validate_path(req_id, path)?;
            let identity = crate::policy_path::policy_path(&location);
            return Ok((location, identity));
        };
        let parent = path_for_resolution
            .parent()
            .unwrap_or_else(|| Path::new(""));
        let id = req_id.to_string();
        let original = path.to_path_buf();
        let resolved_parent = crate::bounded_io::run(parent, None, move |parent| {
            Ok(match std::fs::canonicalize(&parent) {
                Ok(resolved) => Ok(resolved),
                Err(_) => {
                    reject_escaping_symlink(&id, &original, &parent, &resolved_root, &raw_root)
                        .map(|()| resolve_with_existing_ancestors(&parent))
                }
            })
        })
        .map_err(|error| {
            Response::error(
                req_id,
                crate::bounded_io::timeout_code(&error),
                error.to_string(),
            )
        })??;
        let resolved = resolved_parent.join(file_name);

        let identity =
            self.check_path_access(req_id, path, &resolved, None, purpose, true, true, None)?;
        Ok((resolved, identity))
    }
}

/// Whether a path that nobody can be asked about needs a grant although the
/// person allowed outside paths. A path that a tool derived by itself may use
/// grants, but may not turn a question the route couldn't ask into an
/// allowance. A member of an index is different: the call named its folder,
/// and the person's own `allow` opens that folder's members as a saved grant
/// for it would.
pub(super) fn needs_grant_under_allow(
    policy: &AccessPolicy,
    operation: AccessOperation,
    purpose: &super::ReadPathPurpose,
) -> bool {
    policy.outside_for_file_operation(operation) == AccessDecision::Allow
        && !matches!(purpose, super::ReadPathPurpose::IndexMember(_))
}

pub(super) fn refusal_reason(denial: &AccessDenial) -> &'static str {
    match denial {
        AccessDenial::Floor => "denied_floor",
        AccessDenial::ProjectControl => PROJECT_CONTROL_CODE,
        AccessDenial::ProjectControlUnverified(..) | AccessDenial::ProjectControlTooLarge(_) => {
            "path_access_denied"
        }
        AccessDenial::OutsideRoots => "outside_roots_denied",
        AccessDenial::ReadOnly => "access_read_only",
        AccessDenial::UnsafeTemp(_) => "unsafe_temp_path",
        AccessDenial::ScopeGrants(_) => "scope_grants_denied",
    }
}

/// The refusal of a call that should name a permission route but has none.
pub(super) fn route_missing_response(ctx: &super::AppContext, req_id: &str) -> Response {
    let message = match ctx.app().call_host() {
        access_policy::CallHost::Standalone => {
            "plugin filesystem access requires its admitted permission route"
        }
        access_policy::CallHost::Daemon => {
            "AFT can't tell who may allow this call to leave the project, so it was refused."
        }
    };
    Response::error(req_id, "access_route_missing", message)
}

/// The refusal of a file tool's path that the access policy denies.
#[allow(clippy::too_many_arguments)]
pub(super) fn denial_response(
    ctx: &super::AppContext,
    req_id: &str,
    original: &Path,
    identity: &Path,
    operation: AccessOperation,
    owned_artifact: bool,
    policy: &AccessPolicy,
    denial: AccessDenial,
) -> Response {
    match denial {
        AccessDenial::ReadOnly => Response::error(
            req_id,
            "access_read_only",
            format!(
                "writes outside the route's roots are denied in read-only mode: {}",
                original.display()
            ),
        ),
        AccessDenial::UnsafeTemp(denial) => Response::error(
            req_id,
            "unsafe_temp_path",
            denial.message(original, identity, operation),
        ),
        AccessDenial::Floor => Response::error(
            req_id,
            "denied_floor",
            policy.floor_denial_message(operation, identity, original, owned_artifact),
        ),
        AccessDenial::ProjectControl => project_control_refusal(ctx, req_id, original),
        AccessDenial::ProjectControlUnverified(kind, raw) => crate::bounded_io::access_error(
            req_id,
            original,
            raw.map_or_else(|| kind.into(), std::io::Error::from_raw_os_error),
        ),
        AccessDenial::ProjectControlTooLarge(folder) => {
            control_too_large(req_id, original, &folder)
        }
        AccessDenial::OutsideRoots | AccessDenial::ScopeGrants(_) => {
            let root = ctx
                .config()
                .project_root
                .as_ref()
                .map(|root| ctx.resolved_path_restriction_root(root))
                .unwrap_or_default();
            super::path_error_response(req_id, original, &root)
        }
    }
}

/// Whether the call is a worker's. The daemon's stamp on the call says so (see
/// [`access_policy::CallScope`]). The database row can be missing after a
/// failed registration, so it never makes a worker anything else.
pub(super) fn current_call_is_worker(ctx: &super::AppContext) -> bool {
    let Some(scope) = access_policy::current_scope() else {
        return false;
    };
    if scope.is_attested_worker() {
        return true;
    }
    let Some(db) = ctx.db() else {
        return false;
    };
    let Ok(conn) = db.lock() else {
        return false;
    };
    crate::db::access_grants::is_worker(&conn, &scope).unwrap_or(false)
}

/// The sandbox mode whose protection of project controls (see
/// [`access_policy::project_controls`]) counts for the file tools of this
/// request. `None` for a main agent, which may change these files.
fn project_control_mode(
    ctx: &super::AppContext,
    force_restrict: bool,
    worker: bool,
) -> Option<SandboxMode> {
    // A confined request comes from a connected app, an agent on another
    // computer or a worker that may not leave its checkout. The person's
    // sandbox level for workers must not relax it.
    if force_restrict {
        return Some(SandboxMode::Strict);
    }
    worker.then(|| {
        let principal = crate::sandbox_spawn::current_authenticated_principal();
        if crate::sandbox_spawn::principal_requires_strict(&principal) {
            SandboxMode::Strict
        } else {
            // The native launcher can fall back to Off when its backend is
            // unavailable. That must not relax in-process file authorization.
            ctx.config().sandbox.profile.worker
        }
    })
}

pub(super) fn decide(
    ctx: &super::AppContext,
    policy: &AccessPolicy,
    original: &Path,
    identity: &Path,
    operation: AccessOperation,
    preserve_final: bool,
    owned_artifact: bool,
) -> AccessDecision {
    // A link can lead to a place that the spelling didn't show. So can the
    // drive letter a project was opened under; the project's own files stay
    // readable and writable then.
    let in_project = policy
        .roots
        .iter()
        .any(|root| crate::policy_path::permission_reaches(identity, root));
    if !in_project && unknown_windows_place(ctx, identity) {
        return AccessDecision::Deny(AccessDenial::Floor);
    }
    if operation == AccessOperation::Read && !preserve_final {
        return policy.decide_resolved(operation, identity, owned_artifact);
    }
    let spelled = crate::path_identity::normalize_path(&ctx.resolve_relative_path(original));
    policy.decide_file_write(&spelled, identity, preserve_final)
}

pub(super) fn project_control_refusal(
    ctx: &super::AppContext,
    req_id: &str,
    path: &Path,
) -> Response {
    let root = ctx.config().project_root.clone();
    let relative = root
        .as_ref()
        .and_then(|root| {
            path.strip_prefix(root)
                .or_else(|_| path.strip_prefix(ctx.resolved_path_restriction_root(root)))
                .ok()
        })
        .unwrap_or(path);
    let path = relative.to_string_lossy();
    #[cfg(windows)]
    let path = path.replace('\\', "/");
    let who = if ctx.request_force_restrict(req_id) && !current_call_is_worker(ctx) {
        "Connected apps and agents on other computers can't change it; ask the person to change it."
    } else {
        "Worker sessions can't change it; ask the agent that started you."
    };
    Response::error(
        req_id,
        PROJECT_CONTROL_CODE,
        format!("{path} is a project control file (editor, agent, shell or Git settings). {who}"),
    )
}

fn control_too_large(req_id: &str, path: &Path, folder: &Path) -> Response {
    let limit = access_policy::project_controls::MAX_CHECKED_ENTRIES;
    Response::error(
        req_id,
        "path_access_denied",
        format!(
            "{} can't be changed: {} has more than {limit} entries, too many to check whether one of them is a link to this file. Ask the person to make that folder smaller.",
            path.display(),
            folder.display()
        ),
    )
}

pub(super) fn resolve_with_existing_ancestors(path: &Path) -> PathBuf {
    let mut existing = path.to_path_buf();
    let mut tail_segments = Vec::new();

    while !existing.exists() {
        if let Some(name) = existing.file_name() {
            tail_segments.push(name.to_owned());
        } else {
            break;
        }

        existing = match existing.parent() {
            Some(parent) => parent.to_path_buf(),
            None => break,
        };
    }

    let mut resolved = std::fs::canonicalize(&existing).unwrap_or(existing);
    for segment in tail_segments.into_iter().rev() {
        resolved.push(segment);
    }

    resolved
}

pub(super) fn resolve_restricted(
    req_id: &str,
    path: &Path,
    resolved_root: PathBuf,
    raw_root: PathBuf,
    read: bool,
) -> Result<(PathBuf, Option<ReadPathResolution>), Response> {
    // Symlink and ancestor probes can block on remote volumes. Do not fall
    // back to authorizing the lexical spelling after a timed-out probe.
    let id = req_id.to_owned();
    crate::bounded_io::run(path, None, move |path| {
        Ok(resolve_restricted_inner(
            &id,
            &path,
            &resolved_root,
            &raw_root,
            read,
        ))
    })
    .map_err(|error| {
        Response::error(
            req_id,
            crate::bounded_io::timeout_code(&error),
            error.to_string(),
        )
    })?
}

fn resolve_restricted_inner(
    req_id: &str,
    path: &Path,
    resolved_root: &Path,
    raw_root: &Path,
    read: bool,
) -> Result<(PathBuf, Option<ReadPathResolution>), Response> {
    let access_error = |error| crate::bounded_io::access_error(req_id, path, error);
    let read_resolution = if read {
        let resolution = resolve_read_path(path).map_err(access_error)?;
        if resolution.canonical {
            return Ok((resolution.target.clone(), Some(resolution)));
        }
        Some(resolution)
    } else {
        match canonicalize_with_link_budget(path) {
            Ok(resolved) => return Ok((resolved, None)),
            Err(error) if is_link_loop(&error) => return Err(access_error(error)),
            Err(_) => {
                // Check the whole spelling before resolving its longest existing
                // prefix, which would reset the budget for a missing suffix.
                try_policy_path(path).map_err(access_error)?;
            }
        }
        None
    };
    // Keep the existing outside-root check and returned spelling for dangling
    // links. Policy still sees the hops and the missing target of the read.
    super::reject_escaping_symlink(req_id, path, path, resolved_root, raw_root)?;
    Ok((resolve_with_existing_ancestors(path), read_resolution))
}

pub(super) struct CheckedAccessPaths {
    pub identity: PathBuf,
    pub links: Vec<PathBuf>,
    pub canonical_read: Option<PathBuf>,
}

pub(super) fn checked_access_paths(
    req_id: &str,
    original: &Path,
    resolved: &Path,
    preserve_final: bool,
    operation: AccessOperation,
    read_resolution: Option<ReadPathResolution>,
) -> Result<CheckedAccessPaths, Response> {
    if operation == AccessOperation::Read {
        let resolution = match read_resolution {
            Some(resolution) => resolution,
            None => checked_read_path(req_id, original, resolved)?,
        };
        return Ok(CheckedAccessPaths {
            identity: crate::path_identity::normalize_path(&resolution.target),
            links: resolution.links,
            canonical_read: resolution.canonical.then_some(resolution.target),
        });
    }
    Ok(CheckedAccessPaths {
        identity: checked_identity(req_id, original, resolved, preserve_final)?,
        links: Vec::new(),
        canonical_read: None,
    })
}

fn checked_identity(
    req_id: &str,
    original: &Path,
    resolved: &Path,
    preserve_final: bool,
) -> Result<PathBuf, Response> {
    let identify = move |resolved: PathBuf| {
        if preserve_final {
            // Resolve the parent before removing dot components: link/.. can
            // name the target's parent, not the link's containing directory.
            if let (Some(parent), Some(name)) = (resolved.parent(), resolved.file_name()) {
                return try_policy_path(parent).map(|parent| parent.join(name));
            }
        }
        try_policy_path(&resolved)
    };
    checked_resolution(req_id, original, resolved, identify)
}

pub(super) fn checked_read_path(
    req_id: &str,
    original: &Path,
    rooted: &Path,
) -> Result<ReadPathResolution, Response> {
    checked_resolution(req_id, original, rooted, |path| resolve_read_path(&path))
}

fn checked_resolution<T: Send + 'static>(
    req_id: &str,
    original: &Path,
    rooted: &Path,
    identify: impl FnOnce(PathBuf) -> std::io::Result<T> + Send + 'static,
) -> Result<T, Response> {
    let result = if crate::bounded_io::current().is_some() {
        crate::bounded_io::run(rooted, None, move |path| Ok(identify(path))).map_err(|error| {
            Response::error(
                req_id,
                crate::bounded_io::timeout_code(&error),
                error.to_string(),
            )
        })?
    } else {
        identify(rooted.to_path_buf())
    };
    result.map_err(|error| crate::bounded_io::access_error(req_id, original, error))
}

pub(super) fn check_read_link_floor(
    ctx: &super::AppContext,
    req_id: &str,
    original: &Path,
    links: &[PathBuf],
    policy: &AccessPolicy,
) -> Result<(), Response> {
    if let Some(location) = links
        .iter()
        .find(|path| policy.read_link_location_is_blocked(path))
    {
        // A blocked entry outside the roots gets the same answer whether it
        // is missing, a regular file, or a link into an allowed root.
        if let Some(response) = floor_outside_root(ctx, req_id, original, location, policy) {
            return Err(response);
        }
        if let access_policy::AskRoute::Plugin { scope, .. } = access_policy::current_ask_route() {
            scope.log_retry_refusal(AccessOperation::Read, location, "denied_floor");
        }
        return Err(Response::error(
            req_id,
            "denied_floor",
            policy.floor_denial_message(AccessOperation::Read, location, original, false),
        ));
    }
    Ok(())
}

// Select the outside-root wording while still denying access, not requesting approval.
pub(super) fn floor_outside_root(
    ctx: &super::AppContext,
    req_id: &str,
    original: &Path,
    location: &Path,
    policy: &AccessPolicy,
) -> Option<Response> {
    if ctx.request_outside_roots(req_id) != OutsideRoots::Deny
        || policy.roots.iter().any(|root| location.starts_with(root))
    {
        return None;
    }
    let config = ctx.config();
    let root = ctx.resolved_path_restriction_root(config.project_root.as_ref()?);
    Some(super::path_error_response(req_id, original, &root))
}

#[cfg(test)]
#[test]
fn outside_project_keeps_restriction_readers_and_standalone_exemptions() {
    use crate::config::{Config, OutsideProject};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("project");
    let temp = dir.path().join("scratch");
    for folder in [&root, &temp] {
        std::fs::create_dir(folder).unwrap();
    }
    let blocked = dir.path().join("outside.txt");
    std::fs::write(&blocked, "protected").unwrap();
    let identity = crate::policy_path::policy_path(&blocked);
    let ctx = super::AppContext::new(
        Box::new(crate::language::StubProvider),
        Config {
            project_root: Some(root),
            storage_dir: Some(dir.path().join("store")),
            ..Config::default()
        },
    );
    ctx.update_config(|config| config.sandbox.read_deny.push(blocked.clone()));
    let owner = Arc::new(());
    let _route = super::force_restrict_tests::plugin_route(&owner);
    let _temp = access_policy::temp::override_roots_for_test(vec![temp.clone()]);

    for (setting, rule) in [
        (OutsideProject::Ask, OutsideRoots::Ask),
        (OutsideProject::Allow, OutsideRoots::Allow),
        (OutsideProject::Refuse, OutsideRoots::Deny),
    ] {
        ctx.update_config(|config| config.file_access.outside_project = setting);
        assert_eq!(ctx.request_outside_roots("reader"), rule);
        let restricted = rule == OutsideRoots::Deny;
        assert_eq!(
            ctx.path_restriction_context("reader", &blocked)
                .unwrap()
                .is_some(),
            restricted
        );
        let policy = ctx.access_policy("reader").unwrap();
        assert_eq!(
            policy.decide(AccessOperation::Read, &identity, false),
            AccessDecision::Deny(AccessDenial::Floor)
        );
        let floor = floor_outside_root(&ctx, "reader", &blocked, &identity, &policy);
        assert_eq!(
            floor.map(|response| response.data["code"].clone()),
            restricted.then(|| serde_json::json!("path_outside_root"))
        );
        assert_eq!(
            policy.standalone_temp_roots,
            if restricted {
                Vec::new()
            } else {
                vec![crate::policy_path::policy_path(&temp)]
            }
        );
        let _forced = ctx.force_restrict_guard("reader");
        assert_eq!(ctx.request_outside_roots("reader"), OutsideRoots::Deny);
        assert!(ctx
            .access_policy("reader")
            .unwrap()
            .standalone_temp_roots
            .is_empty());
    }
}

#[cfg(all(test, windows))]
mod windows_place_tests {
    use super::*;

    fn context(root: &Path) -> super::super::AppContext {
        super::super::AppContext::new(
            Box::new(crate::language::StubProvider),
            crate::config::Config {
                project_root: Some(root.to_path_buf()),
                ..Default::default()
            },
        )
    }

    #[test]
    fn only_own_shares_and_devices_outside_the_project_are_refused_by_name() {
        let ctx = context(Path::new(r"C:\Work"));
        for path in [
            r"\\localhost\C$\Users\zoe\a.txt",
            r"\\?\UNC\LOCALHOST\C$\Users\zoe\a.txt",
            "//127.0.0.1/C$/Users/zoe/a.txt",
            r"\\.\UNC\server\share\a.txt",
            r"\\.\C:\Users\zoe\a.txt",
            r"\\?\GLOBALROOT\Device\Mup\server\share\a.txt",
        ] {
            let refused = refuse_by_name(&ctx, "read", Path::new(path)).unwrap_err();
            assert_eq!(refused.data["code"], "path_access_denied", "{path}");
        }
        for path in [
            r"\\wsl.localhost\Ubuntu\home\zoe\a.txt",
            r"\\WSL$\Ubuntu\home\zoe\a.txt",
            r"\\?\UNC\wsl.localhost\Ubuntu\home\zoe\a.txt",
            r"\\server\share\a.txt",
            r"\\?\C:\Users\zoe\a.txt",
            r"C:\Users\zoe\a.txt",
            "src/a.txt",
        ] {
            assert!(
                refuse_by_name(&ctx, "read", Path::new(path)).is_ok(),
                "{path}"
            );
        }
    }

    #[test]
    fn a_project_on_a_share_stays_open_by_name() {
        for root in [
            r"\\localhost\share\project",
            r"\\wsl.localhost\Ubuntu\home\zoe\project",
            r"\\server\share\project",
        ] {
            let ctx = context(Path::new(root));
            for path in [
                PathBuf::from("src/a.txt"),
                Path::new(root).join("src").join("a.txt"),
                PathBuf::from(root.to_ascii_uppercase().replace('\\', "/")).join("a.txt"),
                PathBuf::from(format!(r"\\?\UNC\{}\a.txt", &root[2..])),
            ] {
                assert!(
                    refuse_by_name(&ctx, "read", &path).is_ok(),
                    "{root}: {}",
                    path.display()
                );
            }
        }
        let ctx = context(Path::new(r"\\localhost\share\project"));
        for path in [r"\\localhost\share\project2\a.txt", r"\\localhost\C$\a.txt"] {
            assert!(
                refuse_by_name(&ctx, "read", Path::new(path)).is_err(),
                "{path}"
            );
        }
    }

    /// The same through the file tools' own way in, with real files, where
    /// this computer opens its drives as shares.
    #[test]
    fn files_of_a_project_on_an_own_share_can_be_read_and_written() {
        let dir = tempfile::tempdir().unwrap();
        let plain = crate::path_identity::normalize_path(&dir.path().canonicalize().unwrap());
        let text = plain.to_str().unwrap();
        let share = PathBuf::from(format!(r"\\localhost\{}${}", &text[..1], &text[2..]));
        if !share.is_dir() {
            eprintln!("skipped: {} can't be opened here", share.display());
            return;
        }
        let root = share.join("project");
        std::fs::create_dir(&root).unwrap();
        for file in [root.join("a.txt"), share.join("beside.txt")] {
            std::fs::write(file, "fixture").unwrap();
        }
        let ctx = context(&root);
        for path in [root.join("a.txt"), PathBuf::from("a.txt")] {
            let read = ctx.validate_read_path("read", "session", &path);
            assert!(read.is_ok(), "{}: {read:?}", path.display());
            let write = ctx.validate_path("write", &path);
            assert!(write.is_ok(), "{}: {write:?}", path.display());
        }
        let beside = share.join("beside.txt");
        assert!(ctx.validate_read_path("read", "session", &beside).is_err());
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    #[test]
    fn personal_outside_rules_survive_off_thread_policy_construction() {
        use crate::access_policy::{self, AccessDecision, AccessOperation, ScopeGrantsDenial};
        use crate::bounded_io::{self, Budget};
        use crate::config::{Config, OutsideProject};
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("project");
        std::fs::create_dir(&root).unwrap();
        let outside = base.join("outside.txt");
        std::fs::write(&outside, "outside").unwrap();
        let ctx = super::super::AppContext::new(
            Box::new(crate::language::StubProvider),
            Config {
                project_root: Some(root),
                storage_dir: Some(base.join("storage")),
                ..Default::default()
            },
        );
        ctx.update_config(|cfg| cfg.file_access.outside_project = OutsideProject::Allow);
        let _io = bounded_io::enter(Some(Budget::after(Duration::from_secs(5))));
        {
            let _route = access_policy::personal_opencode_ask_route(Vec::new());
            let policy = ctx.build_access_policy("opencode").unwrap();
            assert_eq!(
                policy.decide_resolved(AccessOperation::Read, &outside, false),
                AccessDecision::Ask
            );
        }
        {
            let _denial =
                access_policy::scope_grants_guard(Some(ScopeGrantsDenial::UnknownScopeKind));
            let _route = access_policy::personal_pi_ask_route(Vec::new(), false);
            let policy = ctx.build_access_policy("pi").unwrap();
            assert_eq!(
                policy.decide_resolved(AccessOperation::Read, &outside, false),
                AccessDecision::Allow
            );
        }
    }

    #[test]
    fn shell_escape_target_check_refuses_recursive_copy_of_protected_descendants() {
        use crate::bash_permissions::scan::{capture_omitted_targets, scan_with_project_root};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap().join("project");
        let private = root.join("private");
        let public = root.join("public");
        let assets = root.join("assets");
        std::fs::create_dir_all(&private).unwrap();
        std::fs::create_dir_all(public.join("assets")).unwrap();
        std::fs::create_dir(&assets).unwrap();
        let blocked = private.join("denied.txt");
        std::fs::File::create(&blocked).unwrap();
        let ctx = super::super::AppContext::new(
            Box::new(crate::language::StubProvider),
            crate::config::Config {
                project_root: Some(root.clone()),
                storage_dir: Some(dir.path().join("storage")),
                ..Default::default()
            },
        );
        ctx.update_config(|cfg| cfg.sandbox.read_deny.push(blocked));

        let command = format!("cp -r '{}' '{}'", private.display(), public.display());
        let (asks, omitted) =
            capture_omitted_targets(|| scan_with_project_root(&command, &root, &root));
        let denied = ctx
            .check_shell_escape_targets("escape", &asks, &omitted)
            .expect_err("the recursive source contains a protected descendant");
        assert_eq!(denied.data["code"], "path_access_denied");

        let protected_landing = public.join("assets/denied.txt");
        std::fs::File::create(&protected_landing).unwrap();
        ctx.update_config(|cfg| cfg.sandbox.read_deny.push(protected_landing));
        let (asks, omitted) =
            capture_omitted_targets(|| scan_with_project_root("cp -r assets public", &root, &root));
        let denied = ctx
            .check_shell_escape_targets("escape", &asks, &omitted)
            .expect_err("the landing tree contains a protected descendant");
        assert_eq!(denied.data["code"], "path_access_denied");
    }

    #[test]
    fn ordinary_paths_keep_working_through_a_linked_project_parent() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().canonicalize().unwrap();
        let real = parent.join("home/project");
        let linked = parent.join("home_alias/project");
        let secret = real.join("src/secret");
        std::fs::create_dir_all(&secret).unwrap();
        std::fs::write(secret.join("present.rs"), "").unwrap();
        std::fs::write(real.join("src/public.rs"), "").unwrap();
        symlink("home", parent.join("home_alias")).unwrap();
        symlink("secret", real.join("src/linked_dir")).unwrap();

        let ctx = super::super::AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(linked.clone()),
                storage_dir: Some(parent.join("storage")),
                ..Default::default()
            },
        );
        ctx.update_config(|config| config.sandbox.read_deny.push(secret));
        for restricted in [false, true] {
            ctx.update_config(|config| {
                config.file_access.outside_project = if restricted {
                    aft_base::config::OutsideProject::Refuse
                } else {
                    aft_base::config::OutsideProject::Ask
                }
            });
            for path in [
                Path::new("src/public.rs").to_path_buf(),
                linked.join("src/secret/../public.rs"),
                linked.join("src/linked_dir/../public.rs"),
                real.join("src/public.rs"),
            ] {
                let result = ctx.validate_read_path("read", "session", &path);
                assert!(result.is_ok(), "{path:?}: {result:?}");
                assert_eq!(
                    ctx.validate_discovered_outline_path("read", "session", &path)
                        .unwrap(),
                    result.unwrap(),
                );
            }
            for dir in ["src/secret", "src/linked_dir"] {
                for name in ["present.rs", "absent.rs"] {
                    let path = linked.join(dir).join(name);
                    let denied = ctx
                        .validate_read_path("read", "session", &path)
                        .unwrap_err();
                    assert_eq!(denied.data["code"], "denied_floor", "{path:?}: {denied:?}");
                    assert_eq!(
                        ctx.validate_discovered_outline_path("read", "session", &path)
                            .unwrap_err()
                            .data,
                        denied.data,
                    );
                }
            }
        }
    }

    #[test]
    fn discovered_outline_leaf_is_denied_after_replacement_with_outside_link() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let leaf = root.join("leaf.rs");
        let outside = dir.path().join("outside.rs");
        std::fs::create_dir(&root).unwrap();
        std::fs::write(&leaf, "").unwrap();
        std::fs::write(&outside, "").unwrap();
        let ctx = super::AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root),
                storage_dir: Some(dir.path().join("storage")),
                file_access: aft_base::config::FileAccessConfig {
                    outside_project: aft_base::config::OutsideProject::Refuse,
                },
                ..Default::default()
            },
        );
        ctx.validate_discovered_outline_path("read", "session", &leaf)
            .unwrap();

        std::fs::remove_file(&leaf).unwrap();
        symlink(&outside, &leaf).unwrap();
        let denied = ctx
            .validate_discovered_outline_path("read", "session", &leaf)
            .unwrap_err();
        assert_eq!(denied.data["code"], "path_outside_root", "{denied:?}");
    }
}

/// macOS also reaches a file through the data volume's own folder, and
/// `realpath` keeps that name.
#[cfg(all(test, target_os = "macos"))]
#[test]
fn file_tools_refuse_a_protected_file_through_the_data_volume() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let root = base.join("project");
    std::fs::create_dir(&root).unwrap();
    let blocked = root.join("key");
    let plain = root.join("plain");
    for file in [&blocked, &plain] {
        std::fs::write(file, "fixture").unwrap();
    }
    let ctx = super::AppContext::new(
        Box::new(crate::language::StubProvider),
        crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(base.join("store")),
            ..Default::default()
        },
    );
    ctx.update_config(|config| config.sandbox.read_deny.push(blocked.clone()));
    let through =
        |path: &Path| Path::new("/System/Volumes/Data").join(path.strip_prefix("/").unwrap());
    for path in [&blocked, &through(&blocked)] {
        assert!(path.exists());
        for refused in [
            ctx.validate_read_path("read", "session", path),
            ctx.validate_path("write", path),
        ] {
            assert_eq!(
                refused.unwrap_err().data["code"],
                "denied_floor",
                "{}",
                path.display()
            );
        }
    }
    for path in [&plain, &through(&plain)] {
        ctx.validate_read_path("read", "session", path).unwrap();
        ctx.validate_path("write", path).unwrap();
    }
}
