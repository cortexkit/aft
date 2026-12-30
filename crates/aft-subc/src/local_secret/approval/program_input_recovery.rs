//! Keep just enough of a program-input start to cancel it after the broker dies.

use super::{
    card_end, now_ms, spawn_detached, unavailable, Broker, CardDb, Refusal, Request, Result,
};
use aft_db::local_secret::program_inputs::{self, Claim, Owner, PendingStart};
use aft_net::local_secret::statement::program_input::{Cancel, CancelAnswer};
use aft_net::secret::vault::SecretUseTransport;
use std::sync::Arc;
use std::time::Duration;

pub(super) struct CancelProgramStart<'a> {
    start: Option<PendingStart>,
    broker: &'a Broker,
    pub(super) saw_card: bool,
}

impl<'a> CancelProgramStart<'a> {
    pub(super) fn record(broker: &'a Broker, request: &Request) -> Result<Self> {
        let Cancel { start_id, stamp } = request.program_input_cancel().ok_or_else(unavailable)?;
        let start = PendingStart {
            start_id,
            stamp,
            expires_at_ms: card_end(None, now_ms()),
            owner: Some(Owner::current()),
        };
        // Do not yield between committing the row and installing the guard:
        // cancellation at that point would leave a row owned by a live broker.
        let conn = broker.db.lock().map_err(|_| unavailable())?;
        program_inputs::record(&conn, &start).map_err(|_| unavailable())?;
        Ok(Self {
            start: Some(start),
            broker,
            saw_card: false,
        })
    }

    pub(super) fn card(&mut self, expires_at_ms: Option<u64>) -> Result<()> {
        if let Some(start) = &mut self.start {
            if !self.saw_card || expires_at_ms.is_some() {
                let end = card_end(expires_at_ms, now_ms());
                if end != start.expires_at_ms {
                    let conn = self.broker.db.lock().map_err(|_| unavailable())?;
                    program_inputs::update_end(&conn, start, end).map_err(|_| unavailable())?;
                    start.expires_at_ms = end;
                }
            }
        }
        self.saw_card = true;
        Ok(())
    }

    pub(super) fn finished(&mut self) {
        if let Some(start) = self.start.take() {
            let result = self
                .broker
                .db
                .lock()
                .map_err(|_| unavailable())
                .and_then(|conn| program_inputs::settle(&conn, &start).map_err(|_| unavailable()));
            if result.is_err() {
                tracing::warn!("could not settle a completed program-input start");
                self.start = Some(start);
            }
        }
    }

    pub(super) fn refused(&mut self, refusal: &Refusal<'_>) {
        if matches!(
            refusal,
            Refusal::SecretDeclined { .. } | Refusal::SecretVaultFeatureOff { .. }
        ) || (matches!(refusal, Refusal::SecretApprovalExpired { .. })
            && self
                .start
                .as_ref()
                .is_some_and(|start| now_ms() >= start.expires_at_ms))
        {
            self.finished();
        }
    }
}

impl Drop for CancelProgramStart<'_> {
    fn drop(&mut self) {
        let Some(start) = self.start.take() else {
            return;
        };
        let db = self.broker.db.clone();
        let vault = self.broker.vault.clone();
        spawn_detached(&*self.broker.consent, async move {
            let start_id = start.start_id.clone();
            let end = start.expires_at_ms;
            let cancel_db = db.clone();
            let result =
                tokio::task::spawn_blocking(move || cancel(&cancel_db, start, Some(vault))).await;
            match result {
                Ok(Ok(true)) => {}
                Ok(Ok(false)) => {
                    // Leave the row available for a new broker. If no restart
                    // occurs, discard it at expiry without another vault call.
                    let remaining = end.saturating_sub(now_ms()).max(0) as u64;
                    tokio::time::sleep(Duration::from_millis(remaining)).await;
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Ok(conn) = db.lock() {
                            let _ = program_inputs::expire_unowned(&conn, &start_id, now_ms());
                        }
                    })
                    .await;
                }
                _ => tracing::warn!("could not update a cancelled program-input start"),
            }
        });
    }
}

fn cancel(
    db: &CardDb,
    start: PendingStart,
    vault: Option<Arc<dyn SecretUseTransport>>,
) -> Result<bool> {
    let answer = vault.map_or(CancelAnswer::Unavailable, |vault| {
        vault.secret_cancel(&Cancel {
            start_id: start.start_id.clone(),
            stamp: start.stamp.clone(),
        })
    });
    tracing::debug!(
        ?answer,
        "the vault answered the cancellation of a program-input start"
    );
    let conn = db.lock().map_err(|_| unavailable())?;
    let ended = answer != CancelAnswer::Unavailable || now_ms() >= start.expires_at_ms;
    if ended {
        program_inputs::settle(&conn, &start)
    } else {
        program_inputs::release(&conn, &start)
    }
    .map_err(|_| unavailable())?;
    Ok(ended)
}

pub(super) async fn recover(
    db: &CardDb,
    vault: &impl Fn() -> Option<Arc<dyn SecretUseTransport>>,
) -> Result<bool> {
    let starts = program_inputs::rows(db).await.map_err(|_| unavailable())?;
    let mut retry = false;
    for start in starts {
        let db = db.clone();
        let vault = vault();
        // The claim and its cancellation run in the same blocking job, so
        // dropping the startup future cannot strand a live broker's claim.
        retry |= tokio::task::spawn_blocking(move || {
            let claim = {
                let conn = db.lock().map_err(|_| unavailable())?;
                program_inputs::claim(&conn, start, now_ms()).map_err(|_| unavailable())?
            };
            match claim {
                Claim::Cancel(start) => cancel(&db, start, vault).map(|ended| !ended),
                Claim::Retry => Ok(true),
                Claim::Ended => Ok(false),
            }
        })
        .await
        .map_err(|_| unavailable())??;
    }
    Ok(retry)
}
