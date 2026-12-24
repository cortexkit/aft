//! Which cards ask for "Verify it's you", and who decides that.
//!
//! AFT's own setting `approvals.card_check` asks for the check on every card
//! filed through this module: outside files and folders, shell commands,
//! folder requests from another computer and sandbox escapes. Saved secrets,
//! ssh, Git keys and sudo file other cards and never use this module.
//!
//! While Cingulate lists `card-check-setting/v1`, the person's choice there
//! applies instead. AFT then marks these same cards `everyday: true` and
//! Cingulate adds the check. `tap` is AFT's default, so `tap_and_check` was
//! always chosen by the person and is still sent beside the mark.
use super::{sandbox_escape, ConsentCall, ConsentError, ConsentTransport};
use aft_base::config::CardCheck;
use parking_lot::Mutex;
use serde_json::Value;
use std::{future::Future, pin::Pin};
use subc_client_rs::CatalogEntry;

pub(super) const CAPABILITY: &str = "card-presence/v1";
const SETTING_CAPABILITY: &str = "card-check-setting/v1";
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

pub(in crate::subc) fn set(request: &mut Value, check: CardCheck) {
    if check == CardCheck::TapAndCheck {
        request["require_presence"] = Value::Bool(true);
    }
}

pub(super) fn matches(request: &Value, check: CardCheck) -> bool {
    match check {
        CardCheck::Tap => request.get("require_presence").is_none(),
        CardCheck::TapAndCheck => required(request),
    }
}

pub(in crate::subc) fn accepts(request: &Value, record: &Value, check: CardCheck) -> bool {
    if required(request) {
        record.get("presence").and_then(Value::as_str) == Some("verified")
    } else {
        check == CardCheck::Tap
    }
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

/// What the catalog says about `card-check-setting/v1`.
#[derive(Default)]
struct SettingWatch {
    listed: bool,
    /// Whether the catalog watch is running and has reported `listed`.
    current: bool,
}

static SETTING: Mutex<SettingWatch> = Mutex::new(SettingWatch {
    listed: false,
    current: false,
});

impl SettingWatch {
    /// `None` when the entry has no declarations, as during a restart.
    fn claim(modules: &[CatalogEntry]) -> Option<bool> {
        modules
            .iter()
            .find(|entry| entry.module_id == super::CINGULATE_MODULE_ID)
            .map_or(Some(false), |entry| {
                aft_base::protocol::catalog_presence::capability_claim(entry, SETTING_CAPABILITY)
            })
    }

    fn observe(&mut self, modules: Option<&[CatalogEntry]>) {
        let Some(modules) = modules else {
            self.current = false;
            return;
        };
        if let Some(listed) = Self::claim(modules) {
            *self = Self {
                listed,
                current: true,
            };
        }
    }

    fn watched(&self) -> Option<bool> {
        self.current.then_some(self.listed)
    }

    fn unwatched(&self, modules: Option<&[CatalogEntry]>) -> bool {
        modules.and_then(Self::claim).unwrap_or(self.listed)
    }
}

pub(in crate::subc) fn observe_catalog(modules: Option<&[CatalogEntry]>) {
    SETTING.lock().observe(modules);
}

/// The watch's answer, or `None` while no watch is running.
pub(super) fn watched_setting() -> Option<bool> {
    SETTING.lock().watched()
}

/// The answer from one catalog read. A failed read, or an entry without
/// declarations, keeps the last known answer.
pub(super) fn unwatched_setting(modules: Option<&[CatalogEntry]>) -> bool {
    SETTING.lock().unwatched(modules)
}

pub(super) fn filing_refusal() -> ConsentError {
    ConsentError::Refused {
        code: "access_unavailable".into(),
        message: FILING_REFUSAL.into(),
    }
}

/// Only cards with a check or the everyday mark consult the catalog. No error
/// retries with a weaker body.
pub(in crate::subc) async fn file(
    transport: &dyn ConsentTransport,
    call: ConsentCall,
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
    let request = call.params.clone();
    transport
        .call(call)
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
    fn card_check_setting_follows_cingulates_catalog_entry() {
        let listed = [entry("cingulate", Some(&[CAPABILITY, SETTING_CAPABILITY]))];
        let gone = [entry("cingulate", Some(&[CAPABILITY]))];
        let restarting = [entry("cingulate", None)];
        let other = [entry("other", Some(&[SETTING_CAPABILITY]))];

        let mut watch = SettingWatch::default();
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
