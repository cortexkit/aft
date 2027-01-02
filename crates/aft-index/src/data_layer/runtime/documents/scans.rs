use super::*;

pub(in crate::data_layer::runtime) const MAX_PICTURES: usize = if cfg!(target_os = "macos") {
    5000
} else {
    1000
};
pub(super) struct Round {
    pub remaining: VecDeque<PathBuf>,
    pub list: DocumentList,
    pub(super) checkpoint: Checkpoint,
}

impl Work {
    pub(super) fn scan_round(self: &Arc<Self>) -> bool {
        let (settings, mut round) = {
            let mut state = self.documents.state.lock();
            if state.dirty || state.round.is_some() || state.scans_waiting {
                return false;
            }
            let Some(settings) = state.settings.clone().filter(|settings| settings.scans) else {
                return false;
            };
            let Some(round) = state.scans.take() else {
                return false;
            };
            (settings, round)
        };
        let root = self.checkout.root();
        if !aft_base::git_probe::repository_absence_confirmed(root) {
            return false;
        }
        if self.documents_stopped() || self.documents.checkpoint_requested.load(Ordering::Acquire) {
            self.save_scan_round(&settings, round);
            return false;
        }
        if !aft_documents::process::scans_can_fill() {
            self.save_scan_round(&settings, round);
            self.retry_scans(Duration::from_secs(30));
            return false;
        }

        let _deny = crate::data_layer::read_fence::read_deny_guard(
            &settings.read_deny,
            &aft_base::read_deny::home_folder(),
        );
        let _own = aft_base::project_content::work_for_project(root);
        for _ in 0..SLICE_FILES {
            if !self.scan_round_matches(&settings) {
                return false;
            }
            if self.documents_stopped()
                || self.documents.checkpoint_requested.load(Ordering::Acquire)
                || self.documents_fill_paused()
            {
                break;
            }
            let Some(path) = round.remaining.pop_front() else {
                break;
            };
            let Ok(relative) = path.strip_prefix(root) else {
                continue;
            };
            let picture = Format::candidate(&path, true).is_some_and(Format::is_picture);
            let identity = NativeStat::read(&path)
                .ok()
                .and_then(|stamp| round.list.known(relative, &stamp));
            if aft_base::read_deny::holds_target(&path)
                || (if picture {
                    !crate::document_plane::picture_can_fill(root, &path)
                        || identity
                            .is_some_and(|identity| !identity.might_have_scans(&settings.cache))
                } else {
                    !identity.is_some_and(|identity| identity.might_have_scans(&settings.cache))
                })
            {
                continue;
            }
            let deadline = Instant::now() + Duration::from_secs(21);
            let Ok(open) = source::OpenDocument::open_search(&path, deadline) else {
                continue;
            };
            let stamp = open.stamp.clone();
            let Ok(mut input) = open.prepare(&path, &settings.cache, deadline) else {
                continue;
            };
            if !self.scan_round_matches(&settings) {
                return false;
            }
            if self.documents_stopped()
                || self.documents.checkpoint_requested.load(Ordering::Acquire)
            {
                round.remaining.push_front(path);
                break;
            }
            let progress = input.scan_one(&settings.cache, &settings.model_storage, deadline);
            if picture && identity.is_none() {
                if let Some((stamp, identity)) = stamp.zip(input.extract(&settings.cache, deadline))
                {
                    round.list.insert(relative.to_owned(), stamp, identity);
                    round.checkpoint.pending += 1;
                }
            }
            match progress {
                source::IdleScan::Done => {}
                source::IdleScan::More => round.remaining.push_front(path),
                source::IdleScan::Wait => {
                    round.remaining.push_front(path);
                    self.save_scan_round(&settings, round);
                    // Yield the root's maintenance lane while a tool is using
                    // the reader or the machine is between power sources.
                    self.retry_scans(Duration::from_secs(2));
                    return false;
                }
            }
            break;
        }
        self.save_scan_round(&settings, round);
        true
    }

    fn scan_round_matches(&self, settings: &Arc<Settings>) -> bool {
        let state = self.documents.state.lock();
        !state.dirty
            && state
                .settings
                .as_ref()
                .is_some_and(|now| Arc::ptr_eq(now, settings))
    }

    fn save_scan_round(&self, settings: &Arc<Settings>, mut round: Round) {
        let still_current = |state: &State| {
            !state.dirty
                && state
                    .settings
                    .as_ref()
                    .is_some_and(|now| Arc::ptr_eq(now, settings))
        };
        let mut state = self.documents.state.lock();
        if !still_current(&state) {
            return;
        }
        if self.documents_fill_paused() && !self.documents_must_save() {
            state.scans = Some(round);
            return;
        }
        let now = Instant::now();
        let force = round.remaining.is_empty()
            || self.documents_stopped()
            || self.documents.checkpoint_requested.load(Ordering::Acquire);
        if round.checkpoint.due(round.list.len(), now, force) {
            let publication = Publication::reserve(&settings.cache, self.checkout.root());
            (state, ()) = self.documents.publish_outside_state(state, || {
                round.checkpoint.write(&round.list, publication, now);
            });
        }
        if still_current(&state) && !round.remaining.is_empty() {
            state.scans = Some(round);
        }
    }

    fn retry_scans(self: &Arc<Self>, after: Duration) {
        {
            let mut state = self.documents.state.lock();
            if state.scans.is_none() || state.scans_waiting {
                return;
            }
            state.scans_waiting = true;
        }
        let work = Arc::downgrade(self);
        if std::thread::Builder::new()
            .name("document-scan-wake".into())
            .spawn(move || {
                std::thread::sleep(after);
                if let Some(work) = work.upgrade() {
                    work.documents.state.lock().scans_waiting = false;
                    work.start_documents();
                }
            })
            .is_err()
        {
            self.documents.state.lock().scans_waiting = false;
        }
    }
}
