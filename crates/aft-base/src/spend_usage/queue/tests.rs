use super::*;
use crate::spend_usage::{Owner, Provider, WorkClass};
use serde_json::json;

fn spend_usage_event() -> Event {
    let endpoint = url::Url::parse("https://api.openai.com/v1/embeddings").unwrap();
    let owner = Owner {
        agent_id: Some("head-a".into()),
        project_id: Some("project-b".into()),
    };
    let mut event = Provider::from_endpoint(
        &endpoint,
        "configured-model",
        Some("apikey:openai"),
        WorkClass::Embedding,
    )
    .unwrap()
    .begin(owner)
    .unwrap();
    event.producer_ref = "aft:recorded-ref".into();
    event.occurred_at_ms = 1767268928000;
    event
}

#[test]
fn spend_usage_wire_body_matches_golden_and_omits_unknown_quantity() {
    let mut event = spend_usage_event();
    event.measurements[0].quantity_units = Some(12);
    event.measurements[0].quantity_exponent = Some(0);
    assert_eq!(request_body(&event), br#"{"method":"spend.event.ingest","params":{"account_ref":"apikey:openai","auth_selection":"apikey:openai","measurements":[{"kind":"billed","quantity_exponent":0,"quantity_units":12,"role":"input","source":"provider","unit":"token"}],"model":"configured-model","occurred_at_ms":1767268928000,"owner":{"agent_id":"head-a","project_id":"project-b"},"producer":"aft","producer_ref":"aft:recorded-ref","provider":"openai","work_class":"embedding"}}"#);

    event.measurements[0].quantity_units = None;
    event.measurements[0].quantity_exponent = None;
    event.owner = Owner::default();
    let request: Value = serde_json::from_slice(&request_body(&event)).unwrap();
    assert_eq!(
        request["params"]["measurements"][0],
        json!({
            "kind": "billed", "role": "input", "source": "provider", "unit": "token",
        })
    );
    assert!(request["params"].get("owner").is_none());
    // The Spending Tracker values each call from the vault's record for the
    // paying sign-in, so the producer must not claim a charge basis at all.
    assert!(request["params"].get("charge_basis").is_none());
}

#[test]
fn spend_usage_key_outside_the_vault_sends_no_credential_fields() {
    let endpoint = url::Url::parse("https://api.openai.com/v1/embeddings").unwrap();
    let event = Provider::from_endpoint(&endpoint, "model", None, WorkClass::Embedding)
        .unwrap()
        .begin(Owner::default())
        .unwrap();
    let request: Value = serde_json::from_slice(&request_body(&event)).unwrap();
    assert!(request["params"].get("account_ref").is_none());
    assert!(request["params"].get("auth_selection").is_none());
}

#[test]
fn spend_usage_rerank_wire_body_matches_golden() {
    let endpoint = url::Url::parse("https://api.voyageai.com/v1/rerank").unwrap();
    let owner = Owner {
        agent_id: Some("fixture-agent".into()),
        project_id: None,
    };
    let mut event = Provider::from_endpoint(
        &endpoint,
        "configured-model",
        Some("apikey:voyage"),
        WorkClass::Rerank,
    )
    .unwrap()
    .begin(owner)
    .unwrap();
    event.producer_ref = "aft:recorded-ref".into();
    event.occurred_at_ms = 1767268928000;
    event.measurements[0].quantity_units = Some(42);
    event.measurements[0].quantity_exponent = Some(0);
    assert_eq!(request_body(&event), br#"{"method":"spend.event.ingest","params":{"account_ref":"apikey:voyage","auth_selection":"apikey:voyage","measurements":[{"kind":"billed","quantity_exponent":0,"quantity_units":42,"role":"input","source":"provider","unit":"token"}],"model":"configured-model","occurred_at_ms":1767268928000,"owner":{"agent_id":"fixture-agent"},"producer":"aft","producer_ref":"aft:recorded-ref","provider":"voyage","work_class":"rerank"}}"#);
}

#[test]
fn spend_usage_queue_evicts_oldest_and_counts_failed_inflight_drop() {
    let queue = Queue::new(2);
    for id in ["first", "second", "third"] {
        let mut event = spend_usage_event();
        event.producer_ref = id.into();
        queue.push(event);
    }
    assert_eq!(queue.dropped.load(Relaxed), 1);
    let second = queue.pop().unwrap();
    assert_eq!(second.producer_ref, "second");
    let mut fourth = spend_usage_event();
    fourth.producer_ref = "fourth".into();
    queue.push(fourth);
    queue.requeue(second);
    assert_eq!(queue.dropped.load(Relaxed), 2);
    assert_eq!(queue.pop().unwrap().producer_ref, "third");
    assert_eq!(queue.pop().unwrap().producer_ref, "fourth");
    assert!(queue.pop().is_none());
}

#[tokio::test(start_paused = true)]
async fn spend_usage_retry_preserves_bytes_and_waits_for_backoff() {
    struct Stub(
        tokio::sync::mpsc::UnboundedSender<(tokio::time::Instant, Vec<u8>)>,
        bool,
    );
    impl Route for Stub {
        async fn push(&mut self, body: Vec<u8>) -> Delivery {
            self.0.send((tokio::time::Instant::now(), body)).unwrap();
            if std::mem::replace(&mut self.1, true) {
                Delivery::Sent
            } else {
                Delivery::Retry
            }
        }
    }
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let queue = Arc::new(Queue::new(2));
    queue.push(spend_usage_event());
    let task = tokio::spawn(drive(queue.clone(), Stub(tx, false), INITIAL_BACKOFF));
    let (first_at, first) = rx.recv().await.unwrap();
    let (second_at, second) = rx.recv().await.unwrap();
    assert_eq!(first, second);
    assert_eq!(second_at - first_at, INITIAL_BACKOFF);
    assert_eq!(queue.sent.load(Relaxed), 1);
    assert_eq!(queue.failed.load(Relaxed), 1);
    task.abort();
}

#[test]
fn spend_usage_reply_recognizes_recorded_duplicate_and_quarantine() {
    assert_eq!(classify_reply(br#"{"result":{"disposition":"recorded","event_id":"example-event","quarantine_evidence_written":0,"transitions_written":0,"waiting_for_target":false}}"#), Delivery::Sent);
    assert_eq!(
        classify_reply(br#"{"result":{"disposition":"exact_redelivery"}}"#),
        Delivery::Sent
    );
    assert_eq!(
        classify_reply(br#"{"result":{"disposition":"quarantined_redelivery"}}"#),
        Delivery::Quarantined
    );
    assert_eq!(
        classify_reply(br#"{"result":{}}"#),
        Delivery::Refused("invalid_reply".into())
    );
}

#[test]
fn spend_usage_retries_transport_but_not_explicit_module_refusals() {
    assert_eq!(
        classify_reply(br#"{"error":{"code":"caller_not_admitted"}}"#),
        Delivery::Refused("caller_not_admitted".into()),
    );
    assert_eq!(
        classify_code("malformed"),
        Delivery::Refused("malformed".into())
    );
    assert_eq!(classify_code(error_codes::MODULE_TIMEOUT), Delivery::Retry);
    assert_eq!(
        classify_code(error_codes::TARGET_UNAVAILABLE),
        Delivery::Retry
    );
}

#[tokio::test]
async fn the_spending_tracker_is_found_without_the_whole_module_list() {
    let module = |id: &str| {
        json!({"module_id":id, "state":"running", "control_ops":[], "roles":[{
            "role":"management_surface", "operations":[{"name":METHOD,"kind":"mutate"}],
            "config_schema":{}, "observability":[], "identity_scope":[]}]})
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("connection.json");
    let daemon =
        crate::subc_fake::ListDaemon::start(&path, vec![module("other"), module(MODULE_ID)]).await;
    let route = DaemonRoute { path, active: None };
    for older_daemon in [false, true] {
        if older_daemon {
            daemon.ignore_the_named_module();
        }
        assert!(route.connect().await.is_ok(), "older: {older_daemon}");
        assert_eq!(daemon.requests(), [Some(MODULE_ID.to_string())]);
        assert_eq!(
            daemon.opened().last().unwrap()["module_id"],
            MODULE_ID,
            "older: {older_daemon}"
        );
    }

    // The other module's operation doesn't count.
    daemon.publish(vec![module("other")]);
    assert!(matches!(route.connect().await, Err(Delivery::Retry)));
}
