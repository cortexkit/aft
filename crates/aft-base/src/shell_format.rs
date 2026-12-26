//! Stateless text primitives shared by shell persistence and reply renderers.

use std::time::Duration;

/// Port of `packages/aft-bridge/src/bash-format.ts` `formatSeconds` (lines 3-6).
pub fn format_seconds(ms: u64) -> String {
    let mut seconds = format!("{:.1}", ms as f64 / 1000.0);
    if seconds.ends_with(".0") {
        seconds.truncate(seconds.len() - 2);
    }
    format!("{seconds}s")
}

/// A wait limit in words: whole minutes as minutes, anything else in seconds.
pub fn format_wait_limit(ms: u64) -> String {
    match ms {
        60_000 => "1 minute".to_string(),
        ms if ms > 0 && ms % 60_000 == 0 => format!("{} minutes", ms / 60_000),
        ms => format_seconds(ms),
    }
}

/// A retry delay in whole seconds, rounded up so a pending retry never reads
/// as "after 0s": `45s`, `2m`, `4m 30s`.
#[doc(hidden)]
pub fn format_retry_delay(delay: Duration) -> String {
    let seconds = delay.as_secs() + u64::from(delay.subsec_nanos() > 0);
    match (seconds / 60, seconds % 60) {
        (0, seconds) => format!("{seconds}s"),
        (minutes, 0) => format!("{minutes}m"),
        (minutes, seconds) => format!("{minutes}m {seconds}s"),
    }
}

/// Formats `2940` as `2,940`.
#[doc(hidden)]
pub fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

pub fn append_trailing_line(text: &mut String, line: &str) {
    if !text.is_empty() {
        text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
    }
    text.push_str(line);
}

/// Schema lookups are AFT-added trailers, not command output. Both terminal
/// snapshots and completion previews call this after their output size caps.
#[cfg(unix)]
pub fn append_db_schema_hint(text: &mut String, hint: &str) {
    append_trailing_line(text, hint);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_delays_render_in_whole_seconds_rounded_up() {
        assert_eq!(format_retry_delay(Duration::from_millis(1)), "1s");
        assert_eq!(format_retry_delay(Duration::from_secs(45)), "45s");
        assert_eq!(format_retry_delay(Duration::from_secs(120)), "2m");
        assert_eq!(format_retry_delay(Duration::from_secs(270)), "4m 30s");
    }
}
