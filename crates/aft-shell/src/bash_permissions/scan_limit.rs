//! The limit on the work of one scan.
//!
//! A long, odd text (100 KB of `)`, thousands of `ln -s a1 b1;`) can keep the
//! scanner busy for minutes, on a thread that serves other agents too. Two
//! things stop the scan of a text longer than [`ORDINARY`]. The parser may
//! read only a fixed number of bytes: the bash grammar's token scanner looks
//! ahead to the end of the text at every token after a syntax error, so its
//! time follows the bytes it asks for and not the steps it counts. And once
//! the scan has worked for [`PATIENCE`], walks and path lookups that ask
//! [`expired`] end early, and the outermost scan (see [`within`]) drops what
//! they found and answers as for a line it can't read. A shorter text has no
//! limit, so a busy computer can't change its answer.

use std::cell::Cell;
use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use tree_sitter::{Language, ParseOptions, ParseState, Parser, Tree};

use super::scan_report;

/// Bytes of the longest text that is always read to the end.
const ORDINARY: usize = 8 * 1024;
/// How long the scan of a longer text may work. Long lists of ordinary commands
/// need up to a second on an idle computer.
const PATIENCE: Duration = Duration::from_secs(2);
/// Bytes handed to the parser for all the parses of one scan together. A
/// text without errors is read about once by each of its few parses.
const SCAN_BYTES: usize = 24 * 1024 * 1024;
/// Bytes the parser gets at a time. Reading the same piece again before
/// moving on isn't counted, so a piece must be small.
const PIECE: usize = 128;
/// Commands in one pipeline, and folders in one path, that a longer text may
/// have. More of them cost seconds in one step that nothing can stop: the
/// parser's recovery at the end of a broken pipeline, and the search for the
/// part of a path that exists. No path the system opens has as many folders.
const PIPELINE: usize = 10_000;
const FOLDERS: usize = 4_096;

#[derive(Clone, Copy)]
struct Limit {
    bytes: usize,
    /// When to stop; `None` for a text that is always read to the end.
    deadline: Option<Instant>,
    expired: bool,
}

thread_local! {
    /// The limit of the scan running on this thread.
    static RUNNING: Cell<Option<Limit>> = const { Cell::new(None) };
    #[cfg(test)]
    static NO_PATIENCE: Cell<bool> = const { Cell::new(false) };
}

/// Runs `scan` of `text` with one limit for all it does, and tells whether it
/// was stopped, so that its result must not be used. A scan nested in one
/// already running shares that one's limit, and only the outer one is told.
pub(super) fn within<T>(text: &str, scan: impl FnOnce() -> T) -> (T, bool) {
    /// Ends the limit, also when `scan` panics.
    struct End;
    impl Drop for End {
        fn drop(&mut self) {
            RUNNING.set(None);
        }
    }
    if RUNNING.get().is_some() {
        return (scan(), false);
    }
    let patience = PATIENCE;
    #[cfg(test)]
    let patience = if NO_PATIENCE.get() {
        Duration::ZERO
    } else {
        patience
    };
    let long = text.len() > ORDINARY;
    RUNNING.set(Some(Limit {
        bytes: if long { SCAN_BYTES } else { usize::MAX },
        deadline: long.then(|| Instant::now() + patience),
        expired: long && too_deep(text),
    }));
    let _end = End;
    let result = scan();
    (result, expired())
}

/// Whether the running scan must stop. Once true it stays true until the
/// scan's end.
pub(super) fn expired() -> bool {
    let Some(limit) = RUNNING.get() else {
        return false;
    };
    let expired = limit.expired || limit.deadline.is_some_and(|at| Instant::now() >= at);
    if expired && !limit.expired {
        RUNNING.set(Some(Limit { expired, ..limit }));
    }
    expired
}

/// Ends the running scan as if its time were over, because its results grow
/// too large. The answer is that of a line that can't be read.
pub(super) fn give_up() {
    if let Some(limit) = RUNNING.get() {
        RUNNING.set(Some(Limit {
            expired: true,
            ..limit
        }));
    }
}

/// The tree of `source`, syntax errors included; `None` when the limit stops
/// the parser before it is done.
pub(super) fn parse(source: &str, language: &Language) -> Option<Tree> {
    let parse = || {
        if expired() {
            return None;
        }
        let mut parser = Parser::new();
        parser.set_language(language).ok()?;
        let mut read = |at: usize, _| {
            let piece = piece(source, at);
            let mut limit = RUNNING.get().expect("a parse has a limit");
            match limit.bytes.checked_sub(piece.len()) {
                Some(left) => limit.bytes = left,
                None => limit.expired = true,
            }
            RUNNING.set(Some(limit));
            if limit.expired {
                &[]
            } else {
                piece
            }
        };
        let mut progress = |_: &ParseState| match expired() || scan_report::out_of_time() {
            true => ControlFlow::Break(()),
            false => ControlFlow::Continue(()),
        };
        let options = ParseOptions::new().progress_callback(&mut progress);
        let tree = parser.parse_with_options(&mut read, None, Some(options));
        scan_report::checkpoint();
        tree.filter(|_| !expired())
    };
    within(source, parse).0
}

/// The next bytes of `source` from `at`, which end between two characters.
fn piece(source: &str, at: usize) -> &[u8] {
    let mut end = at.saturating_add(PIECE).min(source.len());
    while !source.is_char_boundary(end) {
        end += 1;
    }
    source.as_bytes().get(at..end).unwrap_or_default()
}

/// Whether `source` may have a longer pipeline than [`PIPELINE`], or a path
/// of more than [`FOLDERS`]. A line break ends a pipeline unless it follows
/// the pipe, and so does an empty command, as in the rows of a table.
fn too_deep(source: &str) -> bool {
    let mut commands = 0;
    let long_pipeline = source.split('|').any(|command| {
        let command = command.trim_start();
        let goes_on = !command.is_empty() && !command.contains('\n');
        commands = if goes_on { commands + 1 } else { 0 };
        commands > PIPELINE
    });
    long_pipeline
        || source
            .split_whitespace()
            .any(|word| word.len() > FOLDERS && word.matches('/').count() > FOLDERS)
}

/// Runs `run` with every deadline already past.
#[cfg(test)]
pub(super) fn without_patience<T>(run: impl FnOnce() -> T) -> T {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            NO_PATIENCE.set(false);
        }
    }
    NO_PATIENCE.set(true);
    let _restore = Restore;
    run()
}

#[cfg(test)]
#[path = "scan_limit_tests.rs"]
mod tests;
