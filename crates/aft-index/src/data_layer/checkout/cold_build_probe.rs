use std::cell::RefCell;
use std::sync::Arc;

use super::build_admission::ColdBuildAdmission;

thread_local! {
    static PROBE: RefCell<Option<Probe>> = const { RefCell::new(None) };
}

struct Probe {
    admission: Arc<ColdBuildAdmission>,
    force_fallback: bool,
    entered: Box<dyn Fn()>,
    waiting: Box<dyn Fn()>,
}

pub(super) fn install(
    admission: Arc<ColdBuildAdmission>,
    force_fallback: bool,
    entered: impl Fn() + 'static,
    waiting: impl Fn() + 'static,
) {
    PROBE.with(|probe| {
        *probe.borrow_mut() = Some(Probe {
            admission,
            force_fallback,
            entered: Box::new(entered),
            waiting: Box::new(waiting),
        });
    });
}

pub(super) fn admission() -> Option<Arc<ColdBuildAdmission>> {
    PROBE.with(|probe| probe.borrow().as_ref().map(|p| Arc::clone(&p.admission)))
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

pub(super) fn waiting() {
    PROBE.with(|probe| {
        if let Some(probe) = probe.borrow().as_ref() {
            (probe.waiting)();
        }
    });
}
