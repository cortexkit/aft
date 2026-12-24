//! Git's global options can select a repository without a shell `cd`.

use std::borrow::Cow;
use std::path::Path;

use super::scan::{
    expanded_text, known_start, literal_path_target, KnownVars, PathArgTarget, ProcessPath,
};
use super::scan_report;
use crate::access_policy::AccessOperation;
use crate::bash_parse::{decode_literal_prefix, decode_literal_word};

/// Report the repository and work tree selected by an invocation. Git may run
/// programs from repository configuration even for nominal reads. Return true
/// if a repository selector cannot be resolved, and add the ones that lead
/// through a per-process folder to `process`.
pub(super) fn targets(
    args: &[&str],
    cwd: Option<&Path>,
    process: &mut Vec<ProcessPath>,
    mut report: impl FnMut(&Path),
) -> bool {
    let shell_word = |raw: &str| {
        decode_literal_word(raw).or_else(|| {
            expanded_text(raw, cwd)
                .ok()
                .filter(|text| !text.contains(['*', '?', '[']))
        })
    };
    let mut resolve =
        |word: Option<&str>, base: Option<&Path>| match literal_path_target(word?, base) {
            PathArgTarget::Path(path) => Some(path),
            PathArgTarget::Paths(_, places) => {
                process.extend(places);
                None
            }
            _ => None,
        };

    // Tell a report the certain start of a selector whose rest is unknown. An
    // attached value follows its `--name=` in the same word.
    let report_start = |raw: Option<&str>, base: Option<&Path>| {
        let Some(raw) =
            raw.filter(|raw| scan_report::active() && decode_literal_word(raw).is_none())
        else {
            return;
        };
        let write = AccessOperation::Write;
        let prefix = decode_literal_prefix(raw);
        let attached = ["--git-dir=", "--work-tree="]
            .into_iter()
            .find_map(|option| prefix.strip_prefix(option));
        match attached {
            Some(value) => {
                if let Some(folder) = known_start::folder_of(value) {
                    known_start::report_folder(raw, &folder, base, write);
                }
            }
            None => known_start::report_from(raw, cwd, base, KnownVars::ALL, write),
        }
    };

    let mut args = args.iter().copied();
    let mut start = cwd.map(Cow::Borrowed);
    let mut git_dir = None;
    let mut work_tree = None;
    let mut selectors = Vec::new();
    let mut changed_dir = false;
    let mut unknown = false;
    loop {
        let Some(raw) = args.next() else {
            // Informational invocations need not read a repository.
            return false;
        };
        let literal = decode_literal_word(raw);
        let prefix;
        let option = if let Some(literal) = literal.as_deref() {
            literal
        } else {
            // An attached value can expand inside a quote that starts before
            // the option, as in "--git-dir=$PWD/.git".
            prefix = decode_literal_prefix(raw);
            if prefix.starts_with("--git-dir=") || prefix.starts_with("--work-tree=") {
                &prefix
            } else {
                raw
            }
        };
        match option {
            "-C" => {
                let raw = args.next();
                let dir = raw.and_then(shell_word);
                // An empty -C is a no-op. Each nonempty -C is relative to
                // the one before it, not to the shell's working directory.
                if dir.as_deref() != Some("") {
                    changed_dir = true;
                    let base = start;
                    start = resolve(dir.as_deref(), base.as_deref()).map(Cow::Owned);
                    if start.is_none() {
                        unknown = true;
                        report_start(raw, base.as_deref());
                    }
                }
            }
            "--git-dir" | "--work-tree" => {
                let raw = args.next();
                selectors.extend(raw);
                let value = Some(raw.and_then(shell_word));
                if option == "--git-dir" {
                    git_dir = value;
                } else {
                    work_tree = value;
                }
            }
            "-c" | "--config-env" | "--namespace" | "--super-prefix" => {
                args.next();
            }
            _ if option.starts_with("--git-dir=") || option.starts_with("--work-tree=") => {
                selectors.push(raw);
                // Split after shell expansion: a tilde after '=' is not a
                // leading tilde in the argument passed to Git.
                let value = shell_word(raw)
                    .and_then(|word| word.split_once('=').map(|(_, value)| value.to_owned()));
                if option.starts_with("--git-dir=") {
                    git_dir = Some(value);
                } else {
                    work_tree = Some(value);
                }
            }
            _ if option.starts_with('-') => {}
            _ => break,
        }
    }

    for selection in [&git_dir, &work_tree].into_iter().flatten() {
        // Git interprets both options relative to the final -C directory.
        if let Some(path) = resolve(selection.as_deref(), start.as_deref()) {
            report(&path);
        } else {
            unknown = true;
        }
    }
    for raw in selectors {
        report_start(Some(raw), start.as_deref());
    }
    if let Some(start) = start.as_deref().filter(|_| changed_dir) {
        report(start);
    }
    unknown
}
