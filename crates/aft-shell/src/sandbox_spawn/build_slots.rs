//! Read and lock grants for the operator-configured `prefrontal-build-slot`
//! rustc wrapper, which jailed workers run for every Rust build.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::{
    canonicalize_profile_candidate, cargo_build_settings, profile_candidate_is_file,
    worker_cargo_configs, WorkerJailGrants,
};

/// Build-slot grants for every `prefrontal-build-slot` launcher that a Cargo
/// configuration above the worker's checkouts names as its rustc wrapper.
pub(super) fn worker_build_slot_grants(
    home: &Path,
    project_roots: &[PathBuf],
    policy: &crate::access_policy::AccessPolicy,
) -> WorkerJailGrants {
    let mut grants = WorkerJailGrants::default();
    for (config_path, base) in worker_cargo_configs(home, project_roots) {
        let Some(wrapper) = cargo_build_settings(&config_path)
            .and_then(|build| build.rustc_wrapper)
            .map(PathBuf::from)
        else {
            continue;
        };
        let wrapper = if wrapper.is_absolute() {
            Some(wrapper)
        } else {
            base.map(|base| base.join(wrapper))
        };
        if let Some(wrapper) = wrapper {
            add_build_slot_grants(&wrapper, project_roots, policy, &mut grants);
        }
    }
    grants
}

/// Adds build-slot grants to a relaxed profile's data policy. The relaxed
/// profile has no separate jail grant lists: the launcher's directory and
/// locks become read exceptions to the denied data folder, the locks also
/// write exceptions, and the launcher itself stays write-denied.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn add_build_slot_reads(
    grants: &WorkerJailGrants,
    stores: &mut crate::sandbox_profile::SandboxDataPolicy,
    write_deny: &mut Vec<PathBuf>,
) {
    stores.read_allow.extend(
        grants
            .read_only
            .iter()
            .chain(&grants.read_dirs)
            .chain(&grants.files)
            .cloned(),
    );
    stores.write_allow.extend(grants.files.iter().cloned());
    write_deny.extend(grants.read_only.iter().cloned());
}

/// Retain only the operator-configured `prefrontal-build-slot` launcher's
/// directory: the launcher and its `rustc-lowprio-direct` companion take a
/// slot lock and compile inside the sandbox rather than asking a shared
/// server. The Cargo configuration and launcher directory must be outside
/// every model-writable worktree and inside a private store, where no jailed
/// shell can write.
///
/// The directory is read recursively rather than file by file: the launcher
/// reads its own metadata files (named by the launcher, such as
/// `prefrontal-build-slot.root`), and an exact list that drifts from the
/// launcher's layout fails every Rust build in a jailed worker. The sandbox
/// checks a symlink's target, so a link inside the directory grants nothing
/// outside it. Only the queue and slot locks are writable, file by file, so
/// the directory goes in `read_dirs`, not in the write-denied `read_only`.
pub(super) fn add_build_slot_grants(
    wrapper: &Path,
    project_roots: &[PathBuf],
    policy: &crate::access_policy::AccessPolicy,
    grants: &mut WorkerJailGrants,
) {
    let Ok(wrapper) = canonicalize_profile_candidate(wrapper) else {
        return;
    };
    if wrapper.file_name() != Some(OsStr::new("prefrontal-build-slot"))
        || !profile_candidate_is_file(&wrapper)
    {
        return;
    }
    let Some(dir) = wrapper.parent() else {
        return;
    };
    if project_roots
        .iter()
        .any(|root| root.starts_with(dir) || dir.starts_with(root))
        || !policy
            .private_stores
            .deny
            .iter()
            .any(|deny| dir.starts_with(deny) && dir != deny)
    {
        return;
    }
    let paths = [
        wrapper.clone(),
        dir.join("rustc-lowprio-direct"),
        dir.join("limit"),
    ];
    let Ok(paths) = paths
        .into_iter()
        .map(|path| path.canonicalize())
        .collect::<Result<Vec<_>, _>>()
    else {
        return;
    };
    if paths
        .iter()
        .any(|path| !profile_candidate_is_file(path) || !path.starts_with(dir))
    {
        return;
    }
    let Some(limit) = std::fs::read_to_string(dir.join("limit"))
        .ok()
        .and_then(|value| value.trim().parse::<u16>().ok())
        .filter(|limit| (1..=256).contains(limit))
    else {
        return;
    };
    // Landlock's single-file grants require existing inodes. Provision only
    // the configured queue and slot locks, never a writable directory grant.
    // Include both endpoints so zero-based and one-based slot numbering work.
    let locks = std::iter::once(dir.join("queue.lock"))
        .chain((0..=limit).map(|slot| dir.join(format!("{slot}.lock"))));
    let mut files = Vec::new();
    for path in locks {
        if std::fs::symlink_metadata(&path)
            .is_ok_and(|metadata| !metadata.is_file() || metadata.file_type().is_symlink())
        {
            return;
        }
        if std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .is_err()
        {
            return;
        }
        files.push(path);
    }
    grants.files.extend(files);
    // The wrapper's own path also goes in exactly: a strict sandbox empties
    // RUSTC_WRAPPER and restores only a `prefrontal-build-slot` path it finds
    // listed read-only (see the sandboxed child environment).
    grants.read_only.push(wrapper.clone());
    grants.read_dirs.push(dir.to_path_buf());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "measurement; run alone with an isolated HOME and XDG dirs"]
    fn shell_cpu_macos_worker_profile_measurement() {
        use super::super::{
            absolute_env_path, native_launch, policy_fixture::SandboxFixture, with_worker_jail,
            AuthenticatedPrincipal, SandboxMode, SandboxTaskKind, SpawnPlan,
        };
        use crate::bash_background::profile_steps::measure_profile_steps;
        use std::{collections::BTreeMap, fs, os::unix::fs::symlink, path::PathBuf, time::Instant};

        let home = absolute_env_path("HOME").unwrap().canonicalize().unwrap();
        let isolated = PathBuf::from(std::env::var_os("AFT_SHELL_CPU_ISOLATED_HOME").unwrap());
        assert_eq!(home, isolated.canonicalize().unwrap());
        for key in [
            "CARGO_HOME",
            "RUSTUP_HOME",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
        ] {
            std::env::remove_var(key);
        }
        let pool = home.join(".local/share/cortexkit/alfonso/worktrees");
        let slots = pool.join(".build-slots");
        let container = pool.join("container");
        let project = container.join("worker");
        let cargo = home.join(".cargo");
        let store = home.join("aft-test-store");
        for path in [&slots, &project, &cargo, &store] {
            fs::create_dir_all(path).unwrap();
        }
        let wrapper = slots.join("prefrontal-build-slot");
        fs::write(&wrapper, "operator launcher").unwrap();
        fs::write(slots.join("rustc-lowprio-direct"), "compiler launcher").unwrap();
        fs::write(slots.join("limit"), "32\n").unwrap();
        fs::write(
            cargo.join("config.toml"),
            format!("[build]\nrustc-wrapper = '{}'\n", wrapper.display()),
        )
        .unwrap();
        let ctx = SandboxFixture::strict(project.clone());
        ctx.update_config(|config| config.storage_dir = Some(store.clone()));
        let _launcher = super::super::install_sandbox_launcher_for_test(
            &project,
            std::env::current_exe().unwrap(),
        );
        let io = store.join("bash-tasks/session/bash-0123456789abcdef/io");
        fs::create_dir_all(&io).unwrap();
        crate::effective_path::initialize_process_path();
        assert!(std::process::Command::new("git")
            .arg("init")
            .arg("--quiet")
            .arg(&project)
            .status()
            .unwrap()
            .success());

        let launch = || {
            with_worker_jail(true, || {
                native_launch::resolve_native_launch(
                    &ctx,
                    &AuthenticatedPrincipal::FirstParty,
                    &io,
                    SandboxTaskKind::BashForeground,
                    SandboxMode::Strict,
                    |error| panic!("native profile refused: {error}"),
                )
            })
        };
        let profile = |plan| match plan {
            SpawnPlan::Launcher { profile, .. } => profile,
            _ => panic!("native launch did not return a launcher"),
        };
        const CALLS: u32 = 30;
        for entries in [16, 128, 512] {
            for index in 0..entries {
                let entry = container.join(format!("entry-{index}"));
                if !entry.exists() {
                    if index % 8 == 0 {
                        symlink(&project, entry).unwrap();
                    } else {
                        fs::create_dir(entry).unwrap();
                    }
                }
            }
            let warm = profile(launch());
            assert!(warm.writable_files.contains(&slots.join("32.lock")));
            super::super::cleanup_task_temp_dir(&warm.temp_dir).unwrap();
            let mut phases = BTreeMap::<_, f64>::new();
            let mut launch_us = 0.0;
            let mut serialize_us = 0.0;
            for _ in 0..CALLS {
                let started = Instant::now();
                let (plan, steps) = measure_profile_steps(launch);
                launch_us += started.elapsed().as_secs_f64() * 1e6;
                let profile = profile(plan);
                for (phase, elapsed) in steps {
                    *phases.entry(phase).or_default() +=
                        elapsed.as_secs_f64() * 1e6 / f64::from(CALLS);
                }
                let started = Instant::now();
                std::hint::black_box(serde_json::to_vec(&profile).unwrap());
                serialize_us += started.elapsed().as_secs_f64() * 1e6;
                super::super::cleanup_task_temp_dir(&profile.temp_dir).unwrap();
            }
            eprintln!("SHELL_CPU macos slots=32 pool_entries={entries} native_launch_us/call={:.2} serialize_us/call={:.2} phase_us/call={phases:?}", launch_us / f64::from(CALLS), serialize_us / f64::from(CALLS));
        }
    }

    #[test]
    #[ignore = "measurement; run alone with an isolated HOME and XDG dirs"]
    fn shell_cpu_worker_jail_grants_measurement() {
        use super::super::worker_jail_grants;
        use std::{fs, hint::black_box, time::Instant};

        let home = tempfile::tempdir().unwrap();
        let home = home.path().canonicalize().unwrap();
        for key in [
            "CARGO_HOME",
            "RUSTUP_HOME",
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
        ] {
            std::env::remove_var(key);
        }
        let slots = home.join(".local/share/cortexkit/alfonso/worktrees/.build-slots");
        let project = slots.with_file_name("container").join("checkout");
        let cargo = home.join(".cargo");
        for path in [&slots, &project, &cargo] {
            fs::create_dir_all(path).unwrap();
        }
        let wrapper = slots.join("prefrontal-build-slot");
        fs::write(&wrapper, "operator launcher").unwrap();
        fs::write(slots.join("rustc-lowprio-direct"), "compiler launcher").unwrap();
        fs::write(
            cargo.join("config.toml"),
            format!("[build]\nrustc-wrapper = '{}'\n", wrapper.display()),
        )
        .unwrap();
        let roots = vec![project];
        let policy = crate::access_policy::AccessPolicy::from_config(
            &crate::config::Config::default(),
            &home.join("store"),
            roots.clone(),
            &home,
        );
        const CALLS: u32 = 200;
        for n in [2, 32, 128] {
            fs::write(slots.join("limit"), n.to_string()).unwrap();
            let grants = worker_jail_grants(&home, &roots, &[], &policy);
            assert_eq!(
                grants.files.len(),
                n + 2 + super::super::CARGO_HOME_FILES.len()
            );
            let start = Instant::now();
            for _ in 0..CALLS {
                black_box(worker_jail_grants(&home, &roots, &[], &policy));
            }
            eprintln!(
                "SHELL_CPU jail_slots={n} wall_us/call={:.2}",
                start.elapsed().as_secs_f64() * 1e6 / f64::from(CALLS)
            );
        }
    }

    #[test]
    fn worker_build_slot_grants_read_the_launcher_directory_and_reject_model_writable_launchers() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        let store = home.join(".local/share/cortexkit");
        let project = store.join("alfonso/worktrees/container/own");
        // Prefrontal's layout: the launcher sits beside the worktree
        // containers and names its own metadata files after itself.
        let slots = store.join("alfonso/worktrees/.build-slots");
        for path in [&project, &slots] {
            std::fs::create_dir_all(path).unwrap();
        }
        for name in [
            "prefrontal-build-slot",
            "rustc-lowprio-direct",
            "prefrontal-build-slot.root",
            "prefrontal-build-slot.cache",
        ] {
            std::fs::write(slots.join(name), "operator-owned").unwrap();
        }
        std::fs::write(slots.join("limit"), "2\n").unwrap();
        let policy = crate::access_policy::AccessPolicy::from_config(
            &crate::config::Config::default(),
            &store.join("aft"),
            vec![project.clone()],
            &home,
        );
        let mut grants = WorkerJailGrants::default();
        add_build_slot_grants(
            &slots.join("prefrontal-build-slot"),
            &[project.clone()],
            &policy,
            &mut grants,
        );
        assert_eq!(
            grants.files,
            ["queue.lock", "0.lock", "1.lock", "2.lock"].map(|name| slots.join(name))
        );
        assert_eq!(grants.read_only, [slots.join("prefrontal-build-slot")]);
        assert_eq!(grants.read_dirs, [slots.clone()]);
        assert!(grants.roots.is_empty() && grants.caches.is_empty());
        let mut refused = WorkerJailGrants::default();
        add_build_slot_grants(
            &slots.join("prefrontal-build-slot"),
            &[slots.clone()],
            &policy,
            &mut refused,
        );
        assert_eq!(
            refused,
            WorkerJailGrants::default(),
            "a model-writable launcher must never be pinned"
        );
        #[cfg(unix)]
        {
            std::fs::remove_file(slots.join("rustc-lowprio-direct")).unwrap();
            std::fs::write(home.join("secret"), "secret").unwrap();
            std::os::unix::fs::symlink(home.join("secret"), slots.join("rustc-lowprio-direct"))
                .unwrap();
            add_build_slot_grants(
                &slots.join("prefrontal-build-slot"),
                &[project],
                &policy,
                &mut refused,
            );
            assert_eq!(
                refused,
                WorkerJailGrants::default(),
                "a companion that links outside the launcher directory must not be pinned"
            );
        }
    }
}
