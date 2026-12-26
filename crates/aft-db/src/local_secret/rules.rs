//! Approvals for the user's ssh agent and git credential helper (source A),
//! bound to one authorization generation and exact target.
//!
//! The broker supplies authoritative scope liveness on every lookup and during
//! startup pruning. A lifetime scope remaining live cannot extend authorization.

use super::cards::{decode_stamp, encode, AuthorizationStamp};
use aft_base::clock::MAX_FUTURE_SKEW_MS;
pub use aft_base::local_secret_types::{GitOperation, RuleLease};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

/// The broker supplies verified ssh public keys, never decrypted private keys.
/// Git paths are the proxy's normalized repository paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "program", rename_all = "snake_case")]
pub enum RuleKey {
    Ssh {
        user: String,
        host: String,
        port: u16,
        public_key: Vec<u8>,
    },
    Git {
        host: String,
        path: String,
        operation: GitOperation,
    },
}

impl RuleKey {
    fn program_and_use(&self) -> (&'static str, &'static str) {
        match self {
            Self::Ssh { .. } => ("ssh", "ssh_sign"),
            Self::Git {
                operation: GitOperation::Fetch,
                ..
            } => ("git", "fetch"),
            Self::Git {
                operation: GitOperation::Push,
                ..
            } => ("git", "push"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleDuration {
    Once,
    Hour,
    Session,
}

const HOUR_MS: i64 = 3_600_000;

/// Return false for a one-operation approval: it must never become a rule.
pub fn grant(
    conn: &Connection,
    scope: &AuthorizationStamp,
    key: &RuleKey,
    duration: RuleDuration,
    now_ms: i64,
) -> rusqlite::Result<bool> {
    let expires_at_ms = match duration {
        RuleDuration::Once => return Ok(false),
        RuleDuration::Hour => Some(
            now_ms
                .checked_add(HOUR_MS)
                .ok_or(rusqlite::Error::InvalidQuery)?,
        ),
        RuleDuration::Session => None,
    };
    let (owner, kind, reference, epoch) = scope_columns(scope)?;
    let (program, use_name) = key.program_and_use();
    conn.execute(
        "INSERT INTO local_secret_source_a_rules
         (scope_owner, scope_kind, scope_ref, scope_epoch, scope_stamp,
          program, use_name, target, expires_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (scope_owner, scope_kind, scope_ref, scope_epoch, program, use_name, target)
         DO UPDATE SET expires_at_ms = excluded.expires_at_ms, scope_stamp = excluded.scope_stamp",
        params![
            owner,
            kind,
            reference,
            epoch,
            encode(scope)?,
            program,
            use_name,
            encode(key)?,
            expires_at_ms
        ],
    )?;
    Ok(true)
}

/// Matching never relies on pruning having run. An hour ends at its exact
/// expiry; both hour and session rules stop when authorization ends or changes.
pub fn matches(
    conn: &Connection,
    scope: &AuthorizationStamp,
    key: &RuleKey,
    now_ms: i64,
    is_live: impl FnOnce(&AuthorizationStamp) -> bool,
) -> rusqlite::Result<bool> {
    Ok(lease(conn, scope, key, now_ms, is_live)?.is_some())
}

/// Carry the authority that matched, rather than extending an hour grant for
/// however long the caller keeps its approved value before handing it off.
pub fn lease(
    conn: &Connection,
    scope: &AuthorizationStamp,
    key: &RuleKey,
    now_ms: i64,
    is_live: impl FnOnce(&AuthorizationStamp) -> bool,
) -> rusqlite::Result<Option<RuleLease>> {
    if !is_live(scope) {
        return Ok(None);
    }
    let (owner, kind, reference, epoch) = scope_columns(scope)?;
    let (program, use_name) = key.program_and_use();
    let target = encode(key)?;
    let expiry = conn
        .query_row(
            "SELECT expires_at_ms FROM local_secret_source_a_rules
             WHERE scope_owner = ?1 AND scope_kind = ?2 AND scope_ref = ?3
               AND scope_epoch = ?4 AND program = ?5 AND use_name = ?6 AND target = ?7",
            params![owner, kind, reference, epoch, program, use_name, target],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?;
    if expiry.is_some_and(|expires| expires.is_some_and(|e| expiry_too_far_ahead(e, now_ms))) {
        conn.execute(
            "DELETE FROM local_secret_source_a_rules
             WHERE scope_owner = ?1 AND scope_kind = ?2 AND scope_ref = ?3
               AND scope_epoch = ?4 AND program = ?5 AND use_name = ?6 AND target = ?7",
            params![owner, kind, reference, epoch, program, use_name, target],
        )?;
        return Ok(None);
    }
    Ok(expiry
        .filter(|expiry| expiry.is_none_or(|expires| now_ms < expires))
        .map(|expires_at_ms| RuleLease {
            scope: scope.clone(),
            expires_at_ms,
        }))
}

fn expiry_too_far_ahead(expires_at_ms: i64, now_ms: i64) -> bool {
    // Keep an hour grant through ordinary clock jitter, but discard one made
    // with a clock too far ahead to trust.
    expires_at_ms.saturating_sub(now_ms) > HOUR_MS + MAX_FUTURE_SKEW_MS as i64
}

pub fn remove_scope(conn: &Connection, scope: &AuthorizationStamp) -> rusqlite::Result<usize> {
    let (owner, kind, reference, epoch) = scope_columns(scope)?;
    conn.execute(
        "DELETE FROM local_secret_source_a_rules
         WHERE scope_owner = ?1 AND scope_kind = ?2 AND scope_ref = ?3 AND scope_epoch = ?4",
        params![owner, kind, reference, epoch],
    )
}

/// The liveness predicate must compare epochs, not just stable scope references.
/// Old generations are removed even if a new generation of the agent is live.
pub fn prune_startup(
    conn: &mut Connection,
    now_ms: i64,
    mut is_live: impl FnMut(&AuthorizationStamp) -> bool,
) -> rusqlite::Result<usize> {
    let tx = conn.transaction()?;
    let rows = {
        let mut query = tx
            .prepare("SELECT rowid, scope_stamp, expires_at_ms FROM local_secret_source_a_rules")?;
        let rows = query.query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                decode_stamp(row.get(1)?, 1)?,
                row.get::<_, Option<i64>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut removed = 0;
    for (rowid, scope, expiry) in rows {
        if expiry.is_some_and(|expires| now_ms >= expires || expiry_too_far_ahead(expires, now_ms))
            || !is_live(&scope)
        {
            removed += tx.execute(
                "DELETE FROM local_secret_source_a_rules WHERE rowid = ?1",
                [rowid],
            )?;
        }
    }
    tx.commit()?;
    Ok(removed)
}

fn scope_columns(scope: &AuthorizationStamp) -> rusqlite::Result<(String, String, &str, String)> {
    // SQLite integers are signed, but daemon epochs are u64. Decimal text
    // preserves their entire range without converting a generation to a float.
    Ok((
        encode(&scope.owner)?,
        encode(&scope.kind)?,
        &scope.scope_ref,
        scope.scope_epoch.to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::super::cards::tests::stamp;
    use super::*;

    fn database() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        crate::db::run_migrations(&mut conn).unwrap();
        super::super::install(&conn).unwrap();
        conn
    }

    fn ssh() -> RuleKey {
        RuleKey::Ssh {
            user: "alice".into(),
            host: "example.org".into(),
            port: 22,
            public_key: b"public-key-only".to_vec(),
        }
    }

    fn git(operation: GitOperation) -> RuleKey {
        RuleKey::Git {
            host: "example.org".into(),
            path: "org/repo".into(),
            operation,
        }
    }

    #[test]
    fn hour_expiry_is_exclusive_and_session_rules_require_live_authorization() {
        let conn = database();
        let scope = stamp("agent", 1);
        let ssh = ssh();
        assert!(grant(&conn, &scope, &ssh, RuleDuration::Hour, 5).unwrap());
        assert!(matches(&conn, &scope, &ssh, 3_600_004, |_| true).unwrap());
        assert!(!matches(&conn, &scope, &ssh, 3_600_005, |_| true).unwrap());
        assert!(!matches(&conn, &scope, &ssh, 3_600_006, |_| true).unwrap());
        assert!(!matches(&conn, &scope, &ssh, 6, |_| false).unwrap());

        grant(&conn, &scope, &ssh, RuleDuration::Session, 6).unwrap();
        assert!(matches(&conn, &scope, &ssh, i64::MAX, |_| true).unwrap());
        assert!(!matches(&conn, &scope, &ssh, 7, |_| false).unwrap());
        assert_eq!(remove_scope(&conn, &scope).unwrap(), 1);
        assert!(!matches(&conn, &scope, &ssh, 7, |_| true).unwrap());
    }

    #[test]
    fn once_approval_never_creates_a_rule() {
        let conn = database();
        for key in [ssh(), git(GitOperation::Push), git(GitOperation::Fetch)] {
            let scope = stamp("agent", 1);
            assert!(!grant(&conn, &scope, &key, RuleDuration::Once, 0).unwrap());
            assert!(!matches(&conn, &scope, &key, 0, |_| true).unwrap());
        }
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM local_secret_source_a_rules",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn ssh_rule_matches_only_its_target_public_key_and_authorization_stamp() {
        let conn = database();
        let scope = stamp("agent", 1);
        grant(&conn, &scope, &ssh(), RuleDuration::Hour, 0).unwrap();
        assert!(matches(&conn, &scope, &ssh(), 1, |_| true).unwrap());
        for field in ["user", "host", "port", "public_key"] {
            let mut other = ssh();
            if let RuleKey::Ssh {
                user,
                host,
                port,
                public_key,
            } = &mut other
            {
                match field {
                    "user" => *user = "bob".into(),
                    "host" => *host = "other.org".into(),
                    "port" => *port = 2222,
                    "public_key" => *public_key = b"another-public-key".to_vec(),
                    _ => unreachable!(),
                }
            }
            assert!(
                !matches(&conn, &scope, &other, 1, |_| true).unwrap(),
                "{field}"
            );
        }
        let mut owner = scope.clone();
        owner.owner = subc_protocol::Principal::Direct;
        let mut kind = scope.clone();
        kind.kind = subc_protocol::scope::ScopeKind::Head;
        for other in [
            owner,
            kind,
            stamp("another-agent", 1),
            stamp("agent", 2),
            stamp("agent", u64::MAX),
        ] {
            assert!(!matches(&conn, &other, &ssh(), 1, |_| true).unwrap());
        }
        // The full unsigned epoch range is also representable as a grant.
        let high = stamp("agent", u64::MAX);
        grant(&conn, &high, &ssh(), RuleDuration::Session, 0).unwrap();
        assert!(matches(&conn, &high, &ssh(), 1, |_| true).unwrap());
    }

    #[test]
    fn git_fetch_never_covers_push_or_another_repository_or_agent() {
        let conn = database();
        let scope = stamp("agent", 1);
        let fetch = git(GitOperation::Fetch);
        grant(&conn, &scope, &fetch, RuleDuration::Session, 0).unwrap();
        assert!(matches(&conn, &scope, &fetch, 1, |_| true).unwrap());
        assert!(!matches(&conn, &scope, &git(GitOperation::Push), 1, |_| true).unwrap());
        assert!(!matches(&conn, &stamp("another-agent", 1), &fetch, 1, |_| true).unwrap());
        for (host, path) in [
            ("other.org", "org/repo"),
            ("example.org", "org/repo/sub"),
            ("example.org", "other/repo"),
        ] {
            let other = RuleKey::Git {
                host: host.into(),
                path: path.into(),
                operation: GitOperation::Fetch,
            };
            assert!(!matches(&conn, &scope, &other, 1, |_| true).unwrap());
        }
        assert!(!matches(&conn, &scope, &ssh(), 1, |_| true).unwrap());
    }

    #[test]
    fn startup_deletes_previous_epochs_dead_scopes_and_expired_rules() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("aft.db");
        {
            let conn = crate::db::open(&path).unwrap();
            grant(&conn, &stamp("agent", 1), &ssh(), RuleDuration::Session, 0).unwrap();
            grant(&conn, &stamp("agent", 2), &ssh(), RuleDuration::Session, 0).unwrap();
            grant(
                &conn,
                &stamp("dead-agent", 2),
                &ssh(),
                RuleDuration::Session,
                0,
            )
            .unwrap();
            grant(
                &conn,
                &stamp("agent", 2),
                &git(GitOperation::Fetch),
                RuleDuration::Hour,
                0,
            )
            .unwrap();
        }
        let mut conn = crate::db::open(&path).unwrap();
        assert!(!matches(&conn, &stamp("agent", 2), &ssh(), 0, |_| false).unwrap());
        assert_eq!(
            prune_startup(&mut conn, HOUR_MS, |s| s.scope_ref == "agent"
                && s.scope_epoch == 2)
            .unwrap(),
            3
        );
        let count: i64 = conn
            .query_row(
                "SELECT count(*) FROM local_secret_source_a_rules",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        assert!(matches(&conn, &stamp("agent", 2), &ssh(), HOUR_MS, |_| true).unwrap());
        assert!(!matches(&conn, &stamp("agent", 1), &ssh(), HOUR_MS, |_| true).unwrap());
    }

    #[test]
    fn hour_rule_beyond_the_clock_skew_tolerance_is_deleted() {
        let conn = database();
        let scope = stamp("agent", 1);
        let ssh = ssh();
        let now = 10 * HOUR_MS;

        // Granted an hour at a clock a year ahead, read after the clock was fixed.
        let ahead = now + 365 * 24 * HOUR_MS;
        grant(&conn, &scope, &ssh, RuleDuration::Hour, ahead).unwrap();
        assert!(!matches(&conn, &scope, &ssh, now, |_| true).unwrap());
        fn rule_count(conn: &Connection) -> i64 {
            conn.query_row(
                "SELECT count(*) FROM local_secret_source_a_rules",
                [],
                |r| r.get(0),
            )
            .unwrap()
        }
        assert_eq!(
            rule_count(&conn),
            0,
            "over-long rule must be deleted, not only hidden"
        );
        // Even once the wrong clock arrives it never comes back.
        assert!(!matches(&conn, &scope, &ssh, ahead + 1, |_| true).unwrap());

        let just_outside_tolerance = now + 60_001;
        grant(
            &conn,
            &scope,
            &ssh,
            RuleDuration::Hour,
            just_outside_tolerance,
        )
        .unwrap();
        assert!(!matches(&conn, &scope, &ssh, now, |_| true).unwrap());
        assert_eq!(rule_count(&conn), 0);

        // Session rules have no hour length and are untouched by this bound.
        let fetch = git(GitOperation::Fetch);
        grant(&conn, &scope, &fetch, RuleDuration::Session, now).unwrap();
        assert!(matches(&conn, &scope, &fetch, i64::MAX, |_| true).unwrap());

        // Startup pruning removes the same over-long rules and keeps valid ones.
        let mut conn = conn;
        grant(
            &conn,
            &scope,
            &ssh,
            RuleDuration::Hour,
            just_outside_tolerance,
        )
        .unwrap();
        assert_eq!(prune_startup(&mut conn, now, |_| true).unwrap(), 1);
        assert_eq!(rule_count(&conn), 1);
    }

    #[test]
    fn hour_rule_survives_up_to_a_minute_of_backward_clock_skew() {
        let mut conn = database();
        let scope = stamp("agent", 1);
        let key = ssh();
        let granted = 10 * HOUR_MS;
        for skew in [1, 60_000] {
            grant(&conn, &scope, &key, RuleDuration::Hour, granted).unwrap();
            let now = granted - skew;
            assert_eq!(prune_startup(&mut conn, now, |_| true).unwrap(), 0);
            let saved = lease(&conn, &scope, &key, now, |_| true).unwrap().unwrap();
            assert_eq!(saved.expires_at_ms, Some(granted + HOUR_MS));
        }
    }
}
