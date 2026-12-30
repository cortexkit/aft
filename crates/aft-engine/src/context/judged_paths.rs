use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use crate::access_policy::{self, AccessDecision, AccessOperation, AccessPolicy, AskRoute};
use crate::config::Config;
use crate::protocol::Response;
use aft_db::judged_call::JudgedUse;

use super::ReadPathPurpose;

impl super::AppContext {
    /// Remember what the path checks of the call on this thread decide, until
    /// the guard is dropped (see [`crate::context::confinement`]). `restricted`
    /// says that the call may not leave the project, whatever the setting is.
    /// The call's route, its scope and what it may use of the saved
    /// permissions have to be installed before, because other threads can't
    /// see them.
    #[must_use]
    pub fn judged_call_guard(
        &self,
        restricted: bool,
    ) -> crate::context::confinement::JudgedCallGuard {
        self.register_closed_places();
        let config = Arc::clone(&self.config());
        let storage = self.storage_dir();
        let root = config
            .project_root
            .as_ref()
            .map(|root| self.resolved_path_restriction_root(root));
        let scope_grants_denial = access_policy::scope_grants_denial();
        let cannot_ask = self.cannot_ask();
        let worker = access_policy::called_by_attested_worker();
        let outside_route = access_policy::capture_outside_route_policy();
        let allow_head_reads = !restricted
            && !worker
            && matches!(
                self.ask_route(),
                AskRoute::Consent { .. } | AskRoute::Unavailable
            )
            && access_policy::linked_worktree::head_session().is_some()
            && config.file_access.outside_project == crate::config::OutsideProject::AskToChange;
        crate::context::confinement::judged_call_guard(move || {
            let _grants = access_policy::scope_grants_guard(scope_grants_denial);
            let home = aft_base::read_deny::home_folder();
            let anywhere = root.is_none();
            let mut policy = AccessPolicy::from_config_for_route(
                &config,
                &storage,
                root.into_iter().collect(),
                &home,
                outside_route,
            );
            if worker {
                policy.limit_to_worker();
            }
            if allow_head_reads {
                policy.allow_head_file_reads();
            }
            if cannot_ask && policy.outside == AccessDecision::Allow {
                policy.set_outside(AccessDecision::Ask);
            }
            if anywhere {
                // Without a project there is no outside, as for checked paths.
                policy.set_outside(AccessDecision::Allow);
            }
            if restricted {
                policy.set_outside(AccessDecision::Deny(
                    access_policy::AccessDenial::OutsideRoots,
                ));
            }
            policy
        })
    }

    /// Tell the check of opened files which places the current settings close.
    /// Every access policy does that too, but a search without a path reads
    /// files before one is built, and an index is filled without any.
    pub(super) fn register_closed_places(&self) {
        /// Settings whose places are registered. A weak reference keeps the
        /// address from being used again for other settings.
        static REGISTERED: parking_lot::Mutex<Vec<Weak<Config>>> =
            parking_lot::Mutex::new(Vec::new());
        let config = Arc::clone(&self.config());
        let known = Arc::downgrade(&config);
        if REGISTERED.lock().iter().any(|entry| entry.ptr_eq(&known)) {
            return;
        }
        let storage = self.storage_dir();
        let home = aft_base::read_deny::home_folder();
        let register = move || {
            // Building a policy registers its places.
            let roots = config.project_root.iter().cloned().collect();
            AccessPolicy::from_config(&config, &storage, roots, &home);
        };
        let done = if crate::bounded_io::current().is_some() {
            crate::bounded_io::run(Path::new("."), None, move |_| Ok(register()))
        } else {
            Ok(register())
        };
        match done {
            Ok(()) => {
                let mut registered = REGISTERED.lock();
                registered.retain(|entry| entry.strong_count() > 0);
                registered.push(known);
            }
            // The next call tries again.
            Err(error) => crate::slog_warn!("could not look up the closed folders: {error}"),
        }
    }

    /// [`Self::judged_call_guard`] for a request that can be part of a call
    /// which already has a record. That one stays: it knows who is calling, and
    /// how much of the project the caller may leave.
    #[must_use]
    pub fn judged_request_guard(&self) -> Option<crate::context::confinement::JudgedCallGuard> {
        crate::context::confinement::judged_call()
            .is_none()
            .then(|| self.judged_call_guard(false))
    }

    /// Validate a write location without following its final path component.
    ///
    /// Checkpoint creation and restore use this mode because the final component
    /// is the object being preserved or replaced. Following a symlink there would
    /// authorize its target and change the stored snapshot key. Every ancestor is
    /// still resolved so a symlinked parent cannot escape the project root.
    pub fn validate_write_location(&self, req_id: &str, path: &Path) -> Result<PathBuf, Response> {
        self.authorize_write_location(req_id, path)
            .map(|(location, _)| location)
    }

    /// Finish the check of a path that `policy` or the person allowed: probe
    /// that it can be reached, and remember `identity` as the place that this
    /// call may open for `path`.
    pub(super) fn admit_checked_path(
        &self,
        req_id: &str,
        (path, identity): (&Path, PathBuf),
        policy: &Arc<AccessPolicy>,
        (operation, preserve_final): (AccessOperation, bool),
        (purpose, needs_probe): (ReadPathPurpose, bool),
    ) -> Result<PathBuf, Response> {
        // The files-table reader opens ordinary discovered files on a bounded
        // helper and checks the handle before reading. A separate path stat
        // here would only probe reachability a second time.
        if needs_probe || !matches!(purpose, ReadPathPurpose::OutlineFile) {
            crate::bounded_io::probe_access(req_id, &identity)?;
        }
        let Some(call) = crate::context::confinement::judged_call() else {
            return Ok(identity);
        };
        let judged_use = match (operation, preserve_final) {
            (_, true) => JudgedUse::WriteEntry,
            (AccessOperation::Write, false) => JudgedUse::WriteContent,
            (AccessOperation::Read, false) => JudgedUse::Read,
        };
        let member = matches!(
            purpose,
            ReadPathPurpose::IndexMember(_) | ReadPathPurpose::OutlineFile
        );
        // Files are also opened on threads without this call's route, where
        // the policy can't see that nobody could be asked. The exemption for
        // the session's own scratch was for this path alone.
        let cannot_ask = policy.outside == AccessDecision::Allow && self.cannot_ask();
        let policy = if cannot_ask || policy.standalone_owned_scratch {
            let mut plain = AccessPolicy::clone(policy);
            plain.standalone_owned_scratch = false;
            if cannot_ask {
                plain.set_outside(AccessDecision::Ask);
            }
            &Arc::new(plain)
        } else {
            policy
        };
        let context = std::ptr::from_ref(self) as usize;
        call.record(context, policy, path, &identity, judged_use, member);
        if judged_use == JudgedUse::WriteEntry {
            if let Some(real) = name_on_disk(&identity) {
                call.record(context, policy, &real, &real, judged_use, member);
            }
        }
        Ok(identity)
    }

    /// Whether nobody can be asked for permission in the call on this thread.
    fn cannot_ask(&self) -> bool {
        matches!(
            self.ask_route(),
            AskRoute::Missing | AskRoute::Unavailable | AskRoute::Fork { .. } | AskRoute::Deny
        )
    }
}

/// The entry `path` under its name on disk, if that is written differently:
/// macOS and Windows find a file by its name in another case too, and Windows
/// by its short name. A checked entry keeps the name as it was written, but
/// the saved versions of a file are kept under the name on disk.
fn name_on_disk(path: &Path) -> Option<PathBuf> {
    if !cfg!(any(target_os = "macos", windows))
        || std::fs::symlink_metadata(path)
            .ok()?
            .file_type()
            .is_symlink()
    {
        return None;
    }
    let real = crate::policy_path::try_policy_path(path).ok()?;
    (real != path && real.parent() == path.parent()).then_some(real)
}

#[cfg(all(test, any(target_os = "macos", windows)))]
#[test]
fn an_entry_in_another_case_is_also_recorded_under_its_name_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::policy_path::policy_path(dir.path());
    std::fs::write(root.join("File.txt"), "").unwrap();
    if !root.join("FILE.TXT").exists() {
        return; // This volume distinguishes case.
    }
    let ctx = super::AppContext::new(
        Box::new(crate::language::StubProvider),
        crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(root.join("store")),
            ..Default::default()
        },
    );
    let _judged = ctx.judged_call_guard(false);
    ctx.validate_write_location("write", &root.join("FILE.TXT"))
        .unwrap();
    let places = aft_base::call_places::current().unwrap();
    for name in ["FILE.TXT", "File.txt"] {
        let entry = root.join(name);
        assert_eq!(places.entry_target(&entry), Some(entry));
    }
}

#[cfg(test)]
#[test]
fn other_threads_judge_a_call_by_what_its_own_thread_may_use() {
    use crate::context::confinement::{judged_call, with_root};
    use access_policy::{ask_route_guard, scope_grants_guard, ScopeGrantsDenial};
    use aft_base::call_places::CallPlaces;
    let dir = tempfile::tempdir().unwrap();
    let base = crate::policy_path::policy_path(dir.path());
    let root = base.join("project");
    std::fs::create_dir(&root).unwrap();
    let mut config = crate::config::Config {
        project_root: Some(root.clone()),
        storage_dir: Some(base.join("store")),
        ..Default::default()
    };
    config.file_access.outside_project = crate::config::OutsideProject::Allow;
    let ctx = super::AppContext::new(Box::new(crate::language::StubProvider), config);
    // Whether the running call may read a file outside, asked on a new thread.
    let admits = || {
        let judged = judged_call().unwrap();
        let (named, opened) = (root.join("folder/file"), base.join("outside/file"));
        std::thread::spawn(move || {
            assert!(judged.admits_read(&named, &named));
            judged.admits_read(&named, &opened)
        })
        .join()
        .unwrap()
    };
    {
        let _judged = ctx.judged_call_guard(false);
        assert!(admits());
        // A request inside the call keeps the record of the call.
        let record = judged_call().unwrap();
        assert!(ctx.judged_request_guard().is_none());
        assert!(Arc::ptr_eq(&record, &judged_call().unwrap()));
        // A confined call is judged as strictly as the paths it names.
        let confined = with_root(&ctx, "confined", || {
            assert!(ctx.judged_request_guard().is_none());
            Ok(admits())
        });
        assert!(!confined.unwrap());
        assert!(Arc::ptr_eq(&record, &judged_call().unwrap()));
    }
    {
        let _grants = scope_grants_guard(Some(ScopeGrantsDenial::Flow));
        let _judged = ctx.judged_call_guard(false);
        assert!(!admits());
    }
    let _route = ask_route_guard(Some(AskRoute::Deny));
    let _judged = ctx.judged_call_guard(false);
    assert!(!admits());
}
