//! Tells the person when commands run in the weaker Linux sandbox because
//! bubblewrap is missing, too old, or not allowed to work, and when saved keys
//! stay closed.

use super::causes;
use aft_base::config::{SandboxConfig, SandboxMode};
use aft_base::program_memory::{ProgramMemory, PROTECT_COMMAND};
use cortexkit_doctor::{Evidence, EvidenceValue, Finding, SetupStepId, Severity};

/// Makes bubblewrap work on Ubuntu 24.04 and newer. One line for bash, zsh and
/// fish alike.
const UBUNTU_COMMAND: &str = r#"sudo sh -c "apt install bubblewrap apparmor-profiles && cd /etc/apparmor.d && cp /usr/share/apparmor/extra-profiles/bwrap-userns-restrict . && apparmor_parser -r bwrap-userns-restrict""#;

/// CortexKit's setup knows these names and offers each step with a title and
/// commands of its own. It asks this check again afterwards, so a finding
/// carries a name only where the step helps. This one installs bubblewrap, on
/// the systems with `apt` or `dnf`.
const BUBBLEWRAP_STEP: &str = "aft.bubblewrap";
/// Does what [`PROTECT_COMMAND`] does.
const SAVED_KEYS_STEP: &str = "aft.saved_keys";

fn with_step(finding: Finding, step: &str) -> Finding {
    finding
        .with_setup_step(SetupStepId::new(step).expect("valid built-in setup step"))
        .expect("valid built-in finding")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Problem {
    Missing,
    Blocked,
    TooOld,
}

/// What the launcher's support answer says about this computer's sandbox.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Probe {
    /// Landlock itself cannot be enforced, so no worker command runs.
    landlock_unavailable: bool,
    /// `None` when bubblewrap works, or failed in a way AFT has no advice for.
    bubblewrap: Option<Problem>,
    /// Without bubblewrap, commands reach only the local sockets that AFT lists.
    socket_list: bool,
}

/// The findings for this computer. Nothing is run when the sandbox is off.
#[cfg(target_os = "linux")]
pub(super) fn check(config_home: Option<&std::path::Path>) -> Vec<Finding> {
    let settings = config_home.and_then(|home| {
        let file = std::fs::File::open(home.join("cortexkit/aft.jsonc")).ok()?;
        aft_base::subc_config::read_bounded_config(file, 1024 * 1024).ok()
    });
    let mut found = findings(settings.as_deref(), || probe().unwrap_or_default(), system);
    found.extend(saved_keys_closed(ProgramMemory::read()));
    found
}

/// Commands with a saved key are refused where another program could read the
/// key in AFT's memory, whatever the sandbox setting is.
fn saved_keys_closed(memory: ProgramMemory) -> Vec<Finding> {
    let (cause, code, command, definition) = match memory {
        ProgramMemory::Protected => return Vec::new(),
        ProgramMemory::Open => (
            "because Linux lets programs read each other's memory here.",
            "program_memory_open",
            Some(PROTECT_COMMAND),
            causes::SAVED_KEYS_NEED_MEMORY_PROTECTION,
        ),
        ProgramMemory::NoProtection => (
            "because this Linux system can't keep programs from reading each other's memory.",
            "program_memory_unprotected",
            None,
            causes::SAVED_KEYS_MEMORY_UNSUPPORTED,
        ),
    };
    let reason = Evidence::new("reason", EvidenceValue::Code(code.to_owned()));
    let mut closed = super::finding(
        "sandbox.saved_keys_closed",
        Severity::Warning,
        format!("Fonsos can't use saved keys on this computer, {cause}"),
        reason.into_iter().collect(),
        causes::make(definition),
    );
    if command.is_some() {
        closed = with_step(closed, SAVED_KEYS_STEP);
    }
    let mut found = vec![closed];
    found.extend(command.map(|command| {
        super::finding(
            "sandbox.saved_keys_command",
            Severity::Warning,
            format!("Run this: `{command}`"),
            Vec::new(),
            causes::make(definition),
        )
    }));
    found
}

fn findings(
    settings: Option<&str>,
    probe: impl FnOnce() -> Probe,
    system: impl FnOnce() -> System,
) -> Vec<Finding> {
    let sandbox = sandbox_settings(settings);
    let worker_active = sandbox.profile.worker != SandboxMode::Off;
    let head_active = !sandbox.profile_explicit.head || sandbox.profile.head != SandboxMode::Off;
    if !worker_active && !head_active {
        return Vec::new();
    }
    let probe = probe();
    let mut found = Vec::new();
    if probe.landlock_unavailable {
        if worker_active {
            found.push(landlock_unavailable_finding());
        }
        if head_active {
            found.push(head_landlock_finding(sandbox.profile_explicit.head));
        }
    }
    if let Some(problem) = probe.bubblewrap {
        found.extend(describe(problem, system(), probe.socket_list));
    }
    found
}

fn head_landlock_finding(explicit: bool) -> Finding {
    let (id, summary, cause) = if explicit {
        (
            "sandbox.head_landlock_unavailable",
            "Main agents can't run commands at the chosen sandbox level. AFT's sandbox needs Linux 5.13 or newer with Landlock switched on.",            causes::HEAD_LANDLOCK_UNAVAILABLE,
        )
    } else {
        (
            "sandbox.head_default_off",
            "Main agents' commands run without a sandbox because Landlock isn't available. AFT's sandbox needs Linux 5.13 or newer with Landlock switched on.",            causes::HEAD_SANDBOX_NEEDS_LANDLOCK,
        )
    };
    let reason = Evidence::new("reason", EvidenceValue::Code("landlock_unavailable".into()));
    super::finding(
        id,
        Severity::Warning,
        summary,
        reason.into_iter().collect(),
        causes::make(cause),
    )
}

/// Landlock missing stops every worker command, so its warning stands before
/// bubblewrap's. Bubblewrap doesn't replace Landlock: the launcher applies
/// Landlock inside bubblewrap too.
fn landlock_unavailable_finding() -> Finding {
    let reason = Evidence::new(
        "reason",
        EvidenceValue::Code("landlock_unavailable".to_owned()),
    );
    super::finding(
        "sandbox.landlock_unavailable",
        Severity::Warning,
        "Workers can't run commands on this computer. AFT's sandbox needs Linux 5.13 or newer with Landlock switched on.",
        reason.into_iter().collect(),
        causes::make(causes::LANDLOCK_UNAVAILABLE),
    )
}

/// What the advice depends on besides the problem itself.
#[derive(Clone, Copy, Default)]
struct System {
    /// An Ubuntu whose own rule keeps bubblewrap from working.
    restricted_ubuntu: bool,
    /// How this Linux installs bubblewrap, if AFT knows its package manager.
    install: Option<&'static str>,
}

fn sandbox_settings(settings: Option<&str>) -> SandboxConfig {
    let tiers: Vec<_> = settings
        .map(|doc| aft_base::config_resolve::ConfigTier {
            tier: "user".into(),
            source: "aft.jsonc".into(),
            doc: doc.into(),
        })
        .into_iter()
        .collect();
    aft_base::config_resolve::resolve_config_for_maintenance(
        &tiers,
        Some(&aft_base::harness::Harness::Runner),
    )
    .config
    .sandbox
}

/// What a command can do without bubblewrap where it reaches every local socket.
const OPEN: &str = "A command can start programs outside its limits. So it can also reach your saved keys and passwords, and CortexKit's own files.";
/// The same where it reaches only the sockets that AFT lists.
const LISTED: &str = "Commands can still change most of your files and read CortexKit's own files. Docker, your SSH agent and other programs outside the project don't work in them.";

/// The doctor protocol allows 200 characters and one line for each finding, so the text
/// is split at its sentences, in reading order. All parts are warnings, because
/// `ck doctor` only counts findings of a lower severity. It also ends each text
/// with a full stop, which the backticks keep apart from a command.
fn describe(problem: Problem, system: System, socket_list: bool) -> Vec<Finding> {
    let command = match problem {
        Problem::TooOld => None,
        _ if system.restricted_ubuntu => Some(UBUNTU_COMMAND),
        Problem::Missing => system.install,
        Problem::Blocked => None,
    };
    const WEAKER: &str = "Fonsos' commands are less protected on this computer.";
    let (cause, advice, code) = match problem {
        Problem::Missing => (
            "The program `bubblewrap` is missing.",
            // On such an Ubuntu the package alone doesn't help.
            (!system.restricted_ubuntu)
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
            None,
            "bubblewrap_too_old",
        ),
    };
    let summary = [Some(WEAKER), Some(cause), advice]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    let reason = Evidence::new("reason", EvidenceValue::Code(code.to_owned()));
    let definition = match (problem, system.restricted_ubuntu) {
        (Problem::Missing | Problem::Blocked, true) => causes::BUBBLEWRAP_NEEDS_UBUNTU_SETUP,
        (Problem::Missing, false) => causes::BUBBLEWRAP_MISSING,
        (Problem::Blocked, false) => causes::BUBBLEWRAP_BLOCKED,
        (Problem::TooOld, _) => causes::BUBBLEWRAP_NEEDS_UPDATE,
    };
    let mut weaker = super::finding(
        "sandbox.weaker",
        Severity::Warning,
        summary,
        reason.into_iter().collect(),
        causes::make(definition),
    );
    if command.is_some_and(|command| {
        ["sudo apt ", "sudo dnf ", "sudo sh "]
            .iter()
            .any(|known| command.starts_with(known))
    }) {
        weaker = with_step(weaker, BUBBLEWRAP_STEP);
    }
    let mut findings = vec![
        weaker,
        super::finding(
            "sandbox.weaker_effect",
            Severity::Warning,
            if socket_list { LISTED } else { OPEN },
            Vec::new(),
            causes::make(if socket_list {
                causes::SANDBOX_SOCKETS_RESTRICTED
            } else {
                causes::SANDBOX_SOCKETS_OPEN
            }),
        ),
    ];
    if problem == Problem::TooOld {
        // Right after the cause, but on its own: a finding's text ends at 200
        // characters, and together they are longer.
        findings.insert(
            1,
            super::finding(
                "sandbox.weaker_advice",
                Severity::Warning,
                "A later main version of this Linux system should bring a newer one. Until then, you can use CortexKit as it is.",
                Vec::new(),
                causes::make(definition),
            ),
        );
    }
    if let Some(command) = command {
        let command_definition = match command {
            "sudo apt install bubblewrap" => causes::BUBBLEWRAP_INSTALL_APT,
            "sudo dnf install bubblewrap" => causes::BUBBLEWRAP_INSTALL_DNF,
            _ => definition,
        };
        findings.push(super::finding(
            "sandbox.weaker_command",
            Severity::Warning,
            format!("Run this: `{command}`"),
            Vec::new(),
            causes::make(command_definition),
        ));
    }
    findings
}

/// Ask the sandbox launcher itself, in a process of its own. The quick doctor
/// check has 10 seconds for everything.
#[cfg(target_os = "linux")]
fn probe() -> Option<Probe> {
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

/// `None` when the answer isn't a Linux support answer.
fn parse_support(json: &str) -> Option<Probe> {
    let support: serde_json::Value = serde_json::from_str(json).ok()?;
    let bubblewrap = match support["bubblewrap"].as_str()? {
        "missing" => Some(Problem::Missing),
        "blocked" => Some(Problem::Blocked),
        "too_old" => Some(Problem::TooOld),
        _ => None,
    };
    let landlock_unavailable = support["landlock_abi"].as_str() == Some("unsupported");
    // A launcher whose answer has no such entry has no list either.
    let socket_list = support.get("local_sockets_refused_call") == Some(&serde_json::Value::Null);
    Some(Probe {
        landlock_unavailable,
        bubblewrap,
        socket_list,
    })
}

#[cfg(target_os = "linux")]
fn system() -> System {
    let read = |path| std::fs::read_to_string(path).unwrap_or_default();
    let os_release = read("/etc/os-release");
    System {
        restricted_ubuntu: restricted_ubuntu(
            &os_release,
            &read("/proc/sys/kernel/apparmor_restrict_unprivileged_userns"),
        ),
        install: install_command(&os_release),
    }
}

/// The command for this Linux or, for one that isn't in the list, for the first
/// one that it names as its base.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn install_command(os_release: &str) -> Option<&'static str> {
    let value = |key: &str| {
        os_release
            .lines()
            .filter_map(|line| line.trim().split_once('='))
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.trim_matches(['"', '\'']))
            .unwrap_or_default()
    };
    value("ID")
        .split_whitespace()
        .chain(value("ID_LIKE").split_whitespace())
        .find_map(|id| match id {
            "debian" | "ubuntu" => Some("sudo apt install bubblewrap"),
            "fedora" | "rhel" | "centos" => Some("sudo dnf install bubblewrap"),
            "suse" | "opensuse" => Some("sudo zypper install bubblewrap"),
            "arch" => Some("sudo pacman -S bubblewrap"),
            "alpine" => Some("sudo apk add bubblewrap"),
            _ => None,
        })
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

    const EFFECT: &str = "A command can start programs outside its limits. So it can also reach your saved keys and passwords, and CortexKit's own files.";

    fn ubuntu(restricted_ubuntu: bool) -> System {
        System {
            restricted_ubuntu,
            install: None,
        }
    }

    fn probe_of(landlock_unavailable: bool, bubblewrap: Option<Problem>) -> Probe {
        Probe {
            landlock_unavailable,
            bubblewrap,
            socket_list: false,
        }
    }

    fn found(problem: Problem, system: System) -> Vec<(String, String)> {
        findings(None, || probe_of(false, Some(problem)), || system)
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
            expected.push((
                "sandbox.weaker_command",
                "Run this: `sudo sh -c \"apt install bubblewrap apparmor-profiles && cd /etc/apparmor.d && cp /usr/share/apparmor/extra-profiles/bwrap-userns-restrict . && apparmor_parser -r bwrap-userns-restrict\"`",
            ));
        }
        expected
            .into_iter()
            .map(|(id, text)| (id.to_owned(), text.to_owned()))
            .collect()
    }

    #[test]
    fn each_case_has_its_approved_text() {
        for (problem, restricted, warning, commands) in [
            (Problem::Missing, false, "Fonsos' commands are less protected on this computer. The program `bubblewrap` is missing. Install the package `bubblewrap` and run `ck doctor` again.", false),
            (Problem::Missing, true, "Fonsos' commands are less protected on this computer. The program `bubblewrap` is missing.", true),
            (Problem::Blocked, false, "Fonsos' commands are less protected on this computer. Linux doesn't let the program `bubblewrap` work here.", false),
            (Problem::Blocked, true, "Fonsos' commands are less protected on this computer. Linux doesn't let the program `bubblewrap` work here.", true),
            (Problem::TooOld, false, "Fonsos' commands are less protected on this computer. The program `bubblewrap` here is too old.", false),
            (Problem::TooOld, true, "Fonsos' commands are less protected on this computer. The program `bubblewrap` here is too old.", false),
        ] {
            let mut expected = expected(warning, commands);
            if problem == Problem::TooOld {
                let advice = "A later main version of this Linux system should bring a newer one. Until then, you can use CortexKit as it is.";
                expected.insert(1, ("sandbox.weaker_advice".to_owned(), advice.to_owned()));
            }
            assert_eq!(
                found(problem, ubuntu(restricted)),
                expected,
                "{problem:?} ubuntu={restricted}"
            );
        }
        assert!(findings(None, || probe_of(false, None), || ubuntu(true)).is_empty());
    }

    #[test]
    fn saved_keys_stay_closed_with_the_way_out() {
        let texts = |memory| {
            saved_keys_closed(memory)
                .iter()
                .map(|finding| finding.summary().to_owned())
                .collect::<Vec<_>>()
        };
        let steps = |memory| {
            saved_keys_closed(memory)
                .iter()
                .filter_map(|finding| Some(finding.setup_step()?.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(steps(ProgramMemory::Open), ["aft.saved_keys"]);
        assert!(steps(ProgramMemory::NoProtection).is_empty());
        assert!(texts(ProgramMemory::Protected).is_empty());
        assert_eq!(texts(ProgramMemory::Open), [
            "Fonsos can't use saved keys on this computer, because Linux lets programs read each other's memory here.",
            "Run this: `echo 'kernel.yama.ptrace_scope = 1' | sudo tee /etc/sysctl.d/60-cortexkit.conf && sudo sysctl -p /etc/sysctl.d/60-cortexkit.conf`",
        ]);
        assert_eq!(texts(ProgramMemory::NoProtection), [
            "Fonsos can't use saved keys on this computer, because this Linux system can't keep programs from reading each other's memory.",
        ]);
    }

    #[test]
    fn setup_offers_the_step_only_where_it_helps() {
        let step = |problem, restricted_ubuntu, install| {
            let system = System {
                restricted_ubuntu,
                install,
            };
            let found = findings(None, || probe_of(false, Some(problem)), || system);
            let steps: Vec<_> = found.iter().filter_map(Finding::setup_step).collect();
            assert!(steps
                .iter()
                .all(|step| step.to_string() == "aft.bubblewrap"));
            assert_eq!(steps.is_empty(), found[0].setup_step().is_none());
            !steps.is_empty()
        };
        let apt = Some("sudo apt install bubblewrap");
        for (problem, ubuntu, install, offered) in [
            (Problem::Missing, true, apt, true),
            (Problem::Blocked, true, apt, true),
            (Problem::Missing, false, apt, true),
            (
                Problem::Missing,
                false,
                Some("sudo dnf install bubblewrap"),
                true,
            ),
            // Setup has no commands for these systems.
            (
                Problem::Missing,
                false,
                Some("sudo pacman -S bubblewrap"),
                false,
            ),
            (Problem::Missing, false, None, false),
            // Installing it doesn't help.
            (Problem::Blocked, false, apt, false),
            (Problem::TooOld, true, apt, false),
        ] {
            assert_eq!(
                step(problem, ubuntu, install),
                offered,
                "{problem:?} {ubuntu} {install:?}"
            );
        }
    }

    #[test]
    fn landlock_unavailable_warns_first_and_alongside_bubblewrap() {
        const TEXT: &str = "Workers can't run commands on this computer. AFT's sandbox needs Linux 5.13 or newer with Landlock switched on.";
        const HEAD: &str = "Main agents' commands run without a sandbox because Landlock isn't available. AFT's sandbox needs Linux 5.13 or newer with Landlock switched on.";
        let pairs = |probe: Probe| {
            findings(None, || probe, || ubuntu(false))
                .into_iter()
                .map(|finding| {
                    assert_eq!(finding.severity(), Severity::Warning);
                    (finding.id().to_string(), finding.summary().to_owned())
                })
                .collect::<Vec<_>>()
        };

        assert_eq!(
            pairs(probe_of(true, None)),
            vec![
                ("sandbox.landlock_unavailable".to_owned(), TEXT.to_owned()),
                ("sandbox.head_default_off".to_owned(), HEAD.to_owned()),
            ]
        );
        let alone = findings(None, || probe_of(true, None), System::default);
        assert_eq!(alone[0].evidence()[0].name(), "reason");
        assert_eq!(
            alone[0].evidence()[0].value(),
            &EvidenceValue::Code("landlock_unavailable".to_owned())
        );

        // Absent when Landlock is available, whether or not bubblewrap is.
        for bubblewrap in [None, Some(Problem::Missing)] {
            let without = findings(None, || probe_of(false, bubblewrap), || ubuntu(false));
            assert!(without.iter().all(|finding| finding.id().as_str()
                != "sandbox.landlock_unavailable"
                && finding.summary() != TEXT));
        }

        // Both warnings stand, Landlock's first.
        let mut both = vec![
            ("sandbox.landlock_unavailable".to_owned(), TEXT.to_owned()),
            ("sandbox.head_default_off".to_owned(), HEAD.to_owned()),
        ];
        both.extend(expected(
            "Fonsos' commands are less protected on this computer. The program `bubblewrap` is missing. Install the package `bubblewrap` and run `ck doctor` again.",
            false,
        ));
        assert_eq!(pairs(probe_of(true, Some(Problem::Missing))), both);
    }

    #[test]
    fn landlock_unavailable_distinguishes_head_default_from_a_chosen_level() {
        for (profile, id) in [
            (r#"{"worker":"off"}"#, "sandbox.head_default_off"),
            (
                r#"{"worker":"off","head":"credentials"}"#,
                "sandbox.head_landlock_unavailable",
            ),
        ] {
            let settings = format!(r#"{{"sandbox":{{"profile":{profile}}}}}"#);
            let found = findings(Some(&settings), || probe_of(true, None), System::default);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].id().as_str(), id);
        }
    }

    #[test]
    fn the_warning_names_its_reason_code() {
        for (problem, code) in [
            (Problem::Missing, "bubblewrap_missing"),
            (Problem::Blocked, "user_namespaces_blocked"),
            (Problem::TooOld, "bubblewrap_too_old"),
        ] {
            let findings = describe(problem, System::default(), false);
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
                findings(
                    on,
                    || probe_of(false, Some(Problem::Missing)),
                    System::default
                )
                .len(),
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
            for (abi, landlock_unavailable) in [("V7", false), ("V6", false), ("unsupported", true)]
            {
                let json =
                    serde_json::json!({ "bubblewrap": state, "landlock_abi": abi }).to_string();
                assert_eq!(
                    parse_support(&json),
                    Some(probe_of(landlock_unavailable, problem))
                );
            }
        }
        for (refused, socket_list) in [
            (serde_json::Value::Null, true),
            ("pidfd_getfd".into(), false),
        ] {
            let json = serde_json::json!({
                "bubblewrap": "missing", "landlock_abi": "V7",
                "local_sockets_refused_call": refused,
            });
            let probe = parse_support(&json.to_string()).unwrap();
            assert_eq!(probe.socket_list, socket_list);
            let effect = &describe(Problem::Missing, System::default(), probe.socket_list)[1];
            let listed = "Commands can still change most of your files and read CortexKit's own files. Docker, your SSH agent and other programs outside the project don't work in them.";
            assert_eq!(effect.summary(), if socket_list { listed } else { EFFECT });
        }
        assert_eq!(parse_support("not json"), None);
        assert_eq!(parse_support("{}"), None);
    }

    #[test]
    fn a_missing_program_comes_with_the_command_of_this_linux() {
        for (os_release, command) in [
            ("ID=debian\n", Some("sudo apt install bubblewrap")),
            (
                "ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n",
                Some("sudo apt install bubblewrap"),
            ),
            (
                "ID=\"rocky\"\nID_LIKE=\"rhel centos fedora\"\n",
                Some("sudo dnf install bubblewrap"),
            ),
            (
                "ID=\"rhel\"\nID_LIKE=\"fedora\"\n",
                Some("sudo dnf install bubblewrap"),
            ),
            (
                "ID=\"opensuse-leap\"\nID_LIKE=\"suse opensuse\"\n",
                Some("sudo zypper install bubblewrap"),
            ),
            ("ID=arch\n", Some("sudo pacman -S bubblewrap")),
            ("ID=nixos\n", None),
            ("", None),
        ] {
            assert_eq!(install_command(os_release), command, "{os_release}");
        }
        let system = System {
            restricted_ubuntu: false,
            install: Some("sudo dnf install bubblewrap"),
        };
        let texts = |problem| found(problem, system);
        assert_eq!(
            texts(Problem::Missing).last().unwrap(),
            &(
                "sandbox.weaker_command".to_owned(),
                "Run this: `sudo dnf install bubblewrap`".to_owned()
            )
        );
        // It is there already in the other cases.
        assert_eq!(texts(Problem::Blocked).len(), 2);
        assert!(texts(Problem::TooOld)
            .iter()
            .all(|(id, _)| id != "sandbox.weaker_command"));
    }

    #[test]
    fn the_command_is_only_for_an_ubuntu_with_the_rule() {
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
