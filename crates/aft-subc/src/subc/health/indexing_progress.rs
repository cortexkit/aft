use crate::cold_build_limiter::progress::Snapshot;

fn grouped_count(count: u64) -> String {
    let digits = count.to_string();
    let mut result = String::new();
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            result.push(',');
        }
        result.push(ch);
    }
    result
}

fn format_indexing_rate(files_per_minute: f64) -> String {
    let (rate, unit) = if files_per_minute >= 60.0 {
        (files_per_minute / 60.0, "files/s")
    } else if files_per_minute >= 1.0 {
        (files_per_minute, "files/min")
    } else {
        (files_per_minute * 60.0, "files/h")
    };
    let magnitude = rate.abs().log10().floor() as i32;
    let scale = 10_f64.powi(magnitude - 1);
    let rounded = (rate / scale).round() * scale;
    let precision = (1 - magnitude).max(0) as usize;
    let formatted = format!("{rounded:.precision$}");
    let formatted = if precision > 0 {
        formatted.trim_end_matches('0').trim_end_matches('.')
    } else {
        &formatted
    };
    format!("~{formatted} {unit}")
}

pub(super) fn indexing_detail(indexing: &Snapshot) -> Option<String> {
    let running = indexing.running.len() + indexing.omitted.running;
    let queued = indexing.queued.len() + indexing.omitted.queued;
    if running == 0 && queued == 0 {
        return None;
    }

    let first_running = indexing.running.first();
    let mut detail = if let Some(job) = first_running {
        let progress = match job.total {
            Some(total) => format!("{}/{} files", grouped_count(job.done), grouped_count(total)),
            None if job.done == 0 => "preparing".to_owned(),
            None => format!("{} files (total measuring)", grouped_count(job.done)),
        };
        let measured_rate = job.rate_per_minute;
        let estimate = if let Some(files_per_minute) = measured_rate {
            let rate = format_indexing_rate(files_per_minute);
            let eta = if job.total.is_some() {
                job.eta_seconds.map(|seconds| {
                    if seconds >= 3600.0 {
                        format!("~{:.0} h", seconds / 3600.0)
                    } else if seconds >= 60.0 {
                        format!("~{:.0} min", seconds / 60.0)
                    } else {
                        format!("~{:.0} s", seconds)
                    }
                })
            } else {
                None
            };
            match eta {
                Some(eta) => format!(" ({eta}, {rate})"),
                None => format!(" ({rate})"),
            }
        } else {
            String::new()
        };
        let phase = if job.phase == "starting" {
            "starting".to_owned()
        } else if measured_rate.is_none() {
            format!("{}; measuring rate", job.phase)
        } else {
            job.phase.to_owned()
        };
        format!(
            "indexing: {} {} {}{} [{}]",
            job.kind, job.root_label, progress, estimate, phase
        )
    } else if running > 0 {
        format!("indexing: {running} running; details omitted")
    } else {
        format!("indexing: {queued} queued")
    };
    if first_running.is_some() && running > 1 {
        detail.push_str(&format!(", {} other running", running - 1));
    }
    if running > 0 && queued > 0 {
        detail.push_str(&format!(", {queued} queued"));
    }
    if indexing.warming_roots > 0 {
        detail.push_str(&format!("; {} roots warming", indexing.warming_roots));
    }
    Some(detail)
}
