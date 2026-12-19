//! Catalog discovery is independent of route admission and live caller trust.

use std::collections::HashMap;
use subc_client_rs::{CatalogEntry, CatalogState};

pub fn is_present(entry: &CatalogEntry) -> bool {
    matches!(
        entry.state,
        None | Some(CatalogState::Running | CatalogState::Restarting | CatalogState::Starting)
    )
}

/// A raw declaration, independent of lifecycle state. `None` means the entry
/// omitted declarations; `Some(false)` means it declared other capabilities or none.
pub fn capability_claim(entry: &CatalogEntry, capability: &str) -> Option<bool> {
    entry
        .capabilities
        .as_ref()
        .map(|caps| caps.provides.iter().any(|claim| claim == capability))
}

pub fn advertises(entry: &CatalogEntry, capability: &str) -> bool {
    is_present(entry) && capability_claim(entry, capability) == Some(true)
}

/// Last running declarations observed on one daemon connection. Reset on
/// disconnect. The resulting entries are for discovery, not authentication.
#[derive(Default)]
pub struct CatalogPresence {
    running: HashMap<String, CatalogEntry>,
}

impl CatalogPresence {
    /// Project a complete catalog snapshot for discovery. A draining entry can
    /// repeat the last running entry's declarations without its verification metadata.
    pub fn update(&mut self, entries: &mut [CatalogEntry]) {
        let mut previous = std::mem::take(&mut self.running);
        for entry in entries {
            if entry.is_running() {
                self.running.insert(entry.module_id.clone(), entry.clone());
            } else if is_present(entry) {
                let last = previous.remove(&entry.module_id).filter(|last| {
                    // A transitional entry normally has neither identity field.
                    // A change in either field identifies a different registration.
                    (entry.incarnation.is_none() || entry.incarnation == last.incarnation)
                        && (entry.spawn.is_none() || entry.spawn == last.spawn)
                        && (entry.module_version.is_none()
                            || entry.module_version == last.module_version)
                });
                if let Some(last) = &last {
                    entry.capabilities.clone_from(&last.capabilities);
                }
                entry.nonce_verified = last.as_ref().is_some_and(|last| last.nonce_verified);
                entry.first_party = last.as_ref().and_then(|last| last.first_party);
                entry.origin = last.as_ref().and_then(|last| last.origin.clone());
                entry.incarnation = last.as_ref().and_then(|last| last.incarnation.clone());
                entry.spawn = last.as_ref().and_then(|last| last.spawn);
                entry.requested_declarations_digest = last
                    .as_ref()
                    .and_then(|last| last.requested_declarations_digest.clone());
                entry.approved_declarations_digest = last
                    .as_ref()
                    .and_then(|last| last.approved_declarations_digest.clone());
                entry.effective_declarations_digest = last
                    .as_ref()
                    .and_then(|last| last.effective_declarations_digest.clone());
                if let Some(last) = last {
                    self.running.insert(entry.module_id.clone(), last);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests;
