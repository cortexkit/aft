use super::*;

#[test]
fn document_fill_does_not_hold_state_while_writing_the_list() {
    let fill = Fill::default();
    let state = fill.state.lock();
    let (state, ()) = fill.publish_outside_state(state, || {
        // The watcher must be able to record an edit while publication is
        // staging bytes, even on a volume whose writes have stalled.
        fill.state
            .try_lock()
            .expect("watcher could not lock state")
            .dirty = true;
    });
    assert!(state.dirty);
}
