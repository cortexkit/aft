//! Test stand-ins for the daemon-only parts of a local-secret call, so a test
//! can run the production launch path inside the real Windows sandbox.

use super::SharedRuntime;
use crate::local_secret::windows_job::WindowsJob;
use std::cell::RefCell;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

pub use super::test_sources::{with_sources, TestHttps, TestSources};

type LaunchCheck = Box<dyn FnOnce(u32, &Arc<WindowsJob>)>;

thread_local! {
    static BEFORE_RELEASE: RefCell<Option<LaunchCheck>> = const { RefCell::new(None) };
}

/// Run `check` once, on the launching thread, when this thread's next
/// local-secret call has been created and registered but not yet released.
pub fn check_before_release(check: impl FnOnce(u32, &Arc<WindowsJob>) + 'static) {
    BEFORE_RELEASE.with(|slot| slot.replace(Some(Box::new(check))));
}

pub(in crate::bash_background) fn run_before_release(pid: u32, job: &Arc<WindowsJob>) {
    if let Some(check) = BEFORE_RELEASE.with(|slot| slot.borrow_mut().take()) {
        check(pid, job);
    }
}

pub struct CallForTest(SharedRuntime);

impl CallForTest {
    pub(in crate::bash_background) fn new(runtime: SharedRuntime) -> Self {
        Self(runtime)
    }

    pub fn proxy(&self) -> SocketAddr {
        self.0.lock().unwrap().proxy.address()
    }

    /// `None` once the call has been torn down.
    pub fn agent_pipe(&self) -> Option<PathBuf> {
        let runtime = self.0.lock().unwrap();
        runtime.ssh.as_ref().map(|ssh| ssh.endpoint().to_owned())
    }

    pub fn bundle(&self) -> PathBuf {
        self.0.lock().unwrap().bundle.clone()
    }

    pub fn has_signer(&self) -> bool {
        self.0.lock().unwrap().proxy.has_signer()
    }

    pub fn refusals(&self) -> Vec<String> {
        self.0.lock().unwrap().approval_status()
    }
}
