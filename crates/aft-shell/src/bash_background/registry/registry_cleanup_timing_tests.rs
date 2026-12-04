// Thread-local measurements for task cleanup tests.

pub(super) fn cleanup_cpu_ns() -> u64 {
    let mut time: libc::timespec = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
        0
    );
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

thread_local! {
    static CLEANUP_PHASES: std::cell::Cell<Option<(u64, u64)>> = const { std::cell::Cell::new(None) };
}

pub(super) fn begin() {
    CLEANUP_PHASES.with(|phases| phases.set(Some((0, 0))));
}

pub(super) fn finish() -> (u64, u64) {
    CLEANUP_PHASES.with(|phases| phases.take().unwrap())
}

pub(super) struct CleanupPhaseTimer(Option<(bool, u64)>);

impl CleanupPhaseTimer {
    pub(super) fn start(image: bool) -> Self {
        Self(CLEANUP_PHASES.with(|phases| phases.get().map(|_| (image, cleanup_cpu_ns()))))
    }
}

impl Drop for CleanupPhaseTimer {
    fn drop(&mut self) {
        if let Some((image, start)) = self.0 {
            let elapsed = cleanup_cpu_ns() - start;
            CLEANUP_PHASES.with(|phases| {
                let (mut queue, mut images) = phases.get().unwrap();
                if image {
                    images += elapsed;
                } else {
                    queue += elapsed;
                }
                phases.set(Some((queue, images)));
            });
        }
    }
}
