//! File and read the single-program version of a sandbox escape card. Unlike
//! a whole-command escape, its answer never mints a bash rerun grant.

use super::card_words as words;
use super::consent::sandbox_escape::{
    self, CardFields, CardKind, CardRequest, CommandNote, RequesterRecord,
};
use super::consent::{malformed, path_field, UNARY_TIMEOUT};
use super::{ConsentCall, ConsentError, ConsentTransport};
use aft_db::asked_programs::Broad;
use aft_db::db::DbMutex;
use aft_db::local_secret::cards::{self, AuthorizationStamp, PendingCard, Withdrawal};
use aft_engine::local_secret::program_door::decision::{Card, CardAnswer, NegativeAnswer};
use aft_engine::local_secret::program_door::queue::{Ask, CardSlot};
use aft_engine::local_secret::program_door::results::{OnceReport, StartOutcome};
use aft_engine::sandbox_spawn::sandbox_escape::EXPIRES_IN_MS;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

#[path = "program_door_sudo_consent.rs"]
mod sudo_consent;

/// Bind every request and read to the same authenticated command route.
pub struct DoorCards<'a> {
    pub transport: &'a dyn ConsentTransport,
    pub scope: AuthorizationStamp,
    pub project_root: PathBuf,
    pub session: String,
}

pub struct FiledCard {
    id: String,
    fields: Option<CardFields>,
}

struct PreparedCard {
    params: Value,
    fields: Option<CardFields>,
    expires_in_ms: u64,
}

impl FiledCard {
    pub fn elicitation_id(&self) -> &str {
        &self.id
    }
}

impl DoorCards<'_> {
    /// The caller owns the card lifetime. Save the returned ID before waiting
    /// so the open card can be withdrawn if the client leaves. Errors settle the
    /// start as unavailable, not as refusal by the person or as run-inside.
    pub async fn file(&self, card: &Card) -> Result<FiledCard, ConsentError> {
        self.file_prepared(&self.prepare(card).await?, None).await
    }

    async fn prepare(&self, card: &Card) -> Result<PreparedCard, ConsentError> {
        if let Some(fingerprint) = card.sudo_fingerprint {
            let params = sudo_consent::request(card, fingerprint, &self.scope)?;
            return Ok(PreparedCard {
                params,
                fields: None,
                expires_in_ms: sudo_consent::EXPIRES,
            });
        }
        let mut key = [0; 16];
        getrandom::fill(&mut key).map_err(|_| malformed("could not generate a door card key"))?;
        let key = format!("program-door-{:032x}", u128::from_be_bytes(key));
        let with_note = self.transport.sandbox_escape_command_note().await;
        let with_always = card.always.is_some() && self.transport.sandbox_escape_always().await;
        let request = request(card, key, with_note, with_always)?;
        let params = serde_json::to_value(&request)
            .map_err(|_| malformed("could not encode the door card"))?;
        Ok(PreparedCard {
            params,
            fields: Some(request.sandbox_escape),
            expires_in_ms: EXPIRES_IN_MS,
        })
    }

    async fn file_prepared(
        &self,
        card: &PreparedCard,
        journal: Option<Journal>,
    ) -> Result<FiledCard, ConsentError> {
        let call = self.call("consent.request", card.params.clone(), UNARY_TIMEOUT);
        let filed = words::file(self.transport, call, |call| {
            if let Some(journal) = journal.clone() {
                let expected = call.params.clone();
                self.transport.call_with_receipt(
                    call,
                    Box::new(move |reply| {
                        Box::pin(async move {
                            let id = sandbox_escape::decode_elicitation_id(&expected, &reply)?;
                            journal.record(id).await?;
                            Ok(reply)
                        })
                    }),
                )
            } else {
                self.transport.call(call)
            }
        })
        .await?;
        Ok(FiledCard {
            id: sandbox_escape::decode_elicitation_id(&card.params, &filed)?,
            fields: card.fields.clone(),
        })
    }

    /// Read one answer or wait for at most `hold` for a state change. `None`
    /// means the record is still pending, not that it expired.
    pub async fn read(
        &self,
        card: &FiledCard,
        hold: Option<Duration>,
    ) -> Result<Option<CardAnswer>, ConsentError> {
        decode(card, self.record(card, hold).await?)
    }

    async fn record(
        &self,
        card: &FiledCard,
        hold: Option<Duration>,
    ) -> Result<Value, ConsentError> {
        let mut params = json!({"elicitation_id": card.id});
        let (method, timeout) = if let Some(hold) = hold {
            params["timeout_ms"] = json!(hold.as_millis() as u64);
            ("consent.await", hold + UNARY_TIMEOUT)
        } else {
            ("consent.get", UNARY_TIMEOUT)
        };
        self.transport
            .call(self.call(method, params, timeout))
            .await
    }

    fn call(&self, method: &'static str, params: Value, timeout: Duration) -> ConsentCall {
        ConsentCall::new(
            self.scope.selector(),
            self.project_root.clone(),
            self.session.clone(),
            method,
            params,
            timeout,
        )
    }
}

#[derive(Clone)]
struct Journal {
    db: Weak<DbMutex>,
    scope: AuthorizationStamp,
    known: Arc<Mutex<Option<PendingCard>>>,
    expires_in_ms: u64,
}

impl Journal {
    async fn record(self, elicitation_id: String) -> Result<(), ConsentError> {
        let record = PendingCard {
            scope: self.scope,
            elicitation_id,
            expires_at_ms: now_ms().saturating_add(self.expires_in_ms as i64),
        };
        *self.known.lock().unwrap_or_else(|e| e.into_inner()) = Some(record.clone());
        on_db(self.db, move |conn| cards::record(conn, &record)).await
    }
}

/// A card request outlives the socket handler that asked for it. Pass AFT's
/// runtime, never the listener runtime (which ends with the command).
pub struct QueuedDoorCards {
    pub transport: Arc<dyn ConsentTransport>,
    pub scope: AuthorizationStamp,
    pub project_root: PathBuf,
    pub session: String,
    /// Cleanup may outlive the command. Do not retain the database across a
    /// card wait or withdrawal retry when the daemon has released it.
    pub db: Weak<DbMutex>,
    pub runtime: tokio::runtime::Handle,
}

impl QueuedDoorCards {
    pub fn ask(self) -> Ask {
        let owner = Arc::new(self);
        Arc::new(move |card, slot| {
            let owner = owner.clone();
            Box::pin(async move {
                let (answer, waiting) = tokio::sync::oneshot::channel();
                owner.runtime.clone().spawn(owner.serve(card, slot, answer));
                waiting.await.unwrap_or(CardAnswer::Unavailable)
            })
        })
    }

    async fn serve(
        self: Arc<Self>,
        card: Card,
        mut slot: CardSlot,
        mut reply: tokio::sync::oneshot::Sender<CardAnswer>,
    ) {
        if reply.is_closed() {
            return;
        }
        let cards = DoorCards {
            transport: self.transport.as_ref(),
            scope: self.scope.clone(),
            project_root: self.project_root.clone(),
            session: self.session.clone(),
        };
        let Ok(request) = cards.prepare(&card).await else {
            let _ = reply.send(CardAnswer::Unavailable);
            return;
        };
        if reply.is_closed() {
            return;
        }
        let known = Arc::new(Mutex::new(None));
        let journal = Journal {
            db: self.db.clone(),
            scope: self.scope.clone(),
            known: known.clone(),
            expires_in_ms: request.expires_in_ms,
        };
        // Don't cancel filing in flight: if the client leaves, we still need the
        // ID to withdraw. A hard crash before receipt leaves only a card that
        // expires on its own; without this waiter a late yes cannot start anything.
        let mut filed = cards.file_prepared(&request, Some(journal.clone())).await;
        let unknown = known.lock().unwrap_or_else(|e| e.into_inner()).is_none();
        if request.fields.is_some()
            && unknown
            && matches!(filed, Err(ConsentError::Unavailable(_)))
            && !reply.is_closed()
        {
            // A request without a reply may already have filed the card. Try
            // the same key once while its answer is still useful; if both
            // receipts are lost, a late yes cannot start this program.
            tokio::select! {
                biased;
                _ = reply.closed() => {},
                _ = tokio::time::sleep(Duration::from_millis(250)) => {
                    if !reply.is_closed() {
                        filed = cards.file_prepared(&request, Some(journal)).await;
                    }
                }
            }
        }
        let record = known.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let (Ok(filed), Some(record)) = (&filed, &record) {
            if !reply.is_closed() && slot.filed() {
                let answer = tokio::select! {
                    biased;
                    answer = wait_for_answer(&cards, filed, record.expires_at_ms) => answer.ok(),
                    _ = reply.closed() => None,
                };
                if let Some(mut answer) = answer {
                    slot.settled();
                    if let CardAnswer::RunOnce {
                        elicitation_id,
                        report,
                    } = &mut answer
                    {
                        let owner = self.clone();
                        let id = elicitation_id.clone();
                        *report = Some(OnceReport::new(move |outcome| {
                            owner
                                .runtime
                                .clone()
                                .spawn(owner.report_execution(id, outcome));
                        }));
                    }
                    let id = record.elicitation_id.clone();
                    let _ = on_db(self.db.clone(), move |conn| cards::settle(conn, &id)).await;
                    let _ = reply.send(answer);
                    return;
                }
            }
        }
        let _ = reply.send(CardAnswer::Unavailable);
        if let Some(record) = record {
            // Hold the queue through withdrawal, including retries, so a failed
            // transport cannot leave this card open next to the following one.
            loop {
                let outcome = cards
                    .withdraw(&record.elicitation_id, slot.person_stopped())
                    .await;
                if outcome == Withdrawal::Replied || now_ms() >= record.expires_at_ms {
                    let id = record.elicitation_id.clone();
                    let _ = on_db(self.db.clone(), move |conn| cards::settle(conn, &id)).await;
                    break;
                }
                if self.db.strong_count() == 0 {
                    // The next daemon can recover the durable journal row.
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
        slot.settled();
    }

    async fn report_execution(self: Arc<Self>, id: String, outcome: StartOutcome) {
        let cards = DoorCards {
            transport: self.transport.as_ref(),
            scope: self.scope.clone(),
            project_root: self.project_root.clone(),
            session: self.session.clone(),
        };
        let mut params = json!({"elicitation_id": id, "execution": outcome.as_str()});
        if outcome == StartOutcome::ApprovedNotExecuted {
            params["reason"] = json!("refused_at_dispatch");
        }
        // A report is an observation, not a new grant. Do not retry it or
        // journal it for a later AFT process.
        if cards
            .transport
            .call(cards.call("consent.report_execution", params, UNARY_TIMEOUT))
            .await
            .is_err()
        {
            tracing::warn!("Approvals was not told whether the allowed program started");
        }
    }
}

impl DoorCards<'_> {
    async fn withdraw(&self, id: &str, person_stopped: bool) -> Withdrawal {
        let params =
            super::person_stop::params(self.transport, id, person_stopped, UNARY_TIMEOUT).await;
        match self
            .transport
            .call(self.call("consent.withdraw", params, UNARY_TIMEOUT))
            .await
        {
            Ok(_) | Err(ConsentError::Refused { .. } | ConsentError::ScopeGone(_)) => {
                Withdrawal::Replied
            }
            Err(_) => Withdrawal::Unavailable,
        }
    }
}

/// How long one read may wait for the person. A card can stay open for a day,
/// so short reads would only cost requests; leaving the card ends a read early.
const ANSWER_HOLD_MS: u64 = 25_000;

async fn wait_for_answer(
    cards: &DoorCards<'_>,
    filed: &FiledCard,
    expires_at_ms: i64,
) -> Result<CardAnswer, ConsentError> {
    let mut backoff = super::consent::ConsentBackoff::default();
    loop {
        let remaining = expires_at_ms.saturating_sub(now_ms());
        let hold =
            (remaining > 0).then(|| Duration::from_millis((remaining as u64).min(ANSWER_HOLD_MS)));
        match cards.record(filed, hold).await {
            Ok(record) => {
                if let Some(answer) = decode(filed, record)? {
                    return Ok(answer);
                }
            }
            // Approvals can restart while the person reads the card. The card
            // stays open there, so keep waiting for its answer.
            Err(error) if error.interrupted() && hold.is_some() => {
                let _ = backoff.pause(|| None::<()>).await;
                continue;
            }
            Err(error) => return Err(error),
        }
        if hold.is_none() {
            return Err(malformed("door card was still pending at its expiry"));
        }
        backoff = super::consent::ConsentBackoff::default();
        // A transport may return pending without waiting for the requested hold.
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn on_db(
    db: Weak<DbMutex>,
    run: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<()> + Send + 'static,
) -> Result<(), ConsentError> {
    tokio::task::spawn_blocking(move || {
        let db = db
            .upgrade()
            .ok_or_else(|| malformed("door card database unavailable"))?;
        let conn = db
            .lock()
            .map_err(|_| malformed("door card database unavailable"))?;
        run(&conn).map_err(|_| malformed("could not checkpoint the door card"))
    })
    .await
    .map_err(|_| malformed("could not checkpoint the door card"))?
}

fn now_ms() -> i64 {
    crate::secret::vault::now_ms().min(i64::MAX as u64) as i64
}

fn request(
    card: &Card,
    call_key: String,
    with_note: bool,
    with_always: bool,
) -> Result<CardRequest, ConsentError> {
    let fields = CardFields {
        call_key,
        command: card.command.clone(),
        cwd: path_field(&card.cwd),
        shell: path_field(&card.shell),
        escapes_level: card.level,
        background: card.background,
        reason: card.reason.clone(),
        expires_in_ms: EXPIRES_IN_MS,
        partly_read: None,
        always_programs: if with_always {
            card.always.clone()
        } else {
            None
        },
        command_note: if with_note {
            Some(command_note(card, with_always && card.always.is_some())?)
        } else {
            None
        },
    };
    fields.validate_for(true).map_err(malformed)?;
    Ok(CardRequest {
        kind: CardKind::SandboxEscape,
        require_presence: None,
        everyday: None,
        sandbox_escape: fields,
    })
}

fn command_note(card: &Card, offers_always: bool) -> Result<CommandNote, ConsentError> {
    let program = || {
        [(
            card.program.clone(),
            cortexkit_causes::Value::name(&card.program),
        )]
    };
    let mut clauses = vec![words::ONLY_THIS_PROGRAM_RUNS_OUTSIDE.fixed()];
    for (flag, wording) in [
        (Broad::AnyFolder, words::PROGRAM_DOOR_ANY_FOLDER),
        (Broad::WholeLogin, words::PROGRAM_DOOR_WHOLE_LOGIN),
        (
            Broad::RunsProjectCode,
            // The longer sentence names a choice that this card has to offer.
            if offers_always {
                words::PROGRAM_DOOR_PROJECT_CODE
            } else {
                words::PROGRAM_DOOR_PROJECT_FILES
            },
        ),
    ] {
        if card.broad.contains(&flag) {
            clauses.push(wording.text(program()));
        }
    }
    if card.pin_changed {
        clauses.push(words::PROGRAM_DOOR_PIN_CHANGED.text(program()));
    }
    let mut text = String::new();
    let mut parts = Vec::new();
    for clause in clauses {
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&clause.english);
        parts.push(
            clause
                .words
                .ok_or_else(|| malformed("invalid door card phrase"))?,
        );
    }
    let words = if parts.len() == 1 {
        parts.remove(0)
    } else {
        cortexkit_causes::Text::from_json(&json!({"join": "sentences", "of": parts}))
            .map_err(|_| malformed("invalid door card phrases"))?
    };
    Ok(CommandNote { text, words })
}

fn decode(card: &FiledCard, record: Value) -> Result<Option<CardAnswer>, ConsentError> {
    let Some(fields) = &card.fields else {
        return sudo_consent::decode(&card.id, &record);
    };
    if record.get("elicitation_id").and_then(Value::as_str) != Some(card.id.as_str()) {
        return Err(malformed("door card answer has a different elicitation_id"));
    }
    let record: RequesterRecord = serde_json::from_value(record)
        .map_err(|_| malformed("the door card record is not understood"))?;
    if &record.sandbox_escape != fields {
        return Err(malformed("door card answer has different request fields"));
    }
    let invalid = || malformed("the door card answer is not understood");
    let answer = match record.state.as_str() {
        "pending" => return Ok(None),
        "expired" => CardAnswer::Negative(NegativeAnswer::Expired),
        "answered" if sandbox_escape::answered_by_person(&record.metadata) => {
            let flag = record.metadata.get("include_worktrees");
            match record.answered_choice_id.as_deref() {
                Some("decline") if flag.is_none() => CardAnswer::Negative(NegativeAnswer::Declined),
                Some("run_once") if flag.is_none() => CardAnswer::RunOnce {
                    elicitation_id: card.id.clone(),
                    report: None,
                },
                Some("always_programs") => {
                    let offer = fields.always_programs.as_ref().ok_or_else(invalid)?;
                    let include_worktrees = match (offer.worktrees.is_some(), flag) {
                        (true, Some(flag)) => flag.as_bool().ok_or_else(invalid)?,
                        (false, None) => false,
                        _ => return Err(invalid()),
                    };
                    CardAnswer::Always {
                        elicitation_id: card.id.clone(),
                        include_worktrees,
                    }
                }
                _ => return Err(invalid()),
            }
        }
        _ => return Err(invalid()),
    };
    Ok(Some(answer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SandboxMode;
    use crate::subc::ConsentFuture;
    use aft_engine::sandbox_spawn::sandbox_escape::AlwaysPrograms;
    use std::sync::Mutex;

    fn card() -> Card {
        Card {
            command: "AWS_PROFILE= AWS_REGION=(hidden) terraform $'plan\\nnow'".into(),
            cwd: "/example/project".into(),
            shell: "/bin/zsh".into(),
            level: SandboxMode::Strict,
            background: true,
            reason: String::new(),
            program: "terraform".into(),
            broad: &[Broad::WholeLogin, Broad::RunsProjectCode],
            pin_changed: true,
            always: None,
            sudo_fingerprint: None,
        }
    }

    #[test]
    fn program_door_card_note_joins_all_applicable_approved_phrases() {
        let mut card = card();
        // Without the choice "Always allow", the note doesn't speak of it.
        let plain = request(&card, "key".into(), true, false).unwrap();
        let note = plain.sandbox_escape.command_note.unwrap();
        let words = json!(note.words);
        assert!(note
            .text
            .contains("\"terraform\" runs files from this project. \"terraform\" has"));
        assert_eq!(words["of"][2]["code"], "program_door_runs_project_files");
        card.always = Some(AlwaysPrograms {
            project_root: "/example/project".into(),
            programs: vec!["/usr/bin/terraform".into()],
            worktrees: None,
        });
        let request = request(&card, "key".into(), true, true).unwrap();
        let fields = request.sandbox_escape;
        let note = fields.command_note.as_ref().unwrap();
        let words = json!(note.words);
        assert_eq!(note.text, concat!(
            "Only this program runs outside the sandbox. The rest of the command stays inside. ",
            "\"terraform\" can change everything that your login can change. ",
            "\"terraform\" runs files from this project. With \"Always allow\", a Fonso can run anything outside the sandbox through it. ",
            "\"terraform\" has changed since you allowed it."
        ));
        assert_eq!(words["join"], "sentences");
        assert_eq!(
            words["of"][0],
            json!({"code": "only_this_program_runs_outside"})
        );
        for (index, (code, english)) in [
            ("program_door_can_change_whole_login", "\"terraform\" can change everything that your login can change."),
            ("program_door_runs_project_code", "\"terraform\" runs files from this project. With \"Always allow\", a Fonso can run anything outside the sandbox through it."),
            ("program_door_pin_changed", "\"terraform\" has changed since you allowed it."),
        ].into_iter().enumerate() {
            let phrase = &words["of"][index + 1];
            assert_eq!(phrase["code"], code);
            super::super::card_words::tests::check_text(&json!(english), phrase);
        }
        assert!(note.text.chars().count() < 500);
        assert_eq!(fields.reason, "");
        assert_eq!(fields.shell, "/bin/zsh");
        assert!(fields.background);
        assert!(fields.validate_for(true).is_ok());
        assert!(fields.validate().is_err());
        let mut with_partly_read = fields;
        with_partly_read.partly_read = Some(true);
        assert!(with_partly_read.validate_for(true).is_err());
    }

    struct Transport {
        note: bool,
        requests: Mutex<Vec<Value>>,
    }

    impl ConsentTransport for Transport {
        fn call(&self, call: ConsentCall) -> ConsentFuture {
            match call.method {
                "consent.request" => {
                    let mut requests = self.requests.lock().unwrap();
                    requests.push(call.params);
                    let id = format!("el_{}", requests.len());
                    Box::pin(async move { Ok(json!({"elicitation_id": id})) })
                }
                "consent.get" => {
                    let mut record = self.requests.lock().unwrap()[0].clone();
                    record["elicitation_id"] = json!("el_1");
                    record["state"] = json!("expired");
                    Box::pin(async move { Ok(record) })
                }
                _ => panic!("unexpected method {}", call.method),
            }
        }

        fn sandbox_escape_command_note(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> {
            let note = self.note;
            Box::pin(async move { note })
        }
    }

    #[tokio::test]
    async fn program_door_cards_use_fresh_keys_and_distinguish_expired_from_a_bad_read() {
        for with_note in [false, true] {
            let transport = Transport {
                note: with_note,
                requests: Mutex::default(),
            };
            let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
                "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
                "ref": "program-door-card", "scope_epoch": 1, "kind": "head", "owner_authorized": true
            })).unwrap();
            let cards = DoorCards {
                transport: &transport,
                scope: AuthorizationStamp::from(&stamp),
                project_root: "/example/project".into(),
                session: "program-door-card".into(),
            };
            let card = card();
            let first = cards.file(&card).await.unwrap();
            let second = cards.file(&card).await.unwrap();
            let first_fields = first.fields.as_ref().unwrap();
            assert_ne!(
                first_fields.call_key,
                second.fields.as_ref().unwrap().call_key
            );
            assert_eq!(first_fields.reason, "");
            assert_eq!(first_fields.command_note.is_some(), with_note);
            assert!(matches!(
                cards.read(&first, None).await.unwrap(),
                Some(CardAnswer::Negative(NegativeAnswer::Expired))
            ));
            assert!(
                cards.read(&second, None).await.is_err(),
                "a result for a different card isn't an answer"
            );
        }
    }
}

#[cfg(all(test, feature = "test-hooks"))]
#[path = "program_door_lifetime_tests.rs"]
mod lifetime_tests;
