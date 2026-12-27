//! Which cards ask for "Verify it's you", and who decides that.
//!
//! This module files the everyday cards: outside files and folders, shell
//! commands, folder requests from another computer and sandbox escapes. While
//! Cingulate lists `card-check-setting/v1`, AFT marks them `everyday: true`
//! and Cingulate adds the check if the person chose it there. AFT never asks
//! for it. Saved secrets, ssh, Git keys and sudo file cards of another kind,
//! which never use this module.
//!
//! Earlier versions asked for the check themselves, with `require_presence`.
//! A card of theirs that is still open keeps that rule until it ends.
//!
//! [`Claim`] also reads whether Cingulate can report a late answer to a card
//! about a saved key.
use super::{sandbox_escape, ConsentCall, ConsentError, ConsentTransport};
use parking_lot::Mutex;
use serde_json::Value;
use std::{future::Future, pin::Pin};
use subc_client_rs::CatalogEntry;

pub(super) const CAPABILITY: &str = "card-presence/v1";
/// Cingulate itself decides which everyday cards need a check.
pub(super) static SETTING: Claim = Claim::new("card-check-setting/v1");
/// Cingulate writes the answer to a saved key's card into the chat once AFT
/// says that no command waits for it.
pub(super) static LATE_ANSWERS: Claim = Claim::new("consent-detach-secret-use/v1");
/// Internal refusal of [`file`]; it never reaches an agent or Cingulate.
pub(super) const EVERYDAY_NOT_TAKEN: &str = "everyday_not_taken";
pub const FILING_REFUSAL: &str =
    "This action needs you to verify it's you, but the approval service couldn't ask for it.";
pub const ANSWER_REFUSAL: &str =
    "Not approved. Verifying it's you didn't complete. Retry the request to ask for approval again.";
pub(super) const ANSWER_CODE: &str = "access_declined";

pub type CapabilityFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

pub fn required(request: &Value) -> bool {
    request.get("require_presence").and_then(Value::as_bool) == Some(true)
}

/// Whether an answer meets the rule its card was filed with. Cingulate alone
/// decides for a card without `require_presence`.
pub(super) fn accepts(request: &Value, record: &Value) -> bool {
    !required(request) || record.get("presence").and_then(Value::as_str) == Some("verified")
}

pub(in crate::subc) fn is_everyday(request: &Value) -> bool {
    request.get("everyday").is_some()
}

/// Set or clear the mark. Cingulate refuses it unless it lists the capability.
pub(in crate::subc) fn mark_everyday(request: &mut Value, listed: bool) {
    if listed {
        request["everyday"] = Value::Bool(true);
    } else if let Some(fields) = request.as_object_mut() {
        fields.remove("everyday");
    }
}

/// What the catalog says about one optional capability of Cingulate.
pub(super) struct Claim(Mutex<ClaimWatch>);

struct ClaimWatch {
    capability: &'static str,
    listed: bool,
    /// Whether the catalog watch is running and has reported `listed`.
    current: bool,
}

impl ClaimWatch {
    const fn new(capability: &'static str) -> Self {
        Self {
            capability,
            listed: false,
            current: false,
        }
    }

    /// `None` when the entry has no declarations, as during a restart.
    fn claim(&self, modules: &[CatalogEntry]) -> Option<bool> {
        modules
            .iter()
            .find(|entry| entry.module_id == super::CINGULATE_MODULE_ID)
            .map_or(Some(false), |entry| {
                aft_base::protocol::catalog_presence::capability_claim(entry, self.capability)
            })
    }

    fn observe(&mut self, modules: Option<&[CatalogEntry]>) {
        let Some(modules) = modules else {
            self.current = false;
            return;
        };
        if let Some(listed) = self.claim(modules) {
            self.listed = listed;
            self.current = true;
        }
    }

    fn watched(&self) -> Option<bool> {
        self.current.then_some(self.listed)
    }

    fn unwatched(&self, modules: Option<&[CatalogEntry]>) -> bool {
        modules
            .and_then(|modules| self.claim(modules))
            .unwrap_or(self.listed)
    }
}

impl Claim {
    const fn new(capability: &'static str) -> Self {
        Self(Mutex::new(ClaimWatch::new(capability)))
    }

    /// The watch's answer, or `None` while no watch is running.
    pub(super) fn watched(&self) -> Option<bool> {
        self.0.lock().watched()
    }

    /// The answer from one catalog read. A failed read, or an entry without
    /// declarations, keeps the last known answer.
    pub(super) fn unwatched(&self, modules: Option<&[CatalogEntry]>) -> bool {
        self.0.lock().unwatched(modules)
    }
}

pub(in crate::subc) fn observe_catalog(modules: Option<&[CatalogEntry]>) {
    for claim in [&SETTING, &LATE_ANSWERS] {
        claim.0.lock().observe(modules);
    }
}

pub(super) fn filing_refusal() -> ConsentError {
    ConsentError::Refused {
        code: "access_unavailable".into(),
        message: FILING_REFUSAL.into(),
    }
}

/// A retry without wording must keep the original presence requirements.
pub(in crate::subc) async fn file(
    transport: &dyn ConsentTransport,
    mut call: ConsentCall,
) -> Result<String, ConsentError> {
    if is_everyday(&call.params) && !transport.owns_card_check_setting(call.timeout).await {
        return Err(ConsentError::Refused {
            code: EVERYDAY_NOT_TAKEN.into(),
            message: EVERYDAY_NOT_TAKEN.into(),
        });
    }
    let check = required(&call.params);
    if check && !transport.supports_card_presence(call.timeout).await {
        return Err(filing_refusal());
    }
    super::card_words::describe_permission(&mut call.params);
    let request = call.params.clone();
    super::card_words::file(transport, call, |call| transport.call(call))
        .await
        .and_then(|reply| sandbox_escape::decode_elicitation_id(&request, &reply))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(id: &str, provides: Option<&[&str]>) -> CatalogEntry {
        let mut entry = json!({"module_id": id, "roles": [], "control_ops": []});
        if let Some(provides) = provides {
            entry["capabilities"] =
                json!({"provides": provides, "requires": [], "must_never_reach": []});
        }
        serde_json::from_value(entry).unwrap()
    }

    #[test]
    fn an_optional_capability_follows_cingulates_catalog_entry() {
        for capability in ["card-check-setting/v1", "consent-detach-secret-use/v1"] {
            follows_cingulates_catalog_entry(capability);
        }
    }

    fn follows_cingulates_catalog_entry(capability: &'static str) {
        let listed = [entry("cingulate", Some(&[CAPABILITY, capability]))];
        let gone = [entry("cingulate", Some(&[CAPABILITY]))];
        let restarting = [entry("cingulate", None)];
        let other = [entry("other", Some(&[capability]))];

        let mut watch = ClaimWatch::new(capability);
        assert_eq!(watch.watched(), None, "nothing has been reported yet");
        assert!(watch.unwatched(Some(&listed)));
        assert!(!watch.unwatched(None));
        assert!(!watch.unwatched(Some(&other)));

        watch.observe(Some(&listed));
        assert_eq!(watch.watched(), Some(true));
        watch.observe(Some(&restarting));
        assert_eq!(watch.watched(), Some(true));

        // Without a watch the catalog is read, and only a real answer counts.
        watch.observe(None);
        assert_eq!(watch.watched(), None);
        assert!(watch.unwatched(None));
        assert!(watch.unwatched(Some(&restarting)));
        assert!(!watch.unwatched(Some(&gone)));

        watch.observe(Some(&listed));
        watch.observe(Some(&gone));
        assert_eq!(watch.watched(), Some(false));
        watch.observe(Some(&listed));
        watch.observe(Some(&other));
        assert_eq!(watch.watched(), Some(false));
    }
}
