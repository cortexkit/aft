use cortexkit_causes::{
    Cause, CauseList, Group, StaticCauseDefinition as Definition, StaticCauseList,
    StaticValueSpec as Spec, Value, ValueType,
};

pub fn cause_list() -> CauseList {
    HEALTH_CAUSES
        .to_list()
        .with_causes(super::super::app_causes::DEFINITIONS.iter().map(Into::into))
        .with_phrases(super::super::card_words::definitions())
}

pub fn low_disk_space(free: u64) -> Cause {
    make(LOW_DISK_SPACE).with_value(
        "free",
        Value::size(free.min(cortexkit_causes::MAX_SAFE_INTEGER)),
    )
}

pub fn database_damaged() -> Cause {
    make(DATABASE_DAMAGED)
}

pub fn index_from_newer_version() -> Cause {
    make(INDEX_NEEDS_UPDATE)
}

pub(crate) fn make(definition: Definition) -> Cause {
    Cause::new(definition.code, definition.group)
}

pub(super) fn definition(reason: super::summary::Reason) -> Definition {
    use super::summary::Reason;
    match reason {
        Reason::DatabaseDamaged => DATABASE_DAMAGED,
        Reason::DatabasePartDamaged => DATABASE_PART_DAMAGED,
        Reason::DiskFull => DISK_FULL,
        Reason::WatchGap => WATCH_GAP,
        Reason::WatchGapUnconfirmed => WATCH_GAP_UNCONFIRMED,
        Reason::BusUnavailable => BUS_UNAVAILABLE,
        Reason::SavedFolderMoved => SAVED_FOLDER_MOVED,
        Reason::IndexNeedsUpdate => INDEX_NEEDS_UPDATE,
        Reason::IndexFailed => INDEX_FAILED,
        Reason::CortexKitTooOld => CORTEX_KIT_TOO_OLD,
        Reason::TextIndexOutage => TEXT_INDEX_OUTAGE,
        Reason::MeaningIndexOutage => MEANING_INDEX_OUTAGE,
        Reason::CallGraphOutage => CALL_GRAPH_OUTAGE,
        Reason::LowDiskSpace => LOW_DISK_SPACE,
        Reason::FirstHealthCheck => FIRST_HEALTH_CHECK,
        Reason::BusyHealthCheck => BUSY_HEALTH_CHECK,
        Reason::SettingsFileUnread => SETTINGS_FILE_UNREAD,
        Reason::SettingsEntriesSkipped => SETTINGS_ENTRIES_SKIPPED,
        Reason::GitHubBotsUnavailable => GIT_HUB_BOTS_UNAVAILABLE,
        Reason::SettingsApprovalPending => SETTINGS_APPROVAL_PENDING,
        Reason::MeaningNeedsModel => MEANING_NEEDS_MODEL,
        Reason::MeaningUnsupportedGraphics => MEANING_UNSUPPORTED_GRAPHICS,
        Reason::MeaningNeedsEngine => MEANING_NEEDS_ENGINE,
        Reason::PreparingIndexes => PREPARING_INDEXES,
    }
}

pub(super) const HEALTH_CAUSES: StaticCauseList = StaticCauseList::new(
    "aft",
    &[
        DATABASE_DAMAGED,
        DATABASE_PART_DAMAGED,
        DISK_FULL,
        WATCH_GAP,
        WATCH_GAP_UNCONFIRMED,
        BUS_UNAVAILABLE,
        SAVED_FOLDER_MOVED,
        INDEX_NEEDS_UPDATE,
        INDEX_FAILED,
        CORTEX_KIT_TOO_OLD,
        TEXT_INDEX_OUTAGE,
        MEANING_INDEX_OUTAGE,
        CALL_GRAPH_OUTAGE,
        LOW_DISK_SPACE,
        FIRST_HEALTH_CHECK,
        BUSY_HEALTH_CHECK,
        SETTINGS_FILE_UNREAD,
        SETTINGS_ENTRIES_SKIPPED,
        GIT_HUB_BOTS_UNAVAILABLE,
        SETTINGS_APPROVAL_PENDING,
        MEANING_NEEDS_MODEL,
        MEANING_UNSUPPORTED_GRAPHICS,
        MEANING_NEEDS_ENGINE,
        PREPARING_INDEXES,
        STARTING,
        SERVICE_SETUP_UNFINISHED,
        FIRST_SETTINGS_WAIT_FOR_APPROVAL,
        SETTINGS_DISAGREE,
        DATA_FOLDER_UNUSABLE,
        TOOLS_NOT_READY,
    ],
);

const DATABASE_DAMAGED: Definition = Definition::new(
    "database_damaged",
    Group::DISK,
    "The database of Agent Foundational Toolkit is damaged, so it cannot edit files or run commands. Its doctor says what to do.",
);
const DATABASE_PART_DAMAGED: Definition = Definition::new(
    "database_part_damaged",
    Group::DISK,
    "Part of the database of Agent Foundational Toolkit is damaged, so some edits or commands may be refused. Its doctor says what to do.",
);
const DISK_FULL: Definition = Definition::new(
    "search_paused_disk_full",
    Group::DISK,
    "The disk is full; search can miss the newest changes until space is freed.",
);
const WATCH_GAP: Definition = Definition::new(
    "command_message_missed",
    Group::DEFECT,
    "A command message may have been missed. Check the command’s output directly.",
);
const WATCH_GAP_UNCONFIRMED: Definition = Definition::new(
    "command_message_check",
    Group::WAIT,
    "Agent Foundational Toolkit is checking for a missed command message. No action is needed.",
);
const BUS_UNAVAILABLE: Definition = Definition::new(
    "command_results_delayed",
    Group::CONNECTION,
    "Some background command results cannot be delivered yet. Agent Foundational Toolkit keeps trying.",
);
const SAVED_FOLDER_MOVED: Definition = Definition::new(
    "saved_folder_moved",
    Group::NOT_FOUND,
    "A saved folder now points elsewhere, so its index is no longer updated.",
);
const INDEX_NEEDS_UPDATE: Definition = Definition::new(
    "index_from_newer_version",
    Group::UPDATE,
    "An index was made by a newer version of Agent Foundational Toolkit. Update Agent Foundational Toolkit.",
);
const INDEX_FAILED: Definition = Definition::new("index_update_failed", Group::DEFECT, "Agent Foundational Toolkit couldn’t update its indexes for this many projects. Searches can be slower or miss newer changes.").with_values(&[Spec::new("projects", ValueType::Count)]);
pub(in crate::subc) const CORTEX_KIT_TOO_OLD: Definition = Definition::new(
    "service_too_old",
    Group::UPDATE,
    "Some parts of Agent Foundational Toolkit need a newer CortexKit. Update CortexKit.",
);
const TEXT_INDEX_OUTAGE: Definition = Definition::new(
    "text_index_late",
    Group::DEFECT,
    "The text index has not been ready for over an hour. Searches can be slower or find less.",
);
const MEANING_INDEX_OUTAGE: Definition = Definition::new(
    "meaning_index_late",
    Group::DEFECT,
    "Search by meaning has not been ready for over an hour. Searches can be slower or find less.",
);
const CALL_GRAPH_OUTAGE: Definition = Definition::new(
    "call_graph_late",
    Group::DEFECT,
    "The call graph has not been ready for over an hour. Function lookups can be incomplete.",
);
const LOW_DISK_SPACE: Definition = Definition::new(
    "disk_almost_full",
    Group::DISK,
    "Little space is left on the disk that holds Agent Foundational Toolkit data. Free some space.",
)
.with_values(&[Spec::new("free", ValueType::Size)]);
const FIRST_HEALTH_CHECK: Definition = Definition::new(
    "first_check_pending",
    Group::WAIT,
    "The first health check is not ready yet. Look again in a few minutes.",
);
const BUSY_HEALTH_CHECK: Definition = Definition::new(
    "too_busy_to_check",
    Group::WAIT,
    "Agent Foundational Toolkit is too busy to check itself. Look again in a few minutes.",
);
const SETTINGS_FILE_UNREAD: Definition = Definition::new(
    "settings_file_unusable",
    Group::SETTINGS,
    "Agent Foundational Toolkit cannot use the settings file and is using standard settings. Check the file.",
);
const SETTINGS_ENTRIES_SKIPPED: Definition = Definition::new(
    "settings_skipped",
    Group::SETTINGS,
    "Agent Foundational Toolkit cannot use some settings. Correct or remove those settings.",
)
.with_values(&[Spec::new("settings", ValueType::Names)]);
const GIT_HUB_BOTS_UNAVAILABLE: Definition = Definition::new(
    "github_bot_unconfirmed",
    Group::CONNECTION,
    "Service Connections cannot confirm your GitHub bot. Agents cannot write as that bot yet.",
);
const SETTINGS_APPROVAL_PENDING: Definition = Definition::new(
    "settings_wait_for_approval",
    Group::SETTINGS,
    "New settings are waiting for approval. Agent Foundational Toolkit still uses the approved settings.",
);
const MEANING_NEEDS_MODEL: Definition = Definition::new(
    "meaning_model_missing",
    Group::NOT_FOUND,
    "Search by meaning needs its model installed. Text search still works.",
)
.with_values(&[
    Spec::new("download", ValueType::Size),
    Spec::thing("model", "model"),
]);
const MEANING_UNSUPPORTED_GRAPHICS: Definition = Definition::new(
    "meaning_graphics_unsupported",
    Group::OTHER,
    "This computer’s graphics cannot run search by meaning. Text search still works.",
);
const MEANING_NEEDS_ENGINE: Definition = Definition::new(
    "meaning_engine_missing",
    Group::NOT_FOUND,
    "Search by meaning needs the Local AI Engine installed. Text search still works.",
)
.with_values(&[Spec::thing("module", "module")]);
const PREPARING_INDEXES: Definition = Definition::new(
    "indexes_preparing",
    Group::WAIT,
    "Agent Foundational Toolkit is preparing indexes. Its tools can still be used.",
);
pub(crate) const STARTING: Definition = Definition::new(
    "starting",
    Group::WAIT,
    "Agent Foundational Toolkit is starting and its tools are not ready.",
);
pub(crate) const SERVICE_SETUP_UNFINISHED: Definition = Definition::new(
    "service_setup_unfinished",
    Group::CONNECTION,
    "Setup between Agent Foundational Toolkit and CortexKit has not finished. Agent Foundational Toolkit keeps trying.",
);
pub(crate) const FIRST_SETTINGS_WAIT_FOR_APPROVAL: Definition = Definition::new(
    "first_settings_wait_for_approval",
    Group::SETTINGS,
    "Agent Foundational Toolkit cannot start until its settings are approved.",
);
pub(crate) const SETTINGS_DISAGREE: Definition = Definition::new("settings_disagree", Group::SETTINGS, "Agent Foundational Toolkit and CortexKit do not agree about the settings. Check the settings and update CortexKit.");
pub(crate) const DATA_FOLDER_UNUSABLE: Definition = Definition::new(
    "data_folder_unusable",
    Group::DISK,
    "Agent Foundational Toolkit cannot use its data folder. Check that the disk is available and writable.",
);
pub(crate) const TOOLS_NOT_READY: Definition = Definition::new("tools_not_ready", Group::DEFECT, "Agent Foundational Toolkit could not get its tools ready. Restart CortexKit and run its doctor if the problem persists.");
