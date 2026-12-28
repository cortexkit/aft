//! The PTY views `bash_status` returns without `output_offset`: the terminal
//! screen and a bounded tail of the raw capture.
//!
//! A PTY capture can reach hundreds of MiB while the agent keeps polling it,
//! so neither view reads the whole capture on every poll. Each task's screen
//! keeps its terminal emulator and the capture offset it has parsed up to, so
//! a poll parses only the bytes written since the previous one. Raw output is
//! the capture's last page, the same amount one `output_offset` page returns.

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use crate::bash_background::persistence::{TaskArtifact, ValidatedArtifact};
use crate::bash_background::registry::ARTIFACT_PAGE_BYTES;
use crate::context::AppContext;

/// How many tasks' screens stay parsed. Each holds one screen of cells.
const MAX_SCREENS: usize = 32;

/// How many parsed bytes a screen remembers from just before its offset. A
/// later poll checks the capture still holds them there, so a capture that
/// was replaced rather than appended to is parsed again from its start.
const FINGERPRINT_BYTES: usize = 64;

/// Where a task's PTY capture is read from.
pub(super) enum PtyCapture<'a> {
    /// Through the task registry, which checks the caller may read the task.
    Registry {
        ctx: &'a AppContext,
        task_id: &'a str,
        session_id: &'a str,
    },
    /// A capture file opened from the task's bundle on disk.
    Disk(ValidatedArtifact, u64),
}

impl PtyCapture<'_> {
    fn len(&mut self) -> Result<u64, String> {
        match self {
            Self::Registry {
                ctx,
                task_id,
                session_id,
            } => ctx
                .bash_background()
                .read_artifact_page(task_id, session_id, TaskArtifact::Pty, u64::MAX)
                .map(|page| page.next_offset),
            Self::Disk(file, _) => file.len().map_err(|error| error.to_string()),
        }
    }

    /// Up to one page, or two when looking for context before the raw tail.
    fn read_page(&mut self, offset: u64, context: bool) -> Result<(Vec<u8>, bool, u64), String> {
        match self {
            Self::Registry {
                ctx,
                task_id,
                session_id,
            } => {
                let registry = ctx.bash_background();
                let page = if context {
                    registry.read_artifact_page_context(
                        task_id,
                        session_id,
                        TaskArtifact::Pty,
                        offset,
                    )
                } else {
                    registry.read_artifact_page(task_id, session_id, TaskArtifact::Pty, offset)
                }?;
                Ok((page.bytes, page.has_more, page.removed_prefix))
            }
            Self::Disk(file, cut) => {
                let cap = ARTIFACT_PAGE_BYTES * if context { 2 } else { 1 };
                let bytes = file
                    .read_range(offset, cap as u64)
                    .map_err(|error| error.to_string())?;
                let more = bytes.len() == cap;
                Ok((bytes, more, *cut))
            }
        }
    }
}

struct Screen {
    parser: vt100::Parser,
    rows: u16,
    cols: u16,
    /// Capture bytes parsed so far.
    offset: u64,
    /// The last parsed bytes, up to [`FINGERPRINT_BYTES`].
    fingerprint: Vec<u8>,
    removed_prefix: u64,
    discarding_partial_line: bool,
    skipped_fragment: usize,
}

impl Screen {
    fn new(rows: u16, cols: u16) -> Self {
        Self {
            parser: vt100::Parser::new(rows, cols, 1),
            rows,
            cols,
            offset: 0,
            fingerprint: Vec::new(),
            removed_prefix: 0,
            discarding_partial_line: false,
            skipped_fragment: 0,
        }
    }

    fn feed(&mut self, bytes: &[u8]) {
        let visible = if self.discarding_partial_line {
            let end = bytes.iter().position(|byte| *byte == b'\n');
            self.discarding_partial_line = end.is_none();
            let skipped = end.map_or(bytes.len(), |index| index + 1);
            self.skipped_fragment += skipped;
            &bytes[skipped..]
        } else {
            bytes
        };
        self.parser.process(visible);
        self.offset += bytes.len() as u64;
        self.fingerprint
            .extend_from_slice(&bytes[bytes.len().saturating_sub(FINGERPRINT_BYTES)..]);
        let excess = self.fingerprint.len().saturating_sub(FINGERPRINT_BYTES);
        self.fingerprint.drain(..excess);
    }
}

/// Each capture's screen, with the use count of its latest poll.
#[derive(Default)]
struct Screens {
    by_capture: HashMap<String, (Arc<Mutex<Option<Screen>>>, u64)>,
    uses: u64,
}

static SCREENS: LazyLock<Mutex<Screens>> = LazyLock::new(Default::default);

/// The screen kept for `key`, created for `rows` by `cols` if there is none.
/// Evicts the least recently used screen when the cache is full.
fn screen_for(key: &str) -> Arc<Mutex<Option<Screen>>> {
    let mut screens = SCREENS.lock().unwrap_or_else(PoisonError::into_inner);
    screens.uses += 1;
    let uses = screens.uses;
    if !screens.by_capture.contains_key(key) && screens.by_capture.len() >= MAX_SCREENS {
        let oldest = screens
            .by_capture
            .iter()
            .min_by_key(|(_, (_, last_used))| *last_used)
            .map(|(key, _)| key.clone());
        if let Some(oldest) = oldest {
            screens.by_capture.remove(&oldest);
        }
    }
    let (screen, last_used) = screens
        .by_capture
        .entry(key.to_string())
        .or_insert_with(|| (Arc::new(Mutex::new(None)), 0));
    *last_used = uses;
    Arc::clone(screen)
}

fn forget_screen(key: &str) {
    SCREENS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .by_capture
        .remove(key);
}

/// The current screen of the capture `key` names, parsing only the bytes
/// written since the previous call for the same capture.
pub(super) fn render_screen(
    key: &str,
    capture: &mut PtyCapture<'_>,
    rows: u16,
    cols: u16,
    project: impl FnOnce(&mut vt100::Screen, u16, u16) -> String,
    project_raw: impl FnOnce(&RawTail) -> String,
) -> Result<String, String> {
    let slot = screen_for(key);
    let previous = slot.lock().unwrap_or_else(PoisonError::into_inner).take();
    let mut screen = previous
        .filter(|screen| screen.rows == rows && screen.cols == cols)
        .unwrap_or_else(|| Screen::new(rows, cols));
    // The first page starts at the fingerprint, so one read both confirms
    // the capture still holds the parsed bytes and returns the new ones.
    let (mut page, mut more, removed) =
        capture.read_page(screen.offset - screen.fingerprint.len() as u64, false)?;
    if removed == screen.removed_prefix && page.starts_with(&screen.fingerprint) {
        page.drain(..screen.fingerprint.len());
    } else {
        screen = Screen::new(rows, cols);
        let (initial, has_more, removed) = capture.read_page(0, false)?;
        (page, more) = (initial, has_more);
        screen.removed_prefix = removed;
        screen.discarding_partial_line = removed > 0;
    }
    loop {
        if !page.is_empty() && catch_unwind(AssertUnwindSafe(|| screen.feed(&page))).is_err() {
            drop(screen);
            forget_screen(key);
            return render_fallback(capture, project_raw);
        }
        if !more {
            break;
        }
        let (next, has_more, removed) = capture.read_page(screen.offset, false)?;
        if removed != screen.removed_prefix {
            screen = Screen::new(rows, cols);
            let (initial, has_more, removed) = capture.read_page(0, false)?;
            (page, more) = (initial, has_more);
            screen.removed_prefix = removed;
            screen.discarding_partial_line = removed > 0;
        } else {
            (page, more) = (next, has_more);
        }
    }
    let mut rendered = project(screen.parser.screen_mut(), rows, cols);
    if screen.skipped_fragment > 0 {
        rendered.insert_str(
            0,
            &format!("...<truncated {} bytes>...\n", screen.skipped_fragment),
        );
    }
    *slot.lock().unwrap_or_else(PoisonError::into_inner) = Some(screen);
    Ok(rendered)
}

/// The raw-bytes fallback the screen renderer shows when the terminal
/// emulator panics.
fn render_fallback(
    capture: &mut PtyCapture<'_>,
    project: impl FnOnce(&RawTail) -> String,
) -> Result<String, String> {
    let tail = raw_tail(capture)?;
    let total = tail.omitted + tail.bytes.len() as u64;
    Ok(crate::pty_render::render_raw_tail_fallback(
        project(&tail).as_bytes(),
        total as usize,
    ))
}

/// The end of a PTY capture, at most one page.
pub(super) struct RawTail {
    pub(super) bytes: Vec<u8>,
    /// Capture bytes before `bytes` that were left out.
    pub(super) omitted: u64,
}

impl RawTail {
    /// The tail as `bash_status` shows it, led by a note naming the left-out
    /// bytes when there are any.
    pub(super) fn text(&self, text: String) -> String {
        if self.omitted == 0 {
            return text;
        }
        format!(
            "[PTY raw output: showing the last {} of {} bytes; read earlier bytes with output_offset.]\n{text}",
            self.bytes.len(),
            self.omitted + self.bytes.len() as u64
        )
    }
}

pub(super) fn raw_tail(capture: &mut PtyCapture<'_>) -> Result<RawTail, String> {
    let len = capture.len()?;
    let context = len.saturating_sub(2 * ARTIFACT_PAGE_BYTES as u64);
    let (mut bytes, _, _) = capture.read_page(context, true)?;
    bytes.truncate((len - context) as usize);
    let start =
        ((len - context).saturating_sub(ARTIFACT_PAGE_BYTES as u64) as usize).min(bytes.len());
    let start = aft_base::text_boundary::preserve_token_boundaries(
        &bytes,
        start..bytes.len(),
        ARTIFACT_PAGE_BYTES,
    )
    .start;
    bytes.drain(..start);
    Ok(RawTail {
        bytes,
        omitted: context + start as u64,
    })
}
