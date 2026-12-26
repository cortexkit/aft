use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use aft_base::lsp_install_state::InstallerStateWriter;
use aft_lsp_install::{
    github::GithubOutcome,
    npm_run::NpmOutcome,
    tables::{InstallSource, ServerSpec, SERVERS},
    validate::ValidatedInstall,
};
use chrono::{DateTime, TimeDelta, Utc};
use parking_lot::Mutex;

use crate::config::Config;

pub(super) type Server = &'static str;
pub(super) type At = DateTime<Utc>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Settings {
    pub auto: bool,
    pub grace_days: u64,
    versions: HashMap<String, String>,
    disabled: HashSet<String>,
}

impl From<&Config> for Settings {
    fn from(config: &Config) -> Self {
        Self {
            auto: config.lsp_auto_install,
            grace_days: config.lsp_grace_days,
            versions: config.lsp_versions.clone(),
            disabled: config.lsp_install_disabled.clone(),
        }
    }
}

impl Settings {
    pub fn enabled(&self, spec: &ServerSpec) -> bool {
        !self.disabled.contains(spec.id)
            && !(spec.id == "typescript-sdk" && self.disabled.contains("typescript"))
    }

    pub fn pin(&self, spec: &ServerSpec) -> Option<&str> {
        self.versions
            .get(spec.pin_key())
            .map(String::as_str)
            .filter(|pin| !pin.is_empty())
    }

    pub fn keeps_install(&self, spec: &ServerSpec, previous: &Self) -> bool {
        let pin = self.pin(spec);
        self.auto
            && self.enabled(spec)
            && pin == previous.pin(spec)
            // Pinned installs bypass the grace window. An unpinned install
            // must select its target again when the cutoff policy changes.
            && (pin.is_some() || self.grace_days == previous.grace_days)
    }

    fn allows(&self, spec: &ServerSpec, install: &ValidatedInstall) -> bool {
        match spec.source {
            InstallSource::Npm(npm) => {
                npm.installed_version_allowed(&install.version, self.pin(spec))
            }
            // A validated GitHub install remains usable if an attempt to apply
            // a different pin fails; the pin controls target selection.
            InstallSource::Github(_) => true,
        }
    }

    fn allows_while_busy(&self, spec: &ServerSpec, install: &ValidatedInstall) -> bool {
        match spec.source {
            InstallSource::Npm(_) => self.allows(spec, install),
            InstallSource::Github(_) => self.pin(spec).is_none_or(|pin| {
                pin.strip_prefix('v').unwrap_or(pin)
                    == install
                        .version
                        .strip_prefix('v')
                        .unwrap_or(&install.version)
            }),
        }
    }
}

pub(super) fn ordered() -> impl Iterator<Item = &'static ServerSpec> {
    SERVERS
        .iter()
        .filter(|spec| spec.id == "typescript-sdk")
        .chain(SERVERS.iter().filter(|spec| spec.id != "typescript-sdk"))
}

/// A withdrawal from an installer callback must be published before the disk
/// write starts. All other publications come from the coordinator loop.
pub(super) struct Publication {
    writer: Arc<InstallerStateWriter>,
    folders: Mutex<HashMap<Server, ValidatedInstall>>,
}

impl Publication {
    pub fn new(writer: Arc<InstallerStateWriter>) -> Self {
        Self {
            writer,
            folders: Mutex::default(),
        }
    }

    pub fn validated(&self, server: Server, install: Option<ValidatedInstall>) {
        let mut folders = self.folders.lock();
        if let Some(install) = install {
            folders.insert(server, install);
        } else {
            folders.remove(server);
        }
        self.publish_folders(&folders);
    }

    pub fn has_install(&self, server: Server) -> bool {
        self.folders.lock().contains_key(server)
    }

    pub fn busy(&self, spec: &ServerSpec, settings: &Settings) {
        let mut folders = self.folders.lock();
        if folders
            .get(spec.id)
            .is_some_and(|install| !settings.allows_while_busy(spec, install))
        {
            folders.remove(spec.id);
            self.publish_folders(&folders);
        }
    }

    pub fn settings_changed(&self, settings: &Settings) {
        let mut folders = self.folders.lock();
        for spec in ordered() {
            if folders
                .get(spec.id)
                .is_some_and(|install| !settings.allows(spec, install))
            {
                folders.remove(spec.id);
            }
        }
        self.publish_folders(&folders);
        let mut draft = self.writer.draft();
        draft.snapshot.auto_install_binaries = if settings.auto {
            SERVERS
                .iter()
                .filter(|spec| settings.enabled(spec))
                .map(|spec| spec.binary.to_owned())
                .collect()
        } else {
            HashSet::new()
        };
        draft.snapshot.disabled_install_binaries = SERVERS
            .iter()
            .filter(|spec| !settings.enabled(spec))
            .map(|spec| spec.binary.to_owned())
            .collect();
        draft.snapshot.path_first_binaries = SERVERS
            .iter()
            .filter(|spec| {
                matches!(spec.source, InstallSource::Github(_)) && settings.pin(spec).is_none()
            })
            .map(|spec| spec.binary.to_owned())
            .collect();
        assert!(self.writer.publish(draft));
    }

    pub fn inflight(&self, inflight: HashMap<PathBuf, HashSet<String>>) {
        let _folders = self.folders.lock();
        let mut draft = self.writer.draft();
        draft.snapshot.inflight_by_root = inflight;
        assert!(self.writer.publish(draft));
    }

    fn publish_folders(&self, folders: &HashMap<Server, ValidatedInstall>) {
        let mut draft = self.writer.draft();
        draft.snapshot.folders = ordered()
            .filter_map(|spec| folders.get(spec.id).map(|item| item.folder.clone()))
            .collect();
        draft.folder_digests = folders
            .iter()
            .map(|(server, item)| (server.to_string(), item.sha256.clone()))
            .collect();
        assert!(self.writer.publish(draft));
    }
}

#[derive(Default)]
pub(super) struct Attempts {
    // None is a pinned success: no recheck until the next generation.
    settled: HashMap<Server, Option<At>>,
    backoff: HashMap<Server, At>,
}

impl Attempts {
    pub fn due(&self, server: Server, now: At) -> bool {
        self.settled
            .get(server)
            .is_none_or(|due| due.is_some_and(|at| at <= now))
            && self.backoff.get(server).is_none_or(|at| *at <= now)
    }

    pub fn invalidate(&mut self, server: Server) {
        self.settled.remove(server);
    }

    pub fn record(&mut self, server: Server, outcome: &Outcome, now: At) {
        match outcome {
            Outcome::Success(at) => {
                self.settled.insert(server, *at);
                self.backoff.remove(server);
            }
            Outcome::Failed(at, _) => self.retry(server, *at, now),
            Outcome::Skipped(_) => self.retry(server, None, now),
            Outcome::Busy | Outcome::Cancelled | Outcome::TerminationUnconfirmed(_) => {
                self.invalidate(server);
            }
        }
    }

    fn retry(&mut self, server: Server, at: Option<At>, now: At) {
        self.invalidate(server);
        self.backoff
            .insert(server, at.unwrap_or_else(|| now + TimeDelta::hours(6)));
    }
}

pub(super) enum Outcome {
    Success(Option<At>),
    Failed(Option<At>, String),
    Skipped(String),
    TerminationUnconfirmed(&'static str),
    Busy,
    Cancelled,
}

impl From<io::Error> for Outcome {
    fn from(error: io::Error) -> Self {
        if error.kind() == io::ErrorKind::Interrupted {
            Self::Cancelled
        } else {
            Self::Failed(None, error.to_string())
        }
    }
}

impl From<NpmOutcome> for Outcome {
    fn from(outcome: NpmOutcome) -> Self {
        match outcome {
            NpmOutcome::Installed { recheck_at, .. } | NpmOutcome::Current { recheck_at } => {
                Self::Success(recheck_at)
            }
            NpmOutcome::Kept { recheck_at } => Self::Success(Some(recheck_at)),
            NpmOutcome::Failed { retry_at, reason } => Self::Failed(retry_at, reason),
            NpmOutcome::Skipped { reason } => Self::Skipped(reason),
            NpmOutcome::TerminationUnconfirmed { reason } => Self::TerminationUnconfirmed(reason),
            NpmOutcome::Busy => Self::Busy,
        }
    }
}

impl From<GithubOutcome> for Outcome {
    fn from(outcome: GithubOutcome) -> Self {
        match outcome {
            GithubOutcome::Installed { recheck_at, .. } | GithubOutcome::Current { recheck_at } => {
                Self::Success(recheck_at)
            }
            GithubOutcome::Kept { recheck_at } => Self::Success(Some(recheck_at)),
            GithubOutcome::Backoff { retry_at, reason } => Self::Failed(Some(retry_at), reason),
            GithubOutcome::Failed { retry_at, reason } => Self::Failed(retry_at, reason),
            GithubOutcome::Skipped { reason } => Self::Skipped(reason),
            GithubOutcome::Busy => Self::Busy,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_installer_success_and_backoff_have_independent_due_points() {
        let now = At::from_timestamp(1_750_000_000, 0).unwrap();
        let mut attempts = Attempts::default();
        let recheck = now + TimeDelta::days(7);
        let server = "typescript";
        attempts.record(server, &Outcome::Success(Some(recheck)), now);
        assert!(!attempts.due(server, recheck - TimeDelta::seconds(1)));
        assert!(attempts.due(server, recheck));

        attempts.record(server, &Outcome::Success(None), recheck);
        assert!(!attempts.due(server, recheck + TimeDelta::days(365)));
        attempts.invalidate(server);
        assert!(attempts.due(server, recheck));

        attempts.record(server, &Outcome::Failed(None, "npm failed".into()), now);
        attempts.invalidate(server);
        assert!(!attempts.due(server, now + TimeDelta::hours(5)));
        assert!(attempts.due(server, now + TimeDelta::hours(6)));

        let probe_retry = now + TimeDelta::minutes(5);
        attempts.record(
            server,
            &Outcome::Failed(Some(probe_retry), "cutoff probe failed".into()),
            now,
        );
        assert!(!attempts.due(server, probe_retry - TimeDelta::seconds(1)));
        assert!(attempts.due(server, probe_retry));
        attempts.record(server, &Outcome::Success(None), probe_retry);
        attempts.invalidate(server);
        assert!(
            attempts.due(server, probe_retry),
            "success clears the old backoff"
        );
    }
}
