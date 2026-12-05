use super::*;

fn stamp(epoch: u64) -> ScopeStamp {
    serde_json::from_value(json!({
        "owner":{"kind":"reserved", "module_id":"callosum"},
        "ref":"remote-session", "kind":"federated", "scope_epoch":epoch,
        "owner_authorized":true,
        "attributes":{"federated":{
            "peer_class":"computer", "peer_fingerprint":"a".repeat(32),
            "peer_box_id":"b".repeat(32), "peer_name":"Computer A", "pairing_id":"pairing-A",
            "origin_principal":{"kind":"reserved", "module_id":"llm-runner"},
            "project":{"project_id":"project", "root_key":{"kind":"label", "key":"root"}},
            "remote_claim":{"kind":"agent", "agent_id":"agent"}
        }}
    }))
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn detached_unused_remote_epochs_start_no_probes() {
    let (mut tracker, _pending, _frames) = test_tracker();
    for epoch in 1..=100 {
        tracker.enroll(&stamp(epoch));
    }
    assert_eq!(tracker.probes.len(), 0);
    assert_eq!(tracker.owners.len(), 1, "keep the pairing collision fence");
}

#[tokio::test(start_paused = true)]
async fn retained_remote_epochs_share_one_probe_and_confirmed_end() {
    use subc_protocol::scope::ScopeStatus;
    let (mut tracker, pending, mut frames) = test_tracker();
    let first = tracker.begin_work(&stamp(1));
    let frame = frames.recv().await.unwrap();
    test_answer(&pending, &frame, ScopeStatus::Live, Some(1));
    assert!(first.wait_for_live().await);
    let second = tracker.begin_work(&stamp(2));
    assert_eq!(tracker.probes.len(), 1);
    let frame = frames.recv().await.unwrap();
    test_answer(&pending, &frame, ScopeStatus::Live, Some(2));
    assert!(second.wait_for_live().await);
    assert!(frames.try_recv().is_err());
    tokio::time::advance(tracker.interval).await;
    let frame = frames.recv().await.unwrap();
    test_answer(&pending, &frame, ScopeStatus::Ended, None);
    let epochs: HashSet<_> = [
        tracker.next().await.scope_epoch,
        tracker.next().await.scope_epoch,
    ]
    .into_iter()
    .collect();
    assert_eq!(epochs, HashSet::from([1, 2]));
    assert!(first.ended() && second.ended());
}

#[tokio::test(start_paused = true)]
async fn evicted_remote_end_requires_fresh_live_proof_and_keeps_pairing_fence() {
    use subc_protocol::scope::ScopeStatus;
    let (mut tracker, pending, mut frames) = test_tracker();
    let ended = stamp(1);
    tracker.enroll(&ended);
    tracker.finish_confirmed_end(&ended);
    assert!(tracker.begin_work(&ended).ended());
    tokio::time::advance(COMPLETED_END_TTL).await;
    let mut collision = ended.clone();
    collision.attributes.federated.as_mut().unwrap().pairing_id = "other".into();
    tracker.enroll(&collision);
    assert!(!tracker.begin_work(&collision).can_ask());
    assert_eq!(tracker.owners[&selector(&ended)], "pairing-A");
    assert_eq!(tracker.probes.len(), 0);

    let cold = tracker.begin_work(&ended);
    let frame = frames.recv().await.unwrap();
    test_answer(&pending, &frame, ScopeStatus::Ended, None);
    assert!(!cold.wait_for_live().await);
    assert!(cold.ended());
    let notice = tracker.next().await;
    tracker.finish_confirmed_end(&notice);
    tokio::time::advance(COMPLETED_END_TTL).await;
    let live = tracker.begin_work(&ended);
    let frame = frames.recv().await.unwrap();
    test_answer(&pending, &frame, ScopeStatus::Live, Some(1));
    assert!(live.wait_for_live().await);
}
