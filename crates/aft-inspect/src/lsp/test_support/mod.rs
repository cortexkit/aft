pub mod binary_cache;
pub mod fake_lsp;
pub use super::manager::idle_fixture;

pub fn child_pid_for_test(client: &super::client::LspClient) -> u32 {
    client.child_pid()
}

/// Identifies a settled check without requiring it to report any diagnostics.
pub fn completed_rust_check_ordinal(client: &super::client::LspClient) -> Option<u64> {
    client.completed_rust_check_ordinal()
}

#[cfg(all(test, unix))]
pub(super) fn wait_for_process_group_gone(pid: u32) {
    use std::io;
    use std::time::{Duration, Instant};

    let pgid = libc::pid_t::try_from(pid).unwrap();
    assert!(pgid > 0);
    // Waiting for the leader only reaps that process. Wait for the kernel to
    // report the whole group gone before a sweep that must count it as gone.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        // SAFETY: pgid is a positive group ID; signal zero only probes it.
        let probe = if unsafe { libc::killpg(pgid, 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        };
        if let Err(error) = &probe {
            if error.raw_os_error() == Some(libc::ESRCH) {
                return;
            }
        }
        assert!(
            Instant::now() < deadline,
            "process group {pgid} did not disappear after reaping its leader: last killpg probe {probe:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}
