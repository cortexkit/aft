use super::{Duration, HealthReport, HealthRollupCache, HealthStatus};
use crate::late_result_bus::ConnectionHealth;

const BUS_GRACE: Duration = Duration::from_secs(60);
pub(in crate::subc) const BUS_UNREACHABLE: &str = "bus_unreachable";
pub(in crate::subc) const BUS_DETAIL: &str =
    "AFT has been unable to reach the message bus for at least 60 seconds.";

pub enum Condition {
    BusUnreachable(Duration),
}

#[derive(Default)]
pub struct Dependencies {
    bus: Option<ConnectionHealth>,
}

impl Dependencies {
    pub(in crate::subc) fn with_bus(bus: ConnectionHealth) -> Self {
        Self { bus: Some(bus) }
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
    }

    pub(super) fn apply(&self, report: &mut HealthReport) -> Vec<super::summary::Reason> {
        use super::summary::Reason;
        let mut conditions = self.conditions().peekable();
        let reason = conditions
            .peek()
            .is_some()
            .then_some(Reason::BusUnavailable);
        Self::apply_conditions(conditions, report);
        reason.into_iter().collect()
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
