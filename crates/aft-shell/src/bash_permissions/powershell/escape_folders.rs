//! The folders a PowerShell line may be in when each of its commands runs,
//! for the protected-path check before a one-time run outside the sandbox.
//!
//! A literal location change (`Set-Location`, `cd`, `sl`, `chdir`,
//! `Push-Location`, `pushd`, `cd..`) is followed in order, so a later relative
//! argument resolves in the folder it names. A change can fail, and the
//! scanner flattens nested commands, so the folder before a change stays
//! possible. After a change the reader cannot resolve (a variable, an
//! expression, `Pop-Location`), the line may be anywhere; the folders before
//! it, the starting folder and the project root stay possible. A possible
//! folder that is not the followed one contributes only paths that exist
//! there.

use std::path::{Path, PathBuf};

use super::{heads, paths, policy, ScannedCommand};

/// The folder a literal location change names.
pub(super) struct Target {
    raw: String,
    word: String,
    literal: bool,
}

impl Target {
    fn resolve(&self, from: &Path) -> Option<PathBuf> {
        paths::resolve(&self.raw, &self.word, self.literal, Some(from))
    }
}

pub(super) struct Folders {
    /// The folder the line is in when every change so far was followed.
    exact: Option<PathBuf>,
    /// Other existing folders the line may be in.
    guesses: Vec<PathBuf>,
    start: PathBuf,
    project_root: Option<PathBuf>,
}

impl Folders {
    pub(super) fn new(start: PathBuf, project_root: Option<PathBuf>) -> Self {
        Self {
            exact: Some(start.clone()),
            guesses: Vec::new(),
            start,
            project_root,
        }
    }

    pub(super) fn exact(&self) -> Option<&Path> {
        self.exact.as_deref()
    }

    pub(super) fn guesses(&self) -> impl Iterator<Item = &Path> {
        self.guesses.iter().map(PathBuf::as_path)
    }

    /// Apply a location change: `Some` for a literal folder, `None` for one
    /// the reader cannot resolve.
    pub(super) fn change(&mut self, target: Option<Target>) {
        let before = self.exact.take();
        let mut guesses = match &target {
            Some(target) => {
                self.exact = before.as_deref().and_then(|from| target.resolve(from));
                self.guesses
                    .iter()
                    .filter_map(|from| target.resolve(from))
                    .collect()
            }
            None => {
                let mut guesses = std::mem::take(&mut self.guesses);
                guesses.push(self.start.clone());
                guesses.extend(self.project_root.clone());
                guesses
            }
        };
        // The change may fail or run only on one branch, so the folder before
        // it stays possible.
        guesses.extend(before);
        guesses.retain(|folder| folder.is_dir() && Some(folder) != self.exact.as_ref());
        guesses.sort();
        guesses.dedup();
        self.guesses = guesses;
    }
}

/// `None` when `command` does not change location; `Some(None)` when it
/// does, to a folder the reader cannot resolve.
pub(super) fn location_change(
    command: &ScannedCommand,
    head: &str,
    legacy: bool,
) -> Option<Option<Target>> {
    if paths::location_function(head) {
        return Some(head.eq_ignore_ascii_case("cd..").then(|| Target {
            raw: "..".into(),
            word: "..".into(),
            literal: true,
        }));
    }
    let canonical = heads::canonical(head, legacy);
    if !paths::changes_directory(canonical) {
        return None;
    }
    let follows = canonical.eq_ignore_ascii_case("set-location")
        || canonical.eq_ignore_ascii_case("push-location");
    if !follows || !policy::is_static_word(&command.raw_words[0]) {
        return Some(None);
    }
    Some(literal_target(command))
}

/// The one literal folder operand, positional or as `-Path`/`-LiteralPath`.
/// Any other parameter, a computed word, or the history entries `+` and `-`
/// leave the folder unknown.
fn literal_target(command: &ScannedCommand) -> Option<Target> {
    let mut found: Option<Target> = None;
    let mut pending: Option<bool> = None;
    let mut set = |target: Target| found.replace(target).is_none().then_some(());
    for (raw, word) in command.raw_words.iter().zip(&command.words).skip(1) {
        let word = String::from_utf16(word).ok()?;
        if !policy::is_static_word(raw) {
            return None;
        }
        if let Some(literal) = pending.take() {
            set(Target {
                raw: raw.clone(),
                word,
                literal,
            })?;
            continue;
        }
        if raw.starts_with('-') && word.starts_with('-') {
            let (name, value) = match word.split_once(':') {
                Some((name, value)) => (name, Some(value)),
                None => (word.as_str(), None),
            };
            let literal = if name.eq_ignore_ascii_case("-Path") {
                false
            } else if name.eq_ignore_ascii_case("-LiteralPath") {
                true
            } else if name.eq_ignore_ascii_case("-PassThru") && value.is_none() {
                continue;
            } else {
                return None;
            };
            match value {
                Some(value) => set(Target {
                    raw: raw.split_once(':')?.1.to_owned(),
                    word: value.to_owned(),
                    literal,
                })?,
                None => pending = Some(literal),
            }
            continue;
        }
        set(Target {
            raw: raw.clone(),
            word,
            literal: false,
        })?;
    }
    if pending.is_some() {
        return None;
    }
    found.filter(|target| target.word != "+" && target.word != "-")
}
