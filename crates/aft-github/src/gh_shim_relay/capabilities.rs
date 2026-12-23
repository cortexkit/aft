use super::*;
use crate::gh_shim::{live_owners::LiveOwners, vocabulary};
use std::sync::{Mutex, Weak};
use subc_client_rs::{CallOptions, CloseRouteOptions, SubcConsumer};

/// Marks the relay's own refusal of a read that no vocabulary rule covers. The
/// provider uses the same error code when both sides know the action but hold
/// different definitions of it, and only the first case is about the path.
pub(crate) const REASON_NO_MATCHING_READ: &str = "no_matching_read";
pub(super) const ACTION_DIGEST_CAPABILITY: &str = "plexus:github.action-digest/v1";
pub(crate) const ACTION_DIGEST_UNSUPPORTED: &str = "action_digest_unsupported";
pub(super) const REASON_CAPABILITY_ABSENT: &str = "capability_absent";
pub(super) const REASON_NO_VOCABULARY_ACTION: &str = "no_vocabulary_action";
pub(super) const REASON_UNSUPPORTED_ACTION: &str = "unsupported_action";
pub(super) const REASON_PROVIDER_REJECTED: &str = "provider_rejected";
pub(super) const REASON_DESCRIBE_UNAVAILABLE: &str = "describe_unavailable";
pub(super) const DESCRIBE: &[u8] = br#"{"name":"role.describe","arguments":{}}"#;
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
/// The client shares one route per session name, and whoever is answered first
/// closes it. Each caller that may ask for a description at the same time as
/// another therefore has a name of its own.
pub(super) const PROBE_SESSION: &str = "write-capabilities";
pub(super) const CATALOG_WATCH_SESSION: &str = "live-owners-catalog";
pub(super) const SHELL_START_SESSION: &str = "live-owners-start";

#[derive(Default)]
struct Discovery {
    consumer: Weak<SubcConsumer>,
    action_digest: bool,
    generation: u64,
}

pub(super) struct WriteCapabilities {
    discovery: Mutex<Discovery>,
    /// The same description also says who decides a repository's owner.
    owners: Arc<LiveOwners>,
}

#[cfg(test)]
impl Default for WriteCapabilities {
    fn default() -> Self {
        Self::new(crate::gh_shim::live_owners::for_root(std::path::Path::new(
            "/nonexistent/aft-gh-owners-test",
        )))
    }
}

/// The action-digest send gate's decision for one call. `Sent` carries the
/// 12-hex prefix of the digest actually added to the wire body; the full
/// digest is a hash of the vocabulary action, so the prefix is safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ActionDigestOutcome {
    Sent { prefix: String },
    Omitted { reason: &'static str },
}

impl ActionDigestOutcome {
    fn sent(digest: &str) -> Self {
        Self::Sent {
            prefix: digest.get(..12).unwrap_or(digest).to_string(),
        }
    }

    fn omitted_capability_absent() -> Self {
        Self::Omitted {
            reason: REASON_CAPABILITY_ABSENT,
        }
    }

    fn omitted_no_vocabulary_action() -> Self {
        Self::Omitted {
            reason: REASON_NO_VOCABULARY_ACTION,
        }
    }

    fn log_fragment(&self) -> String {
        match self {
            Self::Sent { prefix } => format!("action_digest=sent prefix={prefix}"),
            Self::Omitted { reason } => format!("action_digest=omitted reason={reason}"),
        }
    }
}

impl WriteCapabilities {
    pub(super) fn new(owners: Arc<LiveOwners>) -> Self {
        Self {
            discovery: Mutex::default(),
            owners,
        }
    }

    pub(super) fn owners(&self) -> &Arc<LiveOwners> {
        &self.owners
    }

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
            .discovery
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
                .discovery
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
            let number = cache.owners.describe_started();
            let described = describe(&consumer, PROBE_SESSION).await;
            let enabled = match &described {
                Ok(description) => advertises(description, ACTION_DIGEST_CAPABILITY),
                Err(error) => {
                    crate::slog_warn!(
                        "gh_shim relay: plexus role.describe failed ({error}); using legacy writes"
                    );
                    false
                }
            };
            {
                let mut state = cache
                    .discovery
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if state.consumer.ptr_eq(&connection) && state.generation == generation {
                    state.action_digest = enabled;
                }
            }
            live_owners::described(
                &cache.owners,
                &consumer,
                number,
                described.as_ref().ok(),
                live_owners::AfterDescribe::ReadList,
            )
            .await;
        }))
    }

    pub(super) fn prepare_write(
        &self,
        consumer: &Arc<SubcConsumer>,
        body: &mut Value,
    ) -> ActionDigestOutcome {
        // Only bot writes use this gate; other bodies (bindings reads,
        // github_read via the shared call path) report no vocabulary action
        // without logging, so each GitHub call logs exactly one decision.
        let op = body
            .pointer("/arguments/op")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        if op != "bot_request" {
            return ActionDigestOutcome::omitted_no_vocabulary_action();
        }
        let enabled = {
            let state = self
                .discovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.action_digest && state.consumer.ptr_eq(&Arc::downgrade(consumer))
        };
        let nonce_digest = body
            .pointer("/arguments/request_nonce")
            .and_then(Value::as_str)
            .filter(|nonce| !nonce.is_empty())
            .map(|nonce| blake3::hash(nonce.as_bytes()).to_hex().to_string())
            .unwrap_or_else(|| "-".to_string());
        let outcome = if !enabled {
            ActionDigestOutcome::omitted_capability_absent()
        } else if let Some(digest) = action_digest(body) {
            body["arguments"]["action_digest"] = json!(digest);
            ActionDigestOutcome::sent(digest)
        } else {
            ActionDigestOutcome::omitted_no_vocabulary_action()
        };
        // Log where the gate decides, not where the relay logs. A retried call
        // runs the gate again and logs again, which is the accurate record.
        crate::slog_info!(
            "gh_shim action_digest: op={} nonce_digest={} {}",
            op,
            nonce_digest,
            outcome.log_fragment()
        );
        outcome
    }

    /// The read send gate: add `action_digest` to a `github_read` tool-call
    /// body when the provider advertises the capability and the vocabulary
    /// maps the read to a digest. Logs where it decides and returns the
    /// decision; the caller must not recompute it separately.
    pub(super) fn prepare_read(body: &mut Value, description: &Value) -> ActionDigestOutcome {
        // Only github_read bodies use this gate; anything else reports no
        // vocabulary action without logging.
        if body.get("name").and_then(Value::as_str) != Some("github_read") {
            return ActionDigestOutcome::omitted_no_vocabulary_action();
        }
        // Action and repository match the existing `gh_shim relay` line for
        // this read, so the two lines join on those fields. The repository
        // uses the relay's `log_field` cut so long names match exactly.
        let action = body
            .pointer("/arguments/action")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let repository_raw = body
            .pointer("/arguments/repository")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let repository = super::log_field(repository_raw);
        let outcome = if !advertises(description, ACTION_DIGEST_CAPABILITY) {
            ActionDigestOutcome::omitted_capability_absent()
        } else {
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
        };
        crate::slog_info!(
            "gh_shim action_digest: op=github_read action={} repository={} {}",
            action,
            repository,
            outcome.log_fragment()
        );
        outcome
    }

    /// Log a read fallback send that omits the digest, with the same keys as
    /// the gate line so the retry joins it. Used when Service Connections
    /// rejects the digest (`provider_rejected`) and when `role.describe`
    /// fails and a legacy read is sent (`describe_unavailable`). Returns the
    /// omitted outcome.
    pub(super) fn log_read_fallback(body: &Value, reason: &'static str) -> ActionDigestOutcome {
        // Reads may be in tool-call (`arguments`) or bulk (`params`) shape.
        let args = body
            .get("arguments")
            .or_else(|| body.get("params"))
            .unwrap_or(&Value::Null);
        let action = args
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let repository_raw = args
            .get("repository")
            .and_then(Value::as_str)
            .unwrap_or("-");
        let repository = super::log_field(repository_raw);
        let outcome = ActionDigestOutcome::Omitted { reason };
        crate::slog_info!(
            "gh_shim action_digest: op=github_read action={} repository={} {}",
            action,
            repository,
            outcome.log_fragment()
        );
        outcome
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

pub(super) async fn describe(consumer: &SubcConsumer, session: &str) -> Result<Value, String> {
    let options = CallOptions {
        timeout: DISCOVERY_TIMEOUT,
        route_retry_deadline: DISCOVERY_TIMEOUT,
        ..Default::default()
    };
    description(request_on_own_route(consumer, session, DESCRIBE.to_vec(), options).await?)
}

/// Send one request to Service Connections on an unscoped route of its own.
/// The outer error means the route did not open.
pub(super) async fn request_on_own_route(
    consumer: &SubcConsumer,
    session: &str,
    body: Vec<u8>,
    options: CallOptions,
) -> Result<Result<Vec<u8>, subc_client_rs::CallError>, String> {
    let route = consumer
        .open_route(
            subc_protocol::RouteTarget::ToolProvider {
                module_id: PLEXUS_MODULE_ID.into(),
            },
            subc_protocol::BindIdentity::new("aft-gh-relay", session),
            options.clone(),
        )
        .await
        .map_err(|error| error.to_string())?;
    let result = consumer.request(&route, body, options).await;
    let _ = tokio::time::timeout(
        RELAY_CLEANUP_TIMEOUT,
        consumer.close_handle(&route, CloseRouteOptions::default()),
    )
    .await;
    Ok(result)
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
