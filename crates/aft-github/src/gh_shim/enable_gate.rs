//! The shim's operator on/off gate.
//!
//! For main-agent shells, two sources can say whether the shim is on. The daemon
//! resolves the full configuration for the harness that launched the child, including any
//! `harnesses.<name>.github.shim` override, and puts the shim on the child's
//! `PATH` only when that resolved value is on; it then marks the child with
//! `AFT_GH_SHIM_ENABLED=1`. Invoking the installed `gh` entry also enables
//! the shim independently of the inherited marker. Only direct `aft gh-shim`
//! invocations without a marker consult the raw user file. Worker shells never
//! honor that opt-out: they must not fall back to the operator's `gh`.
//!
//! A shell that got the shim because a bot is connected, without any setting,
//! has another marker (see `automatic`). It counts only without the first one.
//!
//! The marker can only turn the shim on. The child's own shell can set any
//! variable, so a value other than `1` is ignored rather than treated as "off":
//! nothing an agent writes into its environment can switch governance off.

use std::ffi::OsStr;

use serde_json::Value;

pub(super) fn operator_disabled() -> bool {
    !worker_shell()
        && !launched_enabled()
        && !super::read_user_config_doc()
            .as_deref()
            .is_some_and(gh_shim_enabled_from_config_doc)
}

/// True when the shim must behave as operator-disabled (byte-transparent
/// pass-through to the real `gh`).
pub(super) fn shim_switched_off(config_doc: Option<&str>) -> bool {
    !worker_shell()
        && !launched_enabled()
        && !config_doc.is_some_and(gh_shim_enabled_from_config_doc)
}

fn worker_shell() -> bool {
    let signals = super::native_guard::ShellSignals::from_process();
    signals.sandboxed || signals.worker_marked
}

fn launch_marker() -> Option<std::ffi::OsString> {
    // Unit tests often run inside an AFT-governed shell, which carries the
    // marker. Only the fresh-process test that sets the marker on purpose
    // opts in, so the other tests keep exercising the file gate.
    #[cfg(test)]
    std::env::var_os(TEST_HONOUR_MARKER_ENV)?;
    std::env::var_os(crate::gh_shim_paths::GH_SHIM_ENABLED_ENV)
}

pub(super) fn launched_enabled() -> bool {
    governed_launch(
        std::env::args_os().next().as_deref(),
        launch_marker().as_deref(),
    ) || super::automatic::active()
}

/// Whether the daemon put the shim on this shell's `PATH` without a setting.
/// The marker of an explicit setting wins, so adding this one to a shell that
/// has it changes nothing.
pub(super) fn automatic_marker() -> bool {
    #[cfg(test)]
    if std::env::var_os(TEST_HONOUR_MARKER_ENV).is_none() {
        return false;
    }
    std::env::var_os(super::automatic::AUTOMATIC_ENV).as_deref() == Some(OsStr::new("1"))
        && launch_marker().as_deref() != Some(OsStr::new("1"))
}

#[cfg(test)]
pub(super) const TEST_HONOUR_MARKER_ENV: &str = "AFT_TEST_HONOUR_GH_SHIM_ENABLED";

fn governed_launch(program: Option<&OsStr>, marker: Option<&OsStr>) -> bool {
    // On Unix a shell may pass just `gh` as argv[0], and current_exe resolves
    // the symlink away from the shims directory. Windows wrappers set the
    // marker themselves before invoking the explicit AFT subcommand.
    marker == Some(OsStr::new("1"))
        || program.and_then(|path| std::path::Path::new(path).file_name()) == Some(OsStr::new("gh"))
}

/// Read the shim gate from user config, preserving the legacy master switch
/// and enable alias for direct shim invocations.
fn gh_shim_enabled_from_config_doc(doc: &str) -> bool {
    let Ok(value) = serde_json::from_str::<Value>(&crate::jsonc::strip_jsonc(doc)) else {
        return false;
    };
    let github = value.get("github");
    let master = github
        .and_then(|config| config.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let shim = github
        .and_then(|config| config.get("shim"))
        .and_then(Value::as_bool)
        .or_else(|| {
            value
                .get("gh_shim")
                .and_then(|config| config.get("enabled"))
                .and_then(Value::as_bool)
        })
        .unwrap_or(false);
    master && shim
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Base off, OpenCode override on: the daemon resolved "on" for an
    /// OpenCode child and put the shim on its PATH.
    const HARNESS_ON_OVER_BASE_OFF: &str =
        r#"{"github":{"shim":false},"harnesses":{"opencode":{"github":{"shim":true}}}}"#;

    fn switched_off(config: Option<&str>, marker: Option<&OsStr>) -> bool {
        !governed_launch(Some(OsStr::new("aft")), marker)
            && !config.is_some_and(gh_shim_enabled_from_config_doc)
    }

    #[test]
    fn managed_entry_does_not_need_the_inherited_marker_or_user_file() {
        for program in ["gh", "/path/to/shims/gh", "shims/worker/gh"] {
            for marker in [None, Some(OsStr::new("0")), Some(OsStr::new("invalid"))] {
                assert!(governed_launch(Some(OsStr::new(program)), marker));
            }
        }
        assert!(switched_off(Some("{broken"), None));
        assert!(switched_off(Some(HARNESS_ON_OVER_BASE_OFF), None));
    }

    #[test]
    fn gh_shim_default_off_without_a_governed_launch() {
        for config in [None, Some("{}"), Some(r#"{"github":{"read":true}}"#)] {
            assert!(switched_off(config, None), "{config:?}");
            assert!(switched_off(config, Some(OsStr::new("0"))), "{config:?}");
            assert!(!switched_off(config, Some(OsStr::new("1"))), "{config:?}");
        }
    }

    #[test]
    fn launch_marker_overrides_a_top_level_off_the_harness_turned_on() {
        assert!(!switched_off(
            Some(HARNESS_ON_OVER_BASE_OFF),
            Some(OsStr::new("1"))
        ));
    }

    #[test]
    fn no_marker_value_can_switch_an_enabled_shim_off() {
        let enabled = r#"{"github":{"shim":true}}"#;
        for marker in ["0", "", "false", "no"] {
            assert!(
                !switched_off(Some(enabled), Some(OsStr::new(marker))),
                "marker {marker:?} must not disable the shim"
            );
        }
    }

    #[test]
    fn without_the_marker_the_file_decides_as_before() {
        assert!(switched_off(Some(HARNESS_ON_OVER_BASE_OFF), None));
        assert!(switched_off(
            Some(HARNESS_ON_OVER_BASE_OFF),
            Some(OsStr::new("0"))
        ));
        assert!(!switched_off(Some(r#"{"github":{"shim":true}}"#), None));
    }

    #[test]
    fn worker_native_gh_is_refused_regardless_of_the_user_setting() {
        use std::{fs, process::Command};

        use crate::gh_shim::{native_guard, run_with_native, REFUSAL_EXIT_STATUS};

        const CHILD: &str = "AFT_TEST_WORKER_SHIM_CONFIG_CASE";
        if let Ok(case) = std::env::var(CHILD) {
            let path = crate::subc_config::cortexkit_user_config_path().unwrap();
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            match case.as_str() {
                "off" => fs::write(path, r#"{"github":{"shim":false}}"#).unwrap(),
                "missing-key" => fs::write(path, "{}").unwrap(),
                "missing-file" => assert!(!path.exists()),
                "unreadable" => fs::create_dir(path).unwrap(),
                "on" => fs::write(path, r#"{"github":{"shim":true}}"#).unwrap(),
                _ => unreachable!(),
            }

            let status = run_with_native(
                &["version".into()],
                |guard, args, relay| {
                    assert!(guard.is_some(), "worker took the operator opt-out path");
                    native_guard::delegate(guard, args, relay)
                },
                &mut |_, _, _, _| panic!("version cannot use the worker read broker"),
            );
            assert_eq!(status, REFUSAL_EXIT_STATUS);
            return;
        }

        for case in ["off", "missing-key", "missing-file", "unreadable", "on"] {
            let home = tempfile::tempdir().unwrap();
            let output = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "gh_shim::enable_gate::tests::worker_native_gh_is_refused_regardless_of_the_user_setting",
                    "--nocapture",
                ])
                .env_clear()
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("XDG_CONFIG_HOME", home.path().join("config"))
                .env(crate::gh_shim::GH_SHIM_STATE_DIR_ENV, home.path().join("state"))
                .env(crate::gh_shim_paths::GH_SHIM_WORKER_ENV, "1")
                .env(CHILD, case)
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{case}: {stdout}\n{stderr}");
            assert!(stdout.contains("1 passed"), "{case}: {stdout}");
            assert!(
                stderr.contains("gh_shim_worker_native_gh"),
                "{case}: {stderr}"
            );
        }
    }
}
