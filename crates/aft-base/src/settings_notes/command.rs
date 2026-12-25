//! Settings files around a command. Nobody can see which process wrote a file,
//! so AFT compares the settings folder before and after a command, and only for
//! a command whose own text names that folder or a file in it.

use super::*;

/// More settings files than any computer has. A folder with more is left alone.
pub(super) const MAX_FILES: usize = 1024;

/// The settings folder before a command that names it, kept until the command
/// has ended. It lives in memory only, so a command that outlives this process
/// gives no note.
pub struct CommandWatch {
    folder: PathBuf,
    reporter: Arc<dyn Reporter>,
    description: Option<String>,
    before: Mutex<Option<BTreeMap<PathBuf, Option<Checksum>>>>,
}

impl CommandWatch {
    /// Look at the settings files. Call it right before the command can start.
    /// A later look replaces an earlier one.
    pub fn starts(&self) {
        *lock(&self.before) = look_at_all(&self.folder);
    }

    /// The command has ended: report each settings file that differs. Only the
    /// first call does something.
    pub fn ended(&self) {
        let Some(mut before) = lock(&self.before).take() else {
            return;
        };
        let Some(after) = look_at_all(&self.folder) else {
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

/// Whether `path`, a place that a command names, is the settings folder or a
/// file directly in it.
fn names_settings(folder: &Path, path: &Path) -> bool {
    let Some(folder_place) = real(folder) else {
        return false;
    };
    real(path).is_some_and(|place| same(&place, &folder_place))
        || path
            .parent()
            .and_then(real)
            .is_some_and(|parent| same(&parent, &folder_place))
        || settings_file(folder, path).is_some()
}

/// Watch the settings files around the command that this call is about to
/// start, if one of `places` is the settings folder or a file in it.
pub fn expect_command<'a>(places: impl IntoIterator<Item = &'a Path>, description: Option<&str>) {
    let Some(call) = current() else { return };
    let watch = places
        .into_iter()
        .any(|place| names_settings(&call.folder, place))
        .then(|| CommandWatch {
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
