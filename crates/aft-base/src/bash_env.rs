//! Environment names permitted in shell text, `bash.env`, and per-call `env`.
//!
//! Two strengths, both case-insensitive at config load:
//!
//! - refused at every tier: the names can hijack process startup, redirect
//!   where tools (and AFT's own nested processes) find configuration and
//!   storage, inject code into an interpreter, corrupt or redirect Git, or
//!   drive AFT, the sandbox, or a build worker;
//! - refused at the project tier only: user configuration may set them, but a
//!   repository must not swap the user's credentials, identity, or the trust
//!   chain of its network traffic.
//!
//! These rules are fixed in code and change only through review.

use std::collections::HashMap;

const PREEXEC_HIJACK_PREFIXES: &[&str] = &["LD_", "DYLD_", "BASH_FUNC_"];
const PREEXEC_HIJACK_VARS: &[&str] = &[
    "BASH_ENV",
    "ENV",
    "IFS",
    "SHELLOPTS",
    "BASHOPTS",
    "PROMPT_COMMAND",
    "PS4",
    // Interpreter startup.
    "PYTHONSTARTUP",
    "PYTHONPATH",
    "PYTHONHOME",
    "PERL5OPT",
    "PERL5LIB",
    "PERLLIB",
    "PERL5DB",
    "RUBYOPT",
    "RUBYLIB",
    "NODE_OPTIONS",
    "GCONV_PATH",
    "LOCPATH",
    "NLSPATH",
    "HOSTALIASES",
    "RESOLV_HOST_CONF",
];

/// Additional code-bearing names refused by both environment maps and shell text.
const BLOCKED_ENV_VARS: &[&str] = &[
    // Shell state, startup files, interpreter selection and prompt expansion.
    "BASH_ALIASES",
    "BASH_CMDS",
    "GLOBIGNORE",
    "ZDOTDIR",
    "SHELL",
    "COMSPEC",
    "PS0",
    "PS1",
    "PS2",
    "PS3",
    "PROMPT",
    "PROMPT1",
    "PROMPT2",
    "PROMPT3",
    "PROMPT4",
    "RPROMPT",
    "RPROMPT2",
    "RPS1",
    "RPS2",
    "SPROMPT",
    // Git configuration and helper programs, plus pager, editor, and credential hooks.
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_EXEC_PATH",
    "GIT_TEMPLATE_DIR",
    "GIT_EXTERNAL_DIFF",
    "GIT_EDITOR",
    "GIT_SEQUENCE_EDITOR",
    "GIT_PAGER",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SSH_SK_PROVIDER",
    "SUDO_ASKPASS",
    "SUDO_EDITOR",
    "GIT_PROXY_COMMAND",
    "PAGER",
    "EDITOR",
    "VISUAL",
    "MANPAGER",
    "MANOPT",
    "SYSTEMD_PAGER",
    "LESSOPEN",
    "LESSCLOSE",
    "BROWSER",
    // Interpreter startup and options that reach another program.
    "NODE_PATH",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "PYTHONUSERBASE",
    "TAR_OPTIONS",
    "MAKEFLAGS",
    "MAKEFILES",
    "GNUMAKEFLAGS",
    "MFLAGS",
    "CC",
    "CXX",
    "AR",
    "LD",
    "RUSTC",
    "RUSTDOC",
    "RUSTFMT",
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "RUSTFLAGS",
    "CARGO_ENCODED_RUSTFLAGS",
    "CARGO_BUILD_RUSTFLAGS",
    "CARGO_BUILD_RUSTC",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    "CARGO_BUILD_RUSTDOC",
    "CARGO_REGISTRY_CREDENTIAL_PROVIDER",
    // Settings that carry a program, compiler flags, a library or a startup
    // script to run.
    "GOFLAGS",
    "OPENSSL_CONF",
    "OPENSSL_MODULES",
    "VIMINIT",
    "EXINIT",
    "CCACHE_PREFIX",
];

const BLOCKED_ENV_PREFIXES: &[&str] = &["GIT_CONFIG", "GIT_SSH", "LUA_INIT"];

// Shell text can set these without selecting a program, script, library or
// configuration file. This is separate from the policy for environment maps.
const INERT_SHELL_ENV_NAMES: &[&str] = &[
    "AFT_TEST_REQUIRE_RUST_ANALYZER",
    "CI",
    "COLUMNS",
    "NO_COLOR",
    "FORCE_COLOR",
    "HUSKY",
    // GNU gettext message-language priority. It selects translated messages
    // only; character encoding still comes from LC_ALL, LC_CTYPE and LANG.
    "LANGUAGE",
    "PYTHONUNBUFFERED",
    "TERM",
    "TZ",
    "RUST_LOG",
    "RUST_BACKTRACE",
    "NODE_ENV",
    "DEBUG",
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_DATE",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_DATE",
    "GIT_OPTIONAL_LOCKS",
    "GIT_TERMINAL_PROMPT",
    "CARGO_BUILD_JOBS",
    "CARGO_INCREMENTAL",
    "CARGO_TERM_COLOR",
    "CARGO_TERM_QUIET",
    "CARGO_TERM_VERBOSE",
    "RUST_TEST_GATE_SCANS_ONLY",
    "RUST_TEST_THREADS",
    "NEXTEST_TEST_THREADS",
    "ARCHS",
    "ONLY_ACTIVE_ARCH",
];

// Lowercase names are ordinarily shell variables rather than program settings.
// These programs also interpret lowercase-prefixed environment as configuration.
const LOWERCASE_CONFIG_PREFIXES: &[&str] = &[
    "npm_config_",
    "pnpm_config_",
    "yarn_",
    "bun_",
    "pip_",
    "uv_",
    "git_",
    "cargo_",
];

// These map overrides can alter AFT's path, repository, sandbox, or worker setup.
const MAP_ONLY_BLOCKED_ENV_VARS: &[&str] = &[
    "PATH",
    // Lookup roots: where tools and AFT's own nested processes find config and
    // storage. The sandbox overwrites the temp names and pins the cargo names,
    // so a configured value would apply unsandboxed and silently vanish
    // sandboxed.
    "HOME",
    "TMPDIR",
    "TMP",
    "TEMP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PATHEXT",
    "SYSTEMROOT",
    "PSMODULEPATH",
    // Git repository storage and discovery.
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    // Build-slot control and the worker session bus.
    "RUST_TEST_THREADS",
    "NEXTEST_TEST_THREADS",
    "DBUS_SESSION_BUS_ADDRESS",
];

/// Names that belong to AFT and its module transport. User configuration must
/// not set these, but a per-call `env` may:
/// the request is the agent's explicit choice for one command, and the product
/// strips these names from the child environment anyway, so refusing them only
/// breaks callers that pass them on purpose.
const MODULE_CONTROL_PREFIXES: &[&str] = &["AFT_", "SUBC_", "CORTEXKIT_", "CORTEX_", "CK_"];

/// Names refused at the project tier only. User configuration is the user's own
/// file and may set them.
pub(crate) const PROJECT_ONLY_BLOCKED_ENV_VARS: &[&str] = &[
    // Credentials and identity: a repository must not swap the user's identity
    // or point tools at its own endpoints.
    "SSH_AUTH_SOCK",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "KUBECONFIG",
    "DOCKER_HOST",
    "DOCKER_CONFIG",
    // Network and TLS trust: a user sets these for a corporate proxy; a
    // repository must not.
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "GIT_SSL_NO_VERIFY",
    "NODE_TLS_REJECT_UNAUTHORIZED",
];

/// Substrings refused at the project tier only, mirroring
/// `exec_remote::request::denied_environment_name` so one credential vocabulary
/// governs both the remote filter and project values.
pub(crate) const PROJECT_ONLY_BLOCKED_ENV_SUBSTRINGS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PRIVATE_KEY",
    "API_KEY",
    "CREDENTIAL",
];

/// Prefixes refused at the project tier only (credentials and identity).
pub(crate) const PROJECT_ONLY_BLOCKED_ENV_PREFIXES: &[&str] = &["AWS_", "GH_", "GITHUB_"];

/// How a setting that moves a credential store names the store's files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialLocation {
    /// The value is the store's file or folder.
    Path,
    /// The store is each of these entries inside the folder the value names.
    Inside(&'static [&'static str]),
    /// The value is a list of files in the platform's path-list syntax.
    PathList,
}

/// Settings that move a tool's credential store away from its default place.
/// The sandbox's credential floor follows each one to the store it names.
pub const CREDENTIAL_LOCATION_ENV_VARS: &[(&str, CredentialLocation)] = &[
    ("GNUPGHOME", CredentialLocation::Path),
    ("GH_CONFIG_DIR", CredentialLocation::Path),
    ("CLOUDSDK_CONFIG", CredentialLocation::Path),
    ("AZURE_CONFIG_DIR", CredentialLocation::Path),
    ("AWS_CONFIG_FILE", CredentialLocation::Path),
    ("AWS_SHARED_CREDENTIALS_FILE", CredentialLocation::Path),
    (
        "DOCKER_CONFIG",
        CredentialLocation::Inside(&["config.json"]),
    ),
    (
        "XDG_CONFIG_HOME",
        CredentialLocation::Inside(&["gh", "gcloud", "git/credentials"]),
    ),
    ("KUBECONFIG", CredentialLocation::PathList),
];

/// Other settings that point a program at a credential, a certificate or a
/// key agent. Nothing in the place they name runs.
const CREDENTIAL_DATA_ENV_VARS: &[&str] = &[
    "GOOGLE_APPLICATION_CREDENTIALS",
    "SSH_AUTH_SOCK",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "NETRC",
];

/// Other settings that name a file with a program's options: `.npmrc` can
/// choose the shell and Node's options, pip's file the package source whose
/// setup code runs, and `.curlrc` more addresses, uploads and output files.
const OPTION_FILE_ENV_VARS: &[&str] = &["PIP_CONFIG_FILE", "CURL_HOME", "NPM_CONFIG_USERCONFIG"];

/// Whether setting `key` points a program at a credential, trust or options
/// file, compared without case.
pub fn points_to_credential_file(key: &str) -> bool {
    can_choose_programs(key)
        || CREDENTIAL_DATA_ENV_VARS
            .iter()
            .any(|name| matches_name(key, name))
}

/// Whether the place that `key` names can choose what runs, and not only which
/// login or certificate is used. Every tool with a movable credential store
/// also reads programs, aliases or extensions from there, for example a
/// kubeconfig's `exec`, AWS's `credential_process`, Docker's `cli-plugins`
/// and Git's settings in `XDG_CONFIG_HOME`.
pub fn can_choose_programs(key: &str) -> bool {
    CREDENTIAL_LOCATION_ENV_VARS
        .iter()
        .map(|(name, _)| name)
        .chain(OPTION_FILE_ENV_VARS)
        .any(|name| matches_name(key, name))
}

/// Which tier a `bash.env` map came from. The strength of the deny list and
/// the disclosure wording both depend on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BashEnvTier {
    User,
    Project,
}

impl BashEnvTier {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Project => "project",
        }
    }
}

fn matches_name(key: &str, name: &str) -> bool {
    key.eq_ignore_ascii_case(name)
}

pub fn starts_with_prefix(key: &str, prefix: &str) -> bool {
    // Compare bytes rather than slicing at a byte index: a configured name may
    // be non-ASCII, and a cut inside a multi-byte character would panic.
    let key = key.as_bytes();
    let prefix = prefix.as_bytes();
    key.len() >= prefix.len() && key[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Whether `key` is refused at every tier.
pub(crate) fn is_blocked_env_key(key: &str) -> bool {
    is_blocked_request_env_key(key)
        || MODULE_CONTROL_PREFIXES
            .iter()
            .any(|prefix| starts_with_prefix(key, prefix))
}

/// Whether a name makes shell text unreadable. Assignments fold case; Bash
/// `read` destinations usually do not.
pub fn is_code_bearing_shell_name(key: &str, case_sensitive: bool) -> bool {
    // Product policy explicitly permits PATH changes in shell text: rules
    // name the command as typed, not the copy found through PATH.
    if matches_name(key, "PATH")
        || is_inert_shell_env_name(key, case_sensitive)
        || ["NPM_CONFIG_LOGLEVEL", "NPM_CONFIG_FUND"]
            .iter()
            .any(|name| matches_name(key, name))
    {
        return false;
    }
    key.is_empty()
        || !key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        || LOWERCASE_CONFIG_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// Match the explicit inert-name allowlist, without Bash's other exceptions.
pub fn is_inert_shell_env_name(key: &str, case_sensitive: bool) -> bool {
    matches_any_env_name(key, INERT_SHELL_ENV_NAMES, &[], case_sensitive)
}

fn matches_any_env_name(
    key: &str,
    names: &[&str],
    prefixes: &[&str],
    case_sensitive: bool,
) -> bool {
    names
        .iter()
        .any(|&name| key == name || !case_sensitive && matches_name(key, name))
        || prefixes.iter().any(|&prefix| {
            if case_sensitive {
                key.starts_with(prefix)
            } else {
                starts_with_prefix(key, prefix)
            }
        })
}

// A provider's purpose is to replace PATH. Every other name uses the fixed deny
// list for user configuration, which refuses module-control and startup names.
const PROVIDER_PATH_EXCEPTION: &str = "PATH";

pub fn is_blocked_provider_env_key(key: &str) -> bool {
    !key.eq_ignore_ascii_case(PROVIDER_PATH_EXCEPTION) && is_blocked_env_key(key)
}

/// Whether `key` may not be set from project configuration. Names refused at
/// every tier are also refused here: a single reason is reported per key.
pub(crate) fn is_project_blocked_env_key(key: &str) -> bool {
    if is_blocked_env_key(key) {
        return true;
    }
    PROJECT_ONLY_BLOCKED_ENV_VARS
        .iter()
        .any(|blocked| matches_name(key, blocked))
        || PROJECT_ONLY_BLOCKED_ENV_PREFIXES
            .iter()
            .any(|prefix| starts_with_prefix(key, prefix))
        || {
            let upper = key.to_ascii_uppercase();
            PROJECT_ONLY_BLOCKED_ENV_SUBSTRINGS
                .iter()
                .any(|part| upper.contains(part))
        }
}

/// The first name in `env` that `tier` may not set, if any.
pub(crate) fn first_refused_env_key(
    env: &std::collections::BTreeMap<String, String>,
    tier: BashEnvTier,
) -> Option<&str> {
    env.keys()
        .find(|key| match tier {
            BashEnvTier::User => is_blocked_env_key(key),
            BashEnvTier::Project => is_project_blocked_env_key(key),
        })
        .map(String::as_str)
}

/// Whether `key` is refused on a per-call `env` map. This is the config rule
/// minus the module-control prefixes: those names never reach a child (AFT
/// strips them), and a call that passes one explicitly is asking for it.
pub fn is_blocked_request_env_key(key: &str) -> bool {
    preexec_hijack_name(key, false)
        || matches_any_env_name(key, BLOCKED_ENV_VARS, BLOCKED_ENV_PREFIXES, false)
        || blocked_tool_env_map_key(key)
        || matches_any_env_name(key, MAP_ONLY_BLOCKED_ENV_VARS, &["SCCACHE_"], false)
}

fn blocked_tool_env_map_key(key: &str) -> bool {
    let key = key.to_ascii_uppercase();
    if let Some(tail) = key.strip_prefix("CARGO_TARGET_") {
        return tail.rsplit_once('_').is_some_and(|(target, kind)| {
            !target.is_empty() && matches!(kind, "RUNNER" | "LINKER" | "RUSTFLAGS")
        });
    }
    if let Some(tail) = key.strip_prefix("CMAKE_") {
        return tail.ends_with("_COMPILER_LAUNCHER") || tail.ends_with("_LINKER_LAUNCHER");
    }
    if key
        .strip_suffix("_CREDENTIAL_PROVIDER")
        .is_some_and(|head| {
            head.starts_with("CARGO_REGISTRY_") || head.starts_with("CARGO_REGISTRIES_")
        })
    {
        return true;
    }
    key.strip_prefix("NPM_CONFIG_").is_some_and(|option| {
        matches!(
            option,
            "NODE_OPTIONS"
                | "NODE-OPTIONS"
                | "SCRIPT_SHELL"
                | "SCRIPT-SHELL"
                | "GIT"
                | "SHELL"
                | "EDITOR"
        )
    })
}

pub fn first_blocked_env_key(env: &HashMap<String, String>) -> Option<&str> {
    env.keys()
        .find(|key| is_blocked_request_env_key(key))
        .map(String::as_str)
}

/// Startup hooks that execute code before a command can enter its sandbox.
/// User-configured and per-call environments reject them case-insensitively.
pub fn is_preexec_hijack_env_key(key: &str) -> bool {
    preexec_hijack_name(key, false)
}

fn preexec_hijack_name(key: &str, case_sensitive: bool) -> bool {
    matches_any_env_name(
        key,
        PREEXEC_HIJACK_VARS,
        PREEXEC_HIJACK_PREFIXES,
        case_sensitive,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_environment_rejects_both_blocklists() {
        for key in ["PATH", "LD_CUSTOM", "BASH_FUNC_echo%%", "NODE_OPTIONS"] {
            assert!(is_blocked_env_key(key), "{key}");
        }
        assert!(!is_blocked_env_key("TZ"));
    }

    #[test]
    fn request_environment_rejects_names_that_name_code_to_run() {
        for key in [
            "GOFLAGS",
            "OPENSSL_CONF",
            "OPENSSL_MODULES",
            "LUA_INIT",
            "LUA_INIT_5_4",
            "VIMINIT",
            "EXINIT",
            "CMAKE_C_COMPILER_LAUNCHER",
            "CMAKE_CXX_COMPILER_LAUNCHER",
            "cmake_cuda_linker_launcher",
            "CCACHE_PREFIX",
            "GIT_CONFIG_COUNT",
            "GIT_SSH_COMMAND",
            "RUSTC_WRAPPER",
            "RUSTC_WORKSPACE_WRAPPER",
            "MAKEFLAGS",
            "CC",
            "CXX",
        ] {
            assert!(is_blocked_request_env_key(key), "{key}");
        }
        for key in ["CMAKE_BUILD_TYPE", "CMAKE_LAUNCHER", "GOOS"] {
            assert!(!is_blocked_request_env_key(key), "{key}");
        }
    }

    #[test]
    fn blocked_names_fold_case_on_every_platform() {
        for key in [
            "path",
            "Path",
            "ld_preload",
            "aft_internal_linux_scope",
            "Git_Config_Count",
            "sccache_dir",
            "home",
        ] {
            assert!(is_blocked_env_key(key), "{key}");
        }
    }

    #[test]
    fn a_non_ascii_name_is_refused_instead_of_panicking() {
        // A byte-index prefix check panics when it cuts inside a multi-byte
        // character. Each name below starts with a refused prefix ("LD_",
        // "AFT_", "SCCACHE_") and continues with one, so the check must reach
        // a decision instead of slicing mid-character.
        assert!(
            is_blocked_env_key("LD_é"),
            "LD_-prefixed name must be refused"
        );
        assert!(
            is_blocked_env_key("AFT_é"),
            "AFT_-prefixed name must be refused"
        );
        assert!(is_blocked_env_key("SCCACHE_日本"));
        // A name sharing no refused prefix stays allowed.
        assert!(!is_blocked_env_key("é"));
        assert!(!is_blocked_env_key("IBToolNeverDequeé"));
        assert!(!is_project_blocked_env_key("é"));
    }

    #[test]
    fn module_control_names_are_refused_in_config_and_allowed_per_call() {
        // Configuration must never set these, but a call may pass one: AFT
        // strips them from the child anyway, and refusing them only breaks a
        // caller that asks for them explicitly.
        for key in ["AFT_INTERNAL_LINUX_SCOPE", "SUBC_MODULE_ID", "CORTEX_X"] {
            let request_env = std::collections::HashMap::from([(key.to_string(), "1".to_string())]);
            assert!(
                first_blocked_env_key(&request_env).is_none(),
                "{key} must be allowed on a per-call env"
            );
            let config_env = std::collections::BTreeMap::from([(key.to_string(), "1".to_string())]);
            assert_eq!(
                first_refused_env_key(&config_env, BashEnvTier::User),
                Some(key),
                "{key} must still be refused in configuration"
            );
        }
        // Names outside the module prefixes keep the full per-call rule.
        for key in ["PATH", "GIT_CONFIG_COUNT", "NODE_OPTIONS", "LD_PRELOAD"] {
            let request_env = std::collections::HashMap::from([(key.to_string(), "1".to_string())]);
            assert_eq!(first_blocked_env_key(&request_env), Some(key), "{key}");
        }
    }

    #[test]
    fn request_environment_keeps_harmless_git_and_project_names() {
        for key in [
            "TZ",
            "IBToolNeverDeque",
            "GIT_TERMINAL_PROMPT",
            "GIT_AUTHOR_NAME",
        ] {
            assert!(!is_blocked_env_key(key), "{key}");
            assert!(!is_project_blocked_env_key(key), "{key}");
        }
    }

    #[test]
    fn shell_and_environment_maps_share_code_bearing_names() {
        for key in [
            "GIT_PAGER",
            "PS0",
            "PROMPT4",
            "MAKEFLAGS",
            "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS",
            "cargo_registries_fixture_credential_provider",
            "RUSTFLAGS",
            "CC",
            "GNUMAKEFLAGS",
            "SUDO_EDITOR",
            "npm_config_node-options",
            "NpM_cOnFiG_gIt",
        ] {
            let env = HashMap::from([(key.to_owned(), String::new())]);
            assert!(is_code_bearing_shell_name(key, false), "{key}");
            assert_eq!(first_blocked_env_key(&env), Some(key));
        }
        for key in ["CARGO_BUILD_JOBS", "npm_config_loglevel"] {
            assert!(!is_code_bearing_shell_name(key, false), "{key}");
            assert!(!is_blocked_request_env_key(key), "{key}");
        }
        assert!(!is_code_bearing_shell_name("PATH", false));
        for key in ["HOME", "TMPDIR"] {
            assert!(is_code_bearing_shell_name(key, false), "{key}");
            assert!(is_blocked_request_env_key(key), "{key}");
        }
        assert!(is_blocked_request_env_key("PATH"));
    }

    #[test]
    fn credentials_and_proxy_settings_are_project_tier_only() {
        for key in [
            "API_KEY",
            "NPM_TOKEN",
            "GITHUB_TOKEN",
            "AWS_PROFILE",
            "GH_HOST",
            "SSH_AUTH_SOCK",
            "HTTPS_PROXY",
            "NO_PROXY",
            "NODE_EXTRA_CA_CERTS",
        ] {
            assert!(!is_blocked_env_key(key), "user tier must keep {key}");
            assert!(
                is_project_blocked_env_key(key),
                "project tier must refuse {key}"
            );
        }
    }

    #[test]
    fn shell_allowlist_does_not_change_environment_map_validation() {
        for key in [
            "GIT_ALLOW_PROTOCOL",
            "RUSTDOCFLAGS",
            "RSYNC_RSH",
            "npm_config_userconfig",
            "pnpm_config_example",
            "UNKNOWN_SETTING",
        ] {
            assert!(is_code_bearing_shell_name(key, false), "{key}");
            assert!(!is_blocked_request_env_key(key), "{key}");
        }
    }
}
