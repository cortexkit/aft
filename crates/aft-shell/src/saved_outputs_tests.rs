use super::*;
use cortexkit_role_llm_runner::vectors::saved_output as samples;
use serde_json::Value;

fn sample(name: &str) -> Value {
    let (_, text) = samples::FILES
        .iter()
        .find(|(file, _)| *file == name)
        .unwrap();
    serde_json::from_str(text).unwrap()
}

fn route(harness: &str, session: &str) -> Route {
    Route {
        harness: harness.into(),
        session: session.into(),
    }
}

struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base =
            aft_base::path_identity::normalize_path(&std::fs::canonicalize(temp.path()).unwrap());
        Self {
            _temp: temp,
            root: base.join("data").join(saved_output::FOLDER),
            base,
        }
    }

    /// Save a file the way a runner does: for a session and one of its calls.
    fn save(&self, runner: &str, harness: &str, session: &str, call: &str) -> PathBuf {
        let data = self.root.parent().unwrap();
        let folder = saved_output::folder(data, runner, harness, session).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join(saved_output::file_name(call));
        std::fs::write(&file, "text").unwrap();
        file
    }

    fn look_up(&self, route: &Route, path: &Path) -> Saved {
        look_up_in(std::slice::from_ref(&self.root), route, path)
    }

    fn folders(&self, route: &Route) -> Vec<PathBuf> {
        folders_in(std::slice::from_ref(&self.root), route)
    }
}

/// The samples pin the names for every program that writes or reads the files.
#[test]
fn a_session_opens_the_files_that_the_shared_samples_name_for_it() {
    let f = Fixture::new();
    let names = sample("names.json");
    let sessions = names["session_folders"].as_array().unwrap();
    let files = names["file_names"].as_array().unwrap();
    assert_eq!((sessions.len(), files.len()), (6, 3));
    let member = |case: &Value, name: &str| case[name].as_str().unwrap().to_owned();
    for case in sessions {
        std::fs::create_dir_all(f.root.join("runner-a").join(member(case, "folder"))).unwrap();
    }
    for case in sessions {
        let own = route(&member(case, "harness"), &member(case, "session"));
        let folder = f.root.join("runner-a").join(member(case, "folder"));
        assert_eq!(f.folders(&own), [folder.clone()], "{case}");
        for file in files {
            let path = folder.join(member(file, "file"));
            assert_eq!(f.look_up(&own, &path), Saved::Own(path.clone()), "{case}");
            for other in sessions.iter().filter(|other| *other != case) {
                let other = route(&member(other, "harness"), &member(other, "session"));
                assert_eq!(f.look_up(&other, &path), Saved::OtherSession, "{case}");
            }
        }
    }
}

#[test]
fn only_files_of_the_session_are_its_own() {
    let f = Fixture::new();
    let own = route("harness-a", "session-1");
    let file = f.save("runner-a", "harness-a", "session-1", "call-1");
    let gone = file.with_file_name(saved_output::file_name("call-2"));
    assert_eq!(f.look_up(&own, &file), Saved::Own(file.clone()));
    assert_eq!(f.look_up(&own, &gone), Saved::Own(gone));
    for path in [
        f.root.clone(),
        f.root.join("runner-a"),
        file.parent().unwrap().to_path_buf(),
        file.with_file_name("notes.txt"),
        f.save("runner-a", "harness-a", "session-2", "call-1"),
        f.save("runner-a", "harness-b", "session-1", "call-1"),
    ] {
        assert_eq!(
            f.look_up(&own, &path),
            Saved::OtherSession,
            "{}",
            path.display()
        );
    }
    std::fs::write(f.base.join("plain.txt"), "").unwrap();
    for path in [
        f.base.join("plain.txt"),
        f.base.join("missing.txt"),
        f.base.join("data"),
        f.root.join("..").join("missing.txt"),
    ] {
        assert_eq!(f.look_up(&own, &path), Saved::No, "{}", path.display());
    }
}

#[cfg(unix)]
#[test]
fn links_lead_neither_out_nor_to_another_session() {
    use std::os::unix::fs::symlink;

    let f = Fixture::new();
    let own = route("harness-a", "session-1");
    let file = f.save("runner-a", "harness-a", "session-1", "call-1");
    let other = f.save("runner-a", "harness-a", "session-2", "call-1");
    let secret = f.base.join("secret.txt");
    std::fs::write(&secret, "secret").unwrap();

    // Out of the session's folder, and out of a runner's folder.
    let out = file.with_file_name(saved_output::file_name("call-9"));
    symlink(&secret, &out).unwrap();
    assert_eq!(f.look_up(&own, &out), Saved::OtherSession);
    symlink(&f.base, f.root.join("runner-link")).unwrap();
    assert_eq!(
        f.look_up(&own, &f.root.join("runner-link/secret.txt")),
        Saved::OtherSession
    );
    // Into the folder: judged by the file that the link leads to.
    let to_own = f.base.join("to-own.txt");
    symlink(&file, &to_own).unwrap();
    assert_eq!(f.look_up(&own, &to_own), Saved::Own(file.clone()));
    let to_other = f.base.join("to-other.txt");
    symlink(&other, &to_other).unwrap();
    assert_eq!(f.look_up(&own, &to_other), Saved::OtherSession);
}

#[test]
fn a_command_gets_the_existing_folders_of_its_session_only() {
    let f = Fixture::new();
    let own = route("harness-a", "session-1");
    // Nothing was ever saved here.
    assert!(f.folders(&own).is_empty());
    f.save("runner-a", "harness-a", "session-2", "call-1");
    assert!(f.folders(&own).is_empty());

    let first = f.save("runner-a", "harness-a", "session-1", "call-1");
    let second = f.save("runner-b", "harness-a", "session-1", "call-1");
    let folders = [&first, &second].map(|file| file.parent().unwrap().to_path_buf());
    assert_eq!(f.folders(&own), folders);
    #[cfg(unix)]
    {
        let folder = first.parent().unwrap();
        std::fs::remove_dir_all(folder).unwrap();
        std::os::unix::fs::symlink(&f.base, folder).unwrap();
        assert_eq!(f.folders(&own), folders[1..]);
    }
}

#[test]
fn a_call_without_a_route_opens_nothing() {
    let f = Fixture::new();
    let file = f.save("runner-a", "harness-a", "session-with-a-route", "call-1");
    aft_base::cortexkit_data::test_data_folders::add(f.root.parent().unwrap().to_path_buf());
    assert!(!is_own(&file) && own_folders().is_empty());
    {
        let _route = enter(Some(route("harness-a", "session-with-a-route")));
        assert!(is_own(&file));
        assert_eq!(own_folders(), [file.parent().unwrap()]);
        // An untrusted call inside another one gets no route either.
        let _none = enter(None);
        assert!(!is_own(&file) && own_folders().is_empty());
    }
    assert_eq!(current(), None);
}

#[cfg(unix)]
struct ScanHost {
    config: std::sync::Arc<crate::config::Config>,
    tasks: crate::bash_background::BgTaskRegistry,
}

#[cfg(unix)]
impl crate::pinned_config::PinnedConfig for ScanHost {
    fn config(&self) -> std::sync::Arc<crate::config::Config> {
        self.config.clone()
    }
}

#[cfg(unix)]
impl crate::bash_background::TaskRegistryAccess for ScanHost {
    fn bash_background(&self) -> &crate::bash_background::BgTaskRegistry {
        &self.tasks
    }
}

#[cfg(unix)]
impl crate::bash_permissions::PermissionScanHost for ScanHost {}

/// A command that reads the session's own file raises no question. Another
/// session's file, and a write to either, still does.
#[cfg(unix)]
#[test]
fn the_permission_scan_asks_about_everything_but_reads_of_the_own_file() {
    use crate::access_policy::AccessOperation;
    use crate::bash_permissions::{scan::scan_with_cwd_for_session, PermissionKind};

    // Paths in a temporary folder never raise a question, so use the home folder.
    let home = tempfile::Builder::new()
        .prefix("aft-saved-outputs-")
        .tempdir_in(std::env::var_os("HOME").unwrap())
        .unwrap();
    let data = home.path().canonicalize().unwrap();
    aft_base::cortexkit_data::test_data_folders::add(data.clone());
    let save = |session| {
        let folder = saved_output::folder(&data, "runner-a", "harness-a", session).unwrap();
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join(saved_output::file_name("call-1"));
        std::fs::write(&file, "text").unwrap();
        file
    };
    let (own, other) = (save("session-1"), save("session-2"));
    let project = tempfile::tempdir().unwrap();
    let host = ScanHost {
        config: std::sync::Arc::new(crate::config::Config {
            project_root: Some(project.path().canonicalize().unwrap()),
            ..Default::default()
        }),
        tasks: Default::default(),
    };
    let _route = enter(Some(route("harness-a", "session-1")));
    let outside = |command: String| -> Vec<(PathBuf, AccessOperation)> {
        scan_with_cwd_for_session(&command, &host, project.path(), "session-1")
            .into_iter()
            .filter(|ask| matches!(ask.kind, PermissionKind::ExternalDirectory))
            .flat_map(|ask| ask.targets)
            .map(|target| (target.path, target.operation))
            .collect()
    };
    for reader in ["cat", "grep -n text", "sed -n 1,2p", "jq .", "head -n 3"] {
        let command = |file: &Path| format!("{reader} '{}'", file.display());
        assert_eq!(outside(command(&own)), [], "{reader}");
        // Reads by programs other than `cat` never raise a question. The sandbox
        // refuses those.
        if reader != "cat" {
            continue;
        }
        let asked = outside(command(&other));
        assert!(
            asked.iter().any(|(path, _)| *path == other),
            "{reader}: {asked:?}"
        );
    }
    for write in ["printf x >", "rm"] {
        let asked = outside(format!("{write} '{}'", own.display()));
        assert_eq!(asked, [(own.clone(), AccessOperation::Write)], "{write}");
    }
}
