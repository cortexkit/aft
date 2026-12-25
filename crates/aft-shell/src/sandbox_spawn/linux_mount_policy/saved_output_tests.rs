//! What a sandboxed command may read of the tool outputs that a runner saved.
//! The profile is the one a launch gets. Its Seatbelt text is rendered on every
//! Unix system, so Linux tests cover the macOS rules too.

use std::path::{Path, PathBuf};

use cortexkit_role_llm_runner::saved_output;

use super::super::native_profile::{native_profile, NativeBackend};
use super::super::policy_fixture::{in_isolated_policy_home, SandboxFixture};
use super::super::{
    build_native_profile, cleanup_task_temp_dir, with_worker_jail, AuthenticatedPrincipal,
};
use crate::config::SandboxMode;
use crate::sandbox_profile::SandboxProfile;
use crate::saved_outputs::{self, Route};

#[test]
fn a_command_reads_only_its_sessions_folder_of_saved_outputs() {
    if !in_isolated_policy_home(
        "sandbox_spawn::linux_mount_policy::saved_output_tests::a_command_reads_only_its_sessions_folder_of_saved_outputs",
    ) {
        return;
    }
    // This test has its process to itself. The build's own target folder holds
    // the running test program, which a worker may not write.
    std::env::remove_var("CARGO_TARGET_DIR");
    let home = PathBuf::from(std::env::var_os("HOME").unwrap())
        .canonicalize()
        .unwrap();
    let data = home.join(".local/share/cortexkit");
    let bundle = home.join("store/session/bash-1111111111111111");
    let account = home.join("account");
    // The second project contains the data folder.
    let projects = [home.join("project"), home.join(".local")];
    for folder in projects.iter().chain([&data, &bundle, &account]) {
        std::fs::create_dir_all(folder).unwrap();
    }
    let folder = |session| saved_output::folder(&data, "runner-a", "harness-a", session).unwrap();
    let (own, other) = (folder("session-1"), folder("session-2"));
    let hosts = projects.map(SandboxFixture::strict);
    let profile = |(host, worker, mode): (usize, bool, SandboxMode)| -> SandboxProfile {
        let _route = saved_outputs::enter(Some(Route {
            harness: "harness-a".into(),
            session: "session-1".into(),
        }));
        // How often this build prepares the marker folder of the worker jail.
        let markers =
            usize::from(!(worker && mode == SandboxMode::Standard && cfg!(target_os = "linux")));
        let principal = AuthenticatedPrincipal::FirstParty;
        let profile =
            crate::worker_jail_canary::with_test_preparation_home(&account, markers, || {
                with_worker_jail(worker, || {
                    build_native_profile(&hosts[host], &principal, &bundle, mode)
                })
            })
            .unwrap();
        cleanup_task_temp_dir(&profile.temp_dir).unwrap();
        profile
    };
    let seatbelt = |profile: &SandboxProfile| {
        cortexkit_sandbox::test_support::render_seatbelt(
            &native_profile(profile, NativeBackend::Seatbelt).unwrap(),
        )
        .unwrap()
    };
    // Strict starts no command in a project that contains the data folder, and
    // macOS starts no worker there.
    let modes = [
        (0, SandboxMode::Standard),
        (0, SandboxMode::Strict),
        (1, SandboxMode::Standard),
    ]
    .into_iter()
    .flat_map(|(host, mode)| [false, true].map(|worker| (host, worker, mode)))
    .filter(|&(host, worker, _)| !(cfg!(target_os = "macos") && worker && host == 1));

    // Before anything was saved, the command starts and the folder is closed.
    for mode in modes.clone() {
        let profile = profile(mode);
        assert!(profile.data_policy.deny.contains(&data));
        assert!(!seatbelt(&profile).contains(saved_output::FOLDER));
    }

    std::fs::create_dir_all(&other).unwrap();
    for mode in modes.clone() {
        assert!(!seatbelt(&profile(mode)).contains(saved_output::FOLDER));
    }

    std::fs::create_dir_all(&own).unwrap();
    for mode in modes.clone() {
        let profile = profile(mode);
        let below = |paths: &[PathBuf]| -> Vec<PathBuf> {
            let outputs = data.join(saved_output::FOLDER);
            paths
                .iter()
                .filter(|path| path.starts_with(&outputs))
                .cloned()
                .collect()
        };
        assert_eq!(below(&profile.data_policy.read_allow), [own.clone()]);
        assert!(below(&profile.data_policy.write_allow).is_empty());
        assert!(below(&profile.writable_roots).is_empty());

        let text = seatbelt(&profile);
        let allows = |operation: &str, path: &Path| seatbelt_allows(&text, operation, path);
        let file = saved_output::file_name("call-1");
        assert!(allows("file-read*", &own.join(&file)), "{mode:?}: {text}");
        assert!(allows("file-read*", &own), "{mode:?}: {text}");
        for closed in [
            other.join(&file),
            other.clone(),
            own.parent().unwrap().to_path_buf(),
            data.join(saved_output::FOLDER),
            data.join("module/private.txt"),
        ] {
            assert!(
                !allows("file-read*", &closed),
                "{mode:?} {closed:?}: {text}"
            );
        }
        for path in [own.join(&file), own.clone(), other.join(&file)] {
            assert!(!allows("file-write*", &path), "{mode:?} {path:?}: {text}");
        }
    }
}

/// Whether the rendered rules let `operation` reach `path`. As in Seatbelt the
/// last matching rule decides. This reads the three path filters that AFT's
/// file rules use, with `require-all` and `require-not` around them.
fn seatbelt_allows(profile: &str, operation: &str, path: &Path) -> bool {
    let filter =
        regex::Regex::new(r#"(\(require-not )?\((regex|subpath|literal) #?"((?:[^"\\]|\\.)*)"\)"#)
            .unwrap();
    let path = path.to_str().unwrap();
    let mut allowed = None;
    for line in profile.lines() {
        let allow = line.starts_with("(allow ");
        if !allow && !line.starts_with("(deny ") {
            continue;
        }
        if line == "(allow default)" || line == "(deny default)" {
            allowed = Some(allow);
            continue;
        }
        if !line.split([' ', '(', ')']).any(|word| word == operation) {
            continue;
        }
        let results: Vec<bool> = filter
            .captures_iter(line)
            .map(|found| {
                let value = &found[3];
                let matches = match &found[2] {
                    "regex" => regex::Regex::new(value).unwrap().is_match(path),
                    "subpath" => Path::new(path).starts_with(value),
                    _ => path == value,
                };
                matches != found.get(1).is_some()
            })
            .collect();
        let applies = if line.contains("(require-all ") {
            results.iter().all(|matches| *matches)
        } else {
            results.is_empty() || results.contains(&true)
        };
        if applies {
            allowed = Some(allow);
        }
    }
    allowed.expect("the profile starts with a default")
}
