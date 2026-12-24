//! Which services on other ports than 443 some saved keys belong to.
//!
//! The vault answers `secret.targets` with hosts and ports only, never with a
//! key. AFT needs the answer before it opens a connection: `secret.use` says
//! where a key may go only once a request has been read.

use std::net::IpAddr;
use std::time::Duration;

use secret_rules::scope::{SecretScope as RuleScope, UseTarget};
use serde_json::{json, Value};
use subc_protocol::scope::ScopeStamp;

use super::vault_card::VaultFault;
use super::wire::vault_code;

/// Says in AFT's manifest that AFT fills a key in for the port or the address
/// that its rule names. The vault may wait for this name before it accepts such
/// keys, so while the manifest lists it, AFT's proxy must keep filling them in.
pub const CAPABILITY: &str = "secret-rule-port/v1";

/// The method's name on the wire.
pub(super) const METHOD: &str = "secret.targets";
/// The vault refuses a request with more names.
pub(super) const NAMES: usize = 64;
/// The code of a vault that doesn't have this method yet.
pub const UNKNOWN_METHOD: &str = "unknown_method";

/// How long AFT waits for the whole answer. Every connection of a command to
/// another port waits for it, also those that have nothing to do with a key.
pub(super) const TIMEOUT: Duration = Duration::from_secs(3);

/// The hosts and ports that the vault named. The default names none.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PortTargets(Vec<RuleScope>);

impl PortTargets {
    /// Read the vault's list. An entry that isn't a host and a port that a rule
    /// may name is left out, so its connections stay unread.
    pub fn from_entries(entries: &[Value]) -> Self {
        Self(entries.iter().filter_map(rule).collect())
    }

    /// Whether a key may go to this host and port. `host` is spelled as in a URL.
    pub fn contains(&self, host: &str, port: u16) -> bool {
        let host = vault_host(host);
        self.0.iter().any(|rule| {
            rule.matches(UseTarget::ApiKey {
                scheme: "https",
                host: &host,
                port,
                path: "/",
            })
        })
    }

    pub(super) fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }
}

/// One entry as a rule without a path, so that the rules library compares it
/// just as it compares the key's own rule.
fn rule(entry: &Value) -> Option<RuleScope> {
    let entry = entry.as_object().filter(|entry| entry.len() == 2)?;
    let (host, port) = (entry.get("host")?, entry.get("port")?);
    let rule = json!({"host": host, "port": port, "path_prefix": ""});
    // The library takes a wildcard only in the form with a list of rules.
    let fields = if host.as_str()?.starts_with("*.") {
        json!({"rules": [rule]})
    } else {
        rule
    };
    RuleScope::decode_stored("agent_api_key", &fields).ok()
}

pub(super) fn params(names: &[String], stamp: &ScopeStamp) -> Value {
    json!({"names": names, "stamp": stamp})
}

pub(super) fn parse(body: &[u8]) -> Result<PortTargets, VaultFault> {
    let body: Value = serde_json::from_slice(body).map_err(|_| VaultFault::UnreadableReply)?;
    if let Some(entries) = body["result"]["targets"].as_array() {
        return Ok(PortTargets::from_entries(entries));
    }
    let error = if body["code"].is_string() {
        &body
    } else {
        &body["result"]["error"]
    };
    let code = error["code"].as_str().ok_or(VaultFault::UnreadableReply)?;
    Err(VaultFault::Refused {
        code: vault_code(code).to_owned(),
        transient: error["class"] == "transient",
        reason: None,
    })
}

/// How the vault spells a URL's host: an IP address in its one short form, and
/// IPv6 without the brackets.
pub(crate) fn vault_host(host: &str) -> String {
    let bare = crate::secret_proxy::network_host(host);
    bare.parse::<IpAddr>()
        .map_or_else(|_| bare.to_owned(), |address| address.to_string())
}

/// The other way round: how a URL spells the vault's host.
pub(crate) fn url_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    }
}

#[cfg(test)]
#[path = "port_targets_tests.rs"]
mod tests;
