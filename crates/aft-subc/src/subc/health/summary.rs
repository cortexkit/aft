use super::{storage_disk, DataStoreFailedRoots, HealthDiagnosticRollup, HealthReport};
use crate::data_layer::status::MeaningOff;

/// In display order: an interrupted operation outranks a stale health check,
/// and an actual degradation outranks a notice on an otherwise healthy report.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::subc) enum Reason {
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
            Self::DiskFull => "The disk is full. Code Tools works, but its search may miss the newest changes until there's space again.",
            Self::WatchGap => "Code Tools may have missed a message about a command. The command isn't affected; check its output directly.",
            Self::WatchGapUnconfirmed => "Code Tools is checking whether it missed a message about a running command. There's nothing to do.",
            Self::BusUnavailable => "Code Tools can't deliver some results of background commands at the moment. Files and commands work. It goes on trying by itself.",
            Self::SavedFolderMoved => "Code Tools no longer keeps the index of a saved folder up to date, because the folder leads somewhere else now. Other folders can still be indexed.",
            Self::IndexNeedsUpdate => "A project's index was made by a newer version of Code Tools. Files and commands work. Update this one: `ck upgrade`",
            Self::IndexFailed => "Code Tools couldn't update its index for a project. Files and commands work; searches there may be slower or miss the newest changes.",
            Self::CortexKitTooOld => "Some parts of Code Tools need a newer CortexKit. Files, search and commands work. Update it: `ck upgrade`",
            Self::TextIndexOutage => "Code Tools hasn't got its text index ready for over an hour. Files and commands work; searches may be slower or find less.",
            Self::MeaningIndexOutage => "Code Tools hasn't got search by meaning ready for over an hour. Files and commands work; searches may be slower or find less.",
            Self::CallGraphOutage => "Code Tools hasn't got its call graph ready for over an hour. Files and commands work; lookups of which functions call one another may be incomplete.",
            Self::LowDiskSpace => "Little space is left on the disk where Code Tools keeps its data. This has not stopped Code Tools from working.",
            Self::FirstHealthCheck => "Code Tools works, but its first health check isn't ready. Look again in a few minutes.",
            Self::BusyHealthCheck => "Code Tools works, but is too busy to check itself. Look again in a few minutes.",
            Self::SettingsFileUnread => "Code Tools can't use its settings file, so it works with the standard settings and may apply stricter limits. See why: `ck health aft --verbose`",
            Self::SettingsEntriesSkipped => "Code Tools leaves out some settings in its file because it can't use them. The rest works. See which ones: `ck health aft --verbose`",
            Self::GitHubBotsUnavailable => "Agents can't write on GitHub as your bot at the moment, because Service Connections can't confirm the bot. Other Code Tools features are unaffected.",
            Self::SettingsApprovalPending => "New settings for Code Tools wait for your approval. Until then it works with the ones you approved last.",
            Self::MeaningNeedsModel => "Search by meaning is off because its model isn't installed (1.2 GB). Text search works. Download it: `ck synapse models download qwen3-embedding-0.6b`",
            Self::MeaningUnsupportedGraphics => "Search by meaning is off because this computer's graphics can't run it. Text search works.",
            Self::MeaningNeedsEngine => "Search by meaning is off because the Local AI Engine isn't installed. Text search works. Install it: `ck setup synapse`",
            Self::PreparingIndexes => "Code Tools is preparing indexes for your projects. You can keep using its tools meanwhile.",
        }
    }
}

pub(super) fn pick(reasons: impl IntoIterator<Item = Option<Reason>>) -> Option<Reason> {
    reasons.into_iter().flatten().min()
}

pub(super) fn rollup(
    disk_full: bool,
    standing_refused: bool,
    store: &DataStoreFailedRoots,
    outages: &[super::index_planes::IndexPlaneOutage],
    too_busy: bool,
    meaning_off: Option<MeaningOff>,
    warming: bool,
) -> Option<Reason> {
    pick([
        disk_full.then_some(Reason::DiskFull),
        standing_refused.then_some(Reason::SavedFolderMoved),
        store.needs_newer_reader.then_some(Reason::IndexNeedsUpdate),
        (store.count != 0).then_some(Reason::IndexFailed),
        outages
            .iter()
            .filter_map(|outage| match outage.plane {
                "trigram" => Some(Reason::TextIndexOutage),
                "semantic" => Some(Reason::MeaningIndexOutage),
                "callgraph" => Some(Reason::CallGraphOutage),
                _ => None,
            })
            .min(),
        too_busy.then_some(Reason::BusyHealthCheck),
        meaning_off.map(|off| match off {
            MeaningOff::NoModel => Reason::MeaningNeedsModel,
            MeaningOff::UnusableGraphics => Reason::MeaningUnsupportedGraphics,
            MeaningOff::EngineNotInstalled => Reason::MeaningNeedsEngine,
        }),
        warming.then_some(Reason::PreparingIndexes),
    ])
}

pub(super) fn finish(
    report: &mut HealthReport,
    rollup: &HealthDiagnosticRollup,
    gap_health: &serde_json::Value,
    scheduler_degraded: bool,
    indexing: bool,
    dependency: Option<Reason>,
    settings: Option<&super::super::settings::Session>,
) {
    let settings = super::super::settings::note_health(report, settings);
    report.summary = current_reason(
        rollup,
        gap_health,
        scheduler_degraded,
        indexing,
        dependency,
        settings,
        aft_github::gh_shim::live_owners::bot_writes_unavailable(),
    )
    .map(|reason| reason.text().to_owned());
}

fn current_reason(
    rollup: &HealthDiagnosticRollup,
    gap_health: &serde_json::Value,
    scheduler_degraded: bool,
    indexing: bool,
    dependency: Option<Reason>,
    settings: Option<Reason>,
    github_bots_unavailable: bool,
) -> Option<Reason> {
    pick([
        rollup.summary_reason,
        (gap_health["status"] != "ok").then(|| {
            if gap_health["reason"] == "watch_gap_persistence_unconfirmed" {
                Reason::WatchGapUnconfirmed
            } else {
                Reason::WatchGap
            }
        }),
        scheduler_degraded.then_some(Reason::BusyHealthCheck),
        indexing.then_some(Reason::PreparingIndexes),
        dependency,
        rollup
            .storage_disk
            .iter()
            .any(|disk| matches!(disk.state, storage_disk::State::Low(_)))
            .then_some(Reason::LowDiskSpace),
        settings,
        github_bots_unavailable.then_some(Reason::GitHubBotsUnavailable),
    ])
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
