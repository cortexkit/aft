use super::*;

type SessionOrder = Arc<Mutex<Option<u128>>>;
static SESSION_ORDERS: LazyLock<Mutex<HashMap<PathBuf, SessionOrder>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[cfg(test)]
thread_local! {
    static TEST_CLOCK_NS: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn with_clock_for_test<R>(now: u64, run: impl FnOnce() -> R) -> R {
    struct Reset(Option<u64>);
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_CLOCK_NS.set(self.0);
        }
    }
    let _reset = Reset(TEST_CLOCK_NS.replace(Some(now)));
    run()
}

pub(super) fn current_timestamp_nanos() -> u64 {
    #[cfg(test)]
    if let Some(now) = TEST_CLOCK_NS.with(std::cell::Cell::get) {
        return now;
    }
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    nanos.min(u128::from(u64::MAX)) as u64
}

impl BackupStore {
    pub(super) fn session_order_lock(&self, session: &str) -> Option<SessionOrder> {
        let directory = crate::path_identity::canonicalize_normalized(&self.session_dir(session)?);
        Some(Arc::clone(
            SESSION_ORDERS
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(directory)
                .or_default(),
        ))
    }

    pub(super) fn seed_session_order(&self, session: &str) {
        if let Some(lock) = self.session_order_lock(session) {
            let mut highest = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if highest.is_none() {
                *highest = Some(self.highest_saved_order(session));
            }
        }
    }

    /// The newest order in the session's saved history. One damaged or slow
    /// record must not stop edits of other files, so a scan that fails counts
    /// what it saw. The order is then only wrong if the clock went back, too.
    fn highest_saved_order(&self, session: &str) -> u128 {
        let mut highest = self
            .all_skips(session)
            .into_iter()
            .map(|entry| entry.order)
            .max()
            .unwrap_or(0);
        if let Some(dir) = self.session_dir(session) {
            let scanned = stack_discovery::discover_session_stacks_with(
                &dir,
                &self.discovery_limits(BackupIoBudget::request()),
                |meta, count| {
                    let entries = meta
                        .get("entries")
                        .and_then(serde_json::Value::as_array)
                        .map_or(&[] as &[serde_json::Value], Vec::as_slice);
                    let usable = entries.len().min(count);
                    for (index, entry) in entries[..usable].iter().enumerate() {
                        highest = highest.max(backup_head_from_meta(Some(entry), index).order);
                    }
                    if usable < count {
                        // The old layout can give a count with no metadata for
                        // individual entries. Their fallback order is the index.
                        highest = highest.max(backup_head_from_meta(None, count - 1).order);
                    }
                },
            );
            if let Err(error) = scanned {
                crate::slog_warn!(
                    "could not read all undo history of a session for its order: {error}"
                );
            }
        }
        highest
    }

    // Keep the lock until the entry is written. One process scans a session's
    // existing history only once; concurrent writers in another process are
    // not in this order if their wall clock moves backwards.
    pub(super) fn order_above_session(
        &self,
        session: &str,
        proposed: u128,
        shared: Option<&mut Option<u128>>,
    ) -> Result<u128, AftError> {
        let highest = match shared.as_deref() {
            Some(Some(highest)) => *highest,
            _ if self.storage_dir.is_some() => self.highest_saved_order(session),
            _ => self
                .entries
                .get(session)
                .into_iter()
                .flat_map(|files| files.values())
                .flatten()
                .map(|entry| entry.order)
                .chain(self.all_skips(session).into_iter().map(|entry| entry.order))
                .max()
                .unwrap_or(0),
        };
        let order = proposed.max(highest.checked_add(1).ok_or_else(|| AftError::IoError {
            path: session.to_owned(),
            message: "undo history order is exhausted".to_owned(),
        })?);
        if let Some(shared) = shared {
            *shared = Some(order);
        }
        Ok(order)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_damaged_record_of_one_file_does_not_stop_edits_of_another() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let [damaged, other] = ["damaged.txt", "other.txt"].map(|name| {
            let path = project.path().join(name);
            std::fs::write(&path, "before").unwrap();
            path
        });
        let mut store = BackupStore::new();
        store.set_storage_dir(storage.path().to_path_buf());
        store.set_temp_path_policy_for_tests(false);
        store
            .snapshot_with_op("s", &damaged, "edit", Some("first"))
            .unwrap()
            .unwrap();
        let session = store.session_dir("s").unwrap();
        let meta = std::fs::read_dir(&session)
            .unwrap()
            .map(|entry| entry.unwrap().path().join("meta.json"))
            .find(|path| path.exists())
            .unwrap();
        std::fs::write(meta, "{").unwrap();
        *store.session_order_lock("s").unwrap().lock().unwrap() = None;

        store
            .snapshot_with_op("s", &other, "edit", Some("second"))
            .unwrap()
            .unwrap();
        assert_eq!(store.try_history("s", &other).unwrap().len(), 1);
    }

    #[test]
    fn clock_rollback_orders_new_undo_after_saved_stacks() {
        let storage = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let old = project.path().join("old.txt");
        let new = project.path().join("new.txt");
        for path in [&old, &new] {
            std::fs::write(path, "before").unwrap();
        }
        let make_store = || {
            let mut store = BackupStore::new();
            store.set_storage_dir(storage.path().to_path_buf());
            store.set_temp_path_policy_for_tests(false);
            store
        };
        let mut store = make_store();
        let future = 1_000_000_000_000;
        TEST_CLOCK_NS.with(|clock| clock.set(Some(future)));
        store
            .snapshot_with_op("s", &old, "old edit", Some("old"))
            .unwrap()
            .unwrap();
        let old_order = store.try_history("s", &old).unwrap()[0].order;
        // Keep only the durable stacks, as a new process would see them.
        *store.session_order_lock("s").unwrap().lock().unwrap() = None;
        drop(store);
        let mut store = make_store();
        TEST_CLOCK_NS.with(|clock| clock.set(Some(future - 1)));
        store
            .snapshot_with_op("s", &new, "new edit", Some("new"))
            .unwrap()
            .unwrap();
        TEST_CLOCK_NS.with(|clock| clock.set(None));
        assert_eq!(store.try_history("s", &old).unwrap()[0].order, old_order);
        assert_eq!(
            store.try_history("s", &new).unwrap()[0].order,
            old_order + 1
        );
        assert_eq!(
            store.preview_last_operation_paths("s").unwrap(),
            vec![canonicalize_key(&new)]
        );
    }
}
