//! Which edit tool a host registered for the session a request comes from.
//!
//! AFT has two shapes for `edit`: the standard one (`oldString`/`newString`)
//! and the hashline one, a patch whose lines are addressed by tags that `read`
//! puts on its output. The host shows the model one of them, so the engine has
//! to read calls, and tag reads, the same way.
//!
//! OpenCode 2 opens several projects in one host process and registers AFT's
//! tools once for each open project. Such a registration is a lease: its edit
//! format is decided when the project opens and stays the same until the
//! project closes. The plugin names the lease and its format on each request,
//! in the `edit_registration` envelope field beside `session_id` and
//! `host_tool_names`. The field is set by the plugin and never taken from the
//! agent's arguments. Hosts with one registration for the whole process
//! (OpenCode 1, Pi) send `edit_slot_survives` instead.

use serde::{Deserialize, Serialize};

use crate::protocol::RawRequest;

/// Request envelope field that carries an [`EditRegistration`].
pub const EDIT_REGISTRATION_FIELD: &str = "edit_registration";

/// Configure parameter saying that every request brings its own registration,
/// so configure must neither register the session that happened to start the
/// process nor warn that nothing was registered.
pub const EDIT_REGISTRATION_PER_REQUEST: &str = "edit_registration_per_request";

/// The shape of the `edit` tool the host shows the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditFormat {
    Hashline,
    Standard,
}

impl EditFormat {
    pub fn name(self) -> &'static str {
        match self {
            Self::Hashline => "hashline",
            Self::Standard => "standard",
        }
    }
}

/// One open project's registration of AFT's tools.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditRegistration {
    /// Unique per opened project and never reused.
    pub lease: String,
    pub format: EditFormat,
}

impl EditRegistration {
    /// The registration a request carries. Only the top level is read: the
    /// plugin puts the field there, while nested objects hold agent arguments.
    /// A malformed field is an error, because guessing a format would make the
    /// model's edits fail for a reason nobody can see.
    pub fn from_request(req: &RawRequest) -> Result<Option<Self>, String> {
        let Some(field) = req.params.get(EDIT_REGISTRATION_FIELD) else {
            return Ok(None);
        };
        let registration: Self = serde_json::from_value(field.clone())
            .map_err(|error| format!("{EDIT_REGISTRATION_FIELD} is not valid: {error}"))?;
        if registration.lease.is_empty() {
            return Err(format!("{EDIT_REGISTRATION_FIELD}.lease must not be empty"));
        }
        Ok(Some(registration))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn request(value: serde_json::Value) -> RawRequest {
        serde_json::from_value(value).expect("raw request")
    }

    #[test]
    fn a_request_reads_only_its_own_envelope_field() {
        let field = json!({ "lease": "a", "format": "hashline" });
        let sent =
            request(json!({ "id": "1", "command": "tool_call", "edit_registration": field }));
        assert_eq!(
            EditRegistration::from_request(&sent),
            Ok(Some(EditRegistration {
                lease: "a".into(),
                format: EditFormat::Hashline,
            }))
        );
        let in_arguments = request(json!({
            "id": "2", "command": "tool_call", "arguments": { "edit_registration": field }
        }));
        assert_eq!(EditRegistration::from_request(&in_arguments), Ok(None));
    }

    #[test]
    fn a_malformed_field_is_refused() {
        for bad in [
            json!("hashline"),
            json!({ "lease": "a" }),
            json!({ "lease": "", "format": "standard" }),
            json!({ "lease": "a", "format": "other" }),
        ] {
            let sent = request(json!({ "id": "1", "command": "bash", "edit_registration": bad }));
            assert!(EditRegistration::from_request(&sent).is_err(), "{bad}");
        }
    }
}
