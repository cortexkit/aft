use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::path::Path;

use super::{
    git_config_count, is_subc_credential_env_key, GIT_CO_AUTHOR_ENV, GIT_CO_AUTHOR_LINE_ENV,
    NEXT_TEST_THREADS_ENV, RUST_TEST_THREADS_ENV, STORAGE_DIR_ENV,
};

/// Bound the names available to a local, non-login `shell -c` before spawning.
/// A provider may set names that aren't in the request or the daemon's environment.
pub fn bash_launch_environment_names(
    config: &crate::config::Config,
    shell: &Path,
    overrides: &HashMap<String, String>,
) -> Option<HashSet<String>> {
    if !cfg!(unix) || config.shell.env_provider.is_some() {
        return None;
    }
    bounded_bash_names(
        shell,
        std::env::vars_os().filter_map(|(name, _)| name.into_string().ok()),
        overrides,
    )
}

pub(crate) fn bounded_bash_names(
    shell: &Path,
    inherited: impl IntoIterator<Item = String>,
    overrides: &HashMap<String, String>,
) -> Option<HashSet<String>> {
    if !matches!(
        shell.file_name().and_then(|name| name.to_str()),
        Some("bash" | "sh")
    ) {
        return None;
    }
    let mut names: HashSet<_> = inherited
        .into_iter()
        .chain(overrides.keys().cloned())
        .collect();
    // Startup files, exported functions and inherited shell options can alter
    // what is exported before the scanner's first statement (e.g. allexport).
    if names.iter().any(|name| {
        matches!(
            name.as_str(),
            "BASH_ENV"
                | "ENV"
                | "SHELLOPTS"
                | "BASHOPTS"
                | "POSIXLY_CORRECT"
                | "SSH_CLIENT"
                | "SSH2_CLIENT"
        ) || name.starts_with("BASH_FUNC_")
    }) {
        return None;
    }
    names.retain(|name| !is_subc_credential_env_key(name));

    // Use a union: a sandbox, PTY or optional governance step can add a name,
    // even if another launch mode removes it. No provider or hook is run here.
    names.extend(
        POSSIBLE_LAUNCH_ADDITIONS
            .iter()
            .copied()
            .chain(crate::gh_shim_worker_broker::CHILD_KEYS)
            .map(str::to_owned),
    );
    let config_count = git_config_count(overrides).unwrap_or(0);
    // Removing inherited entries can move the two managed hook settings to any
    // index up to the end of the original request's numbered config.
    for index in 0..=config_count + 1 {
        names.insert(format!("GIT_CONFIG_KEY_{index}"));
        names.insert(format!("GIT_CONFIG_VALUE_{index}"));
    }
    Some(names)
}

/// Determine whether the initial shell locale can change ASCII tokenization.
/// An override replaces the inherited value even when the override is empty.
pub fn bash_launch_locale_is_safe(overrides: Option<&HashMap<String, String>>) -> bool {
    launch_locale_is_safe(|name| {
        overrides
            .and_then(|env| env.get(name))
            .map(OsString::from)
            .or_else(|| std::env::var_os(name))
    })
}

pub(crate) fn launch_locale_is_safe(mut value: impl FnMut(&str) -> Option<OsString>) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .into_iter()
        .filter_map(|name| value(name))
        .find(|value| !value.is_empty())
        .is_none_or(|value| {
            value
                .to_str()
                .is_some_and(crate::bash_permissions::locale::safe_literal)
        })
}

const POSSIBLE_LAUNCH_ADDITIONS: &[&str] = &[
    // Shell/PTY defaults and sandboxed_child_environment's path and temp pins.
    "HOME",
    "LOGNAME",
    "OLDPWD",
    "PATH",
    "PWD",
    "SHELL",
    "SHLVL",
    "TEMP",
    "TERM",
    "TMP",
    "TMPDIR",
    "USER",
    "_",
    // Agent governance, including the optional speech and worker routing view.
    super::managed_chat::ENV,
    crate::privacy_spawn::CONTROL_ENV,
    crate::give_way::CONTROL_ENV,
    crate::gh_shim_paths::GH_SHIMS_DIR_ENV,
    crate::gh_shim_paths::GH_SHIM_ENABLED_ENV,
    crate::gh_shim::automatic::AUTOMATIC_ENV,
    crate::gh_shim::automatic::CONNECTION_FILE_ENV,
    crate::gh_shim::automatic::STATE_DIR_ENV,
    crate::gh_shim::automatic::UNWRITTEN_ENV,
    GIT_CO_AUTHOR_ENV,
    super::CONFIGURED_HOOK_ENV,
    GIT_CO_AUTHOR_LINE_ENV,
    STORAGE_DIR_ENV,
    "AFT_GH_SPEECH_START_VIEW",
    "AFT_GH_SPEECH_PROVISIONED",
    "AFT_GH_WORKER_WRITE_POLICY",
    "GIT_CONFIG_COUNT",
    // Worker test budgets, process scope and sandbox toolchain setup.
    #[cfg(unix)]
    super::worker_shell::PATH_MARKER,
    NEXT_TEST_THREADS_ENV,
    RUST_TEST_THREADS_ENV,
    crate::bash_background::registry::LINUX_SCOPE_ENV,
    "AFT_PTY_LAUNCH_GATE",
    "CARGO_BUILD_RUSTC_WRAPPER",
    "CARGO_HOME",
    "RUSTC_WRAPPER",
    "RUSTUP_HOME",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn review_six_worker_shims_marker_is_in_the_launch_set() {
        let names = bounded_bash_names(Path::new("/bin/bash"), [], &HashMap::new()).unwrap();
        assert!(names.contains("AFT_WORKER_SHIMS_DIR"));
    }

    #[test]
    fn launch_env_locale_uses_nonempty_values_in_shell_precedence() {
        for (locale, expected) in [
            ([None, None, None], true),
            ([Some(""), Some(""), None], true),
            ([None, Some(""), Some("zh_TW.Big5")], false),
            ([Some(""), Some("ja_JP.SJIS"), Some("en_US.UTF-8")], false),
            ([None, Some("C"), Some("zh_TW.Big5")], true),
            ([Some("fr_FR.uTf8"), Some("zh_TW.Big5"), None], true),
        ] {
            let env = HashMap::from([
                ("LC_ALL", locale[0]),
                ("LC_CTYPE", locale[1]),
                ("LANG", locale[2]),
            ]);
            assert_eq!(
                launch_locale_is_safe(|name| env[name].map(OsString::from)),
                expected
            );
        }
    }

    #[test]
    fn launch_env_bounds_inherited_request_and_added_names() {
        let names = bounded_bash_names(
            Path::new("/bin/bash"),
            ["HOME", "FIXTURE_INHERITED", "SUBC_TEST_CREDENTIAL"].map(str::to_owned),
            &HashMap::from([
                ("FIXTURE_REQUEST".into(), "fixture".into()),
                ("GIT_CONFIG_COUNT".into(), "1".into()),
                ("GIT_CONFIG_KEY_0".into(), "core.quotepath".into()),
                ("GIT_CONFIG_VALUE_0".into(), "false".into()),
            ]),
        )
        .unwrap();
        for name in [
            "HOME",
            "FIXTURE_INHERITED",
            "FIXTURE_REQUEST",
            "GIT_CONFIG_KEY_1",
            "GIT_CONFIG_VALUE_1",
            "TMPDIR",
            "RUST_TEST_THREADS",
        ] {
            assert!(names.contains(name), "{name}");
        }
        assert!(!names.contains("SUBC_TEST_CREDENTIAL"));
        assert!(!names.contains("SHA"));
    }

    #[test]
    fn launch_env_falls_back_when_startup_can_change_exports() {
        for name in [
            "BASH_ENV",
            "ENV",
            "BASHOPTS",
            "SHELLOPTS",
            "SSH_CLIENT",
            "BASH_FUNC_fixture%%",
        ] {
            assert!(
                bounded_bash_names(Path::new("/bin/bash"), [name.to_owned()], &HashMap::new())
                    .is_none(),
                "{name}"
            );
        }
        assert!(bounded_bash_names(Path::new("/bin/zsh"), [], &HashMap::new()).is_none());
    }
}
