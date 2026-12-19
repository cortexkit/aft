use serde::{Deserialize, Deserializer, Serialize};
use std::sync::{Arc, Weak};
use zeroize::Zeroizing;

use crate::provider_vault::{HeldKey, ProviderVault};

/// A provider credential reference, never its resolved value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum ApiKeyReference {
    Vault(VaultApiKey),
    Environment(String),
}

impl ApiKeyReference {
    pub(crate) fn parse(text: &str) -> Option<Self> {
        if env_reference_name(text).is_some() {
            Some(Self::Environment(text.to_owned()))
        } else {
            VaultApiKey::parse(text).map(Self::Vault)
        }
    }

    pub fn vault(&self) -> Option<&VaultApiKey> {
        match self {
            Self::Vault(key) => Some(key),
            Self::Environment(_) => None,
        }
    }

    pub fn environment_variable(&self) -> Option<&str> {
        match self {
            Self::Vault(_) => None,
            Self::Environment(reference) => env_reference_name(reference),
        }
    }

    pub(crate) fn attach(&mut self, provider: Option<&ProviderVault>) {
        if let Self::Vault(key) = self {
            key.attach(provider);
        }
    }
}

impl schemars::JsonSchema for ApiKeyReference {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "ApiKeyReference".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "string", "pattern": r"^\{(vault:[\x21-\x7A\x7C\x7E]+|env:[A-Za-z_][A-Za-z0-9_]*)\}$"})
    }
}

impl<'de> Deserialize<'de> for ApiKeyReference {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Zeroizing::new(
            String::deserialize(deserializer)
                .map_err(|_| serde::de::Error::custom(VaultApiKey::INVALID))?,
        );
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom(VaultApiKey::INVALID))
    }
}

pub(super) fn env_reference_name(text: &str) -> Option<&str> {
    let name = text.strip_prefix("{env:")?.strip_suffix('}')?;
    valid_env_name(name).then_some(name)
}

pub(crate) fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// A reference to a credential, never its value.
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct VaultApiKey {
    reference: String,
    #[serde(skip)]
    held: Option<Weak<HeldKey>>,
    #[serde(skip)]
    lease: Option<Arc<HeldKey>>,
}

impl Clone for VaultApiKey {
    fn clone(&self) -> Self {
        // Worker and cached copies can use a published key, but only the
        // published configuration owns its refresh lease.
        Self {
            reference: self.reference.clone(),
            held: self.held.clone(),
            lease: None,
        }
    }
}

impl PartialEq for VaultApiKey {
    fn eq(&self, other: &Self) -> bool {
        self.reference == other.reference
    }
}

impl Eq for VaultApiKey {}

impl schemars::JsonSchema for VaultApiKey {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "VaultApiKey".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({"type": "string", "pattern": r"^\{vault:[\x21-\x7A\x7C\x7E]+\}$"})
    }
}

impl VaultApiKey {
    pub(crate) const INVALID: &str =
        "use a {vault:<credential id>} reference, not a literal API key";

    pub fn credential_id(&self) -> &str {
        // Deserialization only constructs the type after checking the wrapper.
        &self.reference[7..self.reference.len() - 1]
    }

    pub(crate) fn attach(&mut self, vault: Option<&ProviderVault>) {
        self.lease = vault.map(|vault| vault.hold(self.credential_id()));
        self.held = self.lease.as_ref().map(Arc::downgrade);
    }

    pub fn held(&self) -> Result<Weak<HeldKey>, &'static str> {
        self.held
            .clone()
            .ok_or("a {vault:<credential id>} reference needs the CortexKit stack")
    }

    pub(crate) fn parse(text: &str) -> Option<Self> {
        let id = text.strip_prefix("{vault:")?.strip_suffix('}')?;
        if id.is_empty()
            || !id
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'{' | b'}'))
        {
            return None;
        }
        Some(Self {
            reference: text.to_owned(),
            held: None,
            lease: None,
        })
    }
}

impl<'de> Deserialize<'de> for VaultApiKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = Zeroizing::new(
            String::deserialize(deserializer)
                .map_err(|_| serde::de::Error::custom(Self::INVALID))?,
        );
        Self::parse(&text).ok_or_else(|| serde::de::Error::custom(Self::INVALID))
    }
}
