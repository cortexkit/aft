//! New plans require explicit `runon`; deployed worker plans carrying command
//! prefixes retain their closed whole-line matcher. The user safety switch
//! gates explicit runon only, never that legacy route.
use serde::{Deserialize, Serialize};

/// Runner platforms whose demands `runon` accepts; options are parsed separately.
pub const KNOWN_DEMANDS: &[&str] = &["linux", "windows", "macos"];

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteExecPolicy {
    #[serde(default)]
    pub enabled: bool,
    /// The demand a `runon` call without specifics runs under. It never makes
    /// a call remote by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_demand: Option<String>,
    /// Deployed worker plans route matching literal lines automatically. Keep
    /// this list in persisted policies; plans without it require explicit runon.
    #[serde(default, rename = "commands", skip_serializing_if = "Option::is_none")]
    pub legacy_commands: Option<serde_json::Value>,
}

/// The deployed prefix policy, applied only to old plans carrying `commands`.
pub fn matches(policy: &RemoteExecPolicy, line: &str, pty: bool, stdin: bool) -> bool {
    let Some(prefixes) = policy
        .legacy_commands
        .as_ref()
        .and_then(serde_json::Value::as_array)
    else {
        return false;
    };
    let Some(prefixes) = prefixes
        .iter()
        .map(serde_json::Value::as_str)
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    if !policy.enabled || pty || stdin || prefixes.iter().any(|p| !valid_prefix(p)) {
        return false;
    }
    let Some(commands) = crate::bash_parse::parse_top_level(line) else {
        return false;
    };
    !commands.is_empty()
        && commands.iter().all(|command| {
            !forbidden_executable(&command[0])
                && !command.iter().any(|word| {
                    matches!(
                        word.split('=').next().unwrap_or(""),
                        "--fix" | "--run-ignored" | "--ignored" | "--include-ignored"
                    )
                })
                && prefixes.iter().any(|prefix| {
                    let words: Vec<_> = prefix.split_whitespace().collect();
                    command.len() >= words.len() && words.iter().zip(command).all(|(a, b)| *a == b)
                })
        })
}

fn forbidden_executable(executable: &str) -> bool {
    let basename = executable
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(executable)
        .to_ascii_lowercase();
    let basename = basename.strip_suffix(".exe").unwrap_or(&basename);
    matches!(basename, "git" | "gh" | "eval")
}

fn valid_prefix(prefix: &str) -> bool {
    !prefix.is_empty()
        && !forbidden_executable(prefix.split(' ').next().unwrap_or(""))
        && prefix.split(' ').all(|word| {
            !word.is_empty()
                && word
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_./+-".contains(&b))
        })
}

/// The platform, sizing and outbound-network options parsed from a runner demand.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ResolvedDemand {
    pub platform: Option<super::types::Platform>,
    pub weight_hint: Option<u32>,
    pub memory_mib: Option<u64>,
    pub network: bool,
}

// Agent-visible text, approved by Ufuk; change it only with his approval.
const MACOS_MEMORY_REFUSAL: &str =
    "only Linux and Windows jobs take a memory size; macOS jobs have fixed memory";
// Agent-visible text, approved by Ufuk; change it only with his approval.
const INVALID_SIZE_REFUSAL: &str = "options are net, a vCPU count like 4c and a whole number of GiB like 16gb, for example \"linux,2c,16gb\"";
// Pending Ufuk's approval.
const WINDOWS_INVALID_OPTION_REFUSAL: &str = "Windows jobs take only a memory size like 16gb; use windows or windows,16gb (fixed at 4 vCPUs, no network)";

/// Resolve the demand a `runon` call asks for. An empty value takes the
/// session's default demand; otherwise, AFT accepts a known runner with an
/// optional vCPU count, memory size and outbound access, and refuses invalid demands by name.
pub fn resolve_demand(runon: &str, default_demand: Option<&str>) -> Result<ResolvedDemand, String> {
    let requested = runon.trim();
    let demand = if requested.is_empty() {
        default_demand
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .ok_or_else(|| {
                format!(
                    "runon needs a runner demand and this session sets no default; use runon: {:?}",
                    KNOWN_DEMANDS[0]
                )
            })?
    } else {
        requested
    };
    parse_demand(demand)
}

/// Parse a runner name and its options, rejecting malformed requests
/// before the remote command can be dispatched.
pub fn parse_demand(demand: &str) -> Result<ResolvedDemand, String> {
    let mut tokens = demand.split(',');
    let platform = tokens.next().unwrap_or_default();
    if !KNOWN_DEMANDS.contains(&platform) {
        return Err(unknown_demand(demand));
    }
    let mut resolved = ResolvedDemand::default();
    if platform == "windows" {
        resolved.platform = Some(super::types::Platform::Windows);
    } else if platform == "macos" {
        resolved.platform = Some(super::types::Platform::Macos);
    }
    for token in tokens {
        if token == "net" {
            if platform == "windows" {
                return Err(format!("runon {demand:?} is not valid: Windows jobs have no network; windows,net is not supported"));
            }
            if platform == "macos" {
                return Err(format!("runon {demand:?} is not valid: macOS jobs have no network; macos,net is not supported"));
            }
            if resolved.network {
                return Err(format!(
                    "runon {demand:?} is not valid: duplicate net option"
                ));
            }
            resolved.network = true;
            continue;
        }
        if let Some(digits) = token.strip_suffix("gb") {
            if platform == "macos" {
                return Err(format!(
                    "runon {demand:?} is not valid: {MACOS_MEMORY_REFUSAL}"
                ));
            }
            let memory_mib = (!digits.is_empty()
                && digits.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| digits.parse::<u64>().ok())
            .flatten()
            .filter(|size| *size > 0)
            .and_then(|size| size.checked_mul(1024));
            if memory_mib.is_none() || resolved.memory_mib.is_some() {
                return Err(format!(
                    "runon {demand:?} is not valid: {INVALID_SIZE_REFUSAL}"
                ));
            }
            resolved.memory_mib = memory_mib;
            continue;
        }
        let digits = token.strip_suffix('c').filter(|digits| {
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        });
        let count = digits
            .and_then(|digits| digits.parse::<u32>().ok())
            .filter(|count| *count > 0);
        if count.is_none() {
            return Err(invalid_demand_options(demand));
        }
        if platform == "windows" {
            return Err(format!("runon {demand:?} is not valid: the Windows slot is fixed at 4 vCPUs; use plain windows without a vCPU count"));
        }
        if platform == "macos" {
            return Err(format!("runon {demand:?} is not valid: the macOS slot is fixed at 4 vCPUs; use plain macos without a vCPU count"));
        }
        if resolved.weight_hint.is_some() {
            return Err(format!(
                "runon {demand:?} is not valid: duplicate vCPU count"
            ));
        }
        resolved.weight_hint = count;
    }
    Ok(resolved)
}

fn invalid_demand_options(demand: &str) -> String {
    if demand.starts_with("windows,") {
        return format!("runon {demand:?} is not valid: {WINDOWS_INVALID_OPTION_REFUSAL}");
    }
    if demand.starts_with("macos,") {
        return format!("runon {demand:?} is not valid: macOS jobs accept no options; use plain macos (fixed at 4 vCPUs, no network)");
    }
    format!("runon {demand:?} is not valid: {INVALID_SIZE_REFUSAL}")
}

/// The refusal for a demand no runner serves.
pub fn unknown_demand(demand: &str) -> String {
    format!(
        "unknown runner demand {demand:?}; runon accepts {}",
        KNOWN_DEMANDS
            .iter()
            .map(|d| format!("{d:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn runon_memory_parses_whole_gib_in_any_token_order() {
        for demand in [
            "linux,2c,16gb,net",
            "linux,2c,net,16gb",
            "linux,16gb,2c,net",
            "linux,16gb,net,2c",
            "linux,net,2c,16gb",
            "linux,net,16gb,2c",
        ] {
            let resolved = super::parse_demand(demand).unwrap();
            assert_eq!(resolved.memory_mib, Some(16_384), "{demand}");
            assert_eq!(resolved.weight_hint, Some(2), "{demand}");
            assert!(resolved.network, "{demand}");
        }
        assert_eq!(
            super::parse_demand("linux,1gb").unwrap().memory_mib,
            Some(1024)
        );
        assert_eq!(super::parse_demand("linux").unwrap().memory_mib, None);
        assert_eq!(
            super::resolve_demand("", Some("linux,16gb"))
                .unwrap()
                .memory_mib,
            Some(16_384)
        );
    }

    #[test]
    fn runon_memory_refuses_malformed_sizes_and_duplicate_tokens() {
        for demand in [
            "linux,0gb",
            "linux,-1gb",
            "linux,+1gb",
            "linux,1.5gb",
            "linux,gb",
            "linux,16GB",
            "linux,16gib",
            "linux,16384mb",
            "linux,16g",
            "linux,16",
            "linux, 16gb",
            "linux,16gb,16gb",
            "linux,16gb,32gb",
            "linux,16gb,2c,4c",
            "linux,16gb,net,net",
            "linux,16gb,unknown",
            "linux,18446744073709551616gb",
            "linux,18014398509481984gb",
            "linux,",
        ] {
            let error = super::parse_demand(demand).unwrap_err();
            assert!(error.contains(demand), "{error}");
            assert!(error.contains("not valid"), "{error}");
        }
        assert_eq!(
            super::parse_demand("linux,1.5gb").unwrap_err(),
            format!(
                "runon {:?} is not valid: {}",
                "linux,1.5gb",
                super::INVALID_SIZE_REFUSAL
            )
        );
    }

    #[test]
    fn runon_memory_refuses_macos_sizes() {
        assert_eq!(
            super::parse_demand("macos,16gb").unwrap_err(),
            "runon \"macos,16gb\" is not valid: only Linux and Windows jobs take a memory size; macOS jobs have fixed memory"
        );
    }

    #[test]
    fn runon_windows_memory_uses_the_linux_size_rules() {
        let resolved = resolve_demand("windows,16gb", None).unwrap();
        assert_eq!(resolved.memory_mib, Some(16_384));
        assert_eq!(resolved.weight_hint, None);
        assert!(!resolved.network);
        assert_eq!(
            resolve_demand("windows,32gb", None).unwrap().memory_mib,
            Some(32_768)
        );
        for demand in ["windows,0gb", "windows,16gb,8gb"] {
            assert_eq!(
                super::parse_demand(demand).unwrap_err(),
                format!("runon {demand:?} is not valid: {INVALID_SIZE_REFUSAL}")
            );
        }
    }

    use super::*;

    #[test]
    fn windows_demand_accepts_only_the_fixed_offline_slot() {
        let resolved = resolve_demand("windows", None).unwrap();
        assert_eq!(
            resolved.platform,
            Some(super::super::types::Platform::Windows)
        );
        assert_eq!(resolved.weight_hint, None);
        assert!(!resolved.network);
        assert_eq!(resolve_demand("", Some("windows")).unwrap(), resolved);
        for (demand, reason) in [
            ("windows,4c", "fixed at 4 vCPUs"),
            ("windows,4c,16gb", "fixed at 4 vCPUs"),
            ("windows,net", "no network"),
            (
                "windows,wat",
                "Windows jobs take only a memory size like 16gb; use windows or windows,16gb (fixed at 4 vCPUs, no network)",
            ),
        ] {
            let error = resolve_demand(demand, None).unwrap_err();
            assert!(error.contains(demand), "{error}");
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn macos_demand_accepts_only_the_fixed_offline_slot() {
        let resolved = resolve_demand("macos", None).unwrap();
        assert_eq!(
            resolved.platform,
            Some(super::super::types::Platform::Macos)
        );
        assert_eq!(resolved.weight_hint, None);
        assert!(!resolved.network);
        assert_eq!(resolve_demand("", Some("macos")).unwrap(), resolved);
        for (demand, reason) in [
            (
                "macos,4c",
                "the macOS slot is fixed at 4 vCPUs; use plain macos without a vCPU count",
            ),
            (
                "macos,net",
                "macOS jobs have no network; macos,net is not supported",
            ),
            (
                "macos,4c,net",
                "the macOS slot is fixed at 4 vCPUs; use plain macos without a vCPU count",
            ),
            (
                "macos,wat",
                "macOS jobs accept no options; use plain macos (fixed at 4 vCPUs, no network)",
            ),
        ] {
            let error = resolve_demand(demand, None).unwrap_err();
            assert!(error.contains(demand), "{error}");
            assert!(error.contains(reason), "{error}");
        }
    }

    #[test]
    fn network_demand_options_parse_in_any_order_and_refuse_duplicates_by_name() {
        for demand in ["linux,net", "linux,4c,net", "linux,net,4c"] {
            let resolved = resolve_demand(demand, None).unwrap();
            assert!(resolved.network, "{demand}");
            assert_eq!(
                resolved.weight_hint,
                if demand.contains("4c") { Some(4) } else { None }
            );
        }
        assert!(resolve_demand("", Some("linux,net,4c")).unwrap().network);
        for demand in ["linux", "linux,4c"] {
            assert!(!resolve_demand(demand, None).unwrap().network);
        }
        for demand in ["linux,net,net", "linux,4c,8c", "linux,other"] {
            let error = resolve_demand(demand, None).unwrap_err();
            assert!(error.contains(demand), "{error}");
            assert!(error.contains("not valid"), "{error}");
        }
        for demand in ["plan9", "plan9,4c", "plan9,net,4c"] {
            let error = resolve_demand(demand, None).unwrap_err();
            assert!(error.contains(demand), "{error}");
            assert!(error.contains("unknown runner demand"), "{error}");
        }
    }

    #[test]
    fn deployed_legacy_policy_vectors_match_and_verify_digests() {
        use sha2::{Digest, Sha256};
        let root = std::path::Path::new(crate::test_support::manifest_dir())
            .join("src/exec_remote/fixtures/policy");
        let mut count = 0;
        for entry in std::fs::read_dir(root).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("json") {
                continue;
            }
            let value: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            let canonical = std::fs::read(path.with_extension("jcs")).unwrap();
            assert_eq!(serde_json::to_vec(&value).unwrap(), canonical);
            assert_eq!(
                format!("{:x}", Sha256::digest(&canonical)),
                std::fs::read_to_string(path.with_extension("sha256")).unwrap()
            );
            let policy = serde_json::from_value(value["policy"].clone()).unwrap();
            assert_eq!(
                matches(
                    &policy,
                    value["command"].as_str().unwrap(),
                    value["pty"].as_bool().unwrap(),
                    value["stdin"].as_bool().unwrap()
                ),
                value["matches"].as_bool().unwrap(),
                "{path:?}"
            );
            count += 1;
        }
        assert_eq!(count, 39);
    }

    #[test]
    fn old_prefix_plans_survive_persistence_while_new_plans_require_runon() {
        let new: RemoteExecPolicy =
            serde_json::from_value(serde_json::json!({"enabled": true, "default_demand": "linux"}))
                .unwrap();
        assert!(new.enabled);
        assert_eq!(new.default_demand.as_deref(), Some("linux"));
        let old: RemoteExecPolicy = serde_json::from_value(
            serde_json::json!({"enabled": true, "commands": ["cargo test", "not a valid prefix!"]}),
        )
        .unwrap();
        assert!(old.enabled);
        assert!(old.legacy_commands.is_some());
        // A re-serialized policy must preserve the deployed prefix list.
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            serde_json::json!({"enabled": true, "commands": ["cargo test", "not a valid prefix!"]})
        );
        assert!(serde_json::from_value::<RemoteExecPolicy>(
            serde_json::json!({"enabled": true, "unexpected": 1})
        )
        .is_err());
    }

    #[test]
    fn legacy_prefix_routing_preserves_word_boundaries_and_closed_shell_grammar() {
        let mut old: RemoteExecPolicy = serde_json::from_value(
            serde_json::json!({"enabled":true,"commands":["cd","cargo test"]}),
        )
        .unwrap();
        for (line, expected) in [
            ("cargo test", true),
            ("cd x && cargo test", true),
            ("cargo testx", false),
            ("cargo test | tail -1", false),
            ("cargo test > output", false),
            ("cargo test < input", false),
            ("FOO=1 cargo test", false),
            ("git status && cargo test", false),
            ("cargo test -- --ignored", false),
        ] {
            assert_eq!(matches(&old, line, false, false), expected, "{line}");
        }
        old.enabled = false;
        assert!(!matches(&old, "cargo test", false, false));
        let new: RemoteExecPolicy =
            serde_json::from_value(serde_json::json!({"enabled":true,"default_demand":"linux"}))
                .unwrap();
        assert!(!matches(&new, "cargo test", false, false));
    }

    #[test]
    fn demand_resolution_accepts_vcpu_counts_and_names_malformed_suffixes() {
        assert_eq!(resolve_demand("linux", None).unwrap().weight_hint, None);
        assert_eq!(resolve_demand(" linux ", None).unwrap().weight_hint, None);
        assert_eq!(
            resolve_demand("linux,1c", None).unwrap().weight_hint,
            Some(1)
        );
        assert_eq!(
            resolve_demand(" linux,4c ", None).unwrap().weight_hint,
            Some(4)
        );
        assert_eq!(
            resolve_demand("", Some("linux,8c")).unwrap().weight_hint,
            Some(8)
        );
        assert!(resolve_demand("", Some("linux,4"))
            .unwrap_err()
            .contains("not valid"));
        for demand in [
            "linux,0c",
            "linux,4",
            "linux,4cores",
            "linux,c",
            "linux,4c,2c",
        ] {
            let error = resolve_demand(demand, None).unwrap_err();
            assert!(error.contains(demand), "{demand:?}: {error}");
            assert!(error.contains("not valid"), "{demand:?}: {error}");
        }
    }

    #[test]
    fn demand_resolution_names_unknown_demands_and_uses_the_default_only_when_unspecified() {
        assert!(resolve_demand("linux", None).is_ok());
        assert!(resolve_demand("", Some("linux")).is_ok());
        assert!(resolve_demand("", None)
            .unwrap_err()
            .contains("runon needs a runner demand"));
        assert_eq!(
            resolve_demand("windows", Some("linux")).unwrap().platform,
            Some(super::super::types::Platform::Windows)
        );
        let error = resolve_demand("plan9", Some("linux")).unwrap_err();
        assert!(error.contains("unknown runner demand \"plan9\""), "{error}");
        let error = resolve_demand("", Some("gpu")).unwrap_err();
        assert!(error.contains("unknown runner demand \"gpu\""), "{error}");
    }
}
