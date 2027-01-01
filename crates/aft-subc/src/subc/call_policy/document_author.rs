use std::time::Instant;

use subc_protocol::scope::{ScopeKind, ScopeStamp};

use super::{AppContext, RouteIdentity};
use crate::agent_data::transport::fleet_display_name;

pub(super) fn with_author<R>(
    ctx: &AppContext,
    identity: &RouteIdentity,
    work: impl FnOnce() -> R,
) -> R {
    let app = ctx.app();
    with_scope_author(
        identity.scope.as_ref(),
        move |id, deadline| fleet_display_name(app.subc_connection_file()?, id, deadline),
        work,
    )
}

fn with_scope_author<R>(
    scope: Option<&ScopeStamp>,
    fetch: impl Fn(&str, Instant) -> Option<String> + 'static,
    work: impl FnOnce() -> R,
) -> R {
    let lookup = scope.and_then(agent_id).map(|id| {
        let id = id.to_owned();
        move |deadline| fetch(&id, deadline)
    });
    aft_tools::commands::document_author::with_lookup(lookup, work)
}

#[cfg(feature = "test-hooks")]
#[doc(hidden)]
pub fn with_document_author_for_test<R>(
    scope: &ScopeStamp,
    fetch: impl Fn(&str, Instant) -> Option<String> + 'static,
    work: impl FnOnce() -> R,
) -> R {
    with_scope_author(Some(scope), fetch, work)
}

fn agent_id(scope: &ScopeStamp) -> Option<&str> {
    if !scope.owner_authorized {
        return None;
    }
    let attrs = &scope.attributes;
    match scope.kind {
        ScopeKind::Head => attrs.agent_id.as_deref(),
        ScopeKind::Worker => attrs.on_behalf_of_agent.as_deref(),
        ScopeKind::Ephemeral if attrs.run_id.as_ref().is_some_and(|id| !id.is_empty()) => attrs
            .on_behalf_of_agent
            .as_deref()
            .or(attrs.agent_id.as_deref()),
        _ => None,
    }
    .filter(|id| !id.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn document_author_attributes_only_the_stamped_fonso() {
        for (kind, attrs, expected) in [
            (
                "head",
                json!({"agent_id":"ada","on_behalf_of_agent":"lin"}),
                Some("ada"),
            ),
            (
                "worker",
                json!({"agent_id":"worker","on_behalf_of_agent":"ada"}),
                Some("ada"),
            ),
            ("worker", json!({"agent_id":"worker"}), None),
            ("head", json!({}), None),
            (
                "ephemeral",
                json!({"on_behalf_of_agent":"lin","run_id":"worker-run"}),
                Some("lin"),
            ),
            (
                "ephemeral",
                json!({"agent_id":"ada","run_id":"agent-run"}),
                Some("ada"),
            ),
        ] {
            let mut scope: ScopeStamp = serde_json::from_value(json!({
                "owner":{"kind":"reserved","module_id":"prefrontal"},
                "ref":"author-test","scope_epoch":1,"kind":kind,
                "owner_authorized":true,"attributes":attrs,
            }))
            .unwrap();
            assert_eq!(agent_id(&scope), expected, "{kind}");
            scope.owner_authorized = false;
            assert_eq!(agent_id(&scope), None);
        }
    }
}
