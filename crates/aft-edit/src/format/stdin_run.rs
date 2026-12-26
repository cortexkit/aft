//! Run a formatter over text AFT has just saved, and install its result.
//!
//! The formatter reads the text on stdin and prints the formatted text. It
//! never writes the real file, so a save made while it runs survives, and a
//! timeout or crash leaves the file exactly as AFT wrote it.

use std::path::Path;
use std::time::Duration;

use super::{formatter_excluded_path, ignore_rules, FormatError};
use crate::edit::guarded::{self, ReplaceError};
use crate::edit::mutation;
use crate::edit::tool_launcher::{ToolCommand, ToolLauncher, ToolStdin, ToolTimeout};

/// What AFT has just saved to a file, which the formatter may replace.
#[derive(Clone, Copy)]
pub struct WrittenFile<'a> {
    pub bytes: &'a [u8],
    /// The caller still holds the file's write lock, so taking it again to
    /// install the result would deadlock.
    pub lock_held: bool,
    /// A link to the file, if only the link's name tells the language, for
    /// example `app.ts` that leads to `store/3f2a`.
    pub language_link: Option<&'a Path>,
}

/// What formatting a saved file did.
#[derive(Debug, PartialEq, Eq)]
pub struct FormatOutcome {
    /// The file now holds the formatter's result, even if that changed nothing.
    pub formatted: bool,
    /// Why the file was left as AFT wrote it; see [`super::auto_format`].
    pub skipped_reason: Option<String>,
    /// The formatted text, set only when `formatted` is true.
    pub text: Option<String>,
    /// Warnings from installing the result, for the reply's `warnings` array.
    pub warnings: Vec<String>,
}

impl FormatOutcome {
    pub(super) fn skipped(reason: &str) -> Self {
        Self {
            formatted: false,
            skipped_reason: Some(reason.to_string()),
            text: None,
            warnings: Vec::new(),
        }
    }
}

/// A formatter resolved for one file.
pub(super) struct StdinFormatter<'a> {
    pub tool: &'a str,
    pub command: &'a str,
    pub args: &'a [String],
    pub path: &'a Path,
    pub working_dir: Option<&'a Path>,
    pub timeout_secs: u32,
}

pub(super) enum StdinResult {
    Formatted(String),
    /// The project's formatter settings leave this path alone.
    Excluded,
}

impl StdinFormatter<'_> {
    pub(super) fn run(
        &self,
        tool_policy: &dyn ToolLauncher,
        written: WrittenFile<'_>,
    ) -> Result<StdinResult, FormatError> {
        let failed = |stderr: String| FormatError::Failed {
            tool: self.command.to_string(),
            stderr,
        };
        let text = std::str::from_utf8(written.bytes)
            .map_err(|_| failed("the file is not UTF-8".to_string()))?;
        if ignore_rules::excluded_before_run(self.tool, self.path, self.working_dir) {
            return Ok(StdinResult::Excluded);
        }
        // Older Biome releases garble a byte order mark read from stdin.
        const BYTE_ORDER_MARK: &str = "\u{feff}";
        let (mark, body) = match text.strip_prefix(BYTE_ORDER_MARK) {
            Some(body) if self.tool == "biome" => (BYTE_ORDER_MARK, body),
            _ => ("", text),
        };
        // These tools print an ignored file back unchanged and, in most
        // versions, say nothing. That looks like a file that was already
        // clean, so add blank lines at the end: formatting always removes
        // them, and text that still has them was not formatted.
        let marks_ignored_text = matches!(self.tool, "biome" | "oxfmt" | "prettier");
        let blank_lines = match (marks_ignored_text, body.contains("\r\n")) {
            (false, _) => "",
            (true, true) => "\r\n\r\n\r\n",
            (true, false) => "\n\n\n",
        };
        let input = format!("{body}{blank_lines}");

        let args: Vec<&str> = self.args.iter().map(String::as_str).collect();
        let outcome = tool_policy
            .run(ToolCommand {
                stdin: ToolStdin::Source {
                    source: input.clone(),
                    // A formatter that refuses the file can exit before it has
                    // read all of it; its exit status and message matter then.
                    may_stop_reading: true,
                },
                timeout: ToolTimeout::AfterPreparation(Duration::from_secs(u64::from(
                    self.timeout_secs,
                ))),
                ..ToolCommand::external(
                    self.command,
                    &args,
                    self.config_lookup_dir(),
                    self.timeout_secs,
                )
            })
            .into_result(self.command)?;
        if !outcome.status.success() {
            return Err(failed(outcome.stderr));
        }
        if outcome.truncated || !outcome.stdout_utf8_valid {
            return Err(failed("output was cut short or is not UTF-8".to_string()));
        }

        let output = outcome.stdout;
        let unchanged = output == input;
        let excluded = unchanged
            && (marks_ignored_text || formatter_excluded_path(&outcome.stderr))
            // Ruff 0.1.2, Black before 26 and rustfmt (for generated files)
            // print nothing for a file they skip.
            || output.trim().is_empty() && !body.trim().is_empty()
            // Stable rustfmt warns that it can't use `ignore` and formats the
            // file; nightly applies `ignore` only when given a file name.
            || self.tool == "rustfmt"
                && !outcome.stderr.contains("can't set `ignore")
                && ignore_rules::rustfmt_ignores(self.path);
        if excluded {
            return Ok(StdinResult::Excluded);
        }
        let output = output.strip_suffix(blank_lines).unwrap_or(&output);
        Ok(StdinResult::Formatted(format!("{mark}{output}")))
    }

    /// Where the formatter starts. On stdin, rustfmt, Deno and older Black
    /// releases look for their configuration from the working directory
    /// instead of from the file, so start those beside the file.
    fn config_lookup_dir(&self) -> Option<&Path> {
        self.path
            .parent()
            .filter(|parent| {
                matches!(self.tool, "rustfmt" | "deno" | "black") && !parent.as_os_str().is_empty()
            })
            .or(self.working_dir)
    }
}

pub(super) enum InstallOutcome {
    /// The file holds the formatted text; these are the write's warnings.
    Installed(Vec<String>),
    /// Someone else changed the file, so their version stays.
    Changed,
    /// Someone else deleted the file, so there is nothing to format.
    Deleted,
}

/// Replace the file with `formatted` if it still holds what AFT wrote.
pub(super) fn install(
    path: &Path,
    written: WrittenFile<'_>,
    formatted: &str,
) -> std::io::Result<InstallOutcome> {
    let _lock = (!written.lock_held).then(|| mutation::lock_files(&[path]));
    // Taken before the comparison, so that a save after it is noticed too.
    let seen = mutation::Version::without_content(path);
    // Compare the bytes rather than file times: AFT releases the lock before
    // formatting, so a save can land before any version could be recorded.
    match mutation::read_regular(path) {
        Ok(bytes) if bytes == written.bytes => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(InstallOutcome::Deleted);
        }
        _ => return Ok(InstallOutcome::Changed),
    }
    if formatted.as_bytes() == written.bytes {
        return Ok(InstallOutcome::Installed(Vec::new()));
    }
    match guarded::replace_seen(path, formatted.as_bytes(), &seen) {
        Ok(write) => Ok(InstallOutcome::Installed(write.warnings)),
        Err(ReplaceError::Changed(_)) => Ok(InstallOutcome::Changed),
        Err(ReplaceError::Failed(error)) => Err(error),
    }
}
