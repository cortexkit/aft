use super::{encode_line, open_append, read, Line, ReadHealth, CALLS, PREVIOUS};
use crate::db::call_ledger::{now_ms, RETENTION_MS};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Once};

pub(in super::super) const HOUR_MS: i64 = 60 * 60 * 1_000;
const HOUR_PREFIX: &str = "aft.db-journal-calls.hour-";
// The measured call rate used about 87 MB per day. Allow roughly three times
// that much for busier days or longer names without allowing unbounded growth.
const CALL_BYTES: u64 = 256 * 1024 * 1024;

// Keep rotation and append together, but don't scan the storage directory on
// every call. Recount at startup, at an hour change, or when space runs out.
static WRITER: LazyLock<Mutex<HashMap<PathBuf, (i64, u64)>>> = LazyLock::new(Default::default);
static WARNED: Once = Once::new();

struct Segment {
    path: PathBuf,
    end_ms: i64,
    bytes: u64,
}

pub(in super::super) fn hour_path(dir: &Path, hour: i64) -> PathBuf {
    dir.join(format!("{HOUR_PREFIX}{hour}"))
}

fn segments(dir: &Path, health: &mut ReadHealth) -> Vec<Segment> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => {
            health.unreadable = true;
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            health.unreadable = true;
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let end_ms = if matches!(name, CALLS | PREVIOUS) {
            // Legacy files have no hour in their names. Their last write is an
            // upper bound on the timestamps of the calls inside them.
            None
        } else if let Some(suffix) = name.strip_prefix(HOUR_PREFIX) {
            let Ok(hour) = suffix.parse::<i64>() else {
                continue;
            };
            if hour < 0 || hour.to_string() != suffix {
                continue;
            }
            Some(hour.saturating_add(1).saturating_mul(HOUR_MS))
        } else {
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            health.unreadable = true;
            continue;
        };
        if !metadata.is_file() {
            health.damaged = true;
            continue;
        }
        let end_ms = end_ms.unwrap_or_else(|| {
            metadata
                .modified()
                .ok()
                .and_then(|mtime| mtime.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|age| i64::try_from(age.as_millis()).ok())
                .unwrap_or(i64::MAX)
        });
        found.push(Segment {
            path: entry.path(),
            end_ms,
            bytes: metadata.len(),
        });
    }
    found.sort_unstable_by_key(|file| file.end_ms);
    found
}

fn prune(
    segments: &mut Vec<Segment>,
    now: i64,
    limit: u64,
    incoming: u64,
    health: &mut ReadHealth,
) -> u64 {
    let cutoff = now.saturating_sub(RETENTION_MS);
    let mut bytes = segments.iter().map(|file| file.bytes).sum::<u64>();
    segments.retain(|file| {
        let expired = file.end_ms <= cutoff;
        if !expired && bytes.saturating_add(incoming) <= limit {
            return true;
        }
        match fs::remove_file(&file.path) {
            Ok(()) => {
                if !expired {
                    WARNED.call_once(|| {
                        tracing::warn!(
                            limit_bytes = limit,
                            segment_bytes = file.bytes,
                            segment_end_ms = file.end_ms,
                            "database call recovery journal reached its size limit before 24 hours"
                        );
                    });
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                // On Windows a process reading a segment can prevent its
                // deletion. Keep appending when the remaining files leave room.
                health.unreadable = true;
                tracing::warn!(error = %error, segment_end_ms = file.end_ms,
                    "could not remove a database call recovery journal segment");
                return true;
            }
        }
        bytes -= file.bytes;
        false
    });
    bytes
}

pub(super) fn append(dir: &Path, line: &Line) -> io::Result<()> {
    append_at(dir, line, now_ms(), CALL_BYTES)
}

pub(in super::super) fn append_at(dir: &Path, line: &Line, now: i64, limit: u64) -> io::Result<()> {
    let encoded = encode_line(line)?;
    let incoming = encoded.len() as u64;
    if incoming > limit {
        return Err(io::Error::other(
            "call record exceeds the recovery journal size limit",
        ));
    }
    let hour = now.div_euclid(HOUR_MS);
    let mut writer = WRITER.lock();
    let bytes = match writer.get(dir) {
        Some(&(cached_hour, bytes))
            if cached_hour == hour && bytes.saturating_add(incoming) <= limit =>
        {
            bytes
        }
        _ => {
            let mut health = ReadHealth::default();
            let mut files = segments(dir, &mut health);
            if health.unreadable {
                return Err(io::Error::other(
                    "could not count the database call recovery journal bytes",
                ));
            }
            prune(&mut files, now, limit, incoming, &mut health)
        }
    };
    if bytes.saturating_add(incoming) > limit {
        writer.remove(dir);
        return Err(io::Error::other(
            "could not make room in the database call recovery journal",
        ));
    }
    if let Err(error) =
        open_append(&hour_path(dir, hour)).and_then(|mut file| file.write_all(&encoded))
    {
        writer.remove(dir);
        return Err(error);
    }
    if let Some(cached) = writer.get_mut(dir) {
        *cached = (hour, bytes + incoming);
    } else {
        writer.insert(dir.to_owned(), (hour, bytes + incoming));
    }
    Ok(())
}

pub(super) fn read_at_start(dir: &Path, health: &mut ReadHealth) -> Vec<Line> {
    let mut writer = WRITER.lock();
    writer.remove(dir);
    let mut files = segments(dir, health);
    prune(&mut files, now_ms(), CALL_BYTES, 0, health);
    files
        .into_iter()
        .flat_map(|file| read(&file.path, health))
        .collect()
}
