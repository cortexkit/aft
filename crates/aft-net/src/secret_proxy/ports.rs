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

/// How long a failed answer counts. Until the next ask, the proxy passes every
/// tunnel to another port on without reading it, also to the key's own server,
/// which then gets the key's name instead of the key. So this has to be short.
pub(super) const KEEP_FAILED: Duration = Duration::from_secs(2);

/// The vault's last answer. The lock is held during the ask, so tunnels that
/// open meanwhile wait for that answer and don't ask again.
#[derive(Default)]
pub(super) struct KnownPorts(pub(super) tokio::sync::Mutex<Known>);

#[derive(Default)]
pub(super) struct Known {
    targets: PortTargets,
    /// When to ask again.
    pub(super) until: Option<Instant>,
    /// When the next failure may be logged, so that a vault that stays away
    /// doesn't fill the log.
    quiet_until: Option<Instant>,
}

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
        if known.until.is_none_or(|until| Instant::now() >= until) {
            let answer = self
                .approvals
                .port_targets(&self.config.scanned_labels)
                .await;
            let now = Instant::now();
            let keep = match &answer {
                Err(fault) if !vault_too_old(fault) => KEEP_FAILED,
                _ => KEEP,
            };
            if let Err(fault) = &answer {
                if known.quiet_until.is_none_or(|until| now >= until) {
                    self.log_ports_unknown(fault);
                    known.quiet_until = Some(now + KEEP);
                }
            }
            known.targets = answer.unwrap_or_default();
            known.until = Some(now + keep);
        }
        known.targets.contains(&authority.host, authority.port)
    }

    fn log_ports_unknown(&self, fault: &VaultFault) {
        let reason = match fault {
            fault if vault_too_old(fault) => "vault_too_old",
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

/// Such a vault gives the same answer until it is updated.
fn vault_too_old(fault: &VaultFault) -> bool {
    matches!(fault, VaultFault::Refused { code, .. } if code == UNKNOWN_METHOD)
}
