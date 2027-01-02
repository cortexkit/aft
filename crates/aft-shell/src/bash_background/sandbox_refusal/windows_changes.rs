use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::LazyLock;

const NOTICE: &str = "AFT's sandbox keeps commands from changing files outside the project:";
const WAY_OUT: &str =
    "The delete and move tools ask the person, or run the command with escape_sandbox.";

/// File policy evidence captured before the Windows command started.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct AtLaunch {
    pub home: String,
    pub protected: Vec<String>,
    pub writable: Vec<String>,
}

impl AtLaunch {
    #[cfg(windows)]
    pub(in crate::bash_background) fn from_profile(
        profile: &crate::sandbox_profile::SandboxProfile,
    ) -> Option<Self> {
        let spelled = |path: &std::path::PathBuf| windows_path(path.to_str()?);
        let protected = profile
            .windows_change_homes
            .iter()
            .filter_map(spelled)
            .collect::<Vec<_>>();
        let home = protected.first()?.clone();
        // The Windows sandbox excludes writes outside its explicit grants. Do
        // not attribute failures under a granted root to the outside rule.
        let writable = profile
            .writable_roots
            .iter()
            .chain(&profile.cache_roots)
            .chain(&profile.writable_files)
            .filter_map(spelled)
            .collect();
        Some(Self {
            home,
            protected,
            writable,
        })
    }

    pub(super) fn find(&self, lines: &[String], can_ask: bool) -> Option<WindowsChangeRefusal> {
        WindowsChangeRefusal::find(lines, can_ask, |path| {
            let key = path.to_lowercase();
            if !self.protected.iter().any(|root| under(&key, root))
                || self.writable.iter().any(|root| under(&key, root))
            {
                return None;
            }
            if under(&key, &self.home) {
                let relative = path.split('/').skip(self.home.split('/').count());
                return Some(
                    std::iter::once("~")
                        .chain(relative)
                        .collect::<Vec<_>>()
                        .join("/"),
                );
            }
            Some(path.to_owned())
        })
    }
}

fn under(lower_path: &str, root: &str) -> bool {
    let root = root.to_lowercase();
    lower_path
        .strip_prefix(&root)
        .is_some_and(|tail| tail.is_empty() || tail.starts_with('/'))
}

/// A denied Windows change named by the command's output.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct WindowsChangeRefusal {
    first: String,
    others: usize,
    can_ask: bool,
}

impl WindowsChangeRefusal {
    /// Only diagnostics that name a path count. An unqualified permission error
    /// could be about the network, a pipe, or something the person cannot write.
    pub(super) fn find(
        lines: &[String],
        can_ask: bool,
        protected: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let mut paths = HashSet::new();
        let mut first = None;
        for line in lines {
            for path in denied_paths(line) {
                let Some(path) = windows_path(path).and_then(|path| protected(&path)) else {
                    continue;
                };
                if paths.insert(path.to_lowercase()) {
                    first.get_or_insert(path);
                }
            }
        }
        Some(Self {
            first: first?,
            others: paths.len() - 1,
            can_ask,
        })
    }

    pub(super) fn notice(&self) -> String {
        let mut line = format!("{NOTICE} {}", self.first);
        if self.others > 0 {
            line.push_str(&format!(" (and {} more)", self.others));
        }
        line.push('.');
        if self.can_ask {
            line.push(' ');
            line.push_str(WAY_OUT);
        }
        line
    }

    pub(super) fn mask_path(mut self, may_name_path: bool) -> Self {
        // Notices are rendered after capture masking. Do not copy a path from
        // raw output into a notice when that task may carry secret values.
        self.first = if may_name_path {
            let secrets = crate::log_redact::SecretValues::default();
            let masked = secrets.redact_output(&self.first);
            crate::log_redact::mask_open_json_secret_value(&masked).into_owned()
        } else {
            "(path withheld)".to_owned()
        };
        self
    }
}

fn denied_paths(line: &str) -> impl Iterator<Item = &str> {
    static MESSAGES: LazyLock<[Regex; 3]> = LazyLock::new(|| {
        [
            // PowerShell/.NET report the path before "is denied".
            r#"(?i)\baccess to the path ['"](?<path>.+?)['"] is denied[.!]?\s*$"#,
            // Python and Node put the path after the error, and may give both ends of a move.
            r#"(?i)(?:\[(?:WinError 5|Errno 13)\] (?:access is denied\.?|permission denied): |\bE(?:PERM|ACCES): (?:operation not permitted|permission denied), \w+ )['"](?<path>.+?)['"](?: (?:->|=>) ['"](?<other>.+?)['"])?\s*$"#,
            // Git Bash and command-line programs such as Rust binaries put the path first.
            r#"(?i)(?:^|[\s'"])(?<path>(?:[a-z]:[\\/]|[\\/]{2})[^\r\n]+?)['"]?: (?:permission denied|access is denied\.?)(?: \(os error 5\))?\s*$"#,
        ].map(|pattern| Regex::new(pattern).expect("valid Windows file denial pattern"))
    });
    MESSAGES
        .iter()
        .find_map(|pattern| pattern.captures(line))
        .into_iter()
        .flat_map(|captures| {
            ["path", "other"]
                .into_iter()
                .filter_map(move |name| captures.name(name).map(|path| path.as_str()))
        })
}

/// Normalize path spellings printed by Windows tools without opening the path.
/// In particular, a Python traceback doubles backslashes and a Win32 path can
/// use either slash. Parent traversal is ambiguous across junctions; omit it.
pub(super) fn windows_path(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let path = path.strip_prefix("//?/").unwrap_or(&path);
    let unc = path
        .get(..4)
        .is_some_and(|head| head.eq_ignore_ascii_case("UNC/"));
    let path = if unc { &path[4..] } else { path };
    let mut parts = path.split('/').filter(|part| !part.is_empty());
    let root = parts.next()?;
    if unc || path.starts_with("//") {
        let share = parts.next()?;
        let rest = checked_parts(parts)?;
        return (checked_component(root) && checked_component(share))
            .then(|| format!("//{root}/{share}{}", rest));
    }
    let bytes = root.as_bytes();
    if !matches!(bytes, [drive, b':'] if drive.is_ascii_alphabetic()) || !path.contains('/') {
        return None;
    }
    Some(format!("{root}{}", checked_parts(parts)?))
}

fn checked_parts<'a>(parts: impl Iterator<Item = &'a str>) -> Option<String> {
    let mut rest = String::new();
    for part in parts {
        if !checked_component(part) {
            return None;
        }
        rest.push('/');
        rest.push_str(part);
    }
    Some(rest)
}

fn checked_component(part: &str) -> bool {
    !matches!(part, "." | "..")
        && !part.contains(|c: char| {
            c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|')
        })
}

#[cfg(test)]
mod tests;
