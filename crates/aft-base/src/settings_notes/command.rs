//! Settings files around a command. Nobody can see which process wrote a file,
//! so AFT compares the settings folder before and after a command, and only for
//! a command whose own text names that folder or a file in it. A command that
//! names files is compared by those files alone: a change of another one while
//! it runs is somebody else's.

use super::*;

/// More settings files than any computer has. A folder with more is left alone.
pub(super) const MAX_FILES: usize = 1024;

/// The settings files that a command can have changed.
pub(super) enum Files {
    /// Every one in the settings folder.
    All,
    Named(BTreeSet<PathBuf>),
}

/// The settings files before a command that names them, kept until the command
/// has ended. It lives in memory only, so a command that outlives this process
/// gives no note.
pub struct CommandWatch {
    files: Files,
    folder: PathBuf,
    reporter: Arc<dyn Reporter>,
    description: Option<String>,
    before: Mutex<Option<Contents>>,
}

impl CommandWatch {
    fn look(&self) -> Option<Contents> {
        match &self.files {
            Files::All => look_at_all(&self.folder),
            Files::Named(files) => Some(look_at(files.iter().cloned())),
        }
    }

    /// Look at the settings files. Call it right before the command can start.
    /// A later look replaces an earlier one.
    pub fn starts(&self) {
        *lock(&self.before) = self.look();
    }

    /// The command has ended: report each settings file that differs. Only the
    /// first call does something.
    pub fn ended(&self) {
        let Some(mut before) = lock(&self.before).take() else {
            return;
        };
        let Some(after) = self.look() else {
            return;
        };
        let mut differing = Vec::new();
        for (path, now) in after {
            let earlier = before.remove(&path);
            // A file that can't be read, then or now, may not have changed.
            if let (None | Some(Some(_)), Some(now)) = (earlier, now) {
                differing.push(Change {
                    path,
                    before: earlier.flatten(),
                    after: Some(now),
                });
            }
        }
        let gone = before.into_iter().filter_map(|(path, earlier)| {
            Some(Change {
                path,
                before: Some(earlier?),
                after: None,
            })
        });
        for change in differing.into_iter().chain(gone) {
            if change.before != change.after {
                self.reporter
                    .report(change.note(By::Command, self.description.clone()));
            }
        }
    }
}

/// Whether the text of a command can name the settings folder at all. This
/// looks at the text alone, because it is asked for every command. `workdir`
/// is the folder that the command starts in.
pub fn may_be_named(command: &str, workdir: &Path) -> bool {
    current().is_some_and(|call| {
        workdir.starts_with(&call.folder) || mentions(command, &call.folder).unwrap_or(false)
    })
}

/// Whether `command` has both the settings folder's name and the name of the
/// folder that holds it, or a variable for that one.
fn mentions(command: &str, folder: &Path) -> Option<bool> {
    let name = folder.file_name()?.to_str()?;
    let above = folder.parent()?.file_name()?.to_str()?;
    let (command, name, above) = if cfg!(windows) {
        let lower = str::to_ascii_lowercase;
        (lower(command), lower(name), lower(above))
    } else {
        (command.to_owned(), name.to_owned(), above.to_owned())
    };
    let whole = |word: &str| {
        command.match_indices(word).any(|(at, _)| {
            command[at + word.len()..]
                .chars()
                .next()
                .is_none_or(|next| !(next.is_alphanumeric() || matches!(next, '_' | '-' | '.')))
        })
    };
    let variable = ["XDG_CONFIG_HOME", "APPDATA"].iter().any(|name| {
        let name = if cfg!(windows) {
            name.to_ascii_lowercase()
        } else {
            (*name).to_owned()
        };
        command.contains(&name)
    });
    Some(whole(&name) && (variable || whole(&above)))
}

/// `command` with the folder above the settings folder written out where the
/// text has a variable for it: `$XDG_CONFIG_HOME`, and `APPDATA` on Windows, in
/// the spellings of Bash, PowerShell and `cmd`.
pub fn with_config_home(command: &str) -> String {
    let Some(home) = current().and_then(|call| {
        let home = call.folder.parent()?.to_str()?;
        Some(home.to_owned())
    }) else {
        return command.to_owned();
    };
    let mut text = command.to_owned();
    let names: &[&str] = if cfg!(windows) {
        &["XDG_CONFIG_HOME", "APPDATA"]
    } else {
        &["XDG_CONFIG_HOME"]
    };
    for name in names {
        text = with_default(&text, name, &home);
        for spelling in [
            format!("${{env:{name}}}"),
            format!("$env:{name}"),
            format!("%{name}%"),
            format!("${name}"),
        ] {
            text = text.replace(&spelling, &home);
        }
    }
    text
}

/// Replace `${NAME}` and `${NAME:-default}` in `text`.
fn with_default(text: &str, name: &str, value: &str) -> String {
    let opening = format!("${{{name}");
    let mut written = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(&opening) {
        let after = &rest[at + opening.len()..];
        // The default can hold a variable of its own, such as `${HOME}`.
        let mut depth = 1usize;
        let end = after.char_indices().find_map(|(at, c)| {
            match c {
                '{' => depth += 1,
                '}' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(at)
        });
        let Some(end) = end.filter(|_| after.starts_with(['}', ':', '-'])) else {
            written.push_str(&rest[..at + opening.len()]);
            rest = after;
            continue;
        };
        written.push_str(&rest[..at]);
        written.push_str(value);
        rest = &after[end + 1..];
    }
    written.push_str(rest);
    written
}

/// Which settings files to compare around a command that works on the places
/// `used` and has the places `written` in its text. `None` if it names none.
///
/// A folder above the settings folder counts only as a place that the command
/// works on: a lone `/` in a text is rarely a path.
pub(super) fn named_files(folder: &Path, used: &[PathBuf], written: &[PathBuf]) -> Option<Files> {
    let folder_place = real(folder)?;
    let is_folder = |path: &Path| real(path).is_some_and(|place| same(&place, &folder_place));
    let is_above = |path: &Path| {
        real(path).is_some_and(|place| folder_place.ancestors().any(|above| same(&place, above)))
    };
    // The shell fills in such a name, so it can stand for any file.
    let has_wildcard = |path: &Path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().contains(['*', '?', '[', '$']))
            && path.parent().is_some_and(is_folder)
    };
    if used.iter().any(|path| is_above(path))
        || written.iter().any(|path| is_folder(path))
        || used.iter().chain(written).any(|path| has_wildcard(path))
    {
        return Some(Files::All);
    }
    let files: BTreeSet<_> = used
        .iter()
        .chain(written)
        .filter_map(|path| settings_file(folder, path))
        .collect();
    (!files.is_empty()).then_some(Files::Named(files))
}

/// Watch settings files around the command that this call is about to start, if
/// it names any. `used` are the places that the command works on, and `written`
/// the paths that are written anywhere in its text.
pub fn expect_command(used: &[PathBuf], written: &[PathBuf], description: Option<&str>) {
    let Some(call) = current() else { return };
    let watch = named_files(&call.folder, used, written).map(|files| CommandWatch {
        files,
        folder: call.folder.clone(),
        reporter: call.reporter.clone(),
        description: description.map(str::to_owned),
        before: Mutex::default(),
    });
    *lock(&call.command) = watch;
}

/// The watch for the command that starts now, handed out once.
pub fn take_command() -> Option<CommandWatch> {
    lock(&current()?.command).take()
}
