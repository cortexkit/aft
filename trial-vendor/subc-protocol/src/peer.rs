//! Daemon-observed facts about the process on the other end of a route's
//! opening connection, relayed to the target module on `route.bind`.
//!
//! These keys sit outside the exhaustive [`ModuleControlRequest::RouteBind`]
//! variant so that adding them changes no Rust construction site. A daemon
//! encodes a bind with [`encode_route_bind`], which appends them after the
//! variant's own keys; a module decodes the same body twice, once as
//! [`ModuleControlRequest`] and once as [`RouteBindPeer`].
//!
//! Each key is sent only to a target declaring its capability in
//! `capabilities.provides`, and a target declaring none receives exactly
//! the bytes it received before these keys existed.

use serde::{ser::Error as _, Deserialize, Deserializer, Serialize, Serializer};

use crate::session::ModuleControlRequest;

/// Declaring this in `capabilities.provides` asks the daemon for
/// [`RouteBindPeer::observed_peer`] on every `route.bind`.
pub const OBSERVED_PEER_CAPABILITY: &str = "observed-peer/v1";

/// Declaring this in `capabilities.provides` asks the daemon for
/// [`RouteBindPeer::operator_app`] on a `route.bind` whose route was opened by
/// a recognised operator app.
pub const OPERATOR_APP_CAPABILITY: &str = "operator-app/v1";

/// A target declares this to receive [`RouteBindPeer::peer_build`] on a
/// `route.bind` opened by an attested production phone session.
pub const PEER_BUILD_CAPABILITY: &str = "peer-build/v1";

/// A target declares this to receive [`RouteBindPeer::confined`] for direct openers.
pub const PEER_CONFINED_CAPABILITY: &str = "peer-confined/v1";

/// A target declares this to receive [`RouteBindPeer::caller`] on `route.bind`.
pub const CALLER_ATTESTATION_CAPABILITY: &str = "caller-attestation/v1";

/// Largest spawn or authority epoch exactly representable by all wire readers.
pub const MAX_ATTESTATION_INTEGER: u64 = (1_u64 << 53) - 1;

/// The purpose of the connection attested by the daemon. Only `Own` can grant
/// automatic first-party access; unknown purposes must never be treated as own.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CallerClaim {
    Own,
    Brokered,
    Relay,
    Legacy,
    #[serde(other)]
    Unknown,
}

/// Evidence-backed program origin. Unknown strings establish no recognized origin.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CallerOrigin {
    Release,
    Development,
    #[serde(other)]
    Other,
}

/// Daemon-attested caller authority, captured once for this bind. Providers must
/// require both `claim: own` and `first_party: true` before automatic grants.
/// `declaration` is the approved entry for the receiving provider, not a request.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct CallerAttestation {
    pub incarnation: String,
    #[serde(deserialize_with = "deserialize_attestation_integer")]
    pub spawn: u64,
    #[serde(deserialize_with = "deserialize_attestation_integer")]
    pub authority_epoch: u64,
    pub claim: CallerClaim,
    pub first_party: bool,
    pub origin: CallerOrigin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration: Option<serde_json::Map<String, serde_json::Value>>,
    pub approved_declarations_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declaration_digest: Option<String>,
    /// Present only on a bind to the vault, for a module on a stamped install.
    /// See [`SettingsCredentials`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_credentials: Option<SettingsCredentials>,
}

/// The vault references a module's approved settings name, attested on a
/// `route.bind` to the vault so it can serve exactly those keys to that module.
///
/// `refs` lists every `vault_ref` under an `x-ck-kind: credential_ref` value in
/// the module's approved effective settings, without duplicates and sorted
/// bytewise. `generation` is the configuration store's approved revision they
/// were read from; it only rises, and two attestations with the same generation
/// carry the same `refs`. The daemon leaves the member out on an install whose
/// settings are not approved (an unstamped install), so its absence means "no
/// approved settings", never "no keys"; an empty `refs` means "no keys".
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct SettingsCredentials {
    #[serde(deserialize_with = "deserialize_attestation_integer")]
    pub generation: u64,
    pub refs: Vec<String>,
}

impl SettingsCredentials {
    /// Sorts and deduplicates `refs`. Refuses a generation above 2^53-1, which
    /// JavaScript and Swift readers could not represent exactly.
    pub fn new<R: Into<String>>(
        generation: u64,
        refs: impl IntoIterator<Item = R>,
    ) -> Result<Self, CallerAttestationError> {
        if generation > MAX_ATTESTATION_INTEGER {
            return Err(CallerAttestationError {
                field: "generation",
            });
        }
        let mut refs: Vec<String> = refs.into_iter().map(Into::into).collect();
        refs.sort();
        refs.dedup();
        Ok(Self { generation, refs })
    }
}

/// A caller identity that cannot round-trip exactly through every wire reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallerAttestationError {
    field: &'static str,
}

impl CallerAttestationError {
    /// The unsafe identity field: `spawn`, `authority_epoch` or `generation`.
    pub fn field(&self) -> &'static str {
        self.field
    }
}

impl std::fmt::Display for CallerAttestationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "caller {} exceeds 2^53-1", self.field)
    }
}

impl std::error::Error for CallerAttestationError {}

impl CallerAttestation {
    /// Constructs an attestation without a provider declaration. Both integer
    /// identities must be representable exactly by JavaScript and Swift readers.
    ///
    /// External emitters can construct the non-exhaustive type and its enums:
    ///
    /// ```
    /// use subc_protocol::peer::{CallerAttestation, CallerClaim, CallerOrigin, RouteBindPeer};
    ///
    /// let caller = CallerAttestation::new(
    ///     "daemon", 1, 2, CallerClaim::Own, true, CallerOrigin::Release, "approved",
    /// )?.with_declaration(serde_json::Map::new(), "entry-digest");
    /// let peer = RouteBindPeer::new().with_caller(Some(caller));
    /// let bytes = serde_json::to_vec(&peer)?;
    /// let decoded: RouteBindPeer = serde_json::from_slice(&bytes)?;
    /// assert_eq!(decoded, peer);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    pub fn new(
        incarnation: impl Into<String>,
        spawn: u64,
        authority_epoch: u64,
        claim: CallerClaim,
        first_party: bool,
        origin: CallerOrigin,
        approved_declarations_digest: impl Into<String>,
    ) -> Result<Self, CallerAttestationError> {
        for (field, value) in [("spawn", spawn), ("authority_epoch", authority_epoch)] {
            if value > MAX_ATTESTATION_INTEGER {
                return Err(CallerAttestationError { field });
            }
        }
        Ok(Self {
            incarnation: incarnation.into(),
            spawn,
            authority_epoch,
            claim,
            first_party,
            origin,
            declaration: None,
            approved_declarations_digest: approved_declarations_digest.into(),
            declaration_digest: None,
            settings_credentials: None,
        })
    }

    /// Adds the provider's approved entry and its digest together. The constructor
    /// leaves both absent, so builders never fabricate one without the other.
    #[must_use]
    pub fn with_declaration(
        mut self,
        declaration: serde_json::Map<String, serde_json::Value>,
        digest: impl Into<String>,
    ) -> Self {
        self.declaration = Some(declaration);
        self.declaration_digest = Some(digest.into());
        self
    }

    /// Adds the vault references the module's approved settings name.
    #[must_use]
    pub fn with_settings_credentials(mut self, credentials: SettingsCredentials) -> Self {
        self.settings_credentials = Some(credentials);
        self
    }
}

fn deserialize_attestation_integer<'de, D: Deserializer<'de>>(decoder: D) -> Result<u64, D::Error> {
    let value = u64::deserialize(decoder)?;
    if value > MAX_ATTESTATION_INTEGER {
        return Err(serde::de::Error::custom(
            "attestation integer exceeds 2^53-1",
        ));
    }
    Ok(value)
}

fn deserialize_caller<'de, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<CallerAttestation>, D::Error> {
    let Some(value) = Option::<serde_json::Value>::deserialize(decoder)? else {
        return Ok(None);
    };
    // Check numeric bounds even on an incomplete object: rounding a future
    // spawn or epoch must never turn it into a different authority identity.
    for field in ["spawn", "authority_epoch"] {
        if let Some(integer) = value.get(field) {
            deserialize_attestation_integer(integer).map_err(serde::de::Error::custom)?;
        }
    }
    if value.is_object()
        && [
            "incarnation",
            "spawn",
            "authority_epoch",
            "claim",
            "first_party",
            "origin",
            "approved_declarations_digest",
        ]
        .iter()
        .any(|field| value.get(field).is_none())
    {
        return Ok(None);
    }
    serde_json::from_value(value)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

/// Whether the daemon could read the peer's identity from the kernel when it
/// accepted the connection.
///
/// A value from a newer daemon decodes as [`ObservedPeerStatus::Unknown`],
/// keeping its spelling. Readers must treat anything other than
/// [`ObservedPeerStatus::Observed`] as carrying no peer facts.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ObservedPeerStatus {
    /// The daemon read the peer's user (and possibly more) at accept time.
    Observed,
    /// The connection offers no kernel peer identity (TCP, or a platform
    /// without the primitive), or reading it failed.
    Unobserved,
    /// A status this crate does not know, kept with its spelling so it
    /// re-encodes unchanged.
    Unknown(String),
}

impl Serialize for ObservedPeerStatus {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Observed => "observed",
            Self::Unobserved => "unobserved",
            Self::Unknown(value) => value,
        })
    }
}

impl<'de> Deserialize<'de> for ObservedPeerStatus {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match String::deserialize(deserializer)?.as_str() {
            "observed" => Self::Observed,
            "unobserved" => Self::Unobserved,
            value => Self::Unknown(value.to_owned()),
        })
    }
}

/// What the daemon learned from the kernel about the process that opened the
/// route, read once when its connection was accepted.
///
/// This is an observation, not an authorization: the route's principal is
/// unchanged by it. `exe` is informational. `signing_id` is present only when
/// the platform validated the process's code signature.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObservedPeer {
    pub status: ObservedPeerStatus,
    /// The peer's effective user id (macOS and Linux).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uid: Option<u32>,
    /// The peer's user SID (Windows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<String>,
    /// The peer's executable path, omitted when it could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
    /// The peer's code-signing identifier, present only for validly signed
    /// code on a platform that checks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_id: Option<String>,
}

impl ObservedPeer {
    /// A connection with no kernel peer identity: `{"status":"unobserved"}`.
    pub fn unobserved() -> Self {
        Self {
            status: ObservedPeerStatus::Unobserved,
            uid: None,
            sid: None,
            exe: None,
            signing_id: None,
        }
    }

    /// An observed peer identified by its Unix user id.
    pub fn observed_uid(uid: u32) -> Self {
        Self {
            status: ObservedPeerStatus::Observed,
            uid: Some(uid),
            ..Self::unobserved()
        }
    }

    /// An observed peer identified by its Windows user SID.
    pub fn observed_sid(sid: impl Into<String>) -> Self {
        Self {
            status: ObservedPeerStatus::Observed,
            sid: Some(sid.into()),
            ..Self::unobserved()
        }
    }

    /// Set or clear the executable path.
    #[must_use]
    pub fn with_exe(mut self, exe: Option<String>) -> Self {
        self.exe = exe;
        self
    }

    /// Set or clear the code-signing identifier.
    #[must_use]
    pub fn with_signing_id(mut self, signing_id: Option<String>) -> Self {
        self.signing_id = signing_id;
        self
    }
}

/// The daemon's statement that the route was opened over a connection it
/// recognised, when the connection was made, as a verified operator app.
///
/// It reports a fact fixed at bind time and is never retracted on the route.
/// It is not authority: a module still asks the daemon with `operator.confirm`
/// before acting on the person's behalf, and the daemon decides.
#[non_exhaustive]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OperatorApp {
    /// The app's identifier in the daemon's compiled app table.
    pub app: String,
    /// The app's process id when its connection was made.
    pub pid: u32,
}

impl OperatorApp {
    pub fn new(app: impl Into<String>, pid: u32) -> Self {
        Self {
            app: app.into(),
            pid,
        }
    }
}

/// Whether the daemon found a sandbox on a direct opener's process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PeerConfinement {
    Yes,
    No,
    #[default]
    Unknown,
    /// A future status; only the exact word `no` means no sandbox was found.
    Other(String),
}

impl Serialize for PeerConfinement {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Unknown => "unknown",
            Self::Other(value) => value,
        })
    }
}

impl<'de> Deserialize<'de> for PeerConfinement {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        Ok(match value.as_str() {
            "yes" => Self::Yes,
            "no" => Self::No,
            "unknown" => Self::Unknown,
            _ => Self::Other(value),
        })
    }
}

/// The `route.bind` keys carried beside [`ModuleControlRequest::RouteBind`].
///
/// Keys are absent unless the target declared the matching capability, and an
/// absent key is omitted, never `null`. Decoding ignores every other key, so a
/// module reads this from the same body it decodes as the bind.
#[non_exhaustive]
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteBindPeer {
    /// Sent only to a target declaring [`OBSERVED_PEER_CAPABILITY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_peer: Option<ObservedPeer>,
    /// Sent only to a target declaring [`OPERATOR_APP_CAPABILITY`], and only
    /// when the daemon recognised the opening connection as an operator app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator_app: Option<OperatorApp>,
    /// Sent only to targets declaring [`CALLER_ATTESTATION_CAPABILITY`]. An absent
    /// or incomplete caller is treated as absent; unsafe integers are malformed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_caller"
    )]
    pub caller: Option<CallerAttestation>,
    /// Sent only to a target declaring [`PEER_BUILD_CAPABILITY`], only when
    /// the opener is `reserved:callosum` and its build claim was exactly
    /// `production`. The daemon sends only `production`, never another value
    /// or `null`; otherwise the key is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_build: Option<String>,
    /// Sent to targets declaring [`PEER_CONFINED_CAPABILITY`] on direct binds.
    /// `No` is not proof of who started the opener.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confined: Option<PeerConfinement>,
}

impl RouteBindPeer {
    /// No peer keys: the bind keeps its legacy bytes.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set or clear `observed_peer`.
    #[must_use]
    pub fn with_observed_peer(mut self, observed_peer: Option<ObservedPeer>) -> Self {
        self.observed_peer = observed_peer;
        self
    }

    /// Set or clear `operator_app`.
    #[must_use]
    pub fn with_operator_app(mut self, operator_app: Option<OperatorApp>) -> Self {
        self.operator_app = operator_app;
        self
    }

    /// Set or clear the caller for a target declaring `caller-attestation/v1`.
    #[must_use]
    pub fn with_caller(mut self, caller: Option<CallerAttestation>) -> Self {
        self.caller = caller;
        self
    }

    /// Set or clear `peer_build`.
    #[must_use]
    pub fn with_peer_build(mut self, peer_build: Option<String>) -> Self {
        self.peer_build = peer_build;
        self
    }

    /// Set or clear `confined`.
    #[must_use]
    pub fn with_confined(mut self, confined: Option<PeerConfinement>) -> Self {
        self.confined = confined;
        self
    }

    /// Whether no peer key is present.
    pub fn is_empty(&self) -> bool {
        self.observed_peer.is_none()
            && self.operator_app.is_none()
            && self.caller.is_none()
            && self.peer_build.is_none()
            && self.confined.is_none()
    }
}

/// Encodes a `route.bind` body with `peer`'s keys after the bind's own keys.
///
/// With an empty `peer` the bytes equal `serde_json::to_vec(bind)`. Fails for
/// any request other than [`ModuleControlRequest::RouteBind`], because only a
/// bind carries these keys.
pub fn encode_route_bind(
    bind: &ModuleControlRequest,
    peer: &RouteBindPeer,
) -> serde_json::Result<Vec<u8>> {
    if !matches!(bind, ModuleControlRequest::RouteBind { .. }) {
        return Err(serde_json::Error::custom(
            "peer keys can only be added to a route.bind request",
        ));
    }
    if peer.is_empty() {
        return serde_json::to_vec(bind);
    }

    #[derive(Serialize)]
    struct WithPeer<'a> {
        #[serde(flatten)]
        bind: &'a ModuleControlRequest,
        #[serde(flatten)]
        peer: &'a RouteBindPeer,
    }
    serde_json::to_vec(&WithPeer { bind, peer })
}
