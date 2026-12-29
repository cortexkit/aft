//! Carry a bounded traversal's I/O and policy state to an ignore worker.

use super::*;

pub(crate) fn capture(path: &Path) -> io::Result<impl WalkThreadContext> {
    let path = path.to_path_buf();
    let carry = capture_carry(&path)?;
    let budget = super::capture();
    let probe = ACTIVE_PROBE.with(|probe| probe.borrow().clone());
    let deadline = HELPER_DEADLINE.with(std::cell::Cell::get);
    let for_itself = crate::call_places::ForItself::is_active();
    let project_work = crate::call_places::ProjectWork::of_this_thread();
    let checked = crate::task_temp_reads::checked_folder();
    let cancellation = crate::executor::current_job_cancellation();
    Ok(move || {
        let carry = enter_carry(&path, carry)?;
        let project_work = project_work.enter();
        let for_itself = crate::call_places::ForItself::enter(for_itself);
        let checked = crate::task_temp_reads::enter_checked_folder(checked);
        let budget = enter(budget);
        ACTIVE_PROBE.with(|slot| slot.replace(probe));
        HELPER_DEADLINE.set(deadline);
        let cancellation = cancellation.map(crate::executor::install_job_cancellation);
        Ok((
            budget,
            checked,
            for_itself,
            project_work,
            carry,
            cancellation,
        ))
    })
}

// The worker creates and drops its own thread-local guards, never moves a
// live guard to a different thread, and ends when the iterator stops.
pub(crate) trait WalkThreadContext: Send + 'static {
    fn enter(self) -> io::Result<impl Send + 'static>;
}

impl<F, S> WalkThreadContext for F
where
    F: FnOnce() -> io::Result<S> + Send + 'static,
    S: Send + 'static,
{
    fn enter(self) -> io::Result<impl Send + 'static> {
        self()
    }
}

pub(crate) fn active() -> bool {
    !HELPER_DEADLINE.with(|at| at.get().is_some_and(|at| Instant::now() >= at))
        && !crate::executor::current_job_cancelled()
}
