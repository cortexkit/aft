use super::*;

#[derive(Clone, Copy)]
enum Reason {
    Changed,
    RetryGrammar,
    DigestMismatch { refresh: bool },
}

impl Checkout {
    pub(in crate::data_layer::checkout) fn record_paths_under(
        &self,
        paths: &[Vec<u8>],
        retry_grammar: bool,
        policy: &ScanPolicy,
    ) -> Result<(), DataError> {
        let reason = if retry_grammar {
            Reason::RetryGrammar
        } else {
            Reason::Changed
        };
        self.record_paths_for(paths, reason, policy)
    }

    pub(in crate::data_layer::checkout) fn rerecord_paths(
        &self,
        paths: &[Vec<u8>],
        refresh: bool,
    ) -> Result<(), DataError> {
        self.record_paths_for(
            paths,
            Reason::DigestMismatch { refresh },
            &self.layer.policy,
        )
    }

    fn record_paths_for(
        &self,
        paths: &[Vec<u8>],
        reason: Reason,
        policy: &ScanPolicy,
    ) -> Result<(), DataError> {
        if paths.is_empty() {
            return Ok(());
        }
        self.layer.engines.touch(&self.engine);
        let _order = self.recording.lock().expect("no panics while holding it");
        let scopes = self.recording_scopes(paths);
        // A build may publish while this scan runs. Apply its changes only
        // to the publication it started from, and scan again otherwise.
        let mut reports = Some(paths);
        loop {
            if policy.cancelled() {
                return Err(DataError::Cancelled);
            }
            let Some((base, generation)) = self.recording_base(reports.take()) else {
                return Ok(());
            };
            let forced = matches!(reason, Reason::DigestMismatch { .. })
                .then(|| base.without_scan_members(paths));
            let (state, mut changed, updated, mut read) =
                self.scan_recording(forced.as_ref().unwrap_or(&base), scopes.as_deref(), policy)?;
            match reason {
                Reason::Changed => {}
                Reason::DigestMismatch { .. } => {
                    // The scan's comparison base omitted these paths. Apply
                    // their recorded deletions too, against the real base.
                    changed.extend(
                        paths
                            .iter()
                            .filter(|path| base.get(path).is_some())
                            .cloned(),
                    );
                }
                Reason::RetryGrammar => {
                    for path in paths {
                        let Some(record) = state.get(path) else {
                            continue;
                        };
                        let Ok(relative) = std::str::from_utf8(path) else {
                            continue;
                        };
                        let Ok(bytes) = crate::project_content::read_for(&self.root, relative)
                        else {
                            continue;
                        };
                        if ContentKey::of(&bytes) == record.content {
                            read.insert(path.clone(), (record.content, bytes));
                            changed.push(path.clone());
                        }
                    }
                }
            }
            if !matches!(reason, Reason::Changed) {
                changed.sort_unstable();
                changed.dedup();
            }
            // The refresh that just requested a rerecord can use what this
            // scan proved, even if an editor saves the same path again soon.
            let keep = if matches!(reason, Reason::DigestMismatch { refresh: true }) {
                paths
            } else {
                &[]
            };
            if self.apply_scan(
                &base,
                generation,
                (state, changed, updated, read),
                policy,
                keep,
            )? {
                return Ok(());
            }
        }
    }
}
