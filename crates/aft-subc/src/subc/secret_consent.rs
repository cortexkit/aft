//! The secret vault seam as the subc dispatch path sees it.
//!
//! This module is where a stamped route becomes an eligibility answer. It
//! reads the daemon's [`RouteIdentity`], so it lives beside the rest of the
//! route policy instead of in the route-agnostic `crate::secret` types.
//!
//! A call is eligible in exactly three forms, and every other call is
//! ineligible and never asks the vault:
//!
//! 1. **Direct Head**: a Classic call whose route carries the head agent's own
//!    stamp. Both scopes are that stamp.
//! 2. **Direct Worker**: the same for a worker's stamp. Both scopes are the
//!    worker's own `(owner, Worker, ref, epoch)`, so a worker's grant never
//!    covers its head or a sibling.
//! 3. **Bound codemode**: a Codemode call `codemode::admit` already bound to a
//!    live head route. The lifetime scope is the run's own Ephemeral stamp; the
//!    authorization scope is the head route's.
//!
//! Ineligible: no stamp, a standalone call, a plugin-only route, another
//! owner, a flow-read or rich-UI route, and any Ephemeral stamp on a
//! non-codemode identity (parented or not).
//!
//! Both scopes are rebuilt from the daemon's stamp on every call. A background
//! command resolves them once at launch and keeps the owned values, which is
//! why [`CallScopes`] holds plain data rather than borrowing a route.

use super::{carrier_read_only, flow_read, tool_provider, RouteIdentity};
use crate::secret::consent::{card_end_ms, CancellationReason, CardKey, Detached};
use crate::secret::eligibility::{alfonso_of_kind, COMMAND_SCOPE_KINDS};
#[cfg(any(test, feature = "test-hooks"))]
use crate::secret::file_consent;
#[cfg(any(test, feature = "test-hooks"))]
use crate::secret::LabelOutcome;
use crate::secret::{
    CallScopes, ConsentOutcome, EligibilityForm, Ineligibility, SecretConsentRequest, SecretScope,
};
use std::sync::Arc;
use std::time::Duration;
use subc_protocol::call_mode::CallMode;
use subc_protocol::scope::ScopeKind;
#[cfg(any(test, feature = "test-hooks"))]
use subc_protocol::scope::ScopeStamp;

const SECRET_CONSENT_TIMEOUT: Duration = Duration::from_secs(10);
pub const SECRET_AWAIT_CAP: Duration = Duration::from_secs(120);
pub const SECRET_PENDING_BACKOFF: Duration = Duration::from_millis(50);
/// The pauses while the approval service can't be reached: each is twice as long
/// as the one before. A restart of that service, or of the service that knows
/// the chats, must not end an open card.
const UNREACHABLE_BACKOFF: Duration = Duration::from_secs(2);
const UNREACHABLE_BACKOFF_CAP: Duration = Duration::from_secs(60);

pub(super) use crate::secret::call_context::FetchReplyDeadline;

/// Use the daemon connection that files filesystem-access questions with
/// Cingulate as its reserved AFT module principal. Retain each secret card's id
/// so a held call waits for the existing card instead of filing another.
pub fn install_subc_transport(transport: Arc<dyn super::consent::ConsentTransport>) {
    crate::local_secret::approval::install_transport(transport.clone());
    *SEALED_TEXT_TRANSPORT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(transport.clone());
    crate::secret::consent::install_transport(Some(Arc::new(SubcSecretConsent {
        transport,
        runtime: tokio::runtime::Handle::current(),
        cards: Default::default(),
    })));
}

static SEALED_TEXT_TRANSPORT: std::sync::Mutex<Option<Arc<dyn super::consent::ConsentTransport>>> =
    std::sync::Mutex::new(None);

/// Scope, project root and session captured by the approval broker for its calls.
#[derive(Clone)]
pub(crate) struct SealedTextConsentContext {
    pub scope: SecretScope,
    pub project_root: std::path::PathBuf,
    pub session: String,
}

/// Transport failures are separate from the codec's typed delivery failures.
/// Peer error messages are intentionally not retained: they may quote input.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SealedTextConsentError {
    Unavailable,
    ScopeGone,
    Refused {
        code: String,
    },
    Codec(crate::local_secret::sealed_text::SealedTextError),
    InvalidReply,
    /// The answer was read, but the approval service didn't confirm that it
    /// deleted the sealed text. AFT doesn't use such an answer.
    NotReleased(Box<SealedTextConsentError>),
}

/// Transport-only access to typed cards. The broker owns the id and key, and
/// decides when to wait again, open an answer, end a card or withdraw it.
pub(crate) struct SealedTextConsent {
    transport: Arc<dyn super::consent::ConsentTransport>,
    context: SealedTextConsentContext,
}

impl SealedTextConsent {
    #[cfg(test)]
    pub(crate) fn with_test_transport(
        context: SealedTextConsentContext,
        transport: Arc<dyn super::consent::ConsentTransport>,
    ) -> Self {
        Self { transport, context }
    }

    pub fn new(context: SealedTextConsentContext) -> Result<Self, SealedTextConsentError> {
        let transport = SEALED_TEXT_TRANSPORT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or(SealedTextConsentError::Unavailable)?;
        Ok(Self { transport, context })
    }

    async fn call(
        &self,
        method: &'static str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, SealedTextConsentError> {
        let stamp = self.context.scope.stamp();
        self.call_in_scope(
            subc_protocol::scope::ScopeSelector::new(
                stamp.owner.clone(),
                stamp.scope_ref.clone(),
                Some(stamp.scope_epoch),
            ),
            method,
            params,
            timeout,
        )
        .await
    }

    async fn call_in_scope(
        &self,
        scope: subc_protocol::scope::ScopeSelector,
        method: &'static str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, SealedTextConsentError> {
        let call = super::consent::ConsentCall {
            scope,
            project_root: self.context.project_root.clone(),
            session: self.context.session.clone(),
            method,
            params,
            timeout,
        };
        super::card_words::file(&*self.transport, call, |call| async move {
            tokio::time::timeout(timeout, self.transport.call(call))
                .await
                .map_err(|_| {
                    super::consent::ConsentError::Unavailable("consent request timed out".into())
                })?
        })
        .await
        .map_err(|error| match error {
            super::consent::ConsentError::Unavailable(_) => SealedTextConsentError::Unavailable,
            super::consent::ConsentError::ScopeGone(_) => SealedTextConsentError::ScopeGone,
            super::consent::ConsentError::Refused { code, .. } => {
                SealedTextConsentError::Refused { code }
            }
        })
    }

    pub async fn request(
        &self,
        params: serde_json::Value,
        key: &crate::local_secret::sealed_text::SealedText,
    ) -> Result<String, SealedTextConsentError> {
        let params = crate::local_secret::sealed_text::request_params(params, key)
            .map_err(SealedTextConsentError::Codec)?;
        let reply = self
            .call("consent.request", params, SECRET_CONSENT_TIMEOUT)
            .await?;
        decode_secret_elicitation(&reply)
            .map(str::to_owned)
            .ok_or(SealedTextConsentError::InvalidReply)
    }

    pub async fn get(
        &self,
        elicitation_id: &str,
    ) -> Result<serde_json::Value, SealedTextConsentError> {
        self.read(elicitation_id, None).await
    }

    pub async fn await_answer(
        &self,
        elicitation_id: &str,
        hold: Duration,
    ) -> Result<serde_json::Value, SealedTextConsentError> {
        self.read(elicitation_id, Some(hold.min(SECRET_AWAIT_CAP)))
            .await
    }

    /// Recovery can forget a card after any reply to its withdrawal request,
    /// even not-found or refusal. No reply (including an unreachable old scope)
    /// leaves the row for retry until its recorded expiry.
    pub async fn withdraw(&self, elicitation_id: &str) -> crate::local_secret::cards::Withdrawal {
        let stamp =
            crate::local_secret::cards::AuthorizationStamp::from(self.context.scope.stamp());
        self.withdraw_in_scope(&stamp, elicitation_id, false).await
    }

    /// Startup recovery must use the recorded authorization, never the new
    /// broker's route identity. Project/session context remains in memory only.
    pub async fn withdraw_recorded(
        &self,
        card: &crate::local_secret::cards::PendingCard,
    ) -> crate::local_secret::cards::Withdrawal {
        self.withdraw_in_scope(&card.scope, &card.elicitation_id, false)
            .await
    }

    pub(crate) async fn withdraw_person_stopped(
        &self,
        card: &crate::local_secret::cards::PendingCard,
    ) -> crate::local_secret::cards::Withdrawal {
        self.withdraw_in_scope(&card.scope, &card.elicitation_id, true)
            .await
    }

    async fn withdraw_in_scope(
        &self,
        stamp: &crate::local_secret::cards::AuthorizationStamp,
        elicitation_id: &str,
        person_stopped: bool,
    ) -> crate::local_secret::cards::Withdrawal {
        use crate::local_secret::cards::Withdrawal;
        let params = super::person_stop::params(
            self.transport.as_ref(),
            elicitation_id,
            person_stopped,
            SECRET_CONSENT_TIMEOUT,
        )
        .await;
        match self
            .call_in_scope(
                stamp.selector(),
                "consent.withdraw",
                params,
                SECRET_CONSENT_TIMEOUT,
            )
            .await
        {
            Ok(_)
            | Err(SealedTextConsentError::Refused { .. } | SealedTextConsentError::ScopeGone) => {
                Withdrawal::Replied
            }
            Err(_) => Withdrawal::Unavailable,
        }
    }

    async fn read(
        &self,
        elicitation_id: &str,
        hold: Option<Duration>,
    ) -> Result<serde_json::Value, SealedTextConsentError> {
        let mut params = crate::local_secret::sealed_text::release_params(elicitation_id);
        let (method, timeout) = if let Some(hold) = hold {
            params["timeout_ms"] = serde_json::json!(hold.as_millis() as u64);
            ("consent.await", hold + SECRET_CONSENT_TIMEOUT)
        } else {
            ("consent.get", SECRET_CONSENT_TIMEOUT)
        };
        let record = self.call(method, params, timeout).await?;
        // Delete sealed inputs before returning to a caller that may reject or
        // fail to open them. Even a malformed or missing answered input is released.
        if record.get("answer_inputs").is_some() || record["state"].as_str() == Some("answered") {
            self.call(
                "consent.release_inputs",
                crate::local_secret::sealed_text::release_params(elicitation_id),
                SECRET_CONSENT_TIMEOUT,
            )
            .await
            .map_err(|error| SealedTextConsentError::NotReleased(Box::new(error)))?;
        }
        Ok(record)
    }
}

#[cfg(test)]
mod sealed_text_transport_tests {
    use super::*;
    use crate::local_secret::sealed_text::{
        fixtures::{fixture_key, fixture_record},
        SealedTextError,
    };
    use serde::Deserialize;
    use serde_json::{json, Value};

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ById {
        elicitation_id: String,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Await {
        elicitation_id: String,
        timeout_ms: u64,
    }

    fn accepts(method: &str, params: Value) -> bool {
        match method {
            "consent.request" => {
                crate::local_secret::approval::validate_filed_card(&params).is_ok()
            }
            "consent.await" => serde_json::from_value::<Await>(params)
                .is_ok_and(|p| p.elicitation_id == "el_1" && p.timeout_ms <= 120_000),
            "consent.get" | "consent.withdraw" | "consent.release_inputs" => {
                serde_json::from_value::<ById>(params).is_ok_and(|p| p.elicitation_id == "el_1")
            }
            _ => false,
        }
    }

    struct StrictCards {
        calls: std::sync::Mutex<Vec<super::super::consent::ConsentCall>>,
        record: Value,
        release_fails: bool,
    }
    impl super::super::consent::ConsentTransport for StrictCards {
        fn owns_card_check_setting(
            &self,
            _: Duration,
        ) -> super::super::consent::presence::CapabilityFuture {
            Box::pin(async { true })
        }

        fn call(
            &self,
            call: super::super::consent::ConsentCall,
        ) -> super::super::consent::ConsentFuture {
            let valid = accepts(call.method, call.params.clone());
            let reply = if !valid || (call.method == "consent.release_inputs" && self.release_fails)
            {
                Err(super::super::consent::ConsentError::Refused {
                    code: "elicitation_invalid_request".into(),
                    message: "invalid".into(),
                })
            } else {
                Ok(match call.method {
                    "consent.request" => json!({"elicitation_id": "el_1"}),
                    "consent.get" | "consent.await" => self.record.clone(),
                    "consent.release_inputs" => json!({}),
                    "consent.withdraw" => json!({"kind": "consent", "state": "withdrawn"}),
                    _ => unreachable!(),
                })
            };
            self.calls.lock().unwrap().push(call);
            Box::pin(async move { reply })
        }
    }

    fn client(record: Value, release_fails: bool) -> (SealedTextConsent, Arc<StrictCards>) {
        let stamp: ScopeStamp = serde_json::from_value(json!({
            "owner": {"kind": "reserved", "module_id": "prefrontal-core"},
            "ref": "typed-card", "scope_epoch": 7, "kind": "worker", "owner_authorized": true
        }))
        .unwrap();
        let fake = Arc::new(StrictCards {
            calls: Default::default(),
            record,
            release_fails,
        });
        (
            SealedTextConsent {
                transport: fake.clone(),
                context: SealedTextConsentContext {
                    scope: SecretScope::from_stamp(&stamp),
                    project_root: std::path::PathBuf::from("/project"),
                    session: "typed-card".into(),
                },
            },
            fake,
        )
    }

    fn card_params() -> Value {
        json!({"kind":"consent","title":"Title","prompt":"Body",
            "options":[{"id":"allow_once","label":"Allow once","effect":"grant"},{"id":"decline","label":"Decline","effect":"decline"}],
            "default":"decline","urgency":"normal","on_expiry":"deny","material_damage":false,
            "late_execution":"notify_only","scope":{},"target":{"kind":"test","label":"Target"},"expires_in_ms":600000})
    }

    struct ScriptedWithdrawal {
        calls: std::sync::Mutex<Vec<super::super::consent::ConsentCall>>,
        // No scripted answer simulates a transport that never replies.
        answer: std::sync::Mutex<Option<Result<Value, super::super::consent::ConsentError>>>,
    }

    impl super::super::consent::ConsentTransport for ScriptedWithdrawal {
        fn call(
            &self,
            call: super::super::consent::ConsentCall,
        ) -> super::super::consent::ConsentFuture {
            assert_eq!(call.method, "consent.withdraw");
            assert!(accepts(call.method, call.params.clone()));
            self.calls.lock().unwrap().push(call);
            let answer = self.answer.lock().unwrap().take();
            Box::pin(async move {
                match answer {
                    Some(answer) => answer,
                    None => std::future::pending().await,
                }
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn local_secret_withdraw_uses_snake_case_scope_and_distinguishes_no_reply() {
        use super::super::consent::ConsentError;
        use crate::local_secret::cards::Withdrawal;
        for (answer, expected) in [
            (Some(Ok(json!({"state": "withdrawn"}))), Withdrawal::Replied),
            (Some(Ok(json!({"state": "not_found"}))), Withdrawal::Replied),
            (
                Some(Err(ConsentError::Refused {
                    code: "not_found".into(),
                    message: "gone".into(),
                })),
                Withdrawal::Replied,
            ),
            (
                Some(Err(ConsentError::Refused {
                    code: "denied".into(),
                    message: "denied".into(),
                })),
                Withdrawal::Replied,
            ),
            (
                Some(Err(ConsentError::Unavailable("offline".into()))),
                Withdrawal::Unavailable,
            ),
            (
                Some(Err(ConsentError::ScopeGone("ended".into()))),
                Withdrawal::Replied,
            ),
            (None, Withdrawal::Unavailable),
        ] {
            let (mut client, _) = client(Value::Null, false);
            let fake = Arc::new(ScriptedWithdrawal {
                calls: Default::default(),
                answer: std::sync::Mutex::new(answer),
            });
            client.transport = fake.clone();
            assert_eq!(client.withdraw("el_1").await, expected);
            let calls = fake.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].params, json!({"elicitation_id": "el_1"}));
            assert_eq!(calls[0].scope.owner, client.context.scope.stamp().owner);
            assert_eq!(calls[0].scope.scope_ref, "typed-card");
            assert_eq!(calls[0].scope.scope_epoch, Some(7));
        }
    }

    #[tokio::test]
    async fn local_secret_disabled_start_withdraws_only_existing_cards() {
        use crate::local_secret::cards::{self, AuthorizationStamp, PendingCard};

        let _serial = crate::secret::consent::TEST_TRANSPORT_LOCK.lock().unwrap();
        assert!(!crate::local_secret::setting::enabled(
            &crate::config::Config::default()
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let (client, transport) = client(fixture_record(), false);
        {
            let db = crate::db::open(&path).unwrap();
            cards::record(
                &db,
                &PendingCard {
                    elicitation_id: "el_1".into(),
                    scope: AuthorizationStamp::from(client.context.scope.stamp()),
                    expires_at_ms: i64::MAX,
                },
            )
            .unwrap();
        }
        crate::local_secret::approval::install_transport(transport.clone());
        let app = Arc::new(crate::context::App::default());
        let db = app.open_db(&path).unwrap();
        recover_local_cards(&db, probe_local_cards(&db))
            .expect("a pending card starts recovery on the open database")
            .await;
        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].method, "consent.withdraw");
        assert_eq!(calls[0].params, json!({"elicitation_id": "el_1"}));
        assert!(cards::pending(&db.lock().unwrap()).unwrap().is_empty());
    }

    #[tokio::test]
    async fn local_secret_disabled_start_with_no_cards_never_recovers_or_writes() {
        let _serial = crate::secret::consent::TEST_TRANSPORT_LOCK.lock().unwrap();
        assert!(!crate::local_secret::setting::enabled(
            &crate::config::Config::default()
        ));
        let dir = tempfile::tempdir().unwrap();
        let (_, transport) = client(fixture_record(), false);
        crate::local_secret::approval::install_transport(transport.clone());
        let app = crate::context::App::default();
        let path = dir.path().join("aft.db");
        let db = app.open_db(&path).unwrap();
        let snapshot = || {
            let mut files: Vec<_> = std::fs::read_dir(dir.path())
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    let name = entry.file_name();
                    // SQLite shared memory may update reader bookkeeping.
                    let bytes = matches!(name.to_str(), Some("aft.db" | "aft.db-wal"))
                        .then(|| std::fs::read(entry.path()).unwrap());
                    (name, bytes)
                })
                .collect();
            files.sort_unstable_by(|a, b| a.0.cmp(&b.0));
            files
        };
        let before = snapshot();
        assert!(recover_local_cards(&db, probe_local_cards(&db)).is_none());
        assert_eq!(snapshot(), before, "the empty probe must not write");
        assert!(transport.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn local_secret_startup_withdraws_old_cards_not_the_new_route_scope() {
        use super::super::consent::ConsentError;
        use crate::local_secret::cards::{self, AuthorizationStamp, PendingCard};
        for answer in [
            Ok(json!({"state": "not_found"})),
            Err(ConsentError::Refused {
                code: "not_found".into(),
                message: "gone".into(),
            }),
        ] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("aft.db");
            let (mut client, _) = client(Value::Null, false);
            let mut scope = AuthorizationStamp::from(client.context.scope.stamp());
            scope.scope_ref = "previous-process".into();
            scope.scope_epoch = 3;
            let recorded = PendingCard {
                elicitation_id: "el_1".into(),
                scope,
                expires_at_ms: 1000,
            };
            {
                let old = crate::db::open(&path).unwrap();
                cards::record(&old, &recorded).unwrap();
            }
            let db = Arc::new(crate::db::DbMutex::new(crate::db::open(&path).unwrap()));
            let fake = Arc::new(ScriptedWithdrawal {
                calls: Default::default(),
                answer: std::sync::Mutex::new(Some(answer)),
            });
            client.transport = fake.clone();
            let recovery = cards::withdraw_pending(&db, 1, |card| {
                let client = &client;
                async move { client.withdraw_recorded(&card).await }
            })
            .await
            .unwrap();
            assert_eq!(recovery, cards::Recovery { ended: 1, retry: 0 });
            assert!(cards::pending(&db.lock().unwrap()).unwrap().is_empty());
            let calls = fake.calls.lock().unwrap();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].scope.scope_ref, "previous-process");
            assert_eq!(calls[0].scope.scope_epoch, Some(3));
            assert_eq!(calls[0].scope.owner, recorded.scope.owner);
        }
    }

    #[tokio::test]
    async fn await_and_get_release_before_successful_open() {
        for get in [false, true] {
            let (client, fake) = client(fixture_record(), false);
            let key = fixture_key(1024);
            let id = client.request(card_params(), &key).await.unwrap();
            let record = if get {
                client.get(&id).await
            } else {
                client.await_answer(&id, Duration::from_secs(300)).await
            }
            .unwrap();
            let calls = fake.calls.lock().unwrap();
            assert_eq!(
                calls.iter().map(|c| c.method).collect::<Vec<_>>(),
                [
                    "consent.request",
                    if get { "consent.get" } else { "consent.await" },
                    "consent.release_inputs"
                ]
            );
            assert_eq!(calls[0].params["inputs"], json!([key.input()]));
            assert!(calls[0].params.get("everyday").is_none());
            assert_eq!(calls[2].params, json!({"elicitation_id": "el_1"}));
            for call in calls.iter() {
                assert_eq!(call.scope.scope_epoch, Some(7));
                assert_eq!(call.project_root, std::path::PathBuf::from("/project"));
                assert_eq!(call.session, "typed-card");
            }
            // The caller cannot open the reply until the release call above completed.
            assert_eq!(
                key.open(&id, 0, &record).unwrap().as_slice(),
                b"invented-sudo-password"
            );
        }
    }

    #[tokio::test]
    async fn read_releases_even_when_open_will_fail() {
        for get in [false, true] {
            for bad in ["missing", "malformed", "oversized", "authentication"] {
                let mut record = fixture_record();
                match bad {
                    "missing" => {
                        record.as_object_mut().unwrap().remove("answer_inputs");
                    }
                    "malformed" => record["answer_inputs"] = Value::Null,
                    "authentication" => {
                        record["answer_inputs"][0]["ciphertext"] =
                            json!("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA")
                    }
                    "oversized" => {}
                    _ => unreachable!(),
                }
                let (client, fake) = client(record, false);
                let record = if get {
                    client.get("el_1").await
                } else {
                    client.await_answer("el_1", Duration::ZERO).await
                }
                .unwrap();
                assert_eq!(
                    fake.calls.lock().unwrap().last().unwrap().method,
                    "consent.release_inputs"
                );
                let error = fixture_key(if bad == "oversized" { 20 } else { 1024 })
                    .open("el_1", 0, &record)
                    .unwrap_err();
                assert_eq!(error.code(), "secret_not_delivered");
                assert_ne!(error, SealedTextError::InvalidCard);
            }
        }
    }

    #[tokio::test]
    async fn pending_read_keeps_inputs_and_failed_release_returns_no_record() {
        let (pending, fake) = client(json!({"kind": "consent", "state": "pending"}), false);
        assert_eq!(pending.get("el_1").await.unwrap()["state"], "pending");
        assert_eq!(fake.calls.lock().unwrap().len(), 1);
        let (failed, fake) = client(fixture_record(), true);
        assert!(matches!(
            failed.get("el_1").await,
            Err(SealedTextConsentError::NotReleased(error))
                if matches!(*error, SealedTextConsentError::Refused { .. })
        ));
        assert_eq!(fake.calls.lock().unwrap().len(), 2);
    }

    #[test]
    fn strict_cingulate_rejects_unknown_members_and_other_id_spellings() {
        let key = fixture_key(1024);
        let request =
            crate::local_secret::sealed_text::request_params(card_params(), &key).unwrap();
        for method in [
            "consent.request",
            "consent.await",
            "consent.get",
            "consent.withdraw",
            "consent.release_inputs",
        ] {
            let base = match method {
                "consent.request" => request.clone(),
                "consent.await" => json!({"elicitation_id": "el_1", "timeout_ms": 0}),
                _ => json!({"elicitation_id": "el_1"}),
            };
            assert!(accepts(method, base.clone()), "{method}");
            for spelling in [
                "elicitationId",
                "elicitationID",
                "Elicitation_id",
                "unknown",
            ] {
                let mut bad = base.clone();
                bad.as_object_mut().unwrap().remove("elicitation_id");
                bad[spelling] = json!("el_1");
                assert!(!accepts(method, bad), "{method} {spelling}");
            }
            let mut unknown = base;
            unknown["extra"] = json!(true);
            assert!(!accepts(method, unknown), "{method}");
        }
    }
}

pub struct SubcSecretConsent {
    pub transport: Arc<dyn super::consent::ConsentTransport>,
    pub runtime: tokio::runtime::Handle,
    pub cards: tokio::sync::Mutex<std::collections::HashMap<CardKey, Arc<CardSlot>>>,
}

/// A card and, once it is filed, its id. The wait for an answer locks the card
/// for up to two minutes at a time, so the id can be read without that lock.
pub struct CardSlot {
    card: tokio::sync::Mutex<Card>,
    filed: tokio::sync::watch::Sender<Option<String>>,
}

impl std::ops::Deref for CardSlot {
    type Target = tokio::sync::Mutex<Card>;

    fn deref(&self) -> &Self::Target {
        &self.card
    }
}

pub struct Card {
    expiry: tokio::time::Instant,
    statement: String,
    elicitation: Option<String>,
    pub answered: Option<ConsentOutcome>,
    pub warned_unreadable: bool,
    bus_watch: Option<crate::late_result_bus::readers::CardWatch>,
}

pub fn consent_unavailable(detail: &str) -> ConsentOutcome {
    ConsentOutcome::Unavailable {
        detail: detail.into(),
    }
}

/// The only part of a failed call that may be logged.
fn error_code(error: &super::consent::ConsentError) -> &str {
    match error {
        super::consent::ConsentError::Refused { code, .. } => code,
        super::consent::ConsentError::ScopeGone(_) => "scope_gone",
        super::consent::ConsentError::Unavailable(_) => "unavailable",
    }
}

fn log_secret_card(request: &SecretConsentRequest, id: &str, reason: Option<CancellationReason>) {
    use base64::Engine;
    #[derive(serde::Deserialize)]
    struct Target {
        host: String,
    }
    #[derive(serde::Deserialize)]
    struct Metadata {
        #[serde(rename = "use")]
        target: Option<Target>,
        request_expires_at_ms: Option<u64>,
    }
    // Decode only public card metadata; neither the statement nor unknown
    // fields belong in diagnostics, including when parsing fails.
    let metadata = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(&request.statement_b64url)
        .ok()
        .map(zeroize::Zeroizing::new)
        .and_then(|bytes| serde_json::from_slice::<Metadata>(&bytes).ok());
    let host = metadata
        .as_ref()
        .and_then(|metadata| metadata.target.as_ref())
        .map_or("unknown", |target| target.host.as_str());
    let expires = metadata
        .as_ref()
        .and_then(|metadata| metadata.request_expires_at_ms)
        .or(request.expires_at_ms)
        .map_or_else(|| "unknown".to_owned(), |expires| expires.to_string());
    let event = if reason.is_some() {
        "withdrawn"
    } else {
        "filed"
    };
    let reason = reason.map_or(String::new(), |reason| format!(" reason={}", reason.code()));
    crate::slog_info!(
        "secret consent card {event}: request_id={:?} card_id={id:?} label={:?} host={host:?} expires_at_ms={expires}{reason}",
        request.request_id,
        request.label,
    );
}

/// Generic secret cards have `el_` ids and their own states; filesystem
/// permission cards use a different response contract.
pub fn decode_secret_elicitation(result: &serde_json::Value) -> Option<&str> {
    result
        .as_object()
        .filter(|object| object.len() == 1)?
        .get("elicitation_id")?
        .as_str()
        .filter(|id| id.starts_with("el_") && id.len() > 3)
}

/// The choice on a key card that was answered in the app on this computer. Such
/// a record has no `secret_use_answer`: that one holds the signed answer of a
/// phone or of a paired computer, and a record that lacks it there is broken.
/// The app has told the vault before, and the vault still decides whether it
/// releases the key.
pub(crate) fn desktop_choice(record: &serde_json::Value) -> Option<&str> {
    let elsewhere = ["secret_use_answer", "answered_device"]
        .iter()
        .any(|member| record.get(member).is_some());
    if elsewhere || record["answered_surface"].as_str() != Some("operator_app") {
        return None;
    }
    record["answered_choice_id"].as_str()
}

pub fn decode_secret_record(record: &serde_json::Value, request_id: &str) -> ConsentOutcome {
    if record.get("kind").and_then(serde_json::Value::as_str) != Some("secret_use") {
        return consent_unavailable("Cingulate did not return a secret-use card");
    }
    match record.get("state").and_then(serde_json::Value::as_str) {
        Some("pending") => ConsentOutcome::Pending,
        Some("answered") => {
            let answer = &record["secret_use_answer"];
            let decision = if let Some(items) = answer.get("items") {
                let Some(items) = items.as_array() else {
                    return ConsentOutcome::Indeterminate;
                };
                let mut matching = items
                    .iter()
                    .filter(|item| item["request_id"].as_str() == Some(request_id));
                let decision = matching.next().and_then(|item| item["decision"].as_str());
                if matching.next().is_some() {
                    return ConsentOutcome::Indeterminate;
                }
                decision
            } else {
                answer["decision"]
                    .as_str()
                    .or_else(|| desktop_choice(record))
            };
            if decision == Some("allow") {
                if answer["duration"].as_str() == Some("once") {
                    ConsentOutcome::AnsweredOnce
                } else {
                    ConsentOutcome::Answered
                }
            } else if decision == Some("decline") {
                ConsentOutcome::Declined
            } else {
                ConsentOutcome::Indeterminate
            }
        }
        Some("expired") => ConsentOutcome::Expired,
        Some("withdrawn") => ConsentOutcome::Cancelled,
        _ => consent_unavailable("Cingulate returned an unknown secret-use card state"),
    }
}

impl SubcSecretConsent {
    async fn withdraw_card(
        &self,
        request: &SecretConsentRequest,
        id: &str,
        reason: CancellationReason,
    ) {
        let result = self
            .call(
                request,
                "consent.withdraw",
                serde_json::json!({"elicitation_id": id}),
                SECRET_CONSENT_TIMEOUT,
            )
            .await;
        let withdrawn = if matches!(result, Err(super::consent::ConsentError::ScopeGone(_))) {
            // The authenticated filer owns the card even after its scoped
            // route can no longer bind. Withdraw without reopening the scope.
            tokio::time::timeout(
                SECRET_CONSENT_TIMEOUT,
                self.transport
                    .withdraw_idle(id.to_owned(), SECRET_CONSENT_TIMEOUT),
            )
            .await
            .is_ok_and(|result| result.is_ok())
        } else {
            result.is_ok()
        };
        if !withdrawn {
            crate::slog_warn!("secret consent withdrawal failed");
        } else {
            log_secret_card(request, id, Some(reason));
        }
    }

    async fn call(
        &self,
        request: &SecretConsentRequest,
        method: &'static str,
        params: serde_json::Value,
        timeout: Duration,
    ) -> Result<serde_json::Value, super::consent::ConsentError> {
        let stamp = request.scope.stamp();
        let call = super::consent::ConsentCall {
            scope: subc_protocol::scope::ScopeSelector::new(
                stamp.owner.clone(),
                stamp.scope_ref.clone(),
                Some(stamp.scope_epoch),
            ),
            project_root: request.project_root.clone(),
            session: request.session.clone(),
            method,
            params,
            timeout,
        };
        tokio::time::timeout(timeout, self.transport.call(call))
            .await
            .map_err(|_| {
                super::consent::ConsentError::Unavailable("secret consent timed out".into())
            })?
    }

    pub async fn file(&self, request: &SecretConsentRequest, hold: Duration) -> ConsentOutcome {
        self.file_cancellable(request, hold, None).await
    }

    /// File the card and return its id. A second filing after a lost reply is
    /// safe: Cingulate knows the vault's request and returns the card it has.
    async fn file_card(
        &self,
        request: &SecretConsentRequest,
        cancel: Option<&crate::secret::consent::Cancellation>,
    ) -> Result<String, ConsentOutcome> {
        for retry in [false, true] {
            if cancel.is_some_and(|cancel| cancel.is_cancelled()) {
                // Never file, or file again, after a cancellation: a card whose
                // id is unknown can't be withdrawn.
                return Err(ConsentOutcome::Cancelled);
            }
            let filed = self
                .call(
                    request,
                    "consent.request",
                    crate::secret::request_params(request),
                    SECRET_CONSENT_TIMEOUT,
                )
                .await;
            match filed {
                Ok(filed) => {
                    if let Some(id) = decode_secret_elicitation(&filed) {
                        return Ok(id.to_owned());
                    }
                }
                Err(super::consent::ConsentError::Unavailable(_)) => {}
                Err(error) if !retry => {
                    // Cingulate stores nothing for a refused filing, so this
                    // line is the only record of why no card reached the phone.
                    // Log the code alone: a refusal message can quote request
                    // fields, and the label, host and scope identify the call.
                    let code = error_code(&error);
                    crate::slog_warn!(
                        "secret consent filing refused: code={code} request_id={} scope={:?}",
                        request.request_id,
                        request.scope
                    );
                    return Err(consent_unavailable(
                        "Cingulate could not file the secret-use card",
                    ));
                }
                Err(_) => {}
            }
        }
        crate::slog_warn!("secret consent filing recovery failed");
        Err(consent_unavailable(
            "Cingulate could not file the secret-use card",
        ))
    }

    /// Wait for the answer, for `hold` at most. With `patient`, a service that
    /// can't be reached is asked again: it may be restarting, and it keeps the
    /// card over a restart. The same goes for a chat that the daemon doesn't
    /// know at the moment: only its confirmed end withdraws the card.
    async fn await_card(
        &self,
        request: &SecretConsentRequest,
        id: &str,
        hold: Duration,
        patient: bool,
    ) -> Result<serde_json::Value, super::consent::ConsentError> {
        let mut pause = UNREACHABLE_BACKOFF;
        loop {
            let reply = self
                .call(
                    request,
                    "consent.await",
                    serde_json::json!({"elicitation_id": id, "timeout_ms": hold.as_millis() as u64}),
                    hold + SECRET_CONSENT_TIMEOUT,
                )
                .await;
            let Err(
                error @ (super::consent::ConsentError::Unavailable(_)
                | super::consent::ConsentError::ScopeGone(_)),
            ) = &reply
            else {
                return reply;
            };
            if !patient {
                return reply;
            }
            if pause == UNREACHABLE_BACKOFF {
                crate::slog_warn!(
                    "secret consent wait interrupted, the card stays open: code={} request_id={:?} card_id={id:?}",
                    error_code(error),
                    request.request_id
                );
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(UNREACHABLE_BACKOFF_CAP);
        }
    }

    async fn slot(&self, key: &CardKey, request: &SecretConsentRequest) -> Arc<CardSlot> {
        let now = crate::secret::vault::now_ms();
        let mut cards = self.cards.lock().await;
        cards.retain(|_, card| {
            Arc::strong_count(card) > 1
                || card
                    .try_lock()
                    .is_ok_and(|card| tokio::time::Instant::now() < card.expiry)
        });
        cards
            .entry(key.clone())
            .or_insert_with(|| {
                Arc::new(CardSlot {
                    card: tokio::sync::Mutex::new(Card {
                        expiry: tokio::time::Instant::now()
                            + Duration::from_millis(
                                card_end_ms(request.expires_at_ms, now).saturating_sub(now),
                            ),
                        statement: request.statement_b64url.clone(),
                        elicitation: None,
                        answered: None,
                        warned_unreadable: false,
                        bus_watch: None,
                    }),
                    filed: Default::default(),
                })
            })
            .clone()
    }

    /// The id of the card for `request`. A command can end while the card is
    /// still being filed, so this waits for the filing.
    async fn filed_id(&self, request: &SecretConsentRequest) -> Option<String> {
        let key = CardKey(request.scope.clone(), request.request_id.clone());
        let mut filed = self.slot(&key, request).await.filed.subscribe();
        let id = tokio::time::timeout(SECRET_CONSENT_TIMEOUT, filed.wait_for(Option::is_some))
            .await
            .ok()?
            .ok()?
            .clone();
        id
    }

    async fn detach_card(&self, request: &SecretConsentRequest) -> Detached {
        if !self
            .transport
            .tells_late_answers(SECRET_CONSENT_TIMEOUT)
            .await
        {
            return Detached::Unsupported;
        }
        let Some(id) = self.filed_id(request).await else {
            crate::slog_warn!(
                "secret consent detach skipped, the card was never filed: request_id={:?}",
                request.request_id
            );
            return Detached::Unsupported;
        };
        let reply = self
            .call(
                request,
                "consent.detach",
                serde_json::json!({"elicitation_id": id}),
                SECRET_CONSENT_TIMEOUT,
            )
            .await;
        let failure = match &reply {
            Ok(card) if card["detached"] == true => {
                crate::slog_info!(
                    "secret consent card detached, a late answer goes to the chat: request_id={:?} card_id={id:?}",
                    request.request_id
                );
                return Detached::Confirmed;
            }
            // A card that the person just answered comes back as it is.
            Ok(card) => match decode_secret_record(card, &request.request_id) {
                outcome @ (ConsentOutcome::Answered
                | ConsentOutcome::AnsweredOnce
                | ConsentOutcome::Declined
                | ConsentOutcome::Expired
                | ConsentOutcome::Cancelled) => return Detached::Settled(outcome),
                _ => "unreadable_reply",
            },
            Err(error) => error_code(error),
        };
        crate::slog_warn!(
            "secret consent detach failed, the card stays open: code={failure} request_id={:?} card_id={id:?}",
            request.request_id
        );
        Detached::Failed
    }

    /// File the same card again: Cingulate knows it by its content, keeps the
    /// one card, and no longer reports its answer to the chat.
    async fn refile_card(&self, request: &SecretConsentRequest) {
        let known = self.filed_id(request).await;
        let reply = self
            .call(
                request,
                "consent.request",
                crate::secret::request_params(request),
                SECRET_CONSENT_TIMEOUT,
            )
            .await;
        let failure = match &reply {
            Ok(reply) => match decode_secret_elicitation(reply) {
                Some(id) if Some(id) == known.as_deref() => return,
                // The first card has just ended, and its answer reaches the
                // command. Don't ask the person a second time.
                Some(id) => {
                    log_secret_card(request, id, None);
                    return self
                        .withdraw_card(request, id, CancellationReason::Cancelled)
                        .await;
                }
                None => "unreadable_reply",
            },
            Err(error) => error_code(error),
        };
        crate::slog_warn!(
            "secret consent card not taken back, its answer also goes to the chat: code={failure} request_id={:?}",
            request.request_id
        );
    }

    pub async fn file_cancellable(
        &self,
        request: &SecretConsentRequest,
        hold: Duration,
        cancel: Option<&crate::secret::consent::Cancellation>,
    ) -> ConsentOutcome {
        let key = CardKey(request.scope.clone(), request.request_id.clone());
        let entry = self.slot(&key, request).await;
        let mut card = entry.lock().await;
        if card.statement != request.statement_b64url {
            return consent_unavailable("Cingulate could not file the secret-use card");
        }
        if let Some(answer) = &card.answered {
            return answer.clone();
        }
        let existing = card.elicitation.is_some();
        if card.elicitation.is_none() {
            let id = match self.file_card(request, cancel).await {
                Ok(id) => id,
                Err(ConsentOutcome::Cancelled) => {
                    card.answered = Some(ConsentOutcome::Cancelled);
                    return ConsentOutcome::Cancelled;
                }
                Err(failure) => {
                    // Callers already waiting on this entry still share the
                    // failure, but the next request files again.
                    card.answered = Some(failure.clone());
                    let mut cards = self.cards.lock().await;
                    if cards
                        .get(&key)
                        .is_some_and(|cached| Arc::ptr_eq(cached, &entry))
                    {
                        cards.remove(&key);
                    }
                    return failure;
                }
            };
            card.elicitation = Some(id.clone());
            entry.filed.send_replace(Some(id.clone()));
            log_secret_card(request, &id, None);
            card.bus_watch = Some(crate::late_result_bus::readers::watch_card(&id));
        }
        let await_card = async {
            if existing {
                if let Some(watch) = &card.bus_watch {
                    watch.wait().await;
                }
            }
            let hold = if card
                .bus_watch
                .as_ref()
                .is_some_and(|watch| watch.attached())
            {
                Duration::ZERO
            } else {
                hold.min(SECRET_AWAIT_CAP)
            };
            let id = card.elicitation.as_deref().unwrap_or_default();
            self.await_card(request, id, hold, cancel.is_some()).await
        };
        let cancelled = async {
            match cancel {
                Some(cancel) => cancel.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        let response = tokio::select! {
            biased;
            () = cancelled => {
                let reason = cancel.and_then(|cancel| cancel.reason()).unwrap_or(CancellationReason::Cancelled);
                self.withdraw_card(request, card.elicitation.as_deref().unwrap(), reason).await;
                card.answered = Some(ConsentOutcome::Cancelled);
                if let Some(watch) = card.bus_watch.take() { watch.receipt().applied(); }
                return ConsentOutcome::Cancelled;
            },
            response = await_card => response,
        };
        let outcome = match response {
            Ok(record) => {
                let outcome = decode_secret_record(&record, &request.request_id);
                if matches!(
                    outcome,
                    ConsentOutcome::Indeterminate | ConsentOutcome::Unavailable { .. }
                ) {
                    let code = if record["state"].as_str() == Some("answered") {
                        let answer = &record["secret_use_answer"];
                        answer["items"]
                            .as_array()
                            .and_then(|items| {
                                items
                                    .iter()
                                    .find(|item| {
                                        item["request_id"].as_str() == Some(&request.request_id)
                                    })
                                    .and_then(|item| item["decision"].as_str())
                            })
                            .or_else(|| answer["decision"].as_str())
                            .or_else(|| desktop_choice(&record))
                    } else {
                        record["state"].as_str()
                    };
                    crate::secret::consent::record_outcome_code(
                        &request.scope,
                        &request.request_id,
                        code.unwrap_or(""),
                    );
                }
                if outcome == ConsentOutcome::Indeterminate && !card.warned_unreadable {
                    card.warned_unreadable = true;
                    // Peer decision text is untrusted and can contain a key.
                    // Fingerprint its value instead of copying it into logs.
                    use sha2::{Digest, Sha256};
                    let value = zeroize::Zeroizing::new(
                        serde_json::to_vec(&record["secret_use_answer"]).unwrap_or_default(),
                    );
                    crate::slog_warn!(
                        "unreadable secret consent answer: card={} decision_sha256={:x}",
                        card.elicitation.as_deref().unwrap_or("unknown"),
                        Sha256::digest(&*value)
                    );
                }
                outcome
            }
            Err(_) => consent_unavailable("Cingulate could not settle the secret-use card"),
        };
        if matches!(
            outcome,
            ConsentOutcome::Answered
                | ConsentOutcome::AnsweredOnce
                | ConsentOutcome::Declined
                | ConsentOutcome::Expired
                | ConsentOutcome::Cancelled
        ) {
            card.answered = Some(outcome.clone());
            if let Some(watch) = card.bus_watch.take() {
                watch.receipt().applied();
            }
        }
        if cancel.is_some() && matches!(outcome, ConsentOutcome::Unavailable { .. }) {
            // The service refused the wait or its answer can't be read, so no
            // later answer to this card could reach a command either.
            self.withdraw_card(
                request,
                card.elicitation.as_deref().unwrap(),
                CancellationReason::Cancelled,
            )
            .await;
            // A known id means the card was filed for the person. A failed
            // await is cancellation, never evidence of a decline or expiry.
            card.answered = Some(ConsentOutcome::Cancelled);
            if let Some(watch) = card.bus_watch.take() {
                watch.receipt().applied();
            }
            return ConsentOutcome::Cancelled;
        }
        if outcome != ConsentOutcome::Pending {
            card.bus_watch.take();
        }
        outcome
    }

    fn dispatch(&self, request: &SecretConsentRequest, hold: Duration) -> ConsentOutcome {
        let future = self.file(request, hold);
        match tokio::runtime::Handle::try_current() {
            Ok(current)
                if current.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                tokio::task::block_in_place(|| self.runtime.block_on(future))
            }
            Ok(_) => consent_unavailable("secret consent cannot block a single-threaded runtime"),
            Err(_) => self.runtime.block_on(future),
        }
    }
}

impl crate::secret::SecretConsentTransport for SubcSecretConsent {
    fn runtime(&self) -> Option<tokio::runtime::Handle> {
        Some(self.runtime.clone())
    }

    fn wait(
        self: Arc<Self>,
        request: SecretConsentRequest,
        cancel: crate::secret::consent::Cancellation,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ConsentOutcome> + Send>> {
        Box::pin(async move {
            let mut request = request;
            let expires = card_end_ms(request.expires_at_ms, crate::secret::vault::now_ms());
            request.expires_at_ms = Some(expires);
            loop {
                let now = crate::secret::vault::now_ms();
                if now >= expires {
                    cancel.cancel_with_reason(CancellationReason::Expired);
                }
                let outcome = self
                    .file_cancellable(
                        &request,
                        Duration::from_millis(expires.saturating_sub(now)).min(SECRET_AWAIT_CAP),
                        Some(&cancel),
                    )
                    .await;
                if outcome != ConsentOutcome::Pending {
                    return outcome;
                }
                // Re-await the same card, but a service that returns pending
                // early must not turn a held request into a tight polling loop.
                let delay = SECRET_PENDING_BACKOFF.min(Duration::from_millis(
                    expires.saturating_sub(crate::secret::vault::now_ms()),
                ));
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {},
                    () = tokio::time::sleep(delay) => {},
                }
            }
        })
    }
    fn file(&self, request: &SecretConsentRequest) -> ConsentOutcome {
        self.dispatch(request, super::consent::hold_budget(None))
    }

    fn hold(
        &self,
        request: &SecretConsentRequest,
        cancel: &crate::secret::consent::Cancellation,
    ) -> ConsentOutcome {
        let future = self.file_cancellable(request, SECRET_AWAIT_CAP, Some(cancel));
        match tokio::runtime::Handle::try_current() {
            Ok(current)
                if current.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                tokio::task::block_in_place(|| self.runtime.block_on(future))
            }
            Ok(_) => consent_unavailable("secret consent cannot block a single-threaded runtime"),
            Err(_) => self.runtime.block_on(future),
        }
    }

    fn withhold(&self, request: &SecretConsentRequest) -> ConsentOutcome {
        let cancel = crate::secret::consent::Cancellation::default();
        cancel.cancel();
        let future = self.file_cancellable(request, Duration::ZERO, Some(&cancel));
        match tokio::runtime::Handle::try_current() {
            Ok(current)
                if current.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread =>
            {
                tokio::task::block_in_place(|| self.runtime.block_on(future))
            }
            Ok(_) => consent_unavailable("secret consent cannot block a single-threaded runtime"),
            Err(_) => self.runtime.block_on(future),
        }
    }

    fn detach(
        self: Arc<Self>,
        request: SecretConsentRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Detached> + Send>> {
        Box::pin(async move { self.detach_card(&request).await })
    }

    fn wait_again(
        self: Arc<Self>,
        request: SecretConsentRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        Box::pin(async move { self.refile_card(&request).await })
    }

    fn forget(
        &self,
        request: &SecretConsentRequest,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
        let key = CardKey(request.scope.clone(), request.request_id.clone());
        Box::pin(async move {
            self.cards.lock().await.remove(&key);
        })
    }
}

/// Decide whether the call on `identity` may ask the vault, and under which
/// scopes.
///
/// The caller must have run `codemode::admit` already: a bound codemode call is
/// recognized by `run_owner`, which admission is what sets.
pub fn call_scopes(
    identity: &RouteIdentity,
) -> Result<(CallScopes, EligibilityForm), Ineligibility> {
    // A rich-UI route only reads, and a flow-read route answers a scheduled
    // flow's file question. Neither is a command whose lifetime a grant could
    // follow, and a flow may run outside every session an answer would reach.
    if carrier_read_only::restricted(identity)
        || flow_read::principal_is_flow_read_carrier(&identity.spawn_principal)
    {
        return Err(Ineligibility::FlowRead);
    }
    if identity.run_owner.is_some() {
        return bound_codemode(identity);
    }
    let Some(stamp) = identity.scope.as_ref() else {
        return Err(match identity.role {
            tool_provider::RouteRole::Legacy => Ineligibility::Standalone,
            tool_provider::RouteRole::ToolProviderV1 => Ineligibility::PluginOnlyRoute,
        });
    };
    if !alfonso_of_kind(stamp, &COMMAND_SCOPE_KINDS) {
        return Err(Ineligibility::OtherOwner);
    }
    if identity.call_mode != CallMode::Classic {
        return Err(Ineligibility::NotACommandScope);
    }
    let own = SecretScope::from_stamp(stamp);
    match stamp.kind {
        ScopeKind::Head => Ok((
            CallScopes {
                authorization: own.clone(),
                lifetime: own,
            },
            EligibilityForm::DirectHead,
        )),
        ScopeKind::Worker => Ok((
            CallScopes {
                authorization: own.clone(),
                lifetime: own,
            },
            EligibilityForm::DirectWorker,
        )),
        // An Ephemeral stamp on a non-codemode identity is a run nobody bound,
        // or a worker's run: neither may reach the vault.
        ScopeKind::Ephemeral => Err(if stamp.parent.is_some() {
            Ineligibility::WorkerRunSession
        } else {
            Ineligibility::EphemeralOutsideCodemode
        }),
        ScopeKind::Federated => Err(Ineligibility::NotACommandScope),
        _ => Err(Ineligibility::NotACommandScope),
    }
}

/// Form 3: a codemode call bound to a live head route.
fn bound_codemode(
    identity: &RouteIdentity,
) -> Result<(CallScopes, EligibilityForm), Ineligibility> {
    let owner = identity
        .run_owner
        .as_ref()
        .expect("a bound codemode call carries its run owner");
    let Some(run_stamp) = identity.scope.as_ref() else {
        return Err(Ineligibility::NoScope);
    };
    if identity.call_mode != CallMode::Codemode
        || !alfonso_of_kind(run_stamp, &[ScopeKind::Ephemeral])
    {
        return Err(Ineligibility::EphemeralOutsideCodemode);
    }
    // Every codemode run is linked to the head it runs for, and that link must
    // still be live. A run whose parent is missing or not `linked` has no head
    // lifetime to follow, so it never reaches the vault.
    let Some(parent) = run_stamp.parent.as_ref() else {
        return Err(Ineligibility::RunNotBound);
    };
    if run_stamp.parent_state != Some(subc_protocol::scope::ParentState::Linked) {
        return Err(Ineligibility::RunNotBound);
    }
    // The parent link must name the very head the daemon bound this call to.
    // Otherwise a run parented to a worker (which `resolve_owner` refuses with
    // `head_route_not_bound`) could arrive here carrying a head route and
    // inherit that head's authority through the vault. `owner_route` is the
    // head agent's route for an agent run.
    let Some(head_stamp) = owner.owner_route.scope.as_ref() else {
        return Err(Ineligibility::HeadScopeNotAlfonso);
    };
    if parent.owner != head_stamp.owner
        || parent.scope_ref != head_stamp.scope_ref
        || parent.scope_epoch != head_stamp.scope_epoch
    {
        return Err(Ineligibility::WorkerRunSession);
    }
    // `resolve_owner` only compares the bound head's owner with the run's
    // parent owner, so another authorized owner could otherwise bind a route
    // that reaches a non-prefrontal head stamp. Authorization re-checks the
    // head here; that is what makes the run Prefrontal-owned.
    if !alfonso_of_kind(head_stamp, &[ScopeKind::Head]) {
        return Err(Ineligibility::HeadScopeNotAlfonso);
    }
    Ok((
        CallScopes {
            authorization: SecretScope::from_stamp(head_stamp),
            lifetime: SecretScope::from_stamp(run_stamp),
        },
        EligibilityForm::BoundCodemode,
    ))
}

/// A launch outcome that may end the call with `access_pending`, carrying
/// the ask it needs answered.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg(any(test, feature = "test-hooks"))]
pub struct PendingSecretConsent {
    /// The ask filed under the authorization scope.
    pub request: SecretConsentRequest,
    /// The label being waited on.
    pub label: String,
    /// The exact message the held call returns.
    pub message: &'static str,
}

#[cfg(any(test, feature = "test-hooks"))]
pub enum SecretConsentFiling {
    Answered,
    Pending(PendingSecretConsent),
}

/// File the consent a `FileConsent` outcome asks for, under the call's
/// authorization scope.
///
/// A filing failure or expired card ends the call with `access_unavailable`;
/// a pending card holds it with `access_pending`. An answer only tells the
/// launch to ask the vault again before starting any child, job or proxy.
#[cfg(any(test, feature = "test-hooks"))]
pub fn file_secret_consent(
    identity: &RouteIdentity,
    scopes: &CallScopes,
    label: &str,
    request_id: &str,
    statement_b64url: &str,
) -> Result<SecretConsentFiling, &'static str> {
    let request = SecretConsentRequest {
        scope: scopes.authorization.clone(),
        project_root: identity.project_root.clone(),
        session: identity.session.clone(),
        label: label.to_string(),
        request_id: request_id.to_string(),
        statement_b64url: statement_b64url.to_string(),
        expires_at_ms: None,
    };
    match file_consent(&request) {
        // No usable card or answer: nothing is held, nothing starts.
        ConsentOutcome::Unavailable { .. }
        | ConsentOutcome::Declined
        | ConsentOutcome::Expired
        | ConsentOutcome::Indeterminate
        | ConsentOutcome::Cancelled => Err(crate::secret::SECRET_ACCESS_UNAVAILABLE),
        ConsentOutcome::Answered | ConsentOutcome::AnsweredOnce => {
            Ok(SecretConsentFiling::Answered)
        }
        ConsentOutcome::Pending => Ok(SecretConsentFiling::Pending(PendingSecretConsent {
            request,
            label: label.to_string(),
            message: crate::secret::SECRET_ACCESS_PENDING_MESSAGE,
        })),
    }
}

/// Settle a pending secret ask the call left behind.
///
/// Test-only until a production launch path needs to withdraw a filed ask:
/// nothing outside tests calls this yet.
#[cfg(feature = "test-hooks")]
pub fn withdraw_secret_consent(pending: &PendingSecretConsent) {
    let _ = crate::secret::withhold_consent(&pending.request);
}

/// Test-only result of the addressed vault call before sending upstream.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Debug)]
pub enum LaunchDecision {
    #[cfg_attr(
        not(feature = "test-hooks"),
        allow(
            dead_code,
            reason = "unit tests check refusal; consent integration tests inspect the allowed payload"
        )
    )]
    Proceed(crate::secret::UseAnswer),
    #[cfg(any(test, feature = "test-hooks"))]
    #[cfg_attr(
        not(feature = "test-hooks"),
        allow(
            dead_code,
            reason = "unit tests check refusal; consent integration tests inspect the pending payload"
        )
    )]
    Pending(PendingSecretConsent),
    Refuse(LabelOutcome),
}

#[cfg(any(test, feature = "test-hooks"))]
use crate::secret::fetch::fetch_consent_refusal;

/// Fetch tools already know the target. Check eligibility before asking once,
/// then use the existing held-call consent path if approval is required.
#[cfg(any(test, feature = "test-hooks"))]
pub fn use_label_for_fetch(
    identity: &RouteIdentity,
    vault: &dyn crate::secret::SecretVault,
    label: &str,
    target: &crate::secret::ApiKeyTarget,
) -> LaunchDecision {
    let (scopes, _) = match call_scopes(identity) {
        Ok(scopes) => scopes,
        Err(reason) => {
            return LaunchDecision::Refuse(crate::secret::refuse_ineligible(label, reason))
        }
    };
    #[cfg(unix)]
    if vault.can_release_material() && aft_net::secret_proxy::protect_secret_process().is_err() {
        return LaunchDecision::Refuse(LabelOutcome::Refuse {
            code: crate::secret::SECRETS_UNAVAILABLE,
            message: aft_engine::test_bridge::bash_remote::PROXY_UNAVAILABLE.to_owned(),
        });
    }
    let answer = vault.use_secret(&scopes.authorization, label, target);
    if let crate::secret::UseAnswer::ApprovalRequired(pending) = answer {
        return match file_secret_consent(
            identity,
            &scopes,
            label,
            &pending.request_id,
            &pending.statement_b64url,
        ) {
            Ok(SecretConsentFiling::Pending(pending)) => LaunchDecision::Pending(pending),
            Ok(SecretConsentFiling::Answered) => {
                let answer = vault.use_secret(&scopes.authorization, label, target);
                let outcome = crate::secret::outcome_for_second_use(label, &answer);
                if outcome.proceeds() {
                    LaunchDecision::Proceed(answer)
                } else {
                    LaunchDecision::Refuse(outcome)
                }
            }
            Err(_) => LaunchDecision::Refuse(fetch_consent_refusal(
                label,
                &target.host,
                crate::secret::requests::UseError::Unavailable,
                &Default::default(),
            )),
        };
    }
    let outcome = crate::secret::outcome_for(label, &answer);
    if outcome.proceeds() {
        LaunchDecision::Proceed(answer)
    } else {
        LaunchDecision::Refuse(outcome)
    }
}

#[cfg(test)]
use aft_net::secret::call_context::current_call_scopes;
pub(crate) use aft_net::secret::call_context::SecretScopeGuard;

thread_local! {
    static CURRENT_IDENTITY: std::cell::RefCell<Option<RouteIdentity>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn current_identity() -> Option<RouteIdentity> {
    CURRENT_IDENTITY.with(|slot| slot.borrow().clone())
}

#[cfg(test)]
pub struct SecretContextRestoreCheck {
    scopes: Result<(CallScopes, EligibilityForm), Ineligibility>,
    had_identity: bool,
}

#[cfg(test)]
impl SecretContextRestoreCheck {
    pub(super) fn new() -> Self {
        Self {
            scopes: current_call_scopes(),
            had_identity: current_identity().is_some(),
        }
    }
}

#[cfg(test)]
impl Drop for SecretContextRestoreCheck {
    fn drop(&mut self) {
        assert_eq!(
            current_call_scopes(),
            self.scopes,
            "secret scopes leaked on the executor thread"
        );
        assert_eq!(
            current_identity().is_some(),
            self.had_identity,
            "secret identity leaked on the executor thread"
        );
    }
}

pub struct SecretIdentityGuard {
    previous: Option<RouteIdentity>,
    _context: aft_net::secret::call_context::IdentityGuard,
}

impl SecretIdentityGuard {
    pub fn install(identity: RouteIdentity) -> Self {
        Self::install_optional(Some(identity))
    }

    pub(super) fn install_optional(identity: Option<RouteIdentity>) -> Self {
        let audit_scope = identity
            .as_ref()
            .and_then(|identity| identity.scope.as_ref().map(SecretScope::from_stamp));
        let consent_context = identity
            .as_ref()
            .map(|identity| (identity.project_root.clone(), identity.session.clone()));
        Self {
            previous: CURRENT_IDENTITY.with(|slot| slot.replace(identity)),
            _context: aft_net::secret::call_context::install_identity(consent_context, audit_scope),
        }
    }
}

impl Drop for SecretIdentityGuard {
    fn drop(&mut self) {
        CURRENT_IDENTITY.with(|slot| slot.replace(self.previous.take()));
    }
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn with_secret_identity_for_test<R>(
    root: &std::path::Path,
    stamp: ScopeStamp,
    run: impl FnOnce() -> R,
) -> R {
    let identity = RouteIdentity::new(Arc::new(test_identity_data(root, stamp)));
    let _scopes = SecretScopeGuard::install(Some(call_scopes(&identity)));
    let _identity = SecretIdentityGuard::install(identity);
    run()
}

#[cfg(any(test, feature = "test-hooks"))]
fn test_identity_data(root: &std::path::Path, stamp: ScopeStamp) -> super::RouteIdentityData {
    super::RouteIdentityData {
        output_scope: Default::default(),
        root: crate::path_identity::ProjectRootId::from_path(root).unwrap(),
        project_root: root.to_owned(),
        harness: "runner".into(),
        session: "secret-bash".into(),
        role: tool_provider::RouteRole::ToolProviderV1,
        trust: super::BindTrust::FirstParty,
        spawn_principal: crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::new(vec![]),
        scope: Some(stamp),
        call_mode: CallMode::Classic,
        run_scope: std::sync::OnceLock::new(),
        made_tool_call: std::sync::atomic::AtomicBool::new(false),
        run_owner: None,
    }
}

#[cfg(all(test, unix))]
pub(crate) fn with_secret_bound_identity_for_test<R>(
    root: &std::path::Path,
    head: ScopeStamp,
    lifetime: ScopeStamp,
    run: impl FnOnce() -> R,
) -> R {
    let head = RouteIdentity::new(Arc::new(test_identity_data(root, head)));
    let mut data = test_identity_data(root, lifetime);
    data.call_mode = CallMode::Codemode;
    data.run_owner = Some(Arc::new(super::codemode::RunOwner {
        kind: super::codemode::RunKind::Agent {
            agent_id: "secret-agent".into(),
        },
        run_id: "secret-run".into(),
        task_identity: None,
        owner_route: head.clone(),
        owner_route_channel: Some(super::RouteChannel {
            channel: 1,
            epoch: 1,
        }),
        run_route: super::RouteChannel {
            channel: 7,
            epoch: 1,
        },
        run_principal: head.spawn_principal.clone(),
    }));
    let identity = RouteIdentity::new(Arc::new(data));
    let _scopes = SecretScopeGuard::install(Some(call_scopes(&identity)));
    let _identity = SecretIdentityGuard::install(identity);
    run()
}

#[cfg(any(test, feature = "test-hooks"))]
pub fn use_current_secret_label(
    vault: &dyn crate::secret::SecretVault,
    label: &str,
    target: &crate::secret::ApiKeyTarget,
) -> LaunchDecision {
    CURRENT_IDENTITY.with(|slot| match slot.borrow().as_ref() {
        Some(identity) => use_label_for_fetch(identity, vault, label, target),
        None => LaunchDecision::Refuse(crate::secret::refuse_ineligible(
            label,
            Ineligibility::NoScope,
        )),
    })
}

pub(super) fn probe_local_cards(db: &crate::db::DbMutex) -> Result<bool, String> {
    let conn = db.lock().map_err(|_| "aft.db mutex poisoned")?;
    crate::local_secret::cards::has_pending(&conn).map_err(|error| error.to_string())
}

pub(super) fn recover_local_cards(
    db: &crate::local_secret::cards::CardDb,
    pending: Result<bool, String>,
) -> Option<impl std::future::Future<Output = ()> + 'static> {
    match pending {
        Ok(true) => {
            let db = Arc::clone(db);
            Some(async move {
                if let Err(error) = crate::local_secret::approval::startup(db).await {
                    log::warn!("local secret card startup cleanup failed: {}", error.code());
                }
            })
        }
        Ok(false) => {
            crate::local_secret::approval::ready_without_recovery();
            None
        }
        Err(error) => {
            // A failed probe is not evidence that old approvals are gone.
            log::warn!("local secret startup could not check for pending cards: {error}");
            None
        }
    }
}
