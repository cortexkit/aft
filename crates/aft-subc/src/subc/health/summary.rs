use super::{storage_disk, DataStoreFailedRoots, HealthDiagnosticRollup, HealthReport};
use crate::data_layer::status::MeaningOff;
use cortexkit_causes::{Causes, Value, MAX_CAUSES, MAX_SAFE_INTEGER};
use subc_protocol::session::HealthStatus;

/// In display order: an interrupted operation outranks a stale health check,
/// and an actual degradation outranks a notice on an otherwise healthy report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::subc) enum Reason {
    DatabaseDamaged,
    DatabasePartDamaged,
    DiskFull,
    WatchGap,
    WatchGapUnconfirmed,
    BusUnavailable,
    SavedFolderMoved,
    IndexNeedsUpdate,
    IndexFailed,
    CortexKitTooOld,
    TextIndexOutage,
    MeaningIndexOutage,
    CallGraphOutage,
    LowDiskSpace,
    FirstHealthCheck,
    BusyHealthCheck,
    SettingsFileUnread,
    SettingsEntriesSkipped,
    GitHubBotsUnavailable,
    SettingsApprovalPending,
    MeaningNeedsModel,
    MeaningUnsupportedGraphics,
    MeaningNeedsEngine,
    PreparingIndexes,
}

impl Reason {
    pub(in crate::subc) fn text(self) -> &'static str {
        match self {
            Self::DatabaseDamaged => crate::db::damage::SUMMARY,
            Self::DatabasePartDamaged => crate::db::damage::PART_SUMMARY,
            Self::DiskFull => "The disk is full. Agent Foundational Toolkit works, but its search may miss the newest changes until there's space again.",
            Self::WatchGap => "Agent Foundational Toolkit may have missed a message about a command. The command isn't affected; check its output directly.",
            Self::WatchGapUnconfirmed => "Agent Foundational Toolkit is checking whether it missed a message about a running command. There's nothing to do.",
            Self::BusUnavailable => "Agent Foundational Toolkit can't deliver some results of background commands at the moment. Files and commands work. It goes on trying by itself.",
            Self::SavedFolderMoved => "Agent Foundational Toolkit no longer keeps the index of a saved folder up to date, because the folder leads somewhere else now. Other folders can still be indexed.",
            Self::IndexNeedsUpdate => "A project's index was made by a newer version of Agent Foundational Toolkit. Files and commands work. Update this one: `ck upgrade`",
            Self::IndexFailed => "Agent Foundational Toolkit couldn't update its index for a project. Files and commands work; searches there may be slower or miss the newest changes.",
            Self::CortexKitTooOld => "Some parts of Agent Foundational Toolkit need a newer CortexKit. Files, search and commands work. Update it: `ck upgrade`",
            Self::TextIndexOutage => "Agent Foundational Toolkit hasn't got its text index ready for over an hour. Files and commands work; searches may be slower or find less.",
            Self::MeaningIndexOutage => "Agent Foundational Toolkit hasn't got search by meaning ready for over an hour. Files and commands work; searches may be slower or find less.",
            Self::CallGraphOutage => "Agent Foundational Toolkit hasn't got its call graph ready for over an hour. Files and commands work; lookups of which functions call one another may be incomplete.",
            Self::LowDiskSpace => "Little space is left on the disk where Agent Foundational Toolkit keeps its data. This has not stopped Agent Foundational Toolkit from working.",
            Self::FirstHealthCheck => "Agent Foundational Toolkit works, but its first health check isn't ready. Look again in a few minutes.",
            Self::BusyHealthCheck => "Agent Foundational Toolkit works, but is too busy to check itself. Look again in a few minutes.",
            Self::SettingsFileUnread => "Agent Foundational Toolkit can't use its settings file, so it works with the standard settings and may apply stricter limits. See why: `ck health aft --verbose`",
            Self::SettingsEntriesSkipped => "Agent Foundational Toolkit leaves out some settings in its file because it can't use them. The rest works. See which ones: `ck health aft --verbose`",
            Self::GitHubBotsUnavailable => "Agents can't write on GitHub as your bot at the moment, because Service Connections can't confirm the bot. Other Agent Foundational Toolkit features are unaffected.",
            Self::SettingsApprovalPending => "New settings for Agent Foundational Toolkit wait for your approval. Until then it works with the ones you approved last.",
            Self::MeaningNeedsModel => "Search by meaning is off because its model isn't installed (1.2 GB). Text search works. Download it: `ck synapse models download qwen3-embedding-0.6b`",
            Self::MeaningUnsupportedGraphics => "Search by meaning is off because this computer's graphics can't run it. Text search works.",
            Self::MeaningNeedsEngine => "Search by meaning is off because the Local AI Engine isn't installed. Text search works. Install it: `ck setup synapse`",
            Self::PreparingIndexes => "Agent Foundational Toolkit is preparing indexes for your projects. You can keep using its tools meanwhile.",
        }
    }
}

/// Damage outranks every other state, and stays until the next start looks
/// again. Only a database that can't be opened is `failing`: a new version that
/// answers so is not put in place of the running one, and with one bad page
/// AFT still works. The path goes into the detail,
/// which only operators see.
pub(super) fn apply_database_damage(
    app: &crate::context::App,
    report: &mut HealthReport,
) -> Option<Reason> {
    let damage = app.database_damage()?;
    let (status, reason, what) = if damage.opened {
        (
            HealthStatus::Degraded,
            Reason::DatabasePartDamaged,
            "Part of the database",
        )
    } else {
        (
            HealthStatus::Failing,
            Reason::DatabaseDamaged,
            "The database",
        )
    };
    report.status = status;
    let found = format!(
        "{what} {} is damaged ({}).",
        aft_base::windows_path::display_path_text(&damage.path),
        damage.error
    );
    report.detail = Some(match report.detail.take() {
        Some(detail) => format!("{found} {detail}"),
        None => found,
    });
    Some(reason)
}

fn pick(reasons: impl IntoIterator<Item = Reason>) -> Vec<Reason> {
    let mut reasons: Vec<_> = reasons.into_iter().collect();
    reasons.sort_unstable();
    reasons.dedup();
    reasons
}

pub(super) fn rollup(
    disk_full: bool,
    standing_refused: bool,
    store: &DataStoreFailedRoots,
    outages: &[super::index_planes::IndexPlaneOutage],
    too_busy: bool,
    meaning_off: Option<MeaningOff>,
    warming: bool,
) -> Vec<Reason> {
    let outages = outages.iter().filter_map(|outage| match outage.plane {
        "trigram" => Some(Reason::TextIndexOutage),
        "semantic" => Some(Reason::MeaningIndexOutage),
        "callgraph" => Some(Reason::CallGraphOutage),
        _ => None,
    });
    pick(
        [
            disk_full.then_some(Reason::DiskFull),
            standing_refused.then_some(Reason::SavedFolderMoved),
            store.needs_newer_reader.then_some(Reason::IndexNeedsUpdate),
            (store.count != 0).then_some(Reason::IndexFailed),
            too_busy.then_some(Reason::BusyHealthCheck),
            meaning_off.map(|off| match off {
                MeaningOff::NoModel => Reason::MeaningNeedsModel,
                MeaningOff::UnusableGraphics => Reason::MeaningUnsupportedGraphics,
                MeaningOff::EngineNotInstalled => Reason::MeaningNeedsEngine,
            }),
            warming.then_some(Reason::PreparingIndexes),
        ]
        .into_iter()
        .flatten()
        .chain(outages),
    )
}

pub(super) fn finish(
    report: &mut HealthReport,
    rollup: &HealthDiagnosticRollup,
    gap_health: &serde_json::Value,
    scheduler_degraded: bool,
    indexing: bool,
    dependencies: &[Reason],
    settings: Option<&super::super::settings::Session>,
) -> Option<Causes> {
    let settings_health = super::super::settings::note_health(report, settings);
    let reasons = current_reasons(
        rollup,
        gap_health,
        scheduler_degraded,
        indexing,
        dependencies,
        settings_health.reason,
        settings_health.approval_pending,
        aft_github::gh_shim::live_owners::bot_writes_unavailable(),
    );
    report.summary = reasons.first().map(|reason| reason.text().to_owned());
    let values = ReasonValues {
        projects: rollup.failed_projects as u64,
        free: low_disk_bytes(rollup).unwrap_or_default(),
        settings: settings_health
            .skipped
            .unwrap_or_else(|| Value::names(Vec::<String>::new(), 0)),
    };
    Causes::new(
        reasons
            .into_iter()
            .take(MAX_CAUSES)
            .map(|reason| reason.cause(&values))
            .collect(),
    )
    .ok()
}

struct ReasonValues {
    projects: u64,
    free: u64,
    settings: Value,
}

impl Reason {
    fn cause(self, values: &ReasonValues) -> cortexkit_causes::Cause {
        use super::causes;
        let cause = causes::make(causes::definition(self));
        match self {
            Self::IndexFailed => cause.with_value("projects", Value::count(values.projects)),
            Self::LowDiskSpace => causes::low_disk_space(values.free),
            Self::SettingsEntriesSkipped => cause.with_value("settings", values.settings.clone()),
            Self::MeaningNeedsModel => cause
                .with_value("model", Value::thing("qwen3-embedding-0.6b"))
                .with_value("download", Value::size(1_203_010_848)),
            Self::MeaningNeedsEngine => cause.with_value("module", Value::thing("synapse")),
            Self::DatabaseDamaged
            | Self::DatabasePartDamaged
            | Self::DiskFull
            | Self::WatchGap
            | Self::WatchGapUnconfirmed
            | Self::BusUnavailable
            | Self::SavedFolderMoved
            | Self::IndexNeedsUpdate
            | Self::CortexKitTooOld
            | Self::TextIndexOutage
            | Self::MeaningIndexOutage
            | Self::CallGraphOutage
            | Self::FirstHealthCheck
            | Self::BusyHealthCheck
            | Self::SettingsFileUnread
            | Self::GitHubBotsUnavailable
            | Self::SettingsApprovalPending
            | Self::MeaningUnsupportedGraphics
            | Self::PreparingIndexes => cause,
        }
    }
}

fn low_disk_bytes(rollup: &HealthDiagnosticRollup) -> Option<u64> {
    rollup
        .storage_disk
        .iter()
        .filter_map(|disk| match disk.state {
            storage_disk::State::Low(free) => Some(free.min(MAX_SAFE_INTEGER)),
            _ => None,
        })
        .min()
}

fn current_reasons(
    rollup: &HealthDiagnosticRollup,
    gap_health: &serde_json::Value,
    scheduler_degraded: bool,
    indexing: bool,
    dependencies: &[Reason],
    settings: Option<Reason>,
    approval_pending: bool,
    github_bots_unavailable: bool,
) -> Vec<Reason> {
    pick(
        [
            (gap_health["status"] != "ok").then(|| {
                if gap_health["reason"] == "watch_gap_persistence_unconfirmed" {
                    Reason::WatchGapUnconfirmed
                } else {
                    Reason::WatchGap
                }
            }),
            scheduler_degraded.then_some(Reason::BusyHealthCheck),
            indexing.then_some(Reason::PreparingIndexes),
            low_disk_bytes(rollup).map(|_| Reason::LowDiskSpace),
            settings,
            approval_pending.then_some(Reason::SettingsApprovalPending),
            github_bots_unavailable.then_some(Reason::GitHubBotsUnavailable),
        ]
        .into_iter()
        .flatten()
        .chain(dependencies.iter().copied())
        .chain(rollup.summary_reasons.iter().copied()),
    )
}

#[cfg(test)]
pub(in crate::subc) fn assert_valid_text(text: &str) {
    use subc_protocol::session::HEALTH_SUMMARY_MAX_CHARS;
    assert!(
        !text.trim().is_empty() && text.chars().count() <= HEALTH_SUMMARY_MAX_CHARS,
        "{text}"
    );
    assert!(
        !text.contains(['{', '[', '\u{2028}', '\u{2029}']) && !text.chars().any(char::is_control),
        "{text}"
    );
    if let Some((before, command)) = text.split_once('`') {
        assert!(!before.is_empty() && command.starts_with("ck "), "{text}");
        assert!(
            command
                .trim_end_matches(['.', '!', '?'])
                .strip_suffix('`')
                .is_some_and(|cmd| !cmd.contains('`')),
            "{text}"
        );
    }
}

#[cfg(test)]
mod tests;
