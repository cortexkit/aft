use super::*;

#[test]
fn queued_carrier_watch_deadline_is_twenty_seconds_after_receipt() {
    let received_at = Instant::now() - Duration::from_secs(19);
    let watch = Watch::new(ReplyBudget::new(received_at, None));
    assert_eq!(watch.budget.received_at, received_at);
    assert_eq!(watch.budget.deadline, received_at + Duration::from_secs(20));
}

#[test]
fn carrier_watch_budget_is_absolute_and_preserves_shorter_client_deadlines() {
    for window_ms in [None, Some(1000), Some(60_000)] {
        let mut envelope = json!({});
        if let Some(ms) = window_ms {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            envelope["deadline_ms"] = (now + ms).into();
        }
        let received_at = Instant::now();
        let watch = Watch::new(ReplyBudget::from_envelope(received_at, &envelope));
        assert_eq!(watch.budget.received_at, received_at);
        let window = watch
            .budget
            .deadline
            .duration_since(watch.budget.received_at);
        assert!(window <= Duration::from_secs(20));
        if window_ms == Some(1000) {
            assert!(window <= Duration::from_millis(1000));
        } else {
            assert_eq!(window, Duration::from_secs(20));
        }
    }
}
