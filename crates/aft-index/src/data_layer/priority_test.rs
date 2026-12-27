#[cfg(target_os = "linux")]
pub(crate) const LOWERED: i32 = aft_base::give_way::NICE;

#[cfg(target_os = "macos")]
pub(crate) const LOWERED: i32 = libc::qos_class_t::QOS_CLASS_UTILITY as i32;

#[cfg(target_os = "linux")]
pub(crate) fn priority() -> i32 {
    // SAFETY: on Linux zero selects the calling thread.
    unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }
}

#[cfg(target_os = "macos")]
pub(crate) fn priority() -> i32 {
    unsafe extern "C" {
        fn pthread_get_qos_class_np(
            thread: libc::pthread_t,
            class: *mut libc::c_uint,
            relative_priority: *mut libc::c_int,
        ) -> libc::c_int;
    }
    let mut class = 0;
    let mut relative = 0;
    // SAFETY: the calling thread is live and both output pointers are writable.
    assert_eq!(
        unsafe { pthread_get_qos_class_np(libc::pthread_self(), &mut class, &mut relative) },
        0
    );
    class as i32
}
