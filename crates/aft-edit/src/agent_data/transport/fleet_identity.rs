use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Instant;

use cortexkit_project_identity::Request;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use subc_protocol::BindIdentity;

use super::{EntorhinalRegistry, ModuleTransport};

static FLEET: Mutex<Fleet> = Mutex::new(Fleet { snapshot: None });

/// Refresh the fleet identity snapshot on the existing Entorhinal route.
/// Failure is not evidence that a name cached earlier is still current.
#[doc(hidden)]
pub fn fleet_display_name(
    connection_file: PathBuf,
    agent_id: &str,
    deadline: Instant,
) -> Option<String> {
    // The lock keeps older replies from overwriting newer snapshots, and waiting
    // for another edit's lookup is part of this edit's deadline.
    let mut fleet = FLEET.try_lock_until(deadline)?;
    fleet.lookup(agent_id, |params| {
        let transport = ModuleTransport::entorhinal(
            connection_file,
            BindIdentity::new("aft", "aft-word-edit-author"),
        );
        let body = serde_json::to_vec(&Request::new("agent.fleet_identity", params)).ok()?;
        ModuleTransport::before(deadline, move |time| async move {
            decode(transport.request_async(body, time).await.ok()?)
        })?
    })
}

#[derive(Serialize)]
struct Params<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<&'a str>,
}

#[derive(Deserialize)]
struct Reply {
    token: String,
    unchanged: bool,
    agents: Option<Vec<Agent>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Agent {
    agent_id: String,
    display_name: String,
}

#[derive(Default)]
struct Fleet {
    snapshot: Option<Snapshot>,
}

struct Snapshot {
    token: String,
    names: HashMap<String, String>,
}

enum Update {
    Unchanged(String),
    Replace(Snapshot),
}

fn decode(value: serde_json::Value) -> Option<Update> {
    let reply: Reply = EntorhinalRegistry::decode(value).ok()?;
    if reply.unchanged && reply.agents.is_none() {
        Some(Update::Unchanged(reply.token))
    } else if !reply.unchanged {
        Some(Update::Replace(Snapshot {
            token: reply.token,
            names: reply
                .agents?
                .into_iter()
                .map(|agent| (agent.agent_id, agent.display_name))
                .collect(),
        }))
    } else {
        None
    }
}

impl Fleet {
    fn lookup(
        &mut self,
        agent_id: &str,
        read: impl FnOnce(Params<'_>) -> Option<Update>,
    ) -> Option<String> {
        let token = self.snapshot.as_ref().map(|fleet| fleet.token.as_str());
        match read(Params { token })? {
            Update::Unchanged(reply_token) if token == Some(reply_token.as_str()) => {}
            Update::Unchanged(_) => return None,
            Update::Replace(snapshot) => self.snapshot = Some(snapshot),
        }
        self.snapshot.as_ref()?.names.get(agent_id).cloned()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::{json, Value};

    use super::*;

    const ADA: &str = "agent_0000000000000001";
    const TOKEN: &str = "0123456789abcdef:6";

    #[test]
    fn fleet_identity_accepts_all_recorded_operations() {
        let rows: Vec<Value> =
            serde_json::from_str(include_str!("../../../tests/fixtures/fleet-identity.json"))
                .unwrap();
        assert_eq!(rows.len(), 3);
        let mut fleet = Fleet::default();
        for (row, want) in rows.iter().zip([Some("Ada"), Some("Ada"), None]) {
            assert_eq!(row["op"], "agent.fleet_identity");
            let actual = if row["request"].get("unknown").is_some() {
                assert!(
                    decode(row["reply"].clone()).is_none(),
                    "a refusal is not an update"
                );
                None
            } else {
                fleet.lookup(ADA, |params| {
                    assert_eq!(serde_json::to_value(params).unwrap(), row["request"]);
                    decode(row["reply"].clone())
                })
            };
            assert_eq!(actual.as_deref(), want);
        }
        let names = &fleet.snapshot.unwrap().names;
        assert_eq!(names.len(), 3);
        assert_eq!(names["agent_0000000000000002"], "Lin");
        assert_eq!(names["agent_0000000000000003"], "Sam");
    }

    #[test]
    fn fleet_identity_revalidates_renames_and_retirement() {
        let mut fleet = Fleet::default();
        for (previous, token, agents, expected) in [
            (
                None,
                TOKEN,
                json!([{"agentId":ADA,"displayName":"Ada"}]),
                Some("Ada"),
            ),
            (
                Some(TOKEN),
                "0123456789abcdef:7",
                json!([{"agentId":ADA,"displayName":"Nova"}]),
                Some("Nova"),
            ),
            (
                Some("0123456789abcdef:7"),
                "0123456789abcdef:8",
                json!([]),
                None,
            ),
        ] {
            let actual = fleet.lookup(ADA, |params| {
                assert_eq!(params.token, previous);
                decode(json!({"result":{"token":token,"unchanged":false,"agents":agents}}))
            });
            assert_eq!(actual.as_deref(), expected);
            assert_eq!(
                fleet.lookup(ADA, |_| None),
                None,
                "failure must not reuse a stale name"
            );
        }
    }

    #[test]
    fn fleet_identity_transport_bounds_an_unanswered_request() {
        let start = Instant::now();
        let result = ModuleTransport::before(start + Duration::from_millis(100), |_| {
            std::future::pending::<()>()
        });
        assert_eq!(result, None);
        assert!(start.elapsed() < Duration::from_secs(1));
    }
}
