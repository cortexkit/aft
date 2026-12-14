use cortexkit_role_harness::HarnessError;
use cortexkit_role_tool_provider_conformance::CatalogTextOverrideProbe;
use serde_json::json;
use std::path::Path;

use super::harness_error;

const NAME: &str = "conformance-override";
const FILE: &[u8] = br#"{"v":1,"tools":{"read":{"description":"Conformance override text."}}}"#;
const DIGEST: &str = "20d9d134e14e7004a5f9990df4224eaafb47a3c270f7c603f694020f3be2a63b";

pub(super) fn configure(root: &Path) -> Result<(), HarnessError> {
    let path = root.join("catalog-text-override.json");
    std::fs::write(&path, FILE).map_err(harness_error)?;
    // The provider accepts override paths from the user's config, not from project files.
    let config_dir = root.join("config").join("cortexkit");
    std::fs::create_dir_all(&config_dir).map_err(harness_error)?;
    let config = json!({"dev": {"text_overrides": {(NAME): path}}});
    std::fs::write(config_dir.join("aft.jsonc"), config.to_string()).map_err(harness_error)
}

pub(super) fn probe() -> CatalogTextOverrideProbe {
    CatalogTextOverrideProbe::new(NAME, DIGEST, "not-configured")
}
