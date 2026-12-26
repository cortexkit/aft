//! A checkout that another version of AFT publishes too.
//!
//! An OpenCode or Pi plugin runs an AFT of its own beside CortexKit, on the
//! same store, and the two are updated at different times. Neither can read
//! the other's call graph. A version before this module takes over every
//! publication it meets and builds its own graph again, so two processes that
//! both did that would build the whole graph after every edit.
//!
//! So this version gives way. When it meets such a publication while it
//! serves a call graph of its own, it goes on with its own: queries answer
//! from it, and refreshes keep it up to date in memory. Only the comparison
//! with the files is made, as for a publication it takes over. For
//! [`GIVES_WAY`] it leaves the other publication in the store. Then it
//! publishes its own over it, once, with everything the store no longer
//! holds for it (see `Checkout::store_missing`). The next publication of the
//! other version starts this again.
//!
//! A whole build doesn't wait: it runs when there is no graph to go on with,
//! or a refresh could not bring it up to date.

use super::*;
use crate::data_layer::content::{GraphDependencies, StateGraph};
use aft_store::family::StateRef;
use std::time::Duration;

/// How long this version leaves another version's publication in the store.
const GIVES_WAY: Duration = Duration::from_secs(30 * 60);

/// The other version's publication that this checkout leaves in the store.
#[derive(Default)]
pub(super) struct OtherVersion {
    met: Option<Left>,
    logged: bool,
}

struct Left {
    /// Its newest state seen.
    state: StateRef,
    /// When this checkout publishes over it. A newer publication of the other
    /// version doesn't move this, or one that edits often would hold it off
    /// for good.
    until: Instant,
}

/// What to do about the store's publication of a checkout.
pub(super) enum Met {
    Adopt,
    /// Another version's, seen for the first time: keep the own graph.
    New,
    /// The same one again.
    Known,
}

/// Whether a checkout may publish its changes now.
pub(super) enum Turn {
    Free,
    Wait,
    /// It may, over this state of another version.
    Over(StateRef),
}

impl Published {
    /// Whether the content records the state names can be read, with or
    /// without its call graph.
    pub(super) fn records_held(&self) -> bool {
        self.graph_built || self.only_graph_differs
    }
}

impl Checkout {
    fn other_version(&self) -> std::sync::MutexGuard<'_, OtherVersion> {
        self.other_version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// What `snapshot`'s publication of this checkout is to it.
    pub(super) fn meet_publication(&self, snapshot: &Snapshot) -> Result<Met, DataError> {
        let serves_graph = self.planes.callgraph && {
            let live = self.live.read().expect("no panics while holding it");
            live.published
                .as_ref()
                .is_some_and(|published| published.graph_built)
        };
        let state = snapshot.manifest().checkout(self.checkout).copied();
        let Some(state) = state.filter(|_| serves_graph) else {
            self.forget_other_version();
            return Ok(Met::Adopt);
        };
        if let Some(left) = &self.other_version().met {
            if left.state == state {
                return Ok(Met::Known);
            }
        }
        let Some((theirs, ours)) = self.versions_of(snapshot)? else {
            self.forget_other_version();
            return Ok(Met::Adopt);
        };
        let mut other = self.other_version();
        let until = other
            .met
            .as_ref()
            .map_or_else(|| Instant::now() + GIVES_WAY, |left| left.until);
        other.met = Some(Left { state, until });
        if !std::mem::replace(&mut other.logged, true) {
            crate::slog_info!(
                "data layer: another AFT process keeps the call graph of {} in version {theirs}, and this one in version {ours}; this one keeps its own in memory and publishes it at most every {} minutes",
                self.root.display(),
                GIVES_WAY.as_secs() / 60
            );
        }
        Ok(Met::New)
    }

    /// The version of the call graph in `snapshot`'s publication of this
    /// checkout and the one this build makes, when they differ.
    fn versions_of(&self, snapshot: &Snapshot) -> Result<Option<(String, String)>, DataError> {
        let mut dependencies = GraphDependencies::default();
        let state = match snapshot
            .checkout_state_with_paths(self.checkout, |path| dependencies.observe(path))
        {
            Ok(Some(state)) => state,
            Ok(None) => return Ok(None),
            Err(error) if error.is_unusable_file() => return Ok(None),
            Err(error) => return Err(DataError::store(error)),
        };
        Ok(match dependencies.graph_of(&state) {
            StateGraph::Other { theirs, ours } => Some((theirs, ours)),
            StateGraph::Current(_) | StateGraph::None => None,
        })
    }

    /// Whether a whole build that started from the publication `started_from`
    /// gives way to `current`, the store's now. It doesn't when that one's
    /// call graph is of another version: this checkout would have none then,
    /// and would build it again.
    pub(super) fn superseded_by(
        &self,
        current: Option<&StateRef>,
        started_from: &Option<StateRef>,
    ) -> Result<bool, DataError> {
        if current == started_from.as_ref() {
            return Ok(false);
        }
        let snapshot = self.family.snapshot().map_err(DataError::store)?;
        Ok(self.versions_of(&snapshot)?.is_none())
    }

    pub(super) fn turn_beside_other_version(&self) -> Turn {
        match &self.other_version().met {
            None => Turn::Free,
            Some(left) if Instant::now() < left.until => Turn::Wait,
            Some(left) => Turn::Over(left.state),
        }
    }

    /// [`Self::turn_beside_other_version`] for a publication that starts now.
    /// The other version may have published again during the wait, and it is
    /// the newest publication that this one replaces.
    pub(super) fn take_turn_beside_other_version(&self) -> Result<Turn, DataError> {
        let turn = self.turn_beside_other_version();
        if !matches!(turn, Turn::Over(_)) {
            return Ok(turn);
        }
        self.adopt_newer_publication()?;
        Ok(self.turn_beside_other_version())
    }

    /// When this checkout publishes its own call graph over another version's;
    /// `None` while the store holds none of another version.
    pub(in crate::data_layer) fn own_turn_at(&self) -> Option<Instant> {
        self.other_version().met.as_ref().map(|left| left.until)
    }

    /// Whether that time has come, also when nothing changed since.
    pub(in crate::data_layer) fn own_turn_due(&self) -> bool {
        matches!(self.turn_beside_other_version(), Turn::Over(_))
    }

    pub(super) fn forget_other_version(&self) {
        self.other_version().met = None;
    }
}

#[cfg(test)]
impl Checkout {
    pub(in crate::data_layer) fn end_giving_way_for_test(&self) {
        if let Some(left) = &mut self.other_version().met {
            left.until = Instant::now();
        }
    }

    pub(in crate::data_layer) fn meet_newest_for_test(&self) {
        self.adopt_newest().unwrap();
    }

    /// Builds this checkout again as the release before graphs had a version
    /// of their own did, and like it takes out of the store what no
    /// checkout's published state reads any more.
    pub(in crate::data_layer) fn publish_as_older_version_for_test(&self) {
        super::tests::publish_legacy_graph(self, EXTRACTOR_VERSION, Some(EXTRACTOR_VERSION));
        let snapshot = self.family.snapshot().unwrap();
        let state = snapshot.checkout_state(self.checkout).unwrap().unwrap();
        let unneeded = self.unneeded(&state, true, &[]).unwrap();
        assert!(!unneeded.segments.is_empty());
        let mut session = self.writer().unwrap();
        let outcome = session
            .publish(&Publication {
                remove_segments: unneeded.segments,
                ..Publication::default()
            })
            .unwrap();
        assert_eq!(outcome.sync, aft_store::family::PublishSync::Synced);
        session.reclaim().unwrap();
    }

    /// Whether the store's publication holds a call graph this build reads.
    pub(in crate::data_layer) fn publishes_current_graph_for_test(&self) -> bool {
        let snapshot = self.family.snapshot().unwrap();
        self.versions_of(&snapshot).unwrap().is_none()
    }
}

#[cfg(test)]
mod tests {
    use super::super::composed_checks::{callers_of, candidates_for, family, write};
    use super::*;

    struct Project {
        root: tempfile::TempDir,
        store: tempfile::TempDir,
    }

    impl Project {
        fn new() -> Self {
            let project = Self {
                root: tempfile::tempdir().unwrap(),
                store: tempfile::tempdir().unwrap(),
            };
            project.write("src/util.rs", "pub fn callee() {}\n");
            project.write(
                "src/lib.rs",
                "mod util;\npub fn kept() { util::callee(); }\n",
            );
            project
        }

        fn write(&self, path: &str, text: &str) {
            write(self.root.path(), path, text);
        }

        fn bind(&self) -> Checkout {
            let layer = Arc::new(DataLayer::new(8 << 20, 2));
            Checkout::bind(layer, self.store.path(), family(), self.root.path()).unwrap()
        }

        fn cold_builds(&self) -> usize {
            source_work_for_test(self.root.path()).cold_builds
        }
    }

    fn caller(name: &str) -> String {
        format!("use crate::util;\npub fn {name}() {{ util::callee(); }}\n")
    }

    fn assert_answers(checkout: &Checkout, callers: &[&str]) {
        let view = checkout.view().unwrap();
        let status = view.status();
        assert_eq!(status.callgraph, PlaneStatus::Ready);
        assert_eq!(status.text, PlaneStatus::Ready);
        let found = callers_of(&view, "src/util.rs", "callee");
        for name in callers {
            assert!(found.contains(name), "{name} is not in {found}");
            assert!(!candidates_for(&view, name).is_empty(), "{name}");
        }
    }

    #[test]
    fn a_graph_beside_an_older_version_is_kept_and_published_after_its_wait() {
        let project = Project::new();
        let ours = project.bind();
        ours.build().unwrap();
        for (round, name) in ["zzfirst", "zzsecond"].into_iter().enumerate() {
            ours.publish_as_older_version_for_test();
            let edited = format!("src/{name}.rs");
            project.write(&edited, &caller(name));
            ours.record_paths(&[edited.into_bytes()]).unwrap();
            // No watcher reports this one: the comparison that a new
            // publication brings finds it.
            let unreported = format!("zzunreported{round}");
            project.write(&format!("src/{unreported}.rs"), &caller(&unreported));
            ours.refresh_callgraph().unwrap().unwrap();
            assert!(ours.publish_changes().unwrap().is_none());
            if round == 0 {
                ours.refresh_callgraph().unwrap().unwrap();
                assert_answers(&ours, &["kept", name, &unreported]);
            }
        }
        // The second publication was not looked at while the first one's wait
        // lasts, so its unreported file comes with the publication over it.
        assert!(!ours.publishes_current_graph_for_test());
        assert!(!ours.needs_build());

        ours.end_giving_way_for_test();
        assert!(ours.publish_changes().unwrap().is_none(), "a newer one");
        ours.refresh_callgraph().unwrap().unwrap();
        assert!(ours.own_turn_due(), "a newer publication moved the wait");
        assert!(ours.publish_changes().unwrap().is_some());
        assert!(ours.own_turn_at().is_none());
        assert_eq!(project.cold_builds(), 1);
        let all = [
            "kept",
            "zzfirst",
            "zzsecond",
            "zzunreported0",
            "zzunreported1",
        ];
        assert_answers(&ours, &all);

        // Everything is in the store, and an edit goes on from there.
        let again = project.bind();
        assert!(!again.needs_build());
        assert_eq!(again.changed_paths(), 0);
        assert_answers(&again, &all);
        project.write("src/zzfirst.rs", &caller("zzedited"));
        ours.record_paths(&[b"src/zzfirst.rs".to_vec()]).unwrap();
        ours.refresh_callgraph().unwrap().unwrap();
        assert!(ours.publish_changes().unwrap().is_some());
        assert_answers(&ours, &["kept", "zzedited", "zzsecond"]);
    }

    #[test]
    fn a_graph_nothing_changed_in_is_published_after_its_wait_too() {
        let project = Project::new();
        let ours = project.bind();
        ours.build().unwrap();
        ours.publish_as_older_version_for_test();
        assert!(!ours.adopt_newer_publication().unwrap());
        assert_eq!(ours.changed_paths(), 0);
        assert!(ours.publish_changes().unwrap().is_none());
        ours.end_giving_way_for_test();
        assert!(ours.publish_changes().unwrap().is_some());
        assert!(!project.bind().needs_build());
        assert_answers(&project.bind(), &["kept"]);
    }

    #[test]
    fn a_first_build_is_not_thrown_away_for_an_older_versions_publication() {
        let project = Project::new();
        let older = project.bind();
        super::super::tests::publish_legacy_graph(&older, "older", Some("older"));
        let ours = Arc::new(project.bind());
        assert!(ours.needs_build());
        let hold = hold_build_publication_for_test(project.root.path());
        let building = std::thread::spawn({
            let ours = Arc::clone(&ours);
            move || ours.build()
        });
        hold.wait_until_held();
        // The older version publishes again before the build ends.
        let snapshot = older.family.snapshot().unwrap();
        let state = snapshot.checkout_state(older.checkout).unwrap().unwrap();
        let fragments = (0..state.paths().len()).map(|index| state.fragment(index));
        let state = state
            .clone()
            .with_fragments_for(fragments.collect(), "older, again")
            .unwrap();
        let mut session = older.writer().unwrap();
        let written = session.write_checkout_state(older.checkout, &state);
        let outcome = session
            .publish(&Publication {
                states: vec![written.unwrap()],
                ..Publication::default()
            })
            .unwrap();
        assert_eq!(outcome.sync, aft_store::family::PublishSync::Synced);
        drop(session);
        drop(hold);
        assert!(!building.join().unwrap().unwrap().superseded);
        assert_answers(&ours, &["kept"]);
        assert!(ours.publishes_current_graph_for_test());
    }
}
