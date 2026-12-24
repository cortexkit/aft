//! Which tunnels to other ports than 443 the proxy opens and reads.
//!
//! Databases, mail and other services use such ports too, so the proxy looks
//! into a tunnel only if the vault says that a key of this command may go to
//! that host and port. It passes every other tunnel on unread. That is also
//! right when the vault can't answer: a tunnel carries a key's name, never the
//! key.

use std::time::Duration;

use secret_rules::target::ConnectAuthority;
use tokio::time::Instant;

use super::State;
use crate::secret::port_targets::UNKNOWN_METHOD;
use crate::secret::{PortTargets, VaultFault};

/// How long one answer counts. A client can open many connections at once, and
/// a person can add a port to a key while the command still runs.
pub(super) const KEEP: Duration = Duration::from_secs(30);

/// The vault's last answer and when it came. The lock is held during the ask,
/// so tunnels that open meanwhile wait for that answer and don't ask again.
#[derive(Default)]
pub(super) struct KnownPorts(pub(super) tokio::sync::Mutex<Option<(Instant, PortTargets)>>);

impl State {
    /// The port as the vault gets it. A test server can stand for port 443.
    pub(super) fn vault_port(&self, port: u16) -> u16 {
        if self.is_https_port(port) {
            secret_rules::scope::DEFAULT_PORT
        } else {
            port
        }
    }

    /// Whether the proxy opens this tunnel. Git's proxy knows no key names and
    /// never opens another port.
    pub(super) async fn opens(&self, authority: &ConnectAuthority) -> bool {
        if self.is_https_port(authority.port) {
            return true;
        }
        if self.local.is_some() {
            return false;
        }
        let mut known = self.ports.0.lock().await;
        if let Some((at, targets)) = &*known {
            if at.elapsed() < KEEP {
                return targets.contains(&authority.host, authority.port);
            }
        }
        let targets = self
            .approvals
            .port_targets(&self.config.scanned_labels)
            .await
            .unwrap_or_else(|fault| {
                self.log_ports_unknown(&fault);
                PortTargets::default()
            });
        let opens = targets.contains(&authority.host, authority.port);
        *known = Some((Instant::now(), targets));
        opens
    }

    fn log_ports_unknown(&self, fault: &VaultFault) {
        let reason = match fault {
            VaultFault::Refused { code, .. } if code == UNKNOWN_METHOD => "vault_too_old",
            VaultFault::NoRoute | VaultFault::Transport => "vault_unreachable",
            VaultFault::Refused { .. } | VaultFault::UnreadableReply | VaultFault::NoCardSaved => {
                "vault_refused"
            }
        };
        let line = format!(
            "secret proxy reads port 443 only reason={reason} code={}",
            self.safe_text(fault.code())
        );
        #[cfg(any(test, feature = "test-support"))]
        self.test_refusals.lock().push(line.clone());
        if reason == "vault_too_old" {
            aft_base::slog_info!("{line}");
        } else {
            aft_base::slog_warn!("{line}");
        }
    }
}
