use subc_protocol::scope::{ScopeKind, ScopeStamp};

use super::{AppContext, RouteIdentity};
use crate::agent_data::transport::fleet_display_name;

pub(super) fn with_author<R>(
    ctx: &AppContext,
    identity: &RouteIdentity,
    work: impl FnOnce() -> R,
) -> R {
    let lookup = identity.scope.as_ref().and_then(agent_id).map(|id| {
        let id = id.to_owned();
        let app = ctx.app();
        move |deadline| fleet_display_name(app.subc_connection_file()?, &id, deadline)
    });
    aft_tools::commands::document_author::with_lookup(lookup, work)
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
