use std::{
    sync::{mpsc, Arc, OnceLock, Weak},
    time::{Duration, Instant},
};

use cortexkit_bus_client::BusClient;
use parking_lot::Mutex;
use subc_client_rs::{ServerDescription, SubcConsumer};
use tokio::{runtime::Handle, sync::watch};

const DESCRIBE_TIMEOUT: Duration = Duration::from_millis(150);

#[derive(Clone, Copy)]
enum State {
    Connected,
    Reconnecting { since: Instant },
}

struct Connection {
    state: Mutex<State>,
    daemon_consumer: OnceLock<(Weak<SubcConsumer>, Handle)>,
}

/// Bus connectivity and access to daemon diagnostics for this module session.
#[doc(hidden)]
#[derive(Clone)]
pub struct ConnectionHealth(Arc<Connection>);

impl ConnectionHealth {
    #[doc(hidden)]
    pub fn connecting() -> Self {
        Self(Arc::new(Connection {
            state: Mutex::new(State::Reconnecting {
                since: Instant::now(),
            }),
            daemon_consumer: OnceLock::new(),
        }))
    }

    pub(super) fn share_daemon_consumer(&self, consumer: &Arc<SubcConsumer>) {
        let _ = self
            .0
            .daemon_consumer
            .set((Arc::downgrade(consumer), Handle::current()));
    }

    /// Blocks the rollup thread briefly. Do not call from a reply handler.
    #[doc(hidden)]
    pub fn describe_daemon(&self) -> Option<ServerDescription> {
        let (consumer, runtime) = self.0.daemon_consumer.get()?;
        let consumer = consumer.upgrade()?;
        let (reply, result) = mpsc::sync_channel(1);
        // Poll on the consumer's runtime so SDK reconnect work stays on it.
        let task = runtime.spawn(async move {
            let _ = reply.send(consumer.server_describe().await.ok());
        });
        match result.recv_timeout(DESCRIBE_TIMEOUT) {
            Ok(description) => description,
            Err(_) => {
                task.abort();
                None
            }
        }
    }

    #[doc(hidden)]
    pub fn reconnecting_for(&self) -> Option<Duration> {
        self.reconnecting_at(Instant::now())
    }

    fn reconnecting_at(&self, now: Instant) -> Option<Duration> {
        match *self.0.state.lock() {
            State::Connected => None,
            State::Reconnecting { since } => Some(now.saturating_duration_since(since)),
        }
    }

    fn sample(&self, now: Instant, read: impl FnOnce(Instant) -> State) -> bool {
        let mut state = self.0.state.lock();
        let since = match *state {
            State::Connected => now,
            State::Reconnecting { since } => since,
        };
        *state = read(since);
        matches!(*state, State::Connected)
    }
}

fn read_client_state(client: Option<&BusClient>, since: Instant) -> State {
    match client.map(|client| client.connection().client().connection_state()) {
        Some(async_nats::connection::State::Connected) => State::Connected,
        _ => State::Reconnecting { since },
    }
}

pub(super) async fn monitor(
    health: ConnectionHealth,
    mut clients: watch::Receiver<Option<Arc<BusClient>>>,
) {
    // The SDK's connection_changes watch only reports connection replacement.
    // Sample the current NATS client's own state to see in-place reconnects,
    // independent of how long the ledger scan or a KV/event publish takes.
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let connected = health.sample(Instant::now(), |since| {
            read_client_state(clients.borrow_and_update().as_deref(), since)
        });
        super::HEALTH.lock().connected = connected;
        tokio::select! {
            _ = interval.tick() => {},
            changed = clients.changed() => if changed.is_err() { return; },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fleet_health_signal_keeps_the_first_disconnect_and_clears_on_reconnect() {
        let health = ConnectionHealth::connecting();
        let start = Instant::now();
        assert!(health.reconnecting_at(start).is_some());
        health.sample(start, |_| State::Connected);
        assert_eq!(health.reconnecting_at(start), None);

        let drop_at = start + Duration::from_secs(1);
        health.sample(drop_at, |since| State::Reconnecting { since });
        health.sample(drop_at + Duration::from_secs(59), |since| {
            State::Reconnecting { since }
        });
        assert_eq!(
            health.reconnecting_at(drop_at + Duration::from_secs(60)),
            Some(Duration::from_secs(60))
        );
        health.sample(drop_at + Duration::from_secs(61), |_| State::Connected);
        assert_eq!(
            health.reconnecting_at(drop_at + Duration::from_secs(61)),
            None
        );

        let next_drop = drop_at + Duration::from_secs(62);
        health.sample(next_drop, |since| State::Reconnecting { since });
        assert_eq!(health.reconnecting_at(next_drop), Some(Duration::ZERO));
    }
}
