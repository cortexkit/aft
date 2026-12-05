#[test]
fn call_keepalive_bash_stops_at_cancel_reply_claim_and_id_reuse() {
    use crate::tool_progress::Progress;
    let calls = super::HeldBashCalls::default();
    let route = super::RouteChannel {
        channel: 7,
        epoch: 3,
    };
    let old = Progress::new(|_| true);
    let claim = calls.insert(route, 1);
    calls.record_keepalive(route, 1, &old);
    assert!(calls.try_keepalive(route, 1, old.key(), || true));
    assert!(claim.try_claim_for_wait_task());
    assert!(!calls.try_keepalive(route, 1, old.key(), || panic!("push after reply claim")));
    let new = Progress::new(|_| true);
    calls.insert(route, 1);
    calls.record_keepalive(route, 1, &new);
    assert!(!calls.try_keepalive(route, 1, old.key(), || panic!("stale channel")));
    assert!(calls.try_keepalive(route, 1, new.key(), || true));
    assert!(calls.request_cancel(route, 1));
    assert!(!calls.try_keepalive(route, 1, new.key(), || panic!("push after cancel")));
}

use super::*;

#[test]
fn deadline_handoff_cannot_be_reclaimed_by_poll_or_promotion() {
    let claim = BashCallClaim::default();
    assert!(claim.claim_for_deadline_handoff());
    assert!(
        !claim.claim_for_wait_task(),
        "a late poll must not finalize again"
    );
    assert!(
        !claim.try_claim_for_wait_task(),
        "a completed promotion must not answer again"
    );
    assert!(
        !claim.claim_for_module_loop(),
        "drain must not answer again"
    );
    assert!(
        !claim.claim_for_deadline_handoff(),
        "handoff must answer once"
    );

    let claimed_promotion = BashCallClaim::default();
    assert!(claimed_promotion.try_claim_for_wait_task());
    assert!(!claimed_promotion.claim_for_deadline_handoff());
    assert!(claimed_promotion.claim_for_wait_task());
}

#[test]
fn census_line_lists_counts_and_oldest_age_per_kind() {
    let mut census = HeldRequestCensus {
        control_requests: 1,
        ..HeldRequestCensus::default()
    };
    census.add("bash:wait", Some(Duration::from_millis(12_300)));
    census.add("bash:wait", Some(Duration::from_millis(400)));
    census.add("bg_events", None);
    census.add("tool:grep", Some(Duration::from_millis(100)));

    assert_eq!(census.total(), 4);
    assert_eq!(
        census.counts(),
        vec![
            ("bash:wait".to_string(), 2),
            ("bg_events".to_string(), 1),
            ("tool:grep".to_string(), 1),
        ]
    );
    assert_eq!(census.oldest(), Some(Duration::from_millis(12_300)));
    assert_eq!(
        census.line("start"),
        "subc attach: drain census phase=start held=4 oldest=12.3s kinds=[bash:wait=2 (12.3s), bg_events=1, tool:grep=1 (0.1s)] control_requests=1"
    );
}

#[test]
fn released_line_reports_self_detaching_bash_waits_apart_from_held() {
    let mut census = HeldRequestCensus::default();
    census.add_kind(
        BashHoldPhase::Foreground.label(),
        Some(Duration::from_millis(1_500)),
        BashHoldPhase::Foreground.detaches_on_drain(),
    );
    census.add_kind(
        BashHoldPhase::Wait.label(),
        Some(Duration::from_millis(45_200)),
        BashHoldPhase::Wait.detaches_on_drain(),
    );
    census.add_kind(
        BashHoldPhase::Spawning.label(),
        Some(Duration::from_millis(200)),
        BashHoldPhase::Spawning.detaches_on_drain(),
    );
    census.add("tool:grep", Some(Duration::from_millis(100)));

    assert_eq!(census.total(), 4);
    assert_eq!(census.detaching(), 2);
    assert_eq!(census.held(DRAIN_PHASE_RELEASED), 2);
    assert_eq!(
        census.line(DRAIN_PHASE_RELEASED),
        "subc attach: drain census phase=released held=2 detaching=2 oldest=45.2s kinds=[bash:foreground=1 (1.5s), bash:spawning=1 (0.2s), bash:wait=1 (45.2s), tool:grep=1 (0.1s)] control_requests=0"
    );
    // Before the release step and at the deadline every held request counts.
    assert_eq!(census.held(DRAIN_PHASE_START), 4);
    assert!(!census.line(DRAIN_PHASE_DEADLINE).contains("detaching="));
}

#[test]
fn connection_end_line_states_whether_quiescence_was_seen() {
    let census = HeldRequestCensus::default();
    assert_eq!(
        connection_end_line(&census, true),
        "subc attach: drain census phase=connection-end held=0 oldest=- kinds=[] control_requests=0 quiesced_before_close=true"
    );
    assert!(connection_end_line(&census, false).ends_with(" quiesced_before_close=false"));
}

#[test]
fn empty_census_reads_as_quiesced() {
    let census = HeldRequestCensus::default();
    assert_eq!(census.total(), 0);
    assert_eq!(
        census.line("quiesced"),
        "subc attach: drain census phase=quiesced held=0 oldest=- kinds=[] control_requests=0"
    );
}

#[test]
fn drain_window_is_active_only_until_its_end() {
    let window = ModuleDrainWindow::default();
    assert!(!window.is_active());
    window.begin(Instant::now() + Duration::from_secs(5));
    assert!(window.is_active());
    window.begin(Instant::now());
    assert!(!window.is_active());
}

#[test]
fn held_bash_calls_track_phase_until_removed() {
    let calls = HeldBashCalls::default();
    let route = RouteChannel {
        channel: 3,
        epoch: 1,
    };
    calls.insert(route, 7);
    calls.set_phase(route, 7, BashHoldPhase::Wait);
    let snapshot = calls.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].1, BashHoldPhase::Wait);
    calls.remove(route, 7);
    assert!(calls.snapshot().is_empty());
}
