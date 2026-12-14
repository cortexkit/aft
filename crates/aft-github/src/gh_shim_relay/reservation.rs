use super::*;
use crate::gh_shim_speech::partner::{QueuedBotResponse, QueuedResponseError, ReservedBotRequest};
use crate::gh_shim_speech::{Code, Refusal};
use subc_client_rs::consumer::RequestBody;

struct LeasePayload {
    consumer: Arc<subc_client_rs::SubcConsumer>,
    leases: Arc<RouteLeases>,
    key: String,
    _operation: tokio::sync::OwnedSemaphorePermit,
}

struct ReservedLease {
    payload: Option<LeasePayload>,
    runtime: tokio::runtime::Handle,
}

impl Drop for ReservedLease {
    fn drop(&mut self) {
        if let Some(payload) = self.payload.take() {
            // Cleanup owns the acquired lease independently of the caller. A
            // canceled reply cannot interrupt registration or release bookkeeping.
            let _ = self.runtime.spawn(async move {
                let _operation = payload._operation;
                payload
                    .leases
                    .release(&payload.key, &payload.consumer)
                    .await;
            });
        }
    }
}

async fn clear_failed_slot(
    slot: &Arc<tokio::sync::Mutex<Option<Arc<subc_client_rs::SubcConsumer>>>>,
    failed: &Arc<subc_client_rs::SubcConsumer>,
) {
    let mut current = slot.lock().await;
    if current
        .as_ref()
        .is_some_and(|consumer| Arc::ptr_eq(consumer, failed))
    {
        *current = None;
    }
}

fn unavailable(reason: &str) -> Refusal {
    Refusal::new(Code::AuthorityUnavailable, reason)
}

fn unreachable(reason: &str) -> Refusal {
    let mut refusal = unavailable(reason);
    refusal.retry_before_send = true;
    refusal
}

fn opening_refusal(error: TransportError, expected: &ScopeSelector) -> Refusal {
    match error {
        TransportError::ScopeEnded { selector, .. } if &selector == expected => {
            Refusal::new(Code::ScopeEnded, "ended")
        }
        TransportError::ScopeEnded { .. } => Refusal::new(Code::ScopeUnknown, "unverifiable"),
        TransportError::Refused { code, .. } | TransportError::RefusedRetryable { code, .. } => {
            if code.starts_with("scope_") {
                Refusal::new(Code::ScopeUnknown, code)
            } else {
                unavailable(&code)
            }
        }
        TransportError::Unavailable(_)
        | TransportError::UnavailableNoRetry(_)
        | TransportError::OutcomeUnknown(_) => unavailable("relay_unavailable"),
    }
}

impl SubcRelayTransport {
    pub(super) async fn reserve_scoped(
        &self,
        _project: &str,
        session: &str,
        scope: &ScopeStamp,
        mut body: Value,
        deadline: tokio::time::Instant,
    ) -> (Result<ReservedBotRequest, Refusal>, ActionDigestOutcome) {
        let consumer = match tokio::time::timeout_at(deadline, self.consumer()).await {
            Ok(Ok(consumer)) => consumer,
            Ok(Err(error)) => {
                let refusal = if error.unreachable_before_send() {
                    unreachable("relay_unavailable")
                } else {
                    unavailable("relay_unavailable")
                };
                return (Err(refusal), ActionDigestOutcome::omitted_not_sent());
            }
            Err(_) => {
                return (
                    Err(unavailable("reservation_timeout")),
                    ActionDigestOutcome::omitted_not_sent(),
                );
            }
        };
        // Only the wire body changes; BotRequest's receipt data stays intact.
        // The returned outcome is the real send-gate decision for the relay log.
        let digest_outcome = self.write_capabilities.prepare_write(&consumer, &mut body);
        let bytes = match serde_json::to_vec(&body) {
            Ok(bytes) => bytes,
            Err(_) => {
                return (
                    Err(Refusal::new(Code::PolicyDenied, "payload_denied")),
                    digest_outcome,
                );
            }
        };
        let body = match RequestBody::new(bytes) {
            Ok(body) => body,
            Err(_) => {
                return (
                    Err(Refusal::new(Code::PolicyDenied, "payload_denied")),
                    digest_outcome,
                );
            }
        };
        let target = subc_protocol::RouteTarget::ToolProvider {
            module_id: PLEXUS_MODULE_ID.into(),
        };
        let identity = subc_protocol::BindIdentity::new("aft-gh-relay", session.to_string());
        let selector = scope_selector(scope);
        let key = match route_lease_key(&consumer, &target, &identity, Some(&selector)) {
            Ok(key) => key,
            Err(_) => {
                return (
                    Err(crate::gh_shim_speech::snapshot_invalid(
                        "gh_shim_relay::reserve_scoped",
                        "route_lease_key_encoding",
                        json!({"session_id": session, "scope_epoch": scope.scope_epoch}),
                    )),
                    digest_outcome,
                );
            }
        };
        let operation = match RELAY_OPERATIONS.clone().try_acquire_owned() {
            Ok(operation) => operation,
            Err(_) => return (Err(unavailable("dispatch_queue_full")), digest_outcome),
        };
        if tokio::time::Instant::now() >= deadline {
            return (Err(unavailable("reservation_timeout")), digest_outcome);
        }
        let route_open_deadline = self.route_open_deadline;
        let reply_timeout = self.write_reply_timeout;
        let leases = self.leases.clone();
        let slot = self.consumer.clone();
        let (result, receiver) = tokio::sync::oneshot::channel();
        // This owner may open/register/reserve after its requester is dropped,
        // but never sends a mutation. Only the returned slot can do that in SQL.
        let _ = tokio::spawn(async move {
            leases.acquire(&key).await;
            let lease = ReservedLease {
                runtime: tokio::runtime::Handle::current(),
                payload: Some(LeasePayload {
                    consumer: consumer.clone(),
                    leases: leases.clone(),
                    key: key.clone(),
                    _operation: operation,
                }),
            };
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if result.is_closed() || remaining.is_zero() {
                let _ = result.send(Err(unavailable("reservation_timeout")));
                return;
            }
            let open_limit = route_open_deadline.unwrap_or(remaining).min(remaining);
            let options = subc_client_rs::CallOptions {
                timeout: open_limit,
                route_retry_deadline: open_limit.min(PRE_SEND_ROUTE_RETRY_TIMEOUT),
                ..Default::default()
            };
            let route = match consumer
                .open_route_scoped(target, identity, selector.clone(), options.clone())
                .await
            {
                Ok(route) => route,
                Err(error) => {
                    let refusal = if let Some(error) = scope_open_refusal(&error, &selector) {
                        opening_refusal(error, &selector)
                    } else if let Some(body) = error.route_open_refusal() {
                        if plexus_unreachable_code(&body.code) {
                            unreachable("relay_unavailable")
                        } else {
                            unavailable("relay_unavailable")
                        }
                    } else if let subc_client_rs::CallError::Module(body) = error {
                        if plexus_unreachable_code(&body.code) {
                            unreachable(&body.code)
                        } else {
                            unavailable(&body.code)
                        }
                    } else {
                        clear_failed_slot(&slot, &consumer).await;
                        if tokio::time::Instant::now() >= deadline {
                            unavailable("reservation_timeout")
                        } else {
                            unreachable("relay_unavailable")
                        }
                    };
                    let _ = result.send(Err(refusal));
                    drop(lease);
                    return;
                }
            };
            leases.opened(&key, route.clone()).await;
            if result.is_closed() {
                drop(lease);
                return;
            }
            // SDK reservations use one absolute deadline for both admission and
            // reply, ignoring send's timeout option. Reserve through the latest
            // possible reply, but bound admission by the preflight deadline.
            let reservation = match tokio::time::timeout_at(
                deadline,
                consumer.reserve(&route, deadline + reply_timeout),
            )
            .await
            {
                Ok(Ok(reservation)) => reservation,
                _ => {
                    clear_failed_slot(&slot, &consumer).await;
                    let _ = result.send(Err(if tokio::time::Instant::now() >= deadline {
                        unavailable("reservation_timeout")
                    } else {
                        unreachable("route_closed")
                    }));
                    drop(lease);
                    return;
                }
            };
            let reserved = ReservedBotRequest::new(move || {
                if tokio::time::Instant::now() >= deadline {
                    return Err(unavailable("reservation_timeout"));
                }
                // SDK 0.32.7 synchronously consumes a pre-reserved writer slot.
                // No socket await or spawned send can escape the final DB gate.
                let reply_deadline = tokio::time::Instant::now() + reply_timeout;
                let (_correlation, pending) = reservation.send(body, options);
                Ok(QueuedBotResponse::new(async move {
                    let _lease = lease;
                    let response = match tokio::time::timeout_at(reply_deadline, pending).await {
                        Ok(response) => response,
                        Err(_) => {
                            clear_failed_slot(&slot, &consumer).await;
                            return Err(QueuedResponseError::Unknown("reply_timeout".into()));
                        }
                    };
                    match response.map_err(aft_base::protocol::preserve_module_call_error) {
                        Ok(bytes) => serde_json::from_slice(&bytes)
                            .map_err(|_| QueuedResponseError::Unknown("malformed_reply".into())),
                        Err(subc_client_rs::CallError::NotSent(_)) => {
                            clear_failed_slot(&slot, &consumer).await;
                            Err(QueuedResponseError::NotSent(unavailable(
                                if tokio::time::Instant::now() >= deadline {
                                    "reservation_timeout"
                                } else {
                                    "route_closed"
                                },
                            )))
                        }
                        Err(subc_client_rs::CallError::Module(error)) => Err(
                            QueuedResponseError::Unknown(format!("provider_error_{}", error.code)),
                        ),
                        Err(_) => {
                            clear_failed_slot(&slot, &consumer).await;
                            Err(QueuedResponseError::Unknown(
                                if tokio::time::Instant::now() >= deadline {
                                    "reply_timeout"
                                } else {
                                    "connection_lost"
                                }
                                .into(),
                            ))
                        }
                    }
                }))
            });
            // A dropped receiver drops an unsent SDK reservation and its lease.
            let _ = result.send(Ok(reserved));
        });
        // Bound the caller, not the owner of a possibly successful route open.
        // That owner must finish registration and cleanup even after timeout.
        // The digest outcome is the real gate decision even when the reserve fails.
        let digest_for_return = digest_outcome.clone();
        let result = match tokio::time::timeout_at(deadline, receiver).await {
            Ok(Ok(Ok(reserved))) => Ok(reserved),
            Ok(Ok(Err(refusal))) => Err(refusal),
            Ok(Err(_)) => Err(unavailable("relay_unavailable")),
            Err(_) => Err(unavailable("reservation_timeout")),
        };
        (result, digest_for_return)
    }
}
