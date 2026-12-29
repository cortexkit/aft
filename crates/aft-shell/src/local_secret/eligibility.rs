//! One immutable launch decision, shared by the ssh-agent and git-route owners.
//!
//! Compute this before placeholder preflight, environment merging, rewrites or
//! approval. Helper launch code consumes the admitted scopes and the upstream
//! agent here instead of resolving the route or reading configured values again.

use crate::config::Config;
use crate::secret::eligibility::{CallScopes, EligibilityForm};

use super::refusal::SudoUnavailableReason;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decision {
    Disabled,
    Ineligible(SudoUnavailableReason),
    Eligible(EligibleCall),
}

/// The hand-off to the per-call ssh agent and git secret-proxy route.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EligibleCall {
    pub scopes: CallScopes,
    pub form: EligibilityForm,
    /// For AFT's own upstream agent client only, never the child environment.
    pub upstream_ssh_auth_sock: Option<String>,
}

impl Decision {
    pub fn eligible(&self) -> Option<&EligibleCall> {
        match self {
            Self::Eligible(call) => Some(call),
            Self::Disabled | Self::Ineligible(_) => None,
        }
    }
}

/// Background commands qualify for ssh and git just like foreground commands.
/// Sudo's additional background restriction belongs to its own routing gate.
pub fn decide(config: &Config, remote: bool, pty: bool, has_secret_placeholder: bool) -> Decision {
    if !super::setting::enabled(config) {
        return Decision::Disabled;
    }
    let (scopes, form) = match admitted(remote, pty, has_secret_placeholder) {
        Ok(admitted) => admitted,
        Err(reason) => return Decision::Ineligible(reason),
    };
    Decision::Eligible(EligibleCall {
        scopes,
        form,
        upstream_ssh_auth_sock: super::env_names::upstream_agent(&config.bash.env),
    })
}

pub(super) fn admitted(
    remote: bool,
    pty: bool,
    has_secret_placeholder: bool,
) -> Result<(CallScopes, EligibilityForm), SudoUnavailableReason> {
    if remote {
        return Err(SudoUnavailableReason::RemoteRun);
    }
    if pty {
        return Err(SudoUnavailableReason::InteractiveTerminal);
    }
    let admitted = crate::secret::call_context::current_call_scopes()
        .map_err(|_| SudoUnavailableReason::NoVerifiedAgentScope)?;
    if has_secret_placeholder {
        return Err(SudoUnavailableReason::SecretPlaceholders);
    }
    Ok(admitted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::call_context::SecretScopeGuard;

    fn with_secret_identity_for_test(
        _: &std::path::Path,
        stamp: subc_protocol::scope::ScopeStamp,
        run: impl FnOnce(),
    ) {
        let scope = crate::secret::SecretScope::from_stamp(&stamp);
        let _scope = SecretScopeGuard::install(Some(Ok((
            CallScopes {
                authorization: scope.clone(),
                lifetime: scope,
            },
            EligibilityForm::DirectHead,
        ))));
        run();
    }

    fn head_stamp() -> subc_protocol::scope::ScopeStamp {
        serde_json::from_value(serde_json::json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": "local-secret-head", "scope_epoch": 7, "kind": "head",
            "owner_authorized": true, "attributes": {"agent_id": "local-secret-head"}
        }))
        .unwrap()
    }

    #[test]
    fn off_never_needs_an_admitted_route() {
        for remote in [false, true] {
            for pty in [false, true] {
                for placeholder in [false, true] {
                    assert_eq!(
                        decide(&Config::default(), remote, pty, placeholder),
                        Decision::Disabled
                    );
                }
            }
        }
    }

    #[test]
    fn helpers_require_local_non_pty_placeholder_free_and_an_admitted_route() {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        super::super::setting::enable_for_test(&mut config);
        assert_eq!(
            decide(&config, false, false, false),
            Decision::Ineligible(SudoUnavailableReason::NoVerifiedAgentScope)
        );
        with_secret_identity_for_test(root.path(), head_stamp(), || {
            for (remote, pty, placeholder, reason) in [
                (true, false, false, SudoUnavailableReason::RemoteRun),
                (
                    false,
                    true,
                    false,
                    SudoUnavailableReason::InteractiveTerminal,
                ),
                (
                    false,
                    false,
                    true,
                    SudoUnavailableReason::SecretPlaceholders,
                ),
            ] {
                assert_eq!(
                    decide(&config, remote, pty, placeholder),
                    Decision::Ineligible(reason)
                );
            }
            config
                .bash
                .env
                .insert("ssh_auth_sock".into(), "user-agent".into());
            config
                .bash
                .project_env
                .insert("SSH_AUTH_SOCK".into(), "project-agent".into());
            let decision = decide(&config, false, false, false);
            let eligible = decision.eligible().unwrap();
            assert_eq!(eligible.form, EligibilityForm::DirectHead);
            assert_eq!(
                eligible.scopes.authorization.reference(),
                "local-secret-head"
            );
            assert_eq!(eligible.scopes.lifetime.reference(), "local-secret-head");
            assert_eq!(
                eligible.upstream_ssh_auth_sock.as_deref(),
                Some("user-agent")
            );
            config.bash.env.clear();
            assert_eq!(
                decide(&config, false, false, false)
                    .eligible()
                    .unwrap()
                    .upstream_ssh_auth_sock,
                super::super::env_names::upstream_agent(&Default::default())
            );
            assert_eq!(
                eligible.upstream_ssh_auth_sock.as_deref(),
                Some("user-agent")
            );
        });
    }
}
