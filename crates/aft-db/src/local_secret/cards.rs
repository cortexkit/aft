//! Durable card identities and the in-memory lifetime of a typed-card key.
//!
//! The approval broker calls recovery before filing cards, and calls `lost` on
//! stop or disconnect. No database lock should be held across the withdrawal.

use std::future::Future;
use std::sync::{Arc, Mutex};

use aft_base::local_secret::sealed_text::SealedText;
pub use aft_base::local_secret::{AuthorizationStamp, PendingCard, Withdrawal};
use rusqlite::{params, Connection};

pub type CardDb = Arc<Mutex<crate::db::TrackedConnection>>;

pub fn record(conn: &Connection, card: &PendingCard) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO local_secret_pending_cards (elicitation_id, scope_stamp, expires_at_ms)
         VALUES (?1, ?2, ?3)",
        params![
            card.elicitation_id,
            encode(&card.scope)?,
            card.expires_at_ms
        ],
    )?;
    Ok(())
}

/// Check whether startup needs a writable database, without migrating one that
/// predates local-secret cards. EXISTS stops at the first row.
pub fn has_pending(conn: &Connection) -> rusqlite::Result<bool> {
    let result = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM local_secret_pending_cards)",
        [],
        |row| row.get(0),
    );
    match result {
        Err(rusqlite::Error::SqliteFailure(_, Some(message)))
            if message == "no such table: local_secret_pending_cards" =>
        {
            Ok(false)
        }
        result => result,
    }
}

pub fn pending(conn: &Connection) -> rusqlite::Result<Vec<PendingCard>> {
    let mut query = conn.prepare(
        "SELECT elicitation_id, scope_stamp, expires_at_ms
         FROM local_secret_pending_cards ORDER BY elicitation_id",
    )?;
    let rows = query.query_map([], |row| {
        Ok(PendingCard {
            elicitation_id: row.get(0)?,
            scope: decode_stamp(row.get(1)?, 1)?,
            expires_at_ms: row.get(2)?,
        })
    })?;
    rows.collect()
}

pub fn settle(conn: &Connection, elicitation_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM local_secret_pending_cards WHERE elicitation_id = ?1",
        [elicitation_id],
    )?;
    Ok(())
}

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Recovery {
    pub ended: usize,
    pub retry: usize,
}

/// Recover rows from an earlier broker process. Call again to retry unavailable
/// withdrawals; the callback must send each id under that row's scope stamp.
pub async fn withdraw_pending<F, Fut>(
    db: &CardDb,
    now_ms: i64,
    mut withdraw: F,
) -> rusqlite::Result<Recovery>
where
    F: FnMut(PendingCard) -> Fut,
    Fut: Future<Output = Withdrawal>,
{
    let cards = on_db(db, pending).await?;
    let mut recovery = Recovery::default();
    for card in cards {
        if withdraw_one(db, card, now_ms, &mut withdraw).await? {
            recovery.ended += 1;
        } else {
            recovery.retry += 1;
        }
    }
    Ok(recovery)
}

async fn withdraw_one<F, Fut>(
    db: &CardDb,
    card: PendingCard,
    now_ms: i64,
    withdraw: &mut F,
) -> rusqlite::Result<bool>
where
    F: FnMut(PendingCard) -> Fut,
    Fut: Future<Output = Withdrawal>,
{
    // Even an expired row gets its startup withdrawal attempt. Expiry limits
    // retention when the transport cannot obtain an answer.
    let outcome = withdraw(card.clone()).await;
    let ended = outcome == Withdrawal::Replied || now_ms >= card.expires_at_ms;
    if ended {
        on_db(db, move |conn| settle(conn, &card.elicitation_id)).await?;
    }
    Ok(ended)
}

/// Owns the only recipient key while a typed card is open. Approvals for the
/// user's ssh agent or git credential helper use the same lifetime without a
/// typed key. Dropping the card drops any key it holds.
pub struct OpenCard {
    card: PendingCard,
    key: Option<SealedText>,
}

impl OpenCard {
    pub fn record(
        conn: &Connection,
        card: PendingCard,
        key: Option<SealedText>,
    ) -> rusqlite::Result<Self> {
        record(conn, &card)?;
        Ok(Self { card, key })
    }

    pub fn pending(&self) -> &PendingCard {
        &self.card
    }

    /// Remove a settled row before giving the one-shot key back to the broker
    /// to open an approved answer or end a declined/expired card.
    pub fn settle(mut self, conn: &Connection) -> rusqlite::Result<Option<SealedText>> {
        settle(conn, &self.card.elicitation_id)?;
        Ok(self.key.take())
    }

    /// Stop and disconnect both lose the key before any withdrawal can wait.
    /// A failed cleanup must not turn the lost card into an approved call.
    pub async fn lost<F, Fut>(mut self, db: &CardDb, now_ms: i64, mut withdraw: F) -> CardLost
    where
        F: FnMut(PendingCard) -> Fut,
        Fut: Future<Output = Withdrawal>,
    {
        if let Some(key) = self.key.take() {
            key.end();
        }
        CardLost {
            cleanup: withdraw_one(db, self.card, now_ms, &mut withdraw).await,
        }
    }
}

async fn on_db<T: Send + 'static>(
    db: &CardDb,
    action: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> rusqlite::Result<T> {
    let db = Arc::clone(db);
    tokio::task::spawn_blocking(move || {
        let conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
        action(&conn)
    })
    .await
    .map_err(|_| rusqlite::Error::InvalidQuery)?
}

#[derive(Debug)]
pub struct CardLost {
    /// Whether the row ended; false means recovery must retry until expiry.
    pub cleanup: rusqlite::Result<bool>,
}

impl CardLost {
    pub fn code(&self) -> &'static str {
        "secret_card_lost"
    }
}

pub(super) fn encode(value: &impl serde::Serialize) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

pub(super) fn decode_stamp(value: String, index: usize) -> rusqlite::Result<AuthorizationStamp> {
    serde_json::from_str(&value).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use serde_json::json;
    use subc_protocol::scope::ScopeStamp;

    pub(crate) fn stamp(reference: &str, epoch: u64) -> AuthorizationStamp {
        let daemon: ScopeStamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "kind": "worker", "ref": reference, "scope_epoch": epoch,
            "owner_authorized": true
        }))
        .unwrap();
        AuthorizationStamp::from(&daemon)
    }

    fn card(id: &str, epoch: u64, expires_at_ms: i64) -> PendingCard {
        PendingCard {
            elicitation_id: id.into(),
            scope: stamp("agent", epoch),
            expires_at_ms,
        }
    }

    fn database(path: &std::path::Path) -> CardDb {
        Arc::new(Mutex::new(crate::db::open(path).unwrap()))
    }

    #[tokio::test]
    async fn startup_withdraws_previous_process_rows_under_the_recorded_stamp() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("aft.db");
        let db = database(&path);
        {
            let conn = db.lock().unwrap();
            // The old process loses its key without settling, just as on crash.
            drop(
                OpenCard::record(
                    &conn,
                    card("el_old", 7, 1000),
                    Some(SealedText::new("password", "Password", 1024).unwrap()),
                )
                .unwrap(),
            );
            record(&conn, &card("el_other", 9, 1000)).unwrap();
        }
        drop(db);
        let db = database(&path);
        let mut seen = Vec::new();
        let recovery = withdraw_pending(&db, 100, |card| {
            assert!(db.try_lock().is_ok(), "no database mutex during transport");
            seen.push((card.elicitation_id, card.scope.scope_epoch));
            std::future::ready(Withdrawal::Replied)
        })
        .await
        .unwrap();
        assert_eq!(seen, [("el_old".into(), 7), ("el_other".into(), 9)]);
        assert_eq!(recovery, Recovery { ended: 2, retry: 0 });
        assert!(pending(&db.lock().unwrap()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn no_reply_is_retried_but_never_retained_past_expiry() {
        let root = tempfile::tempdir().unwrap();
        let db = database(&root.path().join("aft.db"));
        record(&db.lock().unwrap(), &card("retry", 1, 100)).unwrap();
        let mut attempts = 0;
        let mut unavailable = |_| {
            attempts += 1;
            std::future::ready(Withdrawal::Unavailable)
        };
        assert_eq!(
            withdraw_pending(&db, 99, &mut unavailable).await.unwrap(),
            Recovery { ended: 0, retry: 1 }
        );
        assert_eq!(pending(&db.lock().unwrap()).unwrap().len(), 1);
        assert_eq!(
            withdraw_pending(&db, 100, &mut unavailable).await.unwrap(),
            Recovery { ended: 1, retry: 0 }
        );
        assert_eq!(attempts, 2);
        assert!(pending(&db.lock().unwrap()).unwrap().is_empty());

        record(&db.lock().unwrap(), &card("recover", 1, 200)).unwrap();
        withdraw_pending(&db, 100, |_| std::future::ready(Withdrawal::Unavailable))
            .await
            .unwrap();
        let recovery = withdraw_pending(&db, 101, |_| std::future::ready(Withdrawal::Replied))
            .await
            .unwrap();
        assert_eq!(recovery, Recovery { ended: 1, retry: 0 });
        assert!(pending(&db.lock().unwrap()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn stop_and_disconnect_end_keys_with_card_lost_even_when_withdrawal_fails() {
        for _cause in ["stop", "disconnect"] {
            for typed in [false, true] {
                for reply in [Withdrawal::Replied, Withdrawal::Unavailable] {
                    let root = tempfile::tempdir().unwrap();
                    let db = database(&root.path().join("aft.db"));
                    let key = typed.then(|| SealedText::new("password", "Password", 1024).unwrap());
                    let open =
                        OpenCard::record(&db.lock().unwrap(), card("lost", 5, 100), key).unwrap();
                    let mut calls = 0;
                    let lost = open
                        .lost(&db, 1, |card| {
                            assert_eq!(card.elicitation_id, "lost");
                            assert_eq!(card.scope.scope_epoch, 5);
                            assert!(db.try_lock().is_ok());
                            calls += 1;
                            std::future::ready(reply)
                        })
                        .await;
                    assert_eq!(calls, 1);
                    assert_eq!(lost.code(), "secret_card_lost");
                    assert_eq!(lost.cleanup.unwrap(), reply == Withdrawal::Replied);
                    assert_eq!(
                        pending(&db.lock().unwrap()).unwrap().len(),
                        usize::from(reply == Withdrawal::Unavailable)
                    );
                }
            }
        }
    }

    #[test]
    fn settled_cards_delete_the_row_and_storage_has_only_identity_metadata() {
        let root = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&root.path().join("aft.db")).unwrap();
        let key = SealedText::new("password", "Never persist this label", 1024).unwrap();
        let open = OpenCard::record(&conn, card("settled", u64::MAX, 100), Some(key)).unwrap();
        assert_eq!(pending(&conn).unwrap()[0].scope.scope_epoch, u64::MAX);
        let columns: Vec<String> = conn
            .prepare("PRAGMA table_info(local_secret_pending_cards)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(columns, ["elicitation_id", "scope_stamp", "expires_at_ms"]);
        let stored: String = conn
            .query_row(
                "SELECT scope_stamp FROM local_secret_pending_cards",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored, encode(&stamp("agent", u64::MAX)).unwrap());
        let mut fields: Vec<String> = serde_json::from_str::<serde_json::Value>(&stored)
            .unwrap()
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        fields.sort();
        assert_eq!(fields, ["kind", "owner", "scope_epoch", "scope_ref"]);
        open.settle(&conn).unwrap().unwrap().end();
        assert!(pending(&conn).unwrap().is_empty());
        settle(&conn, "settled").unwrap();
    }
}
