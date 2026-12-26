//! The in-memory lifetime of an open approval card and its typed-card key.
//!
//! The database keeps only the card's identity row; this broker-side holder
//! ties the one-shot recipient key to that row. The approval broker calls
//! `lost` on stop or disconnect. No database lock is held across the
//! withdrawal.

use std::future::Future;

use rusqlite::Connection;

use super::cards::{self, CardDb, PendingCard, Withdrawal};
use super::sealed_text::SealedText;

/// Owns the only recipient key while a typed card is open. Approvals for the
/// user's ssh agent or git credential helper use the same lifetime without a
/// typed key. Dropping the card drops any key it holds.
pub(crate) struct OpenCard {
    card: PendingCard,
    key: Option<SealedText>,
}

impl OpenCard {
    pub(crate) fn record(
        conn: &Connection,
        card: PendingCard,
        key: Option<SealedText>,
    ) -> rusqlite::Result<Self> {
        cards::record(conn, &card)?;
        Ok(Self { card, key })
    }

    /// A card that AFT must not withdraw at its next start. Nothing is typed on it,
    /// so there is no key to open an answer with.
    pub(crate) fn unrecorded(card: PendingCard) -> Self {
        Self { card, key: None }
    }

    pub(crate) fn pending(&self) -> &PendingCard {
        &self.card
    }

    /// Remove a settled row before giving the one-shot key back to the broker
    /// to open an approved answer or end a declined/expired card.
    pub(crate) fn settle(mut self, conn: &Connection) -> rusqlite::Result<Option<SealedText>> {
        cards::settle(conn, &self.card.elicitation_id)?;
        Ok(self.key.take())
    }

    /// Stop and disconnect both lose the key before any withdrawal can wait.
    /// A failed cleanup must not turn the lost card into an approved call.
    pub(crate) async fn lost<F, Fut>(
        mut self,
        db: &CardDb,
        now_ms: i64,
        mut withdraw: F,
    ) -> CardLost
    where
        F: FnMut(PendingCard) -> Fut,
        Fut: Future<Output = Withdrawal>,
    {
        if let Some(key) = self.key.take() {
            key.end();
        }
        CardLost {
            cleanup: cards::withdraw_one(db, self.card, now_ms, &mut withdraw).await,
        }
    }
}

/// The broker discards this outcome after a stop or disconnect; tests read it.
#[derive(Debug)]
pub(crate) struct CardLost {
    /// Whether the row ended; false means recovery must retry until expiry.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) cleanup: rusqlite::Result<bool>,
}

impl CardLost {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn code(&self) -> &'static str {
        "secret_card_lost"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_secret::cards::AuthorizationStamp;
    use serde_json::json;
    use std::sync::Arc;
    use subc_protocol::scope::ScopeStamp;

    fn card(id: &str, epoch: u64, expires_at_ms: i64) -> PendingCard {
        let daemon: ScopeStamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "kind": "worker", "ref": "agent", "scope_epoch": epoch,
            "owner_authorized": true
        }))
        .unwrap();
        PendingCard {
            elicitation_id: id.into(),
            scope: AuthorizationStamp::from(&daemon),
            expires_at_ms,
        }
    }

    fn database(path: &std::path::Path) -> CardDb {
        Arc::new(aft_db::db::DbMutex::new(aft_db::db::open(path).unwrap()))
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
                        cards::pending(&db.lock().unwrap()).unwrap().len(),
                        usize::from(reply == Withdrawal::Unavailable)
                    );
                }
            }
        }
    }

    #[test]
    fn settling_an_open_card_deletes_its_row_and_hands_back_the_key() {
        let root = tempfile::tempdir().unwrap();
        let conn = aft_db::db::open(&root.path().join("aft.db")).unwrap();
        let key = SealedText::new("password", "Never persist this label", 1024).unwrap();
        let open = OpenCard::record(&conn, card("settled", u64::MAX, 100), Some(key)).unwrap();
        assert_eq!(open.pending().elicitation_id, "settled");
        assert_eq!(
            cards::pending(&conn).unwrap()[0].scope.scope_epoch,
            u64::MAX
        );
        open.settle(&conn).unwrap().unwrap().end();
        assert!(cards::pending(&conn).unwrap().is_empty());
    }

    #[test]
    fn dropping_an_open_card_keeps_its_row_for_recovery() {
        let root = tempfile::tempdir().unwrap();
        let conn = aft_db::db::open(&root.path().join("aft.db")).unwrap();
        // The process loses the key without settling, just as on crash.
        drop(
            OpenCard::record(
                &conn,
                card("el_old", 7, 1000),
                Some(SealedText::new("password", "Password", 1024).unwrap()),
            )
            .unwrap(),
        );
        assert_eq!(cards::pending(&conn).unwrap()[0].elicitation_id, "el_old");
    }
}
