use super::ConfigWarning;
use crate::config::{valid_env_name, ApiKeyReference, Config};

pub(super) const MISSING_WARNING: &str = "missing_config_env";

pub(super) fn resolve(config: &mut Config, warnings: &mut Vec<ConfigWarning>) {
    let lookup = |name: &str| std::env::var(name).ok();
    resolve_with(config, warnings, lookup);
}

fn resolve_with(
    config: &mut Config,
    warnings: &mut Vec<ConfigWarning>,
    lookup: impl Fn(&str) -> Option<String>,
) {
    let mut resolve_url = |key, url: &mut Option<String>| {
        let Some(template) = url.as_deref().filter(|url| url.contains(['{', '}'])) else {
            return None;
        };
        let original = template.to_owned();
        *url = match interpolate(template, &lookup) {
            Ok(value) => Some(value),
            Err(Some(name)) => {
                warn_missing(key, name, warnings);
                None
            }
            Err(None) => {
                warnings.push(ConfigWarning {
                    code: "invalid_config_section",
                    key,
                    tier: "user".into(),
                    value: "[discarded]".into(),
                    message: format!("Discarded invalid configuration section: {key}"),
                });
                None
            }
        };
        url.as_ref().map(|_| original)
    };
    config.semantic.base_url_template =
        resolve_url("semantic.base_url", &mut config.semantic.base_url);
    if let Some(rerank) = &mut config.search.rerank {
        resolve_url("search.rerank.endpoint", &mut rerank.endpoint);
    }

    let mut check_key = |key, reference: &mut Option<ApiKeyReference>| {
        if let Some(name) = reference
            .as_ref()
            .and_then(ApiKeyReference::environment_variable)
        {
            // Avoid holding or reporting a credential in resolved configuration.
            let available =
                lookup(name).is_some_and(|value| !zeroize::Zeroizing::new(value).is_empty());
            if !available {
                warn_missing(key, name, warnings);
                *reference = None;
            }
        }
    };
    check_key("semantic.api_key", &mut config.semantic.api_key);
    if let Some(rerank) = &mut config.search.rerank {
        check_key("search.rerank.api_key", &mut rerank.api_key);
    }
}

fn warn_missing(key: &'static str, name: &str, warnings: &mut Vec<ConfigWarning>) {
    warnings.push(ConfigWarning {
        code: MISSING_WARNING,
        key,
        tier: "user".into(),
        value: name.into(),
        message: format!("Environment variable {name} is not set or is empty; ignoring {key}."),
    });
}

// Validate the whole template before any lookup. A malformed outer expression
// must not make an otherwise valid inner reference eligible for substitution.
fn interpolate<'a>(
    template: &'a str,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Result<String, Option<&'a str>> {
    let mut parts = Vec::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let (literal, expression) = rest.split_at(open);
        if literal.contains('}') {
            return Err(None);
        }
        let (name, suffix) = expression
            .strip_prefix("{env:")
            .and_then(|expression| expression.split_once('}'))
            .filter(|(name, _)| valid_env_name(name))
            .ok_or(None)?;
        parts.push((literal, name));
        rest = suffix;
    }
    if rest.contains('}') {
        return Err(None);
    }
    let mut url = String::new();
    for (literal, name) in parts {
        let value = lookup(name)
            .filter(|value| !value.is_empty())
            .ok_or(Some(name))?;
        url.push_str(literal);
        url.push_str(&value);
    }
    url.push_str(rest);
    // A variable's value is data, never another template.
    if url.contains(['{', '}']) {
        return Err(None);
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_resolve::{resolve_config_for_mode, ConfigMode, ConfigTier};

    fn user(doc: &str) -> ConfigTier {
        ConfigTier {
            tier: "user".into(),
            source: "user.jsonc".into(),
            doc: doc.into(),
        }
    }

    #[test]
    fn config_provider_env_resolves_urls_in_both_modes_and_keys_in_standalone() {
        let _lock = crate::test_env::process_env_lock();
        std::env::set_var("AFT_CONFIG_TEST_ENDPOINT", "https://example.test");
        std::env::set_var("AFT_CONFIG_TEST_TOKEN", "fixture-only-secret");
        let urls = user(
            r#"{
            "semantic": {"base_url": "{env:AFT_CONFIG_TEST_ENDPOINT}/v1"},
            "search": {"rerank": {"endpoint": "{env:AFT_CONFIG_TEST_ENDPOINT}"}}
        }"#,
        );
        let keys_and_urls = user(
            r#"{
            "semantic": {"base_url": "{env:AFT_CONFIG_TEST_ENDPOINT}/v1", "api_key": "{env:AFT_CONFIG_TEST_TOKEN}"},
            "search": {"rerank": {"endpoint": "{env:AFT_CONFIG_TEST_ENDPOINT}", "api_key": "{env:AFT_CONFIG_TEST_TOKEN}"}}
        }"#,
        );
        let stack =
            resolve_config_for_mode(std::slice::from_ref(&urls), None, ConfigMode::Subc(None));
        let standalone = resolve_config_for_mode(&[keys_and_urls], None, ConfigMode::Standalone);
        std::env::remove_var("AFT_CONFIG_TEST_ENDPOINT");
        std::env::remove_var("AFT_CONFIG_TEST_TOKEN");

        for result in [&stack, &standalone] {
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert!(result.warnings.is_empty(), "{:?}", result.warnings);
            assert_eq!(
                result.config.semantic.base_url.as_deref(),
                Some("https://example.test/v1")
            );
            assert_eq!(
                result.config.semantic.display_base_url(),
                Some("{env:AFT_CONFIG_TEST_ENDPOINT}/v1")
            );
            assert_eq!(
                result
                    .config
                    .search
                    .rerank
                    .as_ref()
                    .unwrap()
                    .endpoint
                    .as_deref(),
                Some("https://example.test")
            );
        }
        let wire = serde_json::to_value(standalone.config).unwrap();
        for pointer in ["/semantic/api_key", "/search/rerank/api_key"] {
            assert_eq!(
                wire.pointer(pointer).and_then(serde_json::Value::as_str),
                Some("{env:AFT_CONFIG_TEST_TOKEN}")
            );
        }
        assert!(!wire.to_string().contains("fixture-only-secret"));
    }

    #[test]
    fn config_provider_env_missing_and_empty_settings_are_unset() {
        let _lock = crate::test_env::process_env_lock();
        std::env::set_var("AFT_CONFIG_TEST_EMPTY", "");
        std::env::remove_var("AFT_CONFIG_TEST_MISSING");
        let tier = user(
            r#"{
            "semantic": {"base_url": "{env:AFT_CONFIG_TEST_MISSING}/v1", "api_key": "{env:AFT_CONFIG_TEST_EMPTY}"},
            "search": {"rerank": {"endpoint": "{env:AFT_CONFIG_TEST_EMPTY}", "api_key": "{env:AFT_CONFIG_TEST_MISSING}"}}
        }"#,
        );
        let result =
            resolve_config_for_mode(std::slice::from_ref(&tier), None, ConfigMode::Standalone);
        let sandbox = crate::config_resolve::resolve_sandbox_for_all_harnesses(
            &[tier],
            ConfigMode::Standalone,
        );
        std::env::remove_var("AFT_CONFIG_TEST_EMPTY");

        assert!(
            sandbox.is_ok(),
            "a missing provider variable must not affect sandbox bounds"
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(result.config.semantic.base_url.is_none());
        assert!(result.config.semantic.api_key.is_none());
        let rerank = result.config.search.rerank.unwrap();
        assert!(rerank.endpoint.is_none());
        assert!(rerank.api_key.is_none());
        assert_eq!(result.warnings.len(), 4);
        for (key, name) in [
            ("semantic.base_url", "AFT_CONFIG_TEST_MISSING"),
            ("semantic.api_key", "AFT_CONFIG_TEST_EMPTY"),
            ("search.rerank.endpoint", "AFT_CONFIG_TEST_EMPTY"),
            ("search.rerank.api_key", "AFT_CONFIG_TEST_MISSING"),
        ] {
            assert!(result.warnings.iter().any(|w| w.key == key
                && w.message
                    == format!(
                        "Environment variable {name} is not set or is empty; ignoring {key}."
                    )));
        }
    }

    #[test]
    fn config_provider_env_rejects_non_reference_and_nested_syntax() {
        for bad in [
            "{file:path}",
            "{env:9NAME}",
            "{env:NAME:-fallback}",
            "{env:{env:NAME}}",
            "{{env:NAME}}",
            "{env:NAME}{",
        ] {
            assert_eq!(
                interpolate(bad, &|_| panic!("malformed template read the environment")),
                Err(None)
            );
            assert!(ApiKeyReference::parse(bad).is_none());
        }
        assert!(ApiKeyReference::parse("prefix-{env:NAME}").is_none());
        assert_eq!(
            interpolate("{env:NAME}", &|_| Some("{env:NEXT}".into())),
            Err(None)
        );
    }
}
