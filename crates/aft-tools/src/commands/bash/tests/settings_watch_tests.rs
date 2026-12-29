//! Which commands give a note about a CortexKit settings file. What such a
//! note holds is tested in `aft_base::settings_notes`.

use super::*;
use aft_base::settings_notes::{By, Note, Recording, Reporter};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Notes(Mutex<Vec<Note>>, AtomicBool);

impl Reporter for Notes {
    fn report(&self, note: Note) {
        self.0.lock().unwrap().push(note);
    }

    fn protection_on(&self) -> bool {
        self.1.load(Ordering::Acquire)
    }
}

struct Fixture {
    ctx: AppContext,
    notes: Arc<Notes>,
    /// Holds `.config/cortexkit`, as a home folder does.
    home: PathBuf,
    settings: PathBuf,
    project: PathBuf,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(dir.path()).unwrap();
        Self::in_home(home, dir)
    }

    fn in_home(home: PathBuf, dir: tempfile::TempDir) -> Self {
        let settings = home.join(".config/cortexkit");
        let project = home.join("project");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        let ctx = spawn_test_context(&project, &home.join("store"));
        ctx.update_config(|config| {
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let f = Self {
            ctx,
            notes: Arc::default(),
            home,
            settings,
            project,
            _dir: dir,
        };
        f.reset();
        f
    }

    fn reset(&self) {
        std::fs::write(self.settings.join("aft.jsonc"), "{}\n").unwrap();
    }

    fn request(&self, command: &str, extra: serde_json::Value) -> RawRequest {
        let mut request = spawn_test_request("settings-watch", command, false);
        let params = request.params["params"].as_object_mut().unwrap();
        params.insert("description".into(), json!("Tidy the settings"));
        params.extend(extra.as_object().unwrap().clone());
        request
    }

    /// Start a command as a recorded tool call does.
    fn start(&self, command: &str, extra: serde_json::Value) -> String {
        let _recording = Recording::start(self.notes.clone(), self.settings.clone());
        let response = handle(&self.request(command, extra), &self.ctx);
        assert!(response.success, "{command}: {response:?}");
        response.data["task_id"].as_str().unwrap().to_owned()
    }

    fn wait(&self, task: &str) -> crate::bash_background::registry::BgTaskSnapshot {
        let until = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            let status = self
                .ctx
                .bash_background()
                .status(
                    task,
                    "sandbox-spawn-test",
                    Some(&self.project),
                    Some(&self.home.join("store")),
                    4096,
                )
                .unwrap();
            if status.info.status.is_terminal() {
                return status;
            }
            assert!(std::time::Instant::now() < until, "{status:?}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn take(&self) -> Vec<Note> {
        std::mem::take(&mut *self.notes.0.lock().unwrap())
    }

    /// The names of the files that the command gives a note about.
    fn notes_of(&self, command: &str, extra: serde_json::Value) -> Vec<String> {
        self.reset();
        let task = self.start(command, extra);
        self.wait(&task);
        let notes = self.take();
        for note in &notes {
            assert_eq!(note.by, By::Command);
            assert_eq!(note.description.as_deref(), Some("Tidy the settings"));
            assert_eq!(note.path.parent(), Some(self.settings.as_path()));
        }
        let name = |note: &Note| note.path.file_name().unwrap().to_str().unwrap().to_owned();
        notes.iter().map(name).collect()
    }
}

const PYTHON: &str = "python3 -c \"open('SETTINGS/aft.jsonc', 'w').write('python')\"";

#[test]
fn settings_watch_reports_creation_of_module_files() {
    let f = Fixture::new();
    for name in ["aft.module.jsonc", "magic-context.module.jsonc"] {
        let path = f.settings.join(name);
        assert!(!path.exists());
        let command = format!("printf '{{}}' > '{}'", path.display());
        assert_eq!(f.notes_of(&command, json!({})), [name]);
    }
}

#[test]
fn settings_watch_reports_protection_in_shell_results_but_not_raw_output() {
    let f = Fixture::new();
    f.notes.1.store(true, Ordering::Release);
    let project_settings = f.project.join(".cortexkit");
    std::fs::create_dir(&project_settings).unwrap();
    let personal = f.settings.join("aft.jsonc");
    let project = project_settings.join("aft.jsonc");
    let command = format!(
        "echo marker; echo one > '{}'; echo two > '{}'",
        personal.display(),
        project.display(),
    );
    let line = aft_base::settings_notes::PROTECTION_NOTICE;

    let task = f.start(&command, json!({}));
    let snapshot = f.wait(&task);
    let reply =
        crate::commands::bash_orchestrate::foreground_result_response("finish", snapshot.clone());
    let text = reply.data["output"].as_str().unwrap();
    assert_eq!(text.lines().filter(|s| *s == line).count(), 1, "{text}");
    assert!(text.contains("marker"));
    assert_eq!(f.take().len(), 2);

    for params in [
        json!({"task_id": task}),
        json!({"task_id": task, "output_offset": 0}),
    ] {
        let req = serde_json::from_value(json!({
            "id": "settings-status",
            "command": "bash_status",
            "session_id": "sandbox-spawn-test",
            "params": params,
        }))
        .unwrap();
        let status = crate::commands::bash_status::handle(&req, &f.ctx);
        assert!(status.success, "{status:?}");
        let text = crate::subc_format::format_response("bash_status", &status, false);
        assert_eq!(text.lines().filter(|s| *s == line).count(), 1, "{text}");
        if params["output_offset"] == 0 {
            assert_eq!(
                status.data["output_page_text"].as_str().unwrap().trim_end(),
                "marker"
            );
        }
    }
    let raw = std::fs::read_to_string(snapshot.output_path.unwrap()).unwrap();
    assert_eq!(raw.trim_end(), "marker");

    let task = f.start(&command, json!({"background": true}));
    assert!(!f.wait(&task).settings_protection_notice, "no new changes");
    assert!(f.take().is_empty());

    f.reset();
    let task = f.start(&command, json!({"background": true}));
    assert!(f.wait(&task).settings_protection_notice);
    let until = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(done) = f
            .ctx
            .bash_background()
            .pending_completions_for_session("sandbox-spawn-test")
            .into_iter()
            .find(|done| done.task_id == task)
        {
            assert_eq!(
                done.output_preview.lines().filter(|s| *s == line).count(),
                1
            );
            break;
        }
        assert!(
            std::time::Instant::now() < until,
            "background completion was not queued"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn settings_watch_gives_one_note_for_a_command_that_names_the_file_and_changes_it() {
    let f = Fixture::new();
    let settings = f.settings.display().to_string();
    for (command, extra) in [
        ("echo 1 > SETTINGS/aft.jsonc", json!({})),
        (
            "echo 1 >> \"SETTINGS/aft.jsonc\"; true",
            json!({"background": true}),
        ),
        ("cd SETTINGS && echo 1 > aft.jsonc", json!({})),
        (
            "cd HOME/.config && echo 1 | tee cortexkit/aft.jsonc",
            json!({}),
        ),
        (
            "rm SETTINGS/aft.jsonc",
            json!({"permissions_requested": false}),
        ),
        (PYTHON, json!({})),
        ("echo 1 > aft.jsonc", json!({"workdir": f.settings})),
        ("echo 1 > SETTINGS/aft.jsonc", json!({"pty": true})),
    ] {
        let command = command
            .replace("SETTINGS", &settings)
            .replace("HOME", f.home.to_str().unwrap());
        assert_eq!(f.notes_of(&command, extra), ["aft.jsonc"], "{command}");
    }
}

#[test]
fn settings_watch_project_command_names_files_patterns_and_variables() {
    let f = Fixture::new();
    let folder = f.project.join(".cortexkit");
    std::fs::create_dir(&folder).unwrap();
    let aft = folder.join("aft.jsonc");
    for (command, workdir) in [
        (
            "sed -i.bak 's/{}/changed/' .cortexkit/aft.jsonc",
            &f.project,
        ),
        ("sed -i.bak 's/{}/changed/' .cortexkit/*.jsonc", &f.project),
        (
            "sed -i.bak 's/{}/changed/' .cortexkit/[ab]ft.jsonc",
            &f.project,
        ),
        (
            "name=aft.jsonc; echo changed > .cortexkit/$name",
            &f.project,
        ),
        (
            "name=aft.jsonc; echo changed > .cortexkit/${name}",
            &f.project,
        ),
        ("echo changed > aft.jsonc", &folder),
    ] {
        std::fs::write(&aft, "{}\n").unwrap();
        let task = f.start(command, json!({"workdir": workdir}));
        f.wait(&task);
        assert_eq!(
            std::fs::read_to_string(&aft).unwrap(),
            "changed\n",
            "{command}"
        );
        let notes = f.take();
        assert_eq!(notes.len(), 1, "{command}: {notes:?}");
        assert_eq!(
            notes[0].path,
            crate::path_identity::canonicalize_normalized(&aft)
        );
        assert_eq!(notes[0].by, By::Command);
        assert_eq!(notes[0].description.as_deref(), Some("Tidy the settings"));
    }
}

#[test]
fn settings_watch_project_command_makes_the_folder_with_its_first_file() {
    let f = Fixture::new();
    let task = f.start(
        "mkdir -p .cortexkit && echo first > .cortexkit/aft.jsonc",
        json!({"workdir": f.project}),
    );
    f.wait(&task);
    let aft = f.project.join(".cortexkit/aft.jsonc");
    assert_eq!(std::fs::read_to_string(&aft).unwrap(), "first\n");
    let notes = f.take();
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert_eq!(
        notes[0].path,
        crate::path_identity::canonicalize_normalized(&aft)
    );
    assert_eq!(notes[0].before, None);
}

#[test]
fn settings_watch_project_directory_or_wrong_pattern_do_not_name_settings() {
    let f = Fixture::new();
    let folder = f.project.join(".cortexkit");
    std::fs::create_dir(&folder).unwrap();
    let aft = folder.join("aft.jsonc");
    std::fs::write(folder.join("notes.txt"), "not a settings file").unwrap();
    std::fs::write(
        f.project.join("update.sh"),
        "echo changed > .cortexkit/aft.jsonc\n",
    )
    .unwrap();

    for command in [
        "sh update.sh .",
        "sh update.sh .cortexkit",
        "sh update.sh .cortexkit/*.txt",
    ] {
        std::fs::write(&aft, "{}\n").unwrap();
        let task = f.start(command, json!({"workdir": f.project}));
        f.wait(&task);
        assert_eq!(
            std::fs::read_to_string(&aft).unwrap(),
            "changed\n",
            "{command}"
        );
        assert_eq!(f.take(), [], "{command}");
    }
}

#[test]
fn settings_watch_project_git_checkout_does_not_name_the_file_it_changes() {
    let f = Fixture::new();
    let folder = f.project.join(".cortexkit");
    std::fs::create_dir(&folder).unwrap();
    let aft = folder.join("aft.jsonc");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&f.project)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", f.home.join("gitconfig"))
            .args([
                "-c",
                "user.name=AFT",
                "-c",
                "user.email=aft@example.invalid",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
    };
    git(&["init", "-b", "earlier"]);
    std::fs::write(&aft, "{}\n").unwrap();
    git(&["add", ".cortexkit/aft.jsonc"]);
    git(&["commit", "-m", "Earlier settings"]);
    git(&["checkout", "-b", "later"]);
    std::fs::write(&aft, "{\"a\":1}\n").unwrap();
    git(&["commit", "-am", "Later settings"]);

    let task = f.start("git checkout earlier", json!({"workdir": folder}));
    f.wait(&task);
    assert_eq!(std::fs::read_to_string(&aft).unwrap(), "{}\n");
    assert_eq!(f.take(), []);
}

#[test]
fn settings_watch_uses_the_places_that_the_permission_scan_found() {
    let f = Fixture::new();
    f.ctx.update_config(|config| config.bash_permissions = true);
    let command = format!("cd {} && echo 1 > aft.jsonc", f.settings.display());
    let request = f.request(&command, json!({}));
    let ask = handle(&request, &f.ctx);
    let mut grants = Vec::new();
    for ask in ask.data["asks"].as_array().unwrap() {
        grants.extend(ask["always"].as_array().unwrap().clone());
        grants.extend(ask["patterns"].as_array().unwrap().clone());
    }
    let names = f.notes_of(&command, json!({"permissions_granted": grants}));
    assert_eq!(names, ["aft.jsonc"]);
}

#[test]
fn settings_watch_gives_no_note_without_a_change_or_without_a_name() {
    let f = Fixture::new();
    let settings = f.settings.display().to_string();
    let named = format!("cat {settings}/aft.jsonc && touch {settings}/aft.jsonc");
    assert_eq!(f.notes_of(&named, json!({})), [""; 0]);

    // The script changes the file, and the command names only the script.
    let script = f.project.join("tidy.sh");
    std::fs::write(&script, format!("echo changed > {settings}/aft.jsonc\n")).unwrap();
    let hidden = format!("sh {}", script.display());
    assert_eq!(f.notes_of(&hidden, json!({})), [""; 0]);
    assert_eq!(
        std::fs::read_to_string(f.settings.join("aft.jsonc")).unwrap(),
        "changed\n"
    );
}

/// Someone else changes one file while a command runs that names another.
#[test]
fn settings_watch_leaves_out_a_file_that_the_command_does_not_name() {
    let f = Fixture::new();
    let settings = f.settings.display().to_string();
    let go = f.project.join("go");
    let wait = format!("while [ ! -e {} ]; do sleep 0.05; done", go.display());
    let changed_meanwhile = |command: &str| {
        let _ = std::fs::remove_file(&go);
        std::fs::write(f.settings.join("other.jsonc"), "{}").unwrap();
        let task = f.start(&format!("{command}; {wait}"), json!({"background": true}));
        std::fs::write(f.settings.join("other.jsonc"), "by the person").unwrap();
        std::fs::write(&go, "").unwrap();
        f.wait(&task);
        let notes = f.take();
        notes.into_iter().map(|note| note.path).collect::<Vec<_>>()
    };
    for command in [
        format!("cat {settings}/aft.jsonc"),
        format!("python3 -c \"open('{settings}/aft.jsonc').read()\""),
    ] {
        assert_eq!(
            changed_meanwhile(&command),
            [PathBuf::new(); 0],
            "{command}"
        );
    }
    // This one can have changed any of them.
    let whole = changed_meanwhile(&format!("cat {settings}/*.jsonc"));
    assert_eq!(whole, [f.settings.join("other.jsonc")]);

    // A move in the folder names both of its files.
    let moved = format!("mv {settings}/aft.jsonc {settings}/new.jsonc");
    let mut names = f.notes_of(&moved, json!({}));
    names.sort();
    assert_eq!(names, ["aft.jsonc", "new.jsonc"]);
}

#[test]
fn settings_watch_starts_with_the_command() {
    let f = Fixture::new();
    let file = f.settings.join("aft.jsonc");
    std::fs::write(&file, "by the person").unwrap();
    let go = f.project.join("go");
    let command = format!(
        "while [ ! -e {} ]; do sleep 0.05; done; echo done > {}",
        go.display(),
        file.display()
    );
    let task = f.start(&command, json!({"background": true}));
    assert_eq!(f.take(), [], "the command still runs");
    std::fs::write(&go, "").unwrap();
    f.wait(&task);
    let first = f.take();
    assert_eq!(first.len(), 1);

    // The next change starts where this one ended.
    let command = format!("echo again > {}", file.display());
    let task = f.start(&command, json!({}));
    f.wait(&task);
    let second = f.take();
    assert_eq!(second.len(), 1);
    assert_eq!(first[0].after, second[0].before);
}

#[test]
fn settings_watch_reads_the_ways_to_write_the_home_folder() {
    const CHILD: &str = "AFT_TEST_SETTINGS_WATCH_HOME";
    let Some(home) = std::env::var_os(CHILD) else {
        // A child process, because other tests read these variables too.
        let home = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(home.path()).unwrap();
        let test = concat!(
            module_path!(),
            "::settings_watch_reads_the_ways_to_write_the_home_folder"
        );
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test.split_once("::").unwrap().1, "--nocapture"])
            .env(CHILD, &real)
            .env("HOME", &real)
            .env("XDG_CONFIG_HOME", real.join(".config"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stdout}\n{stderr}");
        assert!(stdout.contains("1 passed"), "{stdout}");
        return;
    };
    let f = Fixture::in_home(home.into(), tempfile::tempdir().unwrap());
    for command in [
        "echo 1 > ~/.config/cortexkit/aft.jsonc",
        "echo 1 > \"$HOME/.config/cortexkit/aft.jsonc\"",
        "echo 1 > \"${XDG_CONFIG_HOME:-$HOME/.config}/cortexkit/aft.jsonc\"",
        "cd $XDG_CONFIG_HOME/cortexkit && echo 1 > aft.jsonc",
        "python3 -c \"import os; open(os.path.expanduser('~/.config/cortexkit/aft.jsonc'), 'w').write('x')\"",
    ] {
        assert_eq!(f.notes_of(command, json!({})), ["aft.jsonc"], "{command}");
    }
}
