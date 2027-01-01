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
        let changed = {
            let mut health = super::HEALTH.lock();
            std::mem::replace(&mut health.connected, connected) != connected
        };
        if changed {
            super::NOTICE_AVAILABILITY.notify_waiters();
        }
        tokio::select! {
            _ = interval.tick() => {},
            changed = clients.changed() => if changed.is_err() { return; },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use cortexkit_bus_client::{BusClientOptions, Error, HubClient, HubUnavailableReason};
    use serde_json::{json, Value};
    use subc_protocol::{Frame, FrameType};
    use subc_transport::connection_file::{self, ConnectionInfo, Endpoint, SCHEMA_VERSION};
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    async fn local_nats() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("nats://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = socket.into_split();
            writer.write_all(b"INFO {\"server_id\":\"local\",\"version\":\"2.15.0\",\"proto\":1,\"headers\":true,\"max_payload\":1048576,\"auth_required\":true,\"nonce\":\"test-nonce\"}\r\n").await.unwrap();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line == "PING" && writer.write_all(b"PONG\r\n").await.is_err() {
                    break;
                }
            }
        });
        url
    }

    async fn serve_ckbus_without_hub(
        listener: TcpListener,
        conn: ConnectionInfo,
        nats_url: String,
    ) {
        let (mut socket, _) = listener.accept().await.unwrap();
        subc_transport::authenticate_server(
            &mut socket,
            &conn.key,
            &conn.daemon_id,
            &conn.daemon_ver,
            Duration::from_secs(30),
        )
        .await
        .unwrap();
        let expires_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 900;
        while let Ok(Some(request)) = aft_base::subc_fake::read_frame(&mut socket).await {
            let header = request.header;
            if header.ty == FrameType::Goodbye {
                break;
            }
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            let (kind, body) = match header.channel {
                0 => {
                    assert_eq!(body["op"], "route.open");
                    assert_eq!(body["target"]["module_id"], "ckbus");
                    (
                        FrameType::Response,
                        json!({"op":"route.open", "route_channel":40, "route_epoch":1}),
                    )
                }
                _ => match body["method"].as_str().unwrap() {
                    "ckbus.hub_credential" => (
                        FrameType::Error,
                        json!({
                            "code": "hub_unavailable", "message": "no hub configured",
                            "detail": {"reason": "not_set_up"},
                        }),
                    ),
                    "ckbus.credential" => (
                        FrameType::Response,
                        json!({"result": {
                            "jwt": "test-local-jwt",
                            "exp": expires_at,
                            "acct": "box_test", "credential_public": "UKEY0",
                            "server_url": nats_url, "inbox_prefix": "_INBOX.UKEY0",
                        }}),
                    ),
                    "ckbus.nonce_sign" => (
                        FrameType::Response,
                        json!({"result": {
                            "signature_b64": STANDARD.encode([42; 64]),
                        }}),
                    ),
                    method => panic!("unexpected ckbus method: {method}"),
                },
            };
            let reply = Frame::build_with_version(
                header.ver,
                kind,
                header.flags,
                header.channel,
                header.epoch,
                header.corr,
                serde_json::to_vec(&body).unwrap(),
            )
            .unwrap();
            subc_transport::write_frame(&mut socket, &reply)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn local_bus_health_stays_connected_without_a_hub() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connection.json");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let conn = ConnectionInfo {
            schema: SCHEMA_VERSION,
            wire_version: None,
            endpoints: vec![Endpoint {
                host: "127.0.0.1".into(),
                port: listener.local_addr().unwrap().port(),
            }],
            key: subc_transport::generate_key().unwrap(),
            daemon_id: subc_transport::generate_daemon_id().unwrap(),
            pid: std::process::id(),
            daemon_ver: "0.40.3".into(),
        };
        connection_file::write_atomic(&path, &conn).unwrap();
        let daemon = tokio::spawn(serve_ckbus_without_hub(listener, conn, local_nats().await));
        let consumer = Arc::new(
            SubcConsumer::connect(&path, Default::default())
                .await
                .unwrap(),
        );
        let mut options = BusClientOptions::new("aft").unwrap();
        options.startup_grace = Duration::ZERO;
        let hub = HubClient::connect(consumer.clone(), options.clone()).await;
        assert!(
            matches!(
                &hub,
                Err(Error::HubUnavailable(HubUnavailableReason::NotSetUp))
            ),
            "expected a typed no-hub refusal, got {:?}",
            hub.err()
        );

        // AFT samples the local BusClient, not the separate hub connection.
        let client = BusClient::connect(consumer, options).await.unwrap();
        let health = ConnectionHealth::connecting();
        let now = Instant::now();
        assert!(health.sample(now, |since| read_client_state(Some(&client), since)));
        let past_grace = now + Duration::from_secs(61);
        assert!(health.sample(past_grace, |since| read_client_state(Some(&client), since)));
        assert_eq!(health.reconnecting_at(past_grace), None);
        daemon.abort();
    }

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
