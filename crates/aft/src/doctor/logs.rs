use std::ffi::OsStr;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::time::{Duration, Instant, SystemTime};

use aft_base::pinned_dir::PinnedDir;
use chrono::{DateTime, Utc};
use cortexkit_doctor::{Evidence, EvidenceValue, Finding, Severity};

const MAX_SCAN_BYTES: u64 = 64 * 1024 * 1024;
const SCAN_TIME: Duration = Duration::from_secs(2);

pub(super) fn finding(module: &PinnedDir) -> Option<Finding> {
    let dir = match module.open_dir_at(OsStr::new("logs")) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(unreadable()),
    };
    let now = DateTime::<Utc>::from(SystemTime::now());
    let since = now - chrono::Duration::hours(24);
    let deadline = Instant::now() + SCAN_TIME;
    let mut budget = MAX_SCAN_BYTES;
    let mut counts = Counts::default();
    let mut read_any = false;
    let mut partial = false;
    let mut files = Vec::new();
    let entries = match fs::read_dir(dir.path()) {
        Ok(entries) => entries,
        Err(_) => return Some(unreadable()),
    };
    for entry in entries {
        if Instant::now() >= deadline {
            partial = true;
            break;
        }
        let Ok(entry) = entry else {
            partial = true;
            continue;
        };
        let name = entry.file_name();
        if !is_log_name(&name) {
            continue;
        }
        match entry.metadata() {
            Ok(meta) if meta.is_file() => files.push((meta.modified().ok(), name)),
            Ok(_) => {}
            Err(_) => partial = true,
        }
    }
    files.sort_unstable_by(|a, b| b.cmp(a));
    for (_, name) in files {
        if Instant::now() >= deadline || budget == 0 {
            partial = true;
            break;
        }
        match read_tail(&dir, &name, &mut budget) {
            Ok((bytes, tail_only)) => {
                read_any = true;
                partial |= tail_only;
                let mut lines = bytes.split(|byte| *byte == b'\n');
                if tail_only {
                    // The oldest line may begin before this tail.
                    lines.next();
                }
                for line in lines {
                    if Instant::now() >= deadline {
                        partial = true;
                        break;
                    }
                    counts.observe(line, since, now);
                }
            }
            Err(_) => partial = true,
        }
    }

    if !read_any && partial {
        return Some(unreadable());
    }
    let Counts { warnings, errors } = counts;
    if warnings == 0 && errors == 0 && !partial {
        return None;
    }
    let suffix = if partial { " (partial scan)" } else { "" };
    Some(super::finding(
        "logs.recent_warnings_errors",
        if warnings != 0 || errors != 0 {
            Severity::Warning
        } else {
            Severity::Info
        },
        format!("{warnings} WARN, {errors} ERROR in the last 24 hours{suffix}."),
        vec![
            Evidence::new("warning_count", EvidenceValue::Count(warnings)).unwrap(),
            Evidence::new("error_count", EvidenceValue::Count(errors)).unwrap(),
            Evidence::new("partial_scan", EvidenceValue::Bool(partial)).unwrap(),
        ],
    ))
}

fn unreadable() -> Finding {
    super::finding(
        "logs.unreadable",
        Severity::Info,
        "Could not read AFT logs.",
        Vec::new(),
    )
}

fn is_log_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let name = name.strip_suffix(".1").unwrap_or(name);
    name == "aft-plugin.log"
        || name
            .strip_prefix("aft-")
            .and_then(|name| name.strip_suffix(".log"))
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()))
}

fn read_tail(dir: &PinnedDir, name: &OsStr, budget: &mut u64) -> io::Result<(Vec<u8>, bool)> {
    let mut file = dir.open_file(name, false)?;
    let size = file.metadata()?.len();
    let length = size.min(*budget);
    *budget -= length;
    let start = size - length;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0; length as usize];
    file.read_exact(&mut bytes)?;
    Ok((bytes, start != 0))
}

#[derive(Default)]
struct Counts {
    warnings: u64,
    errors: u64,
}

impl Counts {
    fn observe(&mut self, line: &[u8], since: DateTime<Utc>, now: DateTime<Utc>) {
        let Ok(line) = std::str::from_utf8(line) else {
            return;
        };
        let Some((stamp, rest)) = line.split_once(' ') else {
            return;
        };
        let (stamp, level) = if let Some(stamp) = stamp.strip_prefix('[') {
            let Some(stamp) = stamp.strip_suffix(']') else {
                return;
            };
            (stamp, rest)
        } else if let Some(rest) = rest
            .strip_prefix("[aft] ")
            .or_else(|| rest.strip_prefix("[aft-lsp] "))
        {
            (stamp, rest)
        } else {
            return;
        };
        let counter = if level.starts_with("WARN ") {
            &mut self.warnings
        } else if level.starts_with("ERROR ") {
            &mut self.errors
        } else {
            return;
        };
        if stamp.ends_with('Z')
            && DateTime::parse_from_rfc3339(stamp).is_ok_and(|at| at >= since && at <= now)
        {
            *counter += 1;
        }
    }
}
