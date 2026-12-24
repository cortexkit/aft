//! Checkouts that a call-graph query opens beside the one of its session.

use super::*;

/// A family verified for one side-copy root, using the same identity as a normal bind.
#[doc(hidden)]
pub struct SideCopyFamily {
    root: PathBuf,
    id: FamilyId,
    /// The checkout is not of the session's repository.
    pub other_repository: bool,
}

impl SideCopyFamily {
    /// Both roots have already been resolved. Run on a bounded lane: Git may stall.
    pub fn probe(session: &Path, side: &Path) -> Result<Self, DataError> {
        let id = family_of(side)?;
        Ok(Self {
            root: side.to_path_buf(),
            other_repository: family_of(session)? != id,
            id,
        })
    }

    pub fn id(&self) -> FamilyId {
        self.id
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
}

impl DataCheckout {
    /// Whether a background job is queued or running. It goes on, and can
    /// publish, after the checkout itself is dropped.
    ///
    /// Each job owns the work from the queue to its end, and timers and
    /// listeners hold it weakly. The flags of [`Work::running`] cannot tell:
    /// a job clears and sets them between its steps.
    #[doc(hidden)]
    pub fn has_running_work(&self) -> bool {
        Arc::strong_count(&self.work) > 1
    }
}

#[cfg(test)]
mod tests {
    use super::publication_fixture::wait_until;
    use super::*;
    use std::sync::mpsc;

    /// A build clears its flag before its last steps, which can read files and
    /// start a refresh.
    #[test]
    fn a_job_counts_as_running_work_from_the_queue_to_its_end() {
        let folder = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(folder.path()).unwrap();
        std::fs::write(root.join("lib.rs"), "pub fn original() {}\n").unwrap();
        let family = SideCopyFamily::probe(&root, &root).unwrap();
        let hold = hold_builds_for_test(&root);
        let side = DataCheckout::open_callgraph_side_copy(storage.path(), None, &family).unwrap();
        assert!(!side.has_running_work());

        // The build reports its end after it cleared the flag. Stop it there.
        let (entered, reached) = mpsc::channel();
        let (release, paused) = mpsc::channel::<()>();
        let paused = std::sync::Mutex::new(Some(paused));
        side.on_status_change(Arc::new(move || {
            if let Some(paused) = paused.lock().unwrap().take() {
                entered.send(()).unwrap();
                let _ = paused.recv();
            }
        }));
        side.request_refresh();
        assert!(side.has_running_work(), "the build waits");
        drop(hold);
        reached
            .recv_timeout(Duration::from_secs(60))
            .expect("the build reported its end");
        let (flags, works) = (side.work.running(), side.has_running_work());
        release.send(()).unwrap();
        assert!(!flags, "the build did not stop between its flags");
        assert!(works, "the job was not at its end");
        wait_until(|| !side.has_running_work());
    }
}
