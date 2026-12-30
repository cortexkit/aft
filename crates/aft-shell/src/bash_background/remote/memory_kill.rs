//! What an agent reads when a build server stopped its job for memory.
use super::RemoteOomKill;
use crate::exec_remote::types::*;

pub(crate) trait RemoteOomKillText {
    fn message(&self) -> String;
}

fn memory_size(mib: u64) -> String {
    if mib % 1024 == 0 {
        format!("{} GiB", mib / 1024)
    } else {
        format!("{mib} MiB")
    }
}

impl RemoteOomKillText for RemoteOomKill {
    fn message(&self) -> String {
        let peak = self
            .memory_peak_working_mib
            .map(|mib| format!(" (peak {mib} MiB)"))
            .unwrap_or_default();
        match self.cause.as_str() {
            OOM_KILL_CAUSE_JOB_LIMIT => {
                let limit = self
                    .memory_stated_mib
                    .map_or_else(String::new, |mib| format!(" of {}", memory_size(mib)));
                format!("killed: it went over its memory limit{limit}{peak}; rerun with a larger limit")
            }
            // A job may use memory that others leave free. When the server runs
            // short, a job above its own reservation would be stopped again.
            OOM_KILL_CAUSE_HOST_PRESSURE | OOM_KILL_CAUSE_HOST_OOM
                if self
                    .memory_peak_working_mib
                    .zip(self.memory_stated_mib)
                    .is_some_and(|(peak, stated)| peak > stated) =>
            {
                format!(
                    "killed: the build server ran short of memory, and this job used {} of the {} it asked for; ask for more memory, or check why it needs so much",
                    memory_size(self.memory_peak_working_mib.unwrap_or_default()),
                    memory_size(self.memory_stated_mib.unwrap_or_default()),
                )
            }
            OOM_KILL_CAUSE_HOST_PRESSURE | OOM_KILL_CAUSE_HOST_OOM => format!(
                "killed: the build server ran out of memory, not this job's limit{peak}; rerun as is"
            ),
            _ => format!(
                "killed for memory{peak}; the build server reported an unrecognized OOM cause"
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_above_its_reservation_is_not_told_to_repeat_as_is() {
        let message = |peak, stated| {
            RemoteOomKill {
                cause: "host_oom".to_owned(),
                memory_stated_mib: stated,
                memory_peak_working_mib: Some(peak),
            }
            .message()
        };
        assert_eq!(
            message(12_260, Some(8192)),
            "killed: the build server ran short of memory, and this job used 12260 MiB of the 8 GiB it asked for; ask for more memory, or check why it needs so much"
        );
        for within in [message(8192, Some(8192)), message(12_260, None)] {
            assert!(within.ends_with("; rerun as is"), "{within}");
        }
    }
}
