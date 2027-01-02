//! A new checkout that only workers use, whose call graph nobody has read.
//!
//! It starts from the closest checkout of its repository, so its text is
//! searchable within about a second. Resolving the call graph for the files
//! that differ can take minutes, and few workers ever ask for it. So those
//! files stay pending over the other checkout's graph, as the changes found
//! after a restart do, until a reader asks for the call graph or a session
//! other than a worker's joins. They need no record in the store: the next
//! bind finds them again by comparing the folder with its published state.
//!
//! The same goes for a known checkout whose published call graph was made by
//! another version of AFT from records this build can read, as after an
//! update: its text, outlines and TODO markers are complete, and the graph is
//! built again for the first reader.

use super::refresh::RefreshEnd;
use super::*;
use std::sync::atomic::Ordering;

/// What a new checkout did for the files that differ from the checkout it
/// started from.
#[derive(Default)]
pub(super) struct DifferingFiles {
    pub(super) resolve_ms: f64,
    pub(super) publish_ms: f64,
    /// `None` when nothing was published, as when the files stay pending.
    pub(super) delta: Option<DeltaReport>,
    /// `None` when nothing had to be resolved.
    pub(super) refreshed: Option<UpdateStats>,
}

impl Checkout {
    /// Notes that a reader has asked for this checkout's exact call graph.
    pub(in crate::data_layer) fn note_graph_read(&self) {
        self.graph_read.store(true, Ordering::SeqCst);
    }

    /// Whether a reader has asked for this checkout's exact call graph.
    pub(in crate::data_layer) fn graph_was_read(&self) -> bool {
        self.graph_read.load(Ordering::SeqCst)
    }

    /// Whether the call graph is missing only because another version of AFT
    /// made the published one, so that a build can wait for a reader. As for a
    /// new checkout, a change in a language whose grammar is downloaded can't
    /// wait (see [`Self::settle_differing`]).
    pub(in crate::data_layer) fn graph_build_can_wait(&self) -> bool {
        let only_graph_differs = {
            let live = self.live.read().expect("no panics while holding it");
            live.published
                .as_ref()
                .is_some_and(|published| published.only_graph_differs)
        };
        only_graph_differs && !self.has_unpublished_grammar_changes()
    }

    /// Whether that build waits, for `view`, a view of this checkout. Nothing
    /// is being built then, and a reader that asks for the graph gets it.
    pub(super) fn graph_waits_for_reader(&self, view: &CheckoutView) -> bool {
        view.published.only_graph_differs
            && self.only_workers.load(Ordering::SeqCst)
            && !self.graph_was_read()
            && !view.uncompared
    }

    /// Resolves and publishes the call graph for the files that differ from
    /// the checkout this one started from, or leaves them pending. Whoever
    /// asks for the graph from then on gets it: once this build has ended a
    /// request starts the refresh itself, and until then the code that started
    /// the build does so when it ends (see `Work::start_build`). `None` when
    /// the refresh gave up.
    pub(super) fn settle_differing(
        &self,
        attempt: &mut DiskWrite<'_>,
    ) -> Result<Option<DifferingFiles>, DataError> {
        // Meaning search splits most files into the pieces it embeds from their
        // text alone. A language whose grammar is downloaded is the exception:
        // its files are embedded only once the store holds their parse, which
        // the refresh below publishes. So a difference in one does not wait.
        if self.only_workers.load(Ordering::SeqCst)
            && !self.graph_was_read()
            && !self.has_unpublished_grammar_changes()
        {
            crate::slog_info!(
                "data layer left the call graph of {} until its first use: {} files differ",
                self.root.display(),
                self.changed_paths()
            );
            #[cfg(test)]
            wait_while_publication_held_for_test(&self.root);
            return Ok(Some(DifferingFiles::default()));
        }
        self.resolve_differing(attempt)
    }

    /// Resolves and publishes the call graph for the files that differ from
    /// the publication this checkout took over. `None` when the refresh gave
    /// up, and everything has to be built.
    pub(super) fn resolve_differing(
        &self,
        attempt: &mut DiskWrite<'_>,
    ) -> Result<Option<DifferingFiles>, DataError> {
        let started = Instant::now();
        let refreshed = match self.refresh_in_build(attempt)? {
            RefreshEnd::Nothing => None,
            RefreshEnd::Applied(stats) => Some(stats),
            RefreshEnd::Rerecord(_) => unreachable!("handled before settling a build"),
            RefreshEnd::GaveUp { .. } => return Ok(None),
        };
        log::debug!("sibling callgraph update: {refreshed:?}");
        attempt.next_phase()?;
        let resolve_ms = elapsed_ms(started);
        let started = Instant::now();
        #[cfg(feature = "test-hooks")]
        super::super::refresh_probe::stage("publication");
        let delta = self.publish_changes_as(true, attempt)?;
        Ok(Some(DifferingFiles {
            resolve_ms,
            publish_ms: elapsed_ms(started),
            delta,
            refreshed,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::super::composed_checks::{callers_of, candidates_for, family, write};
    use super::*;

    #[test]
    fn text_and_markers_are_complete_while_the_graph_waits() {
        let (one, two) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = tempfile::tempdir().unwrap();
        for root in [one.path(), two.path()] {
            write(root, "src/lib.rs", "pub fn target() {}\n");
            write(
                root,
                "src/old.rs",
                "fn old() { crate::target(); } // TODO: before\n",
            );
            for note in 0..12 {
                write(
                    root,
                    &format!("notes/{note}.txt"),
                    &format!("note {note}\n"),
                );
            }
        }
        let now = "fn renamed() { crate::target(); } // TODO: after\n";
        write(two.path(), "src/old.rs", now);
        let layer = Arc::new(DataLayer::new(8 << 20, 2));
        let main = Checkout::bind(Arc::clone(&layer), store.path(), family(), one.path()).unwrap();
        main.build().unwrap();
        let worker = Checkout::bind(layer, store.path(), family(), two.path()).unwrap();
        worker.set_only_workers(true);
        let report = worker.build().unwrap();
        assert_eq!(report.started_from_sibling, Some(1));

        let view = worker.view().unwrap();
        assert_eq!(view.status().text, PlaneStatus::Ready);
        assert_eq!(view.status().callgraph_pending, 1);
        assert_eq!(source_work_for_test(worker.root()).resolutions, 0);
        assert_eq!(candidates_for(&view, "renamed"), ["src/old.rs"]);
        assert!(candidates_for(&view, "before").is_empty());
        let todos = worker
            .todo_markers(&view, &[b"src/old.rs".to_vec()], 1 << 20)
            .unwrap();
        assert!(format!("{todos:?}").contains("after"), "{todos:?}");

        // Its first refresh gives what the build used to.
        worker.note_graph_read();
        worker.refresh_callgraph().unwrap().unwrap();
        let view = worker.view().unwrap();
        assert_eq!(view.status().callgraph, PlaneStatus::Ready);
        let callers = callers_of(&view, "src/lib.rs", "target");
        assert!(callers.contains("renamed"), "{callers}");
    }
}
