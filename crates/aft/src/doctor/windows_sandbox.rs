//! Reports when Windows cannot start the sandbox, whether commands are refused
//! at a chosen level or run without the implicit sandbox.

use super::causes;
use aft_base::config_resolve::{resolve_config_for_maintenance, ConfigTier};
use aft_base::harness::Harness;
use cortexkit_doctor::{Evidence, EvidenceValue, Finding, SetupStepId, Severity};

/// CortexKit's setup knows this name. Its step installs PowerShell 7.
const POWERSHELL_STEP: &str = "aft.powershell";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Blocker {
    /// No shell that the sandbox can start.
    Shell,
    /// This Windows is too old for the sandbox.
    Windows,
    LauncherMissing,
    InvalidLauncher,
}

impl Blocker {
    fn cause(self) -> cortexkit_causes::Cause {
        let definition = match self {
            Self::Shell => causes::WINDOWS_SANDBOX_NEEDS_SHELL,
            Self::Windows => causes::WINDOWS_SANDBOX_NEEDS_UPDATE,
            Self::LauncherMissing => causes::WINDOWS_SANDBOX_LAUNCHER_MISSING,
            Self::InvalidLauncher => causes::WINDOWS_SANDBOX_LAUNCHER_INVALID,
        };
        let cause = causes::make(definition);
        match self {
            Self::LauncherMissing | Self::InvalidLauncher => cause.with_value(
                "program",
                cortexkit_causes::Value::thing_named("aft-mxc-launch", "aft-mxc-launch.exe"),
            ),
            Self::Shell | Self::Windows => cause,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Level {
    Default { head: bool, worker: bool },
    Off,
    Active,
}

#[cfg(windows)]
pub(super) fn check(user_path: Option<&std::path::Path>) -> Vec<Finding> {
    use aft::sandbox_spawn::windows_mxc::{support, Support};
    let settings = user_path.and_then(|path| {
        let file = aft_base::config::open_config_file(path).ok()?;
        aft_base::subc_config::read_bounded_config(file, 1024 * 1024).ok()
    });
    let level = selected_level(settings.as_deref());
    if level == Level::Off {
        return Vec::new();
    }
    let blocker = match support() {
        Support::Available => None,
        Support::LegacyPowerShellOnly | Support::ShellMissing => Some(Blocker::Shell),
        Support::ProcessContainerUnavailable => Some(Blocker::Windows),
        Support::LauncherMissing => Some(Blocker::LauncherMissing),
        Support::InvalidLauncher => Some(Blocker::InvalidLauncher),
    };
    report(level, blocker)
}

/// A chosen active level takes precedence over an explicit Off in another
/// harness or role, because at least one role cannot run its commands.
fn selected_level(settings: Option<&str>) -> Level {
    use aft_base::config::SandboxMode::Off;
    let Some(doc) = settings else {
        return Level::Default {
            head: true,
            worker: true,
        };
    };
    let tier = ConfigTier {
        tier: "user".into(),
        source: "aft.jsonc".into(),
        doc: doc.into(),
    };
    let (mut head_default, mut worker_default) = (false, false);
    for harness in [
        None,
        Some(Harness::Runner),
        Some(Harness::Opencode),
        Some(Harness::Pi),
    ] {
        let sandbox = resolve_config_for_maintenance(std::slice::from_ref(&tier), harness.as_ref())
            .config
            .sandbox;
        if (sandbox.profile_explicit.head && sandbox.profile.head != Off)
            || (sandbox.profile_explicit.worker && sandbox.profile.worker != Off)
        {
            return Level::Active;
        }
        head_default |= !sandbox.profile_explicit.head;
        worker_default |= !sandbox.profile_explicit.worker;
    }
    if head_default || worker_default {
        Level::Default {
            head: head_default,
            worker: worker_default,
        }
    } else {
        Level::Off
    }
}

fn report(level: Level, blocker: Option<Blocker>) -> Vec<Finding> {
    match (level, blocker) {
        (Level::Active, Some(blocker)) => findings(blocker),
        (Level::Default { head, worker }, Some(blocker)) => {
            let mut found = Vec::new();
            if head {
                found.push(fallback_finding(
                    blocker,
                    "sandbox.head_default_off",
                    "Main agents'",
                ));
            }
            if worker {
                found.push(fallback_finding(
                    blocker,
                    "sandbox.worker_default_off",
                    "Workers'",
                ));
            }
            found
        }
        _ => Vec::new(),
    }
}

fn fallback_finding(blocker: Blocker, id: &str, role: &str) -> Finding {
    let reason = match blocker {
        Blocker::Shell => "PowerShell 7 and Git Bash are missing. Install one of them to turn the sandbox on.",
        Blocker::Windows => "the Windows sandbox needs Windows 11 build 26100.9278 or 26200.9278 or later.",
        Blocker::LauncherMissing => "the Windows sandbox launcher (aft-mxc-launch.exe) is missing next to aft.exe. Install AFT from a release package to use it.",
        Blocker::InvalidLauncher => "AFT couldn't verify the Windows sandbox launcher. Install a matching AFT release.",
    };
    let finding = super::finding(
        id,
        Severity::Warning,
        format!("{role} commands run without a sandbox on this computer, because {reason}"),
        Vec::new(),
        blocker.cause(),
    );
    // Commands work without PowerShell 7 here, but Setup can install it, and
    // without the step it would say that there is nothing to set up.
    if blocker == Blocker::Shell {
        with_powershell_step(finding)
    } else {
        finding
    }
}

fn with_powershell_step(finding: Finding) -> Finding {
    finding
        .with_setup_step(SetupStepId::new(POWERSHELL_STEP).expect("valid built-in setup step"))
        .expect("valid built-in finding")
}

fn findings(blocker: Blocker) -> Vec<Finding> {
    let (summary, code) = match blocker {
        Blocker::Shell => (
            "Fonsos can't run commands on this computer yet. They need PowerShell 7.",
            "shell_missing",
        ),
        Blocker::Windows => (
            "Fonsos can't run commands on this computer yet. They need Windows 11 with its newest updates. Run Windows Update and restart the computer.",
            "windows_too_old",
        ),
        Blocker::LauncherMissing | Blocker::InvalidLauncher => (
            "Fonsos can't run commands on this computer, because AFT's sandbox doesn't start. Restart the computer and run `ck doctor` again.",
            "launcher_failed",
        ),
    };
    let reason = Evidence::new("reason", EvidenceValue::Code(code.to_owned()));
    let blocked = super::finding(
        "sandbox.commands_blocked",
        Severity::Warning,
        summary,
        reason.into_iter().collect(),
        blocker.cause(),
    );
    if blocker != Blocker::Shell {
        return vec![blocked];
    }
    vec![
        with_powershell_step(blocked),
        super::finding(
            "sandbox.commands_blocked_command",
            Severity::Warning,
            "Run this: `winget install --id Microsoft.PowerShell --source winget`",
            Vec::new(),
            blocker.cause(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_shell_comes_with_its_command_and_setup_step() {
        let found = report(Level::Active, Some(Blocker::Shell));
        let texts: Vec<_> = found.iter().map(Finding::summary).collect();
        assert_eq!(
            texts,
            [
                "Fonsos can't run commands on this computer yet. They need PowerShell 7.",
                "Run this: `winget install --id Microsoft.PowerShell --source winget`",
            ]
        );
        assert_eq!(found[0].setup_step().unwrap().to_string(), POWERSHELL_STEP);
        for blocker in [
            Blocker::Windows,
            Blocker::LauncherMissing,
            Blocker::InvalidLauncher,
        ] {
            let found = report(Level::Active, Some(blocker));
            assert_eq!(found.len(), 1);
            assert!(found[0].setup_step().is_none(), "{blocker:?}");
            assert!(found[0].summary().len() <= 200, "{blocker:?}");
        }
    }

    #[test]
    fn only_a_chosen_level_refuses_commands() {
        let both_defaults = Level::Default {
            head: true,
            worker: true,
        };
        assert_eq!(selected_level(None), both_defaults);
        assert_eq!(selected_level(Some("{}")), both_defaults);
        assert_eq!(
            selected_level(Some(r#"{"sandbox":{"profile":{"worker":"off"}}}"#)),
            Level::Default {
                head: true,
                worker: false
            }
        );
        assert_eq!(
            selected_level(Some(
                r#"{"sandbox":{"profile":{"head":"off","worker":"off"}}}"#
            )),
            Level::Off
        );
        for level in [
            r#"{"sandbox":{"profile":{"head":"credentials"}}}"#,
            r#"{"sandbox":{"profile":{"head":"off","worker":"strict"}}}"#,
            r#"{"harnesses":{"opencode":{"sandbox":{"profile":{"head":"strict"}}}}}"#,
        ] {
            assert_eq!(selected_level(Some(level)), Level::Active, "{level}");
        }
    }

    #[test]
    fn unavailable_default_worker_sandbox_reports_a_visible_warning_with_the_reason() {
        for (blocker, summary) in [
            (Blocker::Shell, "Workers' commands run without a sandbox on this computer, because PowerShell 7 and Git Bash are missing. Install one of them to turn the sandbox on."),
            (Blocker::Windows, "Workers' commands run without a sandbox on this computer, because the Windows sandbox needs Windows 11 build 26100.9278 or 26200.9278 or later."),
            (Blocker::LauncherMissing, "Workers' commands run without a sandbox on this computer, because the Windows sandbox launcher (aft-mxc-launch.exe) is missing next to aft.exe. Install AFT from a release package to use it."),
            (Blocker::InvalidLauncher, "Workers' commands run without a sandbox on this computer, because AFT couldn't verify the Windows sandbox launcher. Install a matching AFT release."),
        ] {
            let found = report(selected_level(Some(r#"{"sandbox":{"profile":{"head":"off"}}}"#)), Some(blocker));
            assert_eq!(found.len(), 1, "{blocker:?}");
            assert_eq!(found[0].severity(), Severity::Warning);
            assert_eq!(found[0].summary(), summary);
            // Setup offers PowerShell 7 at this level, too.
            assert_eq!(
                found[0].setup_step().map(ToString::to_string).as_deref(),
                (blocker == Blocker::Shell).then_some(POWERSHELL_STEP),
                "{blocker:?}"
            );
            assert!(report(Level::Off, Some(blocker)).is_empty());
            assert_eq!(report(Level::Active, Some(blocker))[0].severity(), Severity::Warning);
        }
        assert!(report(selected_level(None), None).is_empty());
    }

    #[test]
    fn unavailable_default_head_sandbox_is_not_reported_as_an_explicit_level() {
        let level = selected_level(Some(r#"{"sandbox":{"profile":{"worker":"off"}}}"#));
        let found = report(level, Some(Blocker::LauncherMissing));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id().as_str(), "sandbox.head_default_off");
        assert!(found[0]
            .summary()
            .starts_with("Main agents' commands run without a sandbox"));
    }

    #[test]
    fn windows_blockers_have_distinct_catalogued_remedies_in_both_modes() {
        let list = crate::doctor::cause_list();
        for (blocker, code) in [
            (Blocker::Shell, "windows_sandbox_needs_shell"),
            (Blocker::Windows, "windows_sandbox_needs_update"),
            (Blocker::LauncherMissing, "windows_sandbox_launcher_missing"),
            (Blocker::InvalidLauncher, "windows_sandbox_launcher_invalid"),
        ] {
            for level in [Level::Active, selected_level(None)] {
                for finding in report(level, Some(blocker)) {
                    assert_eq!(finding.causes().len(), 1);
                    assert_eq!(finding.causes()[0].code, code);
                    list.allows(&finding.causes()[0]).unwrap();
                }
            }
        }
    }
}
