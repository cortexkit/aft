use super::*;
use crate::gh_shim::vocabulary;
use std::sync::{Mutex, Weak};
use subc_client_rs::{CallOptions, CloseRouteOptions, SubcConsumer};

pub(super) const ACTION_DIGEST_CAPABILITY: &str = "plexus:github.action-digest/v1";
pub(crate) const ACTION_DIGEST_UNSUPPORTED: &str = "action_digest_unsupported";
pub(crate) const REASON_CAPABILITY_ABSENT: &str = "capability_absent";
pub(crate) const REASON_NO_VOCABULARY_ACTION: &str = "no_vocabulary_action";
pub(crate) const REASON_UNSUPPORTED_ACTION: &str = "unsupported_action";
pub(crate) const REASON_NOT_SENT: &str = "not_sent";
pub(crate) const REASON_NOT_APPLICABLE: &str = "not_applicable";
pub(crate) const REASON_PROVIDER_REJECTED: &str = "provider_rejected";
pub(super) const DESCRIBE: &[u8] = br#"{"name":"role.describe","arguments":{}}"#;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Discovery {
    consumer: Weak<SubcConsumer>,
    action_digest: bool,
    generation: u64,
}

#[derive(Default)]
pub(super) struct WriteCapabilities(Mutex<Discovery>);

/// The outcome of the action-digest send gate for one call, for the relay
/// log. `Sent` carries the 12-hex prefix of the digest that was actually
/// added to the wire body; the full digest is a hash of the vocabulary
/// action, so the prefix is safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ActionDigestOutcome {
    Sent { prefix: String },
    Omitted { reason: &'static str },
}

impl ActionDigestOutcome {
    pub fn sent(digest: &str) -> Self {
        Self::Sent {
            prefix: digest.get(..12).unwrap_or(digest).to_string(),
        }
    }

    pub fn omitted_capability_absent() -> Self {
        Self::Omitted {
            reason: REASON_CAPABILITY_ABSENT,
        }
    }

    pub fn omitted_no_vocabulary_action() -> Self {
        Self::Omitted {
            reason: REASON_NO_VOCABULARY_ACTION,
        }
    }

    pub fn omitted_not_sent() -> Self {
        Self::Omitted {
            reason: REASON_NOT_SENT,
        }
    }

    pub fn omitted_not_applicable() -> Self {
        Self::Omitted {
            reason: REASON_NOT_APPLICABLE,
        }
    }

    /// The relay log fragment for this outcome, e.g.
    /// `action_digest=sent prefix=abc123...` or
    /// `action_digest=omitted reason=capability_absent`.
    pub fn log_field(&self) -> String {
        match self {
            Self::Sent { prefix } => format!("action_digest=sent prefix={prefix}"),
            Self::Omitted { reason } => format!("action_digest=omitted reason={reason}"),
        }
    }
}

impl WriteCapabilities {
    /// Fetch metadata on an independent route. Writes use legacy bytes until
    /// a capability is known and never wait for the probe or its cleanup.
    pub(super) fn discover(
        self: &Arc<Self>,
        consumer: Arc<SubcConsumer>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        self.start_probe(consumer, None)
    }

    pub(super) fn generation(&self, consumer: &Arc<SubcConsumer>) -> Option<u64> {
        let state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state
            .consumer
            .ptr_eq(&Arc::downgrade(consumer))
            .then_some(state.generation)
    }

    pub(super) fn refresh(self: &Arc<Self>, consumer: Arc<SubcConsumer>, generation: u64) {
        let _ = self.start_probe(consumer, Some(generation));
    }

    fn start_probe(
        self: &Arc<Self>,
        consumer: Arc<SubcConsumer>,
        refresh: Option<u64>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let connection = Arc::downgrade(&consumer);
        let generation = {
            let mut state = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let same_connection = state.consumer.ptr_eq(&connection);
            let should_probe = match refresh {
                None => !same_connection,
                // A read that rejects action_digest can arrive after the
                // connection changed or another read refreshed capabilities.
                Some(generation) => same_connection && state.generation == generation,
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
    ) -> ActionDigestOutcome {
        let enabled = {
            let state = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.action_digest && state.consumer.ptr_eq(&Arc::downgrade(consumer))
        };
        if !enabled {
            return ActionDigestOutcome::omitted_capability_absent();
        }
        if let Some(digest) = action_digest(body) {
            body["arguments"]["action_digest"] = json!(digest);
            ActionDigestOutcome::sent(digest)
        } else {
            ActionDigestOutcome::omitted_no_vocabulary_action()
        }
    }

    /// The read send gate: add `action_digest` to a `github_read` tool-call
    /// body when the provider advertises the capability and the vocabulary
    /// maps the read to a digest. Returns the real decision the gate made,
    /// for the relay log; the caller must not recompute it separately.
    pub(super) fn prepare_read(body: &mut Value, description: &Value) -> ActionDigestOutcome {
        if !advertises(description, ACTION_DIGEST_CAPABILITY) {
            return ActionDigestOutcome::omitted_capability_absent();
        }
        match crate::gh_shim::vocabulary::read_request_digest(&body["arguments"]) {
            Ok(Some(digest)) => {
                body["arguments"]["action_digest"] = json!(digest);
                ActionDigestOutcome::sent(digest)
            }
            Ok(None) => ActionDigestOutcome::omitted_no_vocabulary_action(),
            Err(()) => ActionDigestOutcome::Omitted {
                reason: REASON_UNSUPPORTED_ACTION,
            },
        }
    }
}

pub(super) fn rejected_read_digest(reply: &Value) -> bool {
    let reply = facade_reply(reply);
    let error = &reply["error"];
    reply.get("result").is_none()
        && reply.get("isError").is_none_or(|value| value == true)
        && error["code"] == "invalid_request"
        && error["transmission"] == "not_sent"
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
