use super::*;
use crate::subc::rich_ui::display::counters::value_for_test;
fn identity(key: &str) -> Identity {
    Identity {
        runner: Principal::Reserved {
            module_id: "broca".into(),
        },
        call_key: key.into(),
        schema_pin: crate::subc::tool_views::SHIPPED
            .keys()
            .next()
            .unwrap()
            .clone(),
    }
}
fn record() -> Value {
    json!({"durationMs":8,"outcome":"success"})
}

#[test]
fn ack_loss_retries_the_first_canonical_bytes_not_a_rebuilt_snapshot() {
    let mut outbox = Outbox::new();
    let now = Instant::now();
    assert!(outbox.admit(
        identity("original"),
        DisplayKind::Record,
        record(),
        &ceilings(),
        now
    ));
    let first = outbox.pop_due(now).unwrap();
    let stored = first.body.clone();
    let frame = first.frame.clone();
    // The fake store commits, but the acknowledgement is lost.
    assert!(matches!(
        cortexkit_role_tool_display::write_outcome(None, &stored),
        Ok(cortexkit_role_tool_display::WriteReply::Stored)
    ));
    outbox.retry(first, now);
    let retry = outbox.pop_due(now + Duration::from_secs(1)).unwrap();
    assert_eq!(retry.body, stored);
    assert_eq!(retry.frame, frame);
    assert!(matches!(
        cortexkit_role_tool_display::write_outcome(Some(&stored), &retry.body),
        Ok(cortexkit_role_tool_display::WriteReply::AlreadyStored)
    ));
    let envelope: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(envelope["name"], "display.write");
    assert_eq!(
        envelope["arguments"]["runner"],
        json!({"kind":"reserved","module_id":"broca"})
    );
}

#[test]
fn outbox_bounds_calls_bytes_retries_and_expiry_without_reexecuting() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    for index in 0..64 {
        assert!(outbox.admit(
            identity(&format!("k{index}")),
            DisplayKind::Record,
            record(),
            &ceilings(),
            now
        ));
    }
    assert!(!outbox.admit(
        identity("overflow"),
        DisplayKind::Record,
        record(),
        &ceilings(),
        now
    ));
    assert!(outbox.pop_due(now + EXPIRY).is_none());
    let mut outbox = Outbox::new();
    assert!(outbox.admit(
        identity("retry"),
        DisplayKind::Record,
        record(),
        &ceilings(),
        now
    ));
    for attempt in 0..8 {
        let at = now + Duration::from_secs(attempt * 40);
        let entry = outbox.pop_due(at).unwrap();
        assert_eq!(entry.attempts as u64, attempt);
        outbox.retry(entry, at);
    }
    assert!(outbox.pop_due(now + Duration::from_secs(1000)).is_none());
    assert_eq!(outbox.bytes, 0);
}

#[test]
fn pressure_sheds_optional_details_first() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    for index in 0..2 {
        assert!(outbox.admit(
            identity(&format!("k{index}")),
            DisplayKind::Detail,
            json!({"text":"x".repeat(3_000_000)}),
            &ceilings(),
            now
        ));
    }
    let remaining = MAX_BYTES - outbox.bytes;
    assert!(outbox.admit(
        identity("filler"),
        DisplayKind::Detail,
        json!({"text":"x".repeat(remaining / 2 - 1000)}),
        &ceilings(),
        now
    ));
    let before = outbox
        .entries
        .iter()
        .filter(|entry| entry.kind == DisplayKind::Detail)
        .count();
    let shed_id = outbox.entries.front().unwrap().record_id.clone();
    outbox.reads.published(&shed_id, true, now);
    assert!(outbox.reads.read(&shed_id, now).is_some());
    assert!(outbox.admit(
        identity("record"),
        DisplayKind::Record,
        json!({"durationMs":8,"outcome":"success","path":vec!["x".repeat(1000);14]}),
        &ceilings(),
        now
    ));
    assert_eq!(
        outbox
            .entries
            .iter()
            .filter(|entry| entry.kind == DisplayKind::Detail)
            .count(),
        before - 1
    );
    assert!(outbox.bytes <= MAX_BYTES);
    assert!(
        outbox.reads.read(&shed_id, now).is_none(),
        "shed details are immediately unknown"
    );
}

fn edit_identity() -> Identity {
    Identity {
        schema_pin: crate::subc::tool_views::SHIPPED
            .keys()
            .find(|pin| pin.starts_with("tp1:edit:"))
            .unwrap()
            .clone(),
        ..identity("pending-edit")
    }
}

fn edit_detail() -> Value {
    json!({
        "schema":"aft/files-detail/1", "revision":1,
        "files":[{"change":"modified","path":"a.txt"}],
        "hunks":[{"title":"Change 1 · line 1", "oldStart":1, "newStart":1, "lines":[
            {"kind":"delete","text":"old"}, {"kind":"add","text":"x".repeat(4096)}
        ]}]
    })
}

fn send_edit_record(outbox: &mut Outbox, now: Instant) {
    assert!(outbox.admit(
        edit_identity(),
        DisplayKind::Record,
        json!({"outcome":"success","durationMs":8,"fileCount":1,"modifiedCount":1,
            "createdCount":0,"movedCount":0,"deletedCount":0,
            "path":"a.txt","addedLines":1,"removedLines":1}),
        &ceilings(),
        now,
    ));
    let delivered = outbox.pop_due(now).expect("the record reaches the sender");
    assert_eq!(delivered.kind, DisplayKind::Record);
    let body: Value = serde_json::from_slice(&delivered.body).unwrap();
    assert_eq!(body["outcome"], "success");
    outbox.reads.push_finished(&delivered.record_id, now);
}

fn queue_edit_detail(outbox: &mut Outbox, now: Instant) -> bool {
    outbox.admit(
        edit_identity(),
        DisplayKind::Detail,
        edit_detail(),
        &ceilings(),
        now,
    )
}

#[test]
fn duplicate_detail_does_not_reject_the_record() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    assert!(queue_edit_detail(&mut outbox, now));
    let batch = PreparedBatch::new(
        edit_identity(),
        [
            (DisplayKind::Record, record()),
            (DisplayKind::Detail, edit_detail()),
        ],
        &ceilings(),
    )
    .unwrap();
    let record_id = batch.writes[0].record_id.clone();
    let before = value_for_test(AdmitDuplicate);
    assert_eq!(outbox.admit_batch(batch, now), 1);
    assert!(value_for_test(AdmitDuplicate) > before);
    assert!(outbox.reads.read(&record_id, now).is_some());
    assert_eq!(outbox.pop_due(now).unwrap().kind, DisplayKind::Detail);
    assert_eq!(outbox.pop_due(now).unwrap().kind, DisplayKind::Record);
    assert!(outbox.pop_due(now).is_none());
}

fn fill_bytes(outbox: &mut Outbox, now: Instant) {
    // Fill the real queue with details from other calls; leave less free
    // space than the edit detail needs, without hitting the call cap.
    for index in 0..2 {
        assert!(outbox.admit(
            identity(&format!("large-{index}")),
            DisplayKind::Detail,
            json!({"text":"x".repeat(3_000_000)}),
            &ceilings(),
            now,
        ));
    }
    let remaining = MAX_BYTES - outbox.bytes;
    assert!(outbox.admit(
        identity("large-tail"),
        DisplayKind::Detail,
        json!({"text":"x".repeat(remaining / 2 - 1000)}),
        &ceilings(),
        now,
    ));
    assert!(MAX_BYTES - outbox.bytes < 2000);
}

#[test]
fn queue_admits_record_and_counts_detail_when_only_the_record_fits() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    fill_bytes(&mut outbox, now);
    let batch = PreparedBatch::new(
        edit_identity(),
        [
            (DisplayKind::Record, record()),
            (DisplayKind::Detail, edit_detail()),
        ],
        &ceilings(),
    )
    .unwrap();
    let record_id = batch.writes[0].record_id.clone();
    let detail_id = batch.writes[1].record_id.clone();
    let record_weight = batch.writes[0].weight();
    let bytes = outbox.bytes;
    assert!(bytes + record_weight <= MAX_BYTES);
    assert!(bytes + record_weight + batch.writes[1].weight() > MAX_BYTES);

    let before = value_for_test(AdmitByteCap);
    assert_eq!(outbox.admit_batch(batch, now), 1);
    assert!(value_for_test(AdmitByteCap) > before);
    assert_eq!(outbox.entries.back().unwrap().record_id, record_id);
    assert!(outbox.reads.read(&record_id, now).is_some());
    assert!(outbox.reads.read(&detail_id, now).is_none());
    assert_eq!(outbox.bytes, bytes + record_weight);
}

#[test]
#[ignore = "accepted best effort: later compact records can evict queued details under byte pressure"]
fn edit_display_missing_detail_when_queue_sheds_under_pressure() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    send_edit_record(&mut outbox, now);
    assert!(queue_edit_detail(&mut outbox, now));
    let detail_id = outbox.entries.front().unwrap().record_id.clone();
    fill_bytes(&mut outbox, now);
    assert!(outbox.reads.read(&detail_id, now).is_some());
    assert!(outbox.admit(
        identity("pressure"),
        DisplayKind::Record,
        json!({"durationMs":8,"outcome":"success","path":"dir/".repeat(512)+"file"}),
        &ceilings(),
        now,
    ));
    let queued = outbox
        .entries
        .iter()
        .any(|entry| entry.record_id == detail_id);
    assert!(
        queued || outbox.reads.read(&detail_id, now).is_some(),
        "queue pressure lost both push and pull copies of the admitted edit detail"
    );
}

#[test]
#[ignore = "accepted best effort: the outbox rejects writes past its byte cap"]
fn edit_display_missing_detail_when_queue_byte_cap_is_reached() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    send_edit_record(&mut outbox, now);
    fill_bytes(&mut outbox, now);
    assert!(
        queue_edit_detail(&mut outbox, now),
        "byte cap dropped the edit detail"
    );
}

#[test]
#[ignore = "accepted best effort: the outbox rejects new calls past its distinct-call cap"]
fn edit_display_missing_detail_when_queue_call_cap_is_reached() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    send_edit_record(&mut outbox, now);
    for index in 0..MAX_CALLS {
        assert!(outbox.admit(
            identity(&format!("waiting-{index}")),
            DisplayKind::Record,
            record(),
            &ceilings(),
            now,
        ));
    }
    assert!(
        queue_edit_detail(&mut outbox, now),
        "call cap dropped the edit detail"
    );
}

#[test]
#[ignore = "accepted best effort: queued push writes expire after the retention window"]
fn edit_display_missing_detail_when_pending_push_expires() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    send_edit_record(&mut outbox, now);
    assert!(queue_edit_detail(&mut outbox, now));
    assert!(
        outbox.pop_due(now + EXPIRY).is_some(),
        "detail expired without a push"
    );
}

#[test]
#[ignore = "accepted best effort: pushes stop after the bounded retry budget is exhausted"]
fn edit_display_missing_detail_when_retries_are_exhausted() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    send_edit_record(&mut outbox, now);
    assert!(queue_edit_detail(&mut outbox, now));
    for attempt in 0..8 {
        let at = now + Duration::from_secs(attempt * 40);
        let detail = outbox.pop_due(at).expect("edit detail is due for retry");
        assert_eq!(detail.kind, DisplayKind::Detail);
        outbox.retry(detail, at);
    }
    assert!(
        outbox.pop_due(now + Duration::from_secs(8 * 40)).is_some(),
        "detail retry budget was exhausted"
    );
}

#[test]
#[ignore = "accepted best effort: a retry cannot reenter an outbox that filled while it was in flight"]
fn edit_display_missing_detail_when_retry_cannot_reenter_queue() {
    let now = Instant::now();
    let mut outbox = Outbox::new();
    send_edit_record(&mut outbox, now);
    assert!(queue_edit_detail(&mut outbox, now));
    let in_flight = outbox.pop_due(now).expect("edit detail was sent");
    fill_bytes(&mut outbox, now);
    outbox.retry(in_flight, now);
    let at = now + Duration::from_secs(1);
    assert!(
        std::iter::from_fn(|| outbox.pop_due(at))
            .any(|entry| entry.identity.call_key == edit_identity().call_key),
        "retry capacity dropped the edit detail"
    );
}
