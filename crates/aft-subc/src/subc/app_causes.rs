use cortexkit_causes::{
    Cause, Causes, Group, StaticCauseDefinition as Definition, StaticValueSpec as Spec, ValueType,
};
use subc_protocol::ErrorBody;

pub(super) fn with_error(mut error: ErrorBody, cause: Cause) -> ErrorBody {
    error.detail = Some(Causes::from(cause).add_to_detail(error.detail));
    error
}

pub(super) use super::health::causes::make;

pub(super) const DEFINITIONS: &[Definition] = &[
    STOP_NOT_ALLOWED_HERE,
    COMMAND_RECORD_GONE,
    COMMAND_STOP_UNCONFIRMED,
    COMMAND_LOOKUP_UNCONFIRMED,
    PERMISSION_GONE,
    CHAT_BUSY,
    UNDO_HISTORY_OF_ANOTHER_FONSO,
    UNDO_HISTORY_EXISTS,
    UNDO_HISTORY_UNCONFIRMED,
    PAGE_FILE_MISSING,
    PAGE_FILE_CLOSED,
    PAGE_FILE_UNCONFIRMED,
    PAGE_TOO_BIG,
];

pub(super) const STOP_NOT_ALLOWED_HERE: Definition = Definition::new(
    "stop_not_allowed_here",
    Group::PERMISSION,
    "This route can show commands but cannot stop them. Use a route that can stop commands.",
);
pub(super) const COMMAND_RECORD_GONE: Definition = Definition::new(
    "command_record_gone",
    Group::NOT_FOUND,
    "The command is not listed here. Refresh the list of commands.",
);
pub(super) const COMMAND_STOP_UNCONFIRMED: Definition = Definition::new(
    "command_stop_unconfirmed",
    Group::DEFECT,
    "Agent Foundational Toolkit could not confirm that the command stopped. Check its state before trying again.",
);
pub(super) const COMMAND_LOOKUP_UNCONFIRMED: Definition = Definition::new(
    "command_lookup_unconfirmed",
    Group::DEFECT,
    "Agent Foundational Toolkit could not find a live command to stop. Check the command’s state.",
);
pub(super) const PERMISSION_GONE: Definition = Definition::new(
    "permission_gone",
    Group::NOT_FOUND,
    "This saved permission is no longer listed. Refresh the list of permissions.",
);
pub(super) const CHAT_BUSY: Definition = Definition::new(
    "chat_busy",
    Group::WAIT,
    "Session history is busy; retry the copy.",
);
pub(super) const UNDO_HISTORY_OF_ANOTHER_FONSO: Definition = Definition::new(
    "undo_history_of_another_fonso",
    Group::PERMISSION,
    "The undo history cannot be copied across Fonso boundaries.",
);
pub(super) const UNDO_HISTORY_EXISTS: Definition = Definition::new(
    "undo_history_exists",
    Group::INPUT,
    "The target session already has history. Choose a session without undo history.",
);
pub(super) const UNDO_HISTORY_UNCONFIRMED: Definition = Definition::new(
    "undo_history_unconfirmed",
    Group::DEFECT,
    "Session history could not be copied. Check the destination before trying again.",
);
pub(super) const PAGE_FILE_MISSING: Definition = Definition::new(
    "page_file_missing",
    Group::NOT_FOUND,
    "The page file was not found. Check that the selected file exists.",
)
.with_values(&[Spec::new("file", ValueType::Name).optional()]);
pub(super) const PAGE_FILE_CLOSED: Definition = Definition::new(
    "page_file_closed",
    Group::PERMISSION,
    "The read rules did not allow Agent Foundational Toolkit to open this page file.",
)
.with_values(&[Spec::new("file", ValueType::Name).optional()]);
pub(super) const PAGE_FILE_UNCONFIRMED: Definition = Definition::new("page_file_unconfirmed", Group::OTHER, "Agent Foundational Toolkit could not find out why it could not read this page file. Check that the file is available.").with_values(&[Spec::new("file", ValueType::Name).optional()]);
pub(super) const PAGE_TOO_BIG: Definition = Definition::new(
    "page_too_big",
    Group::LIMIT,
    "The page file exceeds the read limit. Choose a smaller page.",
)
.with_values(&[Spec::new("limit", ValueType::Size)]);
