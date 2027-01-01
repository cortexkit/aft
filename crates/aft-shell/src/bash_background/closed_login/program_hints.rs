use super::{
    places::diagnostic_path, stayed_open, Enforced, MissedLogin, PersistedTask, NOTICE, WAY_OUT,
};
use aft_db::asked_programs::{self, PROGRAMS};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// A snapshot of the paths prepared for the launcher's extra program floor.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ProgramFloor(BTreeMap<PathBuf, BTreeSet<Target>>);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Target {
    program: String,
    kind: ProgramTargetKind,
    present: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub(crate) enum ProgramTargetKind {
    Login,
    Socket,
    SocketDirectory,
}

impl ProgramTargetKind {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn description(self) -> &'static str {
        match self {
            Self::Login => "program login or VM key",
            _ => "service socket",
        }
    }

    fn socket(self) -> bool {
        self != Self::Login
    }
}

impl ProgramFloor {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn add(&mut self, program: &str, kind: ProgramTargetKind, path: &Path) {
        // PathBuf's persisted form requires UTF-8, as does a path in the reply.
        if path.to_str().is_none() {
            return;
        }
        let present = (kind.socket()
            || asked_programs::lookup(program)
                .is_some_and(|entry| !entry.program.failure_hints.is_empty()))
            && path.exists();
        self.0.entry(path.into()).or_default().insert(Target {
            program: program.into(),
            kind,
            present,
        });
    }

    fn closed_targets<'a>(
        &'a self,
        path: &'a Path,
        project: &'a Path,
        enforced: &'a Enforced,
    ) -> impl Iterator<Item = &'a Target> {
        path.ancestors().flat_map(move |prefix| {
            self.0
                .get(prefix)
                .into_iter()
                .flatten()
                .filter(move |target| match target.kind {
                    ProgramTargetKind::Login => !stayed_open(path, enforced),
                    ProgramTargetKind::Socket => {
                        prefix == path
                            && (cfg!(target_os = "macos")
                                || (target.present && enforced.mounts == Some(true))
                                || !path.starts_with(project))
                    }
                    ProgramTargetKind::SocketDirectory => {
                        prefix != path && target.present && enforced.mounts == Some(true)
                    }
                })
        })
    }
}

/// Inputs for classifying a visible command line that did not call a shim.
/// Only the decision, not its arguments or environment, is persisted.
pub(crate) struct DoorHints {
    #[cfg(unix)]
    pub(crate) active: BTreeSet<String>,
    #[cfg(unix)]
    pub(crate) policies: BTreeMap<String, crate::config::SandboxProgramPolicy>,
    #[cfg(unix)]
    pub(crate) environment: crate::sandbox_spawn::ChildEnvironment,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AtLaunchPrograms {
    floor: ProgramFloor,
    calls: BTreeMap<String, bool>,
    other_calls: BTreeSet<String>,
}

impl AtLaunchPrograms {
    #[cfg(unix)]
    pub(super) fn new<'a>(
        floor: ProgramFloor,
        metadata: &PersistedTask,
        env: &std::collections::HashMap<String, String>,
        door: Option<&DoorHints>,
        launch_denies: impl Fn(&Path) -> bool,
        commands: impl Iterator<Item = &'a crate::bash_permissions::scan_report::Command>,
    ) -> Self {
        let asks = |entry: asked_programs::ProgramEntry, args: &[&str]| {
            use aft_db::asked_programs::LoginDecision;
            use std::ffi::OsStr;
            let Some(door) = door else { return false };
            let name = entry.invocation.name;
            if !door.active.contains(name)
                || !crate::local_secret::program_door::should_ask(name, args, &door.policies)
            {
                return false;
            }
            let cwd = &metadata.workdir;
            let home = door
                .environment
                .get(OsStr::new("HOME"))
                .map(PathBuf::from)
                .unwrap_or_else(aft_base::read_deny::home_folder);
            matches!(
                entry.login_decision(
                    args,
                    env.keys().filter_map(|name| Some((
                        name.as_str(),
                        Some(door.environment.get(OsStr::new(name))?.as_os_str())
                    ))),
                    cwd,
                    cfg!(target_os = "macos"),
                    |path| {
                        let closed = |path: &Path| {
                            launch_denies(path)
                                || path.ancestors().any(|parent| floor.0.contains_key(parent))
                        };
                        path.exists()
                            && (closed(path)
                                || std::fs::canonicalize(path).is_ok_and(|path| closed(&path)))
                    },
                    |place| place.locations().any(|location| location
                        .paths(&home, cwd, |key| {
                            door.environment.get(OsStr::new(key)).cloned()
                        })
                        .iter()
                        .any(|path| match path.metadata() {
                            Ok(_) => true,
                            Err(error) => error.kind() != std::io::ErrorKind::NotFound,
                        })),
                ),
                LoginDecision::Ask | LoginDecision::AskWithPointers
            )
        };
        let mut calls = BTreeMap::new();
        for command in commands {
            let Some((Some(name), args)) = command.argv.as_deref().and_then(<[_]>::split_first)
            else {
                continue;
            };
            let Some(entry) = name.rsplit('/').next().and_then(asked_programs::lookup) else {
                continue;
            };
            let args = args
                .iter()
                .map(|arg| arg.as_deref())
                .collect::<Option<Vec<_>>>();
            let ask = args.is_some_and(|args| asks(entry, &args));
            calls
                .entry(entry.invocation.name.to_owned())
                .and_modify(|previous| *previous &= ask)
                .or_insert(ask);
        }
        // A diagnostic can identify a program called by an opaque script. Only
        // rows that ask regardless of subcommand can qualify without argv.
        let other_calls = door
            .into_iter()
            .flat_map(|door| &door.active)
            .filter_map(|name| asked_programs::lookup(name))
            .filter(|entry| {
                matches!(entry.invocation.calls, asked_programs::CallRule::All) && asks(*entry, &[])
            })
            .map(|entry| entry.invocation.name.to_owned())
            .collect();
        Self {
            floor,
            calls,
            other_calls,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(super) fn inside(&mut self, name: &str) {
        self.calls.insert(name.into(), false);
    }

    pub(super) fn asks_by_name(&self, name: &str) -> bool {
        self.calls.get(name) == Some(&true)
    }

    pub(super) fn find(
        &self,
        metadata: &PersistedTask,
        lines: &[String],
        enforced: &Enforced,
        escape_advice: super::EscapeAdvice,
    ) -> Option<MissedLogin> {
        let project = metadata
            .project_root
            .as_deref()
            .unwrap_or(&metadata.workdir);
        let mut evidence = BTreeSet::new();
        let rows_with_messages: Vec<_> = PROGRAMS
            .iter()
            .filter(|row| !row.failure_hints.is_empty())
            .collect();
        for line in lines {
            let paths = diagnostic_path(line)
                .into_iter()
                .chain(absolute_paths(line));
            for path in paths {
                let path = Path::new(path);
                if path.is_absolute() {
                    evidence.extend(
                        self.floor
                            .closed_targets(path, project, enforced)
                            .map(|target| (target.program.as_str(), target.kind.socket())),
                    );
                }
            }
            for row in &rows_with_messages {
                if !row.failure_hints.iter().any(|text| line.contains(text)) {
                    continue;
                }
                let name = row.primary.name;
                let socket = !row.service_places.is_empty();
                let has_closed_place = self.floor.0.keys().any(|path| {
                    self.floor
                        .closed_targets(path, project, enforced)
                        .any(|target| {
                            target.program == name
                                && target.kind.socket() == socket
                                && target.present
                        })
                });
                if has_closed_place {
                    evidence.insert((name, socket));
                }
            }
        }

        // A command may consume another row's login or daemon. Attribute it
        // to the visible invocation only if the table ties it to that place.
        let visible: BTreeSet<_> = self
            .calls
            .keys()
            .filter(|name| {
                evidence
                    .iter()
                    .any(|(owner, socket)| uses(name, owner, *socket))
            })
            .collect();
        let (program, kind) = match visible.len() {
            1 => {
                let name = visible.into_iter().next()?;
                if evidence
                    .iter()
                    .any(|(owner, socket)| !uses(name, owner, *socket))
                {
                    return None;
                }
                (
                    name.as_str(),
                    evidence
                        .iter()
                        .any(|(owner, socket)| *socket && uses(name, owner, true)),
                )
            }
            0 => {
                let &(owner, _) = evidence.first()?;
                if evidence.iter().any(|(other, _)| *other != owner) {
                    return None;
                }
                (owner, evidence.contains(&(owner, true)))
            }
            _ => return None,
        };
        let by_name = self
            .calls
            .get(program)
            .copied()
            .unwrap_or_else(|| self.other_calls.contains(program));
        Some(MissedLogin::ProgramFloor {
            floor_program: program.into(),
            socket: kind,
            by_name,
            escape_advice,
        })
    }
}

fn uses(name: &str, owner: &str, socket: bool) -> bool {
    let Some(entry) = asked_programs::lookup(name) else {
        return false;
    };
    entry.program.primary.name == owner
        || if socket {
            asked_programs::lookup(owner)
                .is_some_and(|other| other.program.service_places == entry.program.service_places)
        } else {
            entry.program.uses_logins.contains(&owner)
        }
}

fn absolute_paths(line: &str) -> impl Iterator<Item = &str> {
    // moby/moby client/errors.go adds a sentence-ending dot after a host.
    let daemon_host = line
        .split_once("Cannot connect to the Docker daemon at ")
        .and_then(|(_, host)| host.strip_suffix(". Is the docker daemon running?"));
    let tokens = line.split(|c: char| c.is_whitespace() || "\"'`‘’<>()[]{}".contains(c));
    let quoted = ['\'', '"'].into_iter().flat_map(move |quote| {
        line.split(quote)
            .enumerate()
            .filter_map(|(i, part)| (i % 2 == 1).then_some(part))
    });
    tokens.chain(quoted).chain(daemon_host).filter_map(|token| {
        let token = token.strip_prefix("unix://").unwrap_or(token);
        token
            .starts_with('/')
            .then(|| token.trim_end_matches([':', ',', ';']))
    })
}

pub(in crate::bash_background) fn start_by_name(program: &str) -> String {
    format!("Start `{program}` by its name, without a path: the person is asked, and only it runs outside.")
}

pub(super) fn notice(
    program: &str,
    socket: bool,
    by_name: bool,
    advice: super::EscapeAdvice,
) -> String {
    if socket {
        let service = match program {
            "docker" | "docker-compose" => "Docker",
            "podman" => "Podman",
            "nerdctl" => "containerd",
            "colima" => "Colima",
            "orb" => "OrbStack",
            "limactl" => "Lima",
            "prlctl" => "Parallels",
            "multipass" => "Multipass",
            "virsh" => "libvirt",
            _ => program,
        };
        let line = format!("{service} is closed to commands in the sandbox.");
        return if by_name {
            let line = format!("{line} {}", start_by_name(program));
            if advice.has_argument() {
                format!("{line} If another program talks to {service} itself, ask for the whole command with `escape_sandbox`.")
            } else {
                advice.explain(line, "")
            }
        } else {
            advice.explain(line, "Ask for the whole command with `escape_sandbox`.")
        };
    }
    if by_name {
        return format!(
            "The login of `{program}` is closed to commands in the sandbox. {}",
            start_by_name(program)
        );
    }
    advice.explain(NOTICE.replace("{program}", program), WAY_OUT)
}
