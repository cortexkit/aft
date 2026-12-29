//! Fleet setting records carried from the fleet's key registry to the daemon.
//!
//! The module that holds the fleet's device key registry sends
//! `config.fleet_deliver` with every fleet setting record it holds. The daemon
//! verifies each record itself against the devices listed in the request and
//! answers one result per record. These are wire bodies only; sending one
//! grants nothing, and the daemon admits the operation from one reserved
//! module only.

use serde::{Deserialize, Serialize};

/// Module-to-daemon operation that delivers fleet setting records.
pub const FLEET_DELIVER_OP: &str = "config.fleet_deliver";

/// The daemon reads a setting record whose signature covers a list of digests, so a
/// person can confirm several settings with one signature. `HELLO_ACK` and
/// `server.describe` list it; a daemon without it refuses such a record.
pub const FLEET_SETTING_LIST_CAPABILITY: &str = "fleet-setting-list/v1";

/// The most records one `config.fleet_deliver` call may carry.
pub const FLEET_DELIVER_MAX_RECORDS: usize = 64;

/// The key algorithm of a registered device key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FleetDeviceKeyForm {
    /// An uncompressed SEC1 P-256 public key (65 bytes).
    P256,
    /// A DER SubjectPublicKeyInfo RSA-2048 public key.
    Rsa,
}

/// One registered device key, including keys that were removed later.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetDeliverDevice {
    /// Lowercase SHA-256 hex of the exact public key bytes.
    pub fingerprint: String,
    pub form: FleetDeviceKeyForm,
    /// The public key bytes, unpadded base64url.
    pub key_b64url: String,
    /// When the key was last registered, in milliseconds since the Unix epoch.
    pub registered_at_ms: u64,
    /// When the key was last removed, kept after a later registration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_after_ms: Option<u64>,
}

/// A signed setting container and its detached value, both unpadded base64url.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetDeliverRecord {
    pub container_b64url: String,
    pub payload_b64url: String,
}

/// Body of `config.fleet_deliver`: the fleet, its device keys and at most
/// [`FLEET_DELIVER_MAX_RECORDS`] setting records. The registry sends them in
/// record-id order by convention; the daemon neither depends on nor checks it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FleetDeliverRequest {
    pub fleet_id: String,
    pub devices: Vec<FleetDeliverDevice>,
    pub records: Vec<FleetDeliverRecord>,
}

/// What this computer did with one setting record. These are the result
/// states the fleet record format defines for the computer that checks and
/// applies setting records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum FleetRecordState {
    Applied,
    /// Applied, but this computer's own settings set a value inside the subject.
    AppliedOverridden,
    /// Not resolvable yet; `reason` is `signer_unknown` or `guard_unavailable`.
    Waiting,
    Refused,
    Superseded,
    /// A state from a newer service. Without this arm one new word would make the
    /// whole reply unreadable, and every answer in it would be asked for again.
    /// A reader treats that one record as unanswered. The service never sends it.
    #[serde(other)]
    Unknown,
}

/// The answer for one delivered record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FleetDeliverResult {
    pub record_id: String,
    pub state: FleetRecordState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl FleetDeliverResult {
    pub fn new(
        record_id: impl Into<String>,
        state: FleetRecordState,
        reason: Option<String>,
    ) -> Self {
        Self {
            record_id: record_id.into(),
            state,
            reason,
        }
    }
}

/// The daemon's reply to `config.fleet_deliver`. A record missing from
/// `results` was not answered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FleetDeliverResponse {
    op: FleetDeliverOp,
    pub results: Vec<FleetDeliverResult>,
}

impl FleetDeliverResponse {
    pub fn new(results: Vec<FleetDeliverResult>) -> Self {
        Self {
            op: FleetDeliverOp::Deliver,
            results,
        }
    }
}

// A required, single-valued field both emits the op and refuses a reply for
// another operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum FleetDeliverOp {
    #[serde(rename = "config.fleet_deliver")]
    Deliver,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fleet_deliver_bodies_round_trip_exact_bytes() {
        let request = r#"{"op":"config.fleet_deliver","fleet_id":"f","devices":[{"fingerprint":"aa","form":"p256","key_b64url":"BA","registered_at_ms":1,"removed_after_ms":2}],"records":[{"container_b64url":"e30","payload_b64url":"e30"}]}"#;
        let decoded: crate::session::ModuleControlRequestFromModule =
            serde_json::from_str(request).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), request);

        let reply = r#"{"op":"config.fleet_deliver","results":[{"record_id":"r","state":"waiting","reason":"signer_unknown"},{"record_id":"s","state":"applied_overridden"}]}"#;
        let decoded: FleetDeliverResponse = serde_json::from_str(reply).unwrap();
        assert_eq!(serde_json::to_string(&decoded).unwrap(), reply);
        assert!(serde_json::from_str::<FleetDeliverResponse>(
            r#"{"op":"config.get","results":[]}"#
        )
        .is_err());
    }

    #[test]
    fn one_unknown_state_leaves_the_other_answers_readable() {
        let reply = r#"{"op":"config.fleet_deliver","results":[{"record_id":"r","state":"from_a_later_version"},{"record_id":"s","state":"applied"}]}"#;
        let decoded: FleetDeliverResponse = serde_json::from_str(reply).unwrap();
        assert_eq!(decoded.results[0].state, FleetRecordState::Unknown);
        assert_eq!(decoded.results[1].state, FleetRecordState::Applied);
    }

    #[test]
    fn fleet_deliver_request_refuses_unknown_members() {
        let extra = r#"{"op":"config.fleet_deliver","fleet_id":"f","devices":[],"records":[],"computer_keys":[]}"#;
        assert!(
            serde_json::from_str::<crate::session::ModuleControlRequestFromModule>(extra).is_err()
        );
    }
}
