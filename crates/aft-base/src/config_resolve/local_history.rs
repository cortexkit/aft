use super::{resolve_parsed_config_for_harness, ConfigMode, ConfigTier, ParsedConfigDocument};
use crate::harness::Harness;
use serde_json::Value;

/// What the approved user settings say about the history switch, independently
/// of any backup size or depth setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchValue {
    Absent,
    Value(bool),
    Unusable,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalHistorySwitch {
    /// The computer-wide setting. A readable false is a ceiling for every host.
    pub base: SwitchValue,
    /// The named host block's own setting, not the effective value for the host.
    pub host: SwitchValue,
    /// Resolution for the selected host failed although the base resolved.
    pub host_rejected: bool,
    /// Resolution accepted the document but dropped the active host block.
    pub host_discarded: bool,
    /// The normally resolved field, including its legacy optional shape.
    /// The observations above decide whether the field is safe to apply.
    pub resolved_enabled: Option<bool>,
    /// Keep the normal resolver's error even when the switch was readable.
    pub errors: Vec<String>,
}

/// Read only `backup.enabled` from a user document. Use normal resolution for
/// refusals, but never let a refusal or a discarded section hide a readable off.
pub fn read_local_history_switch(
    user: &ConfigTier,
    harness: Option<&Harness>,
    mode: ConfigMode<'_>,
) -> LocalHistorySwitch {
    let doc = ParsedConfigDocument::new(user);
    let (base, host) = written_switches(user, &doc, harness);
    let resolve =
        |harness| resolve_parsed_config_for_harness(std::iter::once((user, &doc)), harness, mode);
    let is_user = user.tier == "user";
    let base_resolution = is_user.then(|| resolve(None));
    let base_accepted = base_resolution
        .as_ref()
        .is_some_and(|result| result.errors.is_empty());
    let host_resolution = harness
        .filter(|_| is_user)
        .map(|harness| resolve(Some(harness)));
    let host_accepted = host_resolution
        .as_ref()
        .is_none_or(|result| result.errors.is_empty());
    let on_accepted = |observation, accepted| match (observation, accepted) {
        (SwitchValue::Value(false) | SwitchValue::Unusable, _) | (_, true) => observation,
        _ => SwitchValue::Rejected,
    };
    let host_discarded = host_resolution.as_ref().is_some_and(|result| {
        result
            .warnings
            .iter()
            .any(|warning| warning.code == "invalid_harness_override")
    });
    let resolution = host_resolution.or(base_resolution);
    LocalHistorySwitch {
        base: on_accepted(base, base_accepted),
        host: on_accepted(host, host_accepted),
        host_rejected: harness.is_some() && base_accepted && !host_accepted,
        host_discarded,
        resolved_enabled: resolution
            .as_ref()
            .and_then(|result| result.config.backup.enabled),
        errors: resolution.map_or_else(Vec::new, |result| result.errors),
    }
}

pub(super) fn written_switches(
    tier: &ConfigTier,
    doc: &ParsedConfigDocument,
    harness: Option<&Harness>,
) -> (SwitchValue, SwitchValue) {
    if tier.tier != "user" {
        return (SwitchValue::Absent, SwitchValue::Absent);
    }
    let Some((map, _)) = &doc.translated else {
        return (SwitchValue::Rejected, SwitchValue::Rejected);
    };
    let host = harness
        .and_then(|harness| map.get("harnesses")?.get(harness.wire_label()))
        .map_or(SwitchValue::Absent, |block| match block.as_object() {
            Some(block) => backup_switch(block.get("backup")),
            None => SwitchValue::Rejected,
        });
    (backup_switch(map.get("backup")), host)
}

fn backup_switch(backup: Option<&Value>) -> SwitchValue {
    match backup {
        None => SwitchValue::Absent,
        Some(Value::Object(backup)) => match backup.get("enabled") {
            None => SwitchValue::Absent,
            Some(Value::Bool(value)) => SwitchValue::Value(*value),
            _ => SwitchValue::Unusable,
        },
        Some(_) => SwitchValue::Unusable,
    }
}

#[cfg(test)]
mod tests;
