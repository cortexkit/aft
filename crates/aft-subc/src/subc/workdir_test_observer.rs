use tokio::sync::oneshot;

thread_local! {
    static COMPARISON_OBSERVER: std::cell::RefCell<Option<oneshot::Sender<()>>> = const { std::cell::RefCell::new(None) };
}

pub fn take_comparison_observer() -> Option<oneshot::Sender<()>> {
    COMPARISON_OBSERVER.with(|observer| observer.borrow_mut().take())
}

pub fn observe_next_comparison() -> oneshot::Receiver<()> {
    let (tx, rx) = oneshot::channel();
    COMPARISON_OBSERVER.with(|observer| assert!(observer.borrow_mut().replace(tx).is_none()));
    rx
}
