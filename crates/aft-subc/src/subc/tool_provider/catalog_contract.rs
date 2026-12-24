//! Provider role metadata and request validation, before catalog rendering.

use cortexkit_role_tool_provider::{
    catalog::{
        check_direct_param, check_model_param, check_tools_param, session_capabilities,
        CatalogAnswer, CatalogRequest,
    },
    describe::{Major, RoleDescribe},
    errors, SystemTextFacts, CATALOG_TEXT_OVERRIDE,
};
use serde_json::Value;
use subc_protocol::ErrorBody;

use super::{text_overrides, CatalogPreset, SESSION_NOTICES};
use crate::subc::call_yield;

pub(in crate::subc) fn supports_reply_custody(
    principal: Option<&str>,
    scope: Option<&subc_protocol::scope::ScopeStamp>,
) -> bool {
    use crate::subc::flow_read;

    scope.is_some()
        && principal.is_some_and(|id| id != "unverified")
        && principal != Some("reserved:occipital")
        && !flow_read::is_head_read_carrier(principal, scope)
}

pub(super) fn declare_session_capabilities(answer: &mut CatalogAnswer, scoped: bool) {
    answer
        .capabilities
        .insert(session_capabilities::LATE_RESULTS.into(), Value::Bool(true));
    answer
        .capabilities
        .insert(session_capabilities::CALL_KEY.into(), Value::Bool(true));
    // The daemon's scope stamp supplies the owner, reference and epoch of the
    // durable late-result entry.
    if scoped {
        answer.capabilities.insert(
            session_capabilities::REPLY_CUSTODY.into(),
            Value::Bool(true),
        );
    }
}

#[cfg(test)]
pub(in crate::subc) fn describe() -> Value {
    describe_with_overrides(&text_overrides::Registry::default())
}

pub(in crate::subc) fn describe_with_overrides(overrides: &text_overrides::Registry) -> Value {
    let mut capabilities = vec![
        "tool-catalog-confine/v1".into(),
        "tool-catalog-confine-reader/v1".into(),
        cortexkit_role_tool_provider::CATALOG_MODEL.into(),
        cortexkit_role_tool_provider::CATALOG_TOOLS.into(),
        cortexkit_role_tool_provider::CATALOG_TOOLS_OMIT.into(),
        cortexkit_role_tool_provider::CATALOG_DIRECT.into(),
        "tool-views/v1".into(),
        cortexkit_role_tool_provider::SYSTEM_TEXT_FACTS_V1.into(),
        SESSION_NOTICES.into(),
        call_yield::CALL_YIELD.into(),
        cortexkit_role_tool_provider::STOP_SESSION_V1.into(),
        cortexkit_role_tool_provider::HELD_RELEASE_V1.into(),
    ];
    if overrides.advertised() {
        capabilities.push(CATALOG_TEXT_OVERRIDE.into());
    }
    serde_json::to_value(
        RoleDescribe::new(
            vec![Major {
                version: "tool-provider/v1".into(),
                ops: vec![
                    "role.describe".into(),
                    "tool.catalog".into(),
                    "tool.views".into(),
                    "tool.call".into(),
                    "tool.withdraw".into(),
                    call_yield::TOOL_YIELD.into(),
                    cortexkit_role_tool_provider::ops::TOOL_STOP_SESSION.into(),
                    "late_results".into(),
                    "late_results.ack".into(),
                ],
                stability: "alpha".into(),
            }],
            env!("CARGO_PKG_VERSION"),
        )
        .with_capabilities(capabilities),
    )
    .expect("the commons role declaration is JSON")
}

pub(in crate::subc) fn validate_catalog_request(
    body: Value,
) -> Result<(CatalogRequest, CatalogPreset), ErrorBody> {
    validate_catalog_request_with_default(body, CatalogPreset::Head)
}

pub(in crate::subc) fn validate_catalog_request_with_default(
    mut body: Value,
    default: CatalogPreset,
) -> Result<(CatalogRequest, CatalogPreset), ErrorBody> {
    // Decode facts separately so malformed values name the contract's `facts`
    // field rather than the generic catalog arguments field.
    let facts = body
        .as_object_mut()
        .and_then(|body| body.remove("facts"))
        .map(serde_json::from_value::<SystemTextFacts>)
        .transpose()
        .map_err(|e| errors::invalid_request("facts", e.to_string()))?;
    let mut request: CatalogRequest = serde_json::from_value(body)
        .map_err(|e| errors::invalid_request("arguments", e.to_string()))?;
    request.facts = facts;
    cortexkit_role_tool_provider::catalog::check_notice_templates_request(
        &request,
        &[cortexkit_role_tool_provider::SESSION_NOTICES_V1.to_owned()],
    )?;
    // The tool-provider contract reads a system-text item's preset as
    // optional, where a missing preset asks for the provider's default text.
    // AFT does not offer default text (its manifest does not declare
    // system-text-default/v1), so it keeps refusing such an item with the
    // error the contract's decoder gave while the preset was required. That
    // decoder refused it before any other check ran, so this check runs first.
    if request
        .system_text
        .as_ref()
        .is_some_and(|item| item.preset.is_none())
    {
        return Err(errors::invalid_request(
            "arguments",
            "missing field `preset`",
        ));
    }
    let preset = match request.preset.as_deref() {
        Some(preset) => CatalogPreset::parse("preset", Some(preset))?,
        None => default,
    };
    check_model_param(&request.params)?;
    if let Some(key) = request.params.keys().find(|key| {
        !matches!(
            key.as_str(),
            "model" | "tools" | "tools_missing" | "direct" | text_overrides::PARAM
        )
    }) {
        return Err(errors::invalid_request(
            &format!("params.{key}"),
            "unsupported catalog parameter",
        ));
    }
    // Keep strict selection's refusal order: an unserved name may precede a
    // malformed element. With omission, only shape errors can refuse the list.
    if request.params.contains_key("tools_missing") {
        check_tools_param(&request.params)?;
    }
    check_direct_param(&request.params)?;
    if let Some(value) = request.params.get(text_overrides::PARAM) {
        text_overrides::request_name(value)?;
    }
    if let Some(item) = &request.system_text {
        // Checked above: a system-text item without a preset never gets here.
        let text_preset = item.preset.as_deref().unwrap_or_default();
        if text_preset != "broca" && text_preset != preset.name() {
            return Err(errors::invalid_request(
                "system_text.preset",
                format!(
                    "AFT serves the {:?} system text beside the {:?} catalog preset, or the legacy \"broca\" text; this request asked for {:?}",
                    preset.name(), preset.name(), text_preset
                ),
            ));
        }
        for (key, value) in &item.params {
            if key != "worker" || !value.is_boolean() || text_preset != "broca" {
                return Err(errors::invalid_request(
                    &format!("system_text.params.{key}"),
                    "unsupported system-text parameter",
                ));
            }
        }
    }
    Ok((request, preset))
}
