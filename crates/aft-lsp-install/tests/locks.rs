use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use aft_lsp_install::cache_paths::CachePaths;
use aft_lsp_install::lease::{PassClaim, PassLease, PASS_WINDOW};
use aft_lsp_install::lock::InstallLock;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{json, Value};

fn now() -> DateTime<Utc> {
    SystemTime::now().into()
}

fn modified(path: &Path) -> DateTime<Utc> {
    fs::metadata(path).unwrap().modified().unwrap().into()
}

#[test]
fn two_owners_in_one_process_contend_on_the_same_guard() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let key = "@vue/language-server";
    let now = now();
    let owner = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    let lock = paths.install_lock(key);
    assert_eq!(
        lock,
        temp.path()
            .join("lsp-packages/%40vue%2Flanguage-server/.aft-installing")
    );
    let raw = fs::read_to_string(&lock).unwrap();
    let lines: Vec<_> = raw.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], std::process::id().to_string());
    assert_eq!(
        DateTime::parse_from_rfc3339(lines[1])
            .unwrap()
            .timestamp_millis(),
        now.timestamp_millis()
    );
    assert_eq!(lines[2].len(), 36);
    assert!(raw.ends_with('\n'));
    assert!(InstallLock::try_acquire(&paths, key, now)
        .unwrap()
        .is_none());
    assert!(InstallLock::is_busy(&paths, key, now).unwrap());
    drop(owner);
    assert!(!lock.exists());
    assert!(paths.install_guard(key).is_file());
    let successor = InstallLock::try_acquire(&paths, key, now).unwrap().unwrap();
    assert_ne!(fs::read_to_string(lock).unwrap(), raw);
    drop(successor);
}

#[test]
fn a_paused_owner_past_stale_age_is_not_reclaimed() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let key = "clangd/clangd";
    let owner = InstallLock::try_acquire(&paths, key, now())
        .unwrap()
        .unwrap();
    let lock = paths.install_lock(key);
    let original = fs::read(&lock).unwrap();
    let late = modified(&lock) + TimeDelta::minutes(31);
    assert!(InstallLock::is_busy(&paths, key, late).unwrap());
    assert!(InstallLock::try_acquire(&paths, key, late)
        .unwrap()
        .is_none());
    assert_eq!(fs::read(&lock).unwrap(), original);
    drop(owner);
    assert!(!lock.exists());
}

#[test]
fn a_stale_record_without_a_held_guard_is_reclaimed_and_foreign_token_is_not_removed() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let key = "typescript";
    let lock = paths.install_lock(key);
    fs::create_dir_all(paths.package(key)).unwrap();
    let prior = format!("{}\n2026-02-01T00:00:00.000Z\nlegacy\n", std::process::id());
    fs::write(&lock, &prior).unwrap();
    let stamp = modified(&lock);
    assert!(InstallLock::is_busy(&paths, key, stamp).unwrap());
    assert!(!paths.install_guard(key).exists());
    let owner = InstallLock::try_acquire(&paths, key, stamp + TimeDelta::minutes(30))
        .unwrap()
        .unwrap();
    assert_ne!(fs::read_to_string(&lock).unwrap(), prior);

    // An older installer ignores the guard and may replace the owner record.
    let replacement = prior.replace("legacy", "other-owner");
    fs::write(&lock, &replacement).unwrap();
    drop(owner);
    assert_eq!(fs::read_to_string(lock).unwrap(), replacement);
}

#[test]
fn pass_window_and_same_coordinator_exemption_are_based_on_stamp() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let stamp_path = temp.path().join("last-lsp-autoinstall.json");
    let lock = temp.path().join("last-lsp-autoinstall.json.lock");
    let now = DateTime::from_timestamp_millis(now().timestamp_millis()).unwrap();
    let offset = |seconds| now + TimeDelta::seconds(seconds);
    assert_eq!(PASS_WINDOW, Duration::from_secs(60));
    let PassClaim::Claimed(lease) = PassLease::try_acquire(&paths, now, PASS_WINDOW, None).unwrap()
    else {
        panic!("initial lease denied")
    };
    let stamp = lease.stamp();
    let record: Value = serde_json::from_slice(&fs::read(&lock).unwrap()).unwrap();
    assert_eq!(
        record,
        json!({"pid": std::process::id(), "startedMs": now.timestamp_millis(), "token": record["token"]})
    );
    assert!(record["token"]
        .as_str()
        .is_some_and(|token| token.len() == 36));
    assert_eq!(
        fs::read_to_string(stamp_path).unwrap(),
        format!("{{\"lastRunMs\":{}}}\n", now.timestamp_millis())
    );
    assert!(
        matches!(PassLease::try_acquire(&paths, offset(61), PASS_WINDOW, None).unwrap(), PassClaim::Busy { retry_at } if retry_at == offset(121))
    );
    drop(lease);
    assert!(!lock.exists());
    assert!(
        matches!(PassLease::try_acquire(&paths, offset(59), PASS_WINDOW, None).unwrap(), PassClaim::Busy { retry_at } if retry_at == offset(60))
    );
    assert!(matches!(
        PassLease::try_acquire(&paths, offset(1), PASS_WINDOW, Some(stamp)).unwrap(),
        PassClaim::Claimed(_)
    ));
    assert!(matches!(
        PassLease::try_acquire(&paths, offset(8), Duration::from_secs(7), None).unwrap(),
        PassClaim::Claimed(_)
    ));
}

#[test]
fn pass_lease_reclaims_at_thirty_minutes_but_leaves_replacement_on_release() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let lock = temp.path().join("last-lsp-autoinstall.json.lock");
    fs::write(&lock, b"unfinished record").unwrap();
    let mtime = modified(&lock);
    assert!(matches!(
        PassLease::try_acquire(&paths, mtime + TimeDelta::minutes(29), PASS_WINDOW, None).unwrap(),
        PassClaim::Busy { .. }
    ));
    let PassClaim::Claimed(lease) =
        PassLease::try_acquire(&paths, mtime + TimeDelta::minutes(30), PASS_WINDOW, None).unwrap()
    else {
        panic!("stale pass lock was not reclaimed")
    };
    let replacement = json!({"pid": std::process::id(), "startedMs": lease.stamp().timestamp_millis(), "token": "another pass"});
    fs::write(&lock, serde_json::to_vec(&replacement).unwrap()).unwrap();
    drop(lease);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(lock).unwrap()).unwrap(),
        replacement
    );
}

#[cfg(unix)]
#[test]
fn pass_lease_reclaims_a_fresh_record_with_a_dead_pid() {
    let temp = tempfile::tempdir().unwrap();
    let paths = CachePaths::new(temp.path());
    let lock = temp.path().join("last-lsp-autoinstall.json.lock");
    let now = now();
    fs::write(
        &lock,
        json!({"pid": i32::MAX, "startedMs": now.timestamp_millis(), "token": "previous"})
            .to_string(),
    )
    .unwrap();
    assert!(matches!(
        PassLease::try_acquire(&paths, now, PASS_WINDOW, None).unwrap(),
        PassClaim::Claimed(_)
    ));
}
