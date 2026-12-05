use super::*;
use crate::subc::rich_ui::outbox::{ceilings, Identity, Outbox};
use cortexkit_role_tool_display::{canonical_body, DisplayKind, DisplayWrite};
use serde_json::json;
use subc_protocol::Principal;

fn admit(outbox: &mut Outbox, key: &str, kind: DisplayKind, now: Instant) -> String {
    assert!(outbox.admit(
        Identity {
            runner: Principal::Reserved {
                module_id: "runner".into()
            },
            call_key: key.into(),
            schema_pin: "pin:1".into(),
        },
        kind,
        json!({"durationMs":1,"outcome":"success"}),
        &ceilings(),
        now
    ));
    outbox.entries.back().unwrap().record_id.clone()
}

#[test]
fn display_read_has_exact_push_arguments_for_every_kind_and_is_readable_mid_push() {
    let now = Instant::now();
    for kind in [
        DisplayKind::Record,
        DisplayKind::Detail,
        DisplayKind::Completion,
    ] {
        let mut outbox = Outbox::new();
        let id = admit(&mut outbox, "call:1", kind, now);
        assert_eq!(id.len(), 64);
        assert!(id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
        let entry = outbox.pop_due(now).unwrap();
        assert!(
            outbox.entries.is_empty(),
            "push owns the entry outside the queue"
        );
        let pushed: serde_json::Value = serde_json::from_slice(&entry.frame).unwrap();
        let expected = canonical_body(pushed["arguments"].as_object().unwrap()).unwrap();
        let pulled = outbox.reads.read(&id, now).unwrap();
        assert_eq!(pulled, expected);
        let write: DisplayWrite = serde_json::from_slice(&pulled).unwrap();
        if write.kind == DisplayKind::Record {
            assert_eq!(
                id,
                "e378248bc2b0cea6dba1b30089c21b77e5de09acf83952b4871d8efa8af398da"
            );
        }
        cortexkit_role_tool_display::validate_write(&write, &ceilings()).unwrap();
        assert_eq!(
            cortexkit_role_tool_display::idempotency_key(
                &Principal::Reserved {
                    module_id: "aft".into()
                },
                &write,
            )
            .map(|bytes| {
                use sha2::Digest;
                format!("{:x}", sha2::Sha256::digest(bytes))
            })
            .unwrap(),
            id
        );
    }
}

#[test]
fn display_read_survives_success_for_ten_minutes_after_announcement_then_becomes_unknown() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    let id = admit(&mut outbox, "call:1", DisplayKind::Record, now);
    let _in_flight = outbox.pop_due(now).unwrap();
    outbox.reads.push_finished(&id, now);
    // A fast push may finish before the bus has acknowledged its wake.
    let announced = now + Duration::from_secs(30);
    outbox.reads.published(&id, true, announced);
    let boundary = announced + MIN_READ_WINDOW;
    assert!(outbox.reads.read(&id, boundary).is_some());
    assert!(outbox
        .reads
        .read(&id, boundary + Duration::from_nanos(1))
        .is_none());
    outbox.reads.prune(boundary + Duration::from_nanos(1));
    assert_eq!(outbox.reads.bytes, 0);
}

#[test]
fn display_read_outlives_the_minimum_while_push_is_live_but_not_expiry() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    let id = admit(&mut outbox, "long", DisplayKind::Record, now);
    outbox.reads.published(&id, true, now);
    assert!(outbox.reads.read(&id, now + MIN_READ_WINDOW * 2).is_some());
    assert!(outbox.reads.read(&id, now + super::super::EXPIRY).is_none());
}

#[test]
fn display_read_unannounced_entries_expire_even_if_push_is_live() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    let finished = admit(&mut outbox, "finished", DisplayKind::Record, now);
    let live = admit(&mut outbox, "live", DisplayKind::Record, now);
    let announced = admit(&mut outbox, "announced", DisplayKind::Record, now);
    outbox.reads.push_finished(&finished, now);
    let expiry = now + super::super::EXPIRY;
    let before_expiry = expiry - Duration::from_nanos(1);
    outbox.reads.published(&announced, true, before_expiry);
    assert!(outbox.reads.read(&finished, before_expiry).is_some());
    assert!(outbox.reads.read(&live, before_expiry).is_some());
    assert!(outbox.reads.read(&finished, expiry).is_none());
    assert!(outbox.reads.read(&live, expiry).is_none());
    assert!(outbox.reads.due(expiry).is_none());
    assert_eq!(outbox.reads.entries.len(), 1);
    assert!(outbox.reads.read(&announced, expiry).is_some());
}

#[test]
fn display_read_early_eviction_is_counted_for_count_and_byte_pressure() {
    let now = Instant::now();
    let before = crate::late_result_bus::health()["display_read_evicted_early"]
        .as_u64()
        .unwrap();
    for (count, weight) in [
        (super::super::MAX_CALLS * 3, 1),
        (2, super::super::MAX_BYTES / 2),
    ] {
        let mut cache = ReadCache::default();
        for index in 0..count {
            let at = now + Duration::from_nanos(index as u64);
            cache.insert(index.to_string(), b"{}".to_vec(), weight, at);
            cache.published(&index.to_string(), true, at);
        }
        cache.insert(
            "new".into(),
            b"{}".to_vec(),
            weight,
            now + Duration::from_secs(1),
        );
        assert!(cache.read("0", now + Duration::from_secs(1)).is_none());
        assert!(cache.bytes <= super::super::MAX_BYTES);
        assert!(cache.entries.len() <= super::super::MAX_CALLS * 3);
    }
    let after = crate::late_result_bus::health()["display_read_evicted_early"]
        .as_u64()
        .unwrap();
    assert!(after >= before + 2);
}

#[test]
fn display_read_rejected_admission_never_announces_and_missing_bus_never_blocks_push() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    assert!(outbox.reads.due(now).is_none());
    assert!(!outbox.admit(
        Identity {
            runner: Principal::Reserved {
                module_id: "runner".into()
            },
            call_key: "bad key".into(),
            schema_pin: "pin:1".into()
        },
        DisplayKind::Record,
        json!({}),
        &ceilings(),
        now
    ));
    assert!(outbox.reads.due(now).is_none());
    let id = admit(&mut outbox, "call:1", DisplayKind::Record, now);
    assert_eq!(outbox.reads.due(now), Some(id.clone()));
    outbox.reads.published(&id, false, now);
    assert!(outbox.reads.due(now).is_none());
    assert_eq!(
        outbox.reads.due(now + Duration::from_secs(1)),
        Some(id.clone())
    );
    assert!(
        outbox.pop_due(now).is_some(),
        "bus failure never gates the push"
    );
    assert!(outbox.reads.read(&id, now).is_some());
}

#[test]
fn display_read_restart_has_no_memory_records_or_replay() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    let id = admit(&mut outbox, "call:1", DisplayKind::Record, now);
    outbox.reads.published(&id, true, now);
    let mut restarted = Outbox::new();
    assert!(restarted.reads.read(&id, now).is_none());
    assert!(restarted.reads.due(now).is_none());
}
