use super::program_hints::{AtLaunchPrograms, DoorHints};
use super::{stayed_open, Enforced, PersistedTask, SpawnPlan};
use crate::bash_permissions::{scan::written_path_targets, scan_report};
use aft_db::login_files::CredentialPlaces;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::bash_background) struct AtLaunch {
    home: PathBuf,
    targets: Vec<Target>,
    ssh_config: bool,
    supplied_ssh_files: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) programs: Option<AtLaunchPrograms>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Target {
    path: PathBuf,
    place: String,
}

#[cfg(test)]
impl AtLaunch {
    pub(in crate::bash_background) fn fixture(home: PathBuf, path: PathBuf, place: &str) -> Self {
        Self {
            home,
            targets: vec![Target {
                path,
                place: place.into(),
            }],
            ..Self::default()
        }
    }

    pub(in crate::bash_background) fn diagnostic_fixture(home: PathBuf) -> Self {
        Self {
            home,
            ..Self::default()
        }
    }
}

impl AtLaunch {
    pub(super) fn scan(
        metadata: &PersistedTask,
        plan: &SpawnPlan,
        env: &HashMap<String, String>,
        powershell: bool,
        door: Option<&DoorHints>,
    ) -> Self {
        let profile = plan.changed_files_read_profile();
        let home = aft_base::read_deny::home_folder();
        let project = project(metadata);
        let _shares = scan_report::network_share_scope(project);
        let shell = if powershell {
            scan_report::Shell::PowerShell
        } else {
            scan_report::Shell::Posix
        };
        let (report, mut paths) = scan_report::places_of(|| {
            scan_report::scan(
                &metadata.command,
                project,
                &metadata.workdir,
                shell,
                Duration::from_millis(250),
            )
        });
        let ssh_command = report.as_ref().is_some_and(|report| {
            report.commands.iter().any(|command| {
                let Some(Some(program)) = command.argv.as_ref().and_then(|argv| argv.first())
                else {
                    return false;
                };
                let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
                let name = name.to_ascii_lowercase();
                matches!(
                    name.strip_suffix(".exe").unwrap_or(&name),
                    "ssh" | "scp" | "sftp" | "rsync" | "git"
                )
            })
        });
        #[cfg(unix)]
        let programs = plan
            .prepared_task()
            .and_then(|task| task.program_floor())
            .map(|floor| {
                AtLaunchPrograms::new(
                    floor.clone(),
                    metadata,
                    env,
                    door,
                    |path| {
                        profile.is_some_and(|profile| {
                            profile.read_deny.iter().any(|deny| path.starts_with(deny))
                                || profile.socket_deny.iter().any(|deny| path == deny)
                        })
                    },
                    report.iter().flat_map(|report| &report.commands),
                )
            });
        #[cfg(not(unix))]
        let programs = {
            let _ = (env, door);
            None
        };
        let supplied_ssh_files = ssh_command
            && profile
                .and_then(|profile| profile.local_secret.as_ref())
                .is_some_and(|secret| !secret.read_only_files.is_empty());
        let ssh_config = ssh_command && !supplied_ssh_files && home.join(".ssh/config").is_file();
        paths.sort_unstable();
        paths.dedup();
        let targets = if paths.is_empty() || supplied_ssh_files {
            Vec::new()
        } else {
            let list = CredentialPlaces::load(&home, &[project.into(), metadata.workdir.clone()]);
            paths
                .into_iter()
                .filter_map(|path| {
                    let place = list.holding(&path)?.to_owned();
                    Some(Target { path, place })
                })
                .collect()
        };
        Self {
            home,
            targets,
            ssh_config,
            supplied_ssh_files,
            programs,
        }
    }

    pub(super) fn find(
        &self,
        metadata: &PersistedTask,
        lines: &[String],
        enforced: &Enforced,
        failed: bool,
    ) -> Option<String> {
        if self.supplied_ssh_files {
            return None;
        }
        if let Some(target) = self
            .targets
            .iter()
            .find(|target| !stayed_open(&target.path, enforced))
        {
            return Some(target.place.clone());
        }
        let project = project(metadata);
        let _shares = scan_report::network_share_scope(project);
        let places = std::cell::OnceCell::new();
        let from_output = lines
            .iter()
            .filter_map(|line| diagnostic_path(line))
            .find_map(|path| {
                let list = places.get_or_init(|| {
                    CredentialPlaces::load(&self.home, &[project.into(), metadata.workdir.clone()])
                });
                let targets = written_path_targets(path, Some(&metadata.workdir));
                targets.into_iter().find_map(|target| {
                    let place = list.holding(&target.path)?;
                    (!stayed_open(&target.path, enforced)).then(|| place.to_owned())
                })
            });
        from_output.or_else(|| {
            (failed
                && self.ssh_config
                && lines.iter().any(|line| missing_ssh_alias(line))
                && !stayed_open(&self.home.join(".ssh/config"), enforced))
            .then(|| "~/.ssh".to_owned())
        })
    }
}

fn project(metadata: &PersistedTask) -> &Path {
    metadata
        .project_root
        .as_deref()
        .unwrap_or(&metadata.workdir)
}

/// A path in the same diagnostic as the system's reason, not a path in an
/// ordinary line next to an unrelated error.
pub(super) fn diagnostic_path(line: &str) -> Option<&str> {
    for (reason, lower, errno, code) in [
        (
            "No such file or directory",
            "no such file or directory",
            "2",
            "ENOENT",
        ),
        ("Permission denied", "permission denied", "13", "EACCES"),
        (
            "Operation not permitted",
            "operation not permitted",
            "1",
            "EPERM",
        ),
    ] {
        let rust = line
            .strip_suffix(')')
            .and_then(|line| line.strip_suffix(errno))
            .and_then(|line| line.strip_suffix(" (os error "));
        for (text, ending) in [(Some(line), reason), (Some(line), lower), (rust, reason)] {
            if let Some(head) = text
                .and_then(|text| text.strip_suffix(ending))
                .and_then(|head| head.strip_suffix(": "))
            {
                return Some(path_at_end(head));
            }
        }
        if let Some(path) = line
            .split_once(reason)
            .and_then(|(_, tail)| tail.strip_prefix(": "))
        {
            return Some(path_at_end(path));
        }
        if let Some((op, path)) = line
            .strip_prefix("Error: ")
            .unwrap_or(line)
            .strip_prefix(code)
            .and_then(|line| line.strip_prefix(": "))
            .and_then(|line| line.strip_prefix(lower))
            .and_then(|line| line.strip_prefix(", "))
            .and_then(|line| line.split_once(' '))
        {
            if matches!(op, "open" | "scandir" | "stat" | "mkdir") {
                return path.strip_prefix('\'')?.strip_suffix('\'');
            }
        }
    }
    let (_, path) = line.split_once("cannot access ")?;
    QUOTES
        .iter()
        .find_map(|&(open, close)| path.trim().strip_prefix(open)?.strip_suffix(close))
}

fn path_at_end(text: &str) -> &str {
    let text = text.trim();
    quoted_path_at_end(text).unwrap_or_else(|| {
        let tail = text.rsplit_once(": ").map_or(text, |(_, tail)| tail);
        if tail.starts_with(['/', '~', '$', '\\']) || Path::new(tail).is_absolute() {
            tail
        } else {
            tail.split_once(" /").map_or_else(
                || tail.split_whitespace().last().unwrap_or(tail),
                |(_, path)| &tail[tail.len() - path.len() - 1..],
            )
        }
    })
}

fn quoted_path_at_end(text: &str) -> Option<&str> {
    QUOTES.iter().find_map(|&(open, close)| {
        text.strip_suffix(close)?
            .rsplit_once(open)
            .map(|(_, path)| path)
    })
}

const QUOTES: [(char, char); 4] = [('‘', '’'), ('\'', '\''), ('"', '"'), ('`', '\'')];

fn missing_ssh_alias(line: &str) -> bool {
    line.strip_prefix("ssh: ")
        .unwrap_or(line)
        .strip_prefix("Could not resolve hostname ")
        .map(|rest| rest.split_once(": ").map_or(rest, |(host, _)| host))
        .is_some_and(|host| {
            !host.is_empty() && !host.contains('.') && !host.chars().any(char::is_whitespace)
        })
}
