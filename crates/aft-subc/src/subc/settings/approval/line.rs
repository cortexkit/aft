//! Over which connection AFT asks the service about settings approval.
//!
//! The service answers these questions only to a caller whose user account it
//! can see. Services before core 0.25.47 don't see it on the connection that
//! AFT inherits at its start and refuse them there with `owner_required`. They
//! see it on a client connection over the local socket, so AFT then opens one
//! and keeps it as long as its own connection.

use super::*;
use subc_client_rs::{ConsumerOptions, SubcConsumer};

const OWNER_REQUIRED: &str = "owner_required";

/// Which connection serves the questions, for one connection to the service.
#[derive(Default)]
pub(in crate::subc) struct ApprovalLine {
    /// Where to connect as a client. Unset when AFT has no identity to show to
    /// the service there.
    connection_file: std::sync::OnceLock<PathBuf>,
    /// The service refused such a question on AFT's own connection.
    own_refused: AtomicBool,
    /// Held while the client connection opens, so that there is only one.
    opening: tokio::sync::Mutex<()>,
    client: parking_lot::Mutex<Client>,
}

#[derive(Default)]
enum Client {
    #[default]
    Unopened,
    Open(Arc<SubcConsumer>),
    /// AFT's own connection has ended. Nothing may be opened any more.
    Ended,
}

impl ApprovalLine {
    /// Allow a client connection through `connection_file`.
    pub(in crate::subc) fn allow_client(&self, connection_file: &Path) {
        let _ = self.connection_file.set(connection_file.to_path_buf());
    }

    pub(super) fn own_refused(&self) -> bool {
        self.own_refused.load(Ordering::Acquire)
    }

    /// Whether `code`, an answer on AFT's own connection, means that only a
    /// client connection is served. AFT remembers it.
    pub(super) fn refused_as_stranger(&self, code: &str) -> bool {
        if code != OWNER_REQUIRED {
            return false;
        }
        if !self.own_refused.swap(true, Ordering::AcqRel) {
            crate::slog_info!(
                "the service answers questions about settings approval only on a client connection; AFT opens one"
            );
        }
        true
    }

    /// The client connection, opened when there is none yet. The client library
    /// restores a lost one by itself.
    pub(super) async fn client(&self) -> Option<Arc<SubcConsumer>> {
        let path = self.connection_file.get()?;
        let _opening = self.opening.lock().await;
        match &*self.client.lock() {
            Client::Open(client) => return Some(client.clone()),
            Client::Ended => return None,
            Client::Unopened => {}
        }
        let opened = aft_base::registration::connect_local_consumer(
            "settings_approval",
            path,
            ConsumerOptions {
                // Whoever asks limits the time. A busy service that needs more
                // than the library's two seconds must not count as none.
                handshake_timeout: START_TIMEOUT,
                ..ConsumerOptions::default()
            },
        )
        .await;
        let client = match opened {
            Ok(client) => Arc::new(client),
            Err(error) => {
                log::debug!("no client connection for settings approval: {error}");
                return None;
            }
        };
        let mut slot = self.client.lock();
        if matches!(*slot, Client::Ended) {
            return None;
        }
        *slot = Client::Open(client.clone());
        Some(client)
    }

    /// Close the client connection for good.
    pub(super) fn end(&self) {
        *self.client.lock() = Client::Ended;
    }
}
