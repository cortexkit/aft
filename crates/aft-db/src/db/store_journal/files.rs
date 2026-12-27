use super::{Change, Line};
use aft_base::private_storage;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const CALLS: &str = "aft.db-journal-calls";
const PREVIOUS: &str = "aft.db-journal-calls.previous";
const AUTHORITY: &str = "aft.db-journal-authority";
const COMPACTING: &str = "aft.db-journal-authority.compacting";
pub const FILE_NAMES: &[&str] = &[CALLS, PREVIOUS, AUTHORITY, COMPACTING];

const CALL_BYTES: u64 = 8 * 1024 * 1024;
const AUTHORITY_LINES: usize = 10_000;

// Rotation and append must not race. Permission syncs don't hold the call
// writer's lock, and neither lock is shared with the database connection.
static CALL_WRITER: Mutex<()> = Mutex::new(());
static AUTHORITY_WRITER: LazyLock<Mutex<HashMap<PathBuf, usize>>> = LazyLock::new(Default::default);

pub(super) fn append(dir: &Path, line: Line) -> io::Result<()> {
    if matches!(line.change, Change::Call { .. }) {
        let _writer = CALL_WRITER.lock();
        append_call(dir, &line, CALL_BYTES)
    } else {
        let mut writer = AUTHORITY_WRITER.lock();
        let count = writer.entry(dir.to_owned()).or_insert_with(|| {
            let mut health = ReadHealth::default();
            read(&dir.join(AUTHORITY), &mut health).len()
        });
        if *count >= AUTHORITY_LINES {
            let mut health = ReadHealth::default();
            let mut lines = read(&dir.join(AUTHORITY), &mut health);
            // Don't replace an unreadable journal with an incomplete copy.
            if health.unreadable {
                return Err(io::Error::other(
                    "could not read authority journal for compaction",
                ));
            }
            lines.push(line);
            *count = compact(dir, &mut lines)?;
        } else {
            let mut file = open_append(&dir.join(AUTHORITY))?;
            let first = *count == 0;
            // Count the write even if syncing it fails: the record may be readable.
            *count += 1;
            write_line(&mut file, &line)?;
            file.sync_all()?;
            if first {
                sync_parent(dir)?;
            }
        }
        Ok(())
    }
}

fn open_append(path: &Path) -> io::Result<File> {
    private_storage::options()
        .create(true)
        .append(true)
        .open(path)
}

fn write_line(file: &mut File, line: &Line) -> io::Result<()> {
    // Put the separator first so a partial last write cannot spoil the next
    // record. The JSON encoding keeps each record on one physical line.
    let mut bytes = vec![b'\n'];
    serde_json::to_writer(&mut bytes, line)?;
    file.write_all(&bytes)
}

pub(super) fn append_call(dir: &Path, line: &Line, limit: u64) -> io::Result<()> {
    let path = dir.join(CALLS);
    let mut file = open_append(&path)?;
    if file.metadata()?.len() >= limit {
        drop(file);
        // On Windows a reader may not share delete access. Keep recording in
        // the current file and retry the rename on a later append.
        let rotation = fs::rename(&path, dir.join(PREVIOUS));
        file = open_append(&path)?;
        write_line(&mut file, line)?;
        return rotation;
    }
    write_line(&mut file, line)
}

#[derive(Default)]
struct ReadHealth {
    damaged: bool,
    unreadable: bool,
}

fn read(path: &Path, health: &mut ReadHealth) -> Vec<Line> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => {
            health.unreadable = true;
            return Vec::new();
        }
    };
    let mut lines = Vec::new();
    for bytes in BufReader::new(file).split(b'\n') {
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(_) => {
                health.unreadable = true;
                break;
            }
        };
        if bytes.is_empty() {
            continue;
        }
        match serde_json::from_slice::<Line>(&bytes) {
            Ok(line) if line.seq > 0 && line.seq < i64::MAX => lines.push(line),
            _ => health.damaged = true,
        }
    }
    lines
}

fn compact(dir: &Path, lines: &mut [Line]) -> io::Result<usize> {
    lines.sort_unstable_by_key(|line| line.seq);
    let excess = lines.len().saturating_sub(AUTHORITY_LINES);
    let lines = &lines[excess..];
    let scratch = dir.join(COMPACTING);
    match fs::remove_file(&scratch) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut file = private_storage::options()
        .write(true)
        .create_new(true)
        .open(&scratch)?;
    for line in lines {
        write_line(&mut file, line)?;
    }
    file.sync_all()?;
    drop(file);
    fs::rename(scratch, dir.join(AUTHORITY))?;
    sync_parent(dir)?;
    Ok(lines.len())
}

#[cfg(unix)]
fn sync_parent(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent(_: &Path) -> io::Result<()> {
    Ok(())
}

pub(super) fn read_at_start(dir: &Path) -> Vec<Line> {
    let mut health = ReadHealth::default();
    let calls = {
        let _writer = CALL_WRITER.lock();
        let mut calls = read(&dir.join(PREVIOUS), &mut health);
        calls.extend(read(&dir.join(CALLS), &mut health));
        calls
    };
    let mut authority = ReadHealth::default();
    let mut failed_compaction = false;
    let mut lines = {
        let mut writer = AUTHORITY_WRITER.lock();
        let mut lines = read(&dir.join(AUTHORITY), &mut authority);
        let mut count = lines.len();
        if (count > AUTHORITY_LINES || authority.damaged) && !authority.unreadable {
            match compact(dir, &mut lines) {
                Ok(remaining) => count = remaining,
                Err(_) => failed_compaction = true,
            }
        }
        writer.insert(dir.to_owned(), count);
        lines
    };
    if health.damaged
        || health.unreadable
        || authority.damaged
        || authority.unreadable
        || failed_compaction
    {
        tracing::warn!(
            "database recovery journal was unreadable or damaged; using its readable records"
        );
    }
    lines.extend(calls);
    lines.sort_unstable_by_key(|line| line.seq);
    lines
}
