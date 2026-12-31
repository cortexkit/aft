use cortexkit_causes::{
    Cause, Group, StaticCauseDefinition as Definition, StaticValueSpec as Spec, Value, ValueType,
};
use cortexkit_doctor::Finding;

pub(super) fn with(finding: Finding, cause: Cause) -> Finding {
    finding
        .with_causes(vec![cause])
        .expect("valid built-in cause")
}

pub(super) fn make(definition: Definition) -> Cause {
    Cause::new(definition.code, definition.group)
}

pub(super) fn with_name(cause: Cause, field: &str, name: &str) -> Cause {
    let candidate = cause.clone().with_value(field, Value::name(name));
    if candidate.check().is_ok() {
        candidate
    } else {
        cause
    }
}

pub(super) const DEFINITIONS: &[Definition] = &[
    DISK_CHECK_UNAVAILABLE,
    CARD_CHECK_MOVED,
    SETTINGS_RETIRED_KEYS,
    SETTINGS_INVALID_JSONC,
    SETTINGS_FILE_TOO_LARGE,
    SETTINGS_FILE_NOT_UTF8,
    SETTINGS_FILE_COULD_NOT_READ,
    DATA_FORMAT_FILE_UNREADABLE,
    DATA_FORMAT_NEEDS_UPDATE,
    PLUGIN_NEEDS_UPDATE,
    SAVED_KEYS_NEED_MEMORY_PROTECTION,
    SAVED_KEYS_MEMORY_UNSUPPORTED,
    LANDLOCK_UNAVAILABLE,
    HEAD_LANDLOCK_UNAVAILABLE,
    HEAD_SANDBOX_NEEDS_LANDLOCK,
    BUBBLEWRAP_MISSING,
    BUBBLEWRAP_BLOCKED,
    BUBBLEWRAP_NEEDS_UBUNTU_SETUP,
    BUBBLEWRAP_NEEDS_UPDATE,
    SANDBOX_SOCKETS_OPEN,
    SANDBOX_SOCKETS_RESTRICTED,
    BUBBLEWRAP_INSTALL_APT,
    BUBBLEWRAP_INSTALL_DNF,
    WINDOWS_SANDBOX_NEEDS_SHELL,
    WINDOWS_SANDBOX_NEEDS_UPDATE,
    WINDOWS_SANDBOX_LAUNCHER_MISSING,
    WINDOWS_SANDBOX_LAUNCHER_INVALID,
];

pub(super) const DISK_CHECK_UNAVAILABLE: Definition = Definition::new(
    "disk_check_unavailable",
    Group::DISK,
    "Could not check free disk space.",
);
pub(super) const CARD_CHECK_MOVED: Definition = Definition::new(
    "card_check_moved",
    Group::SETTINGS,
    "Identity checks for approvals are now configured in Approvals.",
);
pub(super) const SETTINGS_RETIRED_KEYS: Definition = Definition::new("settings_retired_keys", Group::SETTINGS, "The settings file uses old setting names. Back up the file and replace or remove the old settings.").with_values(&[Spec::new("settings", ValueType::Names)]);
pub(super) const SETTINGS_INVALID_JSONC: Definition = Definition::new(
    "settings_invalid_jsonc",
    Group::SETTINGS,
    "The settings file has invalid JSONC. Correct its syntax.",
)
.with_values(&[
    Spec::new("line", ValueType::Count).optional(),
    Spec::new("path", ValueType::Name).optional(),
]);
pub(super) const SETTINGS_FILE_TOO_LARGE: Definition = Definition::new(
    "settings_file_too_large",
    Group::LIMIT,
    "The settings file is too large to read. Reduce its size.",
)
.with_values(&[Spec::new("path", ValueType::Name).optional()]);
pub(super) const SETTINGS_FILE_NOT_UTF8: Definition = Definition::new(
    "settings_file_not_utf8",
    Group::SETTINGS,
    "The settings file is not UTF-8. Save it as UTF-8.",
)
.with_values(&[Spec::new("path", ValueType::Name).optional()]);
pub(super) const SETTINGS_FILE_COULD_NOT_READ: Definition = Definition::new(
    "settings_file_could_not_read",
    Group::SETTINGS,
    "The settings file could not be read. Check that the file is available and readable.",
)
.with_values(&[Spec::new("path", ValueType::Name).optional()]);
pub(super) const DATA_FORMAT_FILE_UNREADABLE: Definition = Definition::new(
    "data_format_file_unreadable",
    Group::DISK,
    "The data format file cannot be read, so Agent Foundational Toolkit cannot start.",
)
.with_values(&[Spec::new("path", ValueType::Name).optional()]);
pub(super) const DATA_FORMAT_NEEDS_UPDATE: Definition = Definition::new(
    "data_format_needs_update",
    Group::UPDATE,
    "Some data needs a newer Agent Foundational Toolkit. Install the newest release.",
);
pub(super) const PLUGIN_NEEDS_UPDATE: Definition = Definition::new(
    "plugin_needs_update",
    Group::UPDATE,
    "This Agent Foundational Toolkit plugin can no longer edit files or run commands. Run `ck setup --with aft`.",
)
.with_values(&[Spec::thing("plugin", "plugin")]);
pub(super) const SAVED_KEYS_NEED_MEMORY_PROTECTION: Definition = Definition::new("saved_keys_need_memory_protection", Group::PERMISSION, "Saved keys are closed because Linux lets programs read each other’s memory. Turn on memory protection.");
pub(super) const SAVED_KEYS_MEMORY_UNSUPPORTED: Definition = Definition::new(
    "saved_keys_memory_unsupported",
    Group::OTHER,
    "Saved keys are closed because this Linux system cannot protect program memory.",
);
pub(super) const LANDLOCK_UNAVAILABLE: Definition = Definition::new("landlock_unavailable", Group::UPDATE, "Workers cannot run commands because Linux lacks Landlock support. A Linux system with Landlock is needed.");
pub(super) const HEAD_LANDLOCK_UNAVAILABLE: Definition = Definition::new("head_landlock_unavailable", Group::UPDATE, "A main agent cannot run commands at the chosen sandbox level because Linux lacks Landlock support.");
pub(super) const HEAD_SANDBOX_NEEDS_LANDLOCK: Definition = Definition::new(
    "head_sandbox_needs_landlock",
    Group::UPDATE,
    "A main agent’s commands run without a sandbox because Linux lacks Landlock support.",
);
pub(super) const BUBBLEWRAP_MISSING: Definition = Definition::new(
    "bubblewrap_missing",
    Group::NOT_FOUND,
    "The program bubblewrap is missing and commands are less protected. Install bubblewrap.",
);
pub(super) const BUBBLEWRAP_BLOCKED: Definition = Definition::new(
    "bubblewrap_blocked",
    Group::PERMISSION,
    "Linux does not let bubblewrap work here. Commands are less protected.",
);
pub(super) const BUBBLEWRAP_NEEDS_UBUNTU_SETUP: Definition = Definition::new(
    "bubblewrap_needs_ubuntu_setup",
    Group::SETTINGS,
    "Ubuntu needs extra setup for bubblewrap. Until then, commands are less protected.",
);
pub(super) const BUBBLEWRAP_NEEDS_UPDATE: Definition = Definition::new("bubblewrap_needs_update", Group::UPDATE, "The installed bubblewrap is too old for Agent Foundational Toolkit. A later main version of Linux should bring a newer one.");
pub(super) const SANDBOX_SOCKETS_OPEN: Definition = Definition::new("sandbox_sockets_open", Group::PERMISSION, "Commands can start programs outside their limits and reach saved keys, passwords and CortexKit files.");
pub(super) const SANDBOX_SOCKETS_RESTRICTED: Definition = Definition::new("sandbox_sockets_restricted", Group::PERMISSION, "Commands can change most files and read CortexKit files, but cannot use programs like Docker or the SSH agent.");
pub(super) const BUBBLEWRAP_INSTALL_APT: Definition = Definition::new(
    "bubblewrap_install_apt",
    Group::NOT_FOUND,
    "Install bubblewrap using the apt package manager.",
);
pub(super) const BUBBLEWRAP_INSTALL_DNF: Definition = Definition::new(
    "bubblewrap_install_dnf",
    Group::NOT_FOUND,
    "Install bubblewrap using the dnf package manager.",
);
pub(super) const WINDOWS_SANDBOX_NEEDS_SHELL: Definition = Definition::new(
    "windows_sandbox_needs_shell",
    Group::NOT_FOUND,
    "The Windows sandbox needs PowerShell 7 or Git Bash. Install a supported shell.",
);
pub(super) const WINDOWS_SANDBOX_NEEDS_UPDATE: Definition = Definition::new(
    "windows_sandbox_needs_update",
    Group::UPDATE,
    "The Windows sandbox needs a newer Windows 11 build. Run Windows Update and restart.",
);
pub(super) const WINDOWS_SANDBOX_LAUNCHER_MISSING: Definition = Definition::new(
    "windows_sandbox_launcher_missing",
    Group::NOT_FOUND,
    "The Windows sandbox launcher is missing. Install Agent Foundational Toolkit from a release package.",
)
.with_values(&[Spec::thing("program", "program")]);
pub(super) const WINDOWS_SANDBOX_LAUNCHER_INVALID: Definition = Definition::new(
    "windows_sandbox_launcher_invalid",
    Group::DEFECT,
    "Agent Foundational Toolkit could not verify its Windows sandbox launcher. Install a matching release.",
)
.with_values(&[Spec::thing("program", "program")]);
