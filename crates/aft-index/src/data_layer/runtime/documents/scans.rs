use super::*;
use std::path::Path;

pub(super) const MAX_PICTURES: usize = if cfg!(target_os = "macos") {
    5000
} else {
    1000
};
const MIN_BYTES: u64 = 30 * 1024;

pub(super) fn idle_picture(path: &Path) -> bool {
    let excluded = path
        .parent()
        .into_iter()
        .flat_map(Path::components)
        .any(|component| {
            let name = component.as_os_str().to_string_lossy().to_ascii_lowercase();
            [".photoslibrary", ".lrdata", ".aplibrary", ".app"]
                .iter()
                .any(|ending| name.ends_with(ending))
                || matches!(
                    name.as_str(),
                    "applications"
                        | "application support"
                        | "appdata"
                        | "program files"
                        | "program files (x86)"
                        | "windowsapps"
                        | "cache"
                        | "caches"
                        | ".cache"
                )
        });
    !excluded
        && std::fs::symlink_metadata(path).is_ok_and(|meta| {
            meta.is_file() && (MIN_BYTES..=aft_documents::PICTURE_FILE_BYTES).contains(&meta.len())
        })
        && aft_base::cloud_files::require_local(path).is_ok()
}

#[cfg(test)]
#[test]
fn pictures_idle_skips_small_files_and_library_application_and_cache_trees() {
    let root = tempfile::tempdir().unwrap();
    for (name, bytes, expected) in [
        ("mail.jpg", MIN_BYTES, true),
        ("tiny.jpg", MIN_BYTES - 1, false),
        ("Family.PhotosLibrary/mail.jpg", MIN_BYTES, false),
        ("Catalog.lrdata/mail.jpg", MIN_BYTES, false),
        ("Mail.aplibrary/mail.jpg", MIN_BYTES, false),
        ("Suite.app/Contents/mail.jpg", MIN_BYTES, false),
        ("AppData/Local/mail.jpg", MIN_BYTES, false),
        (".cache/mail.jpg", MIN_BYTES, false),
    ] {
        let path = root.path().join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0; bytes as usize]).unwrap();
        assert_eq!(idle_picture(&path), expected, "{name}");
    }
}

pub(super) struct Round {
    pub remaining: VecDeque<PathBuf>,
    pub list: DocumentList,
    pub since_write: usize,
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
        if !aft_base::git_probe::repository_absence_confirmed(root) || self.documents_stopped() {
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
            if self.documents_stopped() || !self.scan_round_matches(&settings) {
                return false;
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
                    !idle_picture(&path)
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
            if self.documents_stopped() || !self.scan_round_matches(&settings) {
                return false;
            }
            let progress = input.scan_one(&settings.cache, &settings.model_storage, deadline);
            if picture && identity.is_none() {
                if let Some((stamp, identity)) = stamp.zip(input.extract(&settings.cache, deadline))
                {
                    round.list.insert(relative.to_owned(), stamp, identity);
                    round.since_write += 1;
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
        let mut state = self.documents.state.lock();
        if !state.dirty
            && state
                .settings
                .as_ref()
                .is_some_and(|now| Arc::ptr_eq(now, settings))
        {
            if round.since_write > 0
                && (round.remaining.is_empty() || round.since_write >= CHECKPOINT_FILES)
            {
                if round
                    .list
                    .publish(&settings.cache, self.checkout.root())
                    .is_ok()
                {
                    round.since_write = 0;
                }
            }
            if !round.remaining.is_empty() {
                state.scans = Some(round);
            }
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
