use std::sync::Weak;

use subc_client_rs::config::CONFIG_GATE_CAPABILITY;
use subc_protocol::{
    scope::SCOPE_DESCRIBE_OP, session::MODULE_TO_SUBC_OP_CATALOG_UPDATE, ModuleHelloAckBody,
};

use super::{Duration, HealthReport, HealthRollupCache, HealthStatus};
use crate::gh_shim::{manifest_sync, trust_root};
use crate::late_result_bus::ConnectionHealth;
use crate::subc::{readiness::AGENT_COMMANDS_OP, settings::PROJECT_SETTINGS_CAPABILITY};

const BUS_GRACE: Duration = Duration::from_secs(60);
pub(in crate::subc) const BUS_UNREACHABLE: &str = "bus_unreachable";
pub(in crate::subc) const BUS_DETAIL: &str =
    "AFT has been unable to reach the message bus for at least 60 seconds.";

#[derive(Clone, Copy)]
pub(in crate::subc) struct MissingFeature {
    kind: &'static str,
    pub(in crate::subc) name: &'static str,
}

impl MissingFeature {
    pub(in crate::subc) fn detail(self) -> String {
        format!(
            "The Subconscious daemon does not advertise required {} {}.",
            self.kind, self.name
        )
    }
}

pub(in crate::subc) enum Condition {
    BusUnreachable(Duration),
    MissingDaemonFeature(MissingFeature),
}

#[derive(Default)]
pub(in crate::subc) struct Dependencies {
    missing: Vec<MissingFeature>,
    agent_commands: bool,
    governance: Option<Weak<manifest_sync::Worker>>,
    bus: Option<ConnectionHealth>,
}

impl Dependencies {
    pub(in crate::subc) fn from_hello_ack(
        ack: Option<&ModuleHelloAckBody>,
        manage_settings: bool,
    ) -> Self {
        let mut health = Self::default();
        let Some(ack) = ack else { return health };
        for name in [
            MODULE_TO_SUBC_OP_CATALOG_UPDATE,
            SCOPE_DESCRIBE_OP,
            subc_control::ops::SCOPE_WATCH,
            AGENT_COMMANDS_OP,
            trust_root::GET,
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

    pub(in crate::subc) fn attach(
        mut self,
        bus: ConnectionHealth,
        agent_commands: bool,
        governance: Option<Weak<manifest_sync::Worker>>,
    ) -> Self {
        self.bus = Some(bus);
        self.agent_commands = agent_commands;
        self.governance = governance;
        self
    }

    pub(in crate::subc) fn conditions(&self) -> impl Iterator<Item = Condition> + '_ {
        self.conditions_for(
            self.bus
                .as_ref()
                .and_then(ConnectionHealth::reconnecting_for),
        )
    }

    fn conditions_for(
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
                    trust_root::GET => self
                        .governance
                        .as_ref()
                        .and_then(Weak::upgrade)
                        .is_some_and(|worker| worker.is_active()),
                    _ => true,
                };
                enabled.then_some(Condition::MissingDaemonFeature(feature))
            }))
    }

    pub(super) fn apply(&self, report: &mut HealthReport) {
        Self::apply_conditions(self.conditions(), report);
    }

    fn apply_conditions(conditions: impl Iterator<Item = Condition>, report: &mut HealthReport) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fleet_health_bus_degrades_at_sixty_seconds_and_recovers() {
        let dependencies = Dependencies::default();
        let report_at = |secs: Option<u64>| {
            let mut report = HealthReport::ok();
            report.metrics = Some(json!({"bus": {}}));
            Dependencies::apply_conditions(
                dependencies.conditions_for(secs.map(Duration::from_secs)),
                &mut report,
            );
            report
        };
        let before = report_at(Some(59));
        assert_eq!(before.status, HealthStatus::Ok);
        assert_eq!(before.detail, None);
        let after = report_at(Some(60));
        assert_eq!(after.status, HealthStatus::Degraded);
        assert_eq!(after.metrics.unwrap()["bus"]["reason"], "bus_unreachable");
        let reconnected = report_at(None);
        assert_eq!(reconnected.status, HealthStatus::Ok);
        assert_eq!(reconnected.detail, None);
    }

    #[test]
    fn fleet_health_checks_only_features_used_in_the_current_mode() {
        let ack = ModuleHelloAckBody {
            negotiated_ver: subc_protocol::PROTOCOL_VERSION,
            subc_ops: [MODULE_TO_SUBC_OP_CATALOG_UPDATE, SCOPE_DESCRIBE_OP]
                .map(str::to_owned)
                .into(),
            subc_capabilities: vec![CONFIG_GATE_CAPABILITY.into()],
            storage: None,
            machine_id: None,
            resume_token: None,
        };
        let missing = |deps: Dependencies| {
            deps.conditions()
                .filter_map(|condition| match condition {
                    Condition::MissingDaemonFeature(feature) => Some(feature.name),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            missing(Dependencies::from_hello_ack(Some(&ack), false)),
            [subc_control::ops::SCOPE_WATCH]
        );
        assert_eq!(
            missing(Dependencies {
                agent_commands: true,
                ..Dependencies::from_hello_ack(Some(&ack), true)
            }),
            [
                subc_control::ops::SCOPE_WATCH,
                AGENT_COMMANDS_OP,
                PROJECT_SETTINGS_CAPABILITY
            ]
        );
    }
}
