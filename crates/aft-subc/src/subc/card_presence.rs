use super::{sandbox_escape, ConsentCall, ConsentError, ConsentTransport};
use aft_base::config::CardCheck;
use serde_json::Value;
use std::{future::Future, pin::Pin};

pub(super) const CAPABILITY: &str = "card-presence/v1";
pub(in crate::subc) const FILING_REFUSAL: &str =
    "This action requires an identity check, but the approval service could not request one.";
pub(in crate::subc) const ANSWER_REFUSAL: &str = "The approval did not include the required identity check. Retry the request to ask for approval with a check.";
pub(super) const ANSWER_CODE: &str = "access_declined";

pub(in crate::subc) type CapabilityFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

pub(in crate::subc) fn required(request: &Value) -> bool {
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

pub(super) fn filing_refusal() -> ConsentError {
    ConsentError::Refused {
        code: "access_unavailable".into(),
        message: FILING_REFUSAL.into(),
    }
}

/// Only the opt-in cards consult the catalog. No error retries with a weaker body.
pub(in crate::subc) async fn file(
    transport: &dyn ConsentTransport,
    call: ConsentCall,
) -> Result<String, ConsentError> {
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
