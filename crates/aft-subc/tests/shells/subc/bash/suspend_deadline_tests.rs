use super::*;
use aft_engine::test_bridge::bash_remote::ReplyBudgetTestExt as _;
use futures_util::FutureExt;
use std::sync::atomic::{AtomicU64, Ordering};

#[tokio::test]
async fn bash_reply_deadline_is_due_on_first_resume_poll() {
    let suspend = Box::leak(Box::new(AtomicU64::new(0)));
    let receipt = Instant::now();
    let budget = crate::blocking_wait::ReplyBudget::new(receipt, None).with_suspend_clock(suspend);
    let deadline = receipt + Duration::from_secs(270);
    assert!(wait_for_bash_reply_deadline(deadline, budget)
        .now_or_never()
        .is_none());
    suspend.store(2_000_000, Ordering::SeqCst);
    assert!(wait_for_bash_reply_deadline(deadline, budget)
        .now_or_never()
        .is_some());
    assert!(
        Instant::now() < deadline,
        "command's awake-time kill clock is untouched"
    );
}
