use std::cell::RefCell;

thread_local! {
    static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
}

struct Probe {
    force_fallback: bool,
    entered: Box<dyn Fn()>,
}

pub(super) fn install(force_fallback: bool, entered: impl Fn() + 'static) {
    PROBE.with(|probe| {
        *probe.borrow_mut() = Some(Probe {
            force_fallback,
            entered: Box::new(entered),
        });
    });
}

pub(super) fn force_fallback() -> bool {
    PROBE.with(|probe| probe.borrow().as_ref().is_some_and(|p| p.force_fallback))
}

pub(super) fn entered() {
    PROBE.with(|probe| {
        if let Some(probe) = probe.borrow().as_ref() {
            (probe.entered)();
        }
    });
}
