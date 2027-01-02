use super::*;

#[test]
fn runner_notices_declined_spend_retires_completion_without_new_generation() {
    let vector = runner_vector("on-spend-limit.json");
    let declined = &vector["declined_before_a_step"]["send_status"];
    let _guard = DELIVERY_COUNTER_TEST.lock().unwrap();
    for (index, checking) in [false, true].into_iter().enumerate() {
        let task = Completion::new(&format!("bash-00000000000f003{index}"), 0);
        let capture = test_endpoint::capture(&task.task, false);
        if checking {
            capture.send_status(true);
            capture.reply(SendReply::new("pending"));
        }
        capture.reply(serde_json::from_value(declined.clone()).unwrap());
        let scheduler = Scheduler::default();
        let clock = Arc::new(AtomicU64::new(task.finished));
        task.offer(&scheduler, clock.clone());
        let mut due = std::time::Instant::now();
        if checking {
            let Next::Retry(delay) = step(&scheduler, due) else {
                panic!("a pending send must be checked with the runner");
            };
            assert_eq!(
                capture.receiver.try_recv().unwrap().request["method"],
                "session.send"
            );
            clock.fetch_add(delay.as_millis() as u64, Ordering::Relaxed);
            due += delay;
        }
        let (next, logs) = crate::logging::capture_log_lines(|| step(&scheduler, due));
        assert!(matches!(next, Next::Done), "a person's no must not retry");
        let received = capture.receiver.try_recv().unwrap();
        assert_eq!(
            received.request["method"],
            if checking {
                "session.send_status"
            } else {
                "session.send"
            }
        );
        assert_eq!(
            received.request["params"]["send_id"],
            format!("aft:bash:{}", task.task)
        );
        assert!(capture.receiver.try_recv().is_err());
        assert!(logs
            .iter()
            .any(|line| line.ends_with("not_delivered reason=spend_declined; retired")));
        let _scope = crate::bash_background::task_identity_scope(Some(task.route.task_identity()));
        let delivery = task
            .registry
            .notice_metadata(&task.task)
            .unwrap()
            .runner_completion_delivery
            .unwrap();
        assert_eq!(delivery.generation, 1);
        assert!(matches!(delivery.phase, RunnerCompletionPhase::Retired));
    }
}
