//! Settings files around a command. Nobody can see which process wrote a file,
//! so AFT compares just the settings files that the command could have named.
//! For project settings, the command's own text has to name a file or pattern:
//! working on the project doesn't name its settings files.

use super::*;

/// More settings files than any computer has. A folder with more is left alone.
pub(super) const MAX_FILES: usize = 1024;

/// The settings files that a command can have changed.
pub(super) enum Files {
    /// Every one in the personal settings folder.
    All,
    Named(BTreeSet<PathBuf>),
}

#[derive(Default)]
struct ProjectFiles {
    named: BTreeSet<PathBuf>,
    patterns: BTreeMap<PathBuf, Vec<glob::Pattern>>,
}

impl ProjectFiles {
    fn from_text(personal: &Path, written: &[PathBuf]) -> Self {
        static VARIABLE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
            regex::Regex::new(r"\$(?:[a-zA-Z_][a-zA-Z0-9_]*|\{[a-zA-Z_][a-zA-Z0-9_]*\})").unwrap()
        });
        let mut files = Self::default();
        for path in written {
            let Some(parent) = path
                .parent()
                .filter(|folder| has_project_folder_name(folder))
            else {
                continue;
            };
            let Some(name) = settings_name(path).and_then(OsStr::to_str) else {
                continue;
            };
            if name.contains(['*', '?', '[', '$']) {
                let pattern = VARIABLE.replace_all(name, "*");
                // A variable can stand for a filename, but any fixed parts still
                // bound which files the command might have touched.
                if let (Ok(pattern), Some(folder)) = (
                    glob::Pattern::new(&pattern),
                    project_settings_folder(parent),
                ) {
                    files.patterns.entry(folder).or_default().push(pattern);
                }
            } else if let Some(path) = project_settings_file(path) {
                if settings_file(personal, &path).is_none() {
                    files.named.insert(path);
                }
            }
        }
        files
    }

    fn look(&self, personal: &Path) -> Option<Contents> {
        let mut files = self.named.clone();
        for (folder, patterns) in &self.patterns {
            if crate::network_share::withheld(folder) {
                return None;
            }
            let matching = settings_paths(folder, |path| {
                let options = glob::MatchOptions {
                    case_sensitive: !cfg!(windows),
                    require_literal_leading_dot: true,
                    ..glob::MatchOptions::default()
                };
                path.file_name()
                    .and_then(OsStr::to_str)
                    .is_some_and(|name| {
                        !name.contains(':')
                            && patterns.iter().any(|p| p.matches_with(name, options))
                    })
            })?;
            files.extend(
                matching
                    .into_iter()
                    .filter(|path| settings_file(personal, path).is_none()),
            );
        }
        Some(look_at_with(files, |path| {
            if crate::network_share::withheld(path) {
                return Err(crate::network_share::withheld_error());
            }
            read(path)
        }))
    }
}

/// The settings files before a command that names them, kept until the command
/// has ended. It lives in memory only, so a command that outlives this process
/// gives no note.
pub struct CommandWatch {
    personal: Option<Files>,
    personal_folder: PathBuf,
    projects: ProjectFiles,
    reporter: Arc<dyn Reporter>,
    description: Option<String>,
    before: Mutex<Option<Contents>>,
}

impl CommandWatch {
    fn look(&self) -> Option<Contents> {
        let mut contents = self.projects.look(&self.personal_folder)?;
        contents.extend(match &self.personal {
            Some(Files::All) => look_at_all(&self.personal_folder)?,
            Some(Files::Named(files)) => look_at(files.iter().cloned()),
            None => Contents::new(),
        });
        Some(contents)
    }

    /// Look at the settings files. Call it right before the command can start.
    /// A later look replaces an earlier one.
    pub fn starts(&self) {
        *lock(&self.before) = self.look();
    }

    /// Report each settings file that differs and return whether the result
    /// should mention protection. Only the first call does anything.
    pub fn ended(&self) -> bool {
        let Some(mut before) = lock(&self.before).take() else {
            return false;
        };
        let Some(after) = self.look() else {
            return false;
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
        let mut protection_on = None;
        for change in differing.into_iter().chain(gone) {
            if change.before != change.after {
                if change.path.to_str().is_some() {
                    protection_on.get_or_insert_with(|| self.reporter.protection_on());
                }
                self.reporter
                    .report(change.note(By::Command, self.description.clone()));
            }
        }
        protection_on.unwrap_or(false)
    }
}

/// Whether a recorded command can name a settings file. No disk lookups: this
/// is asked for every command.
pub fn may_be_named(command: &str, workdir: &Path) -> bool {
    may_name_project(command, workdir) || may_name_personal(command, workdir)
}

pub fn may_name_personal(command: &str, workdir: &Path) -> bool {
    current().is_some_and(|call| {
        workdir.starts_with(&call.folder) || mentions(command, &call.folder).unwrap_or(false)
    })
}

pub fn may_name_project(command: &str, workdir: &Path) -> bool {
    current().is_some()
        && (has_project_folder_name(workdir)
            || command.contains(".cortexkit")
            || (cfg!(any(windows, target_os = "macos"))
                && command
                    .as_bytes()
                    .windows(b".cortexkit".len())
                    .any(|word| word.eq_ignore_ascii_case(b".cortexkit"))))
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
/// A folder above the personal settings folder counts only as a place that the
/// command works on: a lone `/` in a text is rarely a path.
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

/// Watch settings files around a command. `used` and `written` are candidates
/// for personal settings; `project_written` holds only paths from the command
/// text, not the places a permission scan thinks it might work on.
pub fn expect_command(
    used: &[PathBuf],
    written: &[PathBuf],
    project_written: &[PathBuf],
    description: Option<&str>,
) {
    let Some(call) = current() else { return };
    let personal = if used.is_empty() && written.is_empty() {
        None
    } else {
        named_files(&call.folder, used, written)
    };
    let projects = ProjectFiles::from_text(&call.folder, project_written);
    let watch = (personal.is_some() || !projects.named.is_empty() || !projects.patterns.is_empty())
        .then(|| CommandWatch {
            personal,
            personal_folder: call.folder.clone(),
            projects,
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
