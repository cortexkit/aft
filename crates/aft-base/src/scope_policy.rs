//! Chat policy derived from a daemon scope stamp, distinct from its lifecycle kind.

use subc_protocol::scope::{ScopeKind, ScopeStamp};
use subc_protocol::Principal;

/// The service lets only the harness module mark a scope as personal, so the
/// mark proves the owner; `owner_authorized` speaks of another list of owners.
/// A stamp alone cannot negotiate the ability to ask the person. The route
/// bind also requires that capability before accepting a personal stamp.
pub fn is_personal_chat(stamp: &ScopeStamp) -> bool {
    matches!(stamp.kind, ScopeKind::Head | ScopeKind::Worker)
        && matches!(&stamp.owner, Principal::Reserved { module_id } if module_id == "thalamus-harness")
        && stamp.attributes.personal == Some(true)
        && stamp.attributes.agent_id.is_none()
}

/// Whether to apply a coding worker's restrictions, not whether this scope
/// is a child in the daemon's lifecycle.
pub fn is_coding_worker(stamp: &ScopeStamp) -> bool {
    stamp.kind == ScopeKind::Worker && !is_personal_chat(stamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_stamp_classifier_preserves_unproven_workers() {
        for kind in [ScopeKind::Head, ScopeKind::Worker, ScopeKind::Ephemeral] {
            for personal in [None, Some(false), Some(true)] {
                for module in ["thalamus-harness", "prefrontal"] {
                    for agent in [None, Some(""), Some("agent-1")] {
                        for verified in [false, true] {
                            let mut stamp = ScopeStamp::new(
                                Principal::Reserved {
                                    module_id: module.into(),
                                },
                                "chat",
                                1,
                                kind,
                            )
                            .with_owner_authorized(verified);
                            stamp.attributes.agent_id = agent.map(str::to_owned);
                            stamp.attributes.personal = personal;
                            let expected = kind != ScopeKind::Ephemeral
                                && personal == Some(true)
                                && module == "thalamus-harness"
                                && agent.is_none();
                            assert_eq!(is_personal_chat(&stamp), expected, "{stamp:?}");
                            assert_eq!(
                                is_coding_worker(&stamp),
                                kind == ScopeKind::Worker && !expected,
                                "{stamp:?}"
                            );
                        }
                    }
                }
            }
        }
        let mut stamp = ScopeStamp::new(Principal::Direct, "chat", 1, ScopeKind::Worker)
            .with_owner_authorized(true);
        stamp.attributes.personal = Some(true);
        assert!(is_coding_worker(&stamp));
    }
}
