use std::cell::Cell;
use std::ffi::OsString;
use std::io;
use std::path::Path;

use super::manifest_acceptance::{resolve_with_basis, DecisionBasis};
use super::{
    api_request_shape, command_head, current_platform, delegate_after_invalid_manifest_notice,
    enable_gate, governed_state, graphql_document_shape, invocation_verb, is_unbound_safe, refuse,
    regressed_disposition, trust_root, unix_seconds, ManifestProblem, ManifestResolution,
    RefusalCode, RegressedDisposition, StatePaths, NO_TRUST_ROOT_REFUSAL,
};

pub(super) const POLICY_CHANGED: &str =
    "GitHub routing policy changed before the command could run. Start the command again.";

/// Refusal text for an undeclared invocation.
///
/// Native commands name their verb; API commands name their method and endpoint
/// or GraphQL operation kind, so an undeclared mutation does not look like a
/// refusal of all API reads. Output flags are not the classification boundary.
pub(super) fn unclassified_refusal_text(args: &[OsString], manifest_version: u64) -> String {
    format!(
        "{} is not declared in manifest {manifest_version} (output flags such as --json/-q are not the reason); GH_SHIM_BYPASS does not apply to undeclared invocations - this verb needs a manifest declaration",
        undeclared_subject(args)
    )
}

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

pub(super) struct ManifestGuard<'a> {
    paths: &'a StatePaths,
    initial: ManifestResolution,
    basis: DecisionBasis,
    basis_changed: Cell<bool>,
}

impl<'a> ManifestGuard<'a> {
    pub(super) fn new(paths: &'a StatePaths) -> Self {
        let (initial, basis) = resolve_with_basis(paths, unix_seconds());
        Self {
            paths,
            initial,
            basis,
            basis_changed: Cell::new(false),
        }
    }

    pub(super) fn initial(&self) -> &ManifestResolution {
        &self.initial
    }

    pub(super) fn observe(&self, now: u64) -> ManifestResolution {
        let (current, basis) = resolve_with_basis(self.paths, now);
        if self.basis != basis
            || std::mem::discriminant(&self.initial) != std::mem::discriminant(&current)
        {
            self.basis_changed.set(true);
        }
        current
    }

    pub(super) fn dispatch_without_valid_manifest(
        &self,
        args: &[OsString],
        problem: Option<&ManifestProblem>,
        delegate: impl FnOnce(&[OsString]) -> i32,
    ) -> i32 {
        if let Some(status) = self.unavailable_refusal(args) {
            return status;
        }
        match problem {
            Some(problem) => delegate_after_invalid_manifest_notice(args, problem, delegate),
            None => delegate(args),
        }
    }

    pub(super) fn unavailable_refusal(&self, args: &[OsString]) -> Option<i32> {
        if is_unbound_safe(args) {
            return super::worker_reads::refuse_without_manifest(args, self.paths);
        }
        // An agent may select an empty state directory. Check the default too,
        // without constructing StatePaths there: that constructor tightens permissions.
        let default_root = super::state_paths::default_root();
        let local_provisioned = manifest_state_was_provisioned(&self.paths.root);
        let governed_launch = enable_gate::launched_enabled();
        if local_provisioned || governed_launch {
            let pin = trust_root::read(self.paths);
            if matches!(pin, Err(ManifestProblem::NoTrustRoot)) || (governed_launch && pin.is_err())
            {
                return Some(refuse(
                    RefusalCode::ManifestUnavailable,
                    NO_TRUST_ROOT_REFUSAL,
                ));
            }
        }
        let marker_blocks_write = !super::operator_bypass_requested()
            && (governed_state::is_set(&self.paths.root) || governed_state::is_set(&default_root));
        if governed_launch
            || local_provisioned
            || manifest_state_was_provisioned(&default_root)
            || marker_blocks_write
        {
            return Some(refuse(
                RefusalCode::ManifestUnavailable,
                "GitHub writes are refused because this machine's signed routing manifest is missing or invalid; without it the write would run as the operator's own account. Ask the operator to repair the manifest. Reads still work.",
            ));
        }
        None
    }

    pub(super) fn delegate(
        &self,
        args: &[OsString],
        delegate: impl FnOnce(&[OsString]) -> i32,
    ) -> i32 {
        let current = self.observe(unix_seconds());
        if self.basis_changed.get() {
            return refuse(RefusalCode::ManifestUnavailable, POLICY_CHANGED);
        }
        match current {
            ManifestResolution::Invalid(_) | ManifestResolution::Dormant => {
                if let Some(status) = self.unavailable_refusal(args) {
                    return status;
                }
            }
            ManifestResolution::Regressed { manifest, problem } if !is_unbound_safe(args) => {
                if let RegressedDisposition::Refuse { code, text } =
                    regressed_disposition(args, &manifest, current_platform(), &problem)
                {
                    return refuse(code, &text);
                }
            }
            _ => {}
        }
        delegate(args)
    }
}

fn manifest_state_was_provisioned(root: &Path) -> bool {
    [
        "gh-routing-manifest.json",
        trust_root::FILE_NAME,
        trust_root::HIGH_WATER,
    ]
    .iter()
    .any(|name| artifact_present(root, name))
        || manifest_was_accepted(root)
}

pub(super) fn manifest_was_accepted(root: &Path) -> bool {
    [
        "last-valid-manifest.json",
        "manifest-version-high-water.json",
    ]
    .iter()
    .any(|name| artifact_present(root, name))
}

fn artifact_present(root: &Path, name: &str) -> bool {
    match std::fs::symlink_metadata(root.join(name)) {
        Ok(_) => true,
        // An unreadable record cannot establish that the machine was never
        // provisioned. Only absence permits that fallback.
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gh_shim_a_list_or_pin_alone_is_provisioning_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(temp.path().to_owned());
        assert!(!manifest_state_was_provisioned(temp.path()));
        for artifact in [&paths.manifest, &paths.trust_root] {
            std::fs::write(artifact, b"unverified artifact").unwrap();
            assert!(
                manifest_state_was_provisioned(temp.path()),
                "{}",
                artifact.display()
            );
            std::fs::remove_file(artifact).unwrap();
        }
    }

    #[test]
    fn gh_shim_refuses_an_active_basis_change_even_if_the_first_list_returns() {
        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths::from_root(temp.path().to_owned());
        let now = unix_seconds();
        let mut list = super::super::tests::fixture_manifest();
        super::super::tests::write_signed_manifest(&paths, list.clone(), now);
        let original = std::fs::read(&paths.manifest).unwrap();
        let guard = ManifestGuard::new(&paths);
        assert!(matches!(guard.initial(), ManifestResolution::Active(_)));
        list.issued_at_unix_secs = now;
        super::super::tests::write_signed_manifest(&paths, list, now);
        assert_ne!(std::fs::read(&paths.manifest).unwrap(), original);
        assert!(matches!(guard.observe(now), ManifestResolution::Active(_)));
        std::fs::write(&paths.manifest, original).unwrap();
        let args = [OsString::from("issue"), OsString::from("list")];
        assert_eq!(
            guard.delegate(&args, |_| panic!(
                "the command used a different signed list"
            )),
            86
        );
    }
}
