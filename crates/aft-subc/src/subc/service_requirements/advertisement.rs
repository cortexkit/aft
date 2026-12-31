pub(super) const REQUIRED_OPS: &[&str] = &[
    "catalog.update",
    "supervisor.agent_commands",
    "scope.describe",
    "scope.watch",
    "operator.confirm",
    "config.edit_note",
];

// config.modules, config.watch and config.status aren't advertised as
// operations. The service announces the settings surface instead.
pub(super) const SETTINGS_CAPABILITIES: &[&str] = &[
    "config.gate",
    "config.settings/v1",
    "config.settings.projects/v1",
];
