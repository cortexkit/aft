use super::command::{named_files, Files};
use super::*;
use crate::held_entry::HeldEntry;

#[derive(Default)]
struct Notes(Mutex<Vec<Note>>);

impl Reporter for Notes {
    fn report(&self, note: Note) {
        lock(&self.0).push(note);
    }
}

struct Fixture {
    notes: Arc<Notes>,
    /// The settings folder as the service spells it.
    folder: PathBuf,
    elsewhere: PathBuf,
    _dir: tempfile::TempDir,
}

fn sum(text: &str) -> Option<String> {
    Some(shown(checksum(text.as_bytes())))
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // Not canonical on purpose: on macOS the temp folder is behind a link.
        let folder = dir.path().join(".config").join("cortexkit");
        let elsewhere = dir.path().join("elsewhere");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        Self {
            notes: Arc::default(),
            folder,
            elsewhere,
            _dir: dir,
        }
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.folder.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn record(&self) -> Recording {
        Recording::start(self.notes.clone(), self.folder.clone())
    }

    fn call(&self, work: impl FnOnce()) -> Vec<Note> {
        let recording = self.record();
        work();
        assert!(lock(&self.notes.0).is_empty(), "notes wait for the end");
        drop(recording);
        self.take()
    }

    fn take(&self) -> Vec<Note> {
        std::mem::take(&mut *lock(&self.notes.0))
    }

    fn note(&self, name: &str, before: Option<String>, after: Option<String>) -> Note {
        Note {
            path: self.folder.join(name),
            before,
            after,
            by: By::Tool,
            description: None,
        }
    }
}

fn entry(path: &Path) -> HeldEntry {
    HeldEntry::of(path).unwrap()
}

/// Change `path` as a file tool does.
fn write(path: &Path, text: &str) {
    let watched = watch(path).unwrap();
    std::fs::write(path, text).unwrap();
    watched.wrote(text.as_bytes());
}

#[test]
fn settings_note_has_the_checksum_of_the_bytes() {
    assert_eq!(
        sum("abc").unwrap(),
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn settings_notes_join_the_steps_of_one_call() {
    let f = Fixture::new();
    let path = f.file("aft.jsonc", "old");
    let notes = f.call(|| {
        write(&path, "edited");
        write(&path, "formatted");
    });
    assert_eq!(notes, [f.note("aft.jsonc", sum("old"), sum("formatted"))]);

    let taken_back = f.call(|| {
        write(&path, "broken");
        write(&path, "formatted");
    });
    assert_eq!(taken_back, []);
}

#[test]
fn settings_notes_leave_out_what_somebody_else_wrote_in_between() {
    let f = Fixture::new();
    let path = f.file("aft.jsonc", "a");
    let notes = f.call(|| {
        write(&path, "b");
        std::fs::write(&path, "by the person").unwrap();
        write(&path, "c");
        std::fs::write(&path, "by the person again").unwrap();
    });
    assert_eq!(
        notes,
        [
            f.note("aft.jsonc", sum("a"), sum("b")),
            f.note("aft.jsonc", sum("by the person"), sum("c")),
        ]
    );
}

#[test]
fn settings_notes_of_two_calls_chain() {
    let f = Fixture::new();
    let path = f.file("aft.jsonc", "a");
    let first = f.call(|| write(&path, "b"));
    let second = f.call(|| write(&path, "c"));
    assert_eq!(first[0].after, second[0].before);
    assert_eq!(second[0].after, sum("c"));
}

#[test]
fn settings_notes_need_a_recorded_call_and_a_settings_file() {
    let f = Fixture::new();
    let path = f.file("aft.jsonc", "a");
    assert!(watch(&path).is_none(), "nobody's call");
    std::fs::create_dir(f.folder.join("nested")).unwrap();
    let _recording = f.record();
    for other in [
        f.folder.join("notes.txt"),
        f.folder.join("nested").join("aft.jsonc"),
        f.elsewhere.join("aft.jsonc"),
    ] {
        std::fs::write(&other, "a").unwrap();
        assert!(watch(&other).is_none(), "{}", other.display());
    }
    assert!(watch(&path).is_some());
}

#[test]
fn settings_notes_follow_removing_and_renaming() {
    let f = Fixture::new();
    let (old, new) = (f.file("old.jsonc", "text"), f.folder.join("new.jsonc"));
    let removed = f.note("old.jsonc", sum("text"), None);
    let created = f.note("new.jsonc", None, sum("text"));

    let moved = f.call(|| entry(&old).rename_new(&entry(&new)).unwrap());
    assert_eq!(moved, [removed.clone(), created.clone()]);

    let refused = f.call(|| {
        f.file("old.jsonc", "other");
        entry(&old).rename_new(&entry(&new)).unwrap_err();
    });
    assert_eq!(refused, []);

    let out = f.elsewhere.join("kept.txt");
    let moved_out = f.call(|| entry(&new).rename_new(&entry(&out)).unwrap());
    assert_eq!(moved_out, [f.note("new.jsonc", sum("text"), None)]);
    let moved_in = f.call(|| entry(&out).rename_new(&entry(&new)).unwrap());
    assert_eq!(moved_in, [created]);

    let gone = f.call(|| {
        entry(&old).remove_file().unwrap();
        entry(&old).remove_file().unwrap_err();
    });
    assert_eq!(gone, [f.note("old.jsonc", sum("other"), None)]);
}

#[test]
fn settings_notes_of_a_new_letter_case_name_both_spellings() {
    let f = Fixture::new();
    let old = f.file("Aft.jsonc", "text");
    let new = f.folder.join("aft.jsonc");
    let notes = f.call(|| {
        let moving = watch_move(&old, &new).unwrap();
        std::fs::rename(&old, &new).unwrap();
        moving.moved();
    });
    assert_eq!(
        notes,
        [
            f.note("Aft.jsonc", sum("text"), None),
            f.note("aft.jsonc", None, sum("text")),
        ]
    );
}

#[test]
fn settings_notes_wait_for_a_thread_that_finishes_the_call() {
    let f = Fixture::new();
    let path = f.file("aft.jsonc", "a");
    let recording = f.record();
    let shared = share();
    let (go, gone) = std::sync::mpsc::channel();
    let removing = std::thread::spawn({
        let path = path.clone();
        move || {
            let _recording = shared.install();
            gone.recv().unwrap();
            entry(&path).remove_file().unwrap();
        }
    });
    drop(recording);
    go.send(()).unwrap();
    removing.join().unwrap();
    assert_eq!(f.take(), [f.note("aft.jsonc", sum("a"), None)]);
}

#[cfg(unix)]
#[test]
fn settings_notes_follow_links() {
    let f = Fixture::new();
    // The whole settings folder is a link in its folder.
    let dotfiles = f.elsewhere.join("dotfiles");
    std::fs::create_dir(&dotfiles).unwrap();
    std::fs::remove_dir(&f.folder).unwrap();
    std::os::unix::fs::symlink(&dotfiles, &f.folder).unwrap();
    std::fs::write(dotfiles.join("aft.jsonc"), "a").unwrap();
    let notes = f.call(|| write(&dotfiles.join("aft.jsonc"), "b"));
    assert_eq!(notes, [f.note("aft.jsonc", sum("a"), sum("b"))]);

    // One settings file is a link.
    let target = f.elsewhere.join("mine.jsonc");
    std::fs::write(&target, "x").unwrap();
    let link = f.folder.join("subc.jsonc");
    let linked = f.call(|| entry(&link).create_link(&target, false).unwrap());
    assert_eq!(linked, [f.note("subc.jsonc", None, sum("x"))]);
    for path in [&target, &link] {
        let notes = f.call(|| write(path, &format!("y{}", path.display())));
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].path, link);
    }
}

#[cfg(unix)]
#[test]
fn settings_notes_name_the_link_when_the_target_has_another_extension() {
    let f = Fixture::new();
    let target = f.elsewhere.join("mine.conf");
    std::fs::write(&target, "old").unwrap();
    std::os::unix::fs::symlink(&target, f.folder.join("subc.jsonc")).unwrap();

    let notes = f.call(|| {
        let watched = watch(&target);
        std::fs::write(&target, "new").unwrap();
        if let Some(watched) = watched {
            watched.wrote(b"new");
        }
    });
    assert_eq!(notes, [f.note("subc.jsonc", sum("old"), sum("new"))]);
}

#[cfg(unix)]
#[test]
fn settings_notes_spell_project_paths_by_resolved_root_but_keep_the_file_link() {
    let f = Fixture::new();
    let project = f.elsewhere.join("project");
    let folder = project.join(".cortexkit");
    std::fs::create_dir_all(&folder).unwrap();
    let alias = f.elsewhere.join("alias");
    std::os::unix::fs::symlink(&project, &alias).unwrap();
    let data = project.join("settings.conf");
    std::fs::write(&data, "old").unwrap();
    std::os::unix::fs::symlink(&data, folder.join("aft.jsonc")).unwrap();

    let notes = f.call(|| write(&alias.join(".cortexkit/aft.jsonc"), "new"));
    assert_eq!(std::fs::read_to_string(data).unwrap(), "new");
    assert_eq!(
        notes,
        [Note {
            path: real(&folder).unwrap().join("aft.jsonc"),
            before: sum("old"),
            after: sum("new"),
            by: By::Tool,
            description: None,
        }]
    );
}

#[cfg(unix)]
#[test]
fn settings_notes_use_the_personal_spelling_when_both_folders_match() {
    let f = Fixture::new();
    std::fs::remove_dir(&f.folder).unwrap();
    let project_settings = f.elsewhere.join(".cortexkit");
    std::fs::create_dir(&project_settings).unwrap();
    std::os::unix::fs::symlink(&project_settings, &f.folder).unwrap();
    f.file("aft.jsonc", "old");
    let notes = f.call(|| write(&project_settings.join("aft.jsonc"), "new"));
    assert_eq!(notes, [f.note("aft.jsonc", sum("old"), sum("new"))]);
}

/// Run a command that works on the places `used`.
fn run(
    f: &Fixture,
    used: &[PathBuf],
    before_start: impl FnOnce(),
    command: impl FnOnce(),
) -> Vec<Note> {
    let recording = f.record();
    expect_command(used, &[], &[], Some("Tidy up"));
    let watch = take_command().unwrap();
    assert!(take_command().is_none(), "it belongs to one command");
    drop(recording);
    before_start();
    watch.starts();
    command();
    watch.ended();
    watch.ended();
    f.take()
}

#[test]
fn settings_notes_compare_the_folder_around_a_command() {
    let f = Fixture::new();
    let (changed, gone) = (f.file("aft.jsonc", "a"), f.file("gone.jsonc", "g"));
    f.file("same.jsonc", "s");
    let folder = [f.folder.clone()];
    let notes = run(
        &f,
        &folder,
        || std::fs::write(&changed, "by the person").unwrap(),
        || {
            std::fs::write(&changed, "b").unwrap();
            std::fs::remove_file(&gone).unwrap();
            f.file("new.jsonc", "n");
            f.file("notes.txt", "n");
        },
    );
    let note = |name: &str, before, after| Note {
        by: By::Command,
        description: Some("Tidy up".into()),
        ..f.note(name, before, after)
    };
    assert_eq!(
        notes,
        [
            note("aft.jsonc", sum("by the person"), sum("b")),
            note("new.jsonc", None, sum("n")),
            note("gone.jsonc", sum("g"), None),
        ]
    );
    assert_eq!(run(&f, &folder, || {}, || {}), []);
}

#[test]
fn settings_notes_compare_only_the_files_that_a_command_names() {
    let f = Fixture::new();
    let (named, other) = (f.file("aft.jsonc", "a"), f.file("other.jsonc", "o"));
    let new = f.folder.join("new.jsonc");
    let by_the_person = || {
        std::fs::write(&other, "by the person").unwrap();
    };
    assert_eq!(run(&f, &[named.clone()], || {}, by_the_person), []);

    // Both names of a move are places.
    let notes = run(
        &f,
        &[named.clone(), new.clone()],
        || std::fs::write(&other, "o").unwrap(),
        || {
            by_the_person();
            std::fs::rename(&named, &new).unwrap();
        },
    );
    let changed: Vec<_> = notes
        .into_iter()
        .map(|note| (note.path, note.before, note.after))
        .collect();
    assert_eq!(changed, [(new, None, sum("a")), (named, sum("a"), None)]);
}

#[test]
fn settings_watch_takes_the_whole_folder_only_when_a_command_can_mean_it() {
    let f = Fixture::new();
    std::fs::create_dir(f.folder.join("nested")).unwrap();
    let above = f.folder.parent().unwrap().to_owned();
    #[derive(Debug, PartialEq)]
    enum Watch {
        Nothing,
        Whole,
        These(Vec<PathBuf>),
    }
    let watched =
        |used: &[PathBuf], written: &[PathBuf]| match named_files(&f.folder, used, written) {
            None => Watch::Nothing,
            Some(Files::All) => Watch::Whole,
            Some(Files::Named(files)) => Watch::These(files.into_iter().collect()),
        };
    let aft = f.folder.join("aft.jsonc");
    for place in [&aft, &f.folder.join("*.jsonc"), &f.folder, &above] {
        let expected = if *place == aft {
            Watch::These(vec![aft.clone()])
        } else {
            Watch::Whole
        };
        assert_eq!(watched(&[place.clone()], &[]), expected, "{place:?}");
    }
    assert_eq!(watched(&[], &[aft.clone()]), Watch::These(vec![aft]));
    assert_eq!(watched(&[], &[f.folder.join("$f.jsonc")]), Watch::Whole);
    assert_eq!(watched(&[], &[f.folder.clone()]), Watch::Whole);
    // Only written somewhere in the text, as the slash of a division is.
    assert_eq!(watched(&[], &[above]), Watch::Nothing);
    for place in [
        f.folder.join("notes.txt"),
        f.folder.join("nested").join("aft.jsonc"),
        f.elsewhere.join("aft.jsonc"),
    ] {
        assert_eq!(watched(&[place], &[]), Watch::Nothing);
    }
}

#[test]
fn settings_folder_is_looked_for_only_in_text_that_can_name_it() {
    let f = Fixture::new();
    let may = |command: &str| may_be_named(command, &f.elsewhere);
    assert!(!may("cat ~/.config/cortexkit/aft.jsonc"), "nobody's call");
    let _recording = f.record();
    for command in [
        "cat ~/.config/cortexkit/aft.jsonc",
        "cd \"$HOME/.config\" && cat cortexkit/aft.jsonc",
        "cat ${XDG_CONFIG_HOME:-$HOME/.config}/cortexkit/aft.jsonc",
        "ls \"$XDG_CONFIG_HOME/cortexkit\"",
    ] {
        assert!(may(command), "{command}");
    }
    for command in [
        "make",
        "cd ~/.local/share/cortexkit && git status",
        "cat vite.config.ts ~/.local/share/cortexkit/aft.db",
        "cat ~/.config/cortexkit-old/aft.jsonc",
    ] {
        assert!(!may(command), "{command}");
    }
    assert!(may_be_named("cat aft.jsonc", &f.folder));
}

#[test]
fn settings_folder_is_written_out_for_its_variable() {
    let f = Fixture::new();
    let _recording = f.record();
    let home = f.folder.parent().unwrap().display().to_string();
    for command in [
        "cat $XDG_CONFIG_HOME/cortexkit/aft.jsonc",
        "cat ${XDG_CONFIG_HOME}/cortexkit/aft.jsonc",
        "cat ${XDG_CONFIG_HOME:-${HOME}/.config}/cortexkit/aft.jsonc",
        "cat $env:XDG_CONFIG_HOME/cortexkit/aft.jsonc",
        "cat %XDG_CONFIG_HOME%/cortexkit/aft.jsonc",
    ] {
        assert_eq!(
            with_config_home(command),
            format!("cat {home}/cortexkit/aft.jsonc"),
            "{command}"
        );
    }
    for command in ["echo ${XDG_CONFIG_HOME", "echo ${XDG_CONFIG_HOMES}/x"] {
        assert_eq!(with_config_home(command), command);
    }
}

/// The service compares the path with its own, which has no `\\?\`.
#[cfg(windows)]
#[test]
fn settings_note_has_the_plain_windows_path() {
    let f = Fixture::new();
    let path = f.file("aft.jsonc", "a");
    let exact = path.canonicalize().unwrap();
    assert!(exact.to_str().unwrap().starts_with(r"\\?\"));
    let upper = PathBuf::from(path.to_str().unwrap().to_uppercase());
    for spelling in [exact, upper] {
        let notes = f.call(|| {
            let _ = watch(&spelling).unwrap().wrote(b"b");
        });
        assert_eq!(notes, [f.note("aft.jsonc", sum("a"), sum("b"))]);
    }
}
