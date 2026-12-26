//! Tells the person when a chosen sandbox level refuses every command, because
//! this Windows lacks something that AFT's sandbox needs.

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
    /// The sandbox launcher is missing or doesn't answer.
    Launcher,
}

#[cfg(windows)]
pub(super) fn check(config_home: Option<&std::path::Path>) -> Vec<Finding> {
    use aft::sandbox_spawn::windows_mxc::{support, Support};
    let settings = config_home.and_then(|home| {
        let file = std::fs::File::open(home.join("cortexkit/aft.jsonc")).ok()?;
        aft_base::subc_config::read_bounded_config(file, 1024 * 1024).ok()
    });
    if !level_chosen(settings.as_deref()) {
        return Vec::new();
    }
    match support() {
        Support::Available => Vec::new(),
        Support::LegacyPowerShellOnly | Support::ShellMissing => findings(Blocker::Shell),
        Support::ProcessContainerUnavailable => findings(Blocker::Windows),
        Support::LauncherMissing | Support::InvalidLauncher => findings(Blocker::Launcher),
    }
}

/// Whether the person's settings name a sandbox level, for every program or for
/// one of them. AFT refuses commands without a sandbox only then; its own
/// default gives way.
fn level_chosen(settings: Option<&str>) -> bool {
    use aft_base::config::SandboxMode::Off;
    let Some(doc) = settings else {
        return false;
    };
    let tier = ConfigTier {
        tier: "user".into(),
        source: "aft.jsonc".into(),
        doc: doc.into(),
    };
    [
        None,
        Some(Harness::Runner),
        Some(Harness::Opencode),
        Some(Harness::Pi),
    ]
    .iter()
    .any(|harness| {
        let sandbox = resolve_config_for_maintenance(std::slice::from_ref(&tier), harness.as_ref())
            .config
            .sandbox;
        (sandbox.profile_explicit.head && sandbox.profile.head != Off)
            || (sandbox.profile_explicit.worker && sandbox.profile.worker != Off)
    })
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
        Blocker::Launcher => (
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
    );
    if blocker != Blocker::Shell {
        return vec![blocked];
    }
    vec![
        blocked
            .with_setup_step(SetupStepId::new(POWERSHELL_STEP).expect("valid built-in setup step"))
            .expect("valid built-in finding"),
        super::finding(
            "sandbox.commands_blocked_command",
            Severity::Warning,
            "Run this: `winget install --id Microsoft.PowerShell --source winget`",
            Vec::new(),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_shell_comes_with_its_command_and_setup_step() {
        let found = findings(Blocker::Shell);
        let texts: Vec<_> = found.iter().map(Finding::summary).collect();
        assert_eq!(
            texts,
            [
                "Fonsos can't run commands on this computer yet. They need PowerShell 7.",
                "Run this: `winget install --id Microsoft.PowerShell --source winget`",
            ]
        );
        assert_eq!(found[0].setup_step().unwrap().to_string(), POWERSHELL_STEP);
        for blocker in [Blocker::Windows, Blocker::Launcher] {
            let found = findings(blocker);
            assert_eq!(found.len(), 1);
            assert!(found[0].setup_step().is_none(), "{blocker:?}");
            assert!(found[0].summary().len() <= 200, "{blocker:?}");
        }
    }

    #[test]
    fn only_a_chosen_level_refuses_commands() {
        assert!(!level_chosen(None));
        assert!(!level_chosen(Some("{}")));
        assert!(!level_chosen(Some(
            r#"{"sandbox":{"profile":{"head":"off","worker":"off"}}}"#
        )));
        for level in [
            r#"{"sandbox":{"profile":{"head":"credentials"}}}"#,
            r#"{"sandbox":{"profile":{"head":"off","worker":"strict"}}}"#,
            r#"{"harnesses":{"opencode":{"sandbox":{"profile":{"head":"strict"}}}}}"#,
        ] {
            assert!(level_chosen(Some(level)), "{level}");
        }
    }
}
