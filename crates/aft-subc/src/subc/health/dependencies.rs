use subc_client_rs::config::CONFIG_GATE_CAPABILITY;
use subc_protocol::{
    scope::SCOPE_DESCRIBE_OP, session::MODULE_TO_SUBC_OP_CATALOG_UPDATE, ModuleHelloAckBody,
};

use super::{Duration, HealthReport, HealthRollupCache, HealthStatus};
use crate::late_result_bus::ConnectionHealth;
use crate::subc::{readiness::AGENT_COMMANDS_OP, settings::PROJECT_SETTINGS_CAPABILITY};

const BUS_GRACE: Duration = Duration::from_secs(60);
pub(in crate::subc) const BUS_UNREACHABLE: &str = "bus_unreachable";
pub(in crate::subc) const BUS_DETAIL: &str =
    "AFT has been unable to reach the message bus for at least 60 seconds.";

#[derive(Clone, Copy)]
pub struct MissingFeature {
    kind: &'static str,
    pub name: &'static str,
}

impl MissingFeature {
    pub(in crate::subc) fn detail(self) -> String {
        format!(
            "The Subconscious daemon does not advertise required {} {}.",
            self.kind, self.name
        )
    }
}

pub enum Condition {
    BusUnreachable(Duration),
    MissingDaemonFeature(MissingFeature),
}

#[derive(Default)]
pub struct Dependencies {
    missing: Vec<MissingFeature>,
    pub agent_commands: bool,
    bus: Option<ConnectionHealth>,
}

impl Dependencies {
    pub fn from_hello_ack(ack: Option<&ModuleHelloAckBody>, manage_settings: bool) -> Self {
        let mut health = Self::default();
        let Some(ack) = ack else { return health };
        for name in [
            MODULE_TO_SUBC_OP_CATALOG_UPDATE,
            SCOPE_DESCRIBE_OP,
            subc_control::ops::SCOPE_WATCH,
            AGENT_COMMANDS_OP,
        ] {
            if !ack.subc_ops.iter().any(|op| op == name) {
                health.missing.push(MissingFeature {
                    kind: "operation",
                    name,
                });
            }
        }
        if manage_settings {
            for name in [CONFIG_GATE_CAPABILITY, PROJECT_SETTINGS_CAPABILITY] {
                if !ack.subc_capabilities.iter().any(|cap| cap == name) {
                    health.missing.push(MissingFeature {
                        kind: "capability",
                        name,
                    });
                }
            }
        }
        health
    }

    pub(in crate::subc) fn attach(mut self, bus: ConnectionHealth, agent_commands: bool) -> Self {
        self.bus = Some(bus);
        self.agent_commands = agent_commands;
        self
    }

    pub fn conditions(&self) -> impl Iterator<Item = Condition> + '_ {
        self.conditions_for(
            self.bus
                .as_ref()
                .and_then(ConnectionHealth::reconnecting_for),
        )
    }

    pub fn conditions_for(
        &self,
        reconnecting_for: Option<Duration>,
    ) -> impl Iterator<Item = Condition> + '_ {
        reconnecting_for
            .filter(|age| *age >= BUS_GRACE)
            .map(Condition::BusUnreachable)
            .into_iter()
            .chain(self.missing.iter().copied().filter_map(|feature| {
                let enabled = match feature.name {
                    AGENT_COMMANDS_OP => self.agent_commands,
                    _ => true,
                };
                enabled.then_some(Condition::MissingDaemonFeature(feature))
            }))
    }

    pub(super) fn apply(&self, report: &mut HealthReport) -> Vec<super::summary::Reason> {
        use super::summary::Reason;
        let mut reasons = Vec::new();
        let conditions = self.conditions().inspect(|condition| {
            let reason = match condition {
                Condition::BusUnreachable(_) => Reason::BusUnavailable,
                Condition::MissingDaemonFeature(_) => Reason::CortexKitTooOld,
            };
            if !reasons.contains(&reason) {
                reasons.push(reason);
            }
        });
        Self::apply_conditions(conditions, report);
        reasons
    }

    pub fn apply_conditions(
        conditions: impl Iterator<Item = Condition>,
        report: &mut HealthReport,
    ) {
        for condition in conditions {
            let detail = match condition {
                Condition::BusUnreachable(_) => {
                    if let Some(bus) = report
                        .metrics
                        .as_mut()
                        .and_then(|value| value.get_mut("bus"))
                    {
                        bus["reason"] = BUS_UNREACHABLE.into();
                    }
                    format!("{BUS_UNREACHABLE}: {BUS_DETAIL}")
                }
                Condition::MissingDaemonFeature(feature) => feature.detail(),
            };
            if report.status == HealthStatus::Ok {
                report.status = HealthStatus::Degraded;
            }
            if let Some(existing) = report.detail.as_mut() {
                if !existing.ends_with('.') {
                    existing.push('.');
                }
                existing.push(' ');
                existing.push_str(&detail);
            } else {
                report.detail = Some(detail);
            }
        }
    }
}

impl HealthRollupCache {
    pub(in crate::subc) fn with_dependencies(mut self, dependencies: Dependencies) -> Self {
        self.dependencies = dependencies;
        self
    }

    pub(in crate::subc) fn dependency_conditions(&self) -> impl Iterator<Item = Condition> + '_ {
        self.dependencies.conditions()
    }
}
