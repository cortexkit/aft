use std::borrow::Cow;
use std::ops::Range;

// macOS volumes and Windows file systems are case-insensitive by default, so a
// program runs under any letter-case spelling of its name.
pub(super) const FOLD_EXECUTABLE_CASE: bool = cfg!(any(target_os = "macos", windows));

/// How the host finds a program from the name a command gives it. The
/// scanner picks a program's model by that name, so every spelling that runs
/// the same program must select the same model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ExecutableNames {
    /// The file system ignores letter case, so `GIT` runs `git`.
    pub fold_case: bool,
    /// Git Bash on Windows (MSYS2/Cygwin) runs `git` for `git.exe`: its
    /// runtime appends `.exe` when it looks a name up, and finds an explicit
    /// `.exe` name directly.
    pub strip_exe: bool,
}

impl ExecutableNames {
    /// Names match exactly, as on Linux.
    pub(super) const EXACT: Self = Self {
        fold_case: false,
        strip_exe: false,
    };
    /// How Git Bash on Windows finds programs.
    pub(super) const WINDOWS: Self = Self {
        fold_case: true,
        strip_exe: true,
    };
    /// How programs are found on the platform the scanner runs on.
    pub(super) const HOST: Self = Self::with_case_folding(FOLD_EXECUTABLE_CASE);

    /// The host's rules with letter-case folding turned on or off. Windows
    /// folds case, so without folding the `.exe` rule is off as well.
    pub(super) const fn with_case_folding(fold_case: bool) -> Self {
        Self {
            fold_case,
            strip_exe: fold_case && cfg!(windows),
        }
    }

    /// Whether programs look environment names up regardless of letter
    /// case, so that `editor=… git commit` sets `EDITOR` for git. Native
    /// Windows programs do; Git Bash passes a lowercase name through
    /// unchanged. Only a Windows scan strips `.exe`, so that marks a scan
    /// for Windows made on another host, as the tests do.
    pub(super) const fn environment_ignores_case(self) -> bool {
        cfg!(windows) || self.strip_exe
    }
}

pub(super) fn basename(word: &str) -> &str {
    if cfg!(windows) {
        word.rsplit(['/', '\\']).next().unwrap_or(word)
    } else {
        word.rsplit('/').next().unwrap_or(word)
    }
}

pub(super) fn fold_basename(word: &str, fold: bool) -> Cow<'_, str> {
    let basename = basename(word);
    if !fold || !basename.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Cow::Borrowed(word);
    }
    let mut folded = word.to_owned();
    folded[word.len() - basename.len()..].make_ascii_lowercase();
    Cow::Owned(folded)
}

/// `word` with its basename spelled the one way that selects the program's
/// model: case folded, then one trailing `.exe` (in any letter case)
/// removed when the host finds programs without it. A name that is only
/// `.exe` is kept.
pub(super) fn program_name(word: &str, names: ExecutableNames) -> Cow<'_, str> {
    let folded = fold_basename(word, names.fold_case);
    let len = folded.len();
    if names.strip_exe
        && basename(&folded).len() > ".exe".len()
        && folded.as_bytes()[len - 4..].eq_ignore_ascii_case(b".exe")
    {
        // The four bytes are ASCII, so the cut is on a character boundary.
        let mut stripped = folded.into_owned();
        stripped.truncate(len - 4);
        return Cow::Owned(stripped);
    }
    folded
}

pub(super) fn host_patterns(
    source: &str,
    head: Option<Range<usize>>,
    names: ExecutableNames,
) -> Vec<String> {
    if let Some(head) = head.filter(|_| names != ExecutableNames::EXACT) {
        let word = &source[head.clone()];
        if let Cow::Owned(folded) = program_name(word, names) {
            // Rewrite only literal executable words, not variable names or
            // command substitutions used to compute an executable at runtime.
            if crate::bash_parse::parse(word).is_some_and(|parsed| {
                parsed.args.len() == 1 && parsed.appends_to.is_none() && parsed.heredoc.is_none()
            }) {
                let mut normalized = source.to_owned();
                normalized.replace_range(head, &folded);
                // The host also checks the original spelling, so normalization
                // can't discard a deny rule that matches only that spelling.
                return vec![normalized.trim().to_owned(), source.trim().to_owned()];
            }
        }
    }
    vec![source.trim().to_owned()]
}
