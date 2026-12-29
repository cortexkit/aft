//! The keys that may approve on this computer, and the proof beside a yes.
//!
//! The service keeps the list of these keys in its own sealed record. Connected Devices
//! tells it about keys with the operations here, and puts an [`ApprovalProof`] beside each
//! yes of a person's device, so that the service can check the signature itself.
//!
//! The service lists [`TAKE_OVER_OP`] among the operations of its hello answer. Send these
//! operations, and `proof` and the members of `operator.confirm` for them, only to a
//! service that does: an older one refuses a review's answer that carries one.
//! Connected Devices lists [`KEYS_V1`] in its hello's `control_ops` once every yes has a
//! proof.

use serde::{Deserialize, Serialize};

/// In the hello `control_ops` of Connected Devices: each yes of a device carries a proof.
pub const KEYS_V1: &str = "approver.keys/v1";
pub const TAKE_OVER_OP: &str = "approver.take_over";
pub const OFFER_OP: &str = "approver.offer";
pub const END_OP: &str = "approver.end";
pub const READ_OP: &str = "approver.read";
pub const ANNOUNCED_OP: &str = "approver.announced";
pub const CHANGED_OP: &str = "approver.changed";
/// In the manifest's `capabilities.provides`: receive [`ChangedPush`] notifications.
pub const CHANGED_V1: &str = "approver.changed/v1";

/// The connection isn't the Connected Devices that the service started.
pub const SENDER_NOT_ALLOWED: &str = "approver_sender_not_allowed";
/// The key's bytes don't fit `alg`, a member is missing for `kind`, or a value has another form.
pub const KEY_INVALID: &str = "approver_key_invalid";
/// The list belongs to another static key of this computer. Nothing changed.
pub const COMPUTER_CHANGED: &str = "approver_computer_changed";
/// The sealed record can't be read or written now. Send it again at the next registration.
pub const STORE_UNAVAILABLE: &str = "approver_store_unavailable";
/// An offer, end or read before a successful [`TakeOverRequest`] on this registration.
pub const TAKE_OVER_FIRST: &str = "approver_take_over_first";
/// The list holds as many keys as it can. End one first.
pub const LIST_FULL: &str = "approver_list_full";

/// How many keys one list holds, waiting ones included.
pub const KEYS_MAX: usize = 64;
/// The longest device name, in bytes of UTF-8.
pub const NAME_MAX_BYTES: usize = 128;
/// The longest `pairing_id`, in bytes of UTF-8.
pub const PAIRING_ID_MAX_BYTES: usize = 128;

macro_rules! op {
    ($type:ident, $name:literal) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        enum $type {
            #[serde(rename = $name)]
            Op,
        }
    };
}
op!(TakeOverOp, "approver.take_over");
op!(OfferOp, "approver.offer");
op!(EndOp, "approver.end");
op!(ReadOp, "approver.read");
op!(AnnouncedOp, "approver.announced");
op!(ChangedOp, "approver.changed");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ApproverKind {
    Phone,
    PairedDesktop,
    /// Alfonso on this computer.
    Local,
    Vault,
}

impl ApproverKind {
    /// Keys of these kinds belong to a pairing.
    pub fn is_paired_device(self) -> bool {
        matches!(self, Self::Phone | Self::PairedDesktop)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ApproverAlg {
    /// 65 bytes: an uncompressed SEC1 point.
    #[serde(rename = "p256")]
    P256,
    /// 294 bytes: SPKI in DER, `rsaEncryption` with NULL, exponent 65537.
    #[serde(rename = "rsa2048")]
    Rsa2048,
}

/// One approval key. The second key of a phone, for a tap, never goes here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ApproverKey {
    pub kind: ApproverKind,
    pub alg: ApproverAlg,
    /// The registered bytes, base64url without padding.
    pub public_key: String,
    /// The device's static public key, 64 lowercase hex digits. Always there for a paired
    /// device, never for the other kinds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    /// Together with `device_key`. An approval counts only for exactly this pairing. The
    /// text is Connected Devices' own: 1 to 128 bytes without control characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_id: Option<String>,
    /// For the text that a person reads. Decides nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ApproverKey {
    pub fn paired(
        kind: ApproverKind,
        alg: ApproverAlg,
        public_key: String,
        device_key: String,
        pairing_id: String,
        name: Option<String>,
    ) -> Self {
        Self {
            kind,
            alg,
            public_key,
            device_key: Some(device_key),
            pairing_id: Some(pairing_id),
            name,
        }
    }

    /// The key of Alfonso on this computer, or of the vault.
    pub fn own(kind: ApproverKind, alg: ApproverAlg, public_key: String) -> Self {
        Self {
            kind,
            alg,
            public_key,
            device_key: None,
            pairing_id: None,
            name: None,
        }
    }
}

/// Every key that Connected Devices has. The first message of these on every registration.
///
/// The service takes the keys over exactly once in the life of its record. Later it only
/// answers with its own list, whatever stands here. An empty list counts, so send nothing
/// if the keys can't be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TakeOverRequest {
    op: TakeOverOp,
    /// This computer's static public key, 64 lowercase hex digits.
    pub computer: String,
    pub devices: Vec<ApproverKey>,
}

impl TakeOverRequest {
    pub fn new(computer: String, devices: Vec<ApproverKey>) -> Self {
        Self {
            op: TakeOverOp::Op,
            computer,
            devices,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum TakeOverResult {
    Taken,
    AlreadyTaken,
}

/// One key of the service's list, by its fingerprint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ListedKey {
    /// SHA-256 of the registered bytes, 64 lowercase hex digits.
    pub key: String,
    pub kind: ApproverKind,
    pub state: ListedState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_id: Option<String>,
}

impl ListedKey {
    pub fn new(key: String, kind: ApproverKind, state: ListedState) -> Self {
        Self {
            key,
            kind,
            state,
            device_key: None,
            pairing_id: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ListedState {
    /// Its yes counts.
    Taken,
    /// It can't approve until a person has said yes to the key. The service asks.
    Waits,
}

/// A notice that a person still has to see. It stands in every [`TakeOverReply`] until
/// [`AnnouncedRequest`] names its `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TakenOverNotice {
    pub id: String,
    /// The names of the devices that were taken over, in the order of the request.
    pub names: Vec<String>,
}

impl TakenOverNotice {
    pub fn new(id: String, names: Vec<String>) -> Self {
        Self { id, names }
    }
}

/// The service's list as it is now. Send an [`EndRequest`] for each key in it that no longer
/// exists at Connected Devices, because its end may have got lost. A key that is missing here
/// is offered when its device registers it again, never from a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct TakeOverReply {
    op: TakeOverOp,
    pub result: TakeOverResult,
    pub keys: Vec<ListedKey>,
    /// Static keys of devices whose first approval key the service still awaits. Send an end
    /// for each one that isn't paired any more.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_devices: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<TakenOverNotice>,
}

impl TakeOverReply {
    pub fn new(
        result: TakeOverResult,
        keys: Vec<ListedKey>,
        open_devices: Vec<String>,
        notice: Option<TakenOverNotice>,
    ) -> Self {
        Self {
            op: TakeOverOp::Op,
            result,
            keys,
            open_devices,
            notice,
        }
    }
}

/// A key that its device registers at this moment: a paired device over its own link, a
/// desktop whose computer vouches for it now, Alfonso on this computer, or the vault.
/// Never a key that was only read from a file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OfferRequest {
    op: OfferOp,
    pub device: ApproverKey,
}

impl OfferRequest {
    pub fn new(device: ApproverKey) -> Self {
        Self {
            op: OfferOp::Op,
            device,
        }
    }
}

/// Offering a key again that is in the list changes nothing and answers with its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct OfferReply {
    op: OfferOp,
    pub result: ListedState,
}

impl OfferReply {
    pub fn new(result: ListedState) -> Self {
        Self {
            op: OfferOp::Op,
            result,
        }
    }
}

/// Takes keys away. It needs no question, because it only takes authority away.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EndRequest {
    op: EndOp,
    pub what: EndWhat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum EndWhat {
    /// A device that isn't paired any more: all its keys, and the open place for its first one.
    DeviceKey(String),
    /// One key, by its fingerprint.
    Key(String),
}

impl EndRequest {
    pub fn new(what: EndWhat) -> Self {
        Self {
            op: EndOp::Op,
            what,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EndReply {
    op: EndOp,
    pub removed: u32,
}

impl EndReply {
    pub fn new(removed: u32) -> Self {
        Self {
            op: EndOp::Op,
            removed,
        }
    }
}

/// Read the approval list without changing it after take-over on this registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReadRequest {
    op: ReadOp,
}

impl ReadRequest {
    pub fn new() -> Self {
        Self { op: ReadOp::Op }
    }
}

impl Default for ReadRequest {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ReadReply {
    op: ReadOp,
    /// Opaque text for equality comparison only. It can be equal after a restart.
    pub revision: String,
    pub keys: Vec<ListedKey>,
    pub open_devices: Vec<String>,
}

impl ReadReply {
    pub fn new(revision: String, keys: Vec<ListedKey>, open_devices: Vec<String>) -> Self {
        Self {
            op: ReadOp::Op,
            revision,
            keys,
            open_devices,
        }
    }
}

/// Best-effort notification that the approval list changed outside an approver request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ChangedPush {
    op: ChangedOp,
    /// The revision of the changed list. Read again to get the current list.
    pub revision: String,
}

impl ChangedPush {
    pub fn new(revision: String) -> Self {
        Self {
            op: ChangedOp::Op,
            revision,
        }
    }
}

/// The notice was shown. Its answer is the same request again; an unknown `id` is none.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct AnnouncedRequest {
    op: AnnouncedOp,
    pub id: String,
}

impl AnnouncedRequest {
    pub fn new(id: String) -> Self {
        Self {
            op: AnnouncedOp::Op,
            id,
        }
    }
}

/// In `operator.confirm`: the pairing that the person confirms. The yes opens a place for
/// this device's first approval key for 24 hours.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ApproverPairing {
    /// The device's static public key, 64 lowercase hex digits.
    pub device_key: String,
    /// Which kinds of devices this one may add later. Part of what the person confirms.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub may_add: Vec<String>,
}

impl ApproverPairing {
    pub fn new(device_key: String, may_add: Vec<String>) -> Self {
        Self {
            device_key,
            may_add,
        }
    }
}

/// What a device signed for its yes. Every member is base64url without padding, except `key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ApprovalProof {
    /// The exact bytes of the statement.
    pub statement: String,
    pub signature: String,
    /// SHA-256 of the registered key's bytes, 64 lowercase hex digits.
    pub key: String,
}

impl ApprovalProof {
    pub fn new(statement: String, signature: String, key: String) -> Self {
        Self {
            statement,
            signature,
            key,
        }
    }
}
