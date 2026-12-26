//! Clock samples shared by execution and search timing.

mod cpu_time;
pub use cpu_time::ThreadCpuSample;

/// How far ahead of the reader's clock a saved wall-clock time may lie before
/// its age is unknown. Smaller offsets are clock jitter between writers and
/// count as age 0; larger ones mean the clock changed after the time was saved.
pub const MAX_FUTURE_SKEW_MS: u64 = 60_000;
pub const MAX_FUTURE_SKEW_SECS: u64 = 60;

/// Age in milliseconds of a saved wall-clock timestamp `then_ms` at `now_ms`.
///
/// Returns `None` when `then_ms` is more than a minute ahead of `now_ms`. A
/// caller must not treat that as a fresh entry: `now - then` saturating at 0 is
/// what keeps entries written under a wrong clock fresh until the clock catches
/// up. A known age of 0 only means saved no earlier than this reading (within
/// the allowed minute of forward jitter).
pub fn age_of_ms(then_ms: u64, now_ms: u64) -> Option<u64> {
    if then_ms > now_ms {
        return (then_ms - now_ms <= MAX_FUTURE_SKEW_MS).then_some(0);
    }
    Some(now_ms - then_ms)
}

/// [`age_of_ms`] for timestamps counted in whole seconds.
pub fn age_of_secs(then_secs: u64, now_secs: u64) -> Option<u64> {
    if then_secs > now_secs {
        return (then_secs - now_secs <= MAX_FUTURE_SKEW_SECS).then_some(0);
    }
    Some(now_secs - then_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_time_older_than_a_minute_in_the_future_has_unknown_age() {
        let now = 1_700_000_000_000;
        assert_eq!(age_of_ms(now - 5_000, now), Some(5_000));
        assert_eq!(age_of_ms(now, now), Some(0));
        assert_eq!(age_of_ms(now + MAX_FUTURE_SKEW_MS, now), Some(0));
        assert_eq!(age_of_ms(now + MAX_FUTURE_SKEW_MS + 1, now), None);

        let now_secs = 1_700_000_000;
        assert_eq!(age_of_secs(now_secs - 5, now_secs), Some(5));
        assert_eq!(
            age_of_secs(now_secs + MAX_FUTURE_SKEW_SECS, now_secs),
            Some(0)
        );
        assert_eq!(
            age_of_secs(now_secs + MAX_FUTURE_SKEW_SECS + 1, now_secs),
            None
        );
    }
}
