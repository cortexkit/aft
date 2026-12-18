use std::time::Duration;

/// Whether a failed server start can succeed later without an environment change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FailureDurability {
    Capacity,
    /// A named toolchain or tool-manager gap, replayed until configuration changes.
    Environment,
    /// A missing binary, recognized configuration error, or refused configuration
    /// that will keep failing until search paths or configuration change.
    Permanent,
    /// An unclassified crash or I/O failure, retried with the normal backoff.
    Transient,
    /// A live server exceeded the handshake budget and was reaped. Try again
    /// sooner than after a crash, but give a repeatedly slow server a breather.
    InitializeTimeout,
}

/// Independent backoffs keep timeouts from inheriting a crash's long retry
/// window or shortening the backoff for a subsequent crash.
#[derive(Default)]
pub(super) struct StartBackoff {
    failure: Option<Duration>,
    timeout: Option<Duration>,
}

impl StartBackoff {
    pub(super) fn next_delay(&mut self, durability: FailureDurability) -> Duration {
        let (previous, initial, max) = match durability {
            FailureDurability::Transient => (&mut self.failure, 30, 600),
            FailureDurability::InitializeTimeout => (&mut self.timeout, 2, 10),
            _ => unreachable!("backoff only applies to retryable failures"),
        };
        let delay = previous.map_or(Duration::from_secs(initial), |delay| {
            delay.saturating_mul(2).min(Duration::from_secs(max))
        });
        *previous = Some(delay);
        delay
    }
}
