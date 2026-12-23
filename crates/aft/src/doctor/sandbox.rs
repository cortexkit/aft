//! Tells the person when commands run in the weaker Linux sandbox because
//! bubblewrap is missing, too old, or not allowed to work.

use cortexkit_doctor::{Evidence, EvidenceValue, Finding, Severity};

/// The commands that make bubblewrap work on Ubuntu 24.04 and newer.
const UBUNTU_COMMANDS: [&str; 3] = [
    "sudo apt install bubblewrap apparmor-profiles",
    "sudo install -m 644 /usr/share/apparmor/extra-profiles/bwrap-userns-restrict /etc/apparmor.d/",
    "sudo apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Problem {
    Missing,
    Blocked,
    TooOld,
}

/// The findings for this computer. Nothing is run when the sandbox is off.
#[cfg(target_os = "linux")]
pub(super) fn check(config_home: Option<&std::path::Path>) -> Vec<Finding> {
    let settings = config_home.and_then(|home| {
        let file = std::fs::File::open(home.join("cortexkit/aft.jsonc")).ok()?;
        aft_base::subc_config::read_bounded_config(file, 1024 * 1024).ok()
    });
    findings(settings.as_deref(), probe, ubuntu_restricts_namespaces)
}

fn findings(
    settings: Option<&str>,
    probe: impl FnOnce() -> Option<Problem>,
    ubuntu_restricts: impl FnOnce() -> bool,
) -> Vec<Finding> {
    if sandbox_is_off(settings) {
        return Vec::new();
    }
    match probe() {
        Some(problem) => describe(problem, problem != Problem::TooOld && ubuntu_restricts()),
        None => Vec::new(),
    }
}

fn sandbox_is_off(settings: Option<&str>) -> bool {
    use aft_base::config::SandboxMode::Off;
    let tiers: Vec<_> = settings
        .map(|doc| aft_base::config_resolve::ConfigTier {
            tier: "user".into(),
            source: "aft.jsonc".into(),
            doc: doc.into(),
        })
        .into_iter()
        .collect();
    let profile = aft_base::config_resolve::resolve_config_for_maintenance(&tiers, None)
        .config
        .sandbox
        .profile;
    profile.head == Off && profile.worker == Off
}

/// doctor/v1 allows 200 characters and one line for each finding, so the text
/// is split at its sentences, in reading order. All parts are warnings, because
/// `ck doctor` only counts findings of a lower severity. It also ends each text
/// with a full stop, which the backticks keep apart from a command.
fn describe(problem: Problem, ubuntu_commands: bool) -> Vec<Finding> {
    const WEAKER: &str = "Fonsos' commands are less protected on this computer.";
    let (cause, advice, code) = match problem {
        Problem::Missing => (
            "The program `bubblewrap` is missing.",
            // On such an Ubuntu the package alone doesn't help.
            (!ubuntu_commands)
                .then_some("Install the package `bubblewrap` and run `ck doctor` again."),
            "bubblewrap_missing",
        ),
        Problem::Blocked => (
            "Linux doesn't let the program `bubblewrap` work here.",
            None,
            "user_namespaces_blocked",
        ),
        Problem::TooOld => (
            "The program `bubblewrap` here is too old.",
            Some("A newer Linux version, for example Ubuntu 24.04, brings a newer `bubblewrap`."),
            "bubblewrap_too_old",
        ),
    };
    let summary = [Some(WEAKER), Some(cause), advice]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let reason = Evidence::new("reason", EvidenceValue::Code(code.to_owned()));
    let mut findings = vec![
        super::finding(
            "sandbox.weaker",
            Severity::Warning,
            summary,
            reason.into_iter().collect(),
        ),
        super::finding(
            "sandbox.weaker_effect",
            Severity::Warning,
            "Keys and passwords in files stay closed, but a command can use your SSH or GPG agent, and a worker's command can change CortexKit's own files.",
            Vec::new(),
        ),
    ];
    if ubuntu_commands {
        for (index, command) in UBUNTU_COMMANDS.into_iter().enumerate() {
            let lead = if index == 0 {
                "Run these commands, then `ck doctor` again: "
            } else {
                ""
            };
            findings.push(super::finding(
                &format!("sandbox.weaker_command_{}", index + 1),
                Severity::Warning,
                format!("{lead}`{command}`"),
                Vec::new(),
            ));
        }
    }
    findings
}

/// Ask the sandbox launcher itself, in a process of its own. The quick doctor
/// check has 10 seconds for everything.
#[cfg(target_os = "linux")]
fn probe() -> Option<Problem> {
    const LIMIT: std::time::Duration = std::time::Duration::from_secs(4);
    let mut command = std::process::Command::new(std::env::current_exe().ok()?);
    command.args(["sandbox-launch", "--support"]);
    let output = aft::format::capture_bounded_command(
        command,
        "aft sandbox-launch --support",
        std::time::Instant::now() + LIMIT,
        || false,
        64 * 1024,
        true,
    )
    .ok()?;
    parse_support(&output.stdout)
}

/// `None` when bubblewrap works, and when it failed in a way for which AFT has
/// no advice.
fn parse_support(json: &str) -> Option<Problem> {
    let support: serde_json::Value = serde_json::from_str(json).ok()?;
    match support["bubblewrap"].as_str()? {
        "missing" => Some(Problem::Missing),
        "blocked" => Some(Problem::Blocked),
        "too_old" => Some(Problem::TooOld),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn ubuntu_restricts_namespaces() -> bool {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    restricted_ubuntu(
        &read("/etc/os-release"),
        &read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns"),
    )
}

/// Whether this is an Ubuntu whose own rule keeps bubblewrap from working. Older
/// versions lack the rule, and their packages lack the file that lifts it.
fn restricted_ubuntu(os_release: &str, restriction: &str) -> bool {
    os_release
        .lines()
        .any(|line| line.trim().replace('"', "") == "ID=ubuntu")
        && restriction.trim() == "1"
}

#[cfg(test)]
mod tests {
    use super::*;

    const EFFECT: &str = "Keys and passwords in files stay closed, but a command can use your SSH or GPG agent, and a worker's command can change CortexKit's own files.";

    fn found(problem: Problem, ubuntu: bool) -> Vec<(String, String)> {
        findings(None, || Some(problem), || ubuntu)
            .iter()
            .map(|finding| {
                assert_eq!(finding.severity(), Severity::Warning);
                (finding.id().to_string(), finding.summary().to_owned())
            })
            .collect()
    }

    fn expected(warning: &str, ubuntu: bool) -> Vec<(String, String)> {
        let mut expected = vec![
            ("sandbox.weaker", warning),
            ("sandbox.weaker_effect", EFFECT),
        ];
        if ubuntu {
            expected.extend([
                (
                    "sandbox.weaker_command_1",
                    "Run these commands, then `ck doctor` again: `sudo apt install bubblewrap apparmor-profiles`",
                ),
                (
                    "sandbox.weaker_command_2",
                    "`sudo install -m 644 /usr/share/apparmor/extra-profiles/bwrap-userns-restrict /etc/apparmor.d/`",
                ),
                (
                    "sandbox.weaker_command_3",
                    "`sudo apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict`",
                ),
            ]);
        }
        expected
            .into_iter()
            .map(|(id, text)| (id.to_owned(), text.to_owned()))
            .collect()
    }

    #[test]
    fn each_case_has_its_approved_text() {
        for (problem, ubuntu, warning, commands) in [
            (Problem::Missing, false, "Fonsos' commands are less protected on this computer. The program `bubblewrap` is missing. Install the package `bubblewrap` and run `ck doctor` again.", false),
            (Problem::Missing, true, "Fonsos' commands are less protected on this computer. The program `bubblewrap` is missing.", true),
            (Problem::Blocked, false, "Fonsos' commands are less protected on this computer. Linux doesn't let the program `bubblewrap` work here.", false),
            (Problem::Blocked, true, "Fonsos' commands are less protected on this computer. Linux doesn't let the program `bubblewrap` work here.", true),
            (Problem::TooOld, false, "Fonsos' commands are less protected on this computer. The program `bubblewrap` here is too old. A newer Linux version, for example Ubuntu 24.04, brings a newer `bubblewrap`.", false),
            (Problem::TooOld, true, "Fonsos' commands are less protected on this computer. The program `bubblewrap` here is too old. A newer Linux version, for example Ubuntu 24.04, brings a newer `bubblewrap`.", false),
        ] {
            assert_eq!(
                found(problem, ubuntu),
                expected(warning, commands),
                "{problem:?} ubuntu={ubuntu}"
            );
        }
        assert!(findings(None, || None, || true).is_empty());
    }

    #[test]
    fn the_warning_names_its_reason_code() {
        for (problem, code) in [
            (Problem::Missing, "bubblewrap_missing"),
            (Problem::Blocked, "user_namespaces_blocked"),
            (Problem::TooOld, "bubblewrap_too_old"),
        ] {
            let findings = describe(problem, false);
            assert_eq!(findings[0].evidence()[0].name(), "reason");
            assert_eq!(
                findings[0].evidence()[0].value(),
                &EvidenceValue::Code(code.to_owned())
            );
        }
    }

    #[test]
    fn nothing_is_checked_or_reported_while_the_sandbox_is_off() {
        let off = r#"{"sandbox":{"profile":{"worker":"off","head":"off"}}}"#;
        assert!(findings(
            Some(off),
            || panic!("the check ran although the sandbox is off"),
            || panic!("the system was inspected although the sandbox is off"),
        )
        .is_empty());
        // One role is enough. Workers have a sandbox by default.
        for on in [
            None,
            Some("{}"),
            Some(r#"{"sandbox":{"profile":{"head":"off"}}}"#),
            Some(r#"{"sandbox":{"profile":{"worker":"off","head":"credentials"}}}"#),
        ] {
            assert_eq!(
                findings(on, || Some(Problem::Missing), || false).len(),
                2,
                "{on:?}"
            );
        }
    }

    #[test]
    fn the_launcher_answer_selects_the_case() {
        for (state, problem) in [
            ("missing", Some(Problem::Missing)),
            ("blocked", Some(Problem::Blocked)),
            ("too_old", Some(Problem::TooOld)),
            ("usable", None),
            ("failed", None),
        ] {
            let json = serde_json::json!({ "bubblewrap": state }).to_string();
            assert_eq!(parse_support(&json), problem);
        }
        assert_eq!(parse_support("not json"), None);
        assert_eq!(parse_support("{}"), None);
    }

    #[test]
    fn the_commands_are_only_for_an_ubuntu_with_the_rule() {
        let ubuntu = "PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nID=ubuntu\nID_LIKE=debian\n";
        assert!(restricted_ubuntu(ubuntu, "1\n"));
        assert!(restricted_ubuntu("ID=\"ubuntu\"\n", "1"));
        assert!(!restricted_ubuntu(ubuntu, "0\n"));
        assert!(!restricted_ubuntu(ubuntu, ""));
        assert!(!restricted_ubuntu("ID=debian\n", "1\n"));
        assert!(!restricted_ubuntu(
            "ID=mint\nID_LIKE=\"ubuntu debian\"\n",
            "1\n"
        ));
    }
}
