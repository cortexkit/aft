use super::*;
use crate::gh_shim::vocabulary;
use std::sync::{Mutex, Weak};
use subc_client_rs::{CallOptions, CloseRouteOptions, SubcConsumer};

pub(super) const ACTION_DIGEST_CAPABILITY: &str = "plexus:github.action-digest/v1";
pub(crate) const ACTION_DIGEST_UNSUPPORTED: &str = "action_digest_unsupported";
pub(super) const DESCRIBE: &[u8] = br#"{"name":"role.describe","arguments":{}}"#;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Discovery {
    consumer: Weak<SubcConsumer>,
    action_digest: bool,
    generation: u64,
}

#[derive(Clone, Copy)]
pub(super) struct DigestDecoration(u64);

#[derive(Default)]
pub(super) struct WriteCapabilities(Mutex<Discovery>);

impl WriteCapabilities {
    /// Fetch metadata on an independent route. Writes use legacy bytes until
    /// a capability is known and never wait for the probe or its cleanup.
    pub(super) fn discover(
        self: &Arc<Self>,
        consumer: Arc<SubcConsumer>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.start_probe(consumer, None)
    }

    pub(super) fn refresh_rejected(
        self: &Arc<Self>,
        consumer: Arc<SubcConsumer>,
        decoration: DigestDecoration,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.start_probe(consumer, Some(decoration))
    }

    fn start_probe(
        self: &Arc<Self>,
        consumer: Arc<SubcConsumer>,
        rejected: Option<DigestDecoration>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let connection = Arc::downgrade(&consumer);
        let generation = {
            let mut state = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let same_connection = state.consumer.ptr_eq(&connection);
            let should_probe = match rejected {
                None => !same_connection,
                Some(rejected) => {
                    same_connection && state.generation == rejected.0 && state.action_digest
                }
            };
            if !should_probe {
                return None;
            }
            let generation = state.generation.wrapping_add(1);
            *state = Discovery {
                consumer: connection.clone(),
                action_digest: false,
                generation,
            };
            generation
        };
        let cache = Arc::clone(self);
        Some(tokio::spawn(async move {
            let enabled = match describe(&consumer).await {
                Ok(description) => advertises(&description, ACTION_DIGEST_CAPABILITY),
                Err(error) => {
                    crate::slog_warn!(
                        "gh_shim relay: plexus role.describe failed ({error}); using legacy writes"
                    );
                    false
                }
            };
            let mut state = cache
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.consumer.ptr_eq(&connection) && state.generation == generation {
                state.action_digest = enabled;
            }
        }))
    }

    pub(super) fn prepare_write(
        &self,
        consumer: &Arc<SubcConsumer>,
        body: &mut Value,
    ) -> Option<DigestDecoration> {
        let decoration = {
            let state = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (state.action_digest && state.consumer.ptr_eq(&Arc::downgrade(consumer)))
                .then_some(DigestDecoration(state.generation))
        }?;
        body["arguments"]["action_digest"] = json!(action_digest(body)?);
        Some(decoration)
    }
}

/// Retry only when the provider explicitly says it did not recognize the digest
/// field and sent nothing to GitHub. A generic invalid-parameters error proves neither.
pub(super) fn unknown_digest_field(
    _reply: &Result<impl AsRef<[u8]>, subc_client_rs::CallError>,
) -> Option<Value> {
    None
}

async fn describe(consumer: &SubcConsumer) -> Result<Value, String> {
    let options = CallOptions {
        timeout: DISCOVERY_TIMEOUT,
        route_retry_deadline: DISCOVERY_TIMEOUT,
        ..Default::default()
    };
    let route = consumer
        .open_route(
            subc_protocol::RouteTarget::ToolProvider {
                module_id: PLEXUS_MODULE_ID.into(),
            },
            subc_protocol::BindIdentity::new("aft-gh-relay", "write-capabilities"),
            options.clone(),
        )
        .await
        .map_err(|error| error.to_string())?;
    let result = description(consumer.request(&route, DESCRIBE.to_vec(), options).await);
    let _ = tokio::time::timeout(
        RELAY_CLEANUP_TIMEOUT,
        consumer.close_handle(&route, CloseRouteOptions::default()),
    )
    .await;
    result
}

pub(super) fn description(
    reply: Result<Vec<u8>, subc_client_rs::CallError>,
) -> Result<Value, String> {
    let bytes = match reply.map_err(aft_base::protocol::preserve_module_call_error) {
        Ok(bytes) => bytes,
        Err(subc_client_rs::CallError::Module(body)) => {
            return Err(format!("refused: {}", body.code))
        }
        Err(error) => return Err(error.to_string()),
    };
    serde_json::from_slice(&bytes).map_err(|_| "the reply was not JSON".to_string())
}

fn action_digest(body: &Value) -> Option<&'static str> {
    if body.pointer("/arguments/op").and_then(Value::as_str) == Some("bot_request") {
        vocabulary::write_digest(body.pointer("/arguments/request")?)
    } else {
        None
    }
}

pub(super) fn advertises(description: &Value, capability: &str) -> bool {
    description["capabilities"]
        .as_array()
        .is_some_and(|capabilities| capabilities.iter().any(|value| value == capability))
}

pub(super) fn advertises_read_bulk(description: &Value) -> bool {
    advertises(description, READ_BULK_CAPABILITY)
        || description["majors"].as_array().is_some_and(|majors| {
            majors.iter().any(|major| {
                major["version"] == "tool-provider/v1"
                    && major["ops"]
                        .as_array()
                        .is_some_and(|ops| ops.iter().any(|value| value == READ_BULK_OPERATION))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_mismatch_and_uncertain_transmission_never_allow_a_legacy_retry() {
        for error in [
            json!({"code": ACTION_DIGEST_UNSUPPORTED, "field": "action_digest", "transmission": "not_sent"}),
            json!({"code": "invalid_params", "field": "action_digest"}),
            json!({"code": "invalid_params", "field": "action_digest", "transmission": "unknown"}),
        ] {
            let reply = Ok(serde_json::to_vec(&json!({"error": error})).unwrap());
            assert!(unknown_digest_field(&reply).is_none());
        }
    }
}
