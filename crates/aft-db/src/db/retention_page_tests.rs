//! Counts the database pages a retention run reads when it has nothing to do.

use super::*;
use crate::db::access_scope_ends::RETENTION_MS;
use std::cell::Cell;
use std::sync::Arc;

thread_local! {
    static CLOSED: Cell<u64> = const { Cell::new(0) };
}

/// Pages this connection read because they were not in its cache.
fn pages_read(conn: &Connection) -> u64 {
    let (mut current, mut highest) = (0, 0);
    // SAFETY: the handle belongs to an open connection borrowed for this call,
    // and both outputs are writable.
    let status = unsafe {
        rusqlite::ffi::sqlite3_db_status(
            conn.handle(),
            rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
            &mut current,
            &mut highest,
            0,
        )
    };
    assert_eq!(status, rusqlite::ffi::SQLITE_OK);
    current as u64
}

/// Maintenance opens connections of its own, whose reads are counted when they
/// close.
pub(super) fn note_closing(conn: Option<&Connection>) {
    if let Some(conn) = conn {
        CLOSED.with(|closed| closed.set(closed.get() + pages_read(conn)));
    }
}

/// Pages read by `work` on every connection of this thread, starting with an
/// empty cache.
fn pages_of(db: &Arc<DbMutex>, work: impl FnOnce(&Arc<DbMutex>)) -> u64 {
    let before = {
        let conn = db.lock().unwrap();
        conn.execute_batch("PRAGMA shrink_memory").unwrap();
        pages_read(&conn)
    };
    CLOSED.with(|closed| closed.set(0));
    work(db);
    let shared = pages_read(&db.lock().unwrap()) - before;
    shared + CLOSED.with(Cell::get)
}

const NOW: i64 = 100 * 24 * 60 * 60 * 1_000;

/// A database with a long history and nothing left for retention to remove.
fn seed(path: &Path) {
    let conn = open(path).unwrap();
    let recent = NOW - RETENTION_MS / 2;
    conn.execute_batch(&format!(
        "BEGIN;
         CREATE TEMP TABLE n AS WITH RECURSIVE n(i) AS
             (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<20000) SELECT i FROM n;
         -- Scopes are ended by clearing a stored configuration of some
         -- kilobytes, which leaves nearly empty pages behind.
         INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
             SELECT 'owner',hex(randomblob(16)),'1',hex(zeroblob(1800)),i>3000 FROM n;
         UPDATE access_scopes SET config='{{}}' WHERE ended=1;
         INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             SELECT owner,scope_ref,epoch,{recent}+rowid FROM access_scopes WHERE ended=1;
         -- Expired results a runner never acknowledged stay, up to a bound.
         INSERT INTO call_ledger(carrier,call_key,digest,state,owner,scope_ref,scope_epoch,
                 custodian,frame_type,frame_body,outcome,event_id,settled_at,seq,late_entry)
             SELECT 'c'||(i%3),hex(randomblob(16)),'d','Settled','o','s',1,'c'||(i%3),'Error',
                 zeroblob(300),'unknown',hex(randomblob(16)),i,i,
                 '{{\"kind\":\"expired\",\"pad\":\"'||hex(zeroblob(150))||'\"}}' FROM n WHERE i<=3000;
         INSERT INTO compression_events(harness,session_id,project_key,tool,task_id,compressor,
                 original_bytes,compressed_bytes,original_tokens,compressed_tokens,created_at)
             SELECT 'h','s'||(i%50),'p','t','task'||i,'c',1,1,1,1,{recent} FROM n;
         INSERT INTO backups(harness,session_id,project_key,order_blob,file_path,path_hash,
                 kind,created_at)
             SELECT 'h','s'||(i%100),'p',randomblob(16),'/project/file','h'||(i%20),'write',0 FROM n;
         INSERT INTO bash_tasks(harness,session_id,task_id,project_key,command,cwd,status,
                 started_at,completed_at,completion_delivered,metadata)
             SELECT 'h','s','t'||i,'p','c','/','completed',{recent},{recent},1,
                 hex(zeroblob(500)) FROM n WHERE i<=5000;
         COMMIT; DROP TABLE n;"
    ))
    .unwrap();
}

#[test]
fn a_retention_run_with_nothing_to_do_reads_only_a_few_pages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    seed(&path);
    let db = Arc::new(DbMutex::new(open(&path).unwrap()));
    let run = |now| {
        pages_of(&db, |db| {
            assert!(!compression_events::heavy_retention_due(db, now));
            compression_events::run_write_chores(db, now);
        })
    };
    // The first runs look at every ended scope and expired result once.
    let first = run(NOW);
    assert!(first > 500, "{first}");
    for minute in 1..12 {
        run(NOW + minute * 60_000);
    }
    let minute = NOW + 12 * 60_000;
    let idle = run(minute);
    let ledger = pages_of(&db, |db| {
        let wait = std::time::Duration::from_secs(10);
        call_ledger::sweep_backlog(db, minute, wait, wait).unwrap();
    });
    eprintln!("pages read: first run {first}, idle run {idle}, its ledger part {ledger}");
    assert!(idle <= 60, "{idle}");
    assert!(ledger <= 5, "{ledger}");
}

/// Expired ends that must stay (a live older epoch is below them) are examined
/// again on every pass, so looking at one must not read its scope's page.
#[test]
fn examining_expired_scopes_reads_indexes_and_not_a_page_per_scope() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    open(&path)
        .unwrap()
        .execute_batch(
            "BEGIN;
             CREATE TEMP TABLE n AS WITH RECURSIVE n(i) AS
                 (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<2000)
                 SELECT hex(randomblob(16)) AS ref FROM n;
             INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
                 SELECT 'owner',ref,e.epoch,hex(zeroblob(1800)),e.ended
                 FROM n, (SELECT '1' AS epoch, 0 AS ended UNION ALL SELECT '2', 1) AS e;
             UPDATE access_scopes SET config='{}' WHERE ended=1;
             INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
                 SELECT owner,scope_ref,epoch,rowid FROM access_scopes WHERE ended=1;
             COMMIT; DROP TABLE n;",
        )
        .unwrap();
    let db = Arc::new(DbMutex::new(open(&path).unwrap()));
    let pages = pages_of(&db, |db| {
        let wait = std::time::Duration::from_secs(10);
        assert_eq!(access_scope_ends::sweep(db, NOW, wait).unwrap(), 0);
    });
    eprintln!("pages read for 2000 expired scopes that stay: {pages}");
    assert!(pages < 400, "{pages}");
}
