//! The setting as it is now, for work that sends file text to a service.
//!
//! A tool call keeps the setting it started with. Embedding a checkout's files
//! and reranking a search's results can wait or retry for a long time before
//! they send a file's text, so they ask again right before each request.

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, PoisonError, RwLock};

use super::ReadDeny;

/// Gives the setting's paths and the home folder as they are now.
pub type Source = Arc<dyn Fn() -> (Vec<PathBuf>, PathBuf) + Send + Sync>;

/// A setting followed as it changes. Until it follows a source, nothing is
/// denied.
#[derive(Default)]
pub struct Live(RwLock<Option<Source>>);

impl Live {
    pub fn follow(&self, source: Source) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(source);
    }

    fn read(&self) -> (Vec<PathBuf>, PathBuf) {
        let source = self
            .0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        source.map_or_else(Default::default, |source| source())
    }

    /// The paths denied now; `None` when the setting is empty.
    pub fn now(&self) -> Option<ReadDeny> {
        let (configured, home) = self.read();
        ReadDeny::new(&configured, &home)
    }

    /// Whether the setting still lists the paths `earlier` was made from.
    pub fn is_still(&self, earlier: Option<&ReadDeny>) -> bool {
        self.read().0 == earlier.map_or(&[][..], ReadDeny::configured)
    }
}

/// Why a request with file text was not sent.
pub const NOT_SENT: &str = "the blocked paths changed before the text was sent";

type Check = Rc<dyn Fn() -> bool>;

thread_local! {
    static CHECKS: RefCell<Vec<Check>> = const { RefCell::new(Vec::new()) };
}

/// Ends the check it was made for when dropped.
#[must_use]
pub struct SendGuard(std::marker::PhantomData<Rc<()>>);

/// Send file text from this thread only while `check` holds, until the guard
/// is dropped.
pub fn send_only_while(check: impl Fn() -> bool + 'static) -> SendGuard {
    CHECKS.with(|checks| checks.borrow_mut().push(Rc::new(check)));
    SendGuard(std::marker::PhantomData)
}

impl Drop for SendGuard {
    fn drop(&mut self) {
        CHECKS.with(|checks| checks.borrow_mut().pop());
    }
}

/// Whether file text this thread prepared may still be sent. Asked right
/// before each request, a repeated one included.
pub fn may_send() -> bool {
    CHECKS.with(|checks| checks.borrow().iter().all(|check| check()))
}
