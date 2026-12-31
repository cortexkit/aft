//! Bounded, line-oriented delivery for opt-in asynchronous watches.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::task_watches::WatchPattern;

pub const MAX_LINES_PER_NOTIFICATION: usize = 50;
pub const MAX_NOTIFICATIONS_PER_MINUTE: usize = 12;
pub const NOTIFICATION_WINDOW: Duration = Duration::from_secs(60);
pub const MAX_LINE_BYTES: usize = 64 * 1024;
pub const MASKING_LINE_CAP_BYTES: usize = 8 * 1024;
pub const UNAVAILABLE_MATCH_SINGULAR: &str = "1 matching line over {limit} KiB was not shown; AFT can check lines only up to {limit} KiB for secrets.";
pub const UNAVAILABLE_MATCH_PLURAL: &str = "{count} matching lines over {limit} KiB were not shown; AFT can check lines only up to {limit} KiB for secrets.";
pub const UNAVAILABLE_PAGE_SINGULAR: &str = "1 line in this page over {limit} KiB was not shown; AFT can check lines only up to {limit} KiB for secrets.";
pub const UNAVAILABLE_PAGE_PLURAL: &str = "{count} lines in this page over {limit} KiB were not shown; AFT can check lines only up to {limit} KiB for secrets.";

pub fn unavailable_match_text(count: u64, limit: usize) -> String {
    unavailable_text(
        if count == 1 {
            UNAVAILABLE_MATCH_SINGULAR
        } else {
            UNAVAILABLE_MATCH_PLURAL
        },
        count,
        limit,
    )
}

pub fn unavailable_page_text(count: u64) -> String {
    unavailable_text(
        if count == 1 {
            UNAVAILABLE_PAGE_SINGULAR
        } else {
            UNAVAILABLE_PAGE_PLURAL
        },
        count,
        MASKING_LINE_CAP_BYTES,
    )
}

fn unavailable_text(template: &str, count: u64, limit: usize) -> String {
    template
        .replace("{count}", &count.to_string())
        .replace("{limit}", &limit.div_ceil(1024).to_string())
}
pub const EACH_LINE_NEEDS_BACKGROUND: &str =
    "bash_watch: deliver: \"each_line\" needs background: true.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchLine {
    pub stream: String,
    pub offset: u64,
    pub end_offset: u64,
    pub text: String,
    pub count: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unavailable: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetryGap {
    pub reason: String,
    pub dropped_notifications: u64,
    pub known_missing_occurrences: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    #[serde(default)]
    pub evicted_through: u64,
    #[serde(default)]
    pub eviction_epoch: String,
    #[serde(default)]
    pub last_match_version: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LineBatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledged_version: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_gap: Option<RetryGap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub masking_limit_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub snapshot: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal_summary: bool,
    pub lines: Vec<WatchLine>,
    pub dropped_lines: u64,
    pub first_dropped_offset: Option<u64>,
    pub first_dropped_stream: Option<String>,
    pub skipped_long_lines: u64,
}

impl LineBatch {
    pub fn has_matches(&self) -> bool {
        !self.lines.is_empty() || self.dropped_lines > 0
    }

    pub fn merge(&mut self, next: LineBatch) {
        if next.retry_gap.is_some() {
            self.retry_gap = next.retry_gap.clone();
        }
        self.masking_limit_bytes = next.masking_limit_bytes.or(self.masking_limit_bytes);
        self.terminal_summary = next.terminal_summary;
        let mut retained = self.lines.iter().map(|line| line.count).sum::<u64>();
        for mut line in next.lines {
            let keep = line
                .count
                .min((MAX_LINES_PER_NOTIFICATION as u64).saturating_sub(retained));
            let dropped = line.count - keep;
            if dropped > 0 {
                let offset = line.offset + keep * (line.end_offset - line.offset);
                self.drop_line(&line.stream, offset);
                self.dropped_lines = self.dropped_lines.saturating_add(dropped - 1);
            }
            if keep > 0 {
                line.count = keep;
                self.lines.push(line);
                retained += keep;
            }
        }
        self.dropped_lines = self.dropped_lines.saturating_add(next.dropped_lines);
        self.skipped_long_lines = self
            .skipped_long_lines
            .saturating_add(next.skipped_long_lines);
        if self.first_dropped_offset.is_none() {
            self.first_dropped_offset = next.first_dropped_offset;
            self.first_dropped_stream = next.first_dropped_stream;
        }
    }

    fn drop_line(&mut self, stream: &str, offset: u64) {
        self.dropped_lines = self.dropped_lines.saturating_add(1);
        if self.first_dropped_offset.is_none() {
            self.first_dropped_offset = Some(offset);
            self.first_dropped_stream = Some(stream.to_string());
        }
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
            && self.dropped_lines == 0
            && self.skipped_long_lines == 0
            && self
                .retry_gap
                .as_ref()
                .is_none_or(|gap| gap.dropped_notifications == 0)
    }
}

#[derive(Debug, Default)]
struct PartialLine {
    bytes: Vec<u8>,
    offset: u64,
    oversized: bool,
}

#[derive(Debug, Default)]
pub(super) struct LineDelivery {
    streams: HashMap<String, PartialLine>,
    batch: LineBatch,
    retained: usize,
    window: Option<Instant>,
    sent: usize,
}

impl LineDelivery {
    pub fn replay_cursor(&self, stream: &str, cursor: u64) -> u64 {
        let partial = self
            .streams
            .get(stream)
            .filter(|line| !line.bytes.is_empty() || line.oversized)
            .map(|line| line.offset)
            .unwrap_or(cursor);
        let dropped = if self.batch.first_dropped_stream.as_deref() == Some(stream) {
            self.batch.first_dropped_offset.unwrap_or(cursor)
        } else {
            cursor
        };
        self.batch
            .lines
            .iter()
            .filter(|line| line.stream == stream)
            .map(|line| line.offset)
            .fold(cursor.min(partial).min(dropped), u64::min)
    }

    pub fn scan(&mut self, stream: &str, bytes: &[u8], base: u64, pattern: &WatchPattern) {
        let mut partial = self.streams.remove(stream).unwrap_or_else(|| PartialLine {
            offset: base,
            ..PartialLine::default()
        });
        let mut consumed = 0;
        for fragment in bytes.split_inclusive(|byte| *byte == b'\n') {
            let complete = fragment.last() == Some(&b'\n');
            let content = if complete {
                &fragment[..fragment.len() - 1]
            } else {
                fragment
            };
            if !partial.oversized {
                if partial.bytes.len().saturating_add(content.len()) > MAX_LINE_BYTES {
                    partial.bytes.clear();
                    partial.oversized = true;
                } else {
                    partial.bytes.extend_from_slice(content);
                }
            }
            consumed += fragment.len();
            if complete {
                self.finish_line(stream, &partial, base + consumed as u64, pattern);
                partial = PartialLine {
                    offset: base + consumed as u64,
                    ..PartialLine::default()
                };
            }
        }
        self.streams.insert(stream.to_string(), partial);
    }

    fn finish_line(
        &mut self,
        stream: &str,
        partial: &PartialLine,
        end: u64,
        pattern: &WatchPattern,
    ) {
        if partial.oversized {
            self.batch.skipped_long_lines = self.batch.skipped_long_lines.saturating_add(1);
            if self.batch.first_dropped_offset.is_none() {
                self.batch.first_dropped_offset = Some(partial.offset);
                self.batch.first_dropped_stream = Some(stream.to_string());
            }
            return;
        }
        let text = String::from_utf8_lossy(&partial.bytes);
        let matched = match pattern {
            WatchPattern::Substring(needle) => !needle.is_empty() && text.contains(needle),
            WatchPattern::Regex(regex) => regex.is_match(&text),
        };
        if !matched {
            return;
        }
        // Count source lines, not folded rows, so repetition cannot bypass the cap.
        if self.retained >= MAX_LINES_PER_NOTIFICATION {
            self.batch.drop_line(stream, partial.offset);
            return;
        }
        self.retained += 1;
        if let Some(previous) = self.batch.lines.last_mut() {
            if previous.stream == stream
                && previous.offset.saturating_add(
                    previous
                        .count
                        .saturating_mul(previous.end_offset - previous.offset),
                ) == partial.offset
                && previous.text == text
            {
                previous.count = previous.count.saturating_add(1);
                return;
            }
        }
        self.batch.lines.push(WatchLine {
            stream: stream.to_string(),
            offset: partial.offset,
            end_offset: end,
            text: text.into_owned(),
            count: 1,
            unavailable: false,
        });
    }

    pub fn take(
        &mut self,
        now: Instant,
        terminal: bool,
        pattern: &WatchPattern,
    ) -> Option<LineBatch> {
        if terminal {
            for (stream, partial) in std::mem::take(&mut self.streams) {
                if !partial.bytes.is_empty() || partial.oversized {
                    let end = partial.offset.saturating_add(partial.bytes.len() as u64);
                    self.finish_line(&stream, &partial, end, pattern);
                }
            }
        }
        if self
            .window
            .is_none_or(|start| now.saturating_duration_since(start) >= NOTIFICATION_WINDOW)
        {
            self.window = Some(now);
            self.sent = 0;
        }
        if self.sent >= MAX_NOTIFICATIONS_PER_MINUTE {
            for line in std::mem::take(&mut self.batch.lines) {
                self.batch.drop_line(&line.stream, line.offset);
                self.batch.dropped_lines = self.batch.dropped_lines.saturating_add(line.count - 1);
            }
            self.retained = 0;
            if !terminal {
                return None;
            }
            self.batch.terminal_summary = true;
        }
        if self.batch.is_empty() {
            return None;
        }
        self.sent += 1;
        self.retained = 0;
        Some(std::mem::take(&mut self.batch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern() -> WatchPattern {
        WatchPattern::Substring("ERROR".into())
    }

    #[test]
    fn each_line_delivers_all_matches_in_one_block() {
        for pattern in [pattern(), WatchPattern::regex("ERROR.*").unwrap()] {
            let mut delivery = LineDelivery::default();
            delivery.scan("stdout", b"ERROR a\nok\nERROR b\nERROR c\n", 0, &pattern);
            let batch = delivery.take(Instant::now(), false, &pattern).unwrap();
            assert_eq!(
                batch
                    .lines
                    .iter()
                    .map(|line| (line.offset, line.text.as_str()))
                    .collect::<Vec<_>>(),
                vec![(0, "ERROR a"), (11, "ERROR b"), (19, "ERROR c")]
            );
        }
    }

    #[test]
    fn each_line_split_across_blocks_delivered_once() {
        let mut delivery = LineDelivery::default();
        delivery.scan("stdout", b"ER", 40, &pattern());
        assert!(delivery.take(Instant::now(), false, &pattern()).is_none());
        delivery.scan("stdout", b"ROR a\n", 42, &pattern());
        let batch = delivery.take(Instant::now(), false, &pattern()).unwrap();
        assert_eq!(batch.lines[0].text, "ERROR a");
        assert_eq!(batch.lines[0].offset, 40);
        assert!(delivery.take(Instant::now(), true, &pattern()).is_none());
    }

    #[test]
    fn each_line_cap_reports_exact_count_and_offset() {
        let mut delivery = LineDelivery::default();
        for index in 0..53 {
            delivery.scan("stderr", b"ERROR\n", index * 6, &pattern());
        }
        let batch = delivery.take(Instant::now(), false, &pattern()).unwrap();
        assert_eq!(batch.lines.iter().map(|line| line.count).sum::<u64>(), 50);
        assert_eq!(batch.dropped_lines, 3);
        assert_eq!(batch.first_dropped_offset, Some(300));
        assert_eq!(batch.first_dropped_stream.as_deref(), Some("stderr"));
    }

    #[test]
    fn each_line_rate_cap_and_terminal_summary() {
        let now = Instant::now();
        let mut delivery = LineDelivery::default();
        for index in 0..12 {
            delivery.scan("stdout", b"ERROR\n", index * 6, &pattern());
            assert!(delivery.take(now, false, &pattern()).is_some());
        }
        delivery.scan("stdout", b"ERROR\nERROR\n", 72, &pattern());
        assert!(delivery.take(now, false, &pattern()).is_none());
        let batch = delivery.take(now, true, &pattern()).unwrap();
        assert_eq!(batch.dropped_lines, 2);
        assert_eq!(batch.first_dropped_offset, Some(72));
        assert!(batch.lines.is_empty());
        assert!(delivery
            .take(now + NOTIFICATION_WINDOW, false, &pattern())
            .is_none());
        delivery.scan("stdout", b"ERROR\n", 84, &pattern());
        assert_eq!(
            delivery
                .take(now + NOTIFICATION_WINDOW, false, &pattern())
                .unwrap()
                .lines
                .len(),
            1
        );
    }

    #[test]
    fn each_line_folds_only_consecutive_identical_lines() {
        let mut delivery = LineDelivery::default();
        delivery.scan(
            "stdout",
            b"ERROR a\nERROR a\nignore\nERROR a\n",
            0,
            &pattern(),
        );
        let batch = delivery.take(Instant::now(), false, &pattern()).unwrap();
        assert_eq!(batch.lines.len(), 2);
        assert_eq!(batch.lines[0].count, 2);
        assert_eq!(batch.lines[1].count, 1);
    }

    #[test]
    fn each_line_oversized_line_is_bounded_and_explicit() {
        let mut delivery = LineDelivery::default();
        delivery.scan("stdout", &vec![b'x'; MAX_LINE_BYTES], 0, &pattern());
        delivery.scan(
            "stdout",
            b"x\nERROR final",
            MAX_LINE_BYTES as u64,
            &pattern(),
        );
        let batch = delivery.take(Instant::now(), true, &pattern()).unwrap();
        assert_eq!(batch.skipped_long_lines, 1);
        assert_eq!(batch.first_dropped_offset, Some(0));
        assert_eq!(batch.lines[0].text, "ERROR final");
    }

    #[test]
    fn each_line_merges_masked_rows_without_losing_source_spans() {
        let line = |offset, end_offset, count| WatchLine {
            stream: "stdout".into(),
            offset,
            end_offset,
            text: "private line".into(),
            count,
            unavailable: true,
        };
        let mut batch = LineBatch {
            lines: vec![line(42, 10_283, 1)],
            masking_limit_bytes: Some(8 * 1024),
            ..LineBatch::default()
        };
        batch.merge(LineBatch {
            lines: vec![line(10_283, 22_999, 3)],
            ..LineBatch::default()
        });
        assert_eq!(
            batch
                .lines
                .iter()
                .map(|line| (line.offset, line.end_offset, line.count))
                .collect::<Vec<_>>(),
            [(42, 10_283, 1), (10_283, 22_999, 3)]
        );
        assert_eq!(
            format_watch_line_batch("task", &batch),
            "stdout byte 42: 1 matching line over 8 KiB was not shown; AFT can check lines only up to 8 KiB for secrets.\n\
             stdout byte 10283 ×3: 3 matching lines over 8 KiB were not shown; AFT can check lines only up to 8 KiB for secrets."
        );
        batch.merge(LineBatch {
            masking_limit_bytes: Some(16 * 1024),
            ..LineBatch::default()
        });
        let text = format_watch_line_batch("task", &batch);
        assert!(text.contains("over 16 KiB were not shown"), "{text}");
        assert!(!text.contains("private line"), "{text}");
    }
}
/// Render a bounded line batch; offsets refer to the original, unmasked stream.
pub fn format_watch_line_batch(task_id: &str, batch: &LineBatch) -> String {
    let mut text = String::new();
    for line in &batch.lines {
        let body = if line.unavailable {
            crate::task_watch_lines::unavailable_match_text(
                line.count,
                batch
                    .masking_limit_bytes
                    .map(|limit| limit as usize)
                    .unwrap_or(crate::task_watch_lines::MASKING_LINE_CAP_BYTES),
            )
        } else {
            line.text.clone()
        };
        let repeats = if line.count > 1 {
            format!(" ×{}", line.count)
        } else {
            String::new()
        };
        text.push_str(&format!(
            "{} byte {}{repeats}: {}\n",
            line.stream, line.offset, body
        ));
    }
    if batch.dropped_lines > 0 || batch.skipped_long_lines > 0 {
        let incomplete = if batch.skipped_long_lines > 0 {
            format!(
                " {} lines longer than 64 KiB were skipped, so the scan is incomplete.",
                batch.skipped_long_lines
            )
        } else {
            String::new()
        };
        let cursor = if batch.first_dropped_stream.as_deref() == Some("stderr") {
            "stderr_offset"
        } else {
            "output_offset"
        };
        let hint = crate::tool_gate::reply_tool_available("bash_status")
            .then(|| {
                format!(
                    " Read them with bash_status({{ task_id: {}, {cursor}: {} }}).",
                    serde_json::to_string(task_id).unwrap_or_default(),
                    batch.first_dropped_offset.unwrap_or(0)
                )
            })
            .unwrap_or_default();
        text.push_str(&format!(
            "{} matching lines dropped.{incomplete}{hint}\n",
            batch.dropped_lines
        ));
    }
    if let Some(gap) = &batch.retry_gap {
        let missing = match gap.known_missing_occurrences {
            0 => "Some matches may be missing.".to_string(),
            1 => "At least 1 match is missing.".to_string(),
            count => format!("At least {count} matches are missing."),
        };
        let cursor = if gap.stream.as_deref() == Some("stderr") {
            "stderr_offset"
        } else {
            "output_offset"
        };
        let hint = crate::tool_gate::reply_tool_available("bash_status")
            .then(|| {
                format!(
                    " Read the task output with bash_status({{ task_id: {}, {cursor}: {} }}).",
                    serde_json::to_string(task_id).unwrap_or_default(),
                    gap.first_offset.unwrap_or(0)
                )
            })
            .unwrap_or_default();
        text.push_str(&format!("Some watch notices were lost: a stalled connection dropped {} of them, and they cannot be recovered. {missing}{hint}\n", gap.dropped_notifications));
    }
    text.trim_end().to_string()
}

static NEXT_EVICTION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static EVICTION_EPOCH: std::sync::OnceLock<String> = std::sync::OnceLock::new();

pub fn eviction_epoch() -> &'static str {
    EVICTION_EPOCH.get_or_init(|| {
        format!(
            "{}:{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        )
    })
}

#[derive(Clone)]
pub struct Candidate {
    pub eviction_epoch: String,
    pub last_eviction: u64,
    pub fingerprint: Vec<u8>,
    pub frame: crate::protocol::BashPatternMatchFrame,
    pub notifications: u64,
    pub first_version: u64,
    pub last_version: u64,
    pub first_offset: Option<u64>,
    pub last_offset: Option<u64>,
    pub stream: Option<String>,
    pub same_generation: bool,
    pub same_occurrence: bool,
}

impl Candidate {
    pub fn new(mut frame: crate::protocol::BashPatternMatchFrame) -> Self {
        use sha2::Digest;
        let fingerprint = sha2::Sha256::digest(frame.match_text.as_bytes()).to_vec();
        let (first_offset, last_offset, stream) = if let Some(batch) = &frame.batch {
            let stream = batch.lines.first().map(|line| line.stream.clone());
            if batch
                .lines
                .iter()
                .all(|line| Some(&line.stream) == stream.as_ref())
            {
                (
                    batch
                        .lines
                        .first()
                        .map(|line| line.offset)
                        .or(batch.first_dropped_offset),
                    batch.lines.last().map(|line| {
                        line.offset.saturating_add(
                            line.count
                                .saturating_mul(line.end_offset.saturating_sub(line.offset)),
                        )
                    }),
                    stream.or(batch.first_dropped_stream.clone()),
                )
            } else {
                (None, None, None)
            }
        } else {
            (Some(frame.match_offset), Some(frame.match_offset), None)
        };
        let version = frame.match_offset;
        frame.match_text = String::new();
        frame.context = String::new();
        if let Some(batch) = &mut frame.batch {
            batch.lines = Vec::new();
        }
        Self {
            eviction_epoch: eviction_epoch().to_string(),
            last_eviction: NEXT_EVICTION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            fingerprint,
            frame,
            notifications: 1,
            first_version: version,
            last_version: version,
            first_offset,
            last_offset,
            stream,
            same_generation: true,
            same_occurrence: true,
        }
    }

    pub fn merge(&mut self, next: Self) {
        self.same_occurrence &= next.same_occurrence
            && self.fingerprint == next.fingerprint
            && self.first_version == next.first_version;
        self.last_eviction = self.last_eviction.max(next.last_eviction);
        self.notifications = self.notifications.saturating_add(next.notifications);
        self.first_version = self.first_version.min(next.first_version);
        self.last_version = self.last_version.max(next.last_version);
        self.same_generation &= next.same_generation
            && self
                .frame
                .batch
                .as_ref()
                .and_then(|b| b.pending_id.as_ref())
                == next
                    .frame
                    .batch
                    .as_ref()
                    .and_then(|b| b.pending_id.as_ref());
        if self.stream == next.stream {
            self.first_offset = self
                .first_offset
                .zip(next.first_offset)
                .map(|(a, b)| a.min(b));
            self.last_offset = self
                .last_offset
                .zip(next.last_offset)
                .map(|(a, b)| a.max(b));
        } else {
            self.first_offset = None;
            self.last_offset = None;
            self.stream = None;
        }
    }
}
