//! Bind trust derived from authenticated principals and the route harness.

use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindTrust {
    FirstParty,
    Untrusted,
}

impl BindTrust {
    pub(super) fn allows_bash_observation(self) -> bool {
        matches!(self, Self::FirstParty)
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::FirstParty => "first_party",
            Self::Untrusted => "untrusted",
        }
    }

    pub(super) fn sandbox_trust(self) -> PrincipalTrust {
        match self {
            Self::FirstParty => PrincipalTrust::FirstParty,
            Self::Untrusted => PrincipalTrust::Untrusted,
        }
    }
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn bind_trust_sandbox_trust(trust: BindTrust) -> PrincipalTrust {
    trust.sandbox_trust()
}

pub fn trust_for_principal(principal: &Option<Principal>) -> BindTrust {
    match principal {
        Some(Principal::Direct) => BindTrust::FirstParty,
        // Module renames are flag-days: the daemon registry refuses duplicate
        // active ids, so a renaming module cannot advertise both names during
        // its transition. This allowlist is DIALLED, not dialling — it must
        // accept a module's NEW name in a released binary before the module
        // starts using it, and the old name stays until the flip has settled.
        // That is why transitional pairs appear here: llm-runner/broca was the
        // previous rename. When retiring an old id, confirm the fleet no longer
        // spawns it. Stale entries are inert, but omitting a live id silently
        // downgrades a first-party module to Untrusted and revokes its bash access.
        Some(Principal::Reserved { module_id })
            if module_id == "llm-runner"
                || module_id == "aft"
                || module_id == "broca"
                || crate::access_policy::prefrontal::is_module(module_id) =>
        {
            BindTrust::FirstParty
        }
        Some(Principal::Reserved { .. }) | Some(Principal::Unverified) | None => {
            BindTrust::Untrusted
        }
    }
}

pub(super) fn harness_forces_untrusted(harness: &str) -> bool {
    harness.starts_with("fed:")
}

/// Reserved modules that are first-party only when they bind for one named
/// harness, as exact `(module_id, harness)` pairs. A module that hosts a
/// harness on someone's behalf earns first-party trust only once AFT has
/// been checked against that harness; the same module binding for any other
/// harness stays untrusted until its pair is added here. Matching is exact on
/// both halves: no prefixes, no wildcards.
///
/// `thalamus-harness` (binary `ck-thalamus-harness`) is CortexKit's harness
/// module, which hosts OpenCode for Alfonso: `opencode` for OpenCode 1 and
/// `opencode2` for sessions on its OpenCode 2 server (a runner session; see
/// `Harness::from_str`). It also hosts headless Claude Code sessions as
/// `claude-code`, whose tools reach AFT over the same scoped routes as its
/// OpenCode 2 sessions, with consent answered by core, so they are runner
/// sessions too. Pi sessions bind with harness `pi`, on routes core opens
/// under each session's scope, and a call that needs the user's permission
/// is held and answered by core (the `held-reply/v1` capability), as on the
/// OpenCode 2 server. Pi heads move from the separate `thalamus-pi` module
/// into `thalamus-harness`, so both pairs are trusted for `pi` until that
/// move has run without problems; then the `thalamus-pi` pair goes. No AFT
/// plugin runs inside any of these sessions.
const HARNESS_SCOPED_FIRST_PARTY_MODULES: &[(&str, &str)] = &[
    ("thalamus-harness", "opencode"),
    ("thalamus-harness", "opencode2"),
    ("thalamus-harness", "claude-code"),
    ("thalamus-harness", "pi"),
    ("thalamus-pi", "pi"),
];

fn reserved_module_is_first_party_on_harness(harness: &str, principal: &Option<Principal>) -> bool {
    let Some(Principal::Reserved { module_id }) = principal else {
        return false;
    };
    HARNESS_SCOPED_FIRST_PARTY_MODULES
        .iter()
        .any(|(allowed_module, allowed_harness)| {
            module_id == allowed_module && harness == *allowed_harness
        })
}

pub fn trust_for_bind(harness: &str, principal: &Option<Principal>) -> BindTrust {
    if harness_forces_untrusted(harness) {
        BindTrust::Untrusted
    } else if reserved_module_is_first_party_on_harness(harness, principal) {
        BindTrust::FirstParty
    } else {
        trust_for_principal(principal)
    }
}

pub fn principal_id(principal: &Option<Principal>) -> Option<String> {
    match principal {
        Some(Principal::Direct) => Some("direct".to_string()),
        Some(Principal::Reserved { module_id }) => Some(format!("reserved:{module_id}")),
        Some(Principal::Unverified) => Some("unverified".to_string()),
        None => None,
    }
}

pub(super) fn principal_label(principal: &Option<Principal>) -> String {
    principal_id(principal).unwrap_or_else(|| "absent".to_string())
}
